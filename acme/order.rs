use std::{
    borrow::Cow,
    fmt,
    ops::{ControlFlow, Deref},
    slice,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use crypto::{Hasher, p384, sha2::Sha256};
use json::Encode;

use crate::{
    account::AccountInner,
    nonce_from_response, retry_after,
    types::{
        Authorization, AuthorizationState, AuthorizationStatus, AuthorizedIdentifier, Challenge, ChallengeStatus,
        ChallengeType, DeviceAttestation, Empty, Error, FinalizeRequest, Identifier, OrderState, OrderStatus, Problem,
    },
};

/// An ACME order as described in RFC 8555 (section 7.1.3)
///
/// An order is created from an [`Account`](crate::Account) by calling
/// [`Account::new_order()`](crate::Account::new_order()). The [`Order`] type
/// represents the stable identity of an order, while the [`Order::state()`]
/// method gives access to the current state of the order according to the
/// server.
///
/// <https://datatracker.ietf.org/doc/html/rfc8555#section-7.1.3>
pub struct Order {
    pub(crate) account: Arc<AccountInner>,
    pub(crate) nonce: Option<String>,
    pub(crate) retry_after: Option<SystemTime>,
    pub(crate) state: OrderState,
    pub(crate) url: String,
}

impl Order {
    /// Retrieve the authorizations for this order.
    pub fn authorizations(&mut self) -> Authorizations<'_> {
        Authorizations {
            inner: AuthStream {
                iter: self.state.authorizations.iter_mut(),
                nonce: &mut self.nonce,
                account: &self.account,
            },
        }
    }

    /// Generate a P-384 CSR for the order's identifiers and request
    /// finalization.
    ///
    /// Returns the generated ECDSA P-384 private key serialized as PEM. After
    /// this succeeds, call [`Order::certificate()`] to retrieve the
    /// certificate chain.
    pub async fn finalize(&mut self) -> Result<String, Error> {
        enum OwnedSan {
            Dns(String),
            Ip(std::net::IpAddr),
        }

        let names = {
            let mut names = Vec::with_capacity(self.state.authorizations.len());
            let mut identifiers = self.identifiers();
            while let Some(result) = identifiers.next().await {
                let identifier = result?;
                match identifier.identifier {
                    Identifier::Dns(dns) => {
                        let name = if identifier.wildcard {
                            format!("*.{dns}")
                        } else {
                            dns.clone()
                        };
                        names.push(OwnedSan::Dns(name));
                    }
                    Identifier::Ip(address) => names.push(OwnedSan::Ip(*address)),
                    _ => return Err(Error::Unsupported("certificate identifier type")),
                }
            }
            names
        };

        let sans: Vec<crypto::encoding::csr::SubjectAltName<'_>> = names
            .iter()
            .map(|name| match name {
                OwnedSan::Dns(name) => crypto::encoding::csr::SubjectAltName::Dns(name),
                OwnedSan::Ip(address) => crypto::encoding::csr::SubjectAltName::Ip(*address),
            })
            .collect();
        let key = p384::SecretKey::generate().map_err(|_| Error::Crypto)?;
        let csr = crypto::encoding::csr::encode_p384_csr_with_sans(&key, &sans)?;
        self.finalize_csr(&csr).await?;

        let pkcs8 = crypto::encoding::pkcs8::encode_p384_pkcs8_der(&key);
        let pem = crypto::encoding::pem::encode(&[crypto::encoding::pem::Block {
            r#type: "PRIVATE KEY",
            headers: crypto::encoding::pem::Headers::new(),
            contents: pkcs8.to_vec(),
        }]);
        String::from_utf8(pem).map_err(|_| Error::Str("failed to encode private key as PEM"))
    }

    /// Request a certificate from the given Certificate Signing Request (CSR).
    pub async fn finalize_csr(&mut self, csr_der: &[u8]) -> Result<(), Error> {
        let rsp = self
            .account
            .post(Some(&FinalizeRequest::new(csr_der)), self.nonce.take(), &self.state.finalize)
            .await?;

        self.nonce = nonce_from_response(&rsp);
        self.state = Problem::check::<OrderState>(rsp).await?;
        Ok(())
    }

    /// Get the certificate for this order.
    pub async fn certificate(&mut self) -> Result<Option<String>, Error> {
        if matches!(self.state.status, OrderStatus::Processing) {
            let rsp = self.account.post(None::<&Empty>, self.nonce.take(), &self.url).await?;
            self.nonce = nonce_from_response(&rsp);
            self.state = Problem::check::<OrderState>(rsp).await?;
        }

        if let Some(error) = &self.state.error {
            return Err(Error::Api(error.clone()));
        } else if self.state.status == OrderStatus::Processing {
            return Ok(None);
        } else if self.state.status != OrderStatus::Valid {
            return Err(Error::Str("invalid order state"));
        }

        let cert_url = match &self.state.certificate {
            Some(cert_url) => cert_url,
            None => return Err(Error::Str("no certificate URL found")),
        };

        let rsp = self.account.post(None::<&Empty>, self.nonce.take(), cert_url).await?;
        let body = Problem::from_response(rsp).await?;
        Ok(Some(
            String::from_utf8(body).map_err(|_| "unable to decode certificate as UTF-8")?,
        ))
    }

    /// Yield the order's identifiers, fetching authorization state if needed.
    pub fn identifiers(&mut self) -> Identifiers<'_> {
        Identifiers {
            inner: AuthStream {
                iter: self.state.authorizations.iter_mut(),
                nonce: &mut self.nonce,
                account: &self.account,
            },
        }
    }

    /// Poll the order until it is ready or invalid.
    pub async fn poll_ready(&mut self, retries: &RetryPolicy) -> Result<OrderStatus, Error> {
        let mut retrying = retries.state();
        self.retry_after = None;
        loop {
            if let ControlFlow::Break(err) = retrying.wait(self.retry_after.take()).await {
                return Err(err);
            }

            let state = self.refresh().await?;
            if let Some(error) = &state.error {
                return Err(Error::Api(error.clone()));
            } else if let OrderStatus::Ready | OrderStatus::Invalid = state.status {
                return Ok(state.status);
            }
        }
    }

    /// Poll the order until its certificate is available.
    pub async fn poll_certificate(&mut self, retries: &RetryPolicy) -> Result<String, Error> {
        let mut retrying = retries.state();
        self.retry_after = None;
        loop {
            if let ControlFlow::Break(err) = retrying.wait(self.retry_after.take()).await {
                return Err(err);
            }

            match self.certificate().await? {
                Some(certificate) => return Ok(certificate),
                None => continue,
            }
        }
    }

    /// Refresh the current state of the order.
    pub async fn refresh(&mut self) -> Result<&OrderState, Error> {
        let rsp = self.account.post(None::<&Empty>, self.nonce.take(), &self.url).await?;

        self.nonce = nonce_from_response(&rsp);
        self.retry_after = retry_after(&rsp);
        self.state = Problem::check::<OrderState>(rsp).await?;
        Ok(&self.state)
    }

    /// Extract the URL and last known state from the order.
    pub fn into_parts(self) -> (String, OrderState) {
        (self.url, self.state)
    }

    /// Get the last known state of the order.
    pub fn state(&mut self) -> &OrderState {
        &self.state
    }

    /// Get the URL of the order.
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// A stream-like interface that yields an [`Order`]'s authorizations.
pub struct Authorizations<'a> {
    inner: AuthStream<'a>,
}

impl Authorizations<'_> {
    /// Yield the next [`AuthorizationHandle`], fetching its state if needed.
    pub async fn next(&mut self) -> Option<Result<AuthorizationHandle<'_>, Error>> {
        let (url, state) = match self.inner.next().await? {
            Ok((url, state)) => (url, state),
            Err(error) => return Some(Err(error)),
        };

        Some(Ok(AuthorizationHandle {
            state,
            url,
            nonce: self.inner.nonce,
            account: self.inner.account,
        }))
    }
}

/// A stream-like interface that yields an [`Order`]'s identifiers.
pub struct Identifiers<'a> {
    inner: AuthStream<'a>,
}

impl<'a> Identifiers<'a> {
    /// Yield the next [`AuthorizedIdentifier`], fetching the authorization's
    /// state if needed.
    pub async fn next(&mut self) -> Option<Result<AuthorizedIdentifier<'a>, Error>> {
        Some(match self.inner.next().await? {
            Ok((_, state)) => Ok(state.identifier()),
            Err(error) => Err(error),
        })
    }
}

struct AuthStream<'a> {
    iter: slice::IterMut<'a, Authorization>,
    nonce: &'a mut Option<String>,
    account: &'a AccountInner,
}

impl<'a> AuthStream<'a> {
    async fn next(&mut self) -> Option<Result<(&'a str, &'a mut AuthorizationState), Error>> {
        let authorization = self.iter.next()?;
        if authorization.state.is_none() {
            match self.account.get(self.nonce, &authorization.url).await {
                Ok(state) => authorization.state = Some(state),
                Err(error) => return Some(Err(error)),
            }
        }

        let state = authorization.state.as_mut().expect("state was just populated");
        Some(Ok((&authorization.url, state)))
    }
}

/// A handle to an ACME authorization.
pub struct AuthorizationHandle<'a> {
    state: &'a mut AuthorizationState,
    url: &'a str,
    nonce: &'a mut Option<String>,
    account: &'a AccountInner,
}

impl<'a> AuthorizationHandle<'a> {
    /// Refresh the current state of the authorization.
    pub async fn refresh(&mut self) -> Result<&AuthorizationState, Error> {
        let rsp = self.account.post(None::<&Empty>, self.nonce.take(), self.url).await?;

        *self.nonce = nonce_from_response(&rsp);
        *self.state = Problem::check::<AuthorizationState>(rsp).await?;
        Ok(self.state)
    }

    /// Deactivate a pending or valid authorization.
    pub async fn deactivate(&mut self) -> Result<&AuthorizationState, Error> {
        if !matches!(self.state.status, AuthorizationStatus::Pending | AuthorizationStatus::Valid) {
            return Err(Error::Other("authorization not pending or valid".into()));
        }

        #[derive(Encode)]
        struct DeactivateRequest {
            status: AuthorizationStatus,
        }

        let rsp = self
            .account
            .post(
                Some(&DeactivateRequest {
                    status: AuthorizationStatus::Deactivated,
                }),
                self.nonce.take(),
                self.url,
            )
            .await?;

        *self.nonce = nonce_from_response(&rsp);
        *self.state = Problem::check::<AuthorizationState>(rsp).await?;
        match self.state.status {
            AuthorizationStatus::Deactivated => Ok(self.state),
            _ => Err(Error::Other("authorization was not deactivated by ACME server".into())),
        }
    }

    /// Get a [`ChallengeHandle`] for the given challenge type.
    pub fn challenge(&'a mut self, r#type: ChallengeType) -> Option<ChallengeHandle<'a>> {
        let challenge = self
            .state
            .challenges
            .iter()
            .find(|challenge| challenge.r#type == r#type)?;
        Some(ChallengeHandle {
            identifier: self.state.identifier(),
            challenge,
            nonce: self.nonce,
            account: self.account,
        })
    }

    /// Get the URL of the authorization.
    pub fn url(&self) -> &str {
        self.url
    }
}

impl Deref for AuthorizationHandle<'_> {
    type Target = AuthorizationState;

    fn deref(&self) -> &Self::Target {
        self.state
    }
}

/// A handle to an ACME challenge.
pub struct ChallengeHandle<'a> {
    identifier: AuthorizedIdentifier<'a>,
    challenge: &'a Challenge,
    nonce: &'a mut Option<String>,
    account: &'a AccountInner,
}

impl ChallengeHandle<'_> {
    /// Notify the server that the challenge is ready to be completed.
    pub async fn set_ready(&mut self) -> Result<(), Error> {
        let rsp = self
            .account
            .post(Some(&Empty {}), self.nonce.take(), &self.challenge.url)
            .await?;

        *self.nonce = nonce_from_response(&rsp);
        let response = Problem::check::<Challenge>(rsp).await?;
        match response.error {
            Some(details) => Err(Error::Api(details)),
            None => Ok(()),
        }
    }

    /// Send a device attestation for a `device-attest-01` challenge.
    pub async fn send_device_attestation(&mut self, payload: &DeviceAttestation<'_>) -> Result<ChallengeStatus, Error> {
        if self.challenge.r#type != ChallengeType::DeviceAttest01 {
            return Err(Error::Str("challenge type should be device-attest-01"));
        }

        #[derive(Encode)]
        #[json(rename_all = "camelCase")]
        struct DeviceAttestationBase64<'a> {
            att_obj: Cow<'a, str>,
        }

        let payload = DeviceAttestationBase64 {
            att_obj: Cow::Owned(base64::encode(&payload.att_obj, base64::Alphabet::UrlNoPadding)),
        };

        let rsp = self
            .account
            .post(Some(&payload), self.nonce.take(), &self.challenge.url)
            .await?;

        *self.nonce = nonce_from_response(&rsp);
        let response = Problem::check::<Challenge>(rsp).await?;
        match response.error {
            Some(details) => Err(Error::Api(details)),
            None => Ok(response.status),
        }
    }

    /// Create a [`KeyAuthorization`] for this challenge.
    pub fn key_authorization(&self) -> KeyAuthorization {
        KeyAuthorization::new(self.challenge, &self.account.key)
    }

    /// The identifier for this challenge's authorization.
    pub fn identifier(&self) -> &AuthorizedIdentifier<'_> {
        &self.identifier
    }
}

impl Deref for ChallengeHandle<'_> {
    type Target = Challenge;

    fn deref(&self) -> &Self::Target {
        self.challenge
    }
}

/// The response value to use for challenge responses.
///
/// <https://datatracker.ietf.org/doc/html/rfc8555#section-8.1>
pub struct KeyAuthorization(String);

impl KeyAuthorization {
    fn new(challenge: &Challenge, key: &crate::Key) -> Self {
        Self(format!("{}.{}", challenge.token, key.thumb))
    }

    /// Get the key authorization value, used for HTTP-01 challenges.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Get the SHA-256 digest of the key authorization, used for TLS-ALPN-01.
    pub fn digest(&self) -> impl AsRef<[u8]> {
        let hash = Sha256::hash(self.0.as_bytes());
        let mut out = [0u8; 32];
        out.copy_from_slice(&hash.as_ref()[..32]);
        out
    }

    /// Get the base64url-encoded SHA-256 digest, used for DNS-01 challenges.
    pub fn dns_value(&self) -> String {
        base64::encode(self.digest().as_ref(), base64::Alphabet::UrlNoPadding)
    }
}

impl fmt::Debug for KeyAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("KeyAuthorization").finish()
    }
}

/// A policy for retrying API requests.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    delay: Duration,
    backoff: f32,
    timeout: Duration,
}

impl RetryPolicy {
    /// The default policy: 250ms initial delay, 2x backoff, 30s timeout.
    pub const fn new() -> Self {
        Self {
            delay: Duration::from_millis(250),
            backoff: 2.0,
            timeout: Duration::from_secs(30),
        }
    }

    /// Set the initial delay.
    pub const fn initial_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Set the backoff factor.
    pub const fn backoff(mut self, backoff: f32) -> Self {
        self.backoff = backoff;
        self
    }

    /// Set the timeout for retries.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn state(&self) -> RetryState {
        RetryState {
            delay: self.delay,
            backoff: self.backoff,
            deadline: Instant::now() + self.timeout,
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::new()
    }
}

struct RetryState {
    delay: Duration,
    backoff: f32,
    deadline: Instant,
}

impl RetryState {
    async fn wait(&mut self, suggested: Option<SystemTime>) -> ControlFlow<Error, ()> {
        let now = Instant::now();
        if now >= self.deadline {
            return ControlFlow::Break(Error::Timeout(suggested));
        }

        let mut delay = self.delay;
        if let Some(suggested) = suggested {
            let suggested = suggested.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO);
            delay = delay.max(suggested);
        }
        if now + delay > self.deadline {
            return ControlFlow::Break(Error::Timeout(Some(SystemTime::now() + (self.deadline - now))));
        }

        tokio::time::sleep(delay).await;
        self.delay = Duration::from_secs_f32(self.delay.as_secs_f32() * self.backoff);
        ControlFlow::Continue(())
    }
}
