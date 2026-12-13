//! The QUIC connection state machine.

use alloc::{
    boxed::Box,
    collections::VecDeque,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::{net::SocketAddr, time::Duration};

use bytes::Bytes;
use hashbrown::HashMap;
use small_collections::SmallVec;

use crate::protocol::{
    Side,
    ack::{AckToSend, SentPacket, SentPackets, StreamFrameMeta},
    assembler::Chunk,
    cid::ConnectionId,
    config::{ClientConfig, CongestionAlgorithm, TransportConfig},
    congestion::{Controller, Cubic, FixedWindow, NewReno},
    crypto::{HandshakeData, Keys, Session},
    crypto_stream::{CryptoBufferError, CryptoStream},
    error::{ConnectionError, ReadError, TransportError, TransportErrorCode, WriteError},
    flow_control::{ConnRecvControl, SendControl},
    frame::{self, Frame, FrameIter},
    loss::{LossState, RttEstimator},
    packet::{self, PacketHeader, PacketNumber, PacketType, SpaceId},
    path::{AntiAmplification, PathState},
    random::RandomSource,
    stream::{Dir, Stream, StreamId, StreamOpError},
    time::Instant,
    transport_params::TransportParameters,
    version::{VERSION_1, VERSION_2, Version},
};

const MAX_REASON_LEN: usize = 1024;
const MAX_TOKEN_LEN: usize = 1024;
const MAX_PENDING_RETIRED_CIDS: usize = 50;
const MAX_ACTIVE_PEER_CIDS: usize = 8;

/// Connection lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Handshaking.
    Handshaking,
    /// Established.
    Established,
    /// Closing (CONNECTION_CLOSE queued or sent).
    Closing,
    /// Draining after receiving a close.
    Draining,
    /// Fully closed.
    Closed,
}

#[derive(Debug, Clone)]
struct CloseState {
    code: u64,
    reason: Bytes,
    frame_type: Option<u64>,
    application: bool,
}

#[derive(Debug)]
struct SpaceState {
    keys: Option<Keys>,
    ack: crate::protocol::ack::AckState,
    sent: SentPackets,
    crypto_recv: CryptoStream,
    crypto_send: VecDeque<(u64, Bytes)>,
    crypto_in_flight: VecDeque<(u64, Bytes)>,
    crypto_next_offset: u64,
    crypto_acked: u64,
    crypto_acked_extra: SmallVec<(u64, u64), 4>,
    next_pn: u64,
    largest_sent: Option<u64>,
    largest_acked: Option<u64>,
    pending_ping: bool,
}

impl SpaceState {
    fn new(crypto_buffer: usize, crypto_chunks: usize) -> Self {
        Self {
            keys: None,
            ack: crate::protocol::ack::AckState::new(),
            sent: SentPackets::new(64, 8192),
            crypto_recv: CryptoStream::with_chunks(crypto_buffer, crypto_chunks),
            crypto_send: VecDeque::new(),
            crypto_in_flight: VecDeque::new(),
            crypto_next_offset: 0,
            crypto_acked: 0,
            crypto_acked_extra: SmallVec::new(),
            next_pn: 0,
            largest_sent: None,
            largest_acked: None,
            pending_ping: false,
        }
    }
}

/// A local connection ID issued to the peer.
#[derive(Debug, Clone)]
pub struct LocalCid {
    /// Sequence number advertised in NEW_CONNECTION_ID.
    pub sequence: u64,
    /// The connection ID.
    pub cid: ConnectionId,
    /// Stateless reset token for this CID.
    pub reset_token: [u8; 16],
}

/// A peer-provided connection ID.
#[derive(Debug, Clone)]
struct PeerCid {
    pub(super) sequence: u64,
    pub(super) cid: ConnectionId,
    pub(super) reset_token: [u8; 16],
}

/// A path that is being validated before it becomes active.
#[derive(Debug)]
struct CandidatePath {
    pub(super) remote: SocketAddr,
    pub(super) peer_cid: ConnectionId,
    pub(super) previous_peer_cid: ConnectionId,
    pub(super) challenge: [u8; 8],
    pub(super) last_sent: Instant,
    pub(super) retries: u8,
    pub(super) anti_amp: AntiAmplification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathFrameKind {
    Challenge,
    Response,
}

#[derive(Debug, Clone, Copy)]
struct PendingPathFrame {
    pub(super) destination: SocketAddr,
    pub(super) data: [u8; 8],
    pub(super) kind: PathFrameKind,
}

struct PrevCrypto {
    crypto: crate::protocol::crypto::KeyPair<alloc::boxed::Box<dyn crate::protocol::crypto::PacketKey>>,
    /// The packet number that confirmed the key update, once observed.
    end_packet: Option<u64>,
}

/// A datagram produced by [`Connection::poll_transmit`].
#[derive(Debug, Clone, Copy)]
pub struct CoreTransmit {
    /// Packet length in the caller's buffer.
    pub len: usize,
    /// Destination address for this packet.
    pub destination: SocketAddr,
}

/// A core QUIC connection.
pub struct Connection {
    side: Side,
    state: State,
    version: Version,
    remote: SocketAddr,
    local_cid: ConnectionId,
    remote_cid: ConnectionId,
    original_dcid: Option<ConnectionId>,
    retry_scid: Option<ConnectionId>,
    session: Box<dyn Session>,
    config: Arc<TransportConfig>,
    local_params: TransportParameters,
    peer_params: Option<TransportParameters>,
    spaces: [SpaceState; 3],
    highest_space: SpaceId,
    streams: HashMap<u64, Stream>,
    accept_bi: VecDeque<u64>,
    accept_uni: VecDeque<u64>,
    next_local_bidi: u64,
    next_local_uni: u64,
    peer_max_bidi: u64,
    peer_max_uni: u64,
    local_max_bidi: u64,
    local_max_uni: u64,
    peer_opened_bidi: u64,
    peer_opened_uni: u64,
    peer_closed_bidi: u64,
    peer_closed_uni: u64,
    pending_max_streams_bidi: bool,
    pending_max_streams_uni: bool,
    conn_send: SendControl,
    conn_recv: ConnRecvControl,
    handshake_data: Option<HandshakeData>,
    handshake_data_ready: bool,
    handshake_confirmed: bool,
    handshake_done_sent: bool,
    handshake_started: Instant,
    close: Option<CloseState>,
    close_sent: bool,
    draining_until: Option<Instant>,
    path: PathState,
    anti_amp: AntiAmplification,
    datagrams_recv: VecDeque<Bytes>,
    datagrams_send: VecDeque<Bytes>,
    datagrams_recv_bytes: usize,
    datagrams_send_bytes: usize,
    datagram_max_local: usize,
    datagram_max_peer: usize,
    rtt: RttEstimator,
    loss: [LossState; 3],
    cc: Box<dyn Controller>,
    idle_deadline: Option<Instant>,
    /// Negotiated idle timeout (the minimum of the local and peer values).
    idle_timeout: Option<Duration>,
    last_activity: Instant,
    /// Last time an ack-eliciting packet was sent, used by keep-alives.
    last_keep_alive: Instant,
    peer_reset_tokens: SmallVec<[u8; 16], 4>,
    pending_retire_cids: SmallVec<u64, 8>,
    local_cids: SmallVec<LocalCid, 8>,
    pregen_local_cids: alloc::vec::Vec<LocalCid>,
    pending_new_cids: VecDeque<u64>,
    peer_cids: SmallVec<PeerCid, 8>,
    active_peer_cid_seq: u64,
    candidate: Option<CandidatePath>,
    pending_path_frames: VecDeque<PendingPathFrame>,
    pending_migration: Option<SocketAddr>,
    preferred_address: Option<crate::protocol::transport_params::PreferredAddress>,
    preferred_tried: bool,
    peer_disable_migration: bool,
    path_challenge_counter: u64,
    path_challenge_seed: [u8; 16],
    retired_cid_watermark: u64,
    sent_since_key_update: u64,
    key_phase: bool,
    next_crypto: Option<crate::protocol::crypto::KeyPair<alloc::boxed::Box<dyn crate::protocol::crypto::PacketKey>>>,
    prev_crypto: Option<PrevCrypto>,
    key_update_size: u64,
    failed_decrypts: u64,
    retry_token: Option<Bytes>,
    deferred: [VecDeque<(Instant, Bytes)>; 3],
    send_buf: Vec<u8>,
    client_hello: Option<Bytes>,
    retry_received: bool,
}

impl core::fmt::Debug for Connection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Connection")
            .field("side", &self.side)
            .field("state", &self.state)
            .field("version", &self.version)
            .field("remote", &self.remote)
            .field("local_cid", &self.local_cid)
            .field("remote_cid", &self.remote_cid)
            .finish()
    }
}

impl Connection {
    /// Creates a client connection and starts the TLS handshake.
    pub fn new_client(
        now: Instant,
        remote: SocketAddr,
        server_name: &str,
        config: Arc<ClientConfig>,
        endpoint_config: &crate::protocol::config::EndpointConfig,
        rng: &mut dyn RandomSource,
    ) -> Result<Self, crate::protocol::crypto::ConnectError> {
        let version = config.version;
        Self::new_client_with_version(now, remote, server_name, config, version, endpoint_config, rng)
    }

    /// Creates a client connection using an explicit QUIC version.
    ///
    /// Used after Version Negotiation selects a fallback version.
    #[allow(clippy::too_many_arguments)]
    pub fn new_client_with_version(
        now: Instant,
        remote: SocketAddr,
        server_name: &str,
        config: Arc<ClientConfig>,
        version: Version,
        endpoint_config: &crate::protocol::config::EndpointConfig,
        rng: &mut dyn RandomSource,
    ) -> Result<Self, crate::protocol::crypto::ConnectError> {
        let local_cid = random_cid(rng, endpoint_config.cid_len)?;
        let remote_cid = random_cid(rng, endpoint_config.cid_len)?;
        let mut challenge_seed = [0u8; 16];
        rng.fill(&mut challenge_seed)
            .map_err(|_| crate::protocol::crypto::ConnectError::Tls("random source failed".into()))?;
        let local_params = local_params_for_client(&config.transport, &local_cid, version, &config.supported_versions);
        let params = local_params.encode();
        let session = config.tls.start_session(version.to_u32(), server_name, &params)?;
        let keys = session.initial_keys(&remote_cid, Side::Client);
        let mut conn = Self::new(
            now,
            Side::Client,
            version,
            remote,
            local_cid,
            remote_cid.clone(),
            Some(remote_cid),
            None,
            session,
            config.transport.clone(),
            local_params,
            &endpoint_config.supported_versions,
            challenge_seed,
        );
        conn.spaces[SpaceId::Initial.index()].keys = Some(keys);
        conn.write_crypto()
            .map_err(|error| crate::protocol::crypto::ConnectError::Tls(error.to_string()))?;
        Ok(conn)
    }

    /// Creates a server connection after receiving a client Initial packet.
    #[allow(clippy::too_many_arguments)]
    pub fn new_server(
        now: Instant,
        remote: SocketAddr,
        version: Version,
        local_cid: ConnectionId,
        remote_cid: ConnectionId,
        original_dcid: ConnectionId,
        session: Box<dyn Session>,
        config: Arc<TransportConfig>,
        retry_scid: Option<ConnectionId>,
        migration: bool,
        reset_token: [u8; 16],
        rng: &mut dyn RandomSource,
    ) -> Result<Self, crate::protocol::crypto::ConnectError> {
        let mut local_params = local_params_for_server(
            &config,
            &local_cid,
            version,
            original_dcid.clone(),
            retry_scid.clone(),
            migration,
            reset_token,
        );
        let _ = &mut local_params;
        let mut challenge_seed = [0u8; 16];
        rng.fill(&mut challenge_seed)
            .map_err(|_| crate::protocol::crypto::ConnectError::Tls("random source failed".into()))?;
        let mut conn = Self::new(
            now,
            Side::Server,
            version,
            remote,
            local_cid,
            remote_cid,
            Some(original_dcid),
            retry_scid,
            session,
            config,
            local_params,
            &[VERSION_1, VERSION_2],
            challenge_seed,
        );
        if let Some(first) = conn.local_cids.first_mut() {
            first.reset_token = reset_token;
        }
        conn.preload_local_cids(rng);
        if let Some(preferred) = conn.config.preferred_address.clone() {
            conn.pregen_local_cids.retain(|cid| cid.sequence != 1);
            if !conn.local_cids.iter().any(|cid| cid.cid == preferred.connection_id) {
                conn.local_cids.push(LocalCid {
                    sequence: 1,
                    cid: preferred.connection_id,
                    reset_token: preferred.reset_token,
                });
            }
        }
        Ok(conn)
    }

    /// Pre-generates local connection IDs and reset tokens that can be issued
    /// after the handshake without access to the random source.
    fn preload_local_cids(&mut self, rng: &mut dyn RandomSource) {
        let len = self.local_cid.len();
        if len == 0 {
            return;
        }
        for sequence in 1..=MAX_ACTIVE_PEER_CIDS as u64 {
            let mut cid = [0u8; crate::protocol::cid::MAX_CID_LEN];
            let mut token = [0u8; 16];
            if rng.fill(&mut cid[..len]).is_err() || rng.fill(&mut token).is_err() {
                break;
            }
            let Some(cid) = ConnectionId::new(&cid[..len]) else {
                break;
            };
            self.pregen_local_cids.push(LocalCid {
                sequence,
                cid,
                reset_token: token,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        now: Instant,
        side: Side,
        version: Version,
        remote: SocketAddr,
        local_cid: ConnectionId,
        remote_cid: ConnectionId,
        original_dcid: Option<ConnectionId>,
        retry_scid: Option<ConnectionId>,
        session: Box<dyn Session>,
        config: Arc<TransportConfig>,
        local_params: TransportParameters,
        supported_versions: &[u32],
        challenge_seed: [u8; 16],
    ) -> Self {
        let max_datagram = u64::from(config.max_udp_payload_size.max(1200));
        let cc: Box<dyn Controller> = match config.congestion {
            CongestionAlgorithm::NewReno => Box::new(NewReno::new(max_datagram)),
            CongestionAlgorithm::Cubic => Box::new(Cubic::new(max_datagram)),
            CongestionAlgorithm::FixedWindow => Box::new(FixedWindow::new(max_datagram)),
        };
        let datagram_max_local = config
            .datagram_receive_buffer_size
            .map(|_| usize::from(config.max_udp_payload_size.max(1200)))
            .unwrap_or(0);
        let idle = config.max_idle_timeout.map(|timeout| now + timeout);
        let mut conn = Self {
            side,
            state: State::Handshaking,
            version,
            remote,
            local_cid,
            remote_cid,
            original_dcid,
            retry_scid,
            session,
            spaces: [
                SpaceState::new(config.crypto_buffer_size, config.crypto_buffer_chunks),
                SpaceState::new(config.crypto_buffer_size, config.crypto_buffer_chunks),
                SpaceState::new(config.crypto_buffer_size, config.crypto_buffer_chunks),
            ],
            highest_space: SpaceId::Initial,
            streams: HashMap::new(),
            accept_bi: VecDeque::new(),
            accept_uni: VecDeque::new(),
            next_local_bidi: 0,
            next_local_uni: 0,
            peer_max_bidi: 0,
            peer_max_uni: 0,
            local_max_bidi: local_params.initial_max_streams_bidi,
            local_max_uni: local_params.initial_max_streams_uni,
            peer_opened_bidi: 0,
            peer_opened_uni: 0,
            peer_closed_bidi: 0,
            peer_closed_uni: 0,
            pending_max_streams_bidi: false,
            pending_max_streams_uni: false,
            conn_send: SendControl::new(0),
            conn_recv: ConnRecvControl::new(local_params.initial_max_data, config.receive_window),
            local_params,
            peer_params: None,
            handshake_data: None,
            handshake_data_ready: false,
            handshake_confirmed: false,
            handshake_done_sent: false,
            handshake_started: now,
            close: None,
            close_sent: false,
            draining_until: None,
            path: PathState::new(remote, true),
            anti_amp: {
                let mut aa = AntiAmplification::new();
                if side == Side::Server {
                    aa
                } else {
                    aa.validate();
                    aa
                }
            },
            datagrams_recv: VecDeque::new(),
            datagrams_send: VecDeque::new(),
            datagrams_recv_bytes: 0,
            datagrams_send_bytes: 0,
            datagram_max_local,
            datagram_max_peer: 0,
            rtt: RttEstimator::new(config.max_ack_delay),
            loss: [LossState::new(), LossState::new(), LossState::new()],
            cc,
            idle_deadline: idle,
            idle_timeout: config.max_idle_timeout,
            last_activity: now,
            last_keep_alive: now,
            peer_reset_tokens: SmallVec::new(),
            pending_retire_cids: SmallVec::new(),
            local_cids: SmallVec::new(),
            pregen_local_cids: alloc::vec::Vec::new(),
            pending_new_cids: VecDeque::new(),
            peer_cids: SmallVec::new(),
            active_peer_cid_seq: 0,
            candidate: None,
            pending_path_frames: VecDeque::new(),
            pending_migration: None,
            preferred_address: None,
            preferred_tried: false,
            peer_disable_migration: false,
            path_challenge_counter: 0,
            path_challenge_seed: challenge_seed,
            retired_cid_watermark: 0,
            sent_since_key_update: 0,
            key_phase: false,
            next_crypto: None,
            prev_crypto: None,
            key_update_size: u64::MAX,
            failed_decrypts: 0,
            retry_token: None,
            deferred: [VecDeque::new(), VecDeque::new(), VecDeque::new()],
            send_buf: Vec::new(),
            client_hello: None,
            retry_received: false,
            config,
        };
        let _ = supported_versions;
        conn.local_cids.push(LocalCid {
            sequence: 0,
            cid: conn.local_cid.clone(),
            reset_token: [0u8; 16],
        });
        conn.peer_cids.push(PeerCid {
            sequence: 0,
            cid: conn.remote_cid.clone(),
            reset_token: [0u8; 16],
        });
        conn
    }

    // ------------------------------------------------------------------
    // Accessors
    // ------------------------------------------------------------------

    /// Returns the local connection ID.
    pub fn local_cid(&self) -> &ConnectionId {
        &self.local_cid
    }

    /// Returns the connection IDs currently issued to the peer, including the
    /// initial CID. The endpoint uses this list to keep datagram routing in
    /// sync after CID rotation.
    pub fn local_cids(&self) -> impl Iterator<Item = &LocalCid> {
        self.local_cids.iter()
    }

    /// Returns every destination CID that should currently route to this
    /// connection.
    ///
    /// On a server, the original destination CID remains routable until the
    /// handshake is confirmed because the client may still retransmit Initial
    /// packets using it.
    pub fn route_cids(&self) -> alloc::vec::Vec<ConnectionId> {
        let mut cids: alloc::vec::Vec<ConnectionId> = self.local_cids.iter().map(|cid| cid.cid.clone()).collect();
        if self.side == Side::Server
            && !self.handshake_confirmed
            && let Some(original) = &self.original_dcid
            && !cids.contains(original)
        {
            cids.push(original.clone());
        }
        cids
    }

    /// Requests an active migration to `remote`.
    ///
    /// Returns `false` when migration is unavailable, for example before the
    /// handshake, when the peer disabled migration, or when a previous
    /// migration is still being validated. The path is switched only after the
    /// peer returns a matching PATH_RESPONSE.
    pub fn migrate(&mut self, remote: SocketAddr) -> bool {
        if self.state != State::Established || self.candidate.is_some() || self.peer_disable_migration {
            return false;
        }
        self.pending_migration = Some(remote);
        true
    }

    /// Returns the remote connection ID.
    pub fn remote_cid(&self) -> &ConnectionId {
        &self.remote_cid
    }

    /// Returns the current remote address.
    pub fn remote_address(&self) -> SocketAddr {
        self.remote
    }

    /// Returns the maximum UDP payload size advertised locally.
    pub fn max_udp_payload_size(&self) -> u16 {
        self.config.max_udp_payload_size
    }

    /// Returns whether the peer disabled active migration.
    pub fn migration_disabled(&self) -> bool {
        self.peer_disable_migration
    }

    /// Returns whether a migration is being validated.
    pub fn is_migrating(&self) -> bool {
        self.candidate.is_some() || self.pending_migration.is_some()
    }

    /// Returns the maximum DATAGRAM frame size accepted by the peer.
    pub fn datagram_max_peer(&self) -> usize {
        self.datagram_max_peer
    }

    /// Returns the configured DATAGRAM send buffer size.
    pub fn datagram_send_buffer_size(&self) -> usize {
        self.config.datagram_send_buffer_size
    }

    /// Returns the configured DATAGRAM receive buffer size.
    pub fn datagram_receive_buffer_size(&self) -> usize {
        self.config.datagram_receive_buffer_size.unwrap_or(0)
    }

    /// Returns the negotiated QUIC version.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns the connection state.
    pub fn state(&self) -> State {
        self.state
    }

    /// Returns which side of the connection this endpoint implements.
    pub fn side(&self) -> Side {
        self.side
    }

    /// Returns whether the handshake is confirmed.
    pub fn is_handshake_confirmed(&self) -> bool {
        self.handshake_confirmed
    }

    /// Returns whether the connection is closed.
    pub fn is_closed(&self) -> bool {
        matches!(self.state, State::Closed | State::Draining)
    }

    /// Returns whether the connection is closing, draining, or closed.
    pub fn is_closing(&self) -> bool {
        matches!(self.state, State::Closing | State::Draining | State::Closed)
    }

    /// Returns whether a locally initiated close has been transmitted, or the
    /// connection no longer needs to send anything (draining or closed).
    ///
    /// The actor must keep running until this is true: anti-amplification or
    /// congestion limits can otherwise prevent the `CONNECTION_CLOSE` from
    /// ever reaching the peer.
    #[cfg(feature = "tokio")]
    pub(crate) fn close_complete(&self) -> bool {
        self.close_sent || matches!(self.state, State::Draining | State::Closed)
    }

    /// Returns the close reason, if the connection is closing or closed.
    pub fn close_reason(&self) -> Option<ConnectionError> {
        let close = self.close.as_ref()?;
        Some(ConnectionError::ConnectionClosed {
            code: close.code,
            reason: sanitize_reason(&close.reason),
        })
    }

    /// Returns the handshake data, once available.
    pub fn handshake_data(&self) -> Option<HandshakeData> {
        self.handshake_data.clone()
    }

    /// Returns whether handshake data has become newly available.
    pub fn take_handshake_data_ready(&mut self) -> bool {
        core::mem::take(&mut self.handshake_data_ready)
    }

    /// Returns the negotiated ALPN protocol.
    pub fn alpn_protocol(&self) -> Option<Vec<u8>> {
        self.handshake_data.as_ref().and_then(|data| data.protocol.clone())
    }

    /// Returns the RTT estimate.
    pub fn rtt(&self) -> Duration {
        self.rtt.smoothed()
    }

    /// Returns the congestion window.
    pub fn cwnd(&self) -> u64 {
        self.cc.cwnd()
    }

    /// Returns the number of bytes in flight.
    pub fn bytes_in_flight(&self) -> u64 {
        self.cc.bytes_in_flight()
    }

    /// Returns the local transport parameters.
    pub fn local_transport_parameters(&self) -> &TransportParameters {
        &self.local_params
    }

    /// Returns the peer's transport parameters, once known.
    pub fn peer_transport_parameters(&self) -> Option<&TransportParameters> {
        self.peer_params.as_ref()
    }

    // ------------------------------------------------------------------
    // Application operations
    // ------------------------------------------------------------------

    /// Opens a bidirectional stream.
    pub fn open_bi(&mut self) -> Result<StreamId, StreamOpError> {
        if self.is_closed() {
            return Err(StreamOpError::UnknownStream);
        }
        if self.next_local_bidi >= self.peer_max_bidi {
            return Err(StreamOpError::BufferFull);
        }
        let index = self.next_local_bidi;
        if index >= (1 << 60) {
            return Err(StreamOpError::BufferFull);
        }
        self.next_local_bidi += 1;
        let id = StreamId::local(self.side, Dir::Bi, index);
        let stream = Stream::local(
            id,
            self.peer_params
                .as_ref()
                .map_or(0, |params| params.initial_max_stream_data_bidi_local),
            self.config.stream_receive_window,
            self.config.stream_receive_window,
            self.config.stream_reassembly_chunks,
            self.config.send_buffer_size,
        );
        self.streams.insert(id.into_inner(), stream);
        Ok(id)
    }

    /// Opens a unidirectional stream.
    pub fn open_uni(&mut self) -> Result<StreamId, StreamOpError> {
        if self.is_closed() {
            return Err(StreamOpError::UnknownStream);
        }
        if self.next_local_uni >= self.peer_max_uni {
            return Err(StreamOpError::BufferFull);
        }
        let index = self.next_local_uni;
        if index >= (1 << 60) {
            return Err(StreamOpError::BufferFull);
        }
        self.next_local_uni += 1;
        let id = StreamId::local(self.side, Dir::Uni, index);
        let stream = Stream::local(
            id,
            self.peer_params
                .as_ref()
                .map_or(0, |params| params.initial_max_stream_data_uni),
            self.config.stream_receive_window,
            self.config.stream_receive_window,
            self.config.stream_reassembly_chunks,
            self.config.send_buffer_size,
        );
        self.streams.insert(id.into_inner(), stream);
        Ok(id)
    }

    /// Accepts a peer-initiated bidirectional stream.
    pub fn accept_bi(&mut self) -> Option<StreamId> {
        self.accept_bi.pop_front().map(StreamId::from_u64)
    }

    /// Accepts a peer-initiated unidirectional stream.
    pub fn accept_uni(&mut self) -> Option<StreamId> {
        self.accept_uni.pop_front().map(StreamId::from_u64)
    }

    /// Returns a bidirectional stream to the front of the accept queue.
    ///
    /// The async facade pops a stream from the queue when it processes an
    /// accept command. If the accept future was dropped in the meantime, the
    /// reply cannot be delivered and the stream must be put back, or the
    /// next accept would never see it and the peer would wait forever.
    pub(crate) fn requeue_accepted_bi(&mut self, id: StreamId) {
        self.accept_bi.push_front(id.into_inner());
    }

    /// Returns a unidirectional stream to the front of the accept queue.
    ///
    /// See [`Self::requeue_accepted_bi`].
    pub(crate) fn requeue_accepted_uni(&mut self, id: StreamId) {
        self.accept_uni.push_front(id.into_inner());
    }

    /// Writes data to a stream.
    pub fn write(&mut self, id: StreamId, data: Bytes, fin: bool) -> Result<usize, WriteError> {
        if self.is_closed() {
            return Err(WriteError::ClosedStream);
        }
        let stream = self.streams.get_mut(&id.into_inner()).ok_or(WriteError::ClosedStream)?;
        let send = stream.send.as_mut().ok_or(WriteError::ClosedStream)?;
        match send.write(data, fin) {
            Ok(accepted) => Ok(accepted),
            Err(StreamOpError::Stopped(code)) => Err(WriteError::Stopped(code)),
            _ => Err(WriteError::ClosedStream),
        }
    }

    /// Finishes a stream.
    pub fn finish(&mut self, id: StreamId) -> Result<(), WriteError> {
        let stream = self.streams.get_mut(&id.into_inner()).ok_or(WriteError::ClosedStream)?;
        let send = stream.send.as_mut().ok_or(WriteError::ClosedStream)?;
        send.finish().map_err(|_| WriteError::ClosedStream)
    }

    /// Resets a stream.
    pub fn reset(&mut self, id: StreamId, code: u64) -> Result<(), WriteError> {
        let stream = self.streams.get_mut(&id.into_inner()).ok_or(WriteError::ClosedStream)?;
        let send = stream.send.as_mut().ok_or(WriteError::ClosedStream)?;
        send.reset(code).map_err(|_| WriteError::ClosedStream)
    }

    /// Requests STOP_SENDING on a stream.
    pub fn stop(&mut self, id: StreamId, code: u64) -> Result<(), WriteError> {
        let stream = self.streams.get_mut(&id.into_inner()).ok_or(WriteError::ClosedStream)?;
        let recv = stream.recv.as_mut().ok_or(WriteError::ClosedStream)?;
        recv.stop(code);
        Ok(())
    }

    /// Reads up to `max` bytes from a stream.
    pub fn read(&mut self, id: StreamId, max: usize) -> Result<Option<Chunk>, ReadError> {
        let stream = self.streams.get_mut(&id.into_inner()).ok_or(ReadError::ClosedStream)?;
        let recv = stream.recv.as_mut().ok_or(ReadError::ClosedStream)?;
        let chunk = recv.read(max)?;
        if let Some(chunk) = &chunk {
            self.conn_recv.on_consumed(chunk.bytes.len() as u64);
            self.refresh_limits();
        }
        Ok(chunk)
    }

    /// Returns whether a stream's receive side has finished.
    pub fn is_recv_finished(&self, id: StreamId) -> bool {
        self.streams
            .get(&id.into_inner())
            .and_then(|stream| stream.recv.as_ref())
            .is_some_and(|recv| recv.is_recv_complete())
    }

    /// Returns whether the peer reset a stream's receive side.
    pub fn is_recv_reset(&self, id: StreamId) -> bool {
        self.streams
            .get(&id.into_inner())
            .and_then(|stream| stream.recv.as_ref())
            .is_some_and(|recv| recv.is_reset())
    }

    /// Returns whether the peer asked us to stop sending on a stream.
    pub fn is_send_stopped(&self, id: StreamId) -> bool {
        self.streams
            .get(&id.into_inner())
            .and_then(|stream| stream.send.as_ref())
            .is_some_and(|send| send.is_stopped())
    }

    /// Returns whether a stream is readable.
    pub fn is_readable(&self, id: StreamId) -> bool {
        self.streams
            .get(&id.into_inner())
            .and_then(|stream| stream.recv.as_ref())
            .is_some_and(|recv| recv.readable())
    }

    /// Returns whether a stream is writable.
    pub fn is_writable(&self, id: StreamId) -> bool {
        self.streams
            .get(&id.into_inner())
            .and_then(|stream| stream.send.as_ref())
            .is_some_and(|send| send.writable())
    }

    /// Sends a datagram.
    pub fn send_datagram(&mut self, data: Bytes) -> Result<(), crate::protocol::error::SendDatagramError> {
        if self.datagram_max_peer == 0 {
            return Err(crate::protocol::error::SendDatagramError::UnsupportedByPeer);
        }
        if data.len() > self.datagram_max_peer {
            return Err(crate::protocol::error::SendDatagramError::TooLarge);
        }
        if self.datagrams_send_bytes + data.len() > self.config.datagram_send_buffer_size {
            return Err(crate::protocol::error::SendDatagramError::Full);
        }
        self.datagrams_send_bytes += data.len();
        self.datagrams_send.push_back(data);
        Ok(())
    }

    /// Receives a datagram.
    pub fn recv_datagram(&mut self) -> Option<Bytes> {
        let data = self.datagrams_recv.pop_front()?;
        self.datagrams_recv_bytes = self.datagrams_recv_bytes.saturating_sub(data.len());
        Some(data)
    }

    /// Returns whether a datagram is available.
    pub fn datagram_readable(&self) -> bool {
        !self.datagrams_recv.is_empty()
    }

    // ------------------------------------------------------------------
    // Timer and close handling
    // ------------------------------------------------------------------

    /// Returns the next timer deadline.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let mut timeout = self.idle_deadline;
        for space in SpaceId::all() {
            let index = space.index();
            if self.spaces[index].keys.is_none() {
                continue;
            }
            if let Some(deadline) = self.spaces[index].ack.deadline() {
                timeout = Some(timeout.map_or(deadline, |value| value.min(deadline)));
            }
            // Once a probe is pending, do not keep returning an expired PTO
            // deadline: the probe is transmitted on the next `poll_transmit`
            // regardless of the congestion window, so the deadline would only
            // make the actor spin if the probe still cannot be sent (for
            // example under an anti-amplification limit).
            if !self.loss[index].probe_required
                && let Some(last) = self.loss[index].last_ack_eliciting
            {
                let deadline = last + self.rtt.pto(space, self.loss[index].pto_count);
                timeout = Some(timeout.map_or(deadline, |value| value.min(deadline)));
            }
        }
        if !self.handshake_confirmed && self.state == State::Handshaking {
            let deadline = self.handshake_started + Duration::from_secs(10);
            timeout = Some(timeout.map_or(deadline, |value| value.min(deadline)));
        }
        if let Some(until) = self.draining_until {
            timeout = Some(timeout.map_or(until, |value| value.min(until)));
        }
        if let Some(candidate) = &self.candidate {
            let deadline = candidate.last_sent + Duration::from_millis(300);
            timeout = Some(timeout.map_or(deadline, |value| value.min(deadline)));
        }
        if let Some(interval) = self.config.keep_alive_interval.filter(|value| !value.is_zero())
            && self.state == State::Established
            && self.spaces[SpaceId::Data.index()].keys.is_some()
            && !self.spaces[SpaceId::Data.index()]
                .sent
                .iter()
                .any(|packet| packet.ack_eliciting)
        {
            let base = self.last_activity.max(self.last_keep_alive);
            let deadline = base + interval;
            timeout = Some(timeout.map_or(deadline, |value| value.min(deadline)));
        }
        timeout
    }

    /// Processes expired timers.
    pub fn handle_timeout(&mut self, now: Instant) {
        if self.draining_until.is_some_and(|until| now >= until) {
            self.state = State::Closed;
        }
        if self.idle_deadline.is_some_and(|deadline| now >= deadline) {
            self.state = State::Closed;
            self.close = Some(CloseState {
                code: TransportErrorCode::NO_ERROR.into_inner(),
                reason: Bytes::from_static(b"idle timeout"),
                frame_type: None,
                application: false,
            });
        }
        if !self.handshake_confirmed
            && self.state == State::Handshaking
            && now.saturating_sub(self.handshake_started) >= Duration::from_secs(10)
        {
            self.close_internal(TransportErrorCode::NO_ERROR, "handshake timeout", None, false);
        }
        for space in SpaceId::all() {
            let index = space.index();
            if self.spaces[index].keys.is_none() {
                continue;
            }
            if self.spaces[index].ack.should_ack(now) {
                // The ACK is emitted by poll_transmit.
            }
            if !self.spaces[index].sent.iter().any(|packet| packet.ack_eliciting) {
                self.loss[index].last_ack_eliciting = None;
                continue;
            }
            let pto = self.rtt.pto(space, self.loss[index].pto_count);
            if let Some(last) = self.loss[index].last_ack_eliciting
                && now.saturating_sub(last) >= pto
                && !self.loss[index].probe_required
            {
                self.loss[index].on_pto();
                self.pto_retransmit(space);
                self.spaces[index].pending_ping = true;
            }
        }
        if let Some(interval) = self.config.keep_alive_interval.filter(|value| !value.is_zero())
            && self.state == State::Established
            && self.spaces[SpaceId::Data.index()].keys.is_some()
            && !self.spaces[SpaceId::Data.index()]
                .sent
                .iter()
                .any(|packet| packet.ack_eliciting)
        {
            let base = self.last_activity.max(self.last_keep_alive);
            if now.saturating_sub(base) >= interval {
                self.spaces[SpaceId::Data.index()].pending_ping = true;
                self.last_keep_alive = now;
            }
        }
    }

    /// Aborts the handshake locally without sending a packet.
    ///
    /// The connection enters the draining state and [`Self::close_reason`]
    /// reports the supplied reason.
    pub fn fail_handshake(&mut self, reason: &str) {
        if self.close.is_some() {
            return;
        }
        self.close = Some(CloseState {
            code: 0,
            reason: Bytes::copy_from_slice(reason.as_bytes()),
            frame_type: None,
            application: false,
        });
        self.state = State::Draining;
        self.draining_until = Some(self.last_activity + Duration::from_secs(3));
    }

    /// Closes the connection locally with a transport-level `NO_ERROR`.
    ///
    /// Unlike [`close`](Self::close), this is valid before the handshake is
    /// confirmed: the close frame can be carried in the Initial or Handshake
    /// packet number space instead of requiring 1-RTT keys.
    #[cfg(feature = "tokio")]
    pub(crate) fn close_handshake(&mut self, reason: &'static str) {
        self.close_internal(TransportErrorCode::NO_ERROR, reason, None, false);
    }

    /// Closes the connection with an application error code.
    pub fn close(&mut self, code: u64, reason: &[u8]) {
        if self.close.is_some() {
            return;
        }
        let reason = Bytes::copy_from_slice(&reason[..reason.len().min(MAX_REASON_LEN)]);
        self.close = Some(CloseState {
            code,
            reason,
            frame_type: None,
            application: true,
        });
        self.state = State::Closing;
        // Bound how long the actor retries an un-sendable close (for example
        // while anti-amplification credit is exhausted).
        self.draining_until = Some(self.last_activity + Duration::from_secs(3));
    }

    fn close_internal(
        &mut self,
        code: TransportErrorCode,
        reason: &'static str,
        frame: Option<u64>,
        application: bool,
    ) {
        if self.close.is_some() {
            return;
        }
        self.close = Some(CloseState {
            code: code.into_inner(),
            reason: Bytes::from_static(reason.as_bytes()),
            frame_type: frame,
            application,
        });
        self.state = State::Closing;
        self.draining_until = Some(self.last_activity + Duration::from_secs(3));
    }

    fn transport_error(&mut self, error: TransportError) {
        if self.close.is_some() {
            return;
        }
        self.close = Some(CloseState {
            code: error.code.into_inner(),
            reason: Bytes::from(error.reason),
            frame_type: error.frame,
            application: false,
        });
        self.state = State::Closing;
        self.draining_until = Some(self.last_activity + Duration::from_secs(3));
    }

    fn refresh_limits(&mut self) {
        // Connection- and stream-level updates are emitted by poll_transmit
        // from their pending flags. Do not consume them here.
    }

    /// Drops streams whose two directions are fully closed and whose buffered
    /// data has been consumed. This bounds the per-connection stream map and
    /// replenishes peer stream credit with `MAX_STREAMS`.
    pub fn reap_streams(&mut self) {
        for stream in self.streams.values_mut() {
            if !stream.is_closed() || stream.id.initiator() == self.side || stream.credit_returned {
                continue;
            }
            if stream.id.is_bidi() {
                self.peer_closed_bidi = self.peer_closed_bidi.saturating_add(1);
            } else {
                self.peer_closed_uni = self.peer_closed_uni.saturating_add(1);
            }
            stream.credit_returned = true;
        }
        // Keep recently closed stream state so an application that has not yet
        // observed EOF can still read it. Reap only when the map grows large.
        if self.streams.len() > 2048 {
            self.streams.retain(|_, stream| !stream.is_closed());
        }
        self.accept_bi.retain(|id| self.streams.contains_key(id));
        self.accept_uni.retain(|id| self.streams.contains_key(id));
        self.refresh_stream_credit(true);
        self.refresh_stream_credit(false);
    }

    fn refresh_stream_credit(&mut self, bidi: bool) {
        let (opened, closed, initial, current) = if bidi {
            (
                self.peer_opened_bidi,
                self.peer_closed_bidi,
                self.local_params.initial_max_streams_bidi,
                self.local_max_bidi,
            )
        } else {
            (
                self.peer_opened_uni,
                self.peer_closed_uni,
                self.local_params.initial_max_streams_uni,
                self.local_max_uni,
            )
        };
        let in_use = opened.saturating_sub(closed);
        let headroom = current.saturating_sub(opened);
        if current < (1 << 60) && in_use <= initial / 2 && headroom <= initial / 2 {
            let new_limit = opened.saturating_add(initial).min(1 << 60);
            if new_limit > current {
                if bidi {
                    self.local_max_bidi = new_limit;
                    self.pending_max_streams_bidi = true;
                } else {
                    self.local_max_uni = new_limit;
                    self.pending_max_streams_uni = true;
                }
            }
        }
    }
}

fn random_cid(rng: &mut dyn RandomSource, len: usize) -> Result<ConnectionId, crate::protocol::crypto::ConnectError> {
    if len > crate::protocol::cid::MAX_CID_LEN {
        return Err(crate::protocol::crypto::ConnectError::InvalidServerName(
            "connection ID length".into(),
        ));
    }
    let mut bytes = [0u8; crate::protocol::cid::MAX_CID_LEN];
    let slice = &mut bytes[..len];
    rng.fill(slice)
        .map_err(|_| crate::protocol::crypto::ConnectError::Tls("random source failed".into()))?;
    ConnectionId::new(slice).ok_or_else(|| crate::protocol::crypto::ConnectError::Tls("invalid connection ID".into()))
}

fn sanitize_reason(reason: &[u8]) -> String {
    let text = String::from_utf8_lossy(reason);
    text.chars()
        .map(|ch| if ch.is_control() { '\u{fffd}' } else { ch })
        .take(256)
        .collect()
}

fn local_params_for_client(
    config: &TransportConfig,
    local_cid: &ConnectionId,
    version: Version,
    supported_versions: &[u32],
) -> TransportParameters {
    let mut params = TransportParameters {
        max_idle_timeout: config.max_idle_timeout.map(|timeout| timeout.as_millis() as u64),
        max_udp_payload_size: u64::from(config.max_udp_payload_size),
        initial_max_data: config.receive_window,
        initial_max_stream_data_bidi_local: config.stream_receive_window,
        initial_max_stream_data_bidi_remote: config.stream_receive_window,
        initial_max_stream_data_uni: config.stream_receive_window,
        initial_max_streams_bidi: config.max_concurrent_bidi_streams,
        initial_max_streams_uni: config.max_concurrent_uni_streams,
        ack_delay_exponent: u64::from(config.ack_delay_exponent),
        max_ack_delay: config.max_ack_delay.as_millis() as u64,
        active_connection_id_limit: config.active_connection_id_limit,
        initial_source_connection_id: Some(local_cid.clone()),
        max_datagram_frame_size: config
            .datagram_receive_buffer_size
            .map(|_| u64::from(config.max_udp_payload_size.max(1200))),
        grease_quic_bit: config.grease_quic_bit,
        ..Default::default()
    };
    params.set_version_information(version, supported_versions);
    params
}

#[allow(clippy::too_many_arguments)]
fn local_params_for_server(
    config: &TransportConfig,
    local_cid: &ConnectionId,
    _version: Version,
    original_dcid: ConnectionId,
    retry_scid: Option<ConnectionId>,
    migration: bool,
    reset_token: [u8; 16],
) -> TransportParameters {
    TransportParameters {
        original_destination_connection_id: Some(original_dcid),
        max_idle_timeout: config.max_idle_timeout.map(|timeout| timeout.as_millis() as u64),
        stateless_reset_token: Some(reset_token),
        max_udp_payload_size: u64::from(config.max_udp_payload_size),
        initial_max_data: config.receive_window,
        initial_max_stream_data_bidi_local: config.stream_receive_window,
        initial_max_stream_data_bidi_remote: config.stream_receive_window,
        initial_max_stream_data_uni: config.stream_receive_window,
        initial_max_streams_bidi: config.max_concurrent_bidi_streams,
        initial_max_streams_uni: config.max_concurrent_uni_streams,
        ack_delay_exponent: u64::from(config.ack_delay_exponent),
        max_ack_delay: config.max_ack_delay.as_millis() as u64,
        disable_active_migration: !migration,
        active_connection_id_limit: config.active_connection_id_limit,
        initial_source_connection_id: Some(local_cid.clone()),
        retry_source_connection_id: retry_scid,
        max_datagram_frame_size: config
            .datagram_receive_buffer_size
            .map(|_| u64::from(config.max_udp_payload_size.max(1200))),
        grease_quic_bit: config.grease_quic_bit,
        preferred_address: config.preferred_address.clone(),
        ..Default::default()
    }
}

#[path = "connection_io.rs"]
mod connection_io;
