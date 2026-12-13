//! rustls-backed QUIC TLS adapter.
//!
//! The adapter implements [`crate::protocol::crypto::Session`], [`crate::protocol::crypto::ClientConfig`], and
//! [`crate::protocol::crypto::ServerConfig`] using `rustls`'s QUIC API. It supports QUIC v1 and
//! v2 and all TLS 1.3 cipher suites provided by the caller's rustls provider.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::any::Any;

use ::crypto::{Aead, aes::Aes128Gcm};
use rustls::quic::{
    self as rq, HeaderProtectionKey as RustlsHeaderKey, KeyChange as RustlsKeyChange, PacketKey as RustlsPacketKey,
    Secrets, Suite, Version as RustlsVersion,
};

use crate::protocol::{
    Side,
    cid::ConnectionId,
    crypto::{
        ClientConfig, ConnectError, CryptoError, HandshakeData, HeaderKey, KeyChange, KeyPair, Keys, NextKeys,
        PacketKey, ServerConfig, Session, UnsupportedVersion, tls_transport_error,
    },
    error::{TransportError, TransportErrorCode},
    packet::SpaceId,
    transport_params::TransportParameters,
};

const RETRY_INTEGRITY_KEY_V1: [u8; 16] = [
    0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e,
];
const RETRY_INTEGRITY_NONCE_V1: [u8; 12] = [0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb];
const RETRY_INTEGRITY_KEY_V2: [u8; 16] = [
    0x8f, 0xb4, 0xb0, 0x1b, 0x56, 0xac, 0x48, 0xe2, 0x60, 0xfb, 0xcb, 0xce, 0xad, 0x7c, 0xcc, 0x92,
];
const RETRY_INTEGRITY_NONCE_V2: [u8; 12] = [0xd8, 0x69, 0x69, 0xbc, 0x2d, 0x7c, 0x6d, 0x99, 0x90, 0xef, 0xb0, 0x4a];

/// A rustls QUIC client configuration.
pub struct ClientConfigImpl {
    inner: Arc<rustls::ClientConfig>,
    initial: Suite,
}

impl ClientConfigImpl {
    /// Wraps a rustls client configuration.
    ///
    /// TLS 1.3 and a QUIC-compatible cipher suite must be enabled, and the
    /// ALPN list must contain the application protocols this endpoint uses.
    pub fn new(inner: Arc<rustls::ClientConfig>) -> Result<Self, rustls::Error> {
        let initial = inner.check_quic()?;
        Ok(Self {
            inner,
            initial,
        })
    }

    /// Returns the wrapped configuration.
    pub fn inner(&self) -> &Arc<rustls::ClientConfig> {
        &self.inner
    }
}

impl core::fmt::Debug for ClientConfigImpl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ClientConfigImpl")
    }
}

impl ClientConfig for ClientConfigImpl {
    fn start_session(
        &self,
        version: u32,
        server_name: &str,
        transport_parameters: &[u8],
    ) -> Result<Box<dyn Session>, ConnectError> {
        let version = interpret_version(version).map_err(|_| ConnectError::UnsupportedVersion)?;
        let server_name = match server_name.parse::<std::net::IpAddr>() {
            Ok(ip) => rustls::pki_types::ServerName::IpAddress(ip.into()),
            Err(_) => rustls::pki_types::ServerName::try_from(server_name)
                .map_err(|_| ConnectError::InvalidServerName(server_name.into()))?
                .to_owned(),
        };
        let connection = rustls::quic::ClientConnection::new(
            self.inner.clone(),
            version,
            server_name,
            transport_parameters.to_vec(),
        )
        .map_err(|error| ConnectError::Tls(error.to_string()))?;
        Ok(Box::new(TlsSession {
            version,
            got_handshake_data: false,
            next_secrets: None,
            inner: rustls::quic::Connection::Client(connection),
            suite: self.initial,
            write_space: SpaceId::Initial,
        }))
    }
}

/// A rustls QUIC server configuration.
pub struct ServerConfigImpl {
    inner: Arc<rustls::ServerConfig>,
    initial: Suite,
}

impl ServerConfigImpl {
    /// Wraps a rustls server configuration.
    ///
    /// TLS 1.3 must be enabled and the ALPN list must contain the application
    /// protocols this endpoint serves.
    pub fn new(inner: Arc<rustls::ServerConfig>) -> Result<Self, rustls::Error> {
        let initial = inner.quic_initial_suite()?;
        Ok(Self {
            inner,
            initial,
        })
    }

    /// Returns the wrapped configuration.
    pub fn inner(&self) -> &Arc<rustls::ServerConfig> {
        &self.inner
    }
}

impl core::fmt::Debug for ServerConfigImpl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ServerConfigImpl")
    }
}

impl ServerConfig for ServerConfigImpl {
    fn initial_keys(&self, version: u32, dst_cid: &ConnectionId) -> Result<Keys, UnsupportedVersion> {
        let version = interpret_version(version)?;
        Ok(initial_keys(version, dst_cid.clone(), Side::Server, &self.initial))
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
        let version = interpret_version(version).unwrap_or(RustlsVersion::V1);
        retry_tag(version, orig_dst_cid, packet)
    }

    fn start_session(&self, version: u32, transport_parameters: &[u8]) -> Result<Box<dyn Session>, TransportError> {
        let version = interpret_version(version)
            .map_err(|_| TransportError::new(TransportErrorCode::INTERNAL_ERROR, "unsupported QUIC version"))?;
        let connection =
            rustls::quic::ServerConnection::new(self.inner.clone(), version, transport_parameters.to_vec())
                .map_err(|error| TransportError::new(TransportErrorCode::INTERNAL_ERROR, error.to_string()))?;
        Ok(Box::new(TlsSession {
            version,
            got_handshake_data: false,
            next_secrets: None,
            inner: rustls::quic::Connection::Server(connection),
            suite: self.initial,
            write_space: SpaceId::Initial,
        }))
    }
}

struct TlsSession {
    version: RustlsVersion,
    got_handshake_data: bool,
    next_secrets: Option<Secrets>,
    inner: rustls::quic::Connection,
    suite: Suite,
    write_space: SpaceId,
}

impl Session for TlsSession {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        initial_keys(self.version, dst_cid.clone(), side, &self.suite)
    }

    fn handshake_data(&self) -> Option<HandshakeData> {
        if !self.got_handshake_data {
            return None;
        }
        let (server_name, peer_certificate) = match &self.inner {
            rustls::quic::Connection::Server(session) => {
                (session.server_name().map(String::from), session.peer_certificates().is_some())
            }
            rustls::quic::Connection::Client(_) => (None, false),
        };
        Some(HandshakeData {
            protocol: self.inner.alpn_protocol().map(Vec::from),
            server_name,
            peer_certificate,
        })
    }

    fn is_handshaking(&self) -> bool {
        self.inner.is_handshaking()
    }

    fn read_handshake(&mut self, space: SpaceId, data: &[u8]) -> Result<bool, TransportError> {
        self.inner
            .read_hs_in_space(data, convert_space(space))
            .map_err(|error| {
                if let Some(alert) = self.inner.alert() {
                    TransportError::new(TransportErrorCode::crypto(alert.into()), error.to_string())
                } else {
                    tls_transport_error(format!("TLS error: {error}"))
                }
            })?;

        if !self.got_handshake_data {
            let have_server_name = match &self.inner {
                rustls::quic::Connection::Server(session) => session.server_name().is_some(),
                rustls::quic::Connection::Client(_) => false,
            };
            if self.inner.alpn_protocol().is_some() || have_server_name || !self.is_handshaking() {
                self.got_handshake_data = true;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn write_handshake(&mut self, space: SpaceId, out: &mut Vec<u8>) -> Result<Option<KeyChange>, TransportError> {
        let change = self.inner.write_hs(out);
        match change {
            Some(RustlsKeyChange::Handshake {
                keys,
            }) => {
                self.write_space = SpaceId::Handshake;
                Ok(Some(KeyChange {
                    keys: convert_keys(keys),
                    next: None,
                }))
            }
            Some(RustlsKeyChange::OneRtt {
                keys,
                next,
            }) => {
                self.write_space = SpaceId::Data;
                self.next_secrets = Some(next);
                Ok(Some(KeyChange {
                    keys: convert_keys(keys),
                    next: None,
                }))
            }
            None => {
                self.write_space = space;
                Ok(None)
            }
        }
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        match self.inner.quic_transport_parameters() {
            None => Ok(None),
            Some(bytes) => TransportParameters::decode(bytes).map(Some),
        }
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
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
        let (nonce, key) = match self.version {
            RustlsVersion::V1 => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
            RustlsVersion::V2 => (RETRY_INTEGRITY_NONCE_V2, RETRY_INTEGRITY_KEY_V2),
            _ => return false,
        };
        let mut pseudo = Vec::with_capacity(1 + orig_dst_cid.len() + header.len() + payload.len());
        pseudo.push(orig_dst_cid.len() as u8);
        pseudo.extend_from_slice(orig_dst_cid.as_bytes());
        pseudo.extend_from_slice(header);
        let tag_offset = pseudo.len() + tag_start;
        pseudo.extend_from_slice(payload);
        let (aad, tag) = pseudo.split_at(tag_offset);
        let mut plaintext = [];
        Aes128Gcm::new(&key)
            .decrypt_in_place(&mut plaintext, &nonce, aad, tag)
            .is_ok()
    }

    fn export_keying_material(&self, out: &mut [u8], label: &[u8], context: &[u8]) -> Result<(), TransportError> {
        self.inner
            .export_keying_material(out, label, Some(context))
            .map(|_| ())
            .map_err(|error| tls_transport_error(error.to_string()))
    }
}

#[allow(dead_code)]
struct NextSecrets {
    inner: Secrets,
}

impl NextKeys for NextSecrets {
    fn next_packet_keys(&mut self) -> KeyPair<Box<dyn PacketKey>> {
        let keys = self.inner.next_packet_keys();
        KeyPair {
            local: Box::new(PacketKeyBox(keys.local)),
            remote: Box::new(PacketKeyBox(keys.remote)),
        }
    }
}

struct HeaderKeyBox(Box<dyn RustlsHeaderKey>);

impl HeaderKey for HeaderKeyBox {
    fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) -> Result<(), CryptoError> {
        let sample_len = self.0.sample_len();
        let sample_start = pn_offset.checked_add(4).ok_or(CryptoError)?;
        let sample_end = sample_start.checked_add(sample_len).ok_or(CryptoError)?;
        if packet.len() < sample_end || pn_offset == 0 {
            return Err(CryptoError);
        }
        let (before_sample, after_sample) = packet.split_at_mut(sample_start);
        let sample = &after_sample[..sample_len];
        let (first, rest) = before_sample.split_at_mut(1);
        let packet_number = &mut rest[pn_offset - 1..];
        self.0
            .decrypt_in_place(sample, &mut first[0], packet_number)
            .map_err(|_| CryptoError)
    }

    fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) -> Result<(), CryptoError> {
        let sample_len = self.0.sample_len();
        let sample_start = pn_offset.checked_add(4).ok_or(CryptoError)?;
        let sample_end = sample_start.checked_add(sample_len).ok_or(CryptoError)?;
        if packet.len() < sample_end || pn_offset == 0 {
            return Err(CryptoError);
        }
        let (before_sample, after_sample) = packet.split_at_mut(sample_start);
        let sample = &after_sample[..sample_len];
        let (first, rest) = before_sample.split_at_mut(1);
        let packet_number = &mut rest[pn_offset - 1..];
        self.0
            .encrypt_in_place(sample, &mut first[0], packet_number)
            .map_err(|_| CryptoError)
    }

    fn sample_len(&self) -> usize {
        self.0.sample_len()
    }
}

struct PacketKeyBox(Box<dyn RustlsPacketKey>);

impl PacketKey for PacketKeyBox {
    fn encrypt(&self, packet_number: u64, header: &[u8], payload: &mut [u8]) -> Result<[u8; 16], CryptoError> {
        let tag = self
            .inner()
            .encrypt_in_place(packet_number, header, payload)
            .map_err(|_| CryptoError)?;
        let mut out = [0u8; 16];
        out.copy_from_slice(tag.as_ref());
        Ok(out)
    }

    fn decrypt(&self, packet_number: u64, header: &[u8], payload: &mut [u8]) -> Result<usize, CryptoError> {
        let plaintext = self
            .inner()
            .decrypt_in_place(packet_number, header, payload)
            .map_err(|_| CryptoError)?;
        Ok(plaintext.len())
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

impl PacketKeyBox {
    fn inner(&self) -> &dyn RustlsPacketKey {
        &*self.0
    }
}

fn convert_keys(keys: rq::Keys) -> Keys {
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

fn initial_keys(version: RustlsVersion, dst_cid: ConnectionId, side: Side, suite: &Suite) -> Keys {
    let side = match side {
        Side::Client => rustls::Side::Client,
        Side::Server => rustls::Side::Server,
    };
    convert_keys(suite.keys(dst_cid.as_bytes(), side, version))
}

fn retry_tag(version: RustlsVersion, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
    let (nonce, key) = match version {
        RustlsVersion::V2 => (RETRY_INTEGRITY_NONCE_V2, RETRY_INTEGRITY_KEY_V2),
        _ => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
    };
    let mut pseudo = Vec::with_capacity(1 + orig_dst_cid.len() + packet.len());
    pseudo.push(orig_dst_cid.len() as u8);
    pseudo.extend_from_slice(orig_dst_cid.as_bytes());
    pseudo.extend_from_slice(packet);
    let cipher = Aes128Gcm::new(&key);
    let mut empty = [];
    let tag = cipher
        .encrypt_in_place(&mut empty, &nonce, &pseudo)
        .expect("AES-GCM encryption cannot fail for an empty buffer");
    let mut out = [0u8; 16];
    out.copy_from_slice(tag.as_ref());
    out
}

fn interpret_version(version: u32) -> Result<RustlsVersion, UnsupportedVersion> {
    match version {
        0x0000_0001 => Ok(RustlsVersion::V1),
        0x6b33_43cf => Ok(RustlsVersion::V2),
        0xff00_001d..=0xff00_0022 => Ok(RustlsVersion::V1Draft),
        _ => Err(UnsupportedVersion),
    }
}

fn convert_space(space: SpaceId) -> rustls::quic::Space {
    match space {
        SpaceId::Initial => rustls::quic::Space::Initial,
        SpaceId::Handshake => rustls::quic::Space::Handshake,
        SpaceId::Data => rustls::quic::Space::ApplicationData,
    }
}

/// Returns the RFC 9001 Retry integrity tag for tests and server use.
pub fn retry_integrity_tag(version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
    let version = interpret_version(version).unwrap_or(RustlsVersion::V1);
    retry_tag(version, orig_dst_cid, packet)
}

/// Returns the handshake data as a boxed `Any` for compatibility with the
/// async facade.
pub fn boxed_handshake_data(data: HandshakeData) -> Box<dyn Any + Send + Sync> {
    Box::new(data)
}
