//! Composite ML-KEM-1024 hybrids: `MLKEM1024-P384` and `MLKEM1024-X448`.
//!
//! This module implements the CG framework from
//! [draft-irtf-cfrg-hybrid-kems-12] with the concrete ML-KEM-1024 and
//! P-384/Curve448 nominal groups. The shared secret is
//! `SHA3-256(ss_PQ ‖ ss_T ‖ ct_T ‖ ek_T ‖ Label)`.
//!
//! # `MLKEM1024-P384`
//!
//! [`MlKem1024P384SecretKey`] is the standardized hybrid KEM from
//! [draft-irtf-cfrg-concrete-hybrid-kems-04] Section 4.3. It combines
//! ML-KEM-1024 with P-384 (secp384r1) using the CG combiner and the label
//! `MLKEM1024-P384`.
//!
//! | Value | Encoding | Size |
//! | --- | --- | --- |
//! | Decapsulation key | 32-byte seed | 32 B |
//! | Encapsulation key | ML-KEM-1024 `ek` ‖ P-384 uncompressed public key | 1665 B |
//! | Ciphertext | ML-KEM-1024 `ct` ‖ P-384 ephemeral public key | 1665 B |
//! | Shared secret | `SHA3-256` output | 32 B |
//!
//! Deterministic encapsulation takes 80 bytes: the first 32 bytes are the
//! ML-KEM-1024 message and the last 48 bytes seed the P-384 scalar.
//!
//! # `MLKEM1024-X448`
//!
//! [`MlKem1024X448SecretKey`] applies the same CG construction with X448 as
//! the nominal group and the label `MLKEM1024-X448`. **No IETF document
//! specifies this composite KEM.** The TLS group
//! `MLKEM1024X448` in `draft-preussmattsson-tls-mlkem1024-x448-01` instead
//! concatenates the raw ML-KEM and X448 shared secrets and relies on the TLS
//! key schedule; that construction is implemented in `crypto_rustls`, not
//! here. This type is an stdx extension and only interoperates with
//! implementations that adopt the same combiner and label.
//!
//! | Value | Encoding | Size |
//! | --- | --- | --- |
//! | Decapsulation key | 32-byte seed | 32 B |
//! | Encapsulation key | ML-KEM-1024 `ek` ‖ X448 public key | 1624 B |
//! | Ciphertext | ML-KEM-1024 `ct` ‖ X448 ephemeral public key | 1624 B |
//! | Shared secret | `SHA3-256` output | 32 B |
//!
//! Deterministic encapsulation takes 88 bytes: the first 32 bytes are the
//! ML-KEM-1024 message and the last 56 bytes seed the ephemeral X448 scalar.
//!
//! # Key generation
//!
//! The 32-byte seed is expanded with SHAKE256 into the ML-KEM-1024 seed and
//! the traditional scalar seed. `MLKEM1024-P384` expands to 112 bytes
//! (64 + 48); `MLKEM1024-X448` expands to 120 bytes (64 + 56).
//!
//! P-384 uses the draft's `RandomScalar` rejection sampling: if the 48-byte
//! candidate is zero or at least the group order, key generation or
//! encapsulation returns an error. The probability is below `2^-192`.
//!
//! # Security
//!
//! A hybrid key must not be reused with ML-KEM-1024, P-384, X448, or another
//! hybrid KEM, and component keys must not be used standalone.
//!
//! [draft-irtf-cfrg-hybrid-kems-12]: https://datatracker.ietf.org/doc/draft-irtf-cfrg-hybrid-kems/
//! [draft-irtf-cfrg-concrete-hybrid-kems-04]: https://datatracker.ietf.org/doc/draft-irtf-cfrg-concrete-hybrid-kems/

use constant_time_eq::constant_time_eq;
#[cfg(feature = "zeroize")]
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::{
    mlkem::SHARED_SECRET_SIZE,
    mlkem1024::{CIPHERTEXT_SIZE_1024, PUBLIC_KEY_SIZE_1024, PublicKey1024, SecretKey1024},
    wipe,
};
use crate::{
    Hasher, RandomError,
    curve448::x448,
    p384,
    sha3::{Sha3_256, Shake256},
};

////////////////////////////////////////////////////////////////////////////////////////////////////
// MLKEM1024-P384
////////////////////////////////////////////////////////////////////////////////////////////////////

/// Size in bytes of a `MLKEM1024-P384` seed and decapsulation key.
pub const MLKEM_1024_P384_SEED_SIZE: usize = 32;

/// Size in bytes of an encoded `MLKEM1024-P384` decapsulation key.
pub const MLKEM_1024_P384_SECRET_KEY_SIZE: usize = MLKEM_1024_P384_SEED_SIZE;

/// Size in bytes of an encoded `MLKEM1024-P384` encapsulation key.
pub const MLKEM_1024_P384_PUBLIC_KEY_SIZE: usize = PUBLIC_KEY_SIZE_1024 + p384::PUBLIC_KEY_UNCOMPRESSED_SIZE;

/// Size in bytes of a `MLKEM1024-P384` ciphertext.
pub const MLKEM_1024_P384_CIPHERTEXT_SIZE: usize = CIPHERTEXT_SIZE_1024 + p384::PUBLIC_KEY_UNCOMPRESSED_SIZE;

/// Size in bytes of a `MLKEM1024-P384` shared secret.
pub const MLKEM_1024_P384_SHARED_SECRET_SIZE: usize = SHARED_SECRET_SIZE;

/// Size in bytes of the randomness consumed by deterministic encapsulation.
///
/// The first 32 bytes are the ML-KEM-1024 message; the last 48 bytes are the
/// P-384 `RandomScalar` seed.
pub const MLKEM_1024_P384_ENCAPS_RANDOMNESS_SIZE: usize = 32 + p384::SECRET_KEY_SIZE;

/// ASCII label bound into the CG combiner.
pub const MLKEM_1024_P384_LABEL: &[u8] = b"MLKEM1024-P384";

/// Size in bytes of the SHAKE256 output used to expand a seed.
const P384_EXPANDED_SEED_SIZE: usize = 64 + p384::SECRET_KEY_SIZE;

/// Error type for `MLKEM1024-P384` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlKem1024P384Error {
    /// The decapsulation key encoding has the wrong length, or the internal
    /// ML-KEM-1024 decapsulation-key check failed.
    InvalidSecretKey,
    /// The encapsulation key is malformed: the ML-KEM-1024 modulus check
    /// failed, or the P-384 component is not a valid public key.
    InvalidPublicKey,
    /// The P-384 ciphertext component is not a valid public key.
    InvalidCiphertext,
    /// The P-384 scalar derived from the seed was zero or at least the group
    /// order. This has probability below `2^-192` for a random seed.
    InvalidRandomness,
    /// No random number generator is available or it failed.
    Random(RandomError),
}

impl core::fmt::Display for MlKem1024P384Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MlKem1024P384Error::InvalidSecretKey => write!(f, "secret key is not valid"),
            MlKem1024P384Error::InvalidPublicKey => write!(f, "public key is not valid"),
            MlKem1024P384Error::InvalidCiphertext => write!(f, "ciphertext is not valid"),
            MlKem1024P384Error::InvalidRandomness => write!(f, "randomness is not valid"),
            MlKem1024P384Error::Random(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for MlKem1024P384Error {}

impl From<RandomError> for MlKem1024P384Error {
    fn from(err: RandomError) -> Self {
        MlKem1024P384Error::Random(err)
    }
}

/// `MLKEM1024-P384` decapsulation (secret) key.
///
/// The interoperable encoding is a 32-byte seed. The ML-KEM-1024 and P-384
/// component keys are derived from it with SHAKE256 and cached in this value.
///
/// # Example
///
/// ```
/// use crypto::mlkem::MlKem1024P384SecretKey;
///
/// let (secret_key, public_key) = MlKem1024P384SecretKey::generate().unwrap();
/// let (shared_secret, ciphertext) = public_key.encapsulate().unwrap();
/// let decapsulated = secret_key.decapsulate(&ciphertext).unwrap();
/// assert_eq!(shared_secret, decapsulated);
/// ```
#[derive(Clone)]
#[cfg_attr(feature = "zeroize", derive(Zeroize, ZeroizeOnDrop))]
pub struct MlKem1024P384SecretKey {
    seed: [u8; MLKEM_1024_P384_SEED_SIZE],
    mlkem_secret_key: SecretKey1024,
    p384_secret_key: p384::SecretKey,
    p384_public_key_bytes: [u8; p384::PUBLIC_KEY_UNCOMPRESSED_SIZE],
}

impl PartialEq for MlKem1024P384SecretKey {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(&self.seed, &other.seed)
    }
}

impl Eq for MlKem1024P384SecretKey {}

impl MlKem1024P384SecretKey {
    /// Creates a decapsulation key from its 32-byte seed.
    ///
    /// The seed is expanded deterministically. Every 32-byte value is a valid
    /// encoding except for the cryptographically negligible fraction for
    /// which the derived P-384 scalar is rejected. Use
    /// [`MlKem1024P384SecretKey::generate`] for a fresh random key.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024P384Error::InvalidRandomness`] when the derived
    /// P-384 scalar is zero or at least the group order.
    pub fn from_bytes(bytes: &[u8; MLKEM_1024_P384_SECRET_KEY_SIZE]) -> Result<Self, MlKem1024P384Error> {
        Ok(Self::expand(bytes)?.0)
    }

    /// Returns the 32-byte seed that encodes this decapsulation key.
    pub fn to_bytes(&self) -> [u8; MLKEM_1024_P384_SECRET_KEY_SIZE] {
        self.seed
    }

    /// Generates a fresh random keypair.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024P384Error::Random`] when the operating system's
    /// random number generator is unavailable or fails, and
    /// [`MlKem1024P384Error::InvalidRandomness`] with negligible probability
    /// when the derived P-384 scalar is invalid.
    #[cfg(feature = "random")]
    pub fn generate() -> Result<(Self, MlKem1024P384PublicKey), MlKem1024P384Error> {
        let seed: [u8; MLKEM_1024_P384_SEED_SIZE] = crate::random::bytes()?;
        Self::generate_derand(&seed)
    }

    /// Generates a keypair deterministically from a 32-byte seed.
    ///
    /// This is intended for test vectors and protocols that need reproducible
    /// key generation. The same seed always produces the same keypair; it must
    /// not be reused for a real key.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024P384Error::InvalidRandomness`] when the derived
    /// P-384 scalar is zero or at least the group order.
    pub fn generate_derand(
        seed: &[u8; MLKEM_1024_P384_SEED_SIZE],
    ) -> Result<(Self, MlKem1024P384PublicKey), MlKem1024P384Error> {
        Self::expand(seed)
    }

    /// Returns the encapsulation key corresponding to this decapsulation key.
    pub fn public_key(&self) -> MlKem1024P384PublicKey {
        MlKem1024P384PublicKey {
            mlkem_public_key: self.mlkem_secret_key.public_key(),
            p384_public_key: p384::PublicKey::from_bytes(&self.p384_public_key_bytes)
                .expect("the cached P-384 public key is valid"),
        }
    }

    /// Decapsulates `ciphertext`, recovering the shared secret encapsulated in
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024P384Error::InvalidCiphertext`] when the P-384
    /// ciphertext component is not a valid public key. Returns
    /// [`MlKem1024P384Error::InvalidSecretKey`] only if the internally expanded
    /// ML-KEM-1024 key fails its consistency check; this cannot happen for a
    /// key produced by this module.
    pub fn decapsulate(
        &self,
        ciphertext: &[u8; MLKEM_1024_P384_CIPHERTEXT_SIZE],
    ) -> Result<[u8; MLKEM_1024_P384_SHARED_SECRET_SIZE], MlKem1024P384Error> {
        let (ct_pq, ct_t) = ciphertext.split_at(CIPHERTEXT_SIZE_1024);
        let ct_pq: &[u8; CIPHERTEXT_SIZE_1024] = ct_pq.try_into().expect("split length is fixed");
        let ct_t: &[u8; p384::PUBLIC_KEY_UNCOMPRESSED_SIZE] = ct_t.try_into().expect("split length is fixed");

        let mut ss_pq = self
            .mlkem_secret_key
            .decapsulate(ct_pq)
            .map_err(|_| MlKem1024P384Error::InvalidSecretKey)?;

        let ct_t_key = p384::PublicKey::from_bytes(ct_t).map_err(|_| MlKem1024P384Error::InvalidCiphertext)?;
        let mut ss_t = self
            .p384_secret_key
            .ecdh(&ct_t_key)
            .map_err(|_| MlKem1024P384Error::InvalidCiphertext)?;

        let ss = combiner_p384(&ss_pq, &ss_t, ct_t, &self.p384_public_key_bytes);
        wipe(&mut ss_pq);
        wipe(&mut ss_t);
        Ok(ss)
    }

    fn expand(seed: &[u8; MLKEM_1024_P384_SEED_SIZE]) -> Result<(Self, MlKem1024P384PublicKey), MlKem1024P384Error> {
        let mut expanded = [0u8; P384_EXPANDED_SEED_SIZE];
        Shake256::hash(seed, &mut expanded);

        let mlkem_coins: &[u8; 64] = expanded[..64].try_into().expect("split length is fixed");
        let (mlkem_secret_key, mlkem_public_key) = SecretKey1024::generate_derand(mlkem_coins);

        let p384_secret_key = p384::SecretKey::from_bytes(
            expanded[64..P384_EXPANDED_SEED_SIZE]
                .try_into()
                .expect("split length is fixed"),
        )
        .map_err(|_| MlKem1024P384Error::InvalidRandomness)?;
        let p384_public_key = p384_secret_key.public_key();
        let p384_public_key_bytes = p384_public_key.to_bytes();

        wipe(&mut expanded);

        let secret_key = MlKem1024P384SecretKey {
            seed: *seed,
            mlkem_secret_key,
            p384_secret_key,
            p384_public_key_bytes,
        };
        let public_key = MlKem1024P384PublicKey {
            mlkem_public_key,
            p384_public_key,
        };
        Ok((secret_key, public_key))
    }
}

impl TryFrom<&[u8]> for MlKem1024P384SecretKey {
    type Error = MlKem1024P384Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Self::from_bytes(bytes.try_into().map_err(|_| MlKem1024P384Error::InvalidSecretKey)?)
    }
}

/// `MLKEM1024-P384` encapsulation (public) key.
///
/// See [`MlKem1024P384SecretKey`] for a usage example.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlKem1024P384PublicKey {
    mlkem_public_key: PublicKey1024,
    p384_public_key: p384::PublicKey,
}

impl MlKem1024P384PublicKey {
    /// Parses an encapsulation key from its 1665-byte encoding
    /// (ML-KEM-1024 encapsulation key followed by the uncompressed P-384
    /// public key).
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024P384Error::InvalidPublicKey`] when the ML-KEM-1024
    /// part fails the FIPS 203 modulus check or the P-384 part is not a valid
    /// uncompressed public key.
    pub fn from_bytes(bytes: &[u8; MLKEM_1024_P384_PUBLIC_KEY_SIZE]) -> Result<Self, MlKem1024P384Error> {
        let (mlkem_bytes, p384_bytes) = bytes.split_at(PUBLIC_KEY_SIZE_1024);
        let mlkem_public_key = PublicKey1024::from_bytes(mlkem_bytes.try_into().expect("split length is fixed"))
            .map_err(|_| MlKem1024P384Error::InvalidPublicKey)?;

        let p384_bytes: &[u8; p384::PUBLIC_KEY_UNCOMPRESSED_SIZE] =
            p384_bytes.try_into().expect("split length is fixed");
        if p384_bytes[0] != 0x04 {
            return Err(MlKem1024P384Error::InvalidPublicKey);
        }
        let p384_public_key =
            p384::PublicKey::from_bytes(p384_bytes).map_err(|_| MlKem1024P384Error::InvalidPublicKey)?;

        Ok(Self {
            mlkem_public_key,
            p384_public_key,
        })
    }

    /// Returns the 1665-byte encoding of this encapsulation key.
    pub fn to_bytes(&self) -> [u8; MLKEM_1024_P384_PUBLIC_KEY_SIZE] {
        let mut bytes = [0u8; MLKEM_1024_P384_PUBLIC_KEY_SIZE];
        bytes[..PUBLIC_KEY_SIZE_1024].copy_from_slice(&self.mlkem_public_key.to_bytes());
        bytes[PUBLIC_KEY_SIZE_1024..].copy_from_slice(&self.p384_public_key.to_bytes());
        bytes
    }

    /// Encapsulates a fresh random shared secret against this public key.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024P384Error::Random`] when the operating system's
    /// random number generator is unavailable or fails, and
    /// [`MlKem1024P384Error::InvalidRandomness`] with negligible probability.
    #[cfg(feature = "random")]
    pub fn encapsulate(
        &self,
    ) -> Result<([u8; MLKEM_1024_P384_SHARED_SECRET_SIZE], [u8; MLKEM_1024_P384_CIPHERTEXT_SIZE]), MlKem1024P384Error>
    {
        let randomness: [u8; MLKEM_1024_P384_ENCAPS_RANDOMNESS_SIZE] = crate::random::bytes()?;
        self.encapsulate_derand(&randomness)
    }

    /// Encapsulates a shared secret using the given 80-byte randomness.
    ///
    /// The first 32 bytes are the ML-KEM-1024 message and the last 48 bytes
    /// seed the ephemeral P-384 scalar. The same randomness must not be reused
    /// across encapsulations.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024P384Error::InvalidRandomness`] when the ephemeral
    /// P-384 scalar is invalid, and
    /// [`MlKem1024P384Error::InvalidPublicKey`] if the ephemeral P-384 scalar
    /// produces an all-zero shared secret (cryptographically negligible).
    pub fn encapsulate_derand(
        &self,
        randomness: &[u8; MLKEM_1024_P384_ENCAPS_RANDOMNESS_SIZE],
    ) -> Result<([u8; MLKEM_1024_P384_SHARED_SECRET_SIZE], [u8; MLKEM_1024_P384_CIPHERTEXT_SIZE]), MlKem1024P384Error>
    {
        let (mlkem_coins, p384_seed) = randomness.split_at(32);
        let (mut ss_pq, ct_pq) = self
            .mlkem_public_key
            .encapsulate_derand(mlkem_coins.try_into().expect("split length is fixed"));

        let ephemeral = p384::SecretKey::from_bytes(p384_seed.try_into().expect("split length is fixed"))
            .map_err(|_| MlKem1024P384Error::InvalidRandomness)?;
        let ct_t = ephemeral.public_key().to_bytes();
        let mut ss_t = ephemeral
            .ecdh(&self.p384_public_key)
            .map_err(|_| MlKem1024P384Error::InvalidPublicKey)?;

        let ss = combiner_p384(&ss_pq, &ss_t, &ct_t, &self.p384_public_key.to_bytes());
        wipe(&mut ss_pq);
        wipe(&mut ss_t);

        let mut ciphertext = [0u8; MLKEM_1024_P384_CIPHERTEXT_SIZE];
        ciphertext[..CIPHERTEXT_SIZE_1024].copy_from_slice(&ct_pq);
        ciphertext[CIPHERTEXT_SIZE_1024..].copy_from_slice(&ct_t);
        Ok((ss, ciphertext))
    }
}

impl TryFrom<&[u8]> for MlKem1024P384PublicKey {
    type Error = MlKem1024P384Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Self::from_bytes(bytes.try_into().map_err(|_| MlKem1024P384Error::InvalidPublicKey)?)
    }
}

/// The CG `C2PRICombiner` with SHA3-256 as the KDF.
#[inline]
fn combiner_p384(
    ss_pq: &[u8; SHARED_SECRET_SIZE],
    ss_t: &[u8; p384::ECDH_SHARED_SECRET_SIZE],
    ct_t: &[u8; p384::PUBLIC_KEY_UNCOMPRESSED_SIZE],
    ek_t: &[u8; p384::PUBLIC_KEY_UNCOMPRESSED_SIZE],
) -> [u8; SHARED_SECRET_SIZE] {
    let mut hasher = Sha3_256::new();
    hasher.update(ss_pq);
    hasher.update(ss_t);
    hasher.update(ct_t);
    hasher.update(ek_t);
    hasher.update(MLKEM_1024_P384_LABEL);
    hasher.sum().as_ref().try_into().expect("SHA3-256 output is 32 bytes")
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// MLKEM1024-X448
////////////////////////////////////////////////////////////////////////////////////////////////////

/// Size in bytes of a `MLKEM1024-X448` seed and decapsulation key.
pub const MLKEM_1024_X448_SEED_SIZE: usize = 32;

/// Size in bytes of an encoded `MLKEM1024-X448` decapsulation key.
pub const MLKEM_1024_X448_SECRET_KEY_SIZE: usize = MLKEM_1024_X448_SEED_SIZE;

/// Size in bytes of an encoded `MLKEM1024-X448` encapsulation key.
pub const MLKEM_1024_X448_PUBLIC_KEY_SIZE: usize = PUBLIC_KEY_SIZE_1024 + x448::KEY_SIZE;

/// Size in bytes of a `MLKEM1024-X448` ciphertext.
pub const MLKEM_1024_X448_CIPHERTEXT_SIZE: usize = CIPHERTEXT_SIZE_1024 + x448::KEY_SIZE;

/// Size in bytes of a `MLKEM1024-X448` shared secret.
pub const MLKEM_1024_X448_SHARED_SECRET_SIZE: usize = SHARED_SECRET_SIZE;

/// Size in bytes of the randomness consumed by deterministic encapsulation.
///
/// The first 32 bytes are the ML-KEM-1024 message; the last 56 bytes seed the
/// ephemeral X448 scalar.
pub const MLKEM_1024_X448_ENCAPS_RANDOMNESS_SIZE: usize = 32 + x448::KEY_SIZE;

/// ASCII label bound into the CG combiner.
pub const MLKEM_1024_X448_LABEL: &[u8] = b"MLKEM1024-X448";

/// Size in bytes of the SHAKE256 output used to expand a seed.
const X448_EXPANDED_SEED_SIZE: usize = 64 + x448::KEY_SIZE;

/// Error type for `MLKEM1024-X448` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlKem1024X448Error {
    /// The decapsulation key encoding has the wrong length, or the internal
    /// ML-KEM-1024 decapsulation-key check failed.
    InvalidSecretKey,
    /// The encapsulation key is malformed: the ML-KEM-1024 modulus check
    /// failed, or the X448 component is a low-order point.
    InvalidPublicKey,
    /// The X448 ciphertext component is a low-order point, so the shared
    /// secret would be all zeros.
    InvalidCiphertext,
    /// No random number generator is available or it failed.
    Random(RandomError),
}

impl core::fmt::Display for MlKem1024X448Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MlKem1024X448Error::InvalidSecretKey => write!(f, "secret key is not valid"),
            MlKem1024X448Error::InvalidPublicKey => write!(f, "public key is not valid"),
            MlKem1024X448Error::InvalidCiphertext => write!(f, "ciphertext is not valid"),
            MlKem1024X448Error::Random(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for MlKem1024X448Error {}

impl From<RandomError> for MlKem1024X448Error {
    fn from(err: RandomError) -> Self {
        MlKem1024X448Error::Random(err)
    }
}

/// `MLKEM1024-X448` decapsulation (secret) key.
///
/// The interoperable encoding is a 32-byte seed. The ML-KEM-1024 and X448
/// component keys are derived from it with SHAKE256 and cached in this value.
///
/// This KEM is an stdx extension; see the module documentation. It is not the
/// TLS `MLKEM1024X448` group.
///
/// # Example
///
/// ```
/// use crypto::mlkem::MlKem1024X448SecretKey;
///
/// let (secret_key, public_key) = MlKem1024X448SecretKey::generate().unwrap();
/// let (shared_secret, ciphertext) = public_key.encapsulate().unwrap();
/// let decapsulated = secret_key.decapsulate(&ciphertext).unwrap();
/// assert_eq!(shared_secret, decapsulated);
/// ```
#[derive(Clone)]
#[cfg_attr(feature = "zeroize", derive(Zeroize, ZeroizeOnDrop))]
pub struct MlKem1024X448SecretKey {
    seed: [u8; MLKEM_1024_X448_SEED_SIZE],
    mlkem_secret_key: SecretKey1024,
    x448_secret_key: x448::SecretKey,
    x448_public_key_bytes: [u8; x448::KEY_SIZE],
}

impl PartialEq for MlKem1024X448SecretKey {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(&self.seed, &other.seed)
    }
}

impl Eq for MlKem1024X448SecretKey {}

impl MlKem1024X448SecretKey {
    /// Creates a decapsulation key from its 32-byte seed.
    ///
    /// The seed is expanded deterministically; every 32-byte value is a valid
    /// encoding.
    pub fn from_bytes(bytes: &[u8; MLKEM_1024_X448_SECRET_KEY_SIZE]) -> Self {
        Self::expand(bytes).0
    }

    /// Returns the 32-byte seed that encodes this decapsulation key.
    pub fn to_bytes(&self) -> [u8; MLKEM_1024_X448_SECRET_KEY_SIZE] {
        self.seed
    }

    /// Generates a fresh random keypair.
    ///
    /// Returns [`MlKem1024X448Error::Random`] when the operating system's
    /// random number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn generate() -> Result<(Self, MlKem1024X448PublicKey), MlKem1024X448Error> {
        let seed: [u8; MLKEM_1024_X448_SEED_SIZE] = crate::random::bytes()?;
        Ok(Self::generate_derand(&seed))
    }

    /// Generates a keypair deterministically from a 32-byte seed.
    ///
    /// This is intended for test vectors and protocols that need reproducible
    /// key generation. The same seed always produces the same keypair; it must
    /// not be reused for a real key.
    pub fn generate_derand(seed: &[u8; MLKEM_1024_X448_SEED_SIZE]) -> (Self, MlKem1024X448PublicKey) {
        Self::expand(seed)
    }

    /// Returns the encapsulation key corresponding to this decapsulation key.
    pub fn public_key(&self) -> MlKem1024X448PublicKey {
        MlKem1024X448PublicKey {
            mlkem_public_key: self.mlkem_secret_key.public_key(),
            x448_public_key: x448::PublicKey::from_bytes(&self.x448_public_key_bytes),
        }
    }

    /// Decapsulates `ciphertext`, recovering the shared secret encapsulated in
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024X448Error::InvalidCiphertext`] when the X448
    /// ciphertext component is a low-order point (its shared secret would be
    /// all zeros). Returns [`MlKem1024X448Error::InvalidSecretKey`] only if the
    /// internally expanded ML-KEM-1024 key fails its consistency check; this
    /// cannot happen for a key produced by this module.
    pub fn decapsulate(
        &self,
        ciphertext: &[u8; MLKEM_1024_X448_CIPHERTEXT_SIZE],
    ) -> Result<[u8; MLKEM_1024_X448_SHARED_SECRET_SIZE], MlKem1024X448Error> {
        let (ct_pq, ct_t) = ciphertext.split_at(CIPHERTEXT_SIZE_1024);
        let ct_pq: &[u8; CIPHERTEXT_SIZE_1024] = ct_pq.try_into().expect("split length is fixed");
        let ct_t: &[u8; x448::KEY_SIZE] = ct_t.try_into().expect("split length is fixed");

        let mut ss_pq = self
            .mlkem_secret_key
            .decapsulate(ct_pq)
            .map_err(|_| MlKem1024X448Error::InvalidSecretKey)?;

        let ct_t_key = x448::PublicKey::from_bytes(ct_t);
        let mut ss_t = self
            .x448_secret_key
            .ecdh(&ct_t_key)
            .map_err(|_| MlKem1024X448Error::InvalidCiphertext)?;

        let ss = combiner_x448(&ss_pq, &ss_t, ct_t, &self.x448_public_key_bytes);
        wipe(&mut ss_pq);
        wipe(&mut ss_t);
        Ok(ss)
    }

    fn expand(seed: &[u8; MLKEM_1024_X448_SEED_SIZE]) -> (Self, MlKem1024X448PublicKey) {
        let mut expanded = [0u8; X448_EXPANDED_SEED_SIZE];
        Shake256::hash(seed, &mut expanded);

        let mlkem_coins: &[u8; 64] = expanded[..64].try_into().expect("split length is fixed");
        let (mlkem_secret_key, mlkem_public_key) = SecretKey1024::generate_derand(mlkem_coins);

        let x448_secret_key = x448::SecretKey::from_bytes(
            expanded[64..X448_EXPANDED_SEED_SIZE]
                .try_into()
                .expect("split length is fixed"),
        );
        let x448_public_key_bytes = x448_secret_key.public_key().to_bytes();

        wipe(&mut expanded);

        let secret_key = MlKem1024X448SecretKey {
            seed: *seed,
            mlkem_secret_key,
            x448_secret_key,
            x448_public_key_bytes,
        };
        let public_key = MlKem1024X448PublicKey {
            mlkem_public_key,
            x448_public_key: x448::PublicKey::from_bytes(&x448_public_key_bytes),
        };
        (secret_key, public_key)
    }
}

impl From<&[u8; MLKEM_1024_X448_SECRET_KEY_SIZE]> for MlKem1024X448SecretKey {
    fn from(bytes: &[u8; MLKEM_1024_X448_SECRET_KEY_SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for MlKem1024X448SecretKey {
    type Error = MlKem1024X448Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self::from_bytes(
            bytes.try_into().map_err(|_| MlKem1024X448Error::InvalidSecretKey)?,
        ))
    }
}

/// `MLKEM1024-X448` encapsulation (public) key.
///
/// See [`MlKem1024X448SecretKey`] for a usage example.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MlKem1024X448PublicKey {
    mlkem_public_key: PublicKey1024,
    x448_public_key: x448::PublicKey,
}

impl MlKem1024X448PublicKey {
    /// Parses an encapsulation key from its 1624-byte encoding
    /// (ML-KEM-1024 encapsulation key followed by the X448 public key).
    ///
    /// Non-canonical X448 encodings are reduced modulo the field prime, as
    /// required by RFC 7748. Low-order X448 points are rejected because they
    /// would make the X448 shared secret all zeros.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024X448Error::InvalidPublicKey`] when the ML-KEM-1024
    /// part fails the FIPS 203 modulus check or the X448 part is a low-order
    /// point.
    pub fn from_bytes(bytes: &[u8; MLKEM_1024_X448_PUBLIC_KEY_SIZE]) -> Result<Self, MlKem1024X448Error> {
        let (mlkem_bytes, x448_bytes) = bytes.split_at(PUBLIC_KEY_SIZE_1024);
        let mlkem_public_key = PublicKey1024::from_bytes(mlkem_bytes.try_into().expect("split length is fixed"))
            .map_err(|_| MlKem1024X448Error::InvalidPublicKey)?;

        let x448_public_key = x448::PublicKey::from_bytes(x448_bytes.try_into().expect("split length is fixed"));
        if x448_public_key.is_low_order() {
            return Err(MlKem1024X448Error::InvalidPublicKey);
        }

        Ok(Self {
            mlkem_public_key,
            x448_public_key,
        })
    }

    /// Returns the 1624-byte encoding of this encapsulation key.
    pub fn to_bytes(&self) -> [u8; MLKEM_1024_X448_PUBLIC_KEY_SIZE] {
        let mut bytes = [0u8; MLKEM_1024_X448_PUBLIC_KEY_SIZE];
        bytes[..PUBLIC_KEY_SIZE_1024].copy_from_slice(&self.mlkem_public_key.to_bytes());
        bytes[PUBLIC_KEY_SIZE_1024..].copy_from_slice(&self.x448_public_key.to_bytes());
        bytes
    }

    /// Encapsulates a fresh random shared secret against this public key.
    ///
    /// Returns [`MlKem1024X448Error::Random`] when the operating system's
    /// random number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn encapsulate(
        &self,
    ) -> Result<([u8; MLKEM_1024_X448_SHARED_SECRET_SIZE], [u8; MLKEM_1024_X448_CIPHERTEXT_SIZE]), MlKem1024X448Error>
    {
        let randomness: [u8; MLKEM_1024_X448_ENCAPS_RANDOMNESS_SIZE] = crate::random::bytes()?;
        self.encapsulate_derand(&randomness)
    }

    /// Encapsulates a shared secret using the given 88-byte randomness.
    ///
    /// The first 32 bytes are the ML-KEM-1024 message and the last 56 bytes
    /// seed the ephemeral X448 scalar. The same randomness must not be reused
    /// across encapsulations.
    ///
    /// # Errors
    ///
    /// Returns [`MlKem1024X448Error::InvalidPublicKey`] if the (already
    /// validated) X448 key produces an all-zero shared secret. This requires
    /// either a malformed key or an ephemeral scalar congruent to zero, and is
    /// cryptographically negligible.
    pub fn encapsulate_derand(
        &self,
        randomness: &[u8; MLKEM_1024_X448_ENCAPS_RANDOMNESS_SIZE],
    ) -> Result<([u8; MLKEM_1024_X448_SHARED_SECRET_SIZE], [u8; MLKEM_1024_X448_CIPHERTEXT_SIZE]), MlKem1024X448Error>
    {
        let (mlkem_coins, x448_seed) = randomness.split_at(32);
        let (mut ss_pq, ct_pq) = self
            .mlkem_public_key
            .encapsulate_derand(mlkem_coins.try_into().expect("split length is fixed"));

        let ephemeral = x448::SecretKey::from_bytes(x448_seed.try_into().expect("split length is fixed"));
        let ct_t = ephemeral.public_key().to_bytes();
        let mut ss_t = ephemeral
            .ecdh(&self.x448_public_key)
            .map_err(|_| MlKem1024X448Error::InvalidPublicKey)?;

        let ss = combiner_x448(&ss_pq, &ss_t, &ct_t, &self.x448_public_key.to_bytes());
        wipe(&mut ss_pq);
        wipe(&mut ss_t);

        let mut ciphertext = [0u8; MLKEM_1024_X448_CIPHERTEXT_SIZE];
        ciphertext[..CIPHERTEXT_SIZE_1024].copy_from_slice(&ct_pq);
        ciphertext[CIPHERTEXT_SIZE_1024..].copy_from_slice(&ct_t);
        Ok((ss, ciphertext))
    }
}

impl TryFrom<&[u8]> for MlKem1024X448PublicKey {
    type Error = MlKem1024X448Error;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Self::from_bytes(bytes.try_into().map_err(|_| MlKem1024X448Error::InvalidPublicKey)?)
    }
}

/// The CG `C2PRICombiner` with SHA3-256 as the KDF.
#[inline]
fn combiner_x448(
    ss_pq: &[u8; SHARED_SECRET_SIZE],
    ss_t: &[u8; x448::SHARED_SECRET_SIZE],
    ct_t: &[u8; x448::KEY_SIZE],
    ek_t: &[u8; x448::KEY_SIZE],
) -> [u8; SHARED_SECRET_SIZE] {
    let mut hasher = Sha3_256::new();
    hasher.update(ss_pq);
    hasher.update(ss_t);
    hasher.update(ct_t);
    hasher.update(ek_t);
    hasher.update(MLKEM_1024_X448_LABEL);
    hasher.sum().as_ref().try_into().expect("SHA3-256 output is 32 bytes")
}

#[cfg(test)]
#[path = "mlkem_composite_tests.rs"]
mod tests;
