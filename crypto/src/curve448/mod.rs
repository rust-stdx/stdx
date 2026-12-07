//! X448 key exchange and Ed448 signatures.
//!
//! This module implements Curve448 as specified by RFC 7748 ([`x448`]) and
//! Ed448 / Ed448ph as specified by RFC 8032 ([`ed448`]).
//!
//! Ed448 has two signature variants:
//!
//! * [`ed448::SecretKey::sign`] / [`ed448::PublicKey::verify`] sign a message
//!   directly with an empty context (pure Ed448).
//! * [`ed448::SecretKey::sign_with_context`] /
//!   [`ed448::PublicKey::verify_with_context`] add an RFC 8032 context string.
//! * [`ed448::SecretKey::sign_ph`] / [`ed448::PublicKey::verify_ph`] use
//!   Ed448ph, which hashes the message with `SHAKE256(message, 64)` first.
//!
//! # Ed448 verification policy
//!
//! Ed448 public keys are decoded strictly. Non-canonical encodings, off-curve
//! points, small-order points and points outside the prime-order subgroup are
//! rejected. Ed448 public-key import therefore performs a subgroup check and
//! costs roughly one scalar multiplication. Cache validated keys when parsing
//! many untrusted keys.
//!
//! Verification uses the stricter cofactorless equation
//! `[S]B = R + [k]A`. R must be a canonical, on-curve, non-small-order point.
//! Torsion-tainted signatures that some cofactored or isogeny-based verifiers
//! (for example OpenSSL) accept are rejected here. This difference matters for
//! consensus-critical applications, where all verifiers must agree on the
//! exact accepted set; document the chosen policy before using Ed448 for that
//! purpose.
//!
//! Public-key parsing is also stricter than OpenSSL: non-canonical y-values,
//! unused high bits, and keys with a torsion component are rejected.
//!
//! # X448 behavior
//!
//! X448 accepts non-canonical u-coordinates as required by RFC 7748 and
//! accepts points on the quadratic twist, producing the same result as the
//! RFC 7748 ladder. [`x448::SecretKey::ecdh`] rejects all-zero shared secrets
//! produced by low-order peer keys; protocols should treat that error as
//! fatal (TLS 1.3 requires aborting). The raw X448 output must not be used
//! directly as an encryption key; derive keys with a KDF.
//!
//! Reusing an Ed448 key for X448 is possible through the provided conversion
//! traits, but should only be done when the protocol explicitly requires it
//! and binds the keys and context appropriately. Ed448 contexts should be
//! fixed protocol strings, not values derived opportunistically from the
//! message (RFC 8032 Section 8.3).

mod curve448;
pub mod ed448;
pub mod x448;
