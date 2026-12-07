//! Composite ML-DSA signatures: ML-DSA combined with Ed25519 or Ed448.
//!
//! This module implements three composite algorithms built with the signature
//! combiner from [RFC 10073]:
//!
//! | Algorithm | Public key | Private key | Signature |
//! | --- | --- | --- | --- |
//! | `id-MLDSA44-Ed25519-SHA512` | 1344 B | 64 B | 2484 B |
//! | `id-MLDSA65-Ed25519-SHA512` | 1984 B | 64 B | 3373 B |
//! | `id-MLDSA87-Ed448-SHAKE256` | 2649 B | 89 B | 4741 B |
//!
//! All three algorithms are standardized by RFC 10073 and are defined in
//! Section 6 (Algorithm Identifiers and Parameters) of the RFC. The
//! ECDSA-based composites are implemented in `mldsa_composite_ecdsa`.
//!
//! # Encodings
//!
//! A composite public key, private key and signature are the concatenation of
//! the component encodings:
//!
//! | Value | Encoding |
//! | --- | --- |
//! | Public key | ML-DSA public key ‖ traditional public key |
//! | Private key | ML-DSA seed ‖ traditional seed |
//! | Signature | ML-DSA signature ‖ traditional signature |
//!
//! The traditional component is Ed25519 for the ML-DSA-44 and ML-DSA-65
//! schemes and Ed448 for the ML-DSA-87 scheme.
//!
//! # Construction
//!
//! Both components sign the same message representative, which binds the
//! pre-hashed message to the application context and to this specific
//! algorithm label:
//!
//! ```text
//! M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ PH(M)
//! ```
//!
//! `Prefix` is the fixed ASCII string `CompositeAlgorithmSignatures2025`. The
//! label is `COMPSIG-MLDSA44-Ed25519-SHA512`,
//! `COMPSIG-MLDSA65-Ed25519-SHA512` or `COMPSIG-MLDSA87-Ed448-SHAKE256`. `PH`
//! is SHA-512 for the ML-DSA-44 and ML-DSA-65 schemes and `SHAKE256(M, 64)`
//! for the ML-DSA-87 scheme. The ML-DSA component signs
//! `M'` with `Label` as its FIPS 204 context string, while the Ed25519/Ed448
//! component signs `M'` in pure (non-pre-hashed) mode. RFC 10073 does not use
//! the optional Ed448 context parameter.
//!
//! # Signing
//!
//! Build a private key from its interoperable encoding with
//! [`MlDsa44Ed25519Sha512SecretKey::new`],
//! [`MlDsa65Ed25519Sha512SecretKey::new`] or
//! [`MlDsa87Ed448Shake256SecretKey::new`] (or use `generate` for a fresh
//! random key), then call `sign` (hedged/randomized) or `sign_derand`
//! (deterministic for a fixed nonce). Signing is stateless and never
//! allocates.
//!
//! The expanded ML-DSA key is cached inside the private key, so repeated
//! signatures do not repeat key generation. The expanded secret key is about
//! 30 KiB for the ML-DSA-44 scheme, 49 KiB for the ML-DSA-65 scheme and
//! 82 KiB for the ML-DSA-87 scheme; keep
//! it in long-lived storage or box it rather than creating it in a deeply
//! nested call. ML-DSA-87 verification also needs roughly 106 KiB of transient
//! stack.
//!
//! ```
//! # use crypto::mldsa::{MlDsa65Ed25519Sha512SecretKey, MlDsa87Ed448Shake256SecretKey};
//! # let seed65 = [7u8; MlDsa65Ed25519Sha512SecretKey::SIZE];
//! # let seed87 = [7u8; MlDsa87Ed448Shake256SecretKey::SIZE];
//! {
//!     let key = MlDsa65Ed25519Sha512SecretKey::new(&seed65);
//!     let signature = key.sign_derand(b"message", b"", &[0u8; 32]).unwrap();
//!     assert!(key.public_key().verify(b"message", &signature, b"").is_ok());
//! }
//! {
//!     let key = MlDsa87Ed448Shake256SecretKey::new(&seed87);
//!     let signature = key.sign_derand(b"message", b"", &[0u8; 32]).unwrap();
//!     assert!(key.public_key().verify(b"message", &signature, b"").is_ok());
//! }
//! ```
//!
//! # Pre-hashing large messages
//!
//! `MlDsa87Ed448Shake256SecretKey::sign_prehashed` and
//! [`MlDsa87Ed448Shake256PublicKey::verify_prehashed`] accept an
//! already-computed 64-byte `SHAKE256(M, 64)` pre-hash, so a large message can
//! be streamed through
//! [`MlDsa87Ed448Shake256MessageRepresentative::hasher`] instead of being held
//! in memory:
//!
//! ```
//! # use crypto::{Hasher, mldsa::{MlDsa87Ed448Shake256MessageRepresentative, MlDsa87Ed448Shake256SecretKey}};
//! # let seed = [7u8; MlDsa87Ed448Shake256SecretKey::SIZE];
//! let key = MlDsa87Ed448Shake256SecretKey::new(&seed);
//!
//! let mut hasher = MlDsa87Ed448Shake256MessageRepresentative::hasher();
//! hasher.update(b"first chunk");
//! hasher.update(b"second chunk");
//! let prehash = hasher.sum();
//! let prehash: &[u8; 64] = prehash.as_ref().try_into().unwrap();
//!
//! let signature = key.sign_prehashed_derand(prehash, b"", &[0u8; 32]).unwrap();
//! assert!(key.public_key().verify_prehashed(prehash, &signature, b"").is_ok());
//! ```
//!
//! The pre-hash must be exactly `SHAKE256(M, 64)`. A digest computed with a
//! different hash or output length produces a signature that will not verify.
//!
//! # External component signing
//!
//! Either component signature can be produced outside this crate, for example
//! by a hardware security module, an accelerator or a secure enclave. The crate
//! owns the domain-separated message representative `M'` and the final
//! encoding:
//!
//! 1. Build `M'` with
//!    [`MlDsa87Ed448Shake256MessageRepresentative::from_message`] (or
//!    [`from_prehash`](MlDsa87Ed448Shake256MessageRepresentative::from_prehash)
//!    for streamed messages).
//! 2. Have the ML-DSA-87 module sign `M'` as a message with
//!    [`MlDsa87Ed448Shake256MessageRepresentative::LABEL`] as its FIPS 204
//!    context string.
//! 3. Have the Ed448 module sign `M'` in pure (non-pre-hashed) mode, with an
//!    empty Ed448 context.
//! 4. Combine the two results with
//!    [`MlDsa87Ed448Shake256Signature::from_parts`].
//!
//! Either component can also stay local: use
//! [`MlDsa87Ed448Shake256SecretKey::sign_mldsa_component`] or
//! [`MlDsa87Ed448Shake256SecretKey::sign_ed448_component`] for the half that
//! is not delegated.
//!
//! # Verification
//!
//! [`MlDsa44Ed25519Sha512PublicKey::verify`],
//! [`MlDsa65Ed25519Sha512PublicKey::verify`] and the ML-DSA-87 scheme's
//! `verify` return `Ok(())` only when both component signatures verify. The
//! Ed25519/Ed448 public key is decoded strictly on every verification, so
//! non-canonical encodings and small-order points are rejected with
//! `InvalidPublicKey`.
//!
//! # Errors
//!
//! The context string may be at most 255 bytes; longer contexts return
//! `ContextTooLong` before any hashing or signing happens. Component failures
//! are reported through the flattened error enums.
//!
//! # Security
//!
//! Composite ML-DSA is EUF-CMA secure if at least one component is, but it is
//! **not** SUF-CMA secure against a quantum adversary unless the traditional
//! component is (Ed25519 and Ed448 are, but ECDSA is not). Do not use it where
//! strong unforgeability is required. The component keys must be freshly
//! generated for the composite: never reuse an ML-DSA or Ed25519/Ed448 key that
//! is also used standalone or in another composite, and do not treat the
//! component signatures as independent signatures.
//!
//! `M'` is derived from a public message and is not secret, but a module that
//! signs it on demand is a signing oracle for its component key. When a
//! component is delegated, restrict the module to `M'` values produced for
//! this composite and this exact context: never expose raw component signing
//! to untrusted callers, and do not reuse the module (or its key) for any
//! other protocol.
//!
//! [RFC 10073]: https://www.rfc-editor.org/rfc/rfc10073

use super::{
    MlDsa44PublicKey, MlDsa44SecretKey, MlDsa65PublicKey, MlDsa65SecretKey, MlDsa87PublicKey, MlDsa87SecretKey,
    composite_common::{PH_SIZE, PREFIX, write_message_representative},
    mldsa::{MlDsaError, SEED_SIZE as ML_DSA_SEED_SIZE},
    mldsa44::{ML_DSA_44_PUBLIC_KEY_SIZE, ML_DSA_44_SIGNATURE_SIZE},
    mldsa65::{ML_DSA_65_PUBLIC_KEY_SIZE, ML_DSA_65_SIGNATURE_SIZE},
    mldsa87::{ML_DSA_87_PUBLIC_KEY_SIZE, ML_DSA_87_SIGNATURE_SIZE},
};
use crate::{Hasher, RandomError, curve448::ed448, curve25519::ed25519, sha2::Sha512, sha3::Shake256};

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-44 + Ed25519 + SHA-512
////////////////////////////////////////////////////////////////////////////////////////////////////

/// Error type for ML-DSA-44-Ed25519-SHA512 operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlDsa44Ed25519Error {
    /// The context string is longer than 255 bytes.
    ContextTooLong,
    /// The private key encoding has the wrong length.
    InvalidPrivateKey,
    /// A public key is malformed (wrong length, non-canonical encoding or a
    /// small-order Ed25519 point).
    InvalidPublicKey,
    /// A signature is invalid.
    InvalidSignature,
    /// The ML-DSA signing rejection loop exceeded the FIPS 204 limit of 814
    /// iterations. This is statistically impossible in practice and indicates
    /// a fault or a broken random number generator.
    RetryLimitExceeded,
    /// No random number generator is available or it failed.
    Random(RandomError),
}

impl core::fmt::Display for MlDsa44Ed25519Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MlDsa44Ed25519Error::ContextTooLong => write!(f, "context length exceeds 255 bytes"),
            MlDsa44Ed25519Error::InvalidPrivateKey => write!(f, "private key is not valid"),
            MlDsa44Ed25519Error::InvalidPublicKey => write!(f, "public key is not valid"),
            MlDsa44Ed25519Error::InvalidSignature => write!(f, "signature is not valid"),
            MlDsa44Ed25519Error::RetryLimitExceeded => write!(f, "signing retry limit exceeded"),
            MlDsa44Ed25519Error::Random(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for MlDsa44Ed25519Error {}

impl From<MlDsaError> for MlDsa44Ed25519Error {
    fn from(err: MlDsaError) -> Self {
        match err {
            MlDsaError::ContextTooLong => MlDsa44Ed25519Error::ContextTooLong,
            // Component values always have a fixed length here, so a length
            // error can only come from an internal inconsistency.
            MlDsaError::InvalidSignature | MlDsaError::InvalidSignatureLength => MlDsa44Ed25519Error::InvalidSignature,
            MlDsaError::InvalidPublicKey => MlDsa44Ed25519Error::InvalidPublicKey,
            MlDsaError::RetryLimitExceeded => MlDsa44Ed25519Error::RetryLimitExceeded,
            MlDsaError::Random(err) => MlDsa44Ed25519Error::Random(err),
        }
    }
}

impl From<RandomError> for MlDsa44Ed25519Error {
    fn from(err: RandomError) -> Self {
        MlDsa44Ed25519Error::Random(err)
    }
}

/// An ML-DSA-44-Ed25519-SHA512 public key.
///
/// Verification is stateless. Build it from its 1344-byte encoding with
/// [`from_bytes`](Self::from_bytes) and call
/// [`verify`](Self::verify) with a message, signature and optional context.
///
/// The Ed25519 component is validated lazily during verification:
/// [`from_bytes`](Self::from_bytes) does not parse the key material, matching
/// RFC 10073's rule that deserialization does not check well-formedness.
///
/// ```
/// # use crypto::mldsa::{MlDsa44Ed25519Sha512PublicKey, MlDsa44Ed25519Sha512SecretKey};
/// # let seed = [7u8; MlDsa44Ed25519Sha512SecretKey::SIZE];
/// let key = MlDsa44Ed25519Sha512SecretKey::new(&seed);
/// let signature = key.sign_derand(b"message", b"context", &[0u8; 32]).unwrap();
/// let public_key = MlDsa44Ed25519Sha512PublicKey::from_bytes(&key.public_key().to_bytes());
/// assert!(public_key.verify(b"message", &signature, b"context").is_ok());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlDsa44Ed25519Sha512PublicKey {
    bytes: [u8; MlDsa44Ed25519Sha512PublicKey::SIZE],
}

impl MlDsa44Ed25519Sha512PublicKey {
    /// Size in bytes of an encoded public key.
    pub const SIZE: usize = ML_DSA_44_PUBLIC_KEY_SIZE + ed25519::PUBLIC_KEY_SIZE;

    /// Size in bytes of an encoded signature.
    pub const SIGNATURE_SIZE: usize = ML_DSA_44_SIGNATURE_SIZE + ed25519::SIGNATURE_SIZE;

    /// Maximum length in bytes of the application context string.
    pub const CONTEXT_MAX_LEN: usize = 255;

    /// Signature label for `id-MLDSA44-Ed25519-SHA512` (section 6).
    ///
    /// The ML-DSA component uses it as its FIPS 204 context string.
    pub const LABEL: &[u8] = b"COMPSIG-MLDSA44-Ed25519-SHA512";

    /// Maximum size in bytes of the message representative `M'`.
    ///
    /// `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ SHA-512(M)`, with `len(ctx)` at
    /// most 255 bytes.
    pub(crate) const MESSAGE_REPRESENTATIVE_MAX_SIZE: usize =
        PREFIX.len() + Self::LABEL.len() + 1 + Self::CONTEXT_MAX_LEN + PH_SIZE;

    /// Creates a public key from its 1344-byte encoded form.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            bytes: *bytes,
        }
    }

    /// Returns the 1344-byte encoded form of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        self.bytes
    }

    /// Verifies an ML-DSA-44-Ed25519-SHA512 `signature` over `message` with
    /// the optional context `ctx`.
    ///
    /// Returns [`MlDsa44Ed25519Error::ContextTooLong`] if `ctx` exceeds 255
    /// bytes, [`MlDsa44Ed25519Error::InvalidPublicKey`] if the Ed25519 public
    /// key cannot be decoded, and [`MlDsa44Ed25519Error::InvalidSignature`] if
    /// either component signature does not verify.
    pub fn verify(
        &self,
        message: &[u8],
        signature: &[u8; Self::SIGNATURE_SIZE],
        ctx: &[u8],
    ) -> Result<(), MlDsa44Ed25519Error> {
        let mut m_prime = [0u8; Self::MESSAGE_REPRESENTATIVE_MAX_SIZE];
        let m_prime_len = message_representative_44(message, ctx, &mut m_prime)?;
        let m_prime = &m_prime[..m_prime_len];

        let (mldsa_public_key, ed25519_public_key) = split_public_key_44(&self.bytes);
        let (mldsa_signature, ed25519_signature) = split_signature_44(signature);

        MlDsa44PublicKey::from_bytes(mldsa_public_key).verify(m_prime, mldsa_signature, Self::LABEL)?;

        let ed25519_public_key =
            ed25519::PublicKey::from_bytes(ed25519_public_key).map_err(|_| MlDsa44Ed25519Error::InvalidPublicKey)?;
        ed25519_public_key
            .verify(m_prime, ed25519_signature)
            .map_err(|_| MlDsa44Ed25519Error::InvalidSignature)?;

        Ok(())
    }
}

impl From<&[u8; MlDsa44Ed25519Sha512PublicKey::SIZE]> for MlDsa44Ed25519Sha512PublicKey {
    fn from(bytes: &[u8; MlDsa44Ed25519Sha512PublicKey::SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa44Ed25519Sha512PublicKey {
    type Error = MlDsa44Ed25519Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; MlDsa44Ed25519Sha512PublicKey::SIZE] =
            bytes.try_into().map_err(|_| MlDsa44Ed25519Error::InvalidPublicKey)?;
        Ok(Self::from_bytes(bytes))
    }
}

/// An expanded ML-DSA-44-Ed25519-SHA512 private key.
///
/// The value combines an expanded [`MlDsa44SecretKey`] (which caches the
/// NTT-domain matrix and secret vectors) with an expanded Ed25519 signing key.
/// It is a plain fixed-size value that never allocates, but it is large (about
/// [`MlDsa44Ed25519Sha512SecretKey::EXPANDED_SIZE`] bytes), so be careful if
/// allocating it on the stack.
///
/// The key is zeroized on drop when the `zeroize` feature is enabled.
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
pub struct MlDsa44Ed25519Sha512SecretKey {
    mldsa: MlDsa44SecretKey,
    ed25519: ed25519::SecretKey,
}

impl MlDsa44Ed25519Sha512SecretKey {
    /// Size in bytes of the interoperable private-key encoding.
    ///
    /// This is a 32-byte ML-DSA seed followed by a 32-byte Ed25519 seed.
    pub const SIZE: usize = ML_DSA_SEED_SIZE + ed25519::SECRET_KEY_SIZE;

    /// Size in bytes of an initialized key.
    ///
    /// Useful for sizing caller-owned/arena storage on memory-constrained
    /// targets.
    pub const EXPANDED_SIZE: usize = core::mem::size_of::<Self>();

    /// Expands a private key from its interoperable 64-byte encoding.
    ///
    /// The encoding is a 32-byte ML-DSA seed followed by a 32-byte Ed25519
    /// seed. The same input always produces the same key.
    pub fn new(bytes: &[u8; Self::SIZE]) -> Self {
        let (mldsa_seed, ed25519_seed) = bytes.split_at(ML_DSA_SEED_SIZE);
        Self::from_seeds(
            mldsa_seed
                .try_into()
                .expect("ML-DSA seed length is checked by split_at"),
            ed25519_seed
                .try_into()
                .expect("Ed25519 seed length is checked by split_at"),
        )
    }

    /// Expands a private key from its two component seeds.
    ///
    /// The resulting key serializes to `mldsa_seed ‖ ed25519_seed`.
    pub fn from_seeds(mldsa_seed: &[u8; ML_DSA_SEED_SIZE], ed25519_seed: &[u8; ed25519::SECRET_KEY_SIZE]) -> Self {
        Self {
            mldsa: MlDsa44SecretKey::new(mldsa_seed),
            ed25519: ed25519::SecretKey::from_bytes(ed25519_seed),
        }
    }

    /// Generates a fresh random private key.
    ///
    /// The 64-byte private key can be retrieved afterwards with
    /// [`to_bytes`](Self::to_bytes) so it can be persisted.
    ///
    /// Returns [`MlDsa44Ed25519Error::Random`] when the operating system's
    /// random number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn generate() -> Result<Self, MlDsa44Ed25519Error> {
        let bytes: [u8; Self::SIZE] = crate::random::bytes()?;
        Ok(Self::new(&bytes))
    }

    /// Returns the 64-byte interoperable encoding of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0u8; Self::SIZE];
        bytes[..ML_DSA_SEED_SIZE].copy_from_slice(self.mldsa.seed());
        bytes[ML_DSA_SEED_SIZE..].copy_from_slice(&self.ed25519.to_bytes());
        bytes
    }

    /// Returns the public key for this private key.
    pub fn public_key(&self) -> MlDsa44Ed25519Sha512PublicKey {
        let mut bytes = [0u8; MlDsa44Ed25519Sha512PublicKey::SIZE];
        bytes[..ML_DSA_44_PUBLIC_KEY_SIZE].copy_from_slice(&self.mldsa.public_key().to_bytes());
        bytes[ML_DSA_44_PUBLIC_KEY_SIZE..].copy_from_slice(&self.ed25519.public_key().to_bytes());
        MlDsa44Ed25519Sha512PublicKey {
            bytes,
        }
    }

    /// Signs `message` with a fresh random nonce.
    ///
    /// `ctx` is the application context string and must be at most 255 bytes.
    ///
    /// Returns [`MlDsa44Ed25519Error::ContextTooLong`] if `ctx` is too long
    /// and [`MlDsa44Ed25519Error::Random`] when the operating system's random
    /// number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn sign(
        &self,
        message: &[u8],
        ctx: &[u8],
    ) -> Result<[u8; MlDsa44Ed25519Sha512PublicKey::SIGNATURE_SIZE], MlDsa44Ed25519Error> {
        let rnd: [u8; 32] = crate::random::bytes()?;
        self.sign_derand(message, ctx, &rnd)
    }

    /// Signs `message` deterministically for a fixed 32-byte `rnd`.
    ///
    /// Passing `rnd = [0u8; 32]` gives the deterministic ML-DSA signing
    /// variant; any other value gives the hedged/randomized variant. The
    /// Ed25519 component is always deterministic. `ctx` must be at most 255
    /// bytes, returning [`MlDsa44Ed25519Error::ContextTooLong`] otherwise.
    pub fn sign_derand(
        &self,
        message: &[u8],
        ctx: &[u8],
        rnd: &[u8; 32],
    ) -> Result<[u8; MlDsa44Ed25519Sha512PublicKey::SIGNATURE_SIZE], MlDsa44Ed25519Error> {
        let mut m_prime = [0u8; MlDsa44Ed25519Sha512PublicKey::MESSAGE_REPRESENTATIVE_MAX_SIZE];
        let m_prime_len = message_representative_44(message, ctx, &mut m_prime)?;
        let m_prime = &m_prime[..m_prime_len];

        let mldsa_signature = self
            .mldsa
            .sign_derand(m_prime, MlDsa44Ed25519Sha512PublicKey::LABEL, rnd)?;
        let ed25519_signature = self.ed25519.sign(m_prime);

        let mut signature = [0u8; MlDsa44Ed25519Sha512PublicKey::SIGNATURE_SIZE];
        signature[..ML_DSA_44_SIGNATURE_SIZE].copy_from_slice(&mldsa_signature);
        signature[ML_DSA_44_SIGNATURE_SIZE..].copy_from_slice(&ed25519_signature);
        Ok(signature)
    }
}

impl From<&[u8; MlDsa44Ed25519Sha512SecretKey::SIZE]> for MlDsa44Ed25519Sha512SecretKey {
    fn from(bytes: &[u8; MlDsa44Ed25519Sha512SecretKey::SIZE]) -> Self {
        Self::new(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa44Ed25519Sha512SecretKey {
    type Error = MlDsa44Ed25519Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; MlDsa44Ed25519Sha512SecretKey::SIZE] =
            bytes.try_into().map_err(|_| MlDsa44Ed25519Error::InvalidPrivateKey)?;
        Ok(Self::new(bytes))
    }
}

fn message_representative_44(
    message: &[u8],
    ctx: &[u8],
    out: &mut [u8; MlDsa44Ed25519Sha512PublicKey::MESSAGE_REPRESENTATIVE_MAX_SIZE],
) -> Result<usize, MlDsa44Ed25519Error> {
    if ctx.len() > MlDsa44Ed25519Sha512PublicKey::CONTEXT_MAX_LEN {
        return Err(MlDsa44Ed25519Error::ContextTooLong);
    }

    let mut ph = [0u8; PH_SIZE];
    ph.copy_from_slice(Sha512::hash(message).as_ref());

    Ok(write_message_representative(
        MlDsa44Ed25519Sha512PublicKey::LABEL,
        &ph,
        ctx,
        out,
    ))
}

fn split_public_key_44(
    bytes: &[u8; MlDsa44Ed25519Sha512PublicKey::SIZE],
) -> (&[u8; ML_DSA_44_PUBLIC_KEY_SIZE], &[u8; ed25519::PUBLIC_KEY_SIZE]) {
    let (mldsa, ed25519) = bytes.split_at(ML_DSA_44_PUBLIC_KEY_SIZE);
    (
        mldsa
            .try_into()
            .expect("ML-DSA public key length is checked by split_at"),
        ed25519
            .try_into()
            .expect("Ed25519 public key length is checked by split_at"),
    )
}

fn split_signature_44(
    signature: &[u8; MlDsa44Ed25519Sha512PublicKey::SIGNATURE_SIZE],
) -> (&[u8; ML_DSA_44_SIGNATURE_SIZE], &[u8; ed25519::SIGNATURE_SIZE]) {
    let (mldsa, ed25519) = signature.split_at(ML_DSA_44_SIGNATURE_SIZE);
    (
        mldsa
            .try_into()
            .expect("ML-DSA signature length is checked by split_at"),
        ed25519
            .try_into()
            .expect("Ed25519 signature length is checked by split_at"),
    )
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-65 + Ed25519 + SHA-512
////////////////////////////////////////////////////////////////////////////////////////////////////

/// Error type for ML-DSA-65-Ed25519-SHA512 operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlDsa65Ed25519Error {
    /// The context string is longer than 255 bytes.
    ContextTooLong,
    /// The private key encoding has the wrong length.
    InvalidPrivateKey,
    /// A public key is malformed (wrong length, non-canonical encoding or a
    /// small-order Ed25519 point).
    InvalidPublicKey,
    /// A signature is invalid.
    InvalidSignature,
    /// The ML-DSA signing rejection loop exceeded the FIPS 204 limit of 814
    /// iterations. This is statistically impossible in practice and indicates
    /// a fault or a broken random number generator.
    RetryLimitExceeded,
    /// No random number generator is available or it failed.
    Random(RandomError),
}

impl core::fmt::Display for MlDsa65Ed25519Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MlDsa65Ed25519Error::ContextTooLong => write!(f, "context length exceeds 255 bytes"),
            MlDsa65Ed25519Error::InvalidPrivateKey => write!(f, "private key is not valid"),
            MlDsa65Ed25519Error::InvalidPublicKey => write!(f, "public key is not valid"),
            MlDsa65Ed25519Error::InvalidSignature => write!(f, "signature is not valid"),
            MlDsa65Ed25519Error::RetryLimitExceeded => write!(f, "signing retry limit exceeded"),
            MlDsa65Ed25519Error::Random(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for MlDsa65Ed25519Error {}

impl From<MlDsaError> for MlDsa65Ed25519Error {
    fn from(err: MlDsaError) -> Self {
        match err {
            MlDsaError::ContextTooLong => MlDsa65Ed25519Error::ContextTooLong,
            // Component values always have a fixed length here, so a length
            // error can only come from an internal inconsistency.
            MlDsaError::InvalidSignature | MlDsaError::InvalidSignatureLength => MlDsa65Ed25519Error::InvalidSignature,
            MlDsaError::InvalidPublicKey => MlDsa65Ed25519Error::InvalidPublicKey,
            MlDsaError::RetryLimitExceeded => MlDsa65Ed25519Error::RetryLimitExceeded,
            MlDsaError::Random(err) => MlDsa65Ed25519Error::Random(err),
        }
    }
}

impl From<RandomError> for MlDsa65Ed25519Error {
    fn from(err: RandomError) -> Self {
        MlDsa65Ed25519Error::Random(err)
    }
}

/// An ML-DSA-65-Ed25519-SHA512 public key.
///
/// Verification is stateless. Build it from its 1984-byte encoding with
/// [`from_bytes`](Self::from_bytes) and call
/// [`verify`](Self::verify) with a message, signature and optional context.
///
/// The Ed25519 component is validated lazily during verification:
/// [`from_bytes`](Self::from_bytes) does not parse the key material, matching
/// the RFC 10073 rule that deserialization does not check well-formedness.
///
/// ```
/// # use crypto::mldsa::{MlDsa65Ed25519Sha512PublicKey, MlDsa65Ed25519Sha512SecretKey};
/// # let seed = [7u8; 64];
/// let key = MlDsa65Ed25519Sha512SecretKey::new(&seed);
/// let signature = key.sign_derand(b"message", b"context", &[0u8; 32]).unwrap();
/// let public_key = MlDsa65Ed25519Sha512PublicKey::from_bytes(&key.public_key().to_bytes());
/// assert!(public_key.verify(b"message", &signature, b"context").is_ok());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlDsa65Ed25519Sha512PublicKey {
    bytes: [u8; MlDsa65Ed25519Sha512PublicKey::SIZE],
}

impl MlDsa65Ed25519Sha512PublicKey {
    /// Size in bytes of an encoded public key.
    pub const SIZE: usize = ML_DSA_65_PUBLIC_KEY_SIZE + ed25519::PUBLIC_KEY_SIZE;

    /// Size in bytes of an encoded signature.
    pub const SIGNATURE_SIZE: usize = ML_DSA_65_SIGNATURE_SIZE + ed25519::SIGNATURE_SIZE;

    /// Maximum length in bytes of the application context string.
    pub const CONTEXT_MAX_LEN: usize = 255;

    /// Signature label for `id-MLDSA65-Ed25519-SHA512` (section 6).
    ///
    /// The ML-DSA component uses it as its FIPS 204 context string.
    pub const LABEL: &[u8] = b"COMPSIG-MLDSA65-Ed25519-SHA512";

    /// Maximum size in bytes of the message representative `M'`.
    ///
    /// `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ SHA-512(M)`, with `len(ctx)` at
    /// most 255 bytes.
    pub(crate) const MESSAGE_REPRESENTATIVE_MAX_SIZE: usize =
        PREFIX.len() + Self::LABEL.len() + 1 + Self::CONTEXT_MAX_LEN + PH_SIZE;

    /// Creates a public key from its 1984-byte encoded form.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            bytes: *bytes,
        }
    }

    /// Returns the 1984-byte encoded form of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        self.bytes
    }

    /// Verifies an ML-DSA-65-Ed25519-SHA512 `signature` over `message` with
    /// the optional context `ctx`.
    ///
    /// Returns [`MlDsa65Ed25519Error::ContextTooLong`] if `ctx` exceeds 255
    /// bytes, [`MlDsa65Ed25519Error::InvalidPublicKey`] if the Ed25519 public
    /// key cannot be decoded, and [`MlDsa65Ed25519Error::InvalidSignature`] if
    /// either component signature does not verify.
    pub fn verify(
        &self,
        message: &[u8],
        signature: &[u8; Self::SIGNATURE_SIZE],
        ctx: &[u8],
    ) -> Result<(), MlDsa65Ed25519Error> {
        let mut m_prime = [0u8; Self::MESSAGE_REPRESENTATIVE_MAX_SIZE];
        let m_prime_len = message_representative(message, ctx, &mut m_prime)?;
        let m_prime = &m_prime[..m_prime_len];

        let (mldsa_public_key, ed25519_public_key) = split_public_key(&self.bytes);
        let (mldsa_signature, ed25519_signature) = split_signature(signature);

        MlDsa65PublicKey::from_bytes(mldsa_public_key).verify(m_prime, mldsa_signature, Self::LABEL)?;

        let ed25519_public_key =
            ed25519::PublicKey::from_bytes(ed25519_public_key).map_err(|_| MlDsa65Ed25519Error::InvalidPublicKey)?;
        ed25519_public_key
            .verify(m_prime, ed25519_signature)
            .map_err(|_| MlDsa65Ed25519Error::InvalidSignature)?;

        Ok(())
    }
}

impl From<&[u8; MlDsa65Ed25519Sha512PublicKey::SIZE]> for MlDsa65Ed25519Sha512PublicKey {
    fn from(bytes: &[u8; MlDsa65Ed25519Sha512PublicKey::SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa65Ed25519Sha512PublicKey {
    type Error = MlDsa65Ed25519Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; MlDsa65Ed25519Sha512PublicKey::SIZE] =
            bytes.try_into().map_err(|_| MlDsa65Ed25519Error::InvalidPublicKey)?;
        Ok(Self::from_bytes(bytes))
    }
}

/// An expanded ML-DSA-65-Ed25519-SHA512 private key.
///
/// The value combines an expanded [`MlDsa65SecretKey`] (which caches the
/// NTT-domain matrix and secret vectors) with an expanded Ed25519 signing key.
/// It is a plain fixed-size value that never allocates, but it is large (about
/// [`MlDsa65Ed25519Sha512SecretKey::EXPANDED_SIZE`] bytes), so be careful if
/// allocating it on the stack.
///
/// The key is zeroized on drop when the `zeroize` feature is enabled.
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
pub struct MlDsa65Ed25519Sha512SecretKey {
    mldsa: MlDsa65SecretKey,
    ed25519: ed25519::SecretKey,
}

impl MlDsa65Ed25519Sha512SecretKey {
    /// Size in bytes of the interoperable private-key encoding.
    ///
    /// This is a 32-byte ML-DSA seed followed by a 32-byte Ed25519 seed.
    pub const SIZE: usize = ML_DSA_SEED_SIZE + ed25519::SECRET_KEY_SIZE;

    /// Size in bytes of an initialized key.
    ///
    /// Useful for sizing caller-owned/arena storage on memory-constrained
    /// targets.
    pub const EXPANDED_SIZE: usize = core::mem::size_of::<Self>();

    /// Expands a private key from its interoperable 64-byte encoding.
    ///
    /// The encoding is a 32-byte ML-DSA seed followed by a 32-byte Ed25519
    /// seed. The same input always produces the same key.
    pub fn new(bytes: &[u8; Self::SIZE]) -> Self {
        let (mldsa_seed, ed25519_seed) = bytes.split_at(ML_DSA_SEED_SIZE);
        Self::from_seeds(
            mldsa_seed
                .try_into()
                .expect("ML-DSA seed length is checked by split_at"),
            ed25519_seed
                .try_into()
                .expect("Ed25519 seed length is checked by split_at"),
        )
    }

    /// Expands a private key from its two component seeds.
    ///
    /// The resulting key serializes to `mldsa_seed ‖ ed25519_seed`.
    pub fn from_seeds(mldsa_seed: &[u8; ML_DSA_SEED_SIZE], ed25519_seed: &[u8; ed25519::SECRET_KEY_SIZE]) -> Self {
        Self {
            mldsa: MlDsa65SecretKey::new(mldsa_seed),
            ed25519: ed25519::SecretKey::from_bytes(ed25519_seed),
        }
    }

    /// Generates a fresh random private key.
    ///
    /// The 64-byte private key can be retrieved afterwards with
    /// [`to_bytes`](Self::to_bytes) so it can be persisted.
    ///
    /// Returns [`MlDsa65Ed25519Error::Random`] when the operating system's
    /// random number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn generate() -> Result<Self, MlDsa65Ed25519Error> {
        let bytes: [u8; Self::SIZE] = crate::random::bytes()?;
        Ok(Self::new(&bytes))
    }

    /// Returns the 64-byte interoperable encoding of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0u8; Self::SIZE];
        bytes[..ML_DSA_SEED_SIZE].copy_from_slice(self.mldsa.seed());
        bytes[ML_DSA_SEED_SIZE..].copy_from_slice(&self.ed25519.to_bytes());
        bytes
    }

    /// Returns the public key for this private key.
    pub fn public_key(&self) -> MlDsa65Ed25519Sha512PublicKey {
        let mut bytes = [0u8; MlDsa65Ed25519Sha512PublicKey::SIZE];
        bytes[..ML_DSA_65_PUBLIC_KEY_SIZE].copy_from_slice(&self.mldsa.public_key().to_bytes());
        bytes[ML_DSA_65_PUBLIC_KEY_SIZE..].copy_from_slice(&self.ed25519.public_key().to_bytes());
        MlDsa65Ed25519Sha512PublicKey {
            bytes,
        }
    }

    /// Signs `message` with a fresh random nonce.
    ///
    /// `ctx` is the application context string and must be at most 255 bytes.
    ///
    /// Returns [`MlDsa65Ed25519Error::ContextTooLong`] if `ctx` is too long
    /// and [`MlDsa65Ed25519Error::Random`] when the operating system's random
    /// number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn sign(
        &self,
        message: &[u8],
        ctx: &[u8],
    ) -> Result<[u8; MlDsa65Ed25519Sha512PublicKey::SIGNATURE_SIZE], MlDsa65Ed25519Error> {
        let rnd: [u8; 32] = crate::random::bytes()?;
        self.sign_derand(message, ctx, &rnd)
    }

    /// Signs `message` deterministically for a fixed 32-byte `rnd`.
    ///
    /// Passing `rnd = [0u8; 32]` gives the deterministic ML-DSA signing
    /// variant; any other value gives the hedged/randomized variant. The
    /// Ed25519 component is always deterministic. `ctx` must be at most 255
    /// bytes, returning [`MlDsa65Ed25519Error::ContextTooLong`] otherwise.
    pub fn sign_derand(
        &self,
        message: &[u8],
        ctx: &[u8],
        rnd: &[u8; 32],
    ) -> Result<[u8; MlDsa65Ed25519Sha512PublicKey::SIGNATURE_SIZE], MlDsa65Ed25519Error> {
        let mut m_prime = [0u8; MlDsa65Ed25519Sha512PublicKey::MESSAGE_REPRESENTATIVE_MAX_SIZE];
        let m_prime_len = message_representative(message, ctx, &mut m_prime)?;
        let m_prime = &m_prime[..m_prime_len];

        let mldsa_signature = self
            .mldsa
            .sign_derand(m_prime, MlDsa65Ed25519Sha512PublicKey::LABEL, rnd)?;
        let ed25519_signature = self.ed25519.sign(m_prime);

        let mut signature = [0u8; MlDsa65Ed25519Sha512PublicKey::SIGNATURE_SIZE];
        signature[..ML_DSA_65_SIGNATURE_SIZE].copy_from_slice(&mldsa_signature);
        signature[ML_DSA_65_SIGNATURE_SIZE..].copy_from_slice(&ed25519_signature);
        Ok(signature)
    }
}

impl From<&[u8; MlDsa65Ed25519Sha512SecretKey::SIZE]> for MlDsa65Ed25519Sha512SecretKey {
    fn from(bytes: &[u8; MlDsa65Ed25519Sha512SecretKey::SIZE]) -> Self {
        Self::new(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa65Ed25519Sha512SecretKey {
    type Error = MlDsa65Ed25519Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; MlDsa65Ed25519Sha512SecretKey::SIZE] =
            bytes.try_into().map_err(|_| MlDsa65Ed25519Error::InvalidPrivateKey)?;
        Ok(Self::new(bytes))
    }
}

/// Computes `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ SHA-512(message)` into
/// `out` and returns its length.
///
/// This is exposed to the crate so the test suite can compare the message
/// representative against fixed vectors.
pub(crate) fn message_representative(
    message: &[u8],
    ctx: &[u8],
    out: &mut [u8; MlDsa65Ed25519Sha512PublicKey::MESSAGE_REPRESENTATIVE_MAX_SIZE],
) -> Result<usize, MlDsa65Ed25519Error> {
    if ctx.len() > MlDsa65Ed25519Sha512PublicKey::CONTEXT_MAX_LEN {
        return Err(MlDsa65Ed25519Error::ContextTooLong);
    }

    let mut ph = [0u8; PH_SIZE];
    ph.copy_from_slice(Sha512::hash(message).as_ref());

    Ok(write_message_representative(
        MlDsa65Ed25519Sha512PublicKey::LABEL,
        &ph,
        ctx,
        out,
    ))
}

fn split_public_key(
    bytes: &[u8; MlDsa65Ed25519Sha512PublicKey::SIZE],
) -> (&[u8; ML_DSA_65_PUBLIC_KEY_SIZE], &[u8; ed25519::PUBLIC_KEY_SIZE]) {
    let (mldsa, ed25519) = bytes.split_at(ML_DSA_65_PUBLIC_KEY_SIZE);
    (
        mldsa
            .try_into()
            .expect("ML-DSA public key length is checked by split_at"),
        ed25519
            .try_into()
            .expect("Ed25519 public key length is checked by split_at"),
    )
}

fn split_signature(
    signature: &[u8; MlDsa65Ed25519Sha512PublicKey::SIGNATURE_SIZE],
) -> (&[u8; ML_DSA_65_SIGNATURE_SIZE], &[u8; ed25519::SIGNATURE_SIZE]) {
    let (mldsa, ed25519) = signature.split_at(ML_DSA_65_SIGNATURE_SIZE);
    (
        mldsa
            .try_into()
            .expect("ML-DSA signature length is checked by split_at"),
        ed25519
            .try_into()
            .expect("Ed25519 signature length is checked by split_at"),
    )
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-87 + Ed448 + SHAKE256
////////////////////////////////////////////////////////////////////////////////////////////////////

/// Error type for `id-MLDSA87-Ed448-SHAKE256` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlDsa87Ed448Error {
    /// The context string is longer than 255 bytes.
    ContextTooLong,
    /// The private key encoding has the wrong length.
    InvalidPrivateKey,
    /// A public key is malformed (wrong length, non-canonical encoding or an
    /// invalid Ed448 point).
    InvalidPublicKey,
    /// A signature is invalid.
    InvalidSignature,
    /// The ML-DSA signing rejection loop exceeded the FIPS 204 limit of 814
    /// iterations. This is statistically impossible in practice and indicates
    /// a fault or a broken random number generator.
    RetryLimitExceeded,
    /// No random number generator is available or it failed.
    Random(RandomError),
}

impl core::fmt::Display for MlDsa87Ed448Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MlDsa87Ed448Error::ContextTooLong => write!(f, "context length exceeds 255 bytes"),
            MlDsa87Ed448Error::InvalidPrivateKey => write!(f, "private key is not valid"),
            MlDsa87Ed448Error::InvalidPublicKey => write!(f, "public key is not valid"),
            MlDsa87Ed448Error::InvalidSignature => write!(f, "signature is not valid"),
            MlDsa87Ed448Error::RetryLimitExceeded => write!(f, "signing retry limit exceeded"),
            MlDsa87Ed448Error::Random(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for MlDsa87Ed448Error {}

impl From<MlDsaError> for MlDsa87Ed448Error {
    fn from(err: MlDsaError) -> Self {
        match err {
            MlDsaError::ContextTooLong => MlDsa87Ed448Error::ContextTooLong,
            // Component values always have a fixed length here, so a length
            // error can only come from an internal inconsistency.
            MlDsaError::InvalidSignature | MlDsaError::InvalidSignatureLength => MlDsa87Ed448Error::InvalidSignature,
            MlDsaError::InvalidPublicKey => MlDsa87Ed448Error::InvalidPublicKey,
            MlDsaError::RetryLimitExceeded => MlDsa87Ed448Error::RetryLimitExceeded,
            MlDsaError::Random(err) => MlDsa87Ed448Error::Random(err),
        }
    }
}

impl From<RandomError> for MlDsa87Ed448Error {
    fn from(err: RandomError) -> Self {
        MlDsa87Ed448Error::Random(err)
    }
}

/// An ML-DSA-87-Ed448-SHAKE256 public key.
///
/// Verification is stateless. Build it from its 2649-byte encoding with
/// [`from_bytes`](Self::from_bytes) and call
/// [`verify`](Self::verify) with a message, signature and optional context.
///
/// The Ed448 component is validated lazily during verification:
/// [`from_bytes`](Self::from_bytes) does not parse the key material, matching
/// RFC 10073's rule that deserialization does not check well-formedness.
///
/// ```
/// # use crypto::mldsa::{MlDsa87Ed448Shake256PublicKey, MlDsa87Ed448Shake256SecretKey};
/// # let seed = [7u8; MlDsa87Ed448Shake256SecretKey::SIZE];
/// let key = MlDsa87Ed448Shake256SecretKey::new(&seed);
/// let signature = key.sign_derand(b"message", b"context", &[0u8; 32]).unwrap();
/// let public_key = MlDsa87Ed448Shake256PublicKey::from_bytes(&key.public_key().to_bytes());
/// assert!(public_key.verify(b"message", &signature, b"context").is_ok());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlDsa87Ed448Shake256PublicKey {
    bytes: [u8; MlDsa87Ed448Shake256PublicKey::SIZE],
}

impl MlDsa87Ed448Shake256PublicKey {
    /// Size in bytes of an encoded public key.
    pub const SIZE: usize = ML_DSA_87_PUBLIC_KEY_SIZE + ed448::PUBLIC_KEY_SIZE;

    /// Size in bytes of an encoded signature.
    pub const SIGNATURE_SIZE: usize = ML_DSA_87_SIGNATURE_SIZE + ed448::SIGNATURE_SIZE;

    /// Maximum length in bytes of the application context string.
    pub const CONTEXT_MAX_LEN: usize = 255;

    /// Signature label for `id-MLDSA87-Ed448-SHAKE256` (RFC 10073).
    ///
    /// The ML-DSA component uses it as its FIPS 204 context string.
    pub const LABEL: &[u8] = b"COMPSIG-MLDSA87-Ed448-SHAKE256";

    /// Maximum size in bytes of the message representative `M'`.
    ///
    /// `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ SHAKE256(M, 64)`, with
    /// `len(ctx)` at most 255 bytes.
    pub(crate) const MESSAGE_REPRESENTATIVE_MAX_SIZE: usize =
        PREFIX.len() + Self::LABEL.len() + 1 + Self::CONTEXT_MAX_LEN + PH_SIZE;

    /// Creates a public key from its 2649-byte encoded form.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            bytes: *bytes,
        }
    }

    /// Returns the 2649-byte encoded form of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        self.bytes
    }

    /// Verifies an ML-DSA-87-Ed448-SHAKE256 `signature` over `message` with
    /// the optional context `ctx`.
    ///
    /// Returns [`MlDsa87Ed448Error::ContextTooLong`] if `ctx` exceeds 255
    /// bytes, [`MlDsa87Ed448Error::InvalidPublicKey`] if the Ed448 public key
    /// cannot be decoded, and [`MlDsa87Ed448Error::InvalidSignature`] if either
    /// component signature does not verify.
    pub fn verify(
        &self,
        message: &[u8],
        signature: &MlDsa87Ed448Shake256Signature,
        ctx: &[u8],
    ) -> Result<(), MlDsa87Ed448Error> {
        let mut m_prime = [0u8; Self::MESSAGE_REPRESENTATIVE_MAX_SIZE];
        let m_prime_len = message_representative_87_from_message(message, ctx, &mut m_prime)?;
        self.verify_components(&m_prime[..m_prime_len], signature)
    }

    /// Verifies a signature over an already-computed 64-byte `SHAKE256(M)`
    /// pre-hash with the optional context `ctx`.
    ///
    /// Use this to stream a large message through
    /// [`MlDsa87Ed448Shake256MessageRepresentative::hasher`] instead of holding
    /// it in memory.
    pub fn verify_prehashed(
        &self,
        prehash: &[u8; 64],
        signature: &MlDsa87Ed448Shake256Signature,
        ctx: &[u8],
    ) -> Result<(), MlDsa87Ed448Error> {
        let mut m_prime = [0u8; Self::MESSAGE_REPRESENTATIVE_MAX_SIZE];
        let m_prime_len = message_representative_87_from_prehash(prehash, ctx, &mut m_prime)?;
        self.verify_components(&m_prime[..m_prime_len], signature)
    }

    fn verify_components(
        &self,
        m_prime: &[u8],
        signature: &MlDsa87Ed448Shake256Signature,
    ) -> Result<(), MlDsa87Ed448Error> {
        let (mldsa_public_key, ed448_public_key) = split_public_key_87(&self.bytes);
        let (mldsa_signature, ed448_signature) = signature.to_parts();

        MlDsa87PublicKey::from_bytes(mldsa_public_key).verify(m_prime, mldsa_signature, Self::LABEL)?;

        let ed448_public_key =
            ed448::PublicKey::from_bytes(ed448_public_key).map_err(|_| MlDsa87Ed448Error::InvalidPublicKey)?;
        ed448_public_key
            .verify(m_prime, ed448_signature)
            .map_err(|_| MlDsa87Ed448Error::InvalidSignature)?;

        Ok(())
    }
}

impl From<&[u8; MlDsa87Ed448Shake256PublicKey::SIZE]> for MlDsa87Ed448Shake256PublicKey {
    fn from(bytes: &[u8; MlDsa87Ed448Shake256PublicKey::SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa87Ed448Shake256PublicKey {
    type Error = MlDsa87Ed448Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; MlDsa87Ed448Shake256PublicKey::SIZE] =
            bytes.try_into().map_err(|_| MlDsa87Ed448Error::InvalidPublicKey)?;
        Ok(Self::from_bytes(bytes))
    }
}

/// An ML-DSA-87-Ed448-SHAKE256 message representative.
///
/// This is `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ SHAKE256(M, 64)`. Both
/// component signatures sign this value: ML-DSA-87 with [`Self::LABEL`] as its
/// FIPS 204 context string, and Ed448 in pure (non-pre-hashed) mode.
#[derive(Clone, PartialEq, Eq)]
pub struct MlDsa87Ed448Shake256MessageRepresentative {
    bytes: [u8; Self::MAX_SIZE],
    len: usize,
}

impl MlDsa87Ed448Shake256MessageRepresentative {
    /// Maximum size in bytes of the message representative.
    pub const MAX_SIZE: usize = PREFIX.len() + Self::LABEL.len() + 1 + Self::CONTEXT_MAX_LEN + PH_SIZE;

    /// Maximum length in bytes of the application context string.
    pub const CONTEXT_MAX_LEN: usize = 255;

    /// Signature label for `id-MLDSA87-Ed448-SHAKE256` (RFC 10073).
    pub const LABEL: &[u8] = b"COMPSIG-MLDSA87-Ed448-SHAKE256";

    /// Returns a SHAKE256 hasher for computing `PH(M) = SHAKE256(M, 64)`.
    ///
    /// ```
    /// # use crypto::{Hasher, mldsa::MlDsa87Ed448Shake256MessageRepresentative};
    /// let mut hasher = MlDsa87Ed448Shake256MessageRepresentative::hasher();
    /// hasher.update(b"first chunk");
    /// hasher.update(b"second chunk");
    /// let prehash = hasher.sum();
    /// let prehash: &[u8; 64] = prehash.as_ref().try_into().unwrap();
    /// ```
    pub fn hasher() -> Shake256 {
        Shake256::new()
    }

    /// Builds the message representative for `message` and `ctx`.
    ///
    /// Returns [`MlDsa87Ed448Error::ContextTooLong`] when `ctx` exceeds 255
    /// bytes.
    pub fn from_message(message: &[u8], ctx: &[u8]) -> Result<Self, MlDsa87Ed448Error> {
        if ctx.len() > Self::CONTEXT_MAX_LEN {
            return Err(MlDsa87Ed448Error::ContextTooLong);
        }
        let mut prehash = [0u8; 64];
        Shake256::hash(message, &mut prehash);
        Self::from_prehash(&prehash, ctx)
    }

    /// Builds the message representative from an already-computed
    /// `SHAKE256(M, 64)` pre-hash and `ctx`.
    ///
    /// Returns [`MlDsa87Ed448Error::ContextTooLong`] when `ctx` exceeds 255
    /// bytes.
    pub fn from_prehash(prehash: &[u8; 64], ctx: &[u8]) -> Result<Self, MlDsa87Ed448Error> {
        let mut bytes = [0u8; Self::MAX_SIZE];
        let len = message_representative_87_from_prehash(prehash, ctx, &mut bytes)?;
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

impl AsRef<[u8]> for MlDsa87Ed448Shake256MessageRepresentative {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl core::fmt::Debug for MlDsa87Ed448Shake256MessageRepresentative {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("MlDsa87Ed448Shake256MessageRepresentative")
            .field(&self.as_bytes())
            .finish()
    }
}

/// An ML-DSA-87-Ed448-SHAKE256 signature.
///
/// The encoding is the ML-DSA-87 signature (4627 bytes) followed by the Ed448
/// signature (114 bytes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlDsa87Ed448Shake256Signature {
    bytes: [u8; Self::SIZE],
}

impl MlDsa87Ed448Shake256Signature {
    /// Size in bytes of an encoded signature.
    pub const SIZE: usize = ML_DSA_87_SIGNATURE_SIZE + ed448::SIGNATURE_SIZE;

    /// Creates a signature from its 4741-byte encoded form.
    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            bytes: *bytes,
        }
    }

    /// Returns the 4741-byte encoded form of this signature.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the 4741-byte encoded form of this signature.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        self.bytes
    }

    /// Combines externally produced component signatures.
    pub fn from_parts(mldsa: &[u8; ML_DSA_87_SIGNATURE_SIZE], ed448: &[u8; ed448::SIGNATURE_SIZE]) -> Self {
        let mut bytes = [0u8; Self::SIZE];
        bytes[..ML_DSA_87_SIGNATURE_SIZE].copy_from_slice(mldsa);
        bytes[ML_DSA_87_SIGNATURE_SIZE..].copy_from_slice(ed448);
        Self {
            bytes,
        }
    }

    /// Splits the signature into its component signatures.
    pub fn to_parts(&self) -> (&[u8; ML_DSA_87_SIGNATURE_SIZE], &[u8; ed448::SIGNATURE_SIZE]) {
        split_signature_87(&self.bytes)
    }
}

impl From<&[u8; MlDsa87Ed448Shake256Signature::SIZE]> for MlDsa87Ed448Shake256Signature {
    fn from(bytes: &[u8; MlDsa87Ed448Shake256Signature::SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa87Ed448Shake256Signature {
    type Error = MlDsa87Ed448Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; MlDsa87Ed448Shake256Signature::SIZE] =
            bytes.try_into().map_err(|_| MlDsa87Ed448Error::InvalidSignature)?;
        Ok(Self::from_bytes(bytes))
    }
}

impl AsRef<[u8]> for MlDsa87Ed448Shake256Signature {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

/// An expanded ML-DSA-87-Ed448-SHAKE256 private key.
///
/// The value combines an expanded [`MlDsa87SecretKey`] (which caches the
/// NTT-domain matrix and secret vectors) with an expanded Ed448 signing key.
/// It is a plain fixed-size value that never allocates, but it is large (about
/// [`MlDsa87Ed448Shake256SecretKey::EXPANDED_SIZE`] bytes), so be careful if
/// allocating it on the stack.
///
/// The key is zeroized on drop when the `zeroize` feature is enabled.
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
pub struct MlDsa87Ed448Shake256SecretKey {
    mldsa: MlDsa87SecretKey,
    ed448: ed448::SecretKey,
}

impl MlDsa87Ed448Shake256SecretKey {
    /// Size in bytes of the interoperable private-key encoding.
    ///
    /// This is a 32-byte ML-DSA seed followed by a 57-byte Ed448 seed.
    pub const SIZE: usize = ML_DSA_SEED_SIZE + ed448::SECRET_KEY_SIZE;

    /// Size in bytes of an initialized key.
    ///
    /// Useful for sizing caller-owned/arena storage on memory-constrained
    /// targets.
    pub const EXPANDED_SIZE: usize = core::mem::size_of::<Self>();

    /// Expands a private key from its interoperable 89-byte encoding.
    ///
    /// The encoding is a 32-byte ML-DSA seed followed by a 57-byte Ed448 seed.
    /// The same input always produces the same key.
    pub fn new(bytes: &[u8; Self::SIZE]) -> Self {
        let (mldsa_seed, ed448_seed) = bytes.split_at(ML_DSA_SEED_SIZE);
        Self::from_seeds(
            mldsa_seed
                .try_into()
                .expect("ML-DSA seed length is checked by split_at"),
            ed448_seed.try_into().expect("Ed448 seed length is checked by split_at"),
        )
    }

    /// Expands a private key from separate component seeds.
    pub fn from_seeds(mldsa_seed: &[u8; ML_DSA_SEED_SIZE], ed448_seed: &[u8; ed448::SECRET_KEY_SIZE]) -> Self {
        Self {
            mldsa: MlDsa87SecretKey::new(mldsa_seed),
            ed448: ed448::SecretKey::from_bytes(ed448_seed),
        }
    }

    /// Generates a fresh random key.
    ///
    /// Returns [`MlDsa87Ed448Error::Random`] when the operating system's random
    /// number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn generate() -> Result<Self, MlDsa87Ed448Error> {
        let mldsa_seed: [u8; ML_DSA_SEED_SIZE] = crate::random::bytes()?;
        let ed448_seed: [u8; ed448::SECRET_KEY_SIZE] = crate::random::bytes()?;
        Ok(Self::from_seeds(&mldsa_seed, &ed448_seed))
    }

    /// Returns the 89-byte interoperable encoding of this key.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0u8; Self::SIZE];
        bytes[..ML_DSA_SEED_SIZE].copy_from_slice(self.mldsa.seed());
        bytes[ML_DSA_SEED_SIZE..].copy_from_slice(&self.ed448.to_bytes());
        bytes
    }

    /// Returns the corresponding public key.
    pub fn public_key(&self) -> MlDsa87Ed448Shake256PublicKey {
        let mldsa = self.mldsa.public_key().to_bytes();
        let ed448 = self.ed448.public_key().to_bytes();

        let mut bytes = [0u8; MlDsa87Ed448Shake256PublicKey::SIZE];
        bytes[..ML_DSA_87_PUBLIC_KEY_SIZE].copy_from_slice(&mldsa);
        bytes[ML_DSA_87_PUBLIC_KEY_SIZE..].copy_from_slice(&ed448);
        MlDsa87Ed448Shake256PublicKey::from_bytes(&bytes)
    }

    /// Signs `message` with a fresh random nonce.
    ///
    /// `ctx` is the application context string and must be at most 255 bytes.
    ///
    /// Returns [`MlDsa87Ed448Error::ContextTooLong`] if `ctx` is too long and
    /// [`MlDsa87Ed448Error::Random`] when the operating system's random number
    /// generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn sign(&self, message: &[u8], ctx: &[u8]) -> Result<MlDsa87Ed448Shake256Signature, MlDsa87Ed448Error> {
        if ctx.len() > MlDsa87Ed448Shake256PublicKey::CONTEXT_MAX_LEN {
            return Err(MlDsa87Ed448Error::ContextTooLong);
        }
        let rnd: [u8; 32] = crate::random::bytes()?;
        self.sign_derand(message, ctx, &rnd)
    }

    /// Signs `message` deterministically for a fixed 32-byte `rnd`.
    ///
    /// Passing `rnd = [0u8; 32]` gives the deterministic ML-DSA signing
    /// variant; any other value gives the hedged/randomized variant. The Ed448
    /// component is always deterministic. `ctx` must be at most 255 bytes,
    /// returning [`MlDsa87Ed448Error::ContextTooLong`] otherwise.
    pub fn sign_derand(
        &self,
        message: &[u8],
        ctx: &[u8],
        rnd: &[u8; 32],
    ) -> Result<MlDsa87Ed448Shake256Signature, MlDsa87Ed448Error> {
        if ctx.len() > MlDsa87Ed448Shake256PublicKey::CONTEXT_MAX_LEN {
            return Err(MlDsa87Ed448Error::ContextTooLong);
        }
        let prehash = compute_prehash_87(message);
        self.sign_prehashed_derand(&prehash, ctx, rnd)
    }

    /// Signs an already-computed `prehash` with a fresh random nonce.
    ///
    /// This lets callers stream a large message through
    /// [`MlDsa87Ed448Shake256MessageRepresentative::hasher`] instead of holding
    /// it in memory.
    ///
    /// `prehash` must be the 64-byte output of `PH(M) = SHAKE256(M, 64)`.
    /// `ctx` must be at most 255 bytes.
    #[cfg(feature = "random")]
    pub fn sign_prehashed(
        &self,
        prehash: &[u8; 64],
        ctx: &[u8],
    ) -> Result<MlDsa87Ed448Shake256Signature, MlDsa87Ed448Error> {
        if ctx.len() > MlDsa87Ed448Shake256PublicKey::CONTEXT_MAX_LEN {
            return Err(MlDsa87Ed448Error::ContextTooLong);
        }
        let rnd: [u8; 32] = crate::random::bytes()?;
        self.sign_prehashed_derand(prehash, ctx, &rnd)
    }

    /// Signs an already-computed `prehash` deterministically for a fixed
    /// 32-byte `rnd`.
    ///
    /// The pre-hash requirements are the same as for `sign_prehashed`. `ctx`
    /// must be at most 255 bytes, returning
    /// [`MlDsa87Ed448Error::ContextTooLong`] otherwise.
    pub fn sign_prehashed_derand(
        &self,
        prehash: &[u8; 64],
        ctx: &[u8],
        rnd: &[u8; 32],
    ) -> Result<MlDsa87Ed448Shake256Signature, MlDsa87Ed448Error> {
        let m_prime = MlDsa87Ed448Shake256MessageRepresentative::from_prehash(prehash, ctx)?;
        Ok(MlDsa87Ed448Shake256Signature::from_parts(
            &self.sign_mldsa_component(&m_prime, rnd)?,
            &self.sign_ed448_component(&m_prime),
        ))
    }

    /// Signs a message representative with only the ML-DSA-87 component.
    ///
    /// The scheme's [`MlDsa87Ed448Shake256MessageRepresentative::LABEL`] is
    /// used as the FIPS 204 context string. Use this together with
    /// [`MlDsa87Ed448Shake256Signature::from_parts`] when the Ed448 component
    /// is produced externally.
    pub fn sign_mldsa_component(
        &self,
        message_representative: &MlDsa87Ed448Shake256MessageRepresentative,
        rnd: &[u8; 32],
    ) -> Result<[u8; ML_DSA_87_SIGNATURE_SIZE], MlDsa87Ed448Error> {
        Ok(self.mldsa.sign_derand(
            message_representative.as_bytes(),
            MlDsa87Ed448Shake256MessageRepresentative::LABEL,
            rnd,
        )?)
    }

    /// Signs a message representative with only the Ed448 component in pure
    /// (non-pre-hashed) mode.
    ///
    /// Use this together with [`MlDsa87Ed448Shake256Signature::from_parts`]
    /// when the ML-DSA-87 component is produced externally. RFC 10073 does not
    /// use the optional Ed448 context parameter.
    pub fn sign_ed448_component(
        &self,
        message_representative: &MlDsa87Ed448Shake256MessageRepresentative,
    ) -> [u8; ed448::SIGNATURE_SIZE] {
        self.ed448.sign(message_representative.as_bytes())
    }
}

impl From<&[u8; MlDsa87Ed448Shake256SecretKey::SIZE]> for MlDsa87Ed448Shake256SecretKey {
    fn from(bytes: &[u8; MlDsa87Ed448Shake256SecretKey::SIZE]) -> Self {
        Self::new(bytes)
    }
}

impl TryFrom<&[u8]> for MlDsa87Ed448Shake256SecretKey {
    type Error = MlDsa87Ed448Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let bytes: &[u8; MlDsa87Ed448Shake256SecretKey::SIZE] =
            bytes.try_into().map_err(|_| MlDsa87Ed448Error::InvalidPrivateKey)?;
        Ok(Self::new(bytes))
    }
}

/// Computes `PH(M) = SHAKE256(M, 64)`.
fn compute_prehash_87(message: &[u8]) -> [u8; 64] {
    let mut prehash = [0u8; 64];
    Shake256::hash(message, &mut prehash);
    prehash
}

/// Writes `M'` for the ML-DSA-87-Ed448 scheme from an already-computed
/// pre-hash.
fn message_representative_87_from_prehash(
    prehash: &[u8; 64],
    ctx: &[u8],
    out: &mut [u8; MlDsa87Ed448Shake256MessageRepresentative::MAX_SIZE],
) -> Result<usize, MlDsa87Ed448Error> {
    if ctx.len() > MlDsa87Ed448Shake256MessageRepresentative::CONTEXT_MAX_LEN {
        return Err(MlDsa87Ed448Error::ContextTooLong);
    }

    Ok(write_message_representative(
        MlDsa87Ed448Shake256MessageRepresentative::LABEL,
        prehash,
        ctx,
        out,
    ))
}

/// Computes `M'` for the ML-DSA-87-Ed448 scheme directly from a message.
fn message_representative_87_from_message(
    message: &[u8],
    ctx: &[u8],
    out: &mut [u8; MlDsa87Ed448Shake256MessageRepresentative::MAX_SIZE],
) -> Result<usize, MlDsa87Ed448Error> {
    let prehash = compute_prehash_87(message);
    message_representative_87_from_prehash(&prehash, ctx, out)
}

fn split_public_key_87(
    bytes: &[u8; MlDsa87Ed448Shake256PublicKey::SIZE],
) -> (&[u8; ML_DSA_87_PUBLIC_KEY_SIZE], &[u8; ed448::PUBLIC_KEY_SIZE]) {
    let (mldsa, ed448) = bytes.split_at(ML_DSA_87_PUBLIC_KEY_SIZE);
    (
        mldsa
            .try_into()
            .expect("ML-DSA public key length is checked by split_at"),
        ed448
            .try_into()
            .expect("Ed448 public key length is checked by split_at"),
    )
}

fn split_signature_87(
    signature: &[u8; MlDsa87Ed448Shake256Signature::SIZE],
) -> (&[u8; ML_DSA_87_SIGNATURE_SIZE], &[u8; ed448::SIGNATURE_SIZE]) {
    let (mldsa, ed448) = signature.split_at(ML_DSA_87_SIGNATURE_SIZE);
    (
        mldsa
            .try_into()
            .expect("ML-DSA signature length is checked by split_at"),
        ed448.try_into().expect("Ed448 signature length is checked by split_at"),
    )
}

#[cfg(test)]
#[path = "ml_dsa_composite_tests.rs"]
mod tests;
