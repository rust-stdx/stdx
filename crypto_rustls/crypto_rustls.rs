//! A [`rustls`](https://github.com/rustls/rustls) [`CryptoProvider`] backed by
//! the stdx [`crypto`] crate.
//!
//! This crate lets rustls use the pure-Rust, `no_std`-friendly primitives from
//! [`crypto`] instead of rustls' built-in `aws-lc-rs` or `ring` backends.
//! Rustls is configured with `default-features = false`, so no C or
//! assembly-backed cryptography is compiled in.
//!
//! # Supported algorithms
//!
//! * TLS 1.3 cipher suites: `TLS_AES_256_GCM_SHA384`,
//!   `TLS_CHACHA20_POLY1305_SHA256`, and `TLS_AES_128_GCM_SHA256` (last); see
//!   [Limitations](#limitations).
//! * Key exchange: `X25519MLKEM768` (post-quantum hybrid, preferred),
//!   `SecP384r1MLKEM1024` (post-quantum hybrid, both standardized in RFC
//!   10024), `MLKEM1024X448` (draft
//!   `draft-preussmattsson-tls-mlkem1024-x448-01`), `X448` (RFC 7748,
//!   classical fallback), and `secp521r1` (NIST P-521, classical fallback
//!   offered last).
//! * Signature verification: ECDSA P-256/P-384/P-521, Ed25519, RSA PKCS#1 v1.5
//!   and PSS, ML-DSA-44/65/87 (FIPS 204), and the composite
//!   ML-DSA-87+Ed448+SHAKE256, ML-DSA-87+ECDSA-P384+SHA512 and
//!   ML-DSA-87+ECDSA-P521+SHA512 schemes (RFC 10073, X.509 only).
//! * Signing (for serving TLS or client certificates): ECDSA P-384/P-521 and
//!   ML-DSA-44/65/87. P-256, RSA and Ed25519 private keys are not supported
//!   for signing.
//! * QUIC (RFC 9001) packet protection for all three offered cipher suites,
//!   including AES-128-GCM for Initial packets.
//!
//! ML-DSA is supported in the "pure" mode required by RFC 9881 and the TLS 1.3
//! ML-DSA profile (empty FIPS 204 context). Private keys must be in the RFC
//! 9881 seed form; keys stored only as an expanded key are rejected because the
//! seed cannot be recovered from them. OpenSSL's default `both` encoding (seed
//! plus expanded key) is accepted.
//!
//! The `X25519MLKEM768` hybrid is offered first, so a post-quantum key share is
//! sent by default in the ClientHello. The three hybrids are preferred; the
//! classical `X448` group is offered next, and `secp521r1` is offered last, so
//! peers that support at least one hybrid use post-quantum key agreement, while
//! peers that support only X448 or P-521 can still connect with classical
//! ECDHE. Deployments that require post-quantum key exchange should remove both
//! classical groups from the provider's `kx_groups`.
//! Encapsulation keys received from a peer are validated per FIPS 203 section
//! 7.2 (modulus check); a malformed key share is rejected as
//! `PeerMisbehaved::InvalidKeyShare`.
//!
//! `MLKEM1024X448` is defined by an individual Informational draft, not an RFC,
//! and is not on the IETF Recommended list. It is offered after the
//! standardized hybrids and is not sent as the default key share.
//!
//! # P-521 browser compatibility
//!
//! P-521 is standardized in RFC 8446 (`ecdsa_secp521r1_sha512`, code point
//! `0x0603`) and is supported by Firefox. Chrome and Edge (BoringSSL) do not
//! advertise that signature scheme for certificate verification as of
//! December 2026, so a P-521 server certificate fails the handshake in those
//! browsers. They also do not advertise `secp521r1` in `supported_groups`.
//! Prefer P-384 for public web deployments; use P-521 only for internal or
//! non-browser peers.
//!
//! RSA PKCS#1 v1.5 certificates are accepted both with the customary `NULL`
//! `AlgorithmIdentifier` parameters and with the parameters absent (RFC 4055
//! section 2.1).
//!
//! # Limitations
//!
//! * TLS 1.2 is not supported. Only TLS 1.3 cipher suites are provided.
//! * TLS records offer `TLS_AES_256_GCM_SHA384` and
//!   `TLS_CHACHA20_POLY1305_SHA256` first, with `TLS_AES_128_GCM_SHA256`
//!   offered last. AES-128-GCM is required for QUIC Initial packet protection
//!   (RFC 9001 section 5.2) and by RFC 9846 section 9.1 for HTTP/3, and rustls
//!   refuses to create QUIC connections unless the provider contains a
//!   QUIC-compatible AES-128-GCM suite.
//! * Rustls servers honor the client's cipher-suite order by default. Firefox
//!   and Go list AES-128 first, so a rustls server using this provider
//!   negotiates AES-128 with them unless `ServerConfig::ignore_client_order`
//!   is set to `true`; with `ignore_client_order`, this provider prefers
//!   AES-256.
//! * Only the `X25519MLKEM768`, `SecP384r1MLKEM1024` and `MLKEM1024X448`
//!   hybrids, plus the classical `X448` and `secp521r1` fallbacks, are offered.
//!   The classical groups are last and are only selected when the peer supports
//!   none of the hybrids; between them, X448 is preferred over P-521.
//!   `MLKEM1024X448` is draft-only and has no OpenSSL interop as of December
//!   2026.
//! * Composite ML-DSA-87+Ed448+SHAKE256 and the ML-DSA-87 ECDSA P-384/P-521
//!   composites are available for X.509 certificate verification but cannot be
//!   negotiated for a TLS handshake: the TLS draft still assigns them `TBD8`,
//!   `TBD4` and `TBD5`. There are no composite signing key providers for the
//!   same reason.
//! * RSA signing is not supported. The [`crypto`] crate implements RSA
//!   verification only, so a TLS server (or a client using client
//!   authentication) must use an ECDSA P-384/P-521 or ML-DSA private key.
//!   RSA-signed certificate chains are still verified normally.
//! * P-256 and Ed25519 signing are not supported. P-256 and Ed25519
//!   certificates and handshake signatures are still verified, but their
//!   private keys are rejected when loading a server or client-authentication
//!   key. The minimum signing curve is P-384.
//! * The curve implementations bind each curve to a single hash (P-256 with
//!   SHA-256, P-384 with SHA-384, P-521 with SHA-512), so the uncommon cross
//!   combinations are not registered.
//!
//! # Usage
//!
//! Install this provider as the process default before building any rustls
//! configuration:
//!
//! ```ignore
//! crypto_rustls::install_default_rustls_provider();
//! ```
//!
//! Or pass [`default_provider`] explicitly to
//! `ClientConfig::builder_with_provider()` /
//! `ServerConfig::builder_with_provider()`.

mod aead;
mod ciphersuites;
mod hash;
mod hmac;
mod hybrid_key_exchange;
mod key_exchange;
mod quic;
mod rng_provider;
mod sign;
mod verify;

use rustls::crypto::CryptoProvider;

/// Returns this crate's [`CryptoProvider`].
///
/// Install it with [`CryptoProvider::install_default`], or pass it to
/// `ClientConfig::builder_with_provider()` /
/// `ServerConfig::builder_with_provider()`.
///
/// The provider offers only TLS 1.3, prefers the `X25519MLKEM768`
/// post-quantum hybrid key exchange (with classical `X448` and `secp521r1`
/// fallbacks), and supports QUIC.
///
/// TLS records offer `TLS_AES_256_GCM_SHA384`,
/// `TLS_CHACHA20_POLY1305_SHA256`, and `TLS_AES_128_GCM_SHA256`, in that
/// order. AES-128-GCM is last because rustls requires a QUIC-compatible
/// AES-128-GCM suite to create QUIC connections and derive Initial keys
/// (RFC 9001). QUIC callers obtain that suite from
/// `rustls::ClientConfig::check_quic()` or
/// `rustls::ServerConfig::quic_initial_suite()`.
pub fn default_provider() -> CryptoProvider {
    CryptoProvider {
        cipher_suites: ciphersuites::ALL_CIPHER_SUITES.to_vec(),
        kx_groups: key_exchange::KX_GROUPS.to_vec(),
        signature_verification_algorithms: verify::ALGORITHMS,
        secure_random: &rng_provider::RngProvider,
        key_provider: &sign::Provider,
    }
}

/// Returns [`default_provider`] with NIST P-256 appended as the last key
/// exchange group.
///
/// This is a compatibility profile for peers that support none of the default
/// groups, such as a PostgreSQL server left at its default
/// `ssl_ecdh_curve = prime256v1`. P-256 is classical 128-bit security and
/// removes the post-quantum downgrade resistance of [`default_provider`] for
/// that connection.
///
/// Pass it to a single client configuration; do not install it as the process
/// default.
pub fn p256_provider() -> CryptoProvider {
    let mut provider = default_provider();
    provider.kx_groups.push(&key_exchange::SECP256R1);
    provider
}

/// Installs [`default_provider`] as the process-default rustls
/// [`CryptoProvider`].
///
/// This is the intended entry point when `rustls` (or `http`) is compiled
/// without a built-in cryptography provider, such as when using http's
/// `rustls-no-provider` feature. Call it once before building any rustls
/// configuration.
///
/// The call is safe to repeat and never panics: the provider is installed only
/// on the first call, and if a provider is already installed as the process
/// default, that provider is left untouched.
pub fn install_default_rustls_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = default_provider().install_default();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p256_provider_only_appends_secp256r1() {
        let default: Vec<_> = default_provider().kx_groups.iter().map(|group| group.name()).collect();
        let names: Vec<_> = p256_provider().kx_groups.iter().map(|group| group.name()).collect();
        assert_eq!(&names[..default.len()], &default[..]);
        assert_eq!(names.last(), Some(&rustls::NamedGroup::secp256r1));
        assert!(!default.contains(&rustls::NamedGroup::secp256r1));
    }
}
