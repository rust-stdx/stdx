//! ML-DSA post-quantum signatures standardized in FIPS 204.
//!
//! This module implements the ML-DSA-44, ML-DSA-65 and ML-DSA-87 parameter
//! sets through distinct key types:
//!
//! | Parameter set | Secret key | Public key | Public key size | Signature size |
//! | --- | --- | --- | --- | --- |
//! | ML-DSA-44 | [`MlDsa44SecretKey`] | [`MlDsa44PublicKey`] | 1312 B | 2420 B |
//! | ML-DSA-65 | [`MlDsa65SecretKey`] | [`MlDsa65PublicKey`] | 1952 B | 3309 B |
//! | ML-DSA-87 | [`MlDsa87SecretKey`] | [`MlDsa87PublicKey`] | 2592 B | 4627 B |
//! | ML-DSA-44-Ed25519-SHA512 | [`MlDsa44Ed25519Sha512SecretKey`] | [`MlDsa44Ed25519Sha512PublicKey`] | 1344 B | 2484 B |
//! | ML-DSA-65-Ed25519-SHA512 | [`MlDsa65Ed25519Sha512SecretKey`] | [`MlDsa65Ed25519Sha512PublicKey`] | 1984 B | 3373 B |
//! | ML-DSA-87-Ed448-SHAKE256 | [`MlDsa87Ed448Shake256SecretKey`] | [`MlDsa87Ed448Shake256PublicKey`] | 2649 B | 4741 B |
//! | ML-DSA-87-ECDSA-P384-SHA512 | [`MlDsa87EcdsaP384Sha512SecretKey`] | [`MlDsa87EcdsaP384Sha512PublicKey`] | 2689 B | 4731 B max |
//! | ML-DSA-87-ECDSA-P521-SHA512 | [`MlDsa87EcdsaP521Sha512SecretKey`] | [`MlDsa87EcdsaP521Sha512PublicKey`] | 2725 B | 4766 B max |
//!
//! # Signing
//!
//! Build a secret key from a 32-byte seed with `new` (or with `generate` for a
//! fresh random key), then call `sign` (hedged/randomized) or `sign_derand`
//! (deterministic for a fixed nonce). Signing itself is stateless: it takes
//! `&self` and is deterministic given the message, context, and `rnd`.
//!
//! The expanded key caches the NTT-domain matrix and secret vectors, so
//! repeated signatures skip matrix expansion and key generation. It is a
//! fixed-size value with no heap allocation:
//!
//! ```
//! # use crypto::mldsa::MlDsa65SecretKey;
//! # let seed = [0u8; 32];
//! let key = MlDsa65SecretKey::new(&seed);
//! let signature = key.sign_derand(b"message", b"", &[0u8; 32]).unwrap();
//! assert!(key.public_key().verify(b"message", &signature, b"").is_ok());
//! ```
//!
//! # Stack usage
//!
//! The expanded secret key is large: about 30 KiB for ML-DSA-44, 49 KiB for
//! ML-DSA-65, and 82 KiB for ML-DSA-87. Keep it in long-lived storage or `Box` it to the heap
//! rather than creating it in a deeply nested call. Verification is the largest
//! transient user of stack (measured at roughly 45, 68, and 106 KiB for
//! ML-DSA-44/65/87 respectively on a 64-bit platform); avoid verifying on very
//! small custom thread stacks, especially for ML-DSA-87.
//!
//! # Verification
//!
//! Verification is stateless: the public key returned by the secret key's
//! `public_key` method (or built from raw bytes with `from_bytes`)
//! exposes `verify` for a message and optional context, and
//! `verify_external_mu` for a precomputed 64-byte message representative
//! (FIPS 204 "external μ"). Both return [`MlDsaError`] on failure.
//!
//! # Composite signatures
//!
//! The following composite signature schemes from RFC 10073 are implemented.
//! This is a subset of the RFC: the RSA, ECDSA P-256 and brainpool
//! combinations are not provided.
//!
//! | Algorithm | OID | Pre-hash | Traditional component |
//! | --- | --- | --- | --- |
//! | `id-MLDSA44-Ed25519-SHA512` | 1.3.6.1.5.5.7.6.39 | SHA-512 | Ed25519 |
//! | `id-MLDSA65-Ed25519-SHA512` | 1.3.6.1.5.5.7.6.48 | SHA-512 | Ed25519 |
//! | `id-MLDSA87-Ed448-SHAKE256` | 1.3.6.1.5.5.7.6.51 | SHAKE256(M, 64) | Ed448 |
//! | `id-MLDSA87-ECDSA-P384-SHA512` | 1.3.6.1.5.5.7.6.49 | SHA-512 | ECDSA P-384 / SHA-384 |
//! | `id-MLDSA87-ECDSA-P521-SHA512` | 1.3.6.1.5.5.7.6.54 | SHA-512 | ECDSA P-521 / SHA-512 |
//!
//! Both components sign the same domain-separated message representative
//! `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ PH(M)`. The ML-DSA component uses
//! the algorithm label as its FIPS 204 context string; the Ed25519/Ed448
//! component signs `M'` in pure mode, and the ECDSA component signs `M'` with
//! SHA-384 (P-384) or SHA-512 (P-521).
//!
//! The ML-DSA-87 schemes expose `sign_prehashed`/`verify_prehashed` and a
//! `hasher` helper for streaming large messages:
//!
//! * [`MlDsa87Ed448Shake256MessageRepresentative`] uses `SHAKE256(M, 64)`.
//! * [`MlDsa87EcdsaP384Sha512MessageRepresentative`] and
//!   [`MlDsa87EcdsaP521Sha512MessageRepresentative`] use SHA-512.
//!
//! Either component signature can be produced by an external module:
//! [`MlDsa87Ed448Shake256MessageRepresentative`] builds the domain-separated
//! `M'` that both components sign,
//! [`MlDsa87Ed448Shake256Signature::from_parts`] combines externally produced
//! components, and
//! [`MlDsa87Ed448Shake256SecretKey::sign_mldsa_component`] /
//! [`MlDsa87Ed448Shake256SecretKey::sign_ed448_component`] sign `M'` with the
//! component that stays local. The ECDSA schemes provide the same helpers on
//! their own types.
//!
//! Sizes and scheme parameters are associated constants on the dedicated
//! types, for example [`MlDsa87Ed448Shake256PublicKey::SIZE`],
//! [`MlDsa87Ed448Shake256Signature::SIZE`], and
//! [`MlDsa87Ed448Shake256MessageRepresentative`]'s `CONTEXT_MAX_LEN`, `LABEL`
//! and `MAX_SIZE`. ECDSA signatures are DER encoded, so their types expose
//! `MAX_SIZE` and an actual `len` instead of a fixed `SIZE`.
//!
//! The ECDSA-based composites are **not** SUF-CMA secure. Do not use them where
//! strong unforgeability is required.

mod composite_common;
mod mldsa;
mod mldsa44;
mod mldsa65;
mod mldsa87;
mod mldsa_composite;
mod mldsa_composite_ecdsa;

pub use mldsa::MlDsaError;
pub use mldsa_composite::{
    MlDsa44Ed25519Error, MlDsa44Ed25519Sha512PublicKey, MlDsa44Ed25519Sha512SecretKey, MlDsa65Ed25519Error,
    MlDsa65Ed25519Sha512PublicKey, MlDsa65Ed25519Sha512SecretKey, MlDsa87Ed448Error,
    MlDsa87Ed448Shake256MessageRepresentative, MlDsa87Ed448Shake256PublicKey, MlDsa87Ed448Shake256SecretKey,
    MlDsa87Ed448Shake256Signature,
};
pub use mldsa_composite_ecdsa::{
    MlDsa87EcdsaError, MlDsa87EcdsaP384Sha512MessageRepresentative, MlDsa87EcdsaP384Sha512PublicKey,
    MlDsa87EcdsaP384Sha512SecretKey, MlDsa87EcdsaP384Sha512Signature, MlDsa87EcdsaP521Sha512MessageRepresentative,
    MlDsa87EcdsaP521Sha512PublicKey, MlDsa87EcdsaP521Sha512SecretKey, MlDsa87EcdsaP521Sha512Signature,
};
pub use mldsa44::{
    ML_DSA_44_CONTEXT_MAX_LEN, ML_DSA_44_PUBLIC_KEY_SIZE, ML_DSA_44_SECRET_KEY_SIZE, ML_DSA_44_SEED_SIZE,
    ML_DSA_44_SIGNATURE_SIZE, MlDsa44PublicKey, MlDsa44SecretKey,
};
pub use mldsa65::{
    ML_DSA_65_CONTEXT_MAX_LEN, ML_DSA_65_PUBLIC_KEY_SIZE, ML_DSA_65_SECRET_KEY_SIZE, ML_DSA_65_SEED_SIZE,
    ML_DSA_65_SIGNATURE_SIZE, MlDsa65PublicKey, MlDsa65SecretKey,
};
pub use mldsa87::{
    ML_DSA_87_CONTEXT_MAX_LEN, ML_DSA_87_PUBLIC_KEY_SIZE, ML_DSA_87_SECRET_KEY_SIZE, ML_DSA_87_SEED_SIZE,
    ML_DSA_87_SIGNATURE_SIZE, MlDsa87PublicKey, MlDsa87SecretKey,
};

#[cfg(test)]
mod tests;
