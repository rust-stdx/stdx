use std::{
    borrow::Cow,
    fmt::{self, Write as _},
    net::IpAddr,
};

use crypto::{Hasher, p384::PublicKey, sha2::Sha256};
use httpx::Response;
use json::{DecodeOwned, Encode};
use thiserror::Error;

/// Error type for the ACME client
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// An JSON problem as returned by the ACME server
    ///
    /// RFC 8555 uses problem documents as described in RFC 7807.
    #[error(transparent)]
    Api(#[from] Problem),
    /// Failed from cryptographic operations
    #[error("cryptographic operation failed")]
    Crypto,
    /// Failed to instantiate a private key
    #[error("invalid key bytes")]
    KeyRejected,
    /// HTTP request failure
    #[error("HTTP request failure: {0}")]
    Http(#[from] httpx::Error),
    /// Failed to (de)serialize a JSON object
    #[error("failed to (de)serialize JSON: {0}")]
    Json(#[from] json::Error),
    /// Failed to build or encode a certificate signing request
    #[error("certificate signing request failed: {0}")]
    Csr(#[from] crypto::encoding::CsrError),
    /// Timed out while waiting for the server to update [`OrderStatus`]
    ///
    /// If `Some`, the nested `SystemTime` indicates when the server suggests
    /// to poll next.
    #[error("timed out waiting for an order update")]
    Timeout(Option<std::time::SystemTime>),
    /// ACME server does not support a requested feature
    #[error("ACME server does not support: {0}")]
    Unsupported(&'static str),
    /// Other kind of error
    #[error(transparent)]
    Other(Box<dyn std::error::Error + Send + Sync + 'static>),
    /// Miscellaneous errors
    #[error("missing data: {0}")]
    Str(&'static str),
}

impl From<&'static str> for Error {
    fn from(value: &'static str) -> Self {
        Self::Str(value)
    }
}

/// ACME account credentials
///
/// This opaque type contains the account ID, the private key data and the
/// server URLs from the relevant ACME server. This can be used to serialize
/// the account credentials to a file or secret manager and restore the
/// account from persistent storage.
#[must_use]
#[derive(json::Decode, json::Encode, Clone)]
pub struct AccountCredentials {
    pub(crate) id: String,
    /// Stored in DER, serialized as base64url
    #[json(with = "pkcs8_base64")]
    pub(crate) key_pkcs8: Vec<u8>,
    pub(crate) directory: Option<String>,
    /// We never serialize `urls` by default, but we support deserializing them
    /// in order to support serialized data from older versions of the library.
    #[json(skip_serializing_if = "Option::is_none")]
    pub(crate) urls: Option<Directory>,
}

impl AccountCredentials {
    /// The account's private key in PKCS#8 DER encoding.
    pub fn private_key(&self) -> &[u8] {
        &self.key_pkcs8
    }
}

mod pkcs8_base64 {
    use json::{Decoder, Encoder, Error, Result, Write};

    pub(crate) fn serialize<W: Write>(
        key_pkcs8: &Vec<u8>,
        encoder: &mut Encoder<W>,
    ) -> core::result::Result<(), W::Error> {
        encoder.string(&base64::encode(key_pkcs8, base64::Alphabet::UrlNoPadding))
    }

    pub(crate) fn deserialize<'a>(decoder: &mut Decoder<'a>) -> Result<Vec<u8>> {
        let text = decoder.decode_str()?;
        base64::decode(text, base64::Alphabet::UrlNoPadding)
            .map_err(|_| Error::message("invalid base64 private key", decoder.position()))
    }
}

/// An RFC 7807 problem document as returned by the ACME server
#[derive(Clone, Debug, json::Decode)]
#[json(rename_all = "camelCase")]
pub struct Problem {
    /// One of an enumerated list of problem types
    ///
    /// See <https://datatracker.ietf.org/doc/html/rfc8555#section-6.7>
    #[json(rename = "type")]
    pub r#type: Option<String>,
    /// A human-readable explanation of the problem
    pub detail: Option<String>,
    /// The HTTP status code returned for this response
    pub status: Option<u16>,
    /// Subproblems returned by the server
    #[json(default)]
    pub subproblems: Vec<Subproblem>,
}

impl Problem {
    pub(crate) async fn check<T: DecodeOwned>(rsp: Response) -> Result<T, Error> {
        let body = Self::from_response(rsp).await?;
        Ok(T::decode_owned(&body)?)
    }

    pub(crate) async fn from_response(rsp: Response) -> Result<Vec<u8>, Error> {
        let status = rsp.status();
        let body = rsp.bytes().await?;

        if status.is_informational() || status.is_success() || status.is_redirection() {
            return Ok(body.to_vec());
        }

        Err(json::from_slice::<Problem>(&body)?.into())
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("API error")?;
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }

        if let Some(r#type) = &self.r#type {
            write!(f, " ({})", r#type)?;
        }

        if !self.subproblems.is_empty() {
            write!(f, ": {} subproblems: ", self.subproblems.len())?;
            for (index, subproblem) in self.subproblems.iter().enumerate() {
                if index != 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{subproblem}")?;
            }
        }

        Ok(())
    }
}

impl core::error::Error for Problem {}

/// An RFC 8555 subproblem document contained within a problem
#[derive(Clone, Debug, json::Decode)]
pub struct Subproblem {
    /// The identifier associated with this problem
    pub identifier: Option<Identifier>,
    /// One of an enumerated list of problem types
    #[json(rename = "type")]
    pub r#type: Option<String>,
    /// A human-readable explanation of the problem
    pub detail: Option<String>,
}

impl fmt::Display for Subproblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(identifier) = &self.identifier {
            write!(f, "{identifier}: ")?;
        }
        if let Some(detail) = &self.detail {
            f.write_str(detail)?;
        } else {
            f.write_str("subproblem")?;
        }
        if let Some(r#type) = &self.r#type {
            write!(f, " ({})", r#type)?;
        }
        Ok(())
    }
}

#[derive(Debug, json::Encode)]
pub(crate) struct FinalizeRequest {
    csr: String,
}

impl FinalizeRequest {
    pub(crate) fn new(csr_der: &[u8]) -> Self {
        Self {
            csr: base64::encode(csr_der, base64::Alphabet::UrlNoPadding),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Header<'a> {
    pub(crate) alg: SigningAlgorithm,
    pub(crate) key: KeyOrKeyId<'a>,
    pub(crate) nonce: Option<&'a str>,
    pub(crate) url: &'a str,
}

impl Encode for Header<'_> {
    fn encode<W: json::Write>(&self, encoder: &mut json::Encoder<W>) -> core::result::Result<(), W::Error> {
        encoder.begin_object()?;
        encoder.comma(true)?;
        encoder.key("alg")?;
        self.alg.encode(encoder)?;
        match &self.key {
            KeyOrKeyId::Key(jwk) => {
                encoder.comma(false)?;
                encoder.key("jwk")?;
                jwk.encode(encoder)?;
            }
            KeyOrKeyId::KeyId(kid) => {
                encoder.comma(false)?;
                encoder.key("kid")?;
                encoder.string(kid)?;
            }
        }
        if let Some(nonce) = self.nonce {
            encoder.comma(false)?;
            encoder.key("nonce")?;
            encoder.string(nonce)?;
        }
        encoder.comma(false)?;
        encoder.key("url")?;
        encoder.string(self.url)?;
        encoder.end_object()
    }
}

#[derive(Debug)]
pub(crate) enum KeyOrKeyId<'a> {
    Key(Jwk),
    KeyId(&'a str),
}

impl<'a> KeyOrKeyId<'a> {
    pub(crate) fn from_key(key: &PublicKey) -> KeyOrKeyId<'static> {
        KeyOrKeyId::Key(Jwk::new(key))
    }
}

/// The algorithms the client can use for JWS signing.
#[derive(Clone, Copy, Debug, json::Encode)]
#[json(rename_all = "UPPERCASE")]
pub(crate) enum SigningAlgorithm {
    /// ECDSA using P-384 and SHA-384
    Es384,
    /// HMAC with SHA-256
    Hs256,
}

#[derive(Debug, json::Encode)]
pub(crate) struct Jwk {
    alg: SigningAlgorithm,
    crv: &'static str,
    kty: &'static str,
    #[json(rename = "use")]
    r#use: &'static str,
    x: String,
    y: String,
}

impl Jwk {
    pub(crate) fn new(key: &PublicKey) -> Self {
        let (x, y) = key.x_y();
        Self {
            alg: SigningAlgorithm::Es384,
            crv: "P-384",
            kty: "EC",
            r#use: "sig",
            x: base64::encode(x, base64::Alphabet::UrlNoPadding),
            y: base64::encode(y, base64::Alphabet::UrlNoPadding),
        }
    }

    pub(crate) fn thumb_sha256(key: &PublicKey) -> Result<[u8; 32], json::Error> {
        let jwk = Self::new(key);
        let hash = Sha256::hash(&json::to_vec(&JwkThumb {
            crv: jwk.crv,
            kty: jwk.kty,
            x: &jwk.x,
            y: &jwk.y,
        }));
        let mut out = [0u8; 32];
        out.copy_from_slice(&hash.as_ref()[..32]);
        Ok(out)
    }
}

#[derive(Debug, json::Encode)]
struct JwkThumb<'a> {
    crv: &'a str,
    kty: &'a str,
    x: &'a str,
    y: &'a str,
}

/// An ACME challenge as described in RFC 8555 (section 7.1.5)
///
/// <https://datatracker.ietf.org/doc/html/rfc8555#section-7.1.5>
#[derive(Debug, json::Decode)]
pub struct Challenge {
    /// Type of challenge
    #[json(rename = "type")]
    pub r#type: ChallengeType,
    /// Challenge identifier
    pub url: String,
    /// Token for this challenge
    ///
    /// Unknown `ChallengeType` instances may omit this field, leaving it empty.
    #[json(default)]
    pub token: String,
    /// Current status
    pub status: ChallengeStatus,
    /// Potential error state
    pub error: Option<Problem>,
}

/// Contents of an ACME order as described in RFC 8555 (section 7.1.3)
///
/// The order identity will usually be represented by an [`Order`](crate::Order).
///
/// <https://datatracker.ietf.org/doc/html/rfc8555#section-7.1.3>
#[derive(Debug, json::Decode)]
#[json(rename_all = "camelCase")]
pub struct OrderState {
    /// Current status
    pub status: OrderStatus,
    /// Authorizations for this order.
    pub authorizations: Vec<Authorization>,
    /// Potential error state
    pub error: Option<Problem>,
    /// A finalization URL, to be used once status becomes `Ready`
    pub finalize: String,
    /// The certificate URL, which becomes available after finalization
    pub certificate: Option<String>,
    /// The certificate that this order is replacing, if any
    #[json(default)]
    pub replaces: Option<CertificateIdentifier>,
    /// The profile to be used for the order
    #[json(default)]
    pub profile: Option<String>,
}

/// A wrapper for [`AuthorizationState`] as held in the [`OrderState`]
#[derive(Debug)]
pub struct Authorization {
    /// URL for this authorization
    pub url: String,
    /// Current state of the authorization
    ///
    /// This starts out as `None` when the [`OrderState`] is first deserialized.
    pub state: Option<AuthorizationState>,
}

impl<'a> json::Decode<'a> for Authorization {
    fn decode(decoder: &mut json::Decoder<'a>) -> json::Result<Self> {
        Ok(Self {
            url: decoder.decode_string()?.to_owned(),
            state: None,
        })
    }
}

/// Input data for [`Order`](crate::Order) creation
#[derive(Debug)]
pub struct NewOrder<'a> {
    pub(crate) replaces: Option<CertificateIdentifier>,
    pub(crate) identifiers: &'a [Identifier],
    pub(crate) profile: Option<&'a str>,
}

impl<'a> NewOrder<'a> {
    /// Prepare to create a new order for the given identifiers
    pub fn new(identifiers: &'a [Identifier]) -> Self {
        Self {
            replaces: None,
            identifiers,
            profile: None,
        }
    }

    /// Indicate that the new order replaces a previously issued certificate
    pub fn replaces(mut self, replaces: CertificateIdentifier) -> Self {
        self.replaces = Some(replaces);
        self
    }

    /// Set the profile to be used for the order
    pub fn profile(mut self, profile: &'a str) -> Self {
        self.profile = Some(profile);
        self
    }

    /// Identifiers to be included in the order
    pub fn identifiers(&self) -> &[Identifier] {
        self.identifiers
    }
}

impl Encode for NewOrder<'_> {
    fn encode<W: json::Write>(&self, encoder: &mut json::Encoder<W>) -> core::result::Result<(), W::Error> {
        encoder.begin_object()?;
        let mut first = true;
        if let Some(replaces) = &self.replaces {
            encoder.comma(first)?;
            first = false;
            encoder.key("replaces")?;
            replaces.encode(encoder)?;
        }
        encoder.comma(first)?;
        first = false;
        encoder.key("identifiers")?;
        self.identifiers.encode(encoder)?;
        if let Some(profile) = self.profile {
            encoder.comma(first)?;
            encoder.key("profile")?;
            encoder.string(profile)?;
        }
        encoder.end_object()
    }
}

/// Payload for a certificate revocation request
#[derive(Debug)]
pub struct RevocationRequest<'a> {
    /// The certificate to revoke
    pub certificate: &'a [u8],
    /// Reason for revocation
    pub reason: Option<RevocationReason>,
}

impl Encode for RevocationRequest<'_> {
    fn encode<W: json::Write>(&self, encoder: &mut json::Encoder<W>) -> core::result::Result<(), W::Error> {
        encoder.begin_object()?;
        encoder.comma(true)?;
        encoder.key("certificate")?;
        encoder.string(&base64::encode(self.certificate, base64::Alphabet::UrlNoPadding))?;
        if let Some(reason) = &self.reason {
            encoder.comma(false)?;
            encoder.key("reason")?;
            reason.encode(encoder)?;
        }
        encoder.end_object()
    }
}

/// The reason for a certificate revocation
/// Defined in <https://datatracker.ietf.org/doc/html/rfc5280#section-5.3.1>
#[allow(missing_docs)]
#[derive(Debug, Clone)]
#[repr(u8)]
pub enum RevocationReason {
    Unspecified = 0,
    KeyCompromise = 1,
    CaCompromise = 2,
    AffiliationChanged = 3,
    Superseded = 4,
    CessationOfOperation = 5,
    CertificateHold = 6,
    RemoveFromCrl = 8,
    PrivilegeWithdrawn = 9,
    AaCompromise = 10,
}

impl Encode for RevocationReason {
    fn encode<W: json::Write>(&self, encoder: &mut json::Encoder<W>) -> core::result::Result<(), W::Error> {
        encoder.u64(self.clone() as u64)
    }
}

pub(crate) struct NewAccountPayload<'a> {
    pub(crate) new_account: &'a NewAccount<'a>,
    pub(crate) external_account_binding: Option<JoseJson>,
}

impl Encode for NewAccountPayload<'_> {
    fn encode<W: json::Write>(&self, encoder: &mut json::Encoder<W>) -> core::result::Result<(), W::Error> {
        encoder.begin_object()?;
        encoder.comma(true)?;
        encoder.key("contact")?;
        self.new_account.contact.encode(encoder)?;
        encoder.comma(false)?;
        encoder.key("termsOfServiceAgreed")?;
        self.new_account.terms_of_service_agreed.encode(encoder)?;
        if self.new_account.only_return_existing {
            encoder.comma(false)?;
            encoder.key("onlyReturnExisting")?;
            encoder.boolean(true)?;
        }
        if let Some(external) = &self.external_account_binding {
            encoder.comma(false)?;
            encoder.key("externalAccountBinding")?;
            external.encode(encoder)?;
        }
        encoder.end_object()
    }
}

/// Input data for [`Account`](crate::Account) creation
#[derive(Debug, json::Encode)]
#[json(rename_all = "camelCase")]
pub struct NewAccount<'a> {
    /// A list of contact URIs (like `mailto:info@example.com`)
    pub contact: &'a [&'a str],
    /// Whether you agree to the terms of service
    pub terms_of_service_agreed: bool,
    /// Set to `true` in order to retrieve an existing account
    #[json(skip_serializing_if = "is_false")]
    pub only_return_existing: bool,
}

const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, json::Decode, json::Encode)]
#[json(rename_all = "camelCase")]
pub(crate) struct Directory {
    pub(crate) new_nonce: String,
    pub(crate) new_account: String,
    pub(crate) new_order: String,
    pub(crate) new_authz: Option<String>,
    pub(crate) revoke_cert: Option<String>,
    pub(crate) key_change: Option<String>,
    pub(crate) renewal_info: Option<String>,
    #[json(default)]
    pub(crate) meta: Meta,
}

#[derive(Debug, Clone, Default, json::Decode, json::Encode)]
pub(crate) struct Meta {
    #[json(default)]
    pub(crate) profiles: std::collections::BTreeMap<String, String>,
}

/// Profile meta information from the server directory
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug)]
pub struct ProfileMeta<'a> {
    pub name: &'a str,
    pub description: &'a str,
}

#[derive(json::Encode)]
pub(crate) struct JoseJson {
    pub(crate) protected: String,
    pub(crate) payload: String,
    pub(crate) signature: String,
}

impl JoseJson {
    pub(crate) fn new(
        payload: Option<&impl Encode>,
        protected: Header<'_>,
        signer: &impl Signer,
    ) -> Result<Self, Error> {
        let protected = base64(&protected)?;
        let payload = match payload {
            Some(data) => base64(data)?,
            None => String::new(),
        };

        let combined = format!("{protected}.{payload}");
        let signature = signer.sign(combined.as_bytes())?;
        Ok(Self {
            protected,
            payload,
            signature: base64::encode(signature.as_ref(), base64::Alphabet::UrlNoPadding),
        })
    }
}

pub(crate) trait Signer {
    type Signature: AsRef<[u8]>;

    fn header<'n, 'u: 'n, 's: 'u>(&'s self, nonce: Option<&'n str>, url: &'u str) -> Header<'n>;

    fn sign(&self, payload: &[u8]) -> Result<Self::Signature, Error>;
}

fn base64(data: &impl Encode) -> Result<String, json::Error> {
    let json_data = json::to_vec(data);
    Ok(base64::encode(&json_data, base64::Alphabet::UrlNoPadding))
}

/// An ACME authorization as described in RFC 8555 (section 7.1.4)
#[derive(Debug, json::Decode)]
#[json(rename_all = "camelCase")]
pub struct AuthorizationState {
    /// The identifier that the account is authorized to represent
    pub identifier: Identifier,
    /// Current state of the authorization
    pub status: AuthorizationStatus,
    /// Possible challenges for the authorization
    pub challenges: Vec<Challenge>,
    /// Whether the identifier represents a wildcard domain name
    #[json(default)]
    pub wildcard: bool,
}

impl AuthorizationState {
    /// Creates an [`AuthorizedIdentifier`] for the identifier in this
    /// authorization.
    pub fn identifier(&self) -> AuthorizedIdentifier<'_> {
        self.identifier.authorized(self.wildcard)
    }
}

/// Status for an [`AuthorizationState`]
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, json::Decode, json::Encode, Eq, PartialEq)]
#[json(rename_all = "camelCase")]
pub enum AuthorizationStatus {
    Pending,
    Valid,
    Invalid,
    Revoked,
    Expired,
    Deactivated,
}

/// Represent an identifier in an ACME [`Order`](crate::Order)
#[allow(missing_docs)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Identifier {
    Dns(String),
    /// An IP address (IPv4 or IPv6) identifier
    Ip(IpAddr),
    /// Permanent Identifier, used for device attestation
    PermanentIdentifier(String),
    /// Hardware Module identifier, used for device attestation
    HardwareModule(String),
}

impl Identifier {
    /// Create an [`AuthorizedIdentifier`], which implements `Display`
    pub fn authorized(&self, wildcard: bool) -> AuthorizedIdentifier<'_> {
        AuthorizedIdentifier {
            identifier: self,
            wildcard,
        }
    }
}

impl fmt::Display for Identifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dns(value) | Self::PermanentIdentifier(value) | Self::HardwareModule(value) => f.write_str(value),
            Self::Ip(value) => write!(f, "{value}"),
        }
    }
}

impl Encode for Identifier {
    fn encode<W: json::Write>(&self, encoder: &mut json::Encoder<W>) -> core::result::Result<(), W::Error> {
        let (kind, value) = match self {
            Self::Dns(value) => ("dns", value.clone()),
            Self::Ip(value) => ("ip", value.to_string()),
            Self::PermanentIdentifier(value) => ("permanent-identifier", value.clone()),
            Self::HardwareModule(value) => ("hardware-module", value.clone()),
        };
        encoder.begin_object()?;
        encoder.comma(true)?;
        encoder.key("type")?;
        encoder.string(kind)?;
        encoder.comma(false)?;
        encoder.key("value")?;
        encoder.string(&value)?;
        encoder.end_object()
    }
}

impl<'a> json::Decode<'a> for Identifier {
    fn decode(decoder: &mut json::Decoder<'a>) -> json::Result<Self> {
        let mut kind = None;
        let mut value = None;
        decoder.begin_object()?;
        let mut first = true;
        while decoder.object_next(first)? {
            first = false;
            match decoder.key()?.as_str() {
                "type" => kind = Some(decoder.decode_string()?),
                "value" => value = Some(decoder.decode_string()?),
                _ => decoder.skip_value()?,
            }
        }
        let kind = kind.unwrap_or_default();
        let value = value.unwrap_or_default();
        Ok(match kind.as_str() {
            "dns" => Self::Dns(value),
            "ip" => Self::Ip(
                value
                    .parse()
                    .map_err(|_| decoder.error(json::ErrorKind::Message("invalid IP identifier")))?,
            ),
            "permanent-identifier" => Self::PermanentIdentifier(value),
            "hardware-module" => Self::HardwareModule(value),
            _ => return Err(decoder.error(json::ErrorKind::Message("unknown identifier type"))),
        })
    }
}

/// An [`Identifier`] which knows its `wildcard` context
#[derive(Debug)]
pub struct AuthorizedIdentifier<'a> {
    /// The source identifier, missing any wildcard context
    pub identifier: &'a Identifier,
    /// Whether the identifier should be interpreted as a wildcard
    pub wildcard: bool,
}

impl fmt::Display for AuthorizedIdentifier<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.wildcard, self.identifier) {
            (true, Identifier::Dns(dns)) => write!(f, "*.{dns}"),
            (false, Identifier::Dns(dns)) => f.write_str(dns),
            (_, Identifier::Ip(addr)) => write!(f, "{addr}"),
            (_, Identifier::PermanentIdentifier(value)) => f.write_str(value),
            (_, Identifier::HardwareModule(value)) => f.write_str(value),
        }
    }
}

/// The challenge type
#[allow(missing_docs)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChallengeType {
    Http01,
    Dns01,
    TlsAlpn01,
    DeviceAttest01,
    /// A challenge type this version of the client does not know about.
    Unknown(String),
}

impl Encode for ChallengeType {
    fn encode<W: json::Write>(&self, encoder: &mut json::Encoder<W>) -> core::result::Result<(), W::Error> {
        encoder.string(self.as_str())
    }
}

impl<'a> json::Decode<'a> for ChallengeType {
    fn decode(decoder: &mut json::Decoder<'a>) -> json::Result<Self> {
        let value = decoder.decode_string()?;
        Ok(match value.as_str() {
            "http-01" => Self::Http01,
            "dns-01" => Self::Dns01,
            "tls-alpn-01" => Self::TlsAlpn01,
            "device-attest-01" => Self::DeviceAttest01,
            other => Self::Unknown(other.to_owned()),
        })
    }
}

impl ChallengeType {
    fn as_str(&self) -> &str {
        match self {
            Self::Http01 => "http-01",
            Self::Dns01 => "dns-01",
            Self::TlsAlpn01 => "tls-alpn-01",
            Self::DeviceAttest01 => "device-attest-01",
            Self::Unknown(value) => value,
        }
    }
}

/// Status of an [`Challenge`]
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, json::Decode, Eq, PartialEq)]
#[json(rename_all = "camelCase")]
pub enum ChallengeStatus {
    Pending,
    Processing,
    Valid,
    Invalid,
}

/// Status of an [`Order`](crate::Order)
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, json::Decode, PartialEq, Eq)]
#[json(rename_all = "camelCase")]
pub enum OrderStatus {
    Pending,
    Ready,
    Processing,
    Valid,
    Invalid,
}

/// Helper type to reference Let's Encrypt server URLs
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug)]
pub enum LetsEncrypt {
    Production,
    Staging,
}

impl LetsEncrypt {
    /// Get the directory URL for the given Let's Encrypt server
    pub const fn url(&self) -> &'static str {
        match self {
            Self::Production => "https://acme-v02.api.letsencrypt.org/directory",
            Self::Staging => "https://acme-staging-v02.api.letsencrypt.org/directory",
        }
    }
}

/// ZeroSSL ACME only supports production at the moment
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug)]
pub enum ZeroSsl {
    Production,
}

impl ZeroSsl {
    /// Get the directory URL for the given ZeroSSL server
    pub const fn url(&self) -> &'static str {
        match self {
            Self::Production => "https://acme.zerossl.com/v2/DV90",
        }
    }
}

/// A unique certificate identifier for the ACME renewal information (ARI)
/// extension
///
/// See <https://www.rfc-editor.org/rfc/rfc9773.html#section-4.1>.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CertificateIdentifier {
    /// BASE64URL-encoded authority key identifier (AKI) of the certificate
    pub authority_key_identifier: String,
    /// BASE64URL-encoded serial number of the certificate
    pub serial: String,
}

impl CertificateIdentifier {
    /// Encode a unique certificate identifier from the raw AKI and DER-encoded
    /// serial number.
    pub fn new(authority_key_identifier: &[u8], serial: &[u8]) -> Self {
        Self {
            authority_key_identifier: base64::encode(authority_key_identifier, base64::Alphabet::UrlNoPadding),
            serial: base64::encode(serial, base64::Alphabet::UrlNoPadding),
        }
    }
}

impl fmt::Display for CertificateIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.authority_key_identifier)?;
        f.write_char('.')?;
        f.write_str(&self.serial)
    }
}

impl Encode for CertificateIdentifier {
    fn encode<W: json::Write>(&self, encoder: &mut json::Encoder<W>) -> core::result::Result<(), W::Error> {
        encoder.string(&self.to_string())
    }
}

impl<'a> json::Decode<'a> for CertificateIdentifier {
    fn decode(decoder: &mut json::Decoder<'a>) -> json::Result<Self> {
        let value = decoder.decode_string()?;
        let Some((authority_key_identifier, serial)) = value.split_once('.') else {
            return Err(decoder.error(json::ErrorKind::Message("invalid certificate identifier")));
        };
        if serial.contains('.') {
            return Err(decoder.error(json::ErrorKind::Message("invalid certificate identifier")));
        }
        Ok(Self {
            authority_key_identifier: authority_key_identifier.to_owned(),
            serial: serial.to_owned(),
        })
    }
}

#[cfg(feature = "x509-parser")]
impl TryFrom<&httpx::CertificateDer<'_>> for CertificateIdentifier {
    type Error = String;

    fn try_from(certificate: &httpx::CertificateDer<'_>) -> Result<Self, Self::Error> {
        use crypto::encoding::Reader;

        fn parse_extensions(content: &[u8]) -> Result<Option<&[u8]>, String> {
            let mut outer = Reader::new(content);
            let mut extensions = outer.read_sequence().map_err(|error| error.to_string())?;
            outer.finish().map_err(|error| error.to_string())?;

            let mut key_identifier = None;
            while !extensions.is_empty() {
                let mut extension = extensions.read_sequence().map_err(|error| error.to_string())?;
                let oid = extension.read_oid().map_err(|error| error.to_string())?;
                if extension.peek_tag().ok() == Some(0x01) {
                    extension.read_expected(0x01).map_err(|error| error.to_string())?;
                }
                let value = extension.read_octet_string().map_err(|error| error.to_string())?;
                extension.finish().map_err(|error| error.to_string())?;

                // id-ce-authorityKeyIdentifier
                if oid == [0x55, 0x1d, 0x23] {
                    let mut aki = Reader::new(value);
                    let mut sequence = aki.read_sequence().map_err(|error| error.to_string())?;
                    while !sequence.is_empty() {
                        let (tag, contents) = sequence.read_tlv().map_err(|error| error.to_string())?;
                        if tag == 0x80 {
                            key_identifier = Some(contents);
                        }
                    }
                }
            }
            Ok(key_identifier)
        }

        let mut certificate = Reader::new(certificate.as_ref());
        let mut sequence = certificate.read_sequence().map_err(|error| error.to_string())?;
        let mut tbs = sequence.read_sequence().map_err(|error| error.to_string())?;

        if tbs.peek_tag().map_err(|error| error.to_string())? == 0xa0 {
            let _version = tbs.read_explicit(0xa0).map_err(|error| error.to_string())?;
        }

        let serial = tbs.read_integer().map_err(|error| error.to_string())?;
        // signature, issuer, validity, subject, subjectPublicKeyInfo
        for _ in 0..5 {
            tbs.read_tlv().map_err(|error| error.to_string())?;
        }

        let mut authority_key_identifier = None;
        while !tbs.is_empty() {
            let (tag, contents) = tbs.read_tlv().map_err(|error| error.to_string())?;
            if tag == 0xa3 {
                authority_key_identifier = parse_extensions(contents)?;
            }
        }

        let authority_key_identifier =
            authority_key_identifier.ok_or("certificate does not contain an Authority Key Identifier")?;
        Ok(Self::new(authority_key_identifier, serial))
    }
}

/// Information about a suggested renewal window for a certificate
///
/// See <https://www.rfc-editor.org/rfc/rfc9773.html#section-4.2>.
#[cfg(feature = "time")]
#[derive(Clone, Debug, json::Decode)]
#[json(rename_all = "camelCase")]
pub struct RenewalInfo {
    /// The suggested renewal window for a certificate
    pub suggested_window: SuggestedWindow,
    /// A URL explaining why the suggested renewal window has its current value
    #[json(rename = "explanationURL")]
    pub explanation_url: Option<String>,
}

/// A suggested renewal window for a certificate
///
/// See <https://www.rfc-editor.org/rfc/rfc9773.html#section-4.2>.
#[cfg(feature = "time")]
#[derive(Clone, Debug, json::Decode)]
#[json(rename_all = "camelCase")]
pub struct SuggestedWindow {
    /// The start of the suggested renewal window
    pub start: time::DateTime,
    /// The end of the suggested renewal window
    pub end: time::DateTime,
}

/// Attestation payload used for device-attest-01
///
/// See <https://datatracker.ietf.org/doc/draft-acme-device-attest/>.
pub struct DeviceAttestation<'a> {
    /// CBOR encoded attestation payload
    pub att_obj: Cow<'a, [u8]>,
}

#[derive(Debug, json::Encode, json::Decode)]
pub(crate) struct Empty {}

#[cfg(all(test, feature = "x509-parser", not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    // The fixtures are intentionally P-384 certificates, matching the
    // minimum signing curve used by the ACME client. They are only parsed,
    // never used for signing.
    //
    // Generated with OpenSSL 3.5.9:
    //
    //   openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:secp384r1 \
    //     -nodes -keyout /tmp/acme-test-key.pem -out /tmp/acme-test.csr \
    //     -subj "/CN=stdx-acme-test"
    //   printf 'subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n' \
    //     > /tmp/acme-test.ext
    //   openssl x509 -req -in /tmp/acme-test.csr \
    //     -signkey /tmp/acme-test-key.pem -days 3650 \
    //     -set_serial 0x0123456789abcdef -extfile /tmp/acme-test.ext \
    //     -out /tmp/acme-test-cert.pem
    //   openssl x509 -in /tmp/acme-test-cert.pem -outform DER \
    //     -out acme/testdata/cert-with-aki.der
    //
    // The no-AKI fixture uses the same commands without `-extfile`:
    //
    //   openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:secp384r1 \
    //     -nodes -keyout /tmp/acme-test-key2.pem -out /tmp/acme-test2.csr \
    //     -subj "/CN=stdx-acme-test-no-aki"
    //   openssl x509 -req -in /tmp/acme-test2.csr \
    //     -signkey /tmp/acme-test-key2.pem -days 3650 \
    //     -set_serial 0x1122334455667788 \
    //     -out /tmp/acme-test-cert2.pem
    //   openssl x509 -in /tmp/acme-test-cert2.pem -outform DER \
    //     -out acme/testdata/cert-without-aki.der
    fn fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
    }

    #[test]
    fn extracts_aki_and_serial_from_certificate() {
        let certificate = httpx::CertificateDer::from(fixture("cert-with-aki.der"));
        let identifier = CertificateIdentifier::try_from(&certificate).unwrap();

        assert!(!identifier.authority_key_identifier.is_empty());
        assert_eq!(
            identifier.serial,
            base64::encode([0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef], base64::Alphabet::UrlNoPadding)
        );
        assert!(identifier.to_string().contains('.'));
    }

    #[test]
    fn rejects_certificate_without_aki() {
        let certificate = httpx::CertificateDer::from(fixture("cert-without-aki.der"));
        let error = CertificateIdentifier::try_from(&certificate).unwrap_err();
        assert!(error.contains("Authority Key Identifier"), "unexpected error: {error}");
    }
}
