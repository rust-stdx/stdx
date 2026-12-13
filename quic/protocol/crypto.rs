//! QUIC packet protection and TLS session traits (RFC 9001).

use alloc::{boxed::Box, string::String, vec::Vec};
use core::fmt;

use crate::protocol::{
    Side,
    cid::ConnectionId,
    error::{TransportError, TransportErrorCode},
    packet::SpaceId,
    transport_params::TransportParameters,
};

/// A packet-protection failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CryptoError;

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("packet protection failed")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for CryptoError {}

/// A key that protects a packet header.
pub trait HeaderKey: Send + Sync {
    /// Removes header protection in place.
    fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) -> Result<(), CryptoError>;
    /// Applies header protection in place.
    fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) -> Result<(), CryptoError>;
    /// Returns the required sample length.
    fn sample_len(&self) -> usize;
}

/// A key that protects a packet payload.
pub trait PacketKey: Send + Sync {
    /// Encrypts `payload` in place, returning the 16-byte authentication tag.
    fn encrypt(&self, packet_number: u64, header: &[u8], payload: &mut [u8]) -> Result<[u8; 16], CryptoError>;

    /// Decrypts `payload` in place, returning the plaintext length.
    fn decrypt(&self, packet_number: u64, header: &[u8], payload: &mut [u8]) -> Result<usize, CryptoError>;

    /// Returns the authentication tag length.
    fn tag_len(&self) -> usize;

    /// Returns the AEAD confidentiality limit.
    fn confidentiality_limit(&self) -> u64;

    /// Returns the AEAD integrity limit.
    fn integrity_limit(&self) -> u64;
}

/// A pair of local and remote keys.
pub struct KeyPair<T> {
    /// Keys used for outgoing packets.
    pub local: T,
    /// Keys used for incoming packets.
    pub remote: T,
}

/// Header and packet protection keys for one direction at one encryption
/// level.
pub struct Keys {
    /// Header protection keys.
    pub header: KeyPair<Box<dyn HeaderKey>>,
    /// Payload protection keys.
    pub packet: KeyPair<Box<dyn PacketKey>>,
}

impl fmt::Debug for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Keys { .. }")
    }
}

/// Derives the next set of 1-RTT packet keys after a key update.
pub trait NextKeys: Send {
    /// Returns the next packet keys.
    fn next_packet_keys(&mut self) -> KeyPair<Box<dyn PacketKey>>;
}

/// The result of advancing the TLS handshake.
pub struct KeyChange {
    /// The newly available keys.
    pub keys: Keys,
    /// Secrets for the next 1-RTT key update, if this was a 1-RTT change.
    pub next: Option<Box<dyn NextKeys>>,
}

/// Information exposed after the TLS handshake.
#[derive(Debug, Clone, Default)]
pub struct HandshakeData {
    /// The negotiated ALPN protocol.
    pub protocol: Option<Vec<u8>>,
    /// The SNI server name.
    pub server_name: Option<String>,
    /// Whether the peer presented a certificate.
    pub peer_certificate: bool,
}

/// A TLS session bound to a QUIC connection.
pub trait Session: Send {
    /// Derives Initial keys from the destination connection ID.
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys;

    /// Returns the handshake data once it is available.
    fn handshake_data(&self) -> Option<HandshakeData>;

    /// Returns whether the handshake is still in progress.
    fn is_handshaking(&self) -> bool;

    /// Feeds CRYPTO data at `space` to TLS. Returns `true` when handshake data
    /// became available.
    fn read_handshake(&mut self, space: SpaceId, data: &[u8]) -> Result<bool, TransportError>;

    /// Writes pending handshake data at `space`, returning new keys if the
    /// encryption level changed.
    fn write_handshake(&mut self, space: SpaceId, out: &mut Vec<u8>) -> Result<Option<KeyChange>, TransportError>;

    /// Returns the peer's transport parameters once TLS has received them.
    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError>;

    /// Returns the next 1-RTT packet keys for a key update.
    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>>;

    /// Validates a Retry integrity tag.
    fn is_valid_retry(&self, orig_dst_cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool;

    /// Exports keying material.
    fn export_keying_material(&self, out: &mut [u8], label: &[u8], context: &[u8]) -> Result<(), TransportError>;
}

/// A client TLS configuration.
pub trait ClientConfig: Send + Sync {
    /// Starts a client session for `server_name`.
    fn start_session(
        &self,
        version: u32,
        server_name: &str,
        transport_parameters: &[u8],
    ) -> Result<Box<dyn Session>, ConnectError>;
}

/// A server TLS configuration.
pub trait ServerConfig: Send + Sync {
    /// Derives Initial keys before a TLS session exists.
    fn initial_keys(&self, version: u32, dst_cid: &ConnectionId) -> Result<Keys, UnsupportedVersion>;

    /// Computes a Retry integrity tag.
    fn retry_tag(&self, version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16];

    /// Starts a server session.
    fn start_session(&self, version: u32, transport_parameters: &[u8]) -> Result<Box<dyn Session>, TransportError>;
}

/// An unsupported QUIC/TLS version combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedVersion;

impl fmt::Display for UnsupportedVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unsupported QUIC version")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for UnsupportedVersion {}

/// A connection-establishment failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// The server name is invalid.
    InvalidServerName(String),
    /// The TLS configuration does not support QUIC.
    UnsupportedVersion,
    /// TLS failed to start.
    Tls(String),
    /// Too many connections are open.
    TooManyConnections,
    /// The endpoint is closed.
    Closed,
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidServerName(name) => write!(f, "invalid server name: {name}"),
            Self::UnsupportedVersion => f.write_str("unsupported QUIC version"),
            Self::Tls(reason) => write!(f, "TLS error: {reason}"),
            Self::TooManyConnections => f.write_str("too many connections"),
            Self::Closed => f.write_str("endpoint is closed"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ConnectError {}

/// Converts a TLS failure into a transport error with the RFC 9001 alert
/// mapping.
pub fn tls_transport_error(reason: impl Into<String>) -> TransportError {
    TransportError::new(TransportErrorCode::PROTOCOL_VIOLATION, reason)
}
