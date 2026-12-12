//! Connection, transport, and endpoint configuration.

use alloc::{sync::Arc, vec::Vec};
use core::time::Duration;

use crate::proto::{
    cid::{DEFAULT_CID_LEN, MAX_CID_LEN},
    crypto,
    packet::SpaceId,
    token::{ResetKey, TokenKey},
    varint::VarInt,
    version::{VERSION_1, VERSION_2, Version},
};

/// An idle timeout value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleTimeout(Duration);

impl IdleTimeout {
    /// Creates an idle timeout. Zero is rejected.
    pub fn new(duration: Duration) -> Result<Self, IdleTimeoutError> {
        if duration.is_zero() {
            Err(IdleTimeoutError)
        } else {
            Ok(Self(duration))
        }
    }

    /// Returns the duration.
    pub const fn into_inner(self) -> Duration {
        self.0
    }
}

impl TryFrom<Duration> for IdleTimeout {
    type Error = IdleTimeoutError;

    fn try_from(value: Duration) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

/// An invalid idle timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleTimeoutError;

impl core::fmt::Display for IdleTimeoutError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("idle timeout must be non-zero")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for IdleTimeoutError {}

/// Transport parameters and local limits.
#[derive(Debug, Clone)]
pub struct TransportConfig {
    /// Maximum idle timeout; `None` disables it.
    pub max_idle_timeout: Option<Duration>,
    /// Keep-alive interval; `None` disables keep-alives.
    pub keep_alive_interval: Option<Duration>,
    /// Initial maximum number of peer-initiated bidirectional streams.
    pub max_concurrent_bidi_streams: u64,
    /// Initial maximum number of peer-initiated unidirectional streams.
    pub max_concurrent_uni_streams: u64,
    /// Initial connection-level receive window.
    pub receive_window: u64,
    /// Initial per-stream receive window.
    pub stream_receive_window: u64,
    /// Connection-level send window.
    pub send_window: u64,
    /// Per-stream send buffer cap.
    pub send_buffer_size: usize,
    /// DATAGRAM receive buffer cap in bytes; `None` disables DATAGRAM.
    pub datagram_receive_buffer_size: Option<usize>,
    /// DATAGRAM send buffer cap in bytes.
    pub datagram_send_buffer_size: usize,
    /// Maximum UDP payload size advertised to the peer.
    pub max_udp_payload_size: u16,
    /// ACK delay exponent.
    pub ack_delay_exponent: u8,
    /// Maximum ACK delay.
    pub max_ack_delay: Duration,
    /// Active connection ID limit.
    pub active_connection_id_limit: u64,
    /// Maximum number of buffered stream reassembly chunks.
    pub stream_reassembly_chunks: usize,
    /// Maximum out-of-order CRYPTO bytes.
    pub crypto_buffer_size: usize,
    /// Maximum number of CRYPTO chunks.
    pub crypto_buffer_chunks: usize,
    /// Whether to enable the GREASE QUIC bit.
    pub grease_quic_bit: bool,
    /// Congestion algorithm.
    pub congestion: CongestionAlgorithm,
    /// Whether to enable NAT rebinding path validation.
    pub enable_migration: bool,
    /// Maximum number of outstanding path challenges.
    pub max_path_challenges: usize,
    /// Server preferred address advertised during the handshake.
    pub preferred_address: Option<crate::proto::transport_params::PreferredAddress>,
    /// Whether a client should validate and use the server's preferred address.
    pub use_preferred_address: bool,
}

/// The congestion-control algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionAlgorithm {
    /// NewReno (default).
    NewReno,
    /// CUBIC (RFC 9438).
    Cubic,
    /// A fixed window (testing and trusted networks).
    FixedWindow,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_idle_timeout: Some(Duration::from_secs(30)),
            keep_alive_interval: None,
            max_concurrent_bidi_streams: 100,
            max_concurrent_uni_streams: 8,
            receive_window: 1024 * 1024,
            stream_receive_window: 128 * 1024,
            send_window: 1024 * 1024,
            send_buffer_size: 256 * 1024,
            datagram_receive_buffer_size: Some(64 * 1024),
            datagram_send_buffer_size: 64 * 1024,
            max_udp_payload_size: 1200,
            ack_delay_exponent: 3,
            max_ack_delay: Duration::from_millis(25),
            active_connection_id_limit: 4,
            stream_reassembly_chunks: 256,
            crypto_buffer_size: 512 * 1024,
            crypto_buffer_chunks: 256,
            grease_quic_bit: false,
            congestion: CongestionAlgorithm::NewReno,
            enable_migration: true,
            max_path_challenges: 16,
            preferred_address: None,
            use_preferred_address: true,
        }
    }
}

impl TransportConfig {
    /// Sets the maximum idle timeout.
    pub fn max_idle_timeout(&mut self, value: Option<IdleTimeout>) {
        self.max_idle_timeout = value.map(IdleTimeout::into_inner);
    }

    /// Sets the keep-alive interval.
    pub fn keep_alive_interval(&mut self, value: Option<Duration>) {
        self.keep_alive_interval = value;
    }

    /// Sets the DATAGRAM receive buffer, or disables DATAGRAM.
    pub fn datagram_receive_buffer_size(&mut self, value: Option<usize>) {
        self.datagram_receive_buffer_size = value;
    }

    /// Sets the initial bidirectional stream limit.
    pub fn max_concurrent_bidi_streams(&mut self, value: VarInt) {
        self.max_concurrent_bidi_streams = value.into_inner();
    }

    /// Sets the initial unidirectional stream limit.
    pub fn max_concurrent_uni_streams(&mut self, value: VarInt) {
        self.max_concurrent_uni_streams = value.into_inner();
    }

    /// Sets the connection receive window.
    pub fn receive_window(&mut self, value: VarInt) {
        self.receive_window = value.into_inner();
    }

    /// Sets the per-stream receive window.
    pub fn stream_receive_window(&mut self, value: VarInt) {
        self.stream_receive_window = value.into_inner();
    }

    /// Sets the connection send window.
    pub fn send_window(&mut self, value: u64) {
        self.send_window = value;
    }

    /// Sets the server preferred address advertised during the handshake.
    pub fn preferred_address(&mut self, value: Option<crate::proto::transport_params::PreferredAddress>) {
        self.preferred_address = value;
    }

    /// Enables or disables client use of the server's preferred address.
    pub fn use_preferred_address(&mut self, value: bool) {
        self.use_preferred_address = value;
    }
}

/// Endpoint-wide configuration.
#[derive(Debug, Clone)]
pub struct EndpointConfig {
    /// Locally chosen connection ID length (0..=20).
    pub cid_len: usize,
    /// Maximum number of live connections.
    pub max_connections: usize,
    /// Maximum number of pre-handshake connections.
    pub max_incoming: usize,
    /// Per-connection pre-handshake buffer cap.
    pub incoming_buffer_size: usize,
    /// Global pre-handshake buffer cap.
    pub incoming_buffer_size_total: usize,
    /// Stateless-reset key (server side).
    pub reset_key: Option<Arc<ResetKey>>,
    /// Address-validation token key (server side).
    pub token_key: Option<Arc<TokenKey>>,
    /// Whether to send Retry for unvalidated addresses.
    pub retry: bool,
    /// Supported QUIC versions, in preference order.
    pub supported_versions: Vec<u32>,
    /// Whether the fixed bit may be zero (GREASE).
    pub grease_quic_bit: bool,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self {
            cid_len: DEFAULT_CID_LEN,
            max_connections: 32_768,
            max_incoming: 1024,
            incoming_buffer_size: 64 * 1024,
            incoming_buffer_size_total: 8 * 1024 * 1024,
            reset_key: None,
            token_key: None,
            retry: false,
            supported_versions: alloc::vec![VERSION_1, VERSION_2],
            grease_quic_bit: false,
        }
    }
}

impl EndpointConfig {
    /// Creates an endpoint config with a stateless-reset key.
    pub fn new(reset_key: Arc<ResetKey>) -> Self {
        Self {
            reset_key: Some(reset_key),
            ..Default::default()
        }
    }

    /// Validates the configuration.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.cid_len > MAX_CID_LEN {
            return Err(ConfigError::InvalidCidLength);
        }
        if self.max_connections == 0 {
            return Err(ConfigError::InvalidLimit);
        }
        if self.supported_versions.is_empty() {
            return Err(ConfigError::NoVersions);
        }
        Ok(())
    }
}

/// A configuration error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    /// The connection ID length exceeds 20.
    InvalidCidLength,
    /// A limit is zero or otherwise invalid.
    InvalidLimit,
    /// No QUIC versions are configured.
    NoVersions,
    /// TLS is missing.
    MissingTls,
}

impl core::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidCidLength => f.write_str("connection ID length exceeds 20"),
            Self::InvalidLimit => f.write_str("invalid configuration limit"),
            Self::NoVersions => f.write_str("no QUIC versions configured"),
            Self::MissingTls => f.write_str("TLS configuration is missing"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ConfigError {}

/// Client connection configuration.
#[derive(Clone)]
pub struct ClientConfig {
    /// TLS configuration.
    pub tls: Arc<dyn crypto::ClientConfig>,
    /// Transport configuration.
    pub transport: Arc<TransportConfig>,
    /// Preferred QUIC version.
    pub version: Version,
    /// Supported versions, in preference order.
    pub supported_versions: Vec<u32>,
}

impl ClientConfig {
    /// Creates a client configuration.
    pub fn new(tls: Arc<dyn crypto::ClientConfig>) -> Self {
        Self {
            tls,
            transport: Arc::new(TransportConfig::default()),
            version: Version::V1,
            supported_versions: alloc::vec![VERSION_1, VERSION_2],
        }
    }

    /// Sets the transport configuration.
    pub fn transport_config(&mut self, transport: Arc<TransportConfig>) {
        self.transport = transport;
    }
}

impl core::fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClientConfig")
            .field("version", &self.version)
            .field("transport", &self.transport)
            .finish()
    }
}

/// Server connection configuration.
#[derive(Clone)]
pub struct ServerConfig {
    /// TLS configuration.
    pub tls: Arc<dyn crypto::ServerConfig>,
    /// Transport configuration.
    pub transport: Arc<TransportConfig>,
    /// Whether clients may migrate.
    pub migration: bool,
    /// Maximum number of concurrent incoming handshakes.
    pub max_incoming: usize,
    /// Per-connection incoming buffer cap.
    pub incoming_buffer_size: usize,
    /// Global incoming buffer cap.
    pub incoming_buffer_size_total: usize,
}

impl ServerConfig {
    /// Creates a server configuration.
    pub fn new(tls: Arc<dyn crypto::ServerConfig>) -> Self {
        Self {
            tls,
            transport: Arc::new(TransportConfig::default()),
            migration: true,
            max_incoming: 1024,
            incoming_buffer_size: 64 * 1024,
            incoming_buffer_size_total: 8 * 1024 * 1024,
        }
    }

    /// Sets the transport configuration.
    pub fn transport_config(&mut self, transport: Arc<TransportConfig>) {
        self.transport = transport;
    }

    /// Enables or disables migration.
    pub fn migration(&mut self, value: bool) {
        self.migration = value;
    }

    /// Sets the maximum number of concurrent incoming handshakes.
    pub fn max_incoming(&mut self, value: usize) {
        self.max_incoming = value;
    }

    /// Sets the per-connection incoming buffer cap.
    pub fn incoming_buffer_size(&mut self, value: usize) {
        self.incoming_buffer_size = value;
    }

    /// Sets the global incoming buffer cap.
    pub fn incoming_buffer_size_total(&mut self, value: usize) {
        self.incoming_buffer_size_total = value;
    }
}

impl core::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("migration", &self.migration)
            .field("transport", &self.transport)
            .finish()
    }
}

/// Returns the default supported version list.
pub fn default_versions() -> Vec<u32> {
    alloc::vec![VERSION_1, VERSION_2]
}

/// Returns the space index for a packet-number space.
pub const fn space_index(space: SpaceId) -> usize {
    space.index()
}
