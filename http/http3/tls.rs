//! A `quinn-proto` TLS adapter backed by `rustls` and the stdx crypto provider.
//!
//! Quinn ships an equivalent adapter, but its crate features force either
//! `ring` or `aws-lc-rs`, both of which compile C or assembly. This module
//! implements the same `quinn_proto::crypto` traits using `rustls` directly and
//! the in-tree [`crypto`] crate for the only non-TLS primitive quinn needs: the
//! QUIC Retry integrity tag (RFC 9001 §5.8).

use std::{any::Any, io, sync::Arc};

use ::crypto::{Aead, aes::Aes128Gcm};
use bytes::BytesMut;
use quinn_proto::{
    ConnectError, ConnectionId, Side, TransportError, TransportErrorCode,
    crypto::{self, CryptoError, ExportKeyingMaterialError, HeaderKey, HmacKey, KeyPair, Keys, UnsupportedVersion},
    transport_parameters::TransportParameters,
};
use random::{SystemRng, TryRng};
use rustls::{
    self,
    quic::{Connection, HeaderProtectionKey, KeyChange, PacketKey, Secrets, Suite, Version},
};

/// The negotiated handshake information exposed through
/// [`quinn::Connection::handshake_data`].
pub(crate) struct HandshakeData {
    /// The negotiated ALPN protocol, if one was selected.
    pub(crate) protocol: Option<Vec<u8>>,
}

/// A QUIC-compatible TLS client configuration.
pub(crate) struct QuicClientConfig {
    inner: Arc<rustls::ClientConfig>,
    initial: Suite,
}

impl QuicClientConfig {
    /// Wraps an existing rustls client configuration.
    ///
    /// The caller must set `alpn_protocols` to the QUIC protocol list (for
    /// HTTP/3, `h3`) before calling this function. TLS 1.3 must be enabled.
    ///
    /// QUIC Initial keys always use AES-128-GCM (RFC 9001 section 5.2), so this
    /// does not depend on the negotiated TLS cipher suite. Rustls derives the
    /// suite from the configuration's provider and rejects providers without a
    /// QUIC-compatible AES-128-GCM suite.
    pub(crate) fn new(inner: Arc<rustls::ClientConfig>) -> Result<Self, rustls::Error> {
        let initial = inner.check_quic()?;
        Ok(QuicClientConfig {
            inner,
            initial,
        })
    }
}

impl crypto::ClientConfig for QuicClientConfig {
    fn start_session(
        self: Arc<Self>,
        version: u32,
        server_name: &str,
        params: &TransportParameters,
    ) -> Result<Box<dyn crypto::Session>, ConnectError> {
        let version = interpret_version(version)?;
        let server_name = match server_name.parse::<std::net::IpAddr>() {
            Ok(ip) => rustls::pki_types::ServerName::IpAddress(ip.into()),
            Err(_) => rustls::pki_types::ServerName::try_from(server_name)
                .map_err(|_| ConnectError::InvalidServerName(server_name.into()))?
                .to_owned(),
        };
        let connection = rustls::quic::ClientConnection::new(self.inner.clone(), version, server_name, to_vec(params))
            .map_err(|_| ConnectError::UnsupportedVersion)?;

        Ok(Box::new(TlsSession {
            version,
            got_handshake_data: false,
            next_secrets: None,
            inner: Connection::Client(connection),
            suite: self.initial,
        }))
    }
}

struct TlsSession {
    version: Version,
    got_handshake_data: bool,
    next_secrets: Option<Secrets>,
    inner: Connection,
    suite: Suite,
}

/// A QUIC-compatible TLS server configuration.
pub(crate) struct QuicServerConfig {
    inner: Arc<rustls::ServerConfig>,
    initial: Suite,
}

impl QuicServerConfig {
    /// Wraps an existing rustls server configuration.
    ///
    /// The caller must set `alpn_protocols` to include `h3` and enable TLS 1.3.
    pub(crate) fn new(inner: Arc<rustls::ServerConfig>) -> Result<Self, rustls::Error> {
        let initial = inner.quic_initial_suite()?;
        Ok(QuicServerConfig {
            inner,
            initial,
        })
    }

    fn retry_tag_for(&self, version: Version, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
        let (nonce, key) = match version {
            Version::V1 => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
            Version::V1Draft => (RETRY_INTEGRITY_NONCE_DRAFT, RETRY_INTEGRITY_KEY_DRAFT),
            _ => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
        };
        let mut pseudo_packet = Vec::with_capacity(1 + orig_dst_cid.len() + packet.len());
        pseudo_packet.push(orig_dst_cid.len() as u8);
        pseudo_packet.extend_from_slice(orig_dst_cid);
        pseudo_packet.extend_from_slice(packet);
        let cipher = Aes128Gcm::new(&key);
        let mut empty = [];
        let tag = cipher
            .encrypt_in_place(&mut empty, &nonce, &pseudo_packet)
            .expect("AES-GCM encryption cannot fail for an empty buffer");
        tag.as_ref().try_into().expect("AES-GCM tag is 16 bytes")
    }
}

impl crypto::ServerConfig for QuicServerConfig {
    fn initial_keys(&self, version: u32, dst_cid: &ConnectionId) -> Result<Keys, UnsupportedVersion> {
        let version = interpret_version(version)?;
        Ok(initial_keys(version, *dst_cid, Side::Server, &self.initial))
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
        let version = interpret_version(version).unwrap_or(Version::V1);
        self.retry_tag_for(version, orig_dst_cid, packet)
    }

    fn start_session(self: Arc<Self>, version: u32, params: &TransportParameters) -> Box<dyn crypto::Session> {
        let version = interpret_version(version).unwrap_or(Version::V1);
        let connection = rustls::quic::ServerConnection::new(self.inner.clone(), version, to_vec(params))
            .expect("rustls QUIC server configuration was validated");
        Box::new(TlsSession {
            version,
            got_handshake_data: false,
            next_secrets: None,
            inner: Connection::Server(connection),
            suite: self.initial,
        })
    }
}

impl TlsSession {
    fn side(&self) -> Side {
        match self.inner {
            Connection::Client(_) => Side::Client,
            Connection::Server(_) => Side::Server,
        }
    }
}

impl crypto::Session for TlsSession {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        initial_keys(self.version, *dst_cid, side, &self.suite)
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        if !self.got_handshake_data {
            return None;
        }
        Some(Box::new(HandshakeData {
            protocol: self.inner.alpn_protocol().map(|protocol| protocol.into()),
        }))
    }

    /// For this session, the `Any` type is `Vec<CertificateDer>`.
    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        self.inner.peer_certificates().map(|certificates| {
            let certificates = certificates
                .iter()
                .map(|certificate| certificate.clone().into_owned())
                .collect::<Vec<_>>();
            Box::new(certificates) as Box<dyn Any>
        })
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn crypto::PacketKey>)> {
        let keys = self.inner.zero_rtt_keys()?;
        Some((Box::new(HeaderKeyBox(keys.header)), Box::new(PacketKeyBox(keys.packet))))
    }

    fn early_data_accepted(&self) -> Option<bool> {
        match self.inner {
            Connection::Client(ref session) => Some(session.is_early_data_accepted()),
            _ => None,
        }
    }

    fn is_handshaking(&self) -> bool {
        self.inner.is_handshaking()
    }

    #[allow(deprecated)] // quinn's Session API does not expose the packet number space
    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        self.inner.read_hs(buf).map_err(|error| {
            if let Some(alert) = self.inner.alert() {
                TransportError {
                    code: TransportErrorCode::crypto(alert.into()),
                    frame: None,
                    reason: error.to_string(),
                }
            } else {
                TransportError {
                    code: TransportErrorCode::PROTOCOL_VIOLATION,
                    frame: None,
                    reason: format!("TLS error: {error}"),
                }
            }
        })?;

        if !self.got_handshake_data {
            let have_server_name = match self.inner {
                Connection::Client(_) => false,
                Connection::Server(ref session) => session.server_name().is_some(),
            };
            if self.inner.alpn_protocol().is_some() || have_server_name || !self.is_handshaking() {
                self.got_handshake_data = true;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        match self.inner.quic_transport_parameters() {
            None => Ok(None),
            Some(buf) => TransportParameters::read(self.side(), &mut io::Cursor::new(buf))
                .map(Some)
                .map_err(Into::into),
        }
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        let keys = match self.inner.write_hs(buf)? {
            KeyChange::Handshake {
                keys,
            } => keys,
            KeyChange::OneRtt {
                keys,
                next,
            } => {
                self.next_secrets = Some(next);
                keys
            }
        };

        Some(Keys {
            header: KeyPair {
                local: Box::new(HeaderKeyBox(keys.local.header)),
                remote: Box::new(HeaderKeyBox(keys.remote.header)),
            },
            packet: KeyPair {
                local: Box::new(PacketKeyBox(keys.local.packet)),
                remote: Box::new(PacketKeyBox(keys.remote.packet)),
            },
        })
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn crypto::PacketKey>>> {
        let secrets = self.next_secrets.as_mut()?;
        let keys = secrets.next_packet_keys();
        Some(KeyPair {
            local: Box::new(PacketKeyBox(keys.local)),
            remote: Box::new(PacketKeyBox(keys.remote)),
        })
    }

    fn is_valid_retry(&self, orig_dst_cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        let Some(tag_start) = payload.len().checked_sub(16) else {
            return false;
        };

        let mut pseudo_packet = Vec::with_capacity(header.len() + payload.len() + orig_dst_cid.len() + 1);
        pseudo_packet.push(orig_dst_cid.len() as u8);
        pseudo_packet.extend_from_slice(orig_dst_cid);
        pseudo_packet.extend_from_slice(header);
        let tag_start = tag_start + pseudo_packet.len();
        pseudo_packet.extend_from_slice(payload);

        let (nonce, key) = match self.version {
            Version::V1 => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
            Version::V1Draft => (RETRY_INTEGRITY_NONCE_DRAFT, RETRY_INTEGRITY_KEY_DRAFT),
            _ => return false,
        };

        let (aad, tag) = pseudo_packet.split_at(tag_start);
        let mut plaintext = [];
        Aes128Gcm::new(&key)
            .decrypt_in_place(&mut plaintext, &nonce, aad, tag)
            .is_ok()
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.inner
            .export_keying_material(output, label, Some(context))
            .map(|_| ())
            .map_err(|_| ExportKeyingMaterialError)
    }
}

const RETRY_INTEGRITY_KEY_DRAFT: [u8; 16] = [
    0xcc, 0xce, 0x18, 0x7e, 0xd0, 0x9a, 0x09, 0xd0, 0x57, 0x28, 0x15, 0x5a, 0x6c, 0xb9, 0x6b, 0xe1,
];
const RETRY_INTEGRITY_NONCE_DRAFT: [u8; 12] = [0xe5, 0x49, 0x30, 0xf9, 0x7f, 0x21, 0x36, 0xf0, 0x53, 0x0a, 0x8c, 0x1c];
const RETRY_INTEGRITY_KEY_V1: [u8; 16] = [
    0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e,
];
const RETRY_INTEGRITY_NONCE_V1: [u8; 12] = [0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb];

/// The stateless-reset HMAC key used by the QUIC endpoint.
///
/// Quinn only provides this through its `ring`/`aws-lc-rs` features, so the
/// stdx client supplies its own SHA-256 HMAC implementation.
pub(crate) struct ResetKey {
    key: [u8; 32],
}

impl ResetKey {
    pub(crate) fn new() -> Result<Self, String> {
        let mut key = [0u8; 32];
        SystemRng
            .try_fill_bytes(&mut key)
            .map_err(|error| format!("failed to obtain system entropy: {error}"))?;
        Ok(ResetKey {
            key,
        })
    }
}

impl HmacKey for ResetKey {
    fn sign(&self, data: &[u8], signature_out: &mut [u8]) {
        let tag = ::crypto::hmac::Hmac::<::crypto::sha2::Sha256>::mac(&self.key, data);
        let tag = tag.as_ref();
        signature_out[..tag.len()].copy_from_slice(tag);
    }

    fn signature_len(&self) -> usize {
        32
    }

    fn verify(&self, data: &[u8], signature: &[u8]) -> Result<(), CryptoError> {
        let tag = ::crypto::hmac::Hmac::<::crypto::sha2::Sha256>::mac(&self.key, data);
        if constant_time_eq::constant_time_eq(tag.as_ref(), signature) {
            Ok(())
        } else {
            Err(CryptoError)
        }
    }
}

/// A header-protection key wrapper.
///
/// The orphan rule prevents implementing quinn's `HeaderKey` directly for
/// `Box<dyn rustls::quic::HeaderProtectionKey>`, so a local newtype is used.
struct HeaderKeyBox(Box<dyn HeaderProtectionKey>);

impl HeaderKey for HeaderKeyBox {
    fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = Ord::min(pn_offset + 3, rest.len());
        self.0
            .decrypt_in_place(&sample[..self.0.sample_len()], &mut first[0], &mut rest[pn_offset - 1..pn_end])
            .expect("QUIC header protection sample is valid");
    }

    fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = Ord::min(pn_offset + 3, rest.len());
        self.0
            .encrypt_in_place(&sample[..self.0.sample_len()], &mut first[0], &mut rest[pn_offset - 1..pn_end])
            .expect("QUIC header protection sample is valid");
    }

    fn sample_size(&self) -> usize {
        self.0.sample_len()
    }
}

/// A packet-protection key wrapper (again, for the orphan rule).
struct PacketKeyBox(Box<dyn PacketKey>);

impl crypto::PacketKey for PacketKeyBox {
    fn encrypt(&self, packet: u64, buf: &mut [u8], header_len: usize) {
        let (header, payload_tag) = buf.split_at_mut(header_len);
        let (payload, tag_storage) = payload_tag.split_at_mut(payload_tag.len() - self.0.tag_len());
        let tag = self
            .0
            .encrypt_in_place(packet, &*header, payload)
            .expect("QUIC packet encryption is valid");
        tag_storage.copy_from_slice(tag.as_ref());
    }

    fn decrypt(&self, packet: u64, header: &[u8], payload: &mut BytesMut) -> Result<(), CryptoError> {
        let plaintext = self
            .0
            .decrypt_in_place(packet, header, payload.as_mut())
            .map_err(|_| CryptoError)?;
        let plaintext_len = plaintext.len();
        payload.truncate(plaintext_len);
        Ok(())
    }

    fn tag_len(&self) -> usize {
        self.0.tag_len()
    }

    fn confidentiality_limit(&self) -> u64 {
        self.0.confidentiality_limit()
    }

    fn integrity_limit(&self) -> u64 {
        self.0.integrity_limit()
    }
}

fn to_vec(params: &TransportParameters) -> Vec<u8> {
    let mut bytes = Vec::new();
    params.write(&mut bytes);
    bytes
}

fn initial_keys(version: Version, dst_cid: ConnectionId, side: Side, suite: &Suite) -> Keys {
    let side = match side {
        Side::Client => rustls::Side::Client,
        Side::Server => rustls::Side::Server,
    };
    let keys = suite.keys(&dst_cid, side, version);
    Keys {
        header: KeyPair {
            local: Box::new(HeaderKeyBox(keys.local.header)),
            remote: Box::new(HeaderKeyBox(keys.remote.header)),
        },
        packet: KeyPair {
            local: Box::new(PacketKeyBox(keys.local.packet)),
            remote: Box::new(PacketKeyBox(keys.remote.packet)),
        },
    }
}

fn interpret_version(version: u32) -> Result<Version, UnsupportedVersion> {
    match version {
        0xff00_001d..=0xff00_0020 => Ok(Version::V1Draft),
        0x0000_0001 | 0xff00_0021..=0xff00_0022 => Ok(Version::V1),
        _ => Err(UnsupportedVersion),
    }
}

#[allow(dead_code)]
fn _assert_client_config_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<QuicClientConfig>();
    assert_send_sync::<QuicServerConfig>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_integrity_tag_round_trips() {
        let cipher = Aes128Gcm::new(&RETRY_INTEGRITY_KEY_V1);
        let aad = b"retry pseudo packet";
        let mut empty = [];
        let tag = cipher
            .encrypt_in_place(&mut empty, &RETRY_INTEGRITY_NONCE_V1, aad)
            .unwrap();

        let mut plaintext = [];
        assert!(
            cipher
                .decrypt_in_place(&mut plaintext, &RETRY_INTEGRITY_NONCE_V1, aad, tag.as_ref())
                .is_ok()
        );

        let mut bad = [];
        let mut flipped = [0u8; 16];
        flipped.copy_from_slice(tag.as_ref());
        flipped[0] ^= 1;
        assert!(
            cipher
                .decrypt_in_place(&mut bad, &RETRY_INTEGRITY_NONCE_V1, aad, &flipped)
                .is_err()
        );
    }

    #[test]
    fn stateless_reset_key_round_trips() {
        let key = ResetKey::new().unwrap();
        let mut signature = [0u8; 32];
        key.sign(b"reset token", &mut signature);
        assert!(key.verify(b"reset token", &signature).is_ok());

        signature[0] ^= 1;
        assert!(key.verify(b"reset token", &signature).is_err());
    }
}
