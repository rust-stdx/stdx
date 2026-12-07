//! Sign, parse, and verify JSON Web Tokens (JWT).
//!
//! # Supported algorithms
//!
//! Sizes are those of the encoded key and signature material. RSA key and
//! signature sizes depend on the modulus; the table shows the maximum this
//! crate accepts. ML-DSA secret keys are expanded in memory and much larger
//! than their JWK encoding (which stores only the seed).
//!
//! | `alg` | Key type | Public key | Signature |
//! | --- | --- | --- | --- |
//! | `HS256` | HMAC-SHA-256 | shared secret, at least 16 B | 32 B |
//! | `HS384` | HMAC-SHA-384 | shared secret, at least 16 B | 48 B |
//! | `HS512` | HMAC-SHA-512 | shared secret, at least 16 B | 64 B |
//! | `EdDSA` | Ed25519 (verification only) | 32 B | 64 B |
//! | `Ed448` | Ed448 | 57 B | 114 B |
//! | `ES256` | ECDSA P-256 (verification only) | 64 B | 64 B |
//! | `ES384` | ECDSA P-384 | 96 B | 96 B |
//! | `ES512` | ECDSA P-521 | 132 B | 132 B |
//! | `RS256` / `RS384` / `RS512` | RSA PKCS#1 v1.5 | modulus size | modulus size, at most 1024 B |
//! | `PS256` / `PS384` / `PS512` | RSA-PSS | modulus size | modulus size, at most 1024 B |
//! | `ML-DSA-44` | ML-DSA-44 | 1312 B | 2420 B |
//! | `ML-DSA-65` | ML-DSA-65 | 1952 B | 3309 B |
//! | `ML-DSA-87` | ML-DSA-87 | 2592 B | 4627 B |
//! | `ML-DSA-44-Ed25519` | ML-DSA-44 + Ed25519 | 1344 B | 2484 B |
//! | `ML-DSA-65-Ed25519` | ML-DSA-65 + Ed25519 | 1984 B | 3373 B |
//! | `ML-DSA-87-Ed448` | ML-DSA-87 + Ed448 | 2649 B | 4741 B |
//!
//! The three composite ML-DSA algorithms implement the RFC 10073 schemes
//! `id-MLDSA44-Ed25519-SHA512`, `id-MLDSA65-Ed25519-SHA512` and
//! `id-MLDSA87-Ed448-SHAKE256`. Their `alg` names follow the naming convention
//! of the JOSE composite-signature draft; those three combinations are not yet
//! registered in the IANA JOSE algorithm registry.
//!
//! Standalone Ed25519 (`EdDSA`) and P-256 (`ES256`) are verification-only.
//! This crate verifies existing Ed25519 and P-256 tokens but does not sign new
//! ones. P-384 (`ES384`) and P-521 (`ES512`) signing are supported. The
//! composite schemes that use Ed25519 as a component are unaffected.
//!
//! # Two-step verification flow
//!
//! [`parse_header`] and [`parse_and_verify`] are separate so that you can
//! inspect the header, especially the `kid` field (Key ID), before choosing
//! which key to verify with. This is essential when the key must be looked up dynamically.
//!
//! # `no_std` support
//!
//! Disable default features (`default-features = false`) and provide your own
//! [`Clock`] implementation for time-based claim verification (optional).
//!
//! `jwt` still requires `alloc`. ML-DSA and composite ML-DSA signing
//! additionally require a random number generator: enable the `random` feature
//! (implied by `std`), or provide a `getrandom` backend. Without `random`, the
//! ML-DSA secret-key variants of [`Key`] and the ML-DSA and composite
//! [`Signer`] implementations are not compiled. Ed448 signing does not need a
//! random number generator.
//!
//! # Example
//!
//! ```
//! # #[cfg(feature = "std")] {
//! use jwt::*;
//! use crypto::curve448::ed448;
//!
//!     // 1. Generate an Ed448 secret key.
//!     let secret_key = ed448::SecretKey::generate().map_err(|_| Error::InvalidKey)?;
//!
//!     // 2. Build the header.
//!     let header = Header {
//!         typ: TokenType::JWT,
//!         alg: Algorithm::Ed448,
//!         kid: Some("my-key-id".into()),
//!         cty: None,
//!         jku: None,
//!         x5u: None,
//!         x5c: None,
//!         x5t: None,
//!         x5t_s256: None,
//!     };
//!
//!     // 3. Define the claims and sign.
//!     let claims = json::json!({ "sub": "user123", "exp": 9999999999_u64 });
//!     let token = sign(&secret_key, &header, &claims)?;
//!
//!     // 4. Extract the public key for verification.
//!     let public_key = secret_key.public_key();
//!
//!     // 5. Parse only the header first (e.g., to read `kid` for key lookup).
//!     let parsed_header = parse_header(&token)?;
//!     assert_eq!(parsed_header.kid.as_deref(), Some("my-key-id"));
//!
//!     // 6. Now verify and deserialize the claims.
//!     let opts = VerifyOptions {
//!         allowed_time_drift: core::time::Duration::from_secs(60),
//!         exp: true,
//!         nbf: false,
//!         aud: None,
//!         iss: None,
//!         clock: Some(&jwt::SYSTEM_CLOCK),
//!     };
//!     let claims: json::OwnedValue =
//!         parse_and_verify(&public_key, &parsed_header, &token, &opts)?;
//!     assert_eq!(claims["sub"].as_str(), Some("user123"));
//! # }
//! # Ok::<(), jwt::Error>(())
//! ```
//!
//! # JSON Web Key (JWK) import and export
//!
//! Keys can be exported to and imported from JSON Web Keys (JWK) for publishing or later re-use.
//! Every supported key type implements `From<&KeyType> for Jwk`, and the reverse conversion is
//! available through `TryFrom<&Jwk>`. Use it when the key is only known at runtime, for example
//! after fetching a JWKS document. RSA, P-256, P-384, P-521, Ed25519, Ed448, ML-DSA and the
//! composite ML-DSA key types are all supported. Ed25519 and P-256 JWK support is
//! public-key-only because this crate does not sign with those keys. P-384 and
//! P-521 secret JWKs round-trip and can be used for signing.
//!
//! ```
//! # #[cfg(feature = "std")] {
//! use jwt::*;
//! use crypto::p521;
//!
//!     // Generate a P-521 key pair.
//!     let secret_key = p521::SecretKey::generate().map_err(|_| Error::InvalidKey)?;
//!     let public_key = secret_key.public_key();
//!
//!     // Convert to a JWK (e.g. for publishing in a JWKS endpoint).
//!     let jwk = Jwk::from(&public_key);
//!     assert_eq!(jwk.algorithm, Algorithm::ES512);
//!
//!     // Parse the JWK back into a key (e.g. from a JWKS response).
//!     let key = p521::PublicKey::try_from(&jwk)?;
//!
//!     let header = Header { typ: TokenType::JWT, alg: Algorithm::ES512, ..Default::default() };
//!     let token = sign(&secret_key, &header, &json::json!({"exp": 9999999999_u64, "nbf": 0_u64 }))?;
//!     let parsed_header = parse_header(&token)?;
//!     let _claims: json::OwnedValue = parse_and_verify(&key, &parsed_header, &token, &VerifyOptions::default())?;
//! # }
//! # Ok::<(), jwt::Error>(())
//! ```
//!
//! When the key type is not known ahead of time (for example a JWKS document that may contain
//! several kinds of keys), use the [`Key`] enum. It inspects the JWK's `kty` and `crv` and selects the
//! matching concrete key, preferring the secret variant when both halves are present. [`Key`]
//! implements both [`Signer`] and [`Verifier`], so it can be passed straight to [`sign`] or
//! [`parse_and_verify`]:
//!
//! ```
//! # #[cfg(feature = "std")] {
//! use jwt::*;
//! use crypto::curve448::ed448;
//!
//!     let secret_key = ed448::SecretKey::generate().map_err(|_| Error::InvalidKey)?;
//!
//!     // A JWKS entry whose key type is only known at runtime.
//!     let jwk = Jwk::from(&secret_key.public_key());
//!     let key = Key::try_from(&jwk)?;
//!     assert!(matches!(key, Key::Ed448Public(_)));
//!
//!     let header = Header { typ: TokenType::JWT, alg: Algorithm::Ed448, ..Default::default() };
//!     let token = sign(&secret_key, &header, &json::json!({"exp": 9999999999_u64, "nbf": 0_u64 }))?;
//!     let parsed_header = parse_header(&token)?;
//!     let _claims: json::OwnedValue = parse_and_verify(&key, &parsed_header, &token, &VerifyOptions::default())?;
//! # }
//! # Ok::<(), jwt::Error>(())
//! ```
//!
//! When a JWK derived from a secret key is decoded, the secret variant is preferred, so the same
//! [`Key`] can be used for signing. Ed25519 and P-256 are the exceptions: they are
//! verification-only and always decode as [`Key::Ed25519Public`] or [`Key::P256Public`].
//!
//! ```
//! # #[cfg(feature = "std")] {
//! use jwt::*;
//! use crypto::curve448::ed448;
//!
//!     let secret_key = ed448::SecretKey::generate().map_err(|_| Error::InvalidKey)?;
//!     let jwk = Jwk::from(&secret_key);
//!     let key = Key::try_from(&jwk)?;
//!     assert!(matches!(key, Key::Ed448Secret(_)));
//!
//!     let header = Header { typ: TokenType::JWT, alg: Algorithm::Ed448, ..Default::default() };
//!     let token = sign(&key, &header, &json::json!({"exp": 9999999999_u64, "nbf": 0_u64 }))?;
//!     let parsed_header = parse_header(&token)?;
//!     let _claims: json::OwnedValue = parse_and_verify(&key, &parsed_header, &token, &VerifyOptions::default())?;
//! # }
//! # Ok::<(), jwt::Error>(())
//! ```

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use core::time::Duration;

use json::{DecodeOwned, Encode};
use small_collections::SmallString;

mod jwk;
mod jwt_crypto;

pub use jwk::*;
pub use jwt_crypto::*;

#[cfg(feature = "std")]
pub static SYSTEM_CLOCK: SystemClock = SystemClock;

#[derive(Debug, Clone, PartialEq, Eq, json::Encode, json::Decode)]
pub struct Header {
    /// The only valid value is "JWT"
    /// <https://tools.ietf.org/html/rfc7519#section-5.1>
    pub typ: TokenType,

    /// <https://tools.ietf.org/html/rfc7515#section-4.1.1>
    pub alg: Algorithm,

    /// Content type
    /// <https://tools.ietf.org/html/rfc7519#section-5.2>
    #[json(skip_serializing_if = "Option::is_none")]
    pub cty: Option<SmallString<3>>,

    /// JSON Key URL
    /// <https://tools.ietf.org/html/rfc7515#section-4.1.2>
    #[json(skip_serializing_if = "Option::is_none")]
    pub jku: Option<String>,

    /// JSON Web Key
    /// <https://tools.ietf.org/html/rfc7515#section-4.1.3>
    // #[json(skip_serializing_if = "Option::is_none")]
    // pub jwk: Option<Jwk>,

    /// Key ID
    /// <https://tools.ietf.org/html/rfc7515#section-4.1.4>
    #[json(skip_serializing_if = "Option::is_none")]
    pub kid: Option<SmallString<36>>, // 36 = UUID length

    /// X.509 URL
    /// <https://tools.ietf.org/html/rfc7515#section-4.1.5>
    #[json(skip_serializing_if = "Option::is_none")]
    pub x5u: Option<String>,

    /// X.509 certificate chain.
    /// <https://tools.ietf.org/html/rfc7515#section-4.1.6>
    #[json(skip_serializing_if = "Option::is_none")]
    pub x5c: Option<Vec<String>>,

    /// X.509 SHA1 certificate Thumbprint
    /// <https://tools.ietf.org/html/rfc7515#section-4.1.7>
    #[json(skip_serializing_if = "Option::is_none")]
    pub x5t: Option<SmallString<27>>, // 27 = base64_encoded_length(20)

    /// X.509 SHA256 certificate Thumbprint
    /// <https://tools.ietf.org/html/rfc7515#section-4.1.8>
    #[json(skip_serializing_if = "Option::is_none")]
    #[json(rename = "x5t#S256")]
    pub x5t_s256: Option<SmallString<43>>, // 43 = base64_encoded_length(32)
}

impl Default for Header {
    fn default() -> Self {
        Self {
            typ: TokenType::JWT,
            alg: Algorithm::EdDSA,
            cty: None,
            jku: None,
            kid: None,
            x5u: None,
            x5c: None,
            x5t: None,
            x5t_s256: None,
        }
    }
}

/// Registered claim names from <https://www.rfc-editor.org/rfc/rfc7519#section-4.1>
#[derive(Debug, Clone, PartialEq, Eq, json::Encode, json::Decode, Hash)]
pub struct RegisteredClaims {
    /// Issuer
    /// <https://www.rfc-editor.org/rfc/rfc7519#section-4.1.1>
    #[json(skip_serializing_if = "Option::is_none")]
    pub iss: Option<SmallString<20>>,

    /// Subject
    /// <https://www.rfc-editor.org/rfc/rfc7519#section-4.1.2>
    #[json(skip_serializing_if = "Option::is_none")]
    pub sub: Option<SmallString<36>>, // 36 = UUID length

    /// Audience
    /// <https://www.rfc-editor.org/rfc/rfc7519#section-4.1.3>
    #[json(skip_serializing_if = "Option::is_none")]
    pub aud: Option<SmallString<20>>,

    /// Expiration Time
    /// <https://www.rfc-editor.org/rfc/rfc7519#section-4.1.4>
    #[json(skip_serializing_if = "Option::is_none")]
    pub exp: Option<u64>,

    /// Not Before
    /// <https://www.rfc-editor.org/rfc/rfc7519#section-4.1.5>
    #[json(skip_serializing_if = "Option::is_none")]
    pub nbf: Option<u64>,

    /// Issued At
    /// <https://www.rfc-editor.org/rfc/rfc7519#section-4.1.6>
    #[json(skip_serializing_if = "Option::is_none")]
    pub iat: Option<u64>,

    /// JWT ID
    /// <https://www.rfc-editor.org/rfc/rfc7519#section-4.1.7>
    #[json(skip_serializing_if = "Option::is_none")]
    pub jti: Option<SmallString<36>>,
}

#[derive(Debug, Default, PartialEq, Eq, Hash, Copy, Clone, json::Encode, json::Decode)]
pub enum TokenType {
    #[default]
    JWT,
}

/// The algorithms supported for signing / verifying JWTs
#[derive(Copy, Debug, PartialEq, Eq, Hash, Clone, json::Encode, json::Decode)]
pub enum Algorithm {
    /// HMAC using SHA-256
    HS256,

    /// HMAC using SHA-384
    HS384,

    /// HMAC using SHA-512
    HS512,

    /// Edwards-curve Digital Signature Algorithm with Ed25519 (RFC 8037),
    /// verification only
    EdDSA,

    /// EdDSA using the Ed448 parameter set (RFC 9864)
    Ed448,

    /// ECDSA using P-256 and SHA-256, verification only
    ES256,

    /// ECDSA using P-384 and SHA-384
    ES384,

    /// ECDSA using P-521 and SHA-512
    ES512,

    /// ML-DSA-44
    #[json(rename = "ML-DSA-44")]
    MlDsa44,

    /// ML-DSA-65
    #[json(rename = "ML-DSA-65")]
    MlDsa65,

    /// ML-DSA-87
    #[json(rename = "ML-DSA-87")]
    MlDsa87,

    /// Composite ML-DSA-44 + Ed25519 (RFC 10073 `id-MLDSA44-Ed25519-SHA512`)
    #[json(rename = "ML-DSA-44-Ed25519")]
    MlDsa44Ed25519,

    /// Composite ML-DSA-65 + Ed25519 (RFC 10073 `id-MLDSA65-Ed25519-SHA512`)
    #[json(rename = "ML-DSA-65-Ed25519")]
    MlDsa65Ed25519,

    /// Composite ML-DSA-87 + Ed448 (RFC 10073 `id-MLDSA87-Ed448-SHAKE256`)
    #[json(rename = "ML-DSA-87-Ed448")]
    MlDsa87Ed448,

    /// RSASSA-PKCS1-v1.5 with SHA-256
    RS256,

    /// RSASSA-PKCS1-v1.5 with SHA-384
    RS384,

    /// RSASSA-PKCS1-v1.5 with SHA-512
    RS512,

    /// RSASSA-PSS with SHA-256
    PS256,

    /// RSASSA-PSS with SHA-384
    PS384,

    /// RSASSA-PSS with SHA-512
    PS512,
}

impl Algorithm {
    /// Returns the size of the signature of the algorithm, or, if the size can vary in size,
    /// the upper bound supported by this package (e.g. 8192 bits / 1024 bytes for RSA).
    /// This is used, among other things, to pre-allocate the output buffer to the correct size
    /// when encoding a JWT.
    #[inline]
    pub(crate) fn signature_max_size(&self) -> usize {
        match self {
            Algorithm::HS256 => 32,
            Algorithm::HS384 => 48,
            Algorithm::HS512 => 64,
            Algorithm::EdDSA => 64,
            Algorithm::Ed448 => 114,
            Algorithm::ES256 => 64,
            Algorithm::ES384 => 96,
            Algorithm::ES512 => 132,
            Algorithm::RS256 => 1024,
            Algorithm::RS384 => 1024,
            Algorithm::RS512 => 1024,
            Algorithm::PS256 => 1024,
            Algorithm::PS384 => 1024,
            Algorithm::PS512 => 1024,
            Algorithm::MlDsa44 => 2420,
            Algorithm::MlDsa65 => 3309,
            Algorithm::MlDsa87 => 4627,
            Algorithm::MlDsa44Ed25519 => 2484,
            Algorithm::MlDsa65Ed25519 => 3373,
            Algorithm::MlDsa87Ed448 => 4741,
        }
    }
}

impl core::str::FromStr for Algorithm {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "HS256" => Ok(Algorithm::HS256),
            "HS384" => Ok(Algorithm::HS384),
            "HS512" => Ok(Algorithm::HS512),
            "ES256" => Ok(Algorithm::ES256),
            "ES384" => Ok(Algorithm::ES384),
            "ES512" => Ok(Algorithm::ES512),
            "EdDSA" => Ok(Algorithm::EdDSA),
            "Ed448" => Ok(Algorithm::Ed448),
            "ML-DSA-44" => Ok(Algorithm::MlDsa44),
            "ML-DSA-65" => Ok(Algorithm::MlDsa65),
            "ML-DSA-87" => Ok(Algorithm::MlDsa87),
            "ML-DSA-44-Ed25519" => Ok(Algorithm::MlDsa44Ed25519),
            "ML-DSA-65-Ed25519" => Ok(Algorithm::MlDsa65Ed25519),
            "ML-DSA-87-Ed448" => Ok(Algorithm::MlDsa87Ed448),
            "RS256" => Ok(Algorithm::RS256),
            "RS384" => Ok(Algorithm::RS384),
            "RS512" => Ok(Algorithm::RS512),
            "PS256" => Ok(Algorithm::PS256),
            "PS384" => Ok(Algorithm::PS384),
            "PS512" => Ok(Algorithm::PS512),
            _ => Err(Error::UnknownAlgorithm(s.to_string())),
        }
    }
}

impl core::fmt::Display for Algorithm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let name = match self {
            Algorithm::HS256 => "HS256",
            Algorithm::HS384 => "HS384",
            Algorithm::HS512 => "HS512",
            Algorithm::EdDSA => "EdDSA",
            Algorithm::Ed448 => "Ed448",
            Algorithm::ES256 => "ES256",
            Algorithm::ES384 => "ES384",
            Algorithm::ES512 => "ES512",
            Algorithm::MlDsa44 => "ML-DSA-44",
            Algorithm::MlDsa65 => "ML-DSA-65",
            Algorithm::MlDsa87 => "ML-DSA-87",
            Algorithm::MlDsa44Ed25519 => "ML-DSA-44-Ed25519",
            Algorithm::MlDsa65Ed25519 => "ML-DSA-65-Ed25519",
            Algorithm::MlDsa87Ed448 => "ML-DSA-87-Ed448",
            Algorithm::RS256 => "RS256",
            Algorithm::RS384 => "RS384",
            Algorithm::RS512 => "RS512",
            Algorithm::PS256 => "PS256",
            Algorithm::PS384 => "PS384",
            Algorithm::PS512 => "PS512",
        };

        f.write_str(name)
    }
}

#[derive(Debug)]
pub enum Error {
    UnknownAlgorithm(String),
    InvalidCurve,
    InvalidTokenType(String),
    Json(json::Error),
    InvalidToken,
    InvalidSignature,
    InvalidKey,
    InvalidEllipticCurve(String),
    InvalidJwk { kid: String, err: String },
    Unspecified(String),
    ClockIsMissing,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::UnknownAlgorithm(algorithm) => write!(f, "unknown algorithm: {algorithm}"),
            Error::InvalidCurve => f.write_str("invalid curve"),
            Error::InvalidTokenType(token_type) => write!(f, "invalid token type: {token_type}"),
            Error::Json(err) => write!(f, "error serializing JWT to JSON: {err}"),
            Error::InvalidToken => f.write_str("JWT is not valid"),
            Error::InvalidSignature => f.write_str("signature is not valid"),
            Error::InvalidKey => f.write_str("key is not valid"),
            Error::InvalidEllipticCurve(curve) => write!(f, "invalid elliptic curve: {curve}"),
            Error::InvalidJwk {
                kid,
                err,
            } => write!(f, "{kid} is not a valid JWK: {err}"),
            Error::Unspecified(err) => f.write_str(err),
            Error::ClockIsMissing => f.write_str("a clock is needed for exp or nbf verification"),
        }
    }
}

impl From<json::Error> for Error {
    fn from(err: json::Error) -> Self {
        Self::Json(err)
    }
}

impl core::error::Error for Error {}

/// A wall clock used to check tokens expiration.
///
/// Returns the current Unix timestamp (seconds since epoch). This trait
/// exists so that no_std environments can inject their own time source
/// (hardware RTC, NTP, etc.) instead of relying on `std::time::SystemTime`.
pub trait Clock: Send + Sync {
    fn now(&self) -> u64;
}

/// A [`Clock`] backed by `std::time::SystemTime`.
///
/// Available only when the `std` feature is enabled.
#[cfg(feature = "std")]
pub struct SystemClock;

#[cfg(feature = "std")]
impl Clock for SystemClock {
    #[inline]
    fn now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

pub struct VerifyOptions<'a> {
    /// Allowed time drift for `nbf` and `exp` verification in order to account for devices with
    /// inacurate clocks.
    /// default: 30 seconds
    pub allowed_time_drift: Duration,
    /// default: true
    pub nbf: bool,
    /// default: true
    pub exp: bool,
    /// default: None
    pub aud: Option<&'a [&'a str]>,
    /// default: None
    pub iss: Option<&'a [&'a str]>,
    /// default: Some(&SYSTEM_CLOCK)
    pub clock: Option<&'a dyn Clock>,
}

#[cfg(feature = "std")]
impl Default for VerifyOptions<'_> {
    fn default() -> Self {
        Self {
            allowed_time_drift: core::time::Duration::from_secs(30),
            nbf: true,
            exp: true,
            aud: None,
            iss: None,
            clock: Some(&SYSTEM_CLOCK),
        }
    }
}

pub fn sign<C: Encode>(key: &dyn Signer, header: &Header, claims: &C) -> Result<String, Error> {
    let signing_algorithm = key.algorithm();
    if signing_algorithm != header.alg {
        return Err(Error::InvalidKey);
    }

    let header_base64 = base64::encode(json::to_string(header).as_bytes(), base64::Alphabet::UrlNoPadding);
    let claims_base64 = base64::encode(json::to_string(claims).as_bytes(), base64::Alphabet::UrlNoPadding);

    let mut jwt = String::with_capacity(
        header_base64.len()
            + claims_base64.len()
            + base64::encoded_length(signing_algorithm.signature_max_size(), false)
                .expect("error getting base64 encoding length")
            + 2,
    );
    jwt.push_str(&header_base64);
    jwt.push('.');
    jwt.push_str(&claims_base64);

    let signature = key.sign(jwt.as_bytes())?;
    jwt.push('.');
    jwt.push_str(&base64::encode(signature.as_ref(), base64::Alphabet::UrlNoPadding));

    return Ok(jwt);
}

pub fn parse_header(token: &str) -> Result<Header, Error> {
    let mut parts = token.split('.');
    let header_base64 = parts.next().ok_or(Error::InvalidToken)?;
    if parts.count() != 2 {
        return Err(Error::InvalidToken);
    }

    let header_json = base64::decode(header_base64, base64::Alphabet::UrlNoPadding).map_err(|_| Error::InvalidToken)?;
    let header: Header = json::from_slice(&header_json).map_err(|_| Error::InvalidToken)?;

    return Ok(header);
}

pub fn parse_and_verify<C: DecodeOwned>(
    key: &dyn Verifier,
    header: &Header,
    token: &str,
    verify_options: &VerifyOptions,
) -> Result<C, Error> {
    if (verify_options.exp || verify_options.nbf) && verify_options.clock.is_none() {
        return Err(Error::ClockIsMissing);
    }

    if header.alg != key.algorithm() {
        return Err(Error::InvalidToken);
    }

    let mut parts = token.split('.');
    let header_base64 = parts.next().ok_or(Error::InvalidToken)?;
    let claims_base64 = parts.next().ok_or(Error::InvalidToken)?;
    let signature_base64 = parts.next().ok_or(Error::InvalidToken)?;
    if parts.next().is_some() {
        return Err(Error::InvalidToken);
    }

    let mut signature_buffer = [0u8; SIGNATURE_MAX_SIZE];
    let signature_size = base64::decode_into(
        &mut signature_buffer,
        signature_base64.as_bytes(),
        base64::Alphabet::UrlNoPadding,
    )
    .map_err(|_| Error::InvalidSignature)?;

    let signed_message = &token.as_bytes()[..header_base64.len() + 1 + claims_base64.len()];
    key.verify(signed_message, &signature_buffer[..signature_size])
        .map_err(|_| Error::InvalidSignature)?;

    let claims_json = base64::decode(claims_base64, base64::Alphabet::UrlNoPadding).map_err(|_| Error::InvalidToken)?;

    let claims =
        if verify_options.exp || verify_options.nbf || verify_options.aud.is_some() || verify_options.iss.is_some() {
            let claims_value: json::Value = json::from_slice(&claims_json).map_err(|_| Error::InvalidToken)?;
            let Some(claims_object) = claims_value.as_object() else {
                return Err(Error::InvalidToken);
            };

            if verify_options.exp {
                let Some(exp) = claims_object.get("exp").and_then(json::Value::as_u64) else {
                    return Err(Error::InvalidToken);
                };
                let now = verify_options.clock.unwrap().now();
                // `now` and the drift are both caller-controlled; saturate so
                // a clock before the drift (or before the Unix epoch) cannot
                // underflow into a huge deadline.
                let oldest_valid = now.saturating_sub(verify_options.allowed_time_drift.as_secs());
                if exp < oldest_valid {
                    return Err(Error::InvalidToken);
                }
            }

            if verify_options.nbf {
                let Some(nbf) = claims_object.get("nbf").and_then(json::Value::as_u64) else {
                    return Err(Error::InvalidToken);
                };
                let now = verify_options.clock.unwrap().now();
                // Saturate: a near-`u64::MAX` clock plus a large drift must
                // reject the token, not wrap to a tiny deadline.
                let newest_valid = now.saturating_add(verify_options.allowed_time_drift.as_secs());
                if nbf > newest_valid {
                    return Err(Error::InvalidToken);
                }
            }

            if let Some(expected_aud) = verify_options.aud {
                let Some(aud) = claims_object.get("aud").and_then(json::Value::as_str) else {
                    return Err(Error::InvalidToken);
                };
                if !expected_aud.contains(&aud) {
                    return Err(Error::InvalidToken);
                }
            }

            if let Some(expected_iss) = verify_options.iss {
                let Some(iss) = claims_object.get("iss").and_then(json::Value::as_str) else {
                    return Err(Error::InvalidToken);
                };
                if !expected_iss.contains(&iss) {
                    return Err(Error::InvalidToken);
                }
            }

            C::decode_owned(&claims_json).map_err(|_| Error::InvalidToken)?
        } else {
            C::decode_owned(&claims_json).map_err(|_| Error::InvalidToken)?
        };

    return Ok(claims);
}
