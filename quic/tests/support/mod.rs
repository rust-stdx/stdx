//! Deterministic crypto and packet builders for stateful protocol tests.
//!
//! The identities are not secure; they only remove TLS/AEAD from tests that
//! exercise packet handling, frame validation, and flow control.

#![allow(dead_code)]

use std::{net::SocketAddr, sync::Arc};

use bytes::{Bytes, BytesMut};
use quic::protocol::{
    ConnectionId, Side,
    config::{ClientConfig, EndpointConfig, ServerConfig, TransportConfig},
    connection::Connection,
    crypto::{
        ClientConfig as ClientConfigTrait, ConnectError, CryptoError, HandshakeData, HeaderKey, KeyChange, KeyPair,
        Keys, PacketKey, ServerConfig as ServerConfigTrait, Session, UnsupportedVersion,
    },
    error::TransportError,
    packet::{PacketType, encode_long_header},
    random::RandomSource,
    time::Instant,
    transport_params::TransportParameters,
    varint::VarInt,
    version::Version,
};

/// A packet key that leaves payloads unchanged.
pub struct TestPacketKey;

impl PacketKey for TestPacketKey {
    fn encrypt(&self, _packet_number: u64, _header: &[u8], _payload: &mut [u8]) -> Result<[u8; 16], CryptoError> {
        Ok([0; 16])
    }

    fn decrypt(&self, _packet_number: u64, _header: &[u8], payload: &mut [u8]) -> Result<usize, CryptoError> {
        Ok(payload.len().saturating_sub(16))
    }

    fn tag_len(&self) -> usize {
        16
    }

    fn confidentiality_limit(&self) -> u64 {
        u64::MAX
    }

    fn integrity_limit(&self) -> u64 {
        u64::MAX
    }
}

/// A header key that does not apply header protection.
pub struct TestHeaderKey;

impl HeaderKey for TestHeaderKey {
    fn decrypt(&self, _pn_offset: usize, _packet: &mut [u8]) -> Result<(), CryptoError> {
        Ok(())
    }

    fn encrypt(&self, _pn_offset: usize, _packet: &mut [u8]) -> Result<(), CryptoError> {
        Ok(())
    }

    fn sample_len(&self) -> usize {
        16
    }
}

/// Returns identity keys for both directions.
pub fn test_keys() -> Keys {
    Keys {
        header: KeyPair {
            local: Box::new(TestHeaderKey),
            remote: Box::new(TestHeaderKey),
        },
        packet: KeyPair {
            local: Box::new(TestPacketKey),
            remote: Box::new(TestPacketKey),
        },
    }
}

/// A fake TLS session that emits one byte of pseudo-CRYPTO data.
pub struct TestSession {
    wrote_initial: bool,
    handshaking: bool,
}

impl TestSession {
    /// Creates a session that stays in the handshaking state.
    pub fn handshaking() -> Self {
        Self {
            wrote_initial: false,
            handshaking: true,
        }
    }

    /// Creates a session that completes once the peer's CRYPTO is processed.
    pub fn completes() -> Self {
        Self {
            wrote_initial: false,
            handshaking: false,
        }
    }
}

impl Session for TestSession {
    fn initial_keys(&self, _dst_cid: &ConnectionId, _side: Side) -> Keys {
        test_keys()
    }

    fn handshake_data(&self) -> Option<HandshakeData> {
        None
    }

    fn is_handshaking(&self) -> bool {
        self.handshaking
    }

    fn read_handshake(
        &mut self,
        _space: quic::protocol::packet::SpaceId,
        _data: &[u8],
    ) -> Result<bool, TransportError> {
        Ok(false)
    }

    fn write_handshake(
        &mut self,
        space: quic::protocol::packet::SpaceId,
        out: &mut Vec<u8>,
    ) -> Result<Option<KeyChange>, TransportError> {
        if space == quic::protocol::packet::SpaceId::Initial && !self.wrote_initial {
            self.wrote_initial = true;
            out.push(0x01);
        }
        Ok(None)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        Ok(Some(TransportParameters::default()))
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
        None
    }

    fn is_valid_retry(&self, _orig_dst_cid: &ConnectionId, _header: &[u8], _payload: &[u8]) -> bool {
        true
    }

    fn export_keying_material(&self, _out: &mut [u8], _label: &[u8], _context: &[u8]) -> Result<(), TransportError> {
        Ok(())
    }
}

/// A fake server TLS configuration.
pub struct TestServerTls;

impl ServerConfigTrait for TestServerTls {
    fn initial_keys(&self, _version: u32, _dst_cid: &ConnectionId) -> Result<Keys, UnsupportedVersion> {
        Ok(test_keys())
    }

    fn retry_tag(&self, _version: u32, _orig_dst_cid: &ConnectionId, _packet: &[u8]) -> [u8; 16] {
        [0; 16]
    }

    fn start_session(&self, _version: u32, _transport_parameters: &[u8]) -> Result<Box<dyn Session>, TransportError> {
        Ok(Box::new(TestSession::handshaking()))
    }
}

/// A fake client TLS configuration.
pub struct TestClientTls;

impl ClientConfigTrait for TestClientTls {
    fn start_session(
        &self,
        _version: u32,
        _server_name: &str,
        _transport_parameters: &[u8],
    ) -> Result<Box<dyn Session>, ConnectError> {
        Ok(Box::new(TestSession::handshaking()))
    }
}

/// Builds a deterministic server connection.
pub fn server_connection(remote: SocketAddr, local_cid: ConnectionId, remote_cid: ConnectionId) -> Connection {
    let mut conn = Connection::new_server(
        Instant::ZERO,
        remote,
        Version::V1,
        local_cid.clone(),
        remote_cid,
        local_cid,
        Box::new(TestSession::handshaking()),
        Arc::new(TransportConfig::default()),
        None,
        true,
        [0; 16],
        &mut quic::SystemRandom::new(),
    )
    .expect("server connection");
    conn.install_initial_keys(test_keys());
    conn
}

/// Builds a deterministic client connection.
pub fn client_connection(remote: SocketAddr) -> Connection {
    let config = Arc::new(ClientConfig::new(Arc::new(TestClientTls)));
    Connection::new_client(
        Instant::ZERO,
        remote,
        "example.com",
        config,
        &EndpointConfig::default(),
        &mut quic::SystemRandom::new(),
    )
    .expect("client connection")
}

/// Returns the next datagram produced by a connection.
pub fn next_datagram(connection: &mut Connection, now: Instant) -> Option<Bytes> {
    let mut buf = vec![0u8; 1500];
    let transmit = connection.poll_transmit(now, &mut buf)?;
    Some(Bytes::copy_from_slice(&buf[..transmit.len]))
}

/// Builds an Initial datagram with `payload` as its plaintext frame bytes.
pub fn initial_datagram(dcid: &ConnectionId, scid: &ConnectionId, payload: &[u8]) -> Bytes {
    let mut out = Vec::new();
    encode_long_header(&mut out, Version::V1, PacketType::Initial, 0, dcid, scid);
    VarInt::from_u64_saturating(0).encode(&mut out); // token
    let pn_len = 1;
    let mut body = payload.to_vec();
    let minimum = 1200usize;
    let header_and_tag = out.len() + 2 + pn_len + 16;
    if header_and_tag + body.len() < minimum {
        body.resize(minimum - header_and_tag, 0);
    }
    let length = pn_len + body.len() + 16;
    VarInt::from_u64_saturating(length as u64).encode(&mut out);
    out.push(0); // packet number
    out.extend_from_slice(&body);
    out.extend_from_slice(&[0; 16]);
    Bytes::from(out)
}

/// A server config for `Endpoint` tests.
pub fn server_config() -> Arc<ServerConfig> {
    Arc::new(ServerConfig::new(Arc::new(TestServerTls)))
}

/// Returns a fixed 8-byte connection ID.
pub fn cid(byte: u8) -> ConnectionId {
    ConnectionId::new(&[byte; 8]).expect("valid CID")
}

/// Collects all datagrams a connection wants to send at `now`.
pub fn drain(connection: &mut Connection, now: Instant) -> Vec<Bytes> {
    let mut out = Vec::new();
    while let Some(data) = next_datagram(connection, now) {
        out.push(data);
        if out.len() >= 64 {
            break;
        }
    }
    out
}

/// Drains endpoint-generated datagrams into a buffer.
pub fn endpoint_datagrams(endpoint: &mut quic::protocol::endpoint::Endpoint, now: Instant) -> Vec<Bytes> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1500];
    while let Some(transmit) = endpoint.poll_transmit(now, &mut buf) {
        out.push(Bytes::copy_from_slice(&buf[..transmit.len]));
        if out.len() >= 64 {
            break;
        }
    }
    out
}

/// Pumps a datagram into a connection using the same address it was created
/// for.
pub fn feed(connection: &mut Connection, remote: SocketAddr, data: &[u8], now: Instant) {
    connection.on_datagram(now, remote, Bytes::copy_from_slice(data));
}

/// Returns `BytesMut` so callers can mutate a datagram in place.
pub fn mutable(data: &[u8]) -> BytesMut {
    BytesMut::from(data)
}

/// Silences unused-import warnings in configurations that do not use RNG.
pub fn _rng_marker(_: &mut dyn RandomSource) {}
