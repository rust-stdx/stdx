//! TLS 1.3 cipher suites for this provider.
//!
//! Three suites are offered, in priority order: AES-256-GCM,
//! ChaCha20-Poly1305, and AES-128-GCM. AES-128-GCM is last because the 256-bit
//! suites are preferred, but it must remain in the provider: rustls requires a
//! QUIC-compatible `TLS_AES_128_GCM_SHA256` to create QUIC connections and to
//! protect Initial packets (RFC 9001 §5.2).

use rustls::{
    CipherSuite, SupportedCipherSuite, Tls13CipherSuite,
    crypto::{CipherSuiteCommon, tls13::HkdfUsingHmac},
};

use crate::{aead, hash, hmac, quic};

/// All cipher suites offered by this provider, in preference order.
pub(crate) static ALL_CIPHER_SUITES: &[SupportedCipherSuite] = &[
    TLS13_AES_256_GCM_SHA384,
    TLS13_CHACHA20_POLY1305_SHA256,
    TLS13_AES_128_GCM_SHA256,
];

/// `TLS_AES_128_GCM_SHA256`.
///
/// Offered last so the 256-bit suites are preferred. It must stay in the
/// provider because rustls requires a QUIC-compatible AES-128-GCM suite to
/// create QUIC connections and derive Initial keys (RFC 9001 §5.2).
pub(crate) static TLS13_AES_128_GCM_SHA256: SupportedCipherSuite = SupportedCipherSuite::Tls13(&Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_AES_128_GCM_SHA256,
        hash_provider: &hash::Sha256,
        // ref: draft-irtf-cfrg-aead-limits-08, table 1.
        confidentiality_limit: 1 << 24,
    },
    hkdf_provider: &HkdfUsingHmac(&hmac::Sha256Hmac),
    aead_alg: &aead::Aes128Gcm,
    quic: Some(&quic::AES_128_GCM),
});

/// `TLS_AES_256_GCM_SHA384`.
pub(crate) static TLS13_AES_256_GCM_SHA384: SupportedCipherSuite = SupportedCipherSuite::Tls13(&Tls13CipherSuite {
    common: CipherSuiteCommon {
        suite: CipherSuite::TLS13_AES_256_GCM_SHA384,
        hash_provider: &hash::Sha384,
        confidentiality_limit: 1 << 24,
    },
    hkdf_provider: &HkdfUsingHmac(&hmac::Sha384Hmac),
    aead_alg: &aead::Aes256Gcm,
    quic: Some(&quic::AES_256_GCM),
});

/// `TLS_CHACHA20_POLY1305_SHA256`.
pub(crate) static TLS13_CHACHA20_POLY1305_SHA256: SupportedCipherSuite =
    SupportedCipherSuite::Tls13(&Tls13CipherSuite {
        common: CipherSuiteCommon {
            suite: CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            hash_provider: &hash::Sha256,
            // ref: draft-irtf-cfrg-aead-limits-08, section 5.2.1.
            confidentiality_limit: u64::MAX,
        },
        hkdf_provider: &HkdfUsingHmac(&hmac::Sha256Hmac),
        aead_alg: &aead::ChaCha20Poly1305,
        quic: Some(&quic::CHACHA20_POLY1305),
    });

#[cfg(test)]
mod tests {
    use super::*;

    fn suite(suite: &SupportedCipherSuite) -> &Tls13CipherSuite {
        match suite {
            SupportedCipherSuite::Tls13(suite) => suite,
        }
    }

    #[test]
    fn suite_order_and_code_points() {
        let offered: Vec<CipherSuite> = ALL_CIPHER_SUITES.iter().map(|suite| suite.suite()).collect();
        assert_eq!(
            offered,
            [
                CipherSuite::TLS13_AES_256_GCM_SHA384,
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
                CipherSuite::TLS13_AES_128_GCM_SHA256,
            ]
        );

        assert_eq!(u16::from(CipherSuite::TLS13_AES_128_GCM_SHA256), 0x1301);
        assert_eq!(u16::from(CipherSuite::TLS13_AES_256_GCM_SHA384), 0x1302);
        assert_eq!(u16::from(CipherSuite::TLS13_CHACHA20_POLY1305_SHA256), 0x1303);
    }

    #[test]
    fn aes_128_is_offered_last() {
        assert_eq!(
            ALL_CIPHER_SUITES.last().map(|suite| suite.suite()),
            Some(CipherSuite::TLS13_AES_128_GCM_SHA256)
        );
    }

    #[test]
    fn quic_initial_suite_is_aes_128() {
        let suite = crate::quic_initial_suite();
        assert_eq!(suite.suite.common.suite, CipherSuite::TLS13_AES_128_GCM_SHA256);
    }

    /// Rustls refuses to create QUIC connections unless the provider contains
    /// a QUIC-compatible AES-128-GCM suite. This guards the provider list
    /// against a regression that would break HTTP/3.
    #[test]
    fn default_provider_supports_quic() {
        let mut config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(crate::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h3".to_vec()];

        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let connection = rustls::quic::ClientConnection::new(
            std::sync::Arc::new(config),
            rustls::quic::Version::V1,
            name,
            Vec::new(),
        );
        assert!(connection.is_ok(), "{:?}", connection.err());
    }

    #[test]
    fn suite_parameters_match_rfc8446() {
        let aes128 = suite(&TLS13_AES_128_GCM_SHA256);
        assert_eq!(aes128.common.suite, CipherSuite::TLS13_AES_128_GCM_SHA256);
        assert_eq!(aes128.common.hash_provider.output_len(), 32);
        assert_eq!(aes128.aead_alg.key_len(), 16);
        assert!(aes128.quic.is_some());

        let aes256 = suite(&TLS13_AES_256_GCM_SHA384);
        assert_eq!(aes256.common.suite, CipherSuite::TLS13_AES_256_GCM_SHA384);
        assert_eq!(aes256.common.hash_provider.output_len(), 48);
        assert_eq!(aes256.aead_alg.key_len(), 32);
        assert!(aes256.quic.is_some());

        let chacha = suite(&TLS13_CHACHA20_POLY1305_SHA256);
        assert_eq!(chacha.common.suite, CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
        assert_eq!(chacha.common.hash_provider.output_len(), 32);
        assert_eq!(chacha.aead_alg.key_len(), 32);
        assert!(chacha.quic.is_some());
    }

    #[test]
    fn confidentiality_limits_match_policy() {
        assert_eq!(suite(&TLS13_AES_128_GCM_SHA256).common.confidentiality_limit, 1 << 24);
        assert_eq!(suite(&TLS13_AES_256_GCM_SHA384).common.confidentiality_limit, 1 << 24);
        assert_eq!(suite(&TLS13_CHACHA20_POLY1305_SHA256).common.confidentiality_limit, u64::MAX);
    }
}
