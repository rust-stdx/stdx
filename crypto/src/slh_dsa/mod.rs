//! SLH-DSA post-quantum signatures standardized in FIPS 205.
//!
//! This module implements the twelve stateless hash-based signature parameter
//! sets defined by FIPS 205, using either SHA-2 or SHAKE256 and targeting NIST
//! security categories 1, 3 and 5. The `s` variants produce smaller signatures
//! and are slower to sign; the `f` variants sign and verify faster but produce
//! larger signatures.
//!
//! | Parameter set | Security | Public key | Secret key | Signature |
//! | --- | --- | --- | --- | --- |
//! | SLH-DSA-SHA2-128s | 1 | 32 B | 64 B | 7,856 B |
//! | SLH-DSA-SHA2-128f | 1 | 32 B | 64 B | 17,088 B |
//! | SLH-DSA-SHA2-192s | 3 | 48 B | 96 B | 16,224 B |
//! | SLH-DSA-SHA2-192f | 3 | 48 B | 96 B | 35,664 B |
//! | SLH-DSA-SHA2-256s | 5 | 64 B | 128 B | 29,792 B |
//! | SLH-DSA-SHA2-256f | 5 | 64 B | 128 B | 49,856 B |
//! | SLH-DSA-SHAKE-128s | 1 | 32 B | 64 B | 7,856 B |
//! | SLH-DSA-SHAKE-128f | 1 | 32 B | 64 B | 17,088 B |
//! | SLH-DSA-SHAKE-192s | 3 | 48 B | 96 B | 16,224 B |
//! | SLH-DSA-SHAKE-192f | 3 | 48 B | 96 B | 35,664 B |
//! | SLH-DSA-SHAKE-256s | 5 | 64 B | 128 B | 29,792 B |
//! | SLH-DSA-SHAKE-256f | 5 | 64 B | 128 B | 49,856 B |
//!
//! # Signing and verification
//!
//! Build a secret key from its three FIPS 205 seeds with `new`, or generate a
//! fresh key with `generate`. Signing is stateless: `sign` produces a hedged
//! signature using a fresh randomizer, and `sign_into` writes one into
//! caller-owned storage.
//!
//! ```
//! # use crypto::slh_dsa::SlhDsaSha2_128sSecretKey;
//! let seed = [0u8; 48];
//! let key = SlhDsaSha2_128sSecretKey::new(&seed);
//! let signature = key.sign(b"message", b"context").unwrap();
//! assert!(key.public_key().verify(b"message", &signature, b"context").is_ok());
//! ```
//!
//! Verification accepts an exactly sized signature array with `verify`. For
//! untrusted input, `verify_slice` checks the signature length before reading
//! any byte and returns [`SlhDsaError::InvalidSignatureLength`] on a mismatch.
//!
//! # Hedged and deterministic signing
//!
//! `sign` and `sign_into` implement the hedged FIPS 205 variant and should be
//! used in production. `sign_with_rand_into` is a low-level API for callers
//! that supply their own `opt_rand`, such as platforms without an
//! operating-system RNG or custom RNG integrations. Passing `PK.seed` as the
//! randomizer selects the FIPS 205 deterministic variant.
//!
//! Deterministic signing is standardized and is useful for reproducing ACVP
//! and known-answer test vectors, but it removes the hedging against fault and
//! side-channel attacks. FIPS 205 recommends the hedged variant where
//! side-channel attacks are a concern and recommends not reusing one key for
//! both variants. See [`SlhDsaSha2_128sSecretKey::sign_with_rand_into`] for the
//! warning attached to the low-level method.
//!
//! # Keys
//!
//! A FIPS 205 secret key is `SK.seed || SK.prf || PK.seed || PK.root`, or four
//! `n`-byte values. A public key is `PK.seed || PK.root`, or two `n`-byte
//! values. `SecretKey::new` accepts the three seeds (`SK.seed || SK.prf ||
//! PK.seed`) concatenated and runs key generation; `SecretKey::from_seeds`
//! accepts them separately. `SecretKey::from_bytes` accepts the full encoded
//! secret key without re-running key generation.
//!
//! `from_bytes` only checks the length. It does not recompute `PK.root` or
//! check that it matches the seeds. A corrupted secret key is a caller error
//! and produces signatures that do not verify. Public keys have no structural
//! invalid encoding; every `2n`-byte string is a valid public key.
//!
//! # Security notes
//!
//! * `sign` and `sign_into` are hedged and should be preferred. Deterministic
//!   signing remains reachable through `sign_with_rand_into` with `PK.seed`,
//!   but a single fault during deterministic signing can leak enough
//!   information to enable forgeries. Fault attacks are outside the software
//!   threat model; high-assurance deployments should add redundancy or verify
//!   freshly produced signatures before releasing them.
//! * SLH-DSA has no secret-dependent branches or memory indices. Side-channel
//!   resistance still depends on the hash implementations and on physical
//!   protection against power/EM analysis, especially of `PRF`.
//! * This implementation has not undergone a third-party security audit.
//!
//! # Allocations and stack
//!
//! Key generation, signing and verification never allocate on the heap. The
//! largest transient object is the signature itself: up to 49,856 bytes for
//! the `256f` parameter sets. Internal scratch is bounded at a few kilobytes.
//! On small stacks, use `sign_into` or `sign_with_rand_into` to write into
//! caller-owned storage and avoid returning a large signature by value.
//!
//! # Pre-hash and ASN.1 support
//!
//! Only pure SLH-DSA (FIPS 205 Section 10) is implemented. HashSLH-DSA and the
//! PKCS#8/SPKI encodings of RFC 9909 are not implemented yet; the raw FIPS 205
//! key and signature formats are used throughout. The RFC 9909 algorithm
//! object identifiers are available through [`ParameterSet::oid`].

#![allow(non_camel_case_types)]

mod address;
mod fors;
mod hashes;
mod hashes_sha2;
mod hashes_shake;
mod hypertree;
mod ops;
mod params;
mod wots;
mod xmss;

pub(crate) use address::Address;
pub(crate) use hashes::MessageParts;
pub use params::*;

use crate::RandomError;

/// Maximum length in bytes of a SLH-DSA context string.
pub const CONTEXT_MAX_LEN: usize = 255;

/// Errors returned by the SLH-DSA API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlhDsaError {
    /// The context string is longer than 255 bytes.
    ContextTooLong,
    /// The signature does not verify.
    InvalidSignature,
    /// The signature length does not match the parameter set.
    InvalidSignatureLength,
    /// The public key length does not match the parameter set.
    InvalidPublicKey,
    /// The secret key length does not match the parameter set.
    InvalidSecretKey,
    /// The operating system's random number generator is unavailable or failed.
    Random(RandomError),
}

impl core::fmt::Display for SlhDsaError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SlhDsaError::ContextTooLong => write!(f, "context length exceeds 255 bytes"),
            SlhDsaError::InvalidSignature => write!(f, "signature is not valid"),
            SlhDsaError::InvalidSignatureLength => write!(f, "signature length is not valid"),
            SlhDsaError::InvalidPublicKey => write!(f, "public key length is not valid"),
            SlhDsaError::InvalidSecretKey => write!(f, "secret key length is not valid"),
            SlhDsaError::Random(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for SlhDsaError {}

impl From<RandomError> for SlhDsaError {
    fn from(err: RandomError) -> Self {
        SlhDsaError::Random(err)
    }
}

pub(crate) const MAX_N: usize = 32;
pub(crate) const MAX_M: usize = 49;
pub(crate) const MAX_WOTS_LEN: usize = 67;
pub(crate) const MAX_K: usize = 35;
pub(crate) const MAX_A: usize = 14;
pub(crate) const MAX_HP: usize = 9;
pub(crate) const MAX_D: usize = 22;

/// Best-effort zeroization of a secret intermediate buffer.
#[inline]
pub(crate) fn wipe(bytes: &mut [u8]) {
    #[cfg(feature = "zeroize")]
    {
        use zeroize::Zeroize;
        bytes.zeroize();
    }
    #[cfg(not(feature = "zeroize"))]
    {
        let _ = bytes;
    }
}

/// Object identifier content bytes for `id-slh-dsa-sha2-128s` (RFC 9909).
pub const OID_SLH_DSA_SHA2_128S: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x14];
/// Object identifier content bytes for `id-slh-dsa-sha2-128f` (RFC 9909).
pub const OID_SLH_DSA_SHA2_128F: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x15];
/// Object identifier content bytes for `id-slh-dsa-sha2-192s` (RFC 9909).
pub const OID_SLH_DSA_SHA2_192S: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x16];
/// Object identifier content bytes for `id-slh-dsa-sha2-192f` (RFC 9909).
pub const OID_SLH_DSA_SHA2_192F: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x17];
/// Object identifier content bytes for `id-slh-dsa-sha2-256s` (RFC 9909).
pub const OID_SLH_DSA_SHA2_256S: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x18];
/// Object identifier content bytes for `id-slh-dsa-sha2-256f` (RFC 9909).
pub const OID_SLH_DSA_SHA2_256F: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x19];
/// Object identifier content bytes for `id-slh-dsa-shake-128s` (RFC 9909).
pub const OID_SLH_DSA_SHAKE_128S: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x1a];
/// Object identifier content bytes for `id-slh-dsa-shake-128f` (RFC 9909).
pub const OID_SLH_DSA_SHAKE_128F: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x1b];
/// Object identifier content bytes for `id-slh-dsa-shake-192s` (RFC 9909).
pub const OID_SLH_DSA_SHAKE_192S: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x1c];
/// Object identifier content bytes for `id-slh-dsa-shake-192f` (RFC 9909).
pub const OID_SLH_DSA_SHAKE_192F: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x1d];
/// Object identifier content bytes for `id-slh-dsa-shake-256s` (RFC 9909).
pub const OID_SLH_DSA_SHAKE_256S: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x1e];
/// Object identifier content bytes for `id-slh-dsa-shake-256f` (RFC 9909).
pub const OID_SLH_DSA_SHAKE_256F: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x1f];

/// A FIPS 205 parameter set.
///
/// This is metadata only: signing and verification use the concrete key types
/// such as [`SlhDsaSha2_128sSecretKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(non_camel_case_types)]
pub enum ParameterSet {
    Sha2_128s,
    Sha2_128f,
    Sha2_192s,
    Sha2_192f,
    Sha2_256s,
    Sha2_256f,
    Shake_128s,
    Shake_128f,
    Shake_192s,
    Shake_192f,
    Shake_256s,
    Shake_256f,
}

impl ParameterSet {
    /// All twelve FIPS 205 parameter sets.
    pub const ALL: [Self; 12] = [
        Self::Sha2_128s,
        Self::Sha2_128f,
        Self::Sha2_192s,
        Self::Sha2_192f,
        Self::Sha2_256s,
        Self::Sha2_256f,
        Self::Shake_128s,
        Self::Shake_128f,
        Self::Shake_192s,
        Self::Shake_192f,
        Self::Shake_256s,
        Self::Shake_256f,
    ];

    /// The FIPS 205 name, for example `SLH-DSA-SHA2-128s`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sha2_128s => "SLH-DSA-SHA2-128s",
            Self::Sha2_128f => "SLH-DSA-SHA2-128f",
            Self::Sha2_192s => "SLH-DSA-SHA2-192s",
            Self::Sha2_192f => "SLH-DSA-SHA2-192f",
            Self::Sha2_256s => "SLH-DSA-SHA2-256s",
            Self::Sha2_256f => "SLH-DSA-SHA2-256f",
            Self::Shake_128s => "SLH-DSA-SHAKE-128s",
            Self::Shake_128f => "SLH-DSA-SHAKE-128f",
            Self::Shake_192s => "SLH-DSA-SHAKE-192s",
            Self::Shake_192f => "SLH-DSA-SHAKE-192f",
            Self::Shake_256s => "SLH-DSA-SHAKE-256s",
            Self::Shake_256f => "SLH-DSA-SHAKE-256f",
        }
    }

    /// The security parameter `n` in bytes (16, 24 or 32).
    pub const fn n(self) -> usize {
        match self {
            Self::Sha2_128s | Self::Sha2_128f | Self::Shake_128s | Self::Shake_128f => 16,
            Self::Sha2_192s | Self::Sha2_192f | Self::Shake_192s | Self::Shake_192f => 24,
            Self::Sha2_256s | Self::Sha2_256f | Self::Shake_256s | Self::Shake_256f => 32,
        }
    }

    /// The public key size in bytes.
    pub const fn public_key_size(self) -> usize {
        2 * self.n()
    }

    /// The secret key size in bytes.
    pub const fn secret_key_size(self) -> usize {
        4 * self.n()
    }

    /// The seed size in bytes accepted by `SecretKey::new`.
    pub const fn seed_size(self) -> usize {
        3 * self.n()
    }

    /// The signature size in bytes.
    pub const fn signature_size(self) -> usize {
        match self {
            Self::Sha2_128s | Self::Shake_128s => 7_856,
            Self::Sha2_128f | Self::Shake_128f => 17_088,
            Self::Sha2_192s | Self::Shake_192s => 16_224,
            Self::Sha2_192f | Self::Shake_192f => 35_664,
            Self::Sha2_256s | Self::Shake_256s => 29_792,
            Self::Sha2_256f | Self::Shake_256f => 49_856,
        }
    }

    /// The RFC 9909 object identifier content bytes (without tag and length).
    pub const fn oid(self) -> &'static [u8] {
        match self {
            Self::Sha2_128s => OID_SLH_DSA_SHA2_128S,
            Self::Sha2_128f => OID_SLH_DSA_SHA2_128F,
            Self::Sha2_192s => OID_SLH_DSA_SHA2_192S,
            Self::Sha2_192f => OID_SLH_DSA_SHA2_192F,
            Self::Sha2_256s => OID_SLH_DSA_SHA2_256S,
            Self::Sha2_256f => OID_SLH_DSA_SHA2_256F,
            Self::Shake_128s => OID_SLH_DSA_SHAKE_128S,
            Self::Shake_128f => OID_SLH_DSA_SHAKE_128F,
            Self::Shake_192s => OID_SLH_DSA_SHAKE_192S,
            Self::Shake_192f => OID_SLH_DSA_SHAKE_192F,
            Self::Shake_256s => OID_SLH_DSA_SHAKE_256S,
            Self::Shake_256f => OID_SLH_DSA_SHAKE_256F,
        }
    }
}

#[cfg(test)]
mod tests;
