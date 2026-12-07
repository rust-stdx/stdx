#[cfg(feature = "time")]
use std::time::{Duration, SystemTime};
use std::{path::Path, sync::Arc};

use crypto::{
    encoding::pkcs8::{self, EcPrivateKey},
    hmac::Hmac,
    p384,
    sha2::Sha256,
};
use json::Encode;

use crate::{
    Client, HttpClient,
    types::{
        AccountCredentials, AuthorizationStatus, Empty, Error, Header, JoseJson, Jwk, KeyOrKeyId, NewAccount,
        NewAccountPayload, NewOrder, OrderState, Problem, ProfileMeta, RevocationRequest, Signer, SigningAlgorithm,
    },
};
#[cfg(feature = "time")]
use crate::{
    retry_after,
    types::{CertificateIdentifier, RenewalInfo},
};

/// An ACME account as described in RFC 8555 (section 7.1.2)
///
/// Create an [`Account`] via [`Account::builder()`], then use
/// [`AccountBuilder::create()`] to create a new account or restore one from
/// serialized data by passing deserialized [`AccountCredentials`] to
/// [`AccountBuilder::from_credentials()`].
///
/// The [`Account`] type is cheap to clone.
///
/// <https://datatracker.ietf.org/doc/html/rfc8555#section-7.1.2>
#[derive(Clone)]
pub struct Account {
    inner: Arc<AccountInner>,
}

impl Account {
    /// Create an account builder with the default HTTP client.
    pub fn builder() -> Result<AccountBuilder, Error> {
        Ok(AccountBuilder {
            http: Box::new(httpx::Client::default()),
        })
    }

    /// Create an account builder with an HTTP client that trusts an additional
    /// PEM certificate as a root.
    ///
    /// This is useful if your ACME server uses a testing PKI and not a
    /// certificate chain issued by a publicly trusted CA.
    pub fn builder_with_root(pem_path: impl AsRef<Path>) -> Result<AccountBuilder, Error> {
        let pem = std::fs::read(pem_path).map_err(|error| Error::Other(Box::new(error)))?;
        let blocks = crypto::encoding::pem::decode(&pem).collect::<Result<Vec<_>, _>>();
        let blocks = blocks.map_err(|error| {
            Error::Other(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                error.to_string(),
            )))
        })?;
        let mut builder = httpx::Client::new();
        let mut added = false;
        for block in blocks {
            if block.r#type == "CERTIFICATE" {
                builder = builder.add_root_certificate(httpx::CertificateDer::from(block.contents.to_vec()));
                added = true;
            }
        }
        if !added {
            return Err("no certificate found in root PEM file".into());
        }
        let http = builder.build().map_err(Error::Http)?;
        Ok(AccountBuilder {
            http: Box::new(http),
        })
    }

    /// Create an account builder with the given HTTP client.
    pub fn builder_with_http(http: Box<dyn HttpClient>) -> AccountBuilder {
        AccountBuilder {
            http,
        }
    }

    /// Create a new order based on the given [`NewOrder`]
    pub async fn new_order(&self, order: &NewOrder<'_>) -> Result<crate::Order, Error> {
        if order.replaces.is_some() && self.inner.client.directory.renewal_info.is_none() {
            return Err(Error::Unsupported("ACME renewal information (ARI)"));
        }

        let rsp = self
            .inner
            .post(Some(order), None, &self.inner.client.directory.new_order)
            .await?;

        let nonce = crate::nonce_from_response(&rsp);
        let order_url = rsp
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_owned());

        let state = Problem::check::<OrderState>(rsp).await?;

        if order.replaces.as_ref() != state.replaces.as_ref() && order.replaces.is_some() {
            return Err(Error::Other(
                format!(
                    "replaces field mismatch: expected {:?}, found {:?}",
                    order.replaces, state.replaces
                )
                .into(),
            ));
        }

        Ok(crate::Order {
            account: self.inner.clone(),
            nonce,
            retry_after: None,
            state,
            url: order_url.ok_or("no order URL found")?,
        })
    }

    /// Fetch the order state for an existing order based on the given URL.
    pub async fn order(&self, url: String) -> Result<crate::Order, Error> {
        let rsp = self.inner.post(None::<&Empty>, None, &url).await?;
        Ok(crate::Order {
            account: self.inner.clone(),
            nonce: crate::nonce_from_response(&rsp),
            retry_after: None,
            state: Problem::check::<OrderState>(rsp).await?,
            url,
        })
    }

    /// Revoke a previously issued certificate.
    pub async fn revoke(&self, payload: &RevocationRequest<'_>) -> Result<(), Error> {
        let Some(revoke_url) = self.inner.client.directory.revoke_cert.as_deref() else {
            return Err("no revokeCert URL found".into());
        };

        let rsp = self.inner.post(Some(payload), None, revoke_url).await?;
        let _ = Problem::from_response(rsp).await?;
        Ok(())
    }

    /// Fetch renewal information for an existing certificate.
    ///
    /// Returns the renewal information and a server-suggested delay before
    /// fetching it again.
    #[cfg(feature = "time")]
    pub async fn renewal_info(&self, certificate_id: &CertificateIdentifier) -> Result<(RenewalInfo, Duration), Error> {
        let Some(renewal_info_url) = self.inner.client.directory.renewal_info.as_deref() else {
            return Err(Error::Unsupported("ACME renewal information (ARI)"));
        };

        let request = httpx::Request::new(httpx::Method::GET, format!("{renewal_info_url}/{certificate_id}"))
            .header("user-agent", crate::CRATE_USER_AGENT);
        let rsp = self.inner.client.http.request(request).await?;
        let Some(retry_after) = retry_after(&rsp) else {
            return Err(Error::Str("missing Retry-After header"));
        };
        let delay = retry_after.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO);
        Ok((Problem::check::<RenewalInfo>(rsp).await?, delay))
    }

    /// Update the account's authentication key.
    pub async fn update_key(&mut self) -> Result<AccountCredentials, Error> {
        let Some(new_key_url) = self.inner.client.directory.key_change.as_deref() else {
            return Err("Account key rollover not supported by ACME CA".into());
        };

        #[derive(Debug, Encode)]
        struct NewKey<'a> {
            account: &'a str,
            #[json(rename = "oldKey")]
            old_key: Jwk,
        }

        let (new_key, new_key_pkcs8) = Key::generate_pkcs8()?;
        let mut header = new_key.header(Some("nonce"), new_key_url);
        header.nonce = None;
        let payload = NewKey {
            account: &self.inner.id,
            old_key: Jwk::new(&self.inner.key.inner.public_key()),
        };

        let body = JoseJson::new(Some(&payload), header, &new_key)?;
        let rsp = self.inner.post(Some(&body), None, new_key_url).await?;
        let _ = Problem::from_response(rsp).await?;

        self.inner = Arc::new(AccountInner {
            client: self.inner.client.clone(),
            key: new_key,
            id: self.inner.id.clone(),
        });

        let (directory, urls) = match &self.inner.client.directory_url {
            Some(directory_url) => (Some(directory_url.clone()), None),
            None => (None, Some(self.inner.client.directory.clone())),
        };

        Ok(AccountCredentials {
            id: self.inner.id.clone(),
            key_pkcs8: new_key_pkcs8,
            directory,
            urls,
        })
    }

    /// Update the account contacts.
    pub async fn update_contacts(&self, contacts: &[&str]) -> Result<(), Error> {
        #[derive(Debug, Encode)]
        struct Contacts<'a> {
            contact: &'a [&'a str],
        }

        let payload = Contacts {
            contact: contacts,
        };
        let rsp = self.inner.post(Some(&payload), None, &self.inner.id).await?;

        #[derive(Debug, json::Decode)]
        struct AccountStatus {
            status: AuthorizationStatus,
        }

        let response = Problem::check::<AccountStatus>(rsp).await?;
        match response.status {
            AuthorizationStatus::Valid => Ok(()),
            _ => Err("Unexpected account status after updating contact information".into()),
        }
    }

    /// Deactivate the account with the ACME server.
    pub async fn deactivate(self) -> Result<(), Error> {
        #[derive(Encode)]
        struct DeactivateRequest<'a> {
            status: &'a str,
        }

        let _ = self
            .inner
            .post(
                Some(&DeactivateRequest {
                    status: "deactivated",
                }),
                None,
                self.id(),
            )
            .await?;
        Ok(())
    }

    /// Yield the profiles supported according to the account's server directory.
    pub fn profiles(&self) -> impl Iterator<Item = ProfileMeta<'_>> {
        self.inner
            .client
            .directory
            .meta
            .profiles
            .iter()
            .map(|(name, description)| ProfileMeta {
                name,
                description,
            })
    }

    /// Get the account ID.
    pub fn id(&self) -> &str {
        &self.inner.id
    }

    /// Get the RFC 7638 account key thumbprint.
    pub fn key_thumbprint(&self) -> &str {
        &self.inner.key.thumb
    }
}

pub(crate) struct AccountInner {
    pub(crate) client: Arc<Client>,
    pub(crate) key: Key,
    id: String,
}

impl AccountInner {
    async fn from_credentials(credentials: AccountCredentials, http: Box<dyn HttpClient>) -> Result<Self, Error> {
        Ok(Self {
            id: credentials.id,
            key: Key::from_pkcs8_der(&credentials.key_pkcs8)?,
            client: Arc::new(match (credentials.directory, credentials.urls) {
                (Some(directory_url), _) => Client::new(directory_url, http).await?,
                (None, Some(directory)) => Client {
                    http,
                    directory,
                    directory_url: None,
                },
                (None, None) => return Err("no server URLs found".into()),
            }),
        })
    }

    pub(crate) async fn get<T: json::DecodeOwned>(&self, nonce: &mut Option<String>, url: &str) -> Result<T, Error> {
        let rsp = self.post(None::<&Empty>, nonce.take(), url).await?;
        *nonce = crate::nonce_from_response(&rsp);
        Problem::check(rsp).await
    }

    pub(crate) async fn post(
        &self,
        payload: Option<&impl Encode>,
        nonce: Option<String>,
        url: &str,
    ) -> Result<httpx::Response, Error> {
        self.client.post(payload, nonce, self, url).await
    }
}

impl Signer for AccountInner {
    type Signature = Vec<u8>;

    fn header<'n, 'u: 'n, 's: 'u>(&'s self, nonce: Option<&'n str>, url: &'u str) -> Header<'n> {
        debug_assert!(nonce.is_some());
        Header {
            alg: SigningAlgorithm::Es384,
            key: KeyOrKeyId::KeyId(&self.id),
            nonce,
            url,
        }
    }

    fn sign(&self, payload: &[u8]) -> Result<Self::Signature, Error> {
        self.key.sign(payload)
    }
}

/// Builder for [`Account`] values.
pub struct AccountBuilder {
    http: Box<dyn HttpClient>,
}

impl AccountBuilder {
    /// Restore an existing account from the given credentials.
    #[allow(clippy::wrong_self_convention)]
    pub async fn from_credentials(self, credentials: AccountCredentials) -> Result<Account, Error> {
        Ok(Account {
            inner: Arc::new(AccountInner::from_credentials(credentials, self.http).await?),
        })
    }

    /// Create a new account on `directory_url` with the information in
    /// [`NewAccount`].
    pub async fn create(
        self,
        account: &NewAccount<'_>,
        directory_url: String,
        external_account: Option<&ExternalAccountKey>,
    ) -> Result<(Account, AccountCredentials), Error> {
        let (key, key_pkcs8) = Key::generate_pkcs8()?;
        Self::create_inner(
            account,
            (key, key_pkcs8),
            external_account,
            Client::new(directory_url, self.http).await?,
        )
        .await
    }

    /// Load an existing account for the given private key.
    pub async fn from_key(
        self,
        key: (Key, Vec<u8>),
        directory_url: String,
    ) -> Result<(Account, AccountCredentials), Error> {
        self.from_key_inner(key, directory_url, true).await
    }

    /// Create a new account with the given private key.
    pub async fn create_from_key(
        self,
        key: (Key, Vec<u8>),
        directory_url: String,
    ) -> Result<(Account, AccountCredentials), Error> {
        self.from_key_inner(key, directory_url, false).await
    }

    #[allow(clippy::wrong_self_convention)]
    async fn from_key_inner(
        self,
        key: (Key, Vec<u8>),
        directory_url: String,
        only_return_existing: bool,
    ) -> Result<(Account, AccountCredentials), Error> {
        Self::create_inner(
            &NewAccount {
                contact: &[],
                terms_of_service_agreed: true,
                only_return_existing,
            },
            key,
            None,
            Client::new(directory_url, self.http).await?,
        )
        .await
    }

    /// Restore an existing account from an ID, PKCS#8 private key and server
    /// directory URL.
    #[allow(clippy::wrong_self_convention)]
    pub async fn from_parts(self, id: String, key_pkcs8_der: &[u8], directory_url: String) -> Result<Account, Error> {
        Ok(Account {
            inner: Arc::new(AccountInner {
                id,
                key: Key::from_pkcs8_der(key_pkcs8_der)?,
                client: Arc::new(Client::new(directory_url, self.http).await?),
            }),
        })
    }

    async fn create_inner(
        account: &NewAccount<'_>,
        (key, key_pkcs8): (Key, Vec<u8>),
        external_account: Option<&ExternalAccountKey>,
        client: Client,
    ) -> Result<(Account, AccountCredentials), Error> {
        let payload = NewAccountPayload {
            new_account: account,
            external_account_binding: external_account
                .map(|external| {
                    JoseJson::new(
                        Some(&Jwk::new(&key.inner.public_key())),
                        external.header(None, &client.directory.new_account),
                        external,
                    )
                })
                .transpose()?,
        };

        let rsp = client
            .post(Some(&payload), None, &key, &client.directory.new_account)
            .await?;

        let account_url = rsp
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_owned());

        let _ = Problem::from_response(rsp).await?;
        let id = account_url.ok_or("failed to get account URL")?;
        let credentials = AccountCredentials {
            id: id.clone(),
            key_pkcs8,
            directory: Some(client.directory_url.clone().unwrap_or_default()),
            urls: None,
        };

        Ok((
            Account {
                inner: Arc::new(AccountInner {
                    client: Arc::new(client),
                    key,
                    id,
                }),
            },
            credentials,
        ))
    }
}

/// Private account key used to sign requests.
pub struct Key {
    inner: p384::SecretKey,
    pub(crate) thumb: String,
}

impl Key {
    /// Generate a new ECDSA P-384 key pair and its PKCS#8 encoding.
    #[deprecated(since = "0.1.0", note = "use `generate_pkcs8()` instead")]
    pub fn generate() -> Result<(Self, Vec<u8>), Error> {
        Self::generate_pkcs8()
    }

    /// Generate a new ECDSA P-384 key pair and its PKCS#8 encoding.
    pub fn generate_pkcs8() -> Result<(Self, Vec<u8>), Error> {
        let inner = p384::SecretKey::generate().map_err(|_| Error::Crypto)?;
        let pkcs8 = pkcs8::encode_p384_pkcs8_der(&inner).to_vec();
        Ok((Self::new(inner)?, pkcs8))
    }

    /// Create a key from the given PKCS#8 DER-encoded private key.
    ///
    /// Only P-384 keys are supported. P-256 account keys are rejected so that
    /// the client consistently uses ES384.
    pub fn from_pkcs8_der(pkcs8_der: &[u8]) -> Result<Self, Error> {
        match pkcs8::decode_ec_pkcs8_der(pkcs8_der).map_err(|_| Error::KeyRejected)? {
            EcPrivateKey::P384(inner) => Self::new(inner),
            _ => Err(Error::KeyRejected),
        }
    }

    fn new(inner: p384::SecretKey) -> Result<Self, Error> {
        let thumb = base64::encode(Jwk::thumb_sha256(&inner.public_key())?, base64::Alphabet::UrlNoPadding);
        Ok(Self {
            inner,
            thumb,
        })
    }
}

impl Signer for Key {
    type Signature = Vec<u8>;

    fn header<'n, 'u: 'n, 's: 'u>(&'s self, nonce: Option<&'n str>, url: &'u str) -> Header<'n> {
        debug_assert!(nonce.is_some());
        Header {
            alg: SigningAlgorithm::Es384,
            key: KeyOrKeyId::from_key(&self.inner.public_key()),
            nonce,
            url,
        }
    }

    fn sign(&self, payload: &[u8]) -> Result<Self::Signature, Error> {
        Ok(self.inner.sign(payload).map_err(|_| Error::Crypto)?.to_vec())
    }
}

/// A HMAC key used to link account creation requests to an external account.
///
/// See RFC 8555 section 7.3.4 for more information.
pub struct ExternalAccountKey {
    id: String,
    key_value: Vec<u8>,
}

impl ExternalAccountKey {
    /// Create a new external account key.
    ///
    /// `key_value` must be the raw HMAC key bytes. Decode any base64 or base64url
    /// encoding before passing it in.
    pub fn new(id: String, key_value: &[u8]) -> Self {
        Self {
            id,
            key_value: key_value.to_vec(),
        }
    }
}

impl Signer for ExternalAccountKey {
    type Signature = Vec<u8>;

    fn header<'n, 'u: 'n, 's: 'u>(&'s self, nonce: Option<&'n str>, url: &'u str) -> Header<'n> {
        debug_assert_eq!(nonce, None);
        Header {
            alg: SigningAlgorithm::Hs256,
            key: KeyOrKeyId::KeyId(&self.id),
            nonce,
            url,
        }
    }

    fn sign(&self, payload: &[u8]) -> Result<Self::Signature, Error> {
        let h = Hmac::<Sha256>::mac(&self.key_value, payload);
        Ok(h.as_ref().to_vec())
    }
}
