//! Signature verification algorithms for rustls / webpki.
//!
//! These are used both to verify the signatures on certificate chains and to
//! verify the handshake signature in `CertificateVerify`.
//!
//! Supported:
//!
//! * ECDSA on P-256 with SHA-256, P-384 with SHA-384, and P-521 with SHA-512.
//! * Ed25519.
//! * RSA PKCS#1 v1.5 and RSA-PSS, with SHA-256/384/512.
//! * ML-DSA-44/65/87 (FIPS 204), pure mode with an empty context string, as
//!   required by RFC 9881 and the TLS 1.3 ML-DSA profile.
//! * Composite ML-DSA-87+Ed448+SHAKE256 (RFC 10073), for X.509 certificate
//!   chains only. It is not mapped to a TLS signature scheme because
//!   `draft-ietf-tls-composite-mldsa-00` still uses the unassigned code point
//!   `TBD8`.
//! * Composite ML-DSA-87+ECDSA-P384+SHA512 and
//!   ML-DSA-87+ECDSA-P521+SHA512 (RFC 10073), also for X.509 certificate
//!   chains only. The TLS draft uses the unassigned code points `TBD4` and
//!   `TBD5` for them.
//!
//! Note that the crate's curve implementations bind each curve to a single
//! hash (P-256/SHA-256, P-384/SHA-384, P-521/SHA-512), so the uncommon cross
//! combinations (for example a P-256 key with SHA-384) are not registered.
//!
//! Each supported [`crypto`] public-key type implements the local [`Verifier`]
//! trait, and [`Algorithm`] adapts any such type to rustls's
//! [`SignatureVerificationAlgorithm`]. RSA is handled by [`Rsa`] instead,
//! because a bare key does not encode its hash or padding scheme.

use core::marker::PhantomData;

use crypto::{
    curve25519::ed25519,
    encoding::ecdsa::{decode_p256_signature_der, decode_p384_signature_der, decode_p521_signature_der},
};
use rustls::{
    SignatureScheme,
    crypto::WebPkiSupportedAlgorithms,
    pki_types::{AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm, alg_id},
};

/// The verification algorithms supported by this provider, and the TLS
/// signature schemes they satisfy.
pub(crate) static ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[
        ECDSA_P256_SHA256,
        ECDSA_P384_SHA384,
        ECDSA_P521_SHA512,
        ED25519,
        RSA_PSS_SHA512,
        RSA_PSS_SHA384,
        RSA_PSS_SHA256,
        RSA_PKCS1_SHA512,
        RSA_PKCS1_SHA384,
        RSA_PKCS1_SHA256,
        RSA_PKCS1_SHA512_ABSENT_PARAMS,
        RSA_PKCS1_SHA384_ABSENT_PARAMS,
        RSA_PKCS1_SHA256_ABSENT_PARAMS,
        ML_DSA_44,
        ML_DSA_65,
        ML_DSA_87,
        ML_DSA_87_ED448_SHAKE256,
        ML_DSA_87_ECDSA_P384_SHA512,
        ML_DSA_87_ECDSA_P521_SHA512,
    ],
    mapping: &[
        (SignatureScheme::ECDSA_NISTP256_SHA256, &[ECDSA_P256_SHA256]),
        (SignatureScheme::ECDSA_NISTP384_SHA384, &[ECDSA_P384_SHA384]),
        (SignatureScheme::ECDSA_NISTP521_SHA512, &[ECDSA_P521_SHA512]),
        (SignatureScheme::ED25519, &[ED25519]),
        (SignatureScheme::RSA_PSS_SHA512, &[RSA_PSS_SHA512]),
        (SignatureScheme::RSA_PSS_SHA384, &[RSA_PSS_SHA384]),
        (SignatureScheme::RSA_PSS_SHA256, &[RSA_PSS_SHA256]),
        (
            SignatureScheme::RSA_PKCS1_SHA512,
            &[RSA_PKCS1_SHA512, RSA_PKCS1_SHA512_ABSENT_PARAMS],
        ),
        (
            SignatureScheme::RSA_PKCS1_SHA384,
            &[RSA_PKCS1_SHA384, RSA_PKCS1_SHA384_ABSENT_PARAMS],
        ),
        (
            SignatureScheme::RSA_PKCS1_SHA256,
            &[RSA_PKCS1_SHA256, RSA_PKCS1_SHA256_ABSENT_PARAMS],
        ),
        (SignatureScheme::ML_DSA_44, &[ML_DSA_44]),
        (SignatureScheme::ML_DSA_65, &[ML_DSA_65]),
        (SignatureScheme::ML_DSA_87, &[ML_DSA_87]),
    ],
};

/// Smallest RSA modulus accepted by the RSA verification algorithms, in bytes
/// (2048 bits).
const RSA_MIN_MODULUS_BYTES: usize = 256;

/// A signature-verification algorithm for one `crypto` public-key type.
///
/// This is a local trait, so it can be implemented directly on the (foreign)
/// `crypto` key types; [`Algorithm`] bridges an implementor to rustls's
/// [`SignatureVerificationAlgorithm`].
pub(crate) trait Verifier: Send + Sync + 'static {
    /// The `AlgorithmIdentifier` of the public key.
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier;
    /// The `AlgorithmIdentifier` of the signature.
    const SIGNATURE_ALG_ID: AlgorithmIdentifier;

    /// Parses the untrusted `subjectPublicKey` bytes.
    ///
    /// Returns [`InvalidSignature`] if the encoding is invalid.
    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature>
    where
        Self: Sized;

    /// Verifies `signature` over `message`.
    ///
    /// Returns [`InvalidSignature`] if the signature is invalid.
    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature>;
}

/// Zero-sized adapter from a [`Verifier`] key type to rustls.
struct Algorithm<K>(PhantomData<K>);

impl<K: Verifier> SignatureVerificationAlgorithm for Algorithm<K> {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        K::PUBLIC_KEY_ALG_ID
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        K::SIGNATURE_ALG_ID
    }

    fn verify_signature(&self, public_key: &[u8], message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        K::parse(public_key)?.verify_signature(message, signature)
    }
}

impl<K> core::fmt::Debug for Algorithm<K> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(core::any::type_name::<K>())
    }
}

impl Verifier for crypto::p256::PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = alg_id::ECDSA_P256;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = alg_id::ECDSA_SHA256;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        Self::from_bytes(public_key).map_err(|_| InvalidSignature)
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature = decode_p256_signature_der(signature).map_err(|_| InvalidSignature)?;
        self.verify(message, &signature).map_err(|_| InvalidSignature)
    }
}

impl Verifier for crypto::p384::PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = alg_id::ECDSA_P384;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = alg_id::ECDSA_SHA384;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        Self::from_bytes(public_key).map_err(|_| InvalidSignature)
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature = decode_p384_signature_der(signature).map_err(|_| InvalidSignature)?;
        self.verify(message, &signature).map_err(|_| InvalidSignature)
    }
}

impl Verifier for crypto::p521::PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = alg_id::ECDSA_P521;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = alg_id::ECDSA_SHA512;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        Self::from_bytes(public_key).map_err(|_| InvalidSignature)
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature = decode_p521_signature_der(signature).map_err(|_| InvalidSignature)?;
        self.verify(message, &signature).map_err(|_| InvalidSignature)
    }
}

/// ECDSA over P-256 with SHA-256.
pub(crate) static ECDSA_P256_SHA256: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::p256::PublicKey>(PhantomData);
/// ECDSA over P-384 with SHA-384.
pub(crate) static ECDSA_P384_SHA384: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::p384::PublicKey>(PhantomData);
/// ECDSA over P-521 with SHA-512.
pub(crate) static ECDSA_P521_SHA512: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::p521::PublicKey>(PhantomData);

impl Verifier for ed25519::PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = alg_id::ED25519;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = alg_id::ED25519;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        let public_key: &[u8; 32] = public_key.try_into().map_err(|_| InvalidSignature)?;
        ed25519::PublicKey::from_bytes(public_key).map_err(|_| InvalidSignature)
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature: &[u8; 64] = signature.try_into().map_err(|_| InvalidSignature)?;
        self.verify(message, signature).map_err(|_| InvalidSignature)
    }
}

/// Ed25519.
pub(crate) static ED25519: &dyn SignatureVerificationAlgorithm = &Algorithm::<ed25519::PublicKey>(PhantomData);

// RFC 4055 section 2.1 requires implementations to accept `sha*WithRSAEncryption`
// when the (optional) `NULL` parameters are absent. The `alg_id::RSA_PKCS1_*`
// constants encode the parameters as present, so distinct algorithm objects are
// registered for the absent-parameter encodings. These only affect X.509
// signature-algorithm matching; TLS handshake signatures are selected by
// `SignatureScheme`.
const ALG_ID_RSA_PKCS1_SHA256_ABSENT_PARAMS: AlgorithmIdentifier =
    AlgorithmIdentifier::from_slice(&[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]);
const ALG_ID_RSA_PKCS1_SHA384_ABSENT_PARAMS: AlgorithmIdentifier =
    AlgorithmIdentifier::from_slice(&[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c]);
const ALG_ID_RSA_PKCS1_SHA512_ABSENT_PARAMS: AlgorithmIdentifier =
    AlgorithmIdentifier::from_slice(&[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d]);

/// ML-DSA is used in "pure" mode with an empty FIPS 204 context string, as
/// required by RFC 9881 (X.509) and the TLS 1.3 ML-DSA profile. The algorithm
/// identifier is the same for the public key and the signature.
impl Verifier for crypto::mldsa::MlDsa44PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = alg_id::ML_DSA_44;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = alg_id::ML_DSA_44;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        let public_key: &[u8; crypto::mldsa::ML_DSA_44_PUBLIC_KEY_SIZE] =
            public_key.try_into().map_err(|_| InvalidSignature)?;
        Ok(Self::from_bytes(public_key))
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature: &[u8; crypto::mldsa::ML_DSA_44_SIGNATURE_SIZE] =
            signature.try_into().map_err(|_| InvalidSignature)?;
        self.verify(message, signature, b"").map_err(|_| InvalidSignature)
    }
}

impl Verifier for crypto::mldsa::MlDsa65PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = alg_id::ML_DSA_65;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = alg_id::ML_DSA_65;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        let public_key: &[u8; crypto::mldsa::ML_DSA_65_PUBLIC_KEY_SIZE] =
            public_key.try_into().map_err(|_| InvalidSignature)?;
        Ok(Self::from_bytes(public_key))
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature: &[u8; crypto::mldsa::ML_DSA_65_SIGNATURE_SIZE] =
            signature.try_into().map_err(|_| InvalidSignature)?;
        self.verify(message, signature, b"").map_err(|_| InvalidSignature)
    }
}

impl Verifier for crypto::mldsa::MlDsa87PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = alg_id::ML_DSA_87;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = alg_id::ML_DSA_87;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        let public_key: &[u8; crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE] =
            public_key.try_into().map_err(|_| InvalidSignature)?;
        Ok(Self::from_bytes(public_key))
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature: &[u8; crypto::mldsa::ML_DSA_87_SIGNATURE_SIZE] =
            signature.try_into().map_err(|_| InvalidSignature)?;
        self.verify(message, signature, b"").map_err(|_| InvalidSignature)
    }
}

/// ML-DSA-44 (FIPS 204 category 2).
pub(crate) static ML_DSA_44: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::mldsa::MlDsa44PublicKey>(PhantomData);
/// ML-DSA-65 (FIPS 204 category 3).
pub(crate) static ML_DSA_65: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::mldsa::MlDsa65PublicKey>(PhantomData);
/// AlgorithmIdentifier for `id-MLDSA87-Ed448-SHAKE256`
/// (1.3.6.1.5.5.7.6.51, RFC 10073).
const ALG_ID_MLDSA87_ED448_SHAKE256: AlgorithmIdentifier =
    AlgorithmIdentifier::from_slice(&[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x06, 0x33]);

/// Composite ML-DSA-87 + Ed448 + SHAKE256 (RFC 10073).
///
/// This is an X.509-only algorithm: `draft-ietf-tls-composite-mldsa-00` still
/// assigns `mldsa87_ed448_shake256` the unassigned code point `TBD8`, so it is
/// not registered in the TLS signature-scheme mapping and cannot be negotiated
/// in a TLS handshake.
impl Verifier for crypto::mldsa::MlDsa87Ed448Shake256PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = ALG_ID_MLDSA87_ED448_SHAKE256;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = ALG_ID_MLDSA87_ED448_SHAKE256;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        let public_key: &[u8; crypto::mldsa::MlDsa87Ed448Shake256PublicKey::SIZE] =
            public_key.try_into().map_err(|_| InvalidSignature)?;
        Ok(Self::from_bytes(public_key))
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature: &[u8; crypto::mldsa::MlDsa87Ed448Shake256PublicKey::SIGNATURE_SIZE] =
            signature.try_into().map_err(|_| InvalidSignature)?;
        let signature = crypto::mldsa::MlDsa87Ed448Shake256Signature::from_bytes(signature);
        self.verify(message, &signature, b"").map_err(|_| InvalidSignature)
    }
}

/// ML-DSA-87 + Ed448 + SHAKE256 (X.509 only).
pub(crate) static ML_DSA_87_ED448_SHAKE256: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::mldsa::MlDsa87Ed448Shake256PublicKey>(PhantomData);

/// AlgorithmIdentifier for `id-MLDSA87-ECDSA-P384-SHA512`
/// (1.3.6.1.5.5.7.6.49, RFC 10073).
const ALG_ID_MLDSA87_ECDSA_P384_SHA512: AlgorithmIdentifier =
    AlgorithmIdentifier::from_slice(&[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x06, 0x31]);

/// AlgorithmIdentifier for `id-MLDSA87-ECDSA-P521-SHA512`
/// (1.3.6.1.5.5.7.6.54, RFC 10073).
const ALG_ID_MLDSA87_ECDSA_P521_SHA512: AlgorithmIdentifier =
    AlgorithmIdentifier::from_slice(&[0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x06, 0x36]);

/// Composite ML-DSA-87 + ECDSA P-384 + SHA512 (RFC 10073).
///
/// This is an X.509-only algorithm: `draft-ietf-tls-composite-mldsa-00` still
/// assigns `mldsa87_ecdsa_secp384r1_sha512` the unassigned code point `TBD4`,
/// so it is not registered in the TLS signature-scheme mapping.
impl Verifier for crypto::mldsa::MlDsa87EcdsaP384Sha512PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = ALG_ID_MLDSA87_ECDSA_P384_SHA512;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = ALG_ID_MLDSA87_ECDSA_P384_SHA512;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        let public_key: &[u8; crypto::mldsa::MlDsa87EcdsaP384Sha512PublicKey::SIZE] =
            public_key.try_into().map_err(|_| InvalidSignature)?;
        Ok(Self::from_bytes(public_key))
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature =
            crypto::mldsa::MlDsa87EcdsaP384Sha512Signature::from_bytes(signature).map_err(|_| InvalidSignature)?;
        self.verify(message, &signature, b"").map_err(|_| InvalidSignature)
    }
}

/// ML-DSA-87 + ECDSA P-384 + SHA512 (X.509 only).
pub(crate) static ML_DSA_87_ECDSA_P384_SHA512: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::mldsa::MlDsa87EcdsaP384Sha512PublicKey>(PhantomData);

/// Composite ML-DSA-87 + ECDSA P-521 + SHA512 (RFC 10073).
///
/// This is an X.509-only algorithm: `draft-ietf-tls-composite-mldsa-00` still
/// assigns `mldsa87_ecdsa_secp521r1_sha512` the unassigned code point `TBD5`,
/// so it is not registered in the TLS signature-scheme mapping.
impl Verifier for crypto::mldsa::MlDsa87EcdsaP521Sha512PublicKey {
    const PUBLIC_KEY_ALG_ID: AlgorithmIdentifier = ALG_ID_MLDSA87_ECDSA_P521_SHA512;
    const SIGNATURE_ALG_ID: AlgorithmIdentifier = ALG_ID_MLDSA87_ECDSA_P521_SHA512;

    fn parse(public_key: &[u8]) -> Result<Self, InvalidSignature> {
        let public_key: &[u8; crypto::mldsa::MlDsa87EcdsaP521Sha512PublicKey::SIZE] =
            public_key.try_into().map_err(|_| InvalidSignature)?;
        Ok(Self::from_bytes(public_key))
    }

    fn verify_signature(&self, message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        let signature =
            crypto::mldsa::MlDsa87EcdsaP521Sha512Signature::from_bytes(signature).map_err(|_| InvalidSignature)?;
        self.verify(message, &signature, b"").map_err(|_| InvalidSignature)
    }
}

/// ML-DSA-87 + ECDSA P-521 + SHA512 (X.509 only).
pub(crate) static ML_DSA_87_ECDSA_P521_SHA512: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::mldsa::MlDsa87EcdsaP521Sha512PublicKey>(PhantomData);

/// ML-DSA-87 (FIPS 204 category 5).
pub(crate) static ML_DSA_87: &dyn SignatureVerificationAlgorithm =
    &Algorithm::<crypto::mldsa::MlDsa87PublicKey>(PhantomData);

/// RSA verification algorithm.
///
/// The scheme is stored alongside the verify function: a bare
/// [`crypto::rsa::PublicKey`] does not encode whether to use PKCS#1 v1.5 or
/// PSS, nor which hash. The absent-parameter `AlgorithmIdentifier` variants
/// reuse the same verify function as their present-parameter counterparts.
/// A `crypto` RSA verification method: `(key, signature, message)`.
type RsaVerify = fn(&crypto::rsa::PublicKey, &[u8], &[u8]) -> Result<(), crypto::RsaError>;

#[derive(Debug)]
struct Rsa {
    signature_alg: AlgorithmIdentifier,
    verify: RsaVerify,
}

impl SignatureVerificationAlgorithm for Rsa {
    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::RSA_ENCRYPTION
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        self.signature_alg
    }

    fn verify_signature(&self, public_key: &[u8], message: &[u8], signature: &[u8]) -> Result<(), InvalidSignature> {
        // Parse the key once and verify through it, rather than parsing in the
        // size check and again inside the free function.
        let key = crypto::rsa::PublicKey::from_pkcs1_der(public_key).map_err(|_| InvalidSignature)?;
        if key.modulus_len_bytes() < RSA_MIN_MODULUS_BYTES {
            return Err(InvalidSignature);
        }
        (self.verify)(&key, signature, message).map_err(|_| InvalidSignature)
    }
}

/// RSA PKCS#1 v1.5 with SHA-256.
pub(crate) static RSA_PKCS1_SHA256: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: alg_id::RSA_PKCS1_SHA256,
    verify: crypto::rsa::PublicKey::verify_pkcs1_sha256,
};
/// RSA PKCS#1 v1.5 with SHA-384.
pub(crate) static RSA_PKCS1_SHA384: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: alg_id::RSA_PKCS1_SHA384,
    verify: crypto::rsa::PublicKey::verify_pkcs1_sha384,
};
/// RSA PKCS#1 v1.5 with SHA-512.
pub(crate) static RSA_PKCS1_SHA512: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: alg_id::RSA_PKCS1_SHA512,
    verify: crypto::rsa::PublicKey::verify_pkcs1_sha512,
};
/// RSA-PSS with SHA-256.
pub(crate) static RSA_PSS_SHA256: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: alg_id::RSA_PSS_SHA256,
    verify: crypto::rsa::PublicKey::verify_pss_sha256,
};
/// RSA-PSS with SHA-384.
pub(crate) static RSA_PSS_SHA384: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: alg_id::RSA_PSS_SHA384,
    verify: crypto::rsa::PublicKey::verify_pss_sha384,
};
/// RSA-PSS with SHA-512.
pub(crate) static RSA_PSS_SHA512: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: alg_id::RSA_PSS_SHA512,
    verify: crypto::rsa::PublicKey::verify_pss_sha512,
};
/// RSA PKCS#1 v1.5 with SHA-256, absent `AlgorithmIdentifier` parameters.
pub(crate) static RSA_PKCS1_SHA256_ABSENT_PARAMS: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: ALG_ID_RSA_PKCS1_SHA256_ABSENT_PARAMS,
    verify: crypto::rsa::PublicKey::verify_pkcs1_sha256,
};
/// RSA PKCS#1 v1.5 with SHA-384, absent `AlgorithmIdentifier` parameters.
pub(crate) static RSA_PKCS1_SHA384_ABSENT_PARAMS: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: ALG_ID_RSA_PKCS1_SHA384_ABSENT_PARAMS,
    verify: crypto::rsa::PublicKey::verify_pkcs1_sha384,
};
/// RSA PKCS#1 v1.5 with SHA-512, absent `AlgorithmIdentifier` parameters.
pub(crate) static RSA_PKCS1_SHA512_ABSENT_PARAMS: &dyn SignatureVerificationAlgorithm = &Rsa {
    signature_alg: ALG_ID_RSA_PKCS1_SHA512_ABSENT_PARAMS,
    verify: crypto::rsa::PublicKey::verify_pkcs1_sha512,
};

#[cfg(test)]
mod tests {
    use super::*;

    // Generated with OpenSSL 3.5: an RSA-2048 key, the PKCS#1 public key DER,
    // the message "hello rsa world", and signatures over it.
    const RSA_PUBLIC_KEY: &str = "3082010a0282010100b5fdff68435ed2527e6a4e9e256c63d17439835f83644ef2a7d0e658f30978a1ff1fc4f1b9be1cd5286a2c8f62aaed5d495b455f2e52e3192fad5b445e65986396698371025b687367e2e023c0eb0142b3cf55a0efaf31e850bd23e472c53858928949e1fcce5159aeff9e6d31f1225566dd3f8b34adb1c40031adf95019bfd71d43db1a1d661e35b249abc761a0a568c71a9dd203f54a12c11407a610f265b6694b570ff5ad8bdf970b7e5adae8b89f5eed4b020ccce9304bf675a2f6cd81ceb5ee7e93b050d6b551c2299a60e5780f963993146cf39798d038bdb8cfe69ab1988b17ec9bec0fd5dffad9afae5cd482fbaddd4b6cde3692e8d98a0901d0c7f50203010001";
    const RSA_MESSAGE: &str = "68656c6c6f2072736120776f726c64";
    const RSA_PKCS1_SIGNATURE: &str = "b3282c055f067c1eeb0a838a2ebf84661258153ab2d49befde84d99185f6460dc9b6d0b05671e92b23f0b0143d9f9312ab72e38680470523e06adfc7040cd7e64481760bf63beb39ddb2df522d666e7119b4d8aefc739823b7c90b6ded58afad99cc289f6208c2b1b601b97bb272b4931cc57560b6775df8a2fa7e7653fcbce893d237309c543d7f3c9a985b516ba9f71cc858f289e0fc8ae1f576ddbf0c1224c6abb3fdb66862aa2765cff292755ab75976843b45c6331e1e8b50863e4cbde121a29a6d7074af6d66fe4bbc9b3bebed89dec6065da805f0744ce7b679b8cbbebdbf441ed007ce976dd4ae4b890bec40d8edf7e8805ece87dc3d97d0c6f89f49";
    const RSA_PSS_SIGNATURE: &str = "31b8dd98ebcd5b470e00dba69d76465aac8252d3f67ce50f63606cdddaf8d20685a02d7260e6d4a4731f2899ea36457f68a87050fada7463d5cadd3138f60d35ac42fb042203bfcba36b3a4b47d71da0d2e3155ce00748d30024854f62dc80e0adbad52163f9d53762a3c69be5e5743d86f3d74b7109f2660e945bc25ceab2abc8b83e4a47c1bcc56b69edeee16ba9c53edfc01434ae88719287ec39c70b0abe1f67eeadcaef2741a45c2434c6482def08477fcd56c24b87f829049f1f06fadc67c70c50c4e9a839eaaa01996ebcfa4fc4106a50dbd4379cc8a7fca60f0fa974883fb8d302f1c050513a19d5897ed41fd6f9124157f009e93fd9ec3b5d13b819";

    #[test]
    fn ecdsa_p256_round_trip() {
        let key = crypto::p256::SecretKey::generate().unwrap();
        let public = key.public_key().to_bytes();
        let message = b"a message to be signed";
        let raw = key.sign(message).unwrap();
        let der = crypto::encoding::ecdsa::encode_signature_der(&raw[..32], &raw[32..]);

        assert!(ECDSA_P256_SHA256.verify_signature(&public, message, &der).is_ok());
        assert!(ECDSA_P256_SHA256.verify_signature(&public, b"other", &der).is_err());
    }

    #[test]
    fn ecdsa_p384_round_trip() {
        let key = crypto::p384::SecretKey::generate().unwrap();
        let public = key.public_key().to_bytes();
        let message = b"a message to be signed";
        let raw = key.sign(message).unwrap();
        let der = crypto::encoding::ecdsa::encode_signature_der(&raw[..48], &raw[48..]);

        assert!(ECDSA_P384_SHA384.verify_signature(&public, message, &der).is_ok());
        assert!(ECDSA_P384_SHA384.verify_signature(&public, b"other", &der).is_err());
    }

    #[test]
    fn ecdsa_p521_round_trip() {
        let key = crypto::p521::SecretKey::generate().unwrap();
        let public = key.public_key().to_bytes();
        let message = b"a message to be signed";
        let raw = key.sign(message).unwrap();
        let der = crypto::encoding::ecdsa::encode_signature_der(&raw[..66], &raw[66..]);

        assert!(ECDSA_P521_SHA512.verify_signature(&public, message, &der).is_ok());
        assert!(ECDSA_P521_SHA512.verify_signature(&public, b"other", &der).is_err());
    }

    fn ecdsa_wycheproof_der<F>(algorithm: &dyn SignatureVerificationAlgorithm, vectors: &'static str, reencode: F)
    where
        F: Fn(&[u8]) -> Option<Vec<u8>>,
    {
        let data: json::Value<'_> = json::from_str(vectors).unwrap();

        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;
        for group in data["testGroups"].as_array().unwrap() {
            let public = hex::decode(group["publicKey"]["uncompressed"].as_str().unwrap()).unwrap();

            for test in group["tests"].as_array().unwrap() {
                let message = hex::decode(test["msg"].as_str().unwrap()).unwrap();
                let signature = hex::decode(test["sig"].as_str().unwrap()).unwrap();
                let result = test["result"].as_str().unwrap();
                let tc_id = &test["tcId"];

                match result {
                    "valid" => {
                        assert!(
                            algorithm.verify_signature(&public, &message, &signature).is_ok(),
                            "wycheproof ECDSA DER tcId={tc_id} expected valid but failed"
                        );
                        valid_tested += 1;
                    }
                    "invalid" => {
                        // Wycheproof also flags non-canonical DER encodings of
                        // otherwise valid signatures (for example an extra
                        // leading zero in `r`). The shared DER decoder is
                        // permissive about those, so only require rejection
                        // when re-encoding the decoded signature reproduces
                        // the input byte-for-byte.
                        let canonical = reencode(&signature).is_some_and(|canonical| canonical == signature);
                        if !canonical {
                            continue;
                        }
                        assert!(
                            algorithm.verify_signature(&public, &message, &signature).is_err(),
                            "wycheproof ECDSA DER tcId={tc_id} expected invalid but passed"
                        );
                        invalid_tested += 1;
                    }
                    _ => {}
                }
            }
        }
        assert!(valid_tested > 0, "no valid ECDSA DER wycheproof tests were run");
        assert!(invalid_tested > 0, "no invalid ECDSA DER wycheproof tests were run");
    }

    #[test]
    fn ecdsa_p256_wycheproof_der() {
        ecdsa_wycheproof_der(
            ECDSA_P256_SHA256,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/ecdsa_secp256r1_sha256_test.json"),
            |signature| {
                decode_p256_signature_der(signature)
                    .ok()
                    .map(|raw| crypto::encoding::ecdsa::encode_signature_der(&raw[..32], &raw[32..]))
            },
        );
    }

    #[test]
    fn ecdsa_p384_wycheproof_der() {
        ecdsa_wycheproof_der(
            ECDSA_P384_SHA384,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/ecdsa_secp384r1_sha384_test.json"),
            |signature| {
                decode_p384_signature_der(signature)
                    .ok()
                    .map(|raw| crypto::encoding::ecdsa::encode_signature_der(&raw[..48], &raw[48..]))
            },
        );
    }

    #[test]
    fn ecdsa_p521_wycheproof_der() {
        ecdsa_wycheproof_der(
            ECDSA_P521_SHA512,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/ecdsa_secp521r1_sha512_test.json"),
            |signature| {
                decode_p521_signature_der(signature)
                    .ok()
                    .map(|raw| crypto::encoding::ecdsa::encode_signature_der(&raw[..66], &raw[66..]))
            },
        );
    }

    #[test]
    fn ed25519_round_trip() {
        let key = ed25519::SecretKey::generate().unwrap();
        let public = key.public_key().to_bytes();
        let message = b"a message to be signed";
        let signature = key.sign(message);

        assert!(ED25519.verify_signature(&public, message, &signature).is_ok());
        assert!(ED25519.verify_signature(&public, b"other", &signature).is_err());
    }

    #[test]
    fn ed25519_wycheproof() {
        let data: json::Value<'_> =
            json::from_str(include_str!("../crypto/testdata/wycheproof/testvectors_v1/ed25519_test.json")).unwrap();

        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;
        let mut acceptable_tested = 0u64;
        let mut skipped = 0u64;
        for group in data["testGroups"].as_array().unwrap() {
            let public = hex::decode(group["publicKey"]["pk"].as_str().unwrap()).unwrap();

            for test in group["tests"].as_array().unwrap() {
                let message = hex::decode(test["msg"].as_str().unwrap()).unwrap();
                let signature_hex = test["sig"].as_str().unwrap();
                if signature_hex.len() != 128 {
                    skipped += 1;
                    continue;
                }
                let signature = hex::decode(signature_hex).unwrap();
                let tc_id = &test["tcId"];

                match test["result"].as_str().unwrap() {
                    "valid" => {
                        assert!(
                            ED25519.verify_signature(&public, &message, &signature).is_ok(),
                            "wycheproof Ed25519 tcId={tc_id} expected valid but failed"
                        );
                        valid_tested += 1;
                    }
                    "invalid" => {
                        assert!(
                            ED25519.verify_signature(&public, &message, &signature).is_err(),
                            "wycheproof Ed25519 tcId={tc_id} expected invalid but passed"
                        );
                        invalid_tested += 1;
                    }
                    "acceptable" => acceptable_tested += 1,
                    other => panic!("wycheproof Ed25519 tcId={tc_id}: unexpected result {other}"),
                }
            }
        }
        assert!(valid_tested > 0, "no valid Ed25519 wycheproof tests were run");
        assert!(invalid_tested > 0, "no invalid Ed25519 wycheproof tests were run");
        assert!(acceptable_tested > 0, "no acceptable Ed25519 wycheproof tests were run");
        assert!(skipped > 0, "expected wrong-length Ed25519 signatures to be skipped");
    }

    fn mldsa_wycheproof(algorithm: &dyn SignatureVerificationAlgorithm, vectors: &'static str) {
        let data: json::Value<'_> = json::from_str(vectors).unwrap();
        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;
        let mut skipped = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            let public = hex::decode(group["publicKey"].as_str().unwrap()).unwrap();
            for test in group["tests"].as_array().unwrap() {
                // The TLS/X.509 profile uses an empty FIPS 204 context. Some
                // Wycheproof vectors deliberately use a non-empty context;
                // they are not applicable to this provider's API.
                if test["ctx"].as_str().is_some_and(|ctx| !ctx.is_empty()) {
                    skipped += 1;
                    continue;
                }

                let message = hex::decode(test["msg"].as_str().unwrap()).unwrap();
                let signature = hex::decode(test["sig"].as_str().unwrap()).unwrap();
                let tc_id = &test["tcId"];

                match test["result"].as_str().unwrap() {
                    "valid" => {
                        assert!(
                            algorithm.verify_signature(&public, &message, &signature).is_ok(),
                            "wycheproof ML-DSA tcId={tc_id} expected valid but failed"
                        );
                        valid_tested += 1;
                    }
                    "invalid" => {
                        assert!(
                            algorithm.verify_signature(&public, &message, &signature).is_err(),
                            "wycheproof ML-DSA tcId={tc_id} expected invalid but passed"
                        );
                        invalid_tested += 1;
                    }
                    other => panic!("wycheproof ML-DSA tcId={tc_id}: unexpected result {other}"),
                }
            }
        }
        assert!(valid_tested > 0, "no valid ML-DSA wycheproof tests were run");
        assert!(invalid_tested > 0, "no invalid ML-DSA wycheproof tests were run");
        assert!(skipped > 0, "expected non-empty-context ML-DSA vectors to be skipped");
    }

    #[test]
    fn mldsa44_wycheproof_verify() {
        mldsa_wycheproof(
            ML_DSA_44,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/mldsa_44_verify_test.json"),
        );
    }

    #[test]
    fn mldsa65_wycheproof_verify() {
        mldsa_wycheproof(
            ML_DSA_65,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/mldsa_65_verify_test.json"),
        );
    }

    #[test]
    fn mldsa87_wycheproof_verify() {
        mldsa_wycheproof(
            ML_DSA_87,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/mldsa_87_verify_test.json"),
        );
    }

    fn rsa_wycheproof(algorithm: &dyn SignatureVerificationAlgorithm, vectors: &'static str) {
        let data: json::Value<'_> = json::from_str(vectors).unwrap();
        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            let public = hex::decode(group["publicKeyAsn"].as_str().unwrap()).unwrap();
            for test in group["tests"].as_array().unwrap() {
                let message = hex::decode(test["msg"].as_str().unwrap()).unwrap();
                let signature = hex::decode(test["sig"].as_str().unwrap()).unwrap();
                let tc_id = &test["tcId"];

                match test["result"].as_str().unwrap() {
                    "valid" => {
                        assert!(
                            algorithm.verify_signature(&public, &message, &signature).is_ok(),
                            "wycheproof RSA tcId={tc_id} expected valid but failed"
                        );
                        valid_tested += 1;
                    }
                    "invalid" => {
                        assert!(
                            algorithm.verify_signature(&public, &message, &signature).is_err(),
                            "wycheproof RSA tcId={tc_id} expected invalid but passed"
                        );
                        invalid_tested += 1;
                    }
                    "acceptable" => {}
                    other => panic!("wycheproof RSA tcId={tc_id}: unexpected result {other}"),
                }
            }
        }
        assert!(valid_tested > 0, "no valid RSA wycheproof tests were run");
        assert!(invalid_tested > 0, "no invalid RSA wycheproof tests were run");
    }

    #[test]
    fn rsa_pkcs1_sha256_wycheproof() {
        rsa_wycheproof(
            RSA_PKCS1_SHA256,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/rsa_signature_2048_sha256_test.json"),
        );
    }

    #[test]
    fn rsa_pkcs1_sha384_wycheproof() {
        rsa_wycheproof(
            RSA_PKCS1_SHA384,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/rsa_signature_2048_sha384_test.json"),
        );
    }

    #[test]
    fn rsa_pkcs1_sha512_wycheproof() {
        rsa_wycheproof(
            RSA_PKCS1_SHA512,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/rsa_signature_2048_sha512_test.json"),
        );
    }

    #[test]
    fn rsa_pss_sha256_wycheproof() {
        rsa_wycheproof(
            RSA_PSS_SHA256,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/rsa_pss_2048_sha256_mgf1_32_test.json"),
        );
    }

    #[test]
    fn rsa_pss_sha384_wycheproof() {
        rsa_wycheproof(
            RSA_PSS_SHA384,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/rsa_pss_2048_sha384_mgf1_48_test.json"),
        );
    }

    #[test]
    fn rsa_pss_sha512_wycheproof() {
        rsa_wycheproof(
            RSA_PSS_SHA512,
            include_str!("../crypto/testdata/wycheproof/testvectors_v1/rsa_pss_4096_sha512_mgf1_64_test.json"),
        );
    }

    #[test]
    fn rsa_pkcs1_sha256_openssl_vector() {
        let public = hex::decode(RSA_PUBLIC_KEY).unwrap();
        let message = hex::decode(RSA_MESSAGE).unwrap();
        let signature = hex::decode(RSA_PKCS1_SIGNATURE).unwrap();

        assert!(RSA_PKCS1_SHA256.verify_signature(&public, &message, &signature).is_ok());
        assert!(
            RSA_PKCS1_SHA256
                .verify_signature(&public, b"tampered", &signature)
                .is_err()
        );
    }

    #[test]
    fn rsa_pss_sha256_openssl_vector() {
        let public = hex::decode(RSA_PUBLIC_KEY).unwrap();
        let message = hex::decode(RSA_MESSAGE).unwrap();
        let signature = hex::decode(RSA_PSS_SIGNATURE).unwrap();

        assert!(RSA_PSS_SHA256.verify_signature(&public, &message, &signature).is_ok());
        assert!(
            RSA_PSS_SHA256
                .verify_signature(&public, b"tampered", &signature)
                .is_err()
        );
    }

    #[test]
    fn algorithm_identifiers_match_expectations() {
        assert_eq!(ECDSA_P256_SHA256.public_key_alg_id(), alg_id::ECDSA_P256);
        assert_eq!(ECDSA_P256_SHA256.signature_alg_id(), alg_id::ECDSA_SHA256);
        assert_eq!(ECDSA_P384_SHA384.public_key_alg_id(), alg_id::ECDSA_P384);
        assert_eq!(ECDSA_P521_SHA512.public_key_alg_id(), alg_id::ECDSA_P521);
        assert_eq!(ECDSA_P521_SHA512.signature_alg_id(), alg_id::ECDSA_SHA512);
        assert_eq!(ED25519.public_key_alg_id(), alg_id::ED25519);
        assert_eq!(ED25519.signature_alg_id(), alg_id::ED25519);
        assert_eq!(ML_DSA_87_ED448_SHAKE256.public_key_alg_id(), ALG_ID_MLDSA87_ED448_SHAKE256);
        assert_eq!(ML_DSA_87_ED448_SHAKE256.signature_alg_id(), ALG_ID_MLDSA87_ED448_SHAKE256);
        assert_eq!(
            ML_DSA_87_ECDSA_P384_SHA512.public_key_alg_id(),
            ALG_ID_MLDSA87_ECDSA_P384_SHA512
        );
        assert_eq!(ML_DSA_87_ECDSA_P384_SHA512.signature_alg_id(), ALG_ID_MLDSA87_ECDSA_P384_SHA512);
        assert_eq!(
            ML_DSA_87_ECDSA_P521_SHA512.public_key_alg_id(),
            ALG_ID_MLDSA87_ECDSA_P521_SHA512
        );
        assert_eq!(ML_DSA_87_ECDSA_P521_SHA512.signature_alg_id(), ALG_ID_MLDSA87_ECDSA_P521_SHA512);
        assert_eq!(RSA_PSS_SHA256.public_key_alg_id(), alg_id::RSA_ENCRYPTION);
        assert_eq!(RSA_PSS_SHA256.signature_alg_id(), alg_id::RSA_PSS_SHA256);
        assert_eq!(RSA_PKCS1_SHA512.signature_alg_id(), alg_id::RSA_PKCS1_SHA512);
    }

    #[test]
    fn rsa_pkcs1_absent_params_variants() {
        // The absent-parameter encodings are the bare OID, without the `NULL`.
        assert_eq!(
            RSA_PKCS1_SHA256_ABSENT_PARAMS.signature_alg_id().as_ref(),
            &[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]
        );
        assert_ne!(
            RSA_PKCS1_SHA256_ABSENT_PARAMS.signature_alg_id(),
            RSA_PKCS1_SHA256.signature_alg_id()
        );
        assert_eq!(RSA_PKCS1_SHA384_ABSENT_PARAMS.public_key_alg_id(), alg_id::RSA_ENCRYPTION);
        assert_eq!(RSA_PKCS1_SHA512_ABSENT_PARAMS.public_key_alg_id(), alg_id::RSA_ENCRYPTION);
    }

    #[test]
    fn rsa_pkcs1_absent_params_verifies_signatures() {
        let public = hex::decode(RSA_PUBLIC_KEY).unwrap();
        let message = hex::decode(RSA_MESSAGE).unwrap();
        let signature = hex::decode(RSA_PKCS1_SIGNATURE).unwrap();

        assert!(
            RSA_PKCS1_SHA256_ABSENT_PARAMS
                .verify_signature(&public, &message, &signature)
                .is_ok()
        );
        assert!(
            RSA_PKCS1_SHA256_ABSENT_PARAMS
                .verify_signature(&public, b"tampered", &signature)
                .is_err()
        );
    }

    #[test]
    fn mapping_covers_all_tls_algorithms() {
        for (_, algorithms) in ALGORITHMS.mapping {
            for algorithm in *algorithms {
                assert!(
                    ALGORITHMS.all.iter().any(|a| core::ptr::eq(*a, *algorithm)),
                    "{:?} is not present in the all list",
                    algorithm
                );
            }
        }
    }

    #[test]
    fn composite_mldsa_is_x509_only() {
        for algorithm in [
            ML_DSA_87_ED448_SHAKE256,
            ML_DSA_87_ECDSA_P384_SHA512,
            ML_DSA_87_ECDSA_P521_SHA512,
        ] {
            assert!(
                ALGORITHMS
                    .all
                    .iter()
                    .any(|candidate| core::ptr::eq(*candidate, algorithm)),
                "the composite verifier must be available for X.509 chains"
            );
            assert!(
                !ALGORITHMS
                    .mapping
                    .iter()
                    .any(|(_, algorithms)| algorithms.iter().any(|candidate| core::ptr::eq(*candidate, algorithm))),
                "the composite verifier must not be registered for TLS handshake schemes"
            );
        }
    }

    #[test]
    fn mldsa_round_trips() {
        let seed = [7u8; 32];
        let message = b"a message to be signed";

        let key = crypto::mldsa::MlDsa44SecretKey::new(&seed);
        let public = key.public_key().to_bytes();
        let signature = key.sign(message, b"").unwrap();
        assert!(ML_DSA_44.verify_signature(&public, message, &signature).is_ok());
        assert!(ML_DSA_44.verify_signature(&public, b"other", &signature).is_err());

        let key = crypto::mldsa::MlDsa65SecretKey::new(&seed);
        let public = key.public_key().to_bytes();
        let signature = key.sign(message, b"").unwrap();
        assert!(ML_DSA_65.verify_signature(&public, message, &signature).is_ok());
        assert!(ML_DSA_65.verify_signature(&public, b"other", &signature).is_err());

        let key = crypto::mldsa::MlDsa87SecretKey::new(&seed);
        let public = key.public_key().to_bytes();
        let signature = key.sign(message, b"").unwrap();
        assert!(ML_DSA_87.verify_signature(&public, message, &signature).is_ok());
        assert!(ML_DSA_87.verify_signature(&public, b"other", &signature).is_err());
    }

    #[test]
    fn mldsa_rejects_wrong_length_public_key() {
        let key = crypto::mldsa::MlDsa65SecretKey::new(&[9u8; 32]);
        let signature = key.sign(b"message", b"").unwrap();

        assert!(ML_DSA_65.verify_signature(&[0u8; 10], b"message", &signature).is_err());
        assert!(
            ML_DSA_65
                .verify_signature(&key.public_key().to_bytes(), b"message", &signature[..10])
                .is_err()
        );
    }

    ////////////////////////////////////////////////////////////////////////////////////////////////
    // RFC 10073 composite ML-DSA-87 + Ed448 + SHAKE256
    ////////////////////////////////////////////////////////////////////////////////////////////////

    const COMPOSITE_ED448_VECTORS: &str =
        include_str!("../crypto/testdata/mldsa/composite_mldsa87_ed448_shake256.json");

    #[derive(json::Decode)]
    struct CompositeEd448Vectors {
        m: String,
        tests: Vec<CompositeEd448TestCase>,
    }

    #[derive(json::Decode)]
    struct CompositeEd448TestCase {
        #[json(rename = "tcId")]
        tc_id: String,
        pk: String,
        #[json(rename = "s")]
        signature: String,
        #[json(rename = "sWithContext")]
        signature_with_context: String,
        x5c: String,
    }

    fn base64_field(value: &str) -> Vec<u8> {
        base64::decode(value, base64::Alphabet::Standard).expect("test vector is valid base64")
    }

    /// Reads one DER TLV, returning `(full_tlv, content)`.
    fn read_tlv<'a>(data: &'a [u8], position: &mut usize) -> (&'a [u8], &'a [u8]) {
        let start = *position;
        assert!(data.len() > start + 1, "truncated DER");
        let first = data[start + 1];
        let (header_len, len) = match first {
            0x00..=0x7f => (2, first as usize),
            0x81..=0x84 => {
                let n = (first & 0x7f) as usize;
                assert!(data.len() >= start + 2 + n, "truncated DER length");
                let mut len = 0usize;
                for byte in &data[start + 2..start + 2 + n] {
                    len = (len << 8) | *byte as usize;
                }
                (2 + n, len)
            }
            _ => panic!("unsupported DER length"),
        };
        let content_start = start + header_len;
        let end = content_start + len;
        assert!(end <= data.len(), "truncated DER value");
        *position = end;
        (&data[start..end], &data[content_start..end])
    }

    /// Extracts `(tbs_certificate, subject_public_key, signature)` from a
    /// certificate. The signature is the BIT STRING contents without the
    /// unused-bits byte.
    fn parse_certificate(der: &[u8]) -> (&[u8], &[u8], &[u8]) {
        let mut position = 0;
        let (_, certificate) = read_tlv(der, &mut position);

        let mut position = 0;
        let (tbs, tbs_content) = read_tlv(certificate, &mut position);
        let (_, _signature_algorithm) = read_tlv(certificate, &mut position);
        let (_, signature_bit_string) = read_tlv(certificate, &mut position);
        assert_eq!(signature_bit_string[0], 0, "only byte-aligned signatures are supported");
        let signature = &signature_bit_string[1..];

        let mut position = 0;
        let mut first = read_tlv(tbs_content, &mut position);
        // version [0] is optional.
        if first.0[0] == 0xa0 {
            first = read_tlv(tbs_content, &mut position);
        }
        assert_eq!(first.0[0], 0x02, "expected serialNumber");
        let (_, _signature_algorithm) = read_tlv(tbs_content, &mut position);
        let (_, _issuer) = read_tlv(tbs_content, &mut position);
        let (_, _validity) = read_tlv(tbs_content, &mut position);
        let (_, _subject) = read_tlv(tbs_content, &mut position);
        let (_, spki) = read_tlv(tbs_content, &mut position);

        let mut position = 0;
        let (_, _algorithm) = read_tlv(spki, &mut position);
        let (_, public_key_bit_string) = read_tlv(spki, &mut position);
        assert_eq!(public_key_bit_string[0], 0, "only byte-aligned public keys are supported");
        let public_key = &public_key_bit_string[1..];

        (tbs, public_key, signature)
    }

    #[test]
    fn mldsa87_ed448_shake256_rfc10073_vector() {
        let vectors: CompositeEd448Vectors = json::from_str(COMPOSITE_ED448_VECTORS).unwrap();
        assert_eq!(vectors.tests.len(), 1);
        let test = &vectors.tests[0];
        assert_eq!(test.tc_id, "id-MLDSA87-Ed448-SHAKE256");

        let message = base64_field(&vectors.m);
        let public_key = base64_field(&test.pk);
        let signature = base64_field(&test.signature);

        ML_DSA_87_ED448_SHAKE256
            .verify_signature(&public_key, &message, &signature)
            .expect("RFC 10073 signature must verify");

        let mut tampered = signature.clone();
        tampered[0] ^= 1;
        assert!(
            ML_DSA_87_ED448_SHAKE256
                .verify_signature(&public_key, &message, &tampered)
                .is_err()
        );

        // The TLS/X.509 profile uses an empty application context. The
        // context-bound vector must not verify through this interface.
        let signature_with_context = base64_field(&test.signature_with_context);
        assert!(
            ML_DSA_87_ED448_SHAKE256
                .verify_signature(&public_key, &message, &signature_with_context)
                .is_err()
        );

        // The self-signed RFC 10073 certificate must validate with the same
        // algorithm.
        let certificate = base64_field(&test.x5c);
        let (tbs, certificate_public_key, certificate_signature) = parse_certificate(&certificate);
        assert_eq!(certificate_public_key, &public_key[..]);
        ML_DSA_87_ED448_SHAKE256
            .verify_signature(certificate_public_key, tbs, certificate_signature)
            .expect("the RFC 10073 self-signed certificate signature must verify");
    }

    const COMPOSITE_P384_VECTORS: &str =
        include_str!("../crypto/testdata/mldsa/composite_mldsa87_ecdsa_p384_sha512.json");
    const COMPOSITE_P521_VECTORS: &str =
        include_str!("../crypto/testdata/mldsa/composite_mldsa87_ecdsa_p521_sha512.json");

    fn check_composite_ecdsa_vector(
        vectors_json: &str,
        expected_tc_id: &str,
        algorithm: &dyn SignatureVerificationAlgorithm,
    ) {
        let vectors: CompositeEd448Vectors = json::from_str(vectors_json).unwrap();
        assert_eq!(vectors.tests.len(), 1);
        let test = &vectors.tests[0];
        assert_eq!(test.tc_id, expected_tc_id);

        let message = base64_field(&vectors.m);
        let public_key = base64_field(&test.pk);
        let signature = base64_field(&test.signature);

        algorithm
            .verify_signature(&public_key, &message, &signature)
            .expect("RFC 10073 signature must verify");

        let mut tampered = signature.clone();
        tampered[0] ^= 1;
        assert!(algorithm.verify_signature(&public_key, &message, &tampered).is_err());

        // The TLS/X.509 profile uses an empty application context. The
        // context-bound vector must not verify through this interface.
        let signature_with_context = base64_field(&test.signature_with_context);
        assert!(
            algorithm
                .verify_signature(&public_key, &message, &signature_with_context)
                .is_err()
        );

        // The self-signed RFC 10073 certificate must validate with the same
        // algorithm.
        let certificate = base64_field(&test.x5c);
        let (tbs, certificate_public_key, certificate_signature) = parse_certificate(&certificate);
        assert_eq!(certificate_public_key, &public_key[..]);
        algorithm
            .verify_signature(certificate_public_key, tbs, certificate_signature)
            .expect("the RFC 10073 self-signed certificate signature must verify");
    }

    #[test]
    fn mldsa87_ecdsa_p384_sha512_rfc10073_vector() {
        check_composite_ecdsa_vector(
            COMPOSITE_P384_VECTORS,
            "id-MLDSA87-ECDSA-P384-SHA512",
            ML_DSA_87_ECDSA_P384_SHA512,
        );
    }

    #[test]
    fn mldsa87_ecdsa_p521_sha512_rfc10073_vector() {
        check_composite_ecdsa_vector(
            COMPOSITE_P521_VECTORS,
            "id-MLDSA87-ECDSA-P521-SHA512",
            ML_DSA_87_ECDSA_P521_SHA512,
        );
    }
}
