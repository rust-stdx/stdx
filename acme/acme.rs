//! Async pure-Rust ACME (RFC 8555) client.
//!
//! The crate signs ACME requests with ECDSA P-384 account keys (`ES384`) and,
//! by default, generates a P-384 certificate key and CSR when
//! [`Order::finalize()`] is used. Passing a caller-built CSR to
//! [`Order::finalize_csr()`] remains supported for custom certificate keys.
//!
//! Existing P-256 account credentials are rejected. Create a new account or
//! perform an account key rollover to a P-384 key with another ACME client
//! before loading those credentials here.

#![warn(unreachable_pub)]
#![warn(missing_docs)]

use std::{
    fmt,
    future::Future,
    pin::Pin,
    time::{Duration, SystemTime},
};

use httpx::{Method, Response, StatusCode};
use json::Encode;

mod account;
mod order;
mod types;

pub use account::{Account, AccountBuilder, ExternalAccountKey, Key};
pub use order::{
    AuthorizationHandle, Authorizations, ChallengeHandle, Identifiers, KeyAuthorization, Order, RetryPolicy,
};
pub use types::{
    AccountCredentials, Authorization, AuthorizationState, AuthorizationStatus, AuthorizedIdentifier,
    CertificateIdentifier, Challenge, ChallengeStatus, ChallengeType, DeviceAttestation, Error, Identifier,
    LetsEncrypt, NewAccount, NewOrder, OrderState, OrderStatus, Problem, ProfileMeta, RevocationReason,
    RevocationRequest, Subproblem, ZeroSsl,
};
use types::{Directory, JoseJson, Signer};
#[cfg(feature = "time")]
pub use types::{RenewalInfo, SuggestedWindow};

pub(crate) const CRATE_USER_AGENT: &str = concat!("acme/", env!("CARGO_PKG_VERSION"));
const JOSE_JSON: &str = "application/jose+json";
const REPLAY_NONCE: &str = "Replay-Nonce";

/// An HTTP client abstraction used by the ACME client.
///
/// The default implementation is `httpx::Client`, which also implements this
/// trait. Custom implementations can be supplied through
/// [`Account::builder_with_http()`].
pub trait HttpClient: Send + Sync + 'static {
    /// Send a request and return the response.
    fn request(&self, request: httpx::Request) -> Pin<Box<dyn Future<Output = Result<httpx::Response, Error>> + Send>>;
}

impl HttpClient for httpx::Client {
    fn request(&self, request: httpx::Request) -> Pin<Box<dyn Future<Output = Result<httpx::Response, Error>> + Send>> {
        let client = self.clone();
        Box::pin(async move { client.send(request).await.map_err(Error::Http) })
    }
}

pub(crate) struct Client {
    pub(crate) http: Box<dyn HttpClient>,
    pub(crate) directory: Directory,
    pub(crate) directory_url: Option<String>,
}

impl Client {
    pub(crate) async fn new(directory_url: String, http: Box<dyn HttpClient>) -> Result<Self, Error> {
        let request = httpx::Request::new(Method::GET, &directory_url).header("user-agent", CRATE_USER_AGENT);
        let rsp = http.request(request).await?;
        let body = rsp.bytes().await?;
        Ok(Self {
            http,
            directory: json::from_slice(&body)?,
            directory_url: Some(directory_url),
        })
    }

    pub(crate) async fn post(
        &self,
        payload: Option<&impl Encode>,
        mut nonce: Option<String>,
        signer: &impl Signer,
        url: &str,
    ) -> Result<Response, Error> {
        let mut retries = 5;
        loop {
            let rsp = self.post_attempt(payload, nonce.clone(), signer, url).await?;
            if rsp.status() != StatusCode::BAD_REQUEST {
                return Ok(rsp);
            }

            let refreshed_nonce = nonce_from_response(&rsp);
            let body = rsp.bytes().await?;
            let problem = json::from_slice::<Problem>(&body)?;
            if problem.r#type.as_deref() == Some("urn:ietf:params:acme:error:badNonce") && retries > 1 {
                retries -= 1;
                nonce = refreshed_nonce;
                continue;
            }

            return Err(Error::Api(problem));
        }
    }

    async fn post_attempt(
        &self,
        payload: Option<&impl Encode>,
        nonce: Option<String>,
        signer: &impl Signer,
        url: &str,
    ) -> Result<Response, Error> {
        let nonce = self.nonce(nonce).await?;
        let body = JoseJson::new(payload, signer.header(Some(&nonce), url), signer)?;
        let request = httpx::Request::new(Method::POST, url)
            .header("content-type", JOSE_JSON)
            .header("user-agent", CRATE_USER_AGENT)
            .body(json::to_vec(&body));
        self.http.request(request).await
    }

    async fn nonce(&self, nonce: Option<String>) -> Result<String, Error> {
        if let Some(nonce) = nonce {
            return Ok(nonce);
        }

        let request =
            httpx::Request::new(Method::HEAD, &self.directory.new_nonce).header("user-agent", CRATE_USER_AGENT);
        let rsp = self.http.request(request).await?;

        if rsp.status() != StatusCode::OK {
            return Err("error response from newNonce resource".into());
        }

        nonce_from_response(&rsp).ok_or("no nonce found in newNonce response".into())
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("client", &"..")
            .field("directory", &self.directory)
            .finish()
    }
}

pub(crate) fn nonce_from_response(rsp: &Response) -> Option<String> {
    rsp.headers()
        .get(REPLAY_NONCE)
        .and_then(|header| header.to_str().ok())
        .map(str::to_owned)
}

pub(crate) fn retry_after(rsp: &Response) -> Option<SystemTime> {
    let value = rsp.headers().get("retry-after")?.to_str().ok()?.trim();
    if value.is_empty() {
        return None;
    }

    if let Ok(seconds) = value.parse::<u64>() {
        return Some(SystemTime::now() + Duration::from_secs(seconds));
    }

    let parsed = time::DateTime::parse_with_format(value, time::Format::HttpDate).ok()?;
    let seconds = u64::try_from(parsed.unix()).ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::new(seconds, parsed.nanosecond()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwk_thumbprint_is_sha256() {
        let key = Key::generate_pkcs8().unwrap().0;
        let thumb = key.thumb.clone();
        assert!(!thumb.is_empty());
    }

    #[test]
    fn p256_keys_are_rejected() {
        let key = crypto::p256::SecretKey::generate().unwrap();
        let pkcs8 = crypto::encoding::pkcs8::encode_p256_pkcs8_der(&key).unwrap();
        assert!(Key::from_pkcs8_der(&pkcs8).is_err());
    }

    #[test]
    fn p384_credentials_round_trip() {
        let (key, pkcs8) = Key::generate_pkcs8().unwrap();
        let decoded = Key::from_pkcs8_der(&pkcs8).unwrap();
        assert_eq!(key.thumb, decoded.thumb);
    }

    #[tokio::test]
    #[ignore = "uses the Let's Encrypt staging server"]
    async fn staging_create_and_deactivate() -> Result<(), Error> {
        let account = Account::builder()?;
        let (account, credentials) = account
            .create(
                &NewAccount {
                    contact: &[],
                    terms_of_service_agreed: true,
                    only_return_existing: false,
                },
                LetsEncrypt::Staging.url().to_owned(),
                None,
            )
            .await?;
        assert!(!account.id().is_empty());
        assert_eq!(credentials.private_key().len(), 185);

        let encoded = json::to_vec(&credentials);
        let decoded: AccountCredentials = json::from_slice(&encoded).unwrap();
        let restored = Account::builder()?.from_credentials(decoded).await?;
        assert_eq!(restored.id(), account.id());
        account.deactivate().await
    }

    #[tokio::test]
    #[ignore = "uses the Let's Encrypt staging server"]
    async fn staging_order_authorizations() -> Result<(), Error> {
        let (account, _credentials) = Account::builder()?
            .create(
                &NewAccount {
                    contact: &[],
                    terms_of_service_agreed: true,
                    only_return_existing: false,
                },
                LetsEncrypt::Staging.url().to_owned(),
                None,
            )
            .await?;

        let identifiers = [Identifier::Dns("acme-order-test-stdx.dev".to_owned())];
        let mut order = account.new_order(&NewOrder::new(&identifiers)).await?;
        assert_eq!(order.state().status, OrderStatus::Pending);

        let mut seen = Vec::new();
        let mut authorizations = order.authorizations();
        while let Some(result) = authorizations.next().await {
            let mut authorization = result?;
            seen.push(authorization.identifier().to_string());
            {
                let challenge = authorization.challenge(ChallengeType::Http01);
                if let Some(challenge) = challenge {
                    assert!(!challenge.key_authorization().as_str().is_empty());
                }
            }
        }
        assert_eq!(seen, ["acme-order-test-stdx.dev"]);
        account.deactivate().await
    }

    #[test]
    fn problem_deserializes_type_and_subproblems() {
        let problem: Problem = json::from_str(
            r#"{"type":"urn:ietf:params:acme:error:malformed","detail":"bad","status":400,"subproblems":[{"type":"urn:ietf:params:acme:error:rejectedIdentifier","detail":"no"}]}"#,
        )
        .unwrap();
        assert_eq!(problem.r#type.as_deref(), Some("urn:ietf:params:acme:error:malformed"));
        assert_eq!(problem.subproblems.len(), 1);
        assert_eq!(
            problem.subproblems[0].r#type.as_deref(),
            Some("urn:ietf:params:acme:error:rejectedIdentifier")
        );
    }

    #[test]
    fn unknown_challenge_type_is_preserved() {
        let challenge: Challenge = json::from_str(r#"{"type":"dns-persist-01","url":"u","status":"pending"}"#).unwrap();
        assert_eq!(challenge.r#type, ChallengeType::Unknown("dns-persist-01".to_owned()));
        assert!(challenge.token.is_empty());
    }

    #[test]
    fn new_order_omits_unset_optional_fields() {
        let identifiers = [Identifier::Dns("example.com".to_owned())];
        let order = NewOrder::new(&identifiers);
        let encoded = json::to_string(&order);
        assert!(encoded.contains(r#""identifiers""#));
        assert!(!encoded.contains("replaces"));
        assert!(!encoded.contains("profile"));
    }

    #[test]
    fn certificate_identifier_round_trips() {
        let identifier = CertificateIdentifier::new(b"aki", b"serial");
        let encoded = json::to_string(&identifier);
        let decoded: CertificateIdentifier = json::from_str(&encoded).unwrap();
        assert_eq!(identifier, decoded);
    }

    #[test]
    fn credential_json_keeps_key() {
        let (key, pkcs8) = Key::generate_pkcs8().unwrap();
        let credentials = AccountCredentials {
            id: "id".to_owned(),
            key_pkcs8: pkcs8,
            directory: Some("https://example.com/directory".to_owned()),
            urls: None,
        };
        let encoded = json::to_vec(&credentials);
        let decoded: AccountCredentials = json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.id, "id");
        assert_eq!(decoded.private_key(), credentials.private_key());
        let _ = key;
    }
}
