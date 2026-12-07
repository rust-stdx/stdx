//! Composite ML-DSA signatures: ML-DSA-87 combined with ECDSA P-384 or P-521.
//!
//! This module implements the following algorithms from [RFC 10073]:
//!
//! | Algorithm | Public key | Private key | Signature |
//! | --- | --- | --- | --- |
//! | `id-MLDSA87-ECDSA-P384-SHA512` | 2689 B | 96 B | 4731 B max |
//! | `id-MLDSA87-ECDSA-P521-SHA512` | 2725 B | 114 B | 4766 B max |
//!
//! The corresponding PKCS#8 `PrivateKeyInfo` encodings are 115 and 134 bytes.
//!
//! Both schemes use ML-DSA-87 and a SHA-512 composite pre-hash. The
//! traditional component is ECDSA with the curve's standard hash: SHA-384 for
//! P-384 and SHA-512 for P-521.
//!
//! # Encodings
//!
//! A composite public key, private key and signature are the concatenation of
//! the component encodings:
//!
//! | Value | Encoding |
//! | --- | --- |
//! | Public key | ML-DSA public key ‖ uncompressed EC point |
//! | Private key | ML-DSA seed ‖ RFC 5915 `ECPrivateKey` |
//! | Signature | ML-DSA signature ‖ `ECDSA-Sig-Value` DER |
//!
//! The EC public key is the uncompressed X9.62 form (`0x04 || X || Y`). The EC
//! private key is an RFC 5915 `ECPrivateKey` with `version = 1`, the curve's
//! `NamedCurve` OID in `[0] parameters`, and no `[1] publicKey` field. The EC
//! signature is DER, so a composite signature has a variable length up to
//! [`MlDsa87EcdsaP384Sha512Signature::MAX_SIZE`] or
//! [`MlDsa87EcdsaP521Sha512Signature::MAX_SIZE`].
//!
//! # Construction
//!
//! Both components sign the same message representative:
//!
//! ```text
//! M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ SHA-512(M)
//! ```
//!
//! `Prefix` is the fixed ASCII string `CompositeAlgorithmSignatures2025`. The
//! label is `COMPSIG-MLDSA87-ECDSA-P384-SHA512` or
//! `COMPSIG-MLDSA87-ECDSA-P521-SHA512`. The ML-DSA component signs `M'` with
//! the label as its FIPS 204 context string. The ECDSA component signs `M'`
//! with the curve's standard hash.
//!
//! # Signing
//!
//! Build a private key from its interoperable encoding with
//! [`MlDsa87EcdsaP384Sha512SecretKey::new`] or
//! [`MlDsa87EcdsaP521Sha512SecretKey::new`] (or use `generate` for a fresh
//! random key), then call `sign` (hedged/randomized ML-DSA nonce) or
//! `sign_derand` (deterministic for a fixed nonce). The ECDSA component uses
//! deterministic RFC 6979 nonces. Signing is stateless and never allocates.
//!
//! The expanded ML-DSA key is cached inside the private key. The expanded
//! secret key is large (about 82 KiB for ML-DSA-87); keep it in long-lived
//! storage or box it rather than creating it in a deeply nested call.
//!
//! # Pre-hashing large messages
//!
//! `sign_prehashed` and `verify_prehashed` accept an already-computed 64-byte
//! `SHA-512(M)` digest, so a large message can be streamed through
//! `MlDsa87Ecdsa*Sha512MessageRepresentative::hasher` instead of being held in
//! memory.
//!
//! # Verification
//!
//! `verify` returns `Ok(())` only when both component signatures verify.
//! ECDSA verification is permissive: both low-s and high-s signatures are
//! accepted, as required by RFC 10073's test vectors. The EC public key is
//! decoded strictly on every verification and must be an uncompressed point.
//!
//! # Security
//!
//! Composite ML-DSA is EUF-CMA secure if at least one component is, but it is
//! **not** SUF-CMA secure when the traditional component is ECDSA. Do not use
//! these schemes where strong unforgeability is required. The component keys
//! must be freshly generated for the composite: never reuse an ML-DSA or ECDSA
//! key that is also used standalone or in another composite, and do not treat
//! the component signatures as independent signatures.
//!
//! [RFC 10073]: https://www.rfc-editor.org/rfc/rfc10073

use super::{
    MlDsa87PublicKey, MlDsa87SecretKey,
    composite_common::{PH_SIZE, PREFIX, write_message_representative},
    mldsa::{MlDsaError, SEED_SIZE as ML_DSA_SEED_SIZE},
    mldsa87::{ML_DSA_87_PUBLIC_KEY_SIZE, ML_DSA_87_SIGNATURE_SIZE},
};
use crate::{
    EllipticCurveError, Hasher, RandomError,
    encoding::ecdsa_der::{self, EcdsaError},
    p384, p521,
    sha2::Sha512,
};

/// Maximum length in bytes of the application context string.
const CONTEXT_MAX_LEN: usize = 255;

const P384_LABEL: &[u8] = b"COMPSIG-MLDSA87-ECDSA-P384-SHA512";
const P521_LABEL: &[u8] = b"COMPSIG-MLDSA87-ECDSA-P521-SHA512";

const SECP384R1_OID: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const SECP521R1_OID: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x23];

const P384_PUBLIC_KEY_SIZE: usize = 97;
const P521_PUBLIC_KEY_SIZE: usize = 133;

const P384_PRIVATE_KEY_DER_SIZE: usize = 64;
const P521_PRIVATE_KEY_DER_SIZE: usize = 82;

const P384_SIGNATURE_DER_MAX_SIZE: usize = 104;
const P521_SIGNATURE_DER_MAX_SIZE: usize = 139;

/// Error type shared by the ECDSA composite ML-DSA schemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlDsa87EcdsaError {
    /// The context string is longer than 255 bytes.
    ContextTooLong,
    /// The private key encoding is malformed, uses the wrong curve, or is not
    /// a valid private scalar.
    InvalidPrivateKey,
    /// A public key is malformed, uses a compressed point, or is not a valid
    /// point on the expected curve.
    InvalidPublicKey,
    /// A signature is malformed or does not verify.
    InvalidSignature,
    /// The ML-DSA signing rejection loop exceeded the FIPS 204 limit of 814
    /// iterations. This is statistically impossible in practice and indicates
    /// a fault or a broken random number generator.
    RetryLimitExceeded,
    /// No random number generator is available or it failed.
    Random(RandomError),
    /// An ECDSA signature or private key DER encoding was malformed.
    Der(EcdsaError),
    /// The ECDSA component failed (for example, the RFC 6979 signing loop
    /// exhausted its retries).
    Ecdsa(EllipticCurveError),
}

impl core::fmt::Display for MlDsa87EcdsaError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MlDsa87EcdsaError::ContextTooLong => write!(f, "context length exceeds 255 bytes"),
            MlDsa87EcdsaError::InvalidPrivateKey => write!(f, "private key is not valid"),
            MlDsa87EcdsaError::InvalidPublicKey => write!(f, "public key is not valid"),
            MlDsa87EcdsaError::InvalidSignature => write!(f, "signature is not valid"),
            MlDsa87EcdsaError::RetryLimitExceeded => write!(f, "signing retry limit exceeded"),
            MlDsa87EcdsaError::Random(err) => write!(f, "{err}"),
            MlDsa87EcdsaError::Der(err) => write!(f, "{err}"),
            MlDsa87EcdsaError::Ecdsa(err) => write!(f, "ECDSA component failed: {err}"),
        }
    }
}

impl core::error::Error for MlDsa87EcdsaError {}

impl From<MlDsaError> for MlDsa87EcdsaError {
    fn from(err: MlDsaError) -> Self {
        match err {
            MlDsaError::ContextTooLong => MlDsa87EcdsaError::ContextTooLong,
            MlDsaError::InvalidSignature | MlDsaError::InvalidSignatureLength => MlDsa87EcdsaError::InvalidSignature,
            MlDsaError::InvalidPublicKey => MlDsa87EcdsaError::InvalidPublicKey,
            MlDsaError::RetryLimitExceeded => MlDsa87EcdsaError::RetryLimitExceeded,
            MlDsaError::Random(err) => MlDsa87EcdsaError::Random(err),
        }
    }
}

impl From<RandomError> for MlDsa87EcdsaError {
    fn from(err: RandomError) -> Self {
        MlDsa87EcdsaError::Random(err)
    }
}

impl From<EcdsaError> for MlDsa87EcdsaError {
    fn from(err: EcdsaError) -> Self {
        MlDsa87EcdsaError::Der(err)
    }
}

fn random_error(err: EllipticCurveError) -> MlDsa87EcdsaError {
    match err {
        EllipticCurveError::Random(err) => MlDsa87EcdsaError::Random(err),
        _ => MlDsa87EcdsaError::Random(RandomError::Unspecified),
    }
}

fn message_representative_from_prehash(
    label: &[u8],
    prehash: &[u8; PH_SIZE],
    ctx: &[u8],
    out: &mut [u8],
) -> Result<usize, MlDsa87EcdsaError> {
    if ctx.len() > CONTEXT_MAX_LEN {
        return Err(MlDsa87EcdsaError::ContextTooLong);
    }
    Ok(write_message_representative(label, prehash, ctx, out))
}

fn message_representative_from_message(
    label: &[u8],
    message: &[u8],
    ctx: &[u8],
    out: &mut [u8],
) -> Result<usize, MlDsa87EcdsaError> {
    if ctx.len() > CONTEXT_MAX_LEN {
        return Err(MlDsa87EcdsaError::ContextTooLong);
    }
    let mut prehash = [0u8; PH_SIZE];
    prehash.copy_from_slice(Sha512::hash(message).as_ref());
    message_representative_from_prehash(label, &prehash, ctx, out)
}

fn split_public_key(bytes: &[u8], ecdsa_len: usize) -> (&[u8; ML_DSA_87_PUBLIC_KEY_SIZE], &[u8]) {
    let (mldsa, ecdsa) = bytes.split_at(ML_DSA_87_PUBLIC_KEY_SIZE);
    debug_assert_eq!(ecdsa.len(), ecdsa_len);
    (
        mldsa
            .try_into()
            .expect("ML-DSA public key length is checked by split_at"),
        ecdsa,
    )
}

fn validate_ecdsa_signature(der: &[u8], raw: &mut [u8]) -> Result<(), MlDsa87EcdsaError> {
    ecdsa_der::decode_signature_der(der, raw).map_err(MlDsa87EcdsaError::Der)
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-87 + ECDSA P-384 + SHA-512
////////////////////////////////////////////////////////////////////////////////////////////////////

/// An ML-DSA-87-ECDSA-P384-SHA512 message representative.
///
/// This is `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ SHA-512(M)`. Both component
/// signatures sign this value: ML-DSA-87 with [`Self::LABEL`] as its FIPS 204
/// context string, and ECDSA P-384 with SHA-384.
#[derive(Clone, PartialEq, Eq)]
pub struct MlDsa87EcdsaP384Sha512MessageRepresentative {
    bytes: [u8; Self::MAX_SIZE],
    len: usize,
}

impl MlDsa87EcdsaP384Sha512MessageRepresentative {
    /// Maximum size in bytes of the message representative.
    pub const MAX_SIZE: usize = PREFIX.len() + Self::LABEL.len() + 1 + Self::CONTEXT_MAX_LEN + PH_SIZE;

    /// Maximum length in bytes of the application context string.
    pub const CONTEXT_MAX_LEN: usize = CONTEXT_MAX_LEN;

    /// Signature label for `id-MLDSA87-ECDSA-P384-SHA512` (RFC 10073).
    pub const LABEL: &[u8] = P384_LABEL;

    /// Returns a SHA-512 hasher for computing `PH(M) = SHA-512(M)`.
    pub fn hasher() -> Sha512 {
        Sha512::new()
    }

    /// Builds the message representative for `message` and `ctx`.
    ///
    /// Returns [`MlDsa87EcdsaError::ContextTooLong`] when `ctx` exceeds 255
    /// bytes.
    pub fn from_message(message: &[u8], ctx: &[u8]) -> Result<Self, MlDsa87EcdsaError> {
        let mut bytes = [0u8; Self::MAX_SIZE];
        let len = message_representative_from_message(Self::LABEL, message, ctx, &mut bytes)?;
        Ok(Self {
            bytes,
            len,
        })
    }

    /// Builds the message representative from an already-computed 64-byte
    /// `SHA-512(M)` pre-hash and `ctx`.
    ///
    /// Returns [`MlDsa87EcdsaError::ContextTooLong`] when `ctx` exceeds 255
    /// bytes.
    pub fn from_prehash(prehash: &[u8; 64], ctx: &[u8]) -> Result<Self, MlDsa87EcdsaError> {
        let mut bytes = [0u8; Self::MAX_SIZE];
        let len = message_representative_from_prehash(Self::LABEL, prehash, ctx, &mut bytes)?;
        Ok(Self {
            bytes,
            len,
        })
    }

    /// Returns the encoded message representative.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl AsRef<[u8]> for MlDsa87EcdsaP384Sha512MessageRepresentative {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl core::fmt::Debug for MlDsa87EcdsaP384Sha512MessageRepresentative {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("MlDsa87EcdsaP384Sha512MessageRepresentative")
            .field(&self.as_bytes())
            .finish()
    }
}

/// An ML-DSA-87-ECDSA-P384-SHA512 signature.
///
/// The encoding is the ML-DSA-87 signature (4627 bytes) followed by an
/// `ECDSA-Sig-Value` DER structure. The DER length varies, up to
/// [`Self::MAX_SIZE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlDsa87EcdsaP384Sha512Signature {
    bytes: [u8; Self::MAX_SIZE],
    len: usize,
}

impl MlDsa87EcdsaP384Sha512Signature {
    /// Maximum size in bytes of an encoded signature.
    pub const MAX_SIZE: usize = ML_DSA_87_SIGNATURE_SIZE + P384_SIGNATURE_DER_MAX_SIZE;

    /// Size in bytes of the fixed ML-DSA component.
    pub const MLDSA_SIZE: usize = ML_DSA_87_SIGNATURE_SIZE;

    /// Maximum size in bytes of the DER-encoded ECDSA component.
    pub const ECDSA_MAX_SIZE: usize = P384_SIGNATURE_DER_MAX_SIZE;

    /// Creates a signature from its encoded form.
    ///
    /// Returns [`MlDsa87EcdsaError::InvalidSignature`] when the input has the
    /// wrong length or the ECDSA component is not valid DER.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MlDsa87EcdsaError> {
        if bytes.len() < Self::MLDSA_SIZE || bytes.len() > Self::MAX_SIZE {
            return Err(MlDsa87EcdsaError::InvalidSignature);
        }
        let mut out = [0u8; Self::MAX_SIZE];
        out[..bytes.len()].copy_from_slice(bytes);
        let mut raw = [0u8; 96];
        validate_ecdsa_signature(&out[Self::MLDSA_SIZE..bytes.len()], &mut raw)
            .map_err(|_| MlDsa87EcdsaError::InvalidSignature)?;
        Ok(Self {
            bytes: out,
            len: bytes.len(),
        })
    }

    /// Returns the encoded signature.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// Returns the length in bytes of the encoded signature.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the signature is empty. A valid signature is never
    /// empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Combines externally produced component signatures.
    ///
    /// Returns [`MlDsa87EcdsaError::InvalidSignature`] when `ecdsa_der` is too
    /// long or is not valid DER.
    pub fn from_parts(mldsa: &[u8; ML_DSA_87_SIGNATURE_SIZE], ecdsa_der: &[u8]) -> Result<Self, MlDsa87EcdsaError> {
        if ecdsa_der.len() > Self::ECDSA_MAX_SIZE {
            return Err(MlDsa87EcdsaError::InvalidSignature);
        }
        let mut raw = [0u8; 96];
        validate_ecdsa_signature(ecdsa_der, &mut raw).map_err(|_| MlDsa87EcdsaError::InvalidSignature)?;

        let mut bytes = [0u8; Self::MAX_SIZE];
        bytes[..ML_DSA_87_SIGNATURE_SIZE].copy_from_slice(mldsa);
        bytes[ML_DSA_87_SIGNATURE_SIZE..ML_DSA_87_SIGNATURE_SIZE + ecdsa_der.len()].copy_from_slice(ecdsa_der);
        Ok(Self {
            bytes,
            len: ML_DSA_87_SIGNATURE_SIZE + ecdsa_der.len(),
        })
    }

    /// Splits the signature into its component signatures.
    pub fn to_parts(&self) -> (&[u8; ML_DSA_87_SIGNATURE_SIZE], &[u8]) {
        (
            self.bytes[..ML_DSA_87_SIGNATURE_SIZE]
                .try_into()
                .expect("the signature always contains the ML-DSA component"),
            &self.bytes[ML_DSA_87_SIGNATURE_SIZE..self.len],
        )
    }
}

impl AsRef<[u8]> for MlDsa87EcdsaP384Sha512Signature {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl TryFrom<&[u8]> for MlDsa87EcdsaP384Sha512Signature {
    type Error = MlDsa87EcdsaError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Self::from_bytes(bytes)
    }
}

/// An ML-DSA-87-ECDSA-P384-SHA512 public key.
///
/// Verification is stateless. Build it from its 2689-byte encoding with
/// [`from_bytes`](Self::from_bytes) and call [`verify`](Self::verify) with a
/// message, signature and optional context.
///
/// The ECDSA public key is validated lazily during verification:
/// [`from_bytes`](Self::from_bytes) does not parse the key material, matching
/// RFC 10073's rule that deserialization does not check well-formedness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlDsa87EcdsaP384Sha512PublicKey {
    bytes: [u8; Self::SIZE],
}

impl MlDsa87EcdsaP384Sha512PublicKey {
    /// Size in bytes of an encoded public key.
    pub const SIZE: usize = ML_DSA_87_PUBLIC_KEY_SIZE + P384_PUBLIC_KEY_SIZE;

    /// Maximum size in bytes of an encoded signature.
    pub const SIGNATURE_MAX_SIZE: usize = MlDsa87EcdsaP384Sha512Signature::MAX_SIZE;

    /// Maximum length in bytes of the application context string.
    pub const CONTEXT_MAX_LEN: usize = CONTEXT_MAX_LEN;

    /// Signature label for `id-MLDSA87-ECDSA-P384-SHA512` (RFC 10073).
    pub const LABEL: &[u8] = P384_LABEL;

    /// Creates a public key from its 2689-byte encoded form.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            bytes: *bytes,
        }
    }

    /// Returns the 2689-byte encoded form of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        self.bytes
    }

    /// Verifies a signature over `message` with the optional context `ctx`.
    ///
    /// Returns [`MlDsa87EcdsaError::ContextTooLong`] if `ctx` exceeds 255
    /// bytes, [`MlDsa87EcdsaError::InvalidPublicKey`] if the ECDSA public key
    /// cannot be decoded, and [`MlDsa87EcdsaError::InvalidSignature`] if either
    /// component signature does not verify.
    pub fn verify(
        &self,
        message: &[u8],
        signature: &MlDsa87EcdsaP384Sha512Signature,
        ctx: &[u8],
    ) -> Result<(), MlDsa87EcdsaError> {
        let m_prime = MlDsa87EcdsaP384Sha512MessageRepresentative::from_message(message, ctx)?;
        self.verify_representative(m_prime.as_bytes(), signature)
    }

    /// Verifies a signature over an already-computed 64-byte `SHA-512(M)`
    /// pre-hash with the optional context `ctx`.
    pub fn verify_prehashed(
        &self,
        prehash: &[u8; 64],
        signature: &MlDsa87EcdsaP384Sha512Signature,
        ctx: &[u8],
    ) -> Result<(), MlDsa87EcdsaError> {
        let m_prime = MlDsa87EcdsaP384Sha512MessageRepresentative::from_prehash(prehash, ctx)?;
        self.verify_representative(m_prime.as_bytes(), signature)
    }

    fn verify_representative(
        &self,
        m_prime: &[u8],
        signature: &MlDsa87EcdsaP384Sha512Signature,
    ) -> Result<(), MlDsa87EcdsaError> {
        let (mldsa_public_key, ecdsa_public_key) = split_public_key(&self.bytes, P384_PUBLIC_KEY_SIZE);
        if ecdsa_public_key.first() != Some(&0x04) {
            return Err(MlDsa87EcdsaError::InvalidPublicKey);
        }
        let ecdsa_public_key =
            p384::PublicKey::from_bytes(ecdsa_public_key).map_err(|_| MlDsa87EcdsaError::InvalidPublicKey)?;

        let (mldsa_signature, ecdsa_signature) = signature.to_parts();
        let mut raw_signature = [0u8; 96];
        validate_ecdsa_signature(ecdsa_signature, &mut raw_signature)
            .map_err(|_| MlDsa87EcdsaError::InvalidSignature)?;

        MlDsa87PublicKey::from_bytes(mldsa_public_key).verify(m_prime, mldsa_signature, Self::LABEL)?;
        ecdsa_public_key
            .verify(m_prime, &raw_signature)
            .map_err(|_| MlDsa87EcdsaError::InvalidSignature)?;
        Ok(())
    }
}

impl From<&[u8; MlDsa87EcdsaP384Sha512PublicKey::SIZE]> for MlDsa87EcdsaP384Sha512PublicKey {
    fn from(bytes: &[u8; MlDsa87EcdsaP384Sha512PublicKey::SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa87EcdsaP384Sha512PublicKey {
    type Error = MlDsa87EcdsaError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; Self::SIZE] = bytes.try_into().map_err(|_| MlDsa87EcdsaError::InvalidPublicKey)?;
        Ok(Self::from_bytes(bytes))
    }
}

/// An expanded ML-DSA-87-ECDSA-P384-SHA512 private key.
///
/// The value combines an expanded [`MlDsa87SecretKey`] with a P-384 signing
/// key. It is a plain fixed-size value that never allocates, but it is large
/// (about [`Self::EXPANDED_SIZE`] bytes), so be careful if allocating it on the
/// stack.
///
/// The key is zeroized on drop when the `zeroize` feature is enabled.
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
pub struct MlDsa87EcdsaP384Sha512SecretKey {
    mldsa: MlDsa87SecretKey,
    ecdsa: p384::SecretKey,
}

impl MlDsa87EcdsaP384Sha512SecretKey {
    /// Size in bytes of the interoperable private-key encoding.
    ///
    /// This is a 32-byte ML-DSA seed followed by a 64-byte RFC 5915
    /// `ECPrivateKey`.
    pub const SIZE: usize = ML_DSA_SEED_SIZE + P384_PRIVATE_KEY_DER_SIZE;

    /// Size in bytes of an initialized key.
    pub const EXPANDED_SIZE: usize = core::mem::size_of::<Self>();

    /// Expands a private key from its interoperable 96-byte encoding.
    ///
    /// Returns [`MlDsa87EcdsaError::InvalidPrivateKey`] when the `ECPrivateKey`
    /// is malformed, uses a curve other than P-384, includes a public key, or
    /// contains an invalid scalar.
    pub fn new(bytes: &[u8; Self::SIZE]) -> Result<Self, MlDsa87EcdsaError> {
        let (mldsa_seed, ec_private_key) = bytes.split_at(ML_DSA_SEED_SIZE);
        let mut scalar = [0u8; 48];
        ecdsa_der::decode_ec_private_key_der(ec_private_key, SECP384R1_OID, &mut scalar)
            .map_err(|_| MlDsa87EcdsaError::InvalidPrivateKey)?;
        let ecdsa = p384::SecretKey::from_bytes(&scalar).map_err(|_| MlDsa87EcdsaError::InvalidPrivateKey)?;
        let mldsa_seed: &[u8; ML_DSA_SEED_SIZE] = mldsa_seed
            .try_into()
            .expect("ML-DSA seed length is checked by split_at");
        Ok(Self {
            mldsa: MlDsa87SecretKey::new(mldsa_seed),
            ecdsa,
        })
    }

    /// Expands a private key from its two component seeds.
    ///
    /// The resulting key serializes to `mldsa_seed ‖ ECPrivateKey`.
    pub fn from_seeds(mldsa_seed: &[u8; ML_DSA_SEED_SIZE], ecdsa_scalar: &[u8; 48]) -> Result<Self, MlDsa87EcdsaError> {
        let ecdsa = p384::SecretKey::from_bytes(ecdsa_scalar).map_err(|_| MlDsa87EcdsaError::InvalidPrivateKey)?;
        Ok(Self {
            mldsa: MlDsa87SecretKey::new(mldsa_seed),
            ecdsa,
        })
    }

    /// Generates a fresh random private key.
    ///
    /// Returns [`MlDsa87EcdsaError::Random`] when the operating system's
    /// random number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn generate() -> Result<Self, MlDsa87EcdsaError> {
        let mldsa_seed: [u8; ML_DSA_SEED_SIZE] = crate::random::bytes()?;
        let ecdsa = p384::SecretKey::generate().map_err(random_error)?;
        Ok(Self {
            mldsa: MlDsa87SecretKey::new(&mldsa_seed),
            ecdsa,
        })
    }

    /// Returns the 96-byte interoperable encoding of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0u8; Self::SIZE];
        bytes[..ML_DSA_SEED_SIZE].copy_from_slice(self.mldsa.seed());
        let mut ec_private_key = [0u8; P384_PRIVATE_KEY_DER_SIZE];
        let len = ecdsa_der::encode_ec_private_key_der(&self.ecdsa.to_bytes(), SECP384R1_OID, &mut ec_private_key)
            .expect("the P-384 ECPrivateKey buffer is exactly sized");
        debug_assert_eq!(len, P384_PRIVATE_KEY_DER_SIZE);
        bytes[ML_DSA_SEED_SIZE..].copy_from_slice(&ec_private_key);
        bytes
    }

    /// Returns the corresponding public key.
    pub fn public_key(&self) -> MlDsa87EcdsaP384Sha512PublicKey {
        let mut bytes = [0u8; MlDsa87EcdsaP384Sha512PublicKey::SIZE];
        bytes[..ML_DSA_87_PUBLIC_KEY_SIZE].copy_from_slice(&self.mldsa.public_key().to_bytes());
        bytes[ML_DSA_87_PUBLIC_KEY_SIZE..].copy_from_slice(&self.ecdsa.public_key().to_bytes());
        MlDsa87EcdsaP384Sha512PublicKey::from_bytes(&bytes)
    }

    /// Signs `message` with a fresh random ML-DSA nonce.
    ///
    /// `ctx` is the application context string and must be at most 255 bytes.
    #[cfg(feature = "random")]
    pub fn sign(&self, message: &[u8], ctx: &[u8]) -> Result<MlDsa87EcdsaP384Sha512Signature, MlDsa87EcdsaError> {
        if ctx.len() > CONTEXT_MAX_LEN {
            return Err(MlDsa87EcdsaError::ContextTooLong);
        }
        let rnd: [u8; 32] = crate::random::bytes()?;
        self.sign_derand(message, ctx, &rnd)
    }

    /// Signs `message` deterministically for a fixed 32-byte ML-DSA nonce.
    ///
    /// Passing `rnd = [0u8; 32]` gives the deterministic ML-DSA signing
    /// variant; any other value gives the hedged/randomized variant. The ECDSA
    /// component is always deterministic. `ctx` must be at most 255 bytes,
    /// returning [`MlDsa87EcdsaError::ContextTooLong`] otherwise.
    pub fn sign_derand(
        &self,
        message: &[u8],
        ctx: &[u8],
        rnd: &[u8; 32],
    ) -> Result<MlDsa87EcdsaP384Sha512Signature, MlDsa87EcdsaError> {
        let m_prime = MlDsa87EcdsaP384Sha512MessageRepresentative::from_message(message, ctx)?;
        self.sign_representative(&m_prime, rnd)
    }

    /// Signs an already-computed `SHA-512(M)` pre-hash with a fresh random
    /// ML-DSA nonce.
    #[cfg(feature = "random")]
    pub fn sign_prehashed(
        &self,
        prehash: &[u8; 64],
        ctx: &[u8],
    ) -> Result<MlDsa87EcdsaP384Sha512Signature, MlDsa87EcdsaError> {
        if ctx.len() > CONTEXT_MAX_LEN {
            return Err(MlDsa87EcdsaError::ContextTooLong);
        }
        let rnd: [u8; 32] = crate::random::bytes()?;
        self.sign_prehashed_derand(prehash, ctx, &rnd)
    }

    /// Signs an already-computed pre-hash deterministically for a fixed
    /// 32-byte ML-DSA nonce.
    pub fn sign_prehashed_derand(
        &self,
        prehash: &[u8; 64],
        ctx: &[u8],
        rnd: &[u8; 32],
    ) -> Result<MlDsa87EcdsaP384Sha512Signature, MlDsa87EcdsaError> {
        let m_prime = MlDsa87EcdsaP384Sha512MessageRepresentative::from_prehash(prehash, ctx)?;
        self.sign_representative(&m_prime, rnd)
    }

    fn sign_representative(
        &self,
        m_prime: &MlDsa87EcdsaP384Sha512MessageRepresentative,
        rnd: &[u8; 32],
    ) -> Result<MlDsa87EcdsaP384Sha512Signature, MlDsa87EcdsaError> {
        let mldsa_signature =
            self.mldsa
                .sign_derand(m_prime.as_bytes(), MlDsa87EcdsaP384Sha512MessageRepresentative::LABEL, rnd)?;
        let ecdsa_signature = self.ecdsa.sign(m_prime.as_bytes()).map_err(MlDsa87EcdsaError::Ecdsa)?;

        let mut bytes = [0u8; MlDsa87EcdsaP384Sha512Signature::MAX_SIZE];
        bytes[..ML_DSA_87_SIGNATURE_SIZE].copy_from_slice(&mldsa_signature);
        let der_len = ecdsa_der::encode_signature_der_into(
            &ecdsa_signature[..48],
            &ecdsa_signature[48..],
            &mut bytes[ML_DSA_87_SIGNATURE_SIZE..],
        )?;
        Ok(MlDsa87EcdsaP384Sha512Signature {
            bytes,
            len: ML_DSA_87_SIGNATURE_SIZE + der_len,
        })
    }

    /// Signs a message representative with only the ML-DSA-87 component.
    ///
    /// The scheme's [`MlDsa87EcdsaP384Sha512MessageRepresentative::LABEL`] is
    /// used as the FIPS 204 context string.
    pub fn sign_mldsa_component(
        &self,
        message_representative: &MlDsa87EcdsaP384Sha512MessageRepresentative,
        rnd: &[u8; 32],
    ) -> Result<[u8; ML_DSA_87_SIGNATURE_SIZE], MlDsa87EcdsaError> {
        Ok(self.mldsa.sign_derand(
            message_representative.as_bytes(),
            MlDsa87EcdsaP384Sha512MessageRepresentative::LABEL,
            rnd,
        )?)
    }

    /// Signs a message representative with only the ECDSA component and returns
    /// the DER-encoded signature and its length.
    pub fn sign_ecdsa_component(
        &self,
        message_representative: &MlDsa87EcdsaP384Sha512MessageRepresentative,
    ) -> Result<([u8; P384_SIGNATURE_DER_MAX_SIZE], usize), MlDsa87EcdsaError> {
        let raw = self
            .ecdsa
            .sign(message_representative.as_bytes())
            .map_err(MlDsa87EcdsaError::Ecdsa)?;
        let mut der = [0u8; P384_SIGNATURE_DER_MAX_SIZE];
        let len = ecdsa_der::encode_signature_der_into(&raw[..48], &raw[48..], &mut der)?;
        Ok((der, len))
    }
}

impl TryFrom<&[u8]> for MlDsa87EcdsaP384Sha512SecretKey {
    type Error = MlDsa87EcdsaError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; Self::SIZE] = bytes.try_into().map_err(|_| MlDsa87EcdsaError::InvalidPrivateKey)?;
        Self::new(bytes)
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-87 + ECDSA P-521 + SHA-512
////////////////////////////////////////////////////////////////////////////////////////////////////

/// An ML-DSA-87-ECDSA-P521-SHA512 message representative.
///
/// This is `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ SHA-512(M)`. Both component
/// signatures sign this value: ML-DSA-87 with [`Self::LABEL`] as its FIPS 204
/// context string, and ECDSA P-521 with SHA-512.
#[derive(Clone, PartialEq, Eq)]
pub struct MlDsa87EcdsaP521Sha512MessageRepresentative {
    bytes: [u8; Self::MAX_SIZE],
    len: usize,
}

impl MlDsa87EcdsaP521Sha512MessageRepresentative {
    /// Maximum size in bytes of the message representative.
    pub const MAX_SIZE: usize = PREFIX.len() + Self::LABEL.len() + 1 + Self::CONTEXT_MAX_LEN + PH_SIZE;

    /// Maximum length in bytes of the application context string.
    pub const CONTEXT_MAX_LEN: usize = CONTEXT_MAX_LEN;

    /// Signature label for `id-MLDSA87-ECDSA-P521-SHA512` (RFC 10073).
    pub const LABEL: &[u8] = P521_LABEL;

    /// Returns a SHA-512 hasher for computing `PH(M) = SHA-512(M)`.
    pub fn hasher() -> Sha512 {
        Sha512::new()
    }

    /// Builds the message representative for `message` and `ctx`.
    ///
    /// Returns [`MlDsa87EcdsaError::ContextTooLong`] when `ctx` exceeds 255
    /// bytes.
    pub fn from_message(message: &[u8], ctx: &[u8]) -> Result<Self, MlDsa87EcdsaError> {
        let mut bytes = [0u8; Self::MAX_SIZE];
        let len = message_representative_from_message(Self::LABEL, message, ctx, &mut bytes)?;
        Ok(Self {
            bytes,
            len,
        })
    }

    /// Builds the message representative from an already-computed 64-byte
    /// `SHA-512(M)` pre-hash and `ctx`.
    ///
    /// Returns [`MlDsa87EcdsaError::ContextTooLong`] when `ctx` exceeds 255
    /// bytes.
    pub fn from_prehash(prehash: &[u8; 64], ctx: &[u8]) -> Result<Self, MlDsa87EcdsaError> {
        let mut bytes = [0u8; Self::MAX_SIZE];
        let len = message_representative_from_prehash(Self::LABEL, prehash, ctx, &mut bytes)?;
        Ok(Self {
            bytes,
            len,
        })
    }

    /// Returns the encoded message representative.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl AsRef<[u8]> for MlDsa87EcdsaP521Sha512MessageRepresentative {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl core::fmt::Debug for MlDsa87EcdsaP521Sha512MessageRepresentative {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("MlDsa87EcdsaP521Sha512MessageRepresentative")
            .field(&self.as_bytes())
            .finish()
    }
}

/// An ML-DSA-87-ECDSA-P521-SHA512 signature.
///
/// The encoding is the ML-DSA-87 signature (4627 bytes) followed by an
/// `ECDSA-Sig-Value` DER structure. The DER length varies, up to
/// [`Self::MAX_SIZE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlDsa87EcdsaP521Sha512Signature {
    bytes: [u8; Self::MAX_SIZE],
    len: usize,
}

impl MlDsa87EcdsaP521Sha512Signature {
    /// Maximum size in bytes of an encoded signature.
    pub const MAX_SIZE: usize = ML_DSA_87_SIGNATURE_SIZE + P521_SIGNATURE_DER_MAX_SIZE;

    /// Size in bytes of the fixed ML-DSA component.
    pub const MLDSA_SIZE: usize = ML_DSA_87_SIGNATURE_SIZE;

    /// Maximum size in bytes of the DER-encoded ECDSA component.
    pub const ECDSA_MAX_SIZE: usize = P521_SIGNATURE_DER_MAX_SIZE;

    /// Creates a signature from its encoded form.
    ///
    /// Returns [`MlDsa87EcdsaError::InvalidSignature`] when the input has the
    /// wrong length or the ECDSA component is not valid DER.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MlDsa87EcdsaError> {
        if bytes.len() < Self::MLDSA_SIZE || bytes.len() > Self::MAX_SIZE {
            return Err(MlDsa87EcdsaError::InvalidSignature);
        }
        let mut out = [0u8; Self::MAX_SIZE];
        out[..bytes.len()].copy_from_slice(bytes);
        let mut raw = [0u8; 132];
        validate_ecdsa_signature(&out[Self::MLDSA_SIZE..bytes.len()], &mut raw)
            .map_err(|_| MlDsa87EcdsaError::InvalidSignature)?;
        Ok(Self {
            bytes: out,
            len: bytes.len(),
        })
    }

    /// Returns the encoded signature.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// Returns the length in bytes of the encoded signature.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when the signature is empty. A valid signature is never
    /// empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Combines externally produced component signatures.
    ///
    /// Returns [`MlDsa87EcdsaError::InvalidSignature`] when `ecdsa_der` is too
    /// long or is not valid DER.
    pub fn from_parts(mldsa: &[u8; ML_DSA_87_SIGNATURE_SIZE], ecdsa_der: &[u8]) -> Result<Self, MlDsa87EcdsaError> {
        if ecdsa_der.len() > Self::ECDSA_MAX_SIZE {
            return Err(MlDsa87EcdsaError::InvalidSignature);
        }
        let mut raw = [0u8; 132];
        validate_ecdsa_signature(ecdsa_der, &mut raw).map_err(|_| MlDsa87EcdsaError::InvalidSignature)?;

        let mut bytes = [0u8; Self::MAX_SIZE];
        bytes[..ML_DSA_87_SIGNATURE_SIZE].copy_from_slice(mldsa);
        bytes[ML_DSA_87_SIGNATURE_SIZE..ML_DSA_87_SIGNATURE_SIZE + ecdsa_der.len()].copy_from_slice(ecdsa_der);
        Ok(Self {
            bytes,
            len: ML_DSA_87_SIGNATURE_SIZE + ecdsa_der.len(),
        })
    }

    /// Splits the signature into its component signatures.
    pub fn to_parts(&self) -> (&[u8; ML_DSA_87_SIGNATURE_SIZE], &[u8]) {
        (
            self.bytes[..ML_DSA_87_SIGNATURE_SIZE]
                .try_into()
                .expect("the signature always contains the ML-DSA component"),
            &self.bytes[ML_DSA_87_SIGNATURE_SIZE..self.len],
        )
    }
}

impl AsRef<[u8]> for MlDsa87EcdsaP521Sha512Signature {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl TryFrom<&[u8]> for MlDsa87EcdsaP521Sha512Signature {
    type Error = MlDsa87EcdsaError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Self::from_bytes(bytes)
    }
}

/// An ML-DSA-87-ECDSA-P521-SHA512 public key.
///
/// Verification is stateless. Build it from its 2725-byte encoding with
/// [`from_bytes`](Self::from_bytes) and call [`verify`](Self::verify) with a
/// message, signature and optional context.
///
/// The ECDSA public key is validated lazily during verification:
/// [`from_bytes`](Self::from_bytes) does not parse the key material, matching
/// RFC 10073's rule that deserialization does not check well-formedness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlDsa87EcdsaP521Sha512PublicKey {
    bytes: [u8; Self::SIZE],
}

impl MlDsa87EcdsaP521Sha512PublicKey {
    /// Size in bytes of an encoded public key.
    pub const SIZE: usize = ML_DSA_87_PUBLIC_KEY_SIZE + P521_PUBLIC_KEY_SIZE;

    /// Maximum size in bytes of an encoded signature.
    pub const SIGNATURE_MAX_SIZE: usize = MlDsa87EcdsaP521Sha512Signature::MAX_SIZE;

    /// Maximum length in bytes of the application context string.
    pub const CONTEXT_MAX_LEN: usize = CONTEXT_MAX_LEN;

    /// Signature label for `id-MLDSA87-ECDSA-P521-SHA512` (RFC 10073).
    pub const LABEL: &[u8] = P521_LABEL;

    /// Creates a public key from its 2725-byte encoded form.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            bytes: *bytes,
        }
    }

    /// Returns the 2725-byte encoded form of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        self.bytes
    }

    /// Verifies a signature over `message` with the optional context `ctx`.
    ///
    /// Returns [`MlDsa87EcdsaError::ContextTooLong`] if `ctx` exceeds 255
    /// bytes, [`MlDsa87EcdsaError::InvalidPublicKey`] if the ECDSA public key
    /// cannot be decoded, and [`MlDsa87EcdsaError::InvalidSignature`] if either
    /// component signature does not verify.
    pub fn verify(
        &self,
        message: &[u8],
        signature: &MlDsa87EcdsaP521Sha512Signature,
        ctx: &[u8],
    ) -> Result<(), MlDsa87EcdsaError> {
        let m_prime = MlDsa87EcdsaP521Sha512MessageRepresentative::from_message(message, ctx)?;
        self.verify_representative(m_prime.as_bytes(), signature)
    }

    /// Verifies a signature over an already-computed 64-byte `SHA-512(M)`
    /// pre-hash with the optional context `ctx`.
    pub fn verify_prehashed(
        &self,
        prehash: &[u8; 64],
        signature: &MlDsa87EcdsaP521Sha512Signature,
        ctx: &[u8],
    ) -> Result<(), MlDsa87EcdsaError> {
        let m_prime = MlDsa87EcdsaP521Sha512MessageRepresentative::from_prehash(prehash, ctx)?;
        self.verify_representative(m_prime.as_bytes(), signature)
    }

    fn verify_representative(
        &self,
        m_prime: &[u8],
        signature: &MlDsa87EcdsaP521Sha512Signature,
    ) -> Result<(), MlDsa87EcdsaError> {
        let (mldsa_public_key, ecdsa_public_key) = split_public_key(&self.bytes, P521_PUBLIC_KEY_SIZE);
        if ecdsa_public_key.first() != Some(&0x04) {
            return Err(MlDsa87EcdsaError::InvalidPublicKey);
        }
        let ecdsa_public_key =
            p521::PublicKey::from_bytes(ecdsa_public_key).map_err(|_| MlDsa87EcdsaError::InvalidPublicKey)?;

        let (mldsa_signature, ecdsa_signature) = signature.to_parts();
        let mut raw_signature = [0u8; 132];
        validate_ecdsa_signature(ecdsa_signature, &mut raw_signature)
            .map_err(|_| MlDsa87EcdsaError::InvalidSignature)?;

        MlDsa87PublicKey::from_bytes(mldsa_public_key).verify(m_prime, mldsa_signature, Self::LABEL)?;
        ecdsa_public_key
            .verify(m_prime, &raw_signature)
            .map_err(|_| MlDsa87EcdsaError::InvalidSignature)?;
        Ok(())
    }
}

impl From<&[u8; MlDsa87EcdsaP521Sha512PublicKey::SIZE]> for MlDsa87EcdsaP521Sha512PublicKey {
    fn from(bytes: &[u8; MlDsa87EcdsaP521Sha512PublicKey::SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa87EcdsaP521Sha512PublicKey {
    type Error = MlDsa87EcdsaError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; Self::SIZE] = bytes.try_into().map_err(|_| MlDsa87EcdsaError::InvalidPublicKey)?;
        Ok(Self::from_bytes(bytes))
    }
}

/// An expanded ML-DSA-87-ECDSA-P521-SHA512 private key.
///
/// The value combines an expanded [`MlDsa87SecretKey`] with a P-521 signing
/// key. It is a plain fixed-size value that never allocates, but it is large
/// (about [`Self::EXPANDED_SIZE`] bytes), so be careful if allocating it on the
/// stack.
///
/// The key is zeroized on drop when the `zeroize` feature is enabled.
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
pub struct MlDsa87EcdsaP521Sha512SecretKey {
    mldsa: MlDsa87SecretKey,
    ecdsa: p521::SecretKey,
}

impl MlDsa87EcdsaP521Sha512SecretKey {
    /// Size in bytes of the interoperable private-key encoding.
    ///
    /// This is a 32-byte ML-DSA seed followed by an 82-byte RFC 5915
    /// `ECPrivateKey`.
    pub const SIZE: usize = ML_DSA_SEED_SIZE + P521_PRIVATE_KEY_DER_SIZE;

    /// Size in bytes of an initialized key.
    pub const EXPANDED_SIZE: usize = core::mem::size_of::<Self>();

    /// Expands a private key from its interoperable 114-byte encoding.
    ///
    /// Returns [`MlDsa87EcdsaError::InvalidPrivateKey`] when the `ECPrivateKey`
    /// is malformed, uses a curve other than P-521, includes a public key, or
    /// contains an invalid scalar.
    pub fn new(bytes: &[u8; Self::SIZE]) -> Result<Self, MlDsa87EcdsaError> {
        let (mldsa_seed, ec_private_key) = bytes.split_at(ML_DSA_SEED_SIZE);
        let mut scalar = [0u8; 66];
        ecdsa_der::decode_ec_private_key_der(ec_private_key, SECP521R1_OID, &mut scalar)
            .map_err(|_| MlDsa87EcdsaError::InvalidPrivateKey)?;
        let ecdsa = p521::SecretKey::from_bytes(&scalar).map_err(|_| MlDsa87EcdsaError::InvalidPrivateKey)?;
        let mldsa_seed: &[u8; ML_DSA_SEED_SIZE] = mldsa_seed
            .try_into()
            .expect("ML-DSA seed length is checked by split_at");
        Ok(Self {
            mldsa: MlDsa87SecretKey::new(mldsa_seed),
            ecdsa,
        })
    }

    /// Expands a private key from its two component seeds.
    ///
    /// The resulting key serializes to `mldsa_seed ‖ ECPrivateKey`.
    pub fn from_seeds(mldsa_seed: &[u8; ML_DSA_SEED_SIZE], ecdsa_scalar: &[u8; 66]) -> Result<Self, MlDsa87EcdsaError> {
        let ecdsa = p521::SecretKey::from_bytes(ecdsa_scalar).map_err(|_| MlDsa87EcdsaError::InvalidPrivateKey)?;
        Ok(Self {
            mldsa: MlDsa87SecretKey::new(mldsa_seed),
            ecdsa,
        })
    }

    /// Generates a fresh random private key.
    ///
    /// Returns [`MlDsa87EcdsaError::Random`] when the operating system's
    /// random number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn generate() -> Result<Self, MlDsa87EcdsaError> {
        let mldsa_seed: [u8; ML_DSA_SEED_SIZE] = crate::random::bytes()?;
        let ecdsa = p521::SecretKey::generate().map_err(random_error)?;
        Ok(Self {
            mldsa: MlDsa87SecretKey::new(&mldsa_seed),
            ecdsa,
        })
    }

    /// Returns the 114-byte interoperable encoding of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0u8; Self::SIZE];
        bytes[..ML_DSA_SEED_SIZE].copy_from_slice(self.mldsa.seed());
        let mut ec_private_key = [0u8; P521_PRIVATE_KEY_DER_SIZE];
        let len = ecdsa_der::encode_ec_private_key_der(&self.ecdsa.to_bytes(), SECP521R1_OID, &mut ec_private_key)
            .expect("the P-521 ECPrivateKey buffer is exactly sized");
        debug_assert_eq!(len, P521_PRIVATE_KEY_DER_SIZE);
        bytes[ML_DSA_SEED_SIZE..].copy_from_slice(&ec_private_key);
        bytes
    }

    /// Returns the corresponding public key.
    pub fn public_key(&self) -> MlDsa87EcdsaP521Sha512PublicKey {
        let mut bytes = [0u8; MlDsa87EcdsaP521Sha512PublicKey::SIZE];
        bytes[..ML_DSA_87_PUBLIC_KEY_SIZE].copy_from_slice(&self.mldsa.public_key().to_bytes());
        bytes[ML_DSA_87_PUBLIC_KEY_SIZE..].copy_from_slice(&self.ecdsa.public_key().to_bytes());
        MlDsa87EcdsaP521Sha512PublicKey::from_bytes(&bytes)
    }

    /// Signs `message` with a fresh random ML-DSA nonce.
    ///
    /// `ctx` is the application context string and must be at most 255 bytes.
    #[cfg(feature = "random")]
    pub fn sign(&self, message: &[u8], ctx: &[u8]) -> Result<MlDsa87EcdsaP521Sha512Signature, MlDsa87EcdsaError> {
        if ctx.len() > CONTEXT_MAX_LEN {
            return Err(MlDsa87EcdsaError::ContextTooLong);
        }
        let rnd: [u8; 32] = crate::random::bytes()?;
        self.sign_derand(message, ctx, &rnd)
    }

    /// Signs `message` deterministically for a fixed 32-byte ML-DSA nonce.
    ///
    /// Passing `rnd = [0u8; 32]` gives the deterministic ML-DSA signing
    /// variant; any other value gives the hedged/randomized variant. The ECDSA
    /// component is always deterministic. `ctx` must be at most 255 bytes,
    /// returning [`MlDsa87EcdsaError::ContextTooLong`] otherwise.
    pub fn sign_derand(
        &self,
        message: &[u8],
        ctx: &[u8],
        rnd: &[u8; 32],
    ) -> Result<MlDsa87EcdsaP521Sha512Signature, MlDsa87EcdsaError> {
        let m_prime = MlDsa87EcdsaP521Sha512MessageRepresentative::from_message(message, ctx)?;
        self.sign_representative(&m_prime, rnd)
    }

    /// Signs an already-computed `SHA-512(M)` pre-hash with a fresh random
    /// ML-DSA nonce.
    #[cfg(feature = "random")]
    pub fn sign_prehashed(
        &self,
        prehash: &[u8; 64],
        ctx: &[u8],
    ) -> Result<MlDsa87EcdsaP521Sha512Signature, MlDsa87EcdsaError> {
        if ctx.len() > CONTEXT_MAX_LEN {
            return Err(MlDsa87EcdsaError::ContextTooLong);
        }
        let rnd: [u8; 32] = crate::random::bytes()?;
        self.sign_prehashed_derand(prehash, ctx, &rnd)
    }

    /// Signs an already-computed pre-hash deterministically for a fixed
    /// 32-byte ML-DSA nonce.
    pub fn sign_prehashed_derand(
        &self,
        prehash: &[u8; 64],
        ctx: &[u8],
        rnd: &[u8; 32],
    ) -> Result<MlDsa87EcdsaP521Sha512Signature, MlDsa87EcdsaError> {
        let m_prime = MlDsa87EcdsaP521Sha512MessageRepresentative::from_prehash(prehash, ctx)?;
        self.sign_representative(&m_prime, rnd)
    }

    fn sign_representative(
        &self,
        m_prime: &MlDsa87EcdsaP521Sha512MessageRepresentative,
        rnd: &[u8; 32],
    ) -> Result<MlDsa87EcdsaP521Sha512Signature, MlDsa87EcdsaError> {
        let mldsa_signature =
            self.mldsa
                .sign_derand(m_prime.as_bytes(), MlDsa87EcdsaP521Sha512MessageRepresentative::LABEL, rnd)?;
        let ecdsa_signature = self.ecdsa.sign(m_prime.as_bytes()).map_err(MlDsa87EcdsaError::Ecdsa)?;

        let mut bytes = [0u8; MlDsa87EcdsaP521Sha512Signature::MAX_SIZE];
        bytes[..ML_DSA_87_SIGNATURE_SIZE].copy_from_slice(&mldsa_signature);
        let der_len = ecdsa_der::encode_signature_der_into(
            &ecdsa_signature[..66],
            &ecdsa_signature[66..],
            &mut bytes[ML_DSA_87_SIGNATURE_SIZE..],
        )?;
        Ok(MlDsa87EcdsaP521Sha512Signature {
            bytes,
            len: ML_DSA_87_SIGNATURE_SIZE + der_len,
        })
    }

    /// Signs a message representative with only the ML-DSA-87 component.
    ///
    /// The scheme's [`MlDsa87EcdsaP521Sha512MessageRepresentative::LABEL`] is
    /// used as the FIPS 204 context string.
    pub fn sign_mldsa_component(
        &self,
        message_representative: &MlDsa87EcdsaP521Sha512MessageRepresentative,
        rnd: &[u8; 32],
    ) -> Result<[u8; ML_DSA_87_SIGNATURE_SIZE], MlDsa87EcdsaError> {
        Ok(self.mldsa.sign_derand(
            message_representative.as_bytes(),
            MlDsa87EcdsaP521Sha512MessageRepresentative::LABEL,
            rnd,
        )?)
    }

    /// Signs a message representative with only the ECDSA component and returns
    /// the DER-encoded signature and its length.
    pub fn sign_ecdsa_component(
        &self,
        message_representative: &MlDsa87EcdsaP521Sha512MessageRepresentative,
    ) -> Result<([u8; P521_SIGNATURE_DER_MAX_SIZE], usize), MlDsa87EcdsaError> {
        let raw = self
            .ecdsa
            .sign(message_representative.as_bytes())
            .map_err(MlDsa87EcdsaError::Ecdsa)?;
        let mut der = [0u8; P521_SIGNATURE_DER_MAX_SIZE];
        let len = ecdsa_der::encode_signature_der_into(&raw[..66], &raw[66..], &mut der)?;
        Ok((der, len))
    }
}

impl TryFrom<&[u8]> for MlDsa87EcdsaP521Sha512SecretKey {
    type Error = MlDsa87EcdsaError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; Self::SIZE] = bytes.try_into().map_err(|_| MlDsa87EcdsaError::InvalidPrivateKey)?;
        Self::new(bytes)
    }
}

#[cfg(test)]
#[path = "ml_dsa_composite_ecdsa_tests.rs"]
mod tests;
