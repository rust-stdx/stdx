//! Sans-IO endpoint routing, Retry, Version Negotiation, and stateless reset.

use alloc::{boxed::Box, collections::VecDeque, string::ToString, sync::Arc, vec, vec::Vec};
use core::net::SocketAddr;

use bytes::Bytes;
use hashbrown::{HashMap, HashSet};

use crate::protocol::{
    Side,
    cid::ConnectionId,
    config::{ClientConfig, EndpointConfig, ServerConfig},
    connection::Connection,
    crypto::tls_transport_error,
    packet::{self, PacketError, PacketHeader, PacketType},
    random::RandomSource,
    time::Instant,
    token::{Token, TokenKey, TokenKind},
    version::Version,
};

/// A stable handle for a connection owned by an [`Endpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionHandle(u64);

impl ConnectionHandle {
    /// Returns the numeric handle.
    pub const fn into_inner(self) -> u64 {
        self.0
    }
}

/// A datagram produced by an endpoint that is not associated with a
/// connection (Retry, Version Negotiation, stateless reset).
#[derive(Debug, Clone)]
pub struct PendingDatagram {
    /// Destination address.
    pub destination: SocketAddr,
    /// Datagram bytes.
    pub payload: Bytes,
}

struct PendingClient {
    client: Arc<ClientConfig>,
    server_name: alloc::string::String,
    version: Version,
}

/// A packet produced for a connection.
#[derive(Debug, Clone, Copy)]
pub struct Transmit {
    /// The connection that produced the packet.
    pub handle: ConnectionHandle,
    /// Destination address.
    pub destination: SocketAddr,
    /// Packet length in the caller's buffer.
    pub len: usize,
}

/// The result of routing one incoming datagram.
pub enum Route {
    /// Deliver the datagram to an existing connection.
    Existing(ConnectionHandle),
    /// The datagram is a Version Negotiation packet for an existing client.
    VersionNegotiate {
        /// The client connection.
        handle: ConnectionHandle,
        /// Source CID echoed by the server.
        src_cid: ConnectionId,
        /// Version list.
        versions: Bytes,
    },
    /// The datagram created a new server connection.
    Created {
        /// The new connection handle.
        handle: ConnectionHandle,
        /// The connection, which has not processed the datagram yet.
        connection: alloc::boxed::Box<Connection>,
    },
    /// The endpoint handled the datagram itself.
    Handled,
}

/// An endpoint-level error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointError {
    /// The endpoint is closed.
    Closed,
    /// The connection limit was reached.
    TooManyConnections,
    /// TLS configuration is missing.
    MissingTls,
    /// The connection was not found.
    UnknownConnection,
    /// Packet parsing failed.
    Packet(PacketError),
    /// A transport error occurred.
    Transport(crate::protocol::error::TransportError),
    /// No mutually supported QUIC version was found.
    UnsupportedVersion,
}

impl core::fmt::Display for EndpointError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Closed => f.write_str("endpoint is closed"),
            Self::TooManyConnections => f.write_str("too many connections"),
            Self::MissingTls => f.write_str("TLS configuration is missing"),
            Self::UnknownConnection => f.write_str("unknown connection"),
            Self::Packet(error) => write!(f, "{error}"),
            Self::Transport(error) => write!(f, "{error}"),
            Self::UnsupportedVersion => f.write_str("no mutually supported QUIC version"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for EndpointError {}

/// A sans-IO QUIC endpoint.
pub struct Endpoint {
    config: EndpointConfig,
    client: Option<Arc<ClientConfig>>,
    server: Option<Arc<ServerConfig>>,
    connections: HashMap<ConnectionHandle, Connection>,
    routes: HashMap<ConnectionId, ConnectionHandle>,
    route_ids: HashMap<ConnectionHandle, Vec<ConnectionId>>,
    accepts: VecDeque<ConnectionHandle>,
    pending: VecDeque<PendingDatagram>,
    pending_clients: HashMap<ConnectionHandle, PendingClient>,
    next_handle: u64,
    live_connections: usize,
    handshaking: usize,
    live_handles: HashSet<ConnectionHandle>,
    rng: Box<dyn RandomSource>,
    closed: bool,
}

impl Endpoint {
    /// Creates an endpoint with optional client and server configuration.
    pub fn new(
        config: EndpointConfig,
        client: Option<Arc<ClientConfig>>,
        server: Option<Arc<ServerConfig>>,
        rng: Box<dyn RandomSource>,
    ) -> Self {
        Self {
            config,
            client,
            server,
            connections: HashMap::new(),
            routes: HashMap::new(),
            route_ids: HashMap::new(),
            accepts: VecDeque::new(),
            pending: VecDeque::new(),
            pending_clients: HashMap::new(),
            next_handle: 0,
            live_connections: 0,
            handshaking: 0,
            live_handles: HashSet::new(),
            rng,
            closed: false,
        }
    }

    /// Creates a server endpoint.
    pub fn server(config: EndpointConfig, server: Arc<ServerConfig>, rng: Box<dyn RandomSource>) -> Self {
        Self {
            config,
            client: None,
            server: Some(server),
            connections: HashMap::new(),
            routes: HashMap::new(),
            route_ids: HashMap::new(),
            accepts: VecDeque::new(),
            pending: VecDeque::new(),
            pending_clients: HashMap::new(),
            next_handle: 0,
            live_connections: 0,
            handshaking: 0,
            live_handles: HashSet::new(),
            rng,
            closed: false,
        }
    }

    /// Creates a client endpoint.
    pub fn client(config: EndpointConfig, client: Arc<ClientConfig>, rng: Box<dyn RandomSource>) -> Self {
        Self {
            config,
            client: Some(client),
            server: None,
            connections: HashMap::new(),
            routes: HashMap::new(),
            route_ids: HashMap::new(),
            accepts: VecDeque::new(),
            pending: VecDeque::new(),
            pending_clients: HashMap::new(),
            next_handle: 0,
            live_connections: 0,
            handshaking: 0,
            live_handles: HashSet::new(),
            rng,
            closed: false,
        }
    }

    /// Returns the configured CID length.
    pub fn cid_len(&self) -> usize {
        self.config.cid_len
    }

    /// Returns the endpoint configuration.
    pub fn endpoint_config(&self) -> &EndpointConfig {
        &self.config
    }

    /// Returns whether the GREASE QUIC bit is allowed.
    pub fn grease_quic_bit(&self) -> bool {
        self.config.grease_quic_bit
    }

    /// Returns whether the endpoint is closed.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Closes the endpoint.
    pub fn close(&mut self) {
        self.closed = true;
    }

    /// Returns a connection by handle.
    pub fn connection_mut(&mut self, handle: ConnectionHandle) -> Option<&mut Connection> {
        self.connections.get_mut(&handle)
    }

    /// Returns a connection by handle.
    pub fn connection(&self, handle: ConnectionHandle) -> Option<&Connection> {
        self.connections.get(&handle)
    }

    /// Pops an accepted server connection.
    pub fn accept(&mut self) -> Option<ConnectionHandle> {
        self.accepts.pop_front()
    }

    /// Returns the number of live connections.
    pub fn connection_count(&self) -> usize {
        self.live_connections
    }

    /// Creates a client connection using the endpoint's default client
    /// configuration.
    pub fn connect(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<ConnectionHandle, EndpointError> {
        let client = self.client.clone().ok_or(EndpointError::MissingTls)?;
        self.connect_with(now, remote, server_name, client)
    }

    /// Creates a client connection with an explicit client configuration.
    pub fn connect_with(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        server_name: &str,
        client: Arc<ClientConfig>,
    ) -> Result<ConnectionHandle, EndpointError> {
        let version = client.version;
        let (handle, connection) = self.create_client_connection(now, remote, server_name, client.clone())?;
        self.insert_connection_existing(handle, connection);
        self.pending_clients.insert(
            handle,
            PendingClient {
                client,
                server_name: server_name.into(),
                version,
            },
        );
        Ok(handle)
    }

    /// Creates a client connection without inserting it into the endpoint.
    ///
    /// Used by the async facade, which moves the connection into a
    /// per-connection actor.
    pub fn create_client_connection(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        server_name: &str,
        client: Arc<ClientConfig>,
    ) -> Result<(ConnectionHandle, Connection), EndpointError> {
        if self.closed {
            return Err(EndpointError::Closed);
        }
        if self.live_connections >= self.config.max_connections {
            return Err(EndpointError::TooManyConnections);
        }
        let connection = Connection::new_client(now, remote, server_name, client, &self.config, &mut *self.rng)
            .map_err(|error| EndpointError::Transport(tls_transport_error(error.to_string())))?;
        let handle = self.allocate_handle();
        Ok((handle, connection))
    }

    /// Takes a connection out of the endpoint, leaving its routes intact.
    pub fn take_connection(&mut self, handle: ConnectionHandle) -> Option<Connection> {
        let connection = self.connections.remove(&handle)?;
        if connection.side() == Side::Server && !connection.is_handshake_confirmed() {
            self.handshaking = self.handshaking.saturating_sub(1);
        }
        if self.live_handles.remove(&handle) {
            self.live_connections = self.live_connections.saturating_sub(1);
        }
        Some(connection)
    }

    /// Removes a connection and all of its routes.
    pub fn remove_connection(&mut self, handle: ConnectionHandle) {
        if let Some(connection) = self.connections.remove(&handle)
            && connection.side() == Side::Server
            && !connection.is_handshake_confirmed()
        {
            self.handshaking = self.handshaking.saturating_sub(1);
        }
        if self.live_handles.remove(&handle) {
            self.live_connections = self.live_connections.saturating_sub(1);
        }
        self.pending_clients.remove(&handle);
        if let Some(ids) = self.route_ids.remove(&handle) {
            for id in ids {
                self.routes.remove(&id);
            }
        }
        self.accepts.retain(|value| *value != handle);
    }

    /// Replaces the connection IDs routed to `handle`.
    pub fn update_routes(&mut self, handle: ConnectionHandle, cids: &[ConnectionId]) {
        let old = self.route_ids.remove(&handle).unwrap_or_default();
        for cid in &old {
            if !cids.contains(cid) {
                self.routes.remove(cid);
            }
        }
        for cid in cids {
            self.routes.insert(cid.clone(), handle);
        }
        self.route_ids.insert(handle, cids.to_vec());
    }

    /// Pops an endpoint-generated datagram (Retry, Version Negotiation, or
    /// stateless reset).
    pub fn take_pending_datagram(&mut self) -> Option<PendingDatagram> {
        self.pending.pop_front()
    }

    /// Replaces the server configuration.
    pub fn set_server_config(&mut self, server: Option<Arc<ServerConfig>>) {
        self.server = server;
    }

    /// Replaces the client configuration.
    pub fn set_client_config(&mut self, client: Option<Arc<ClientConfig>>) {
        self.client = client;
    }

    /// Returns whether `data` is an Initial for a connection this endpoint does
    /// not route yet.
    fn is_new_initial(&self, data: &[u8]) -> bool {
        match packet::parse_invariant(data, self.config.cid_len, self.config.grease_quic_bit) {
            Ok((
                PacketHeader::Long {
                    packet_type: PacketType::Initial,
                    dst_cid,
                    ..
                },
                _,
            )) => !self.routes.contains_key(&dst_cid),
            _ => false,
        }
    }

    /// Processes an incoming datagram.
    pub fn handle_datagram(&mut self, now: Instant, remote: SocketAddr, data: Bytes) -> Result<(), EndpointError> {
        if self.server.is_some() && self.handshaking >= self.config.max_incoming && self.is_new_initial(&data) {
            // At the configured pre-handshake limit. Existing connections can
            // still make progress; only new server connections are refused.
            return Ok(());
        }
        match self.route_datagram(now, remote, &data)? {
            Route::Existing(handle) => {
                if let Some(connection) = self.connections.get_mut(&handle) {
                    let was_confirmed = connection.is_handshake_confirmed();
                    connection.on_datagram(now, remote, data);
                    if !was_confirmed && connection.is_handshake_confirmed() && connection.side() == Side::Server {
                        self.handshaking = self.handshaking.saturating_sub(1);
                    }
                    if connection.is_handshake_confirmed() {
                        self.pending_clients.remove(&handle);
                    }
                    self.sync_connection_routes(handle);
                    self.reap_handle(handle);
                }
            }
            Route::VersionNegotiate {
                handle,
                src_cid,
                versions,
            } => {
                self.handle_client_version_negotiation(now, handle, remote, &src_cid, &versions)?;
            }
            Route::Created {
                handle,
                mut connection,
            } => {
                connection.on_datagram(now, remote, data);
                if connection.side() == Side::Server && !connection.is_handshake_confirmed() {
                    self.handshaking = self.handshaking.saturating_add(1);
                }
                self.connections.insert(handle, *connection);
                self.accepts.push_back(handle);
                self.sync_connection_routes(handle);
                self.reap_handle(handle);
            }
            Route::Handled => {}
        }
        Ok(())
    }

    /// Creates a server connection from an Initial packet without inserting it
    /// or processing the datagram. Used by the async facade, which moves the
    /// connection into a per-connection actor.
    fn create_server_connection(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        data: &Bytes,
        header: PacketHeader,
    ) -> Result<Option<(ConnectionHandle, Connection)>, EndpointError> {
        if data.len() < 1200 {
            return Ok(None);
        }
        let Some(server) = self.server.clone() else {
            return Ok(None);
        };
        let PacketHeader::Long {
            packet_type: PacketType::Initial,
            version,
            dst_cid,
            src_cid,
            token,
            ..
        } = header
        else {
            return Ok(None);
        };
        if self.live_connections >= self.config.max_connections {
            return Ok(None);
        }

        let mut original_dcid = dst_cid.clone();
        let mut retry_scid = None;
        let mut local_cid = dst_cid.clone();
        let mut token_valid = false;
        if let Some(token_key) = self.config.token_key.as_ref() {
            if !token.is_empty()
                && let Some(parsed) = token_key.open(&token)
                && token_matches(&parsed, now, remote, version, TokenKind::Retry)
            {
                original_dcid = parsed.original_destination_connection_id.clone();
                retry_scid = Some(dst_cid.clone());
                local_cid = dst_cid.clone();
                token_valid = true;
            }
        } else {
            token_valid = true;
        }
        if self.config.retry && !token_valid {
            if let Some(token_key) = self.config.token_key.clone() {
                self.send_retry(now, remote, version, &src_cid, &dst_cid, &token_key, &server)?;
            }
            return Ok(None);
        }
        if !token_valid && self.config.retry {
            return Ok(None);
        }

        let local_cid = if retry_scid.is_some() {
            local_cid
        } else {
            random_cid(&mut *self.rng, self.config.cid_len)
        };
        let reset_token = match self.config.reset_key.as_ref() {
            Some(key) => key.token(&local_cid),
            None => {
                // Never advertise an all-zero stateless reset token: a peer
                // would then treat any datagram ending in 16 zero bytes as a
                // reset. Without a reset key the token is unused, but it must
                // still be unpredictable.
                let mut token = [0u8; 16];
                let _ = self.rng.fill(&mut token);
                token
            }
        };
        let mut params = crate::protocol::transport_params::TransportParameters {
            original_destination_connection_id: Some(original_dcid.clone()),
            max_idle_timeout: server
                .transport
                .max_idle_timeout
                .map(|timeout| timeout.as_millis() as u64),
            stateless_reset_token: Some(reset_token),
            max_udp_payload_size: u64::from(server.transport.max_udp_payload_size),
            initial_max_data: server.transport.receive_window,
            initial_max_stream_data_bidi_local: server.transport.stream_receive_window,
            initial_max_stream_data_bidi_remote: server.transport.stream_receive_window,
            initial_max_stream_data_uni: server.transport.stream_receive_window,
            initial_max_streams_bidi: server.transport.max_concurrent_bidi_streams,
            initial_max_streams_uni: server.transport.max_concurrent_uni_streams,
            ack_delay_exponent: u64::from(server.transport.ack_delay_exponent),
            max_ack_delay: server.transport.max_ack_delay.as_millis() as u64,
            disable_active_migration: !server.migration,
            active_connection_id_limit: server.transport.active_connection_id_limit,
            initial_source_connection_id: Some(local_cid.clone()),
            retry_source_connection_id: retry_scid.clone(),
            max_datagram_frame_size: server
                .transport
                .datagram_receive_buffer_size
                .map(|_| u64::from(server.transport.max_udp_payload_size.max(1200))),
            grease_quic_bit: server.transport.grease_quic_bit,
            preferred_address: server.transport.preferred_address.clone(),
            ..Default::default()
        };
        params.set_version_information(version, &self.config.supported_versions);
        let session = server
            .tls
            .start_session(version.to_u32(), &params.encode())
            .map_err(EndpointError::Transport)?;
        let initial_keys = server
            .tls
            .initial_keys(version.to_u32(), &dst_cid)
            .map_err(|_| EndpointError::Transport(tls_transport_error("initial keys")))?;
        let mut connection = Connection::new_server(
            now,
            remote,
            version,
            local_cid.clone(),
            src_cid,
            original_dcid.clone(),
            session,
            server.transport.clone(),
            retry_scid,
            server.migration,
            reset_token,
            &mut *self.rng,
        )
        .map_err(|_| EndpointError::Transport(tls_transport_error("random source failed")))?;
        connection.install_initial_keys(initial_keys);
        let handle = self.allocate_handle();
        self.register_route(handle, local_cid);
        self.register_route(handle, original_dcid);
        Ok(Some((handle, connection)))
    }

    /// Routes one incoming datagram without transferring ownership to a
    /// connection.
    pub fn route_datagram(&mut self, now: Instant, remote: SocketAddr, data: &Bytes) -> Result<Route, EndpointError> {
        if self.closed {
            return Err(EndpointError::Closed);
        }
        let (header, _) = match packet::parse_invariant(data, self.config.cid_len, self.config.grease_quic_bit) {
            Ok(value) => value,
            Err(PacketError::UnsupportedVersion(version)) => {
                if self.server.is_some() && data.len() >= 1200 {
                    self.send_version_negotiation(remote, data, version)?;
                }
                return Ok(Route::Handled);
            }
            Err(error) => return Err(EndpointError::Packet(error)),
        };

        if let PacketHeader::VersionNegotiate {
            dst_cid,
            src_cid,
            versions,
            ..
        } = &header
        {
            if let Some(handle) = self.routes.get(dst_cid).copied() {
                return Ok(Route::VersionNegotiate {
                    handle,
                    src_cid: src_cid.clone(),
                    versions: versions.clone(),
                });
            }
            return Ok(Route::Handled);
        }

        if let Some(handle) = self.routes.get(header.dst_cid()).copied() {
            return Ok(Route::Existing(handle));
        }

        if matches!(
            header,
            PacketHeader::Long {
                packet_type: PacketType::Initial,
                ..
            }
        ) && self.server.is_some()
        {
            return Ok(match self.create_server_connection(now, remote, data, header)? {
                Some((handle, connection)) => Route::Created {
                    handle,
                    connection: alloc::boxed::Box::new(connection),
                },
                None => Route::Handled,
            });
        }

        if self.server.is_some() {
            self.send_stateless_reset(remote, header.dst_cid(), data.len())?;
        }
        Ok(Route::Handled)
    }

    /// Produces the next outgoing packet.
    pub fn poll_transmit(&mut self, now: Instant, buf: &mut [u8]) -> Option<Transmit> {
        if let Some(pending) = self.pending.pop_front() {
            let len = pending.payload.len();
            if len <= buf.len() {
                buf[..len].copy_from_slice(&pending.payload);
                return Some(Transmit {
                    handle: ConnectionHandle(u64::MAX),
                    destination: pending.destination,
                    len,
                });
            }
        }
        let handles: Vec<ConnectionHandle> = self.connections.keys().copied().collect();
        for handle in handles {
            let transmit = self.connections.get_mut(&handle)?.poll_transmit(now, buf);
            if let Some(transmit) = transmit {
                self.sync_connection_routes(handle);
                self.reap_handle(handle);
                return Some(Transmit {
                    handle,
                    destination: transmit.destination,
                    len: transmit.len,
                });
            }
        }
        None
    }

    /// Returns the next timer deadline.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let mut timeout = None;
        for connection in self.connections.values() {
            if let Some(deadline) = connection.poll_timeout() {
                timeout = Some(timeout.map_or(deadline, |value: Instant| value.min(deadline)));
            }
        }
        timeout
    }

    /// Processes timers.
    pub fn handle_timeout(&mut self, now: Instant) {
        for connection in self.connections.values_mut() {
            connection.handle_timeout(now);
        }
        let closed: Vec<ConnectionHandle> = self
            .connections
            .iter()
            .filter(|(_, connection)| connection.state() == crate::protocol::connection::State::Closed)
            .map(|(handle, _)| *handle)
            .collect();
        for handle in closed {
            self.reap_handle(handle);
        }
    }

    /// Closes every connection.
    pub fn close_all(&mut self, code: u64, reason: &[u8]) {
        for connection in self.connections.values_mut() {
            connection.close(code, reason);
        }
        self.closed = true;
    }

    /// Removes closed connections and their routes.
    pub fn reap(&mut self) {
        let closed: Vec<ConnectionHandle> = self
            .connections
            .iter()
            .filter(|(_, connection)| connection.state() == crate::protocol::connection::State::Closed)
            .map(|(handle, _)| *handle)
            .collect();
        for handle in closed {
            self.reap_handle(handle);
        }
    }

    fn allocate_handle(&mut self) -> ConnectionHandle {
        let handle = ConnectionHandle(self.next_handle);
        self.next_handle = self.next_handle.wrapping_add(1);
        self.live_connections = self.live_connections.saturating_add(1);
        self.live_handles.insert(handle);
        handle
    }

    fn insert_connection_existing(&mut self, handle: ConnectionHandle, connection: Connection) {
        self.register_route(handle, connection.local_cid().clone());
        self.connections.insert(handle, connection);
    }

    fn register_route(&mut self, handle: ConnectionHandle, cid: ConnectionId) {
        self.routes.insert(cid.clone(), handle);
        self.route_ids.entry(handle).or_default().push(cid);
    }

    /// Reconciles the endpoint's datagram routes with the connection's
    /// currently issued local CIDs.
    fn sync_connection_routes(&mut self, handle: ConnectionHandle) {
        let Some(connection) = self.connections.get(&handle) else {
            return;
        };
        let mut current: Vec<ConnectionId> = connection.local_cids().map(|cid| cid.cid.clone()).collect();
        let confirmed = connection.is_handshake_confirmed();
        let old = self.route_ids.remove(&handle).unwrap_or_default();
        for cid in &old {
            if confirmed && !current.contains(cid) {
                self.routes.remove(cid);
            } else if !confirmed && !current.contains(cid) {
                // Keep the original destination CID reachable while the
                // client may still retransmit Initial packets.
                current.push(cid.clone());
            }
        }
        for cid in &current {
            self.routes.insert(cid.clone(), handle);
        }
        self.route_ids.insert(handle, current);
    }

    fn reap_handle(&mut self, handle: ConnectionHandle) {
        if self
            .connections
            .get(&handle)
            .is_some_and(|connection| connection.state() != crate::protocol::connection::State::Closed)
        {
            return;
        }
        if let Some(connection) = self.connections.remove(&handle)
            && connection.side() == Side::Server
            && !connection.is_handshake_confirmed()
        {
            self.handshaking = self.handshaking.saturating_sub(1);
        }
        if self.live_handles.remove(&handle) {
            self.live_connections = self.live_connections.saturating_sub(1);
        }
        self.pending_clients.remove(&handle);
        if let Some(ids) = self.route_ids.remove(&handle) {
            for id in ids {
                self.routes.remove(&id);
            }
        }
        self.accepts.retain(|value| *value != handle);
    }

    fn save_pending(&mut self, destination: SocketAddr, payload: Vec<u8>) {
        // Endpoint-generated datagrams (Retry, VN, stateless reset) are
        // attacker-triggerable. Bound the queue so a spoofing flood cannot
        // grow it without limit if the driver is slow to drain it.
        while self.pending.len() >= 1024 {
            self.pending.pop_front();
        }
        self.pending.push_back(PendingDatagram {
            destination,
            payload: Bytes::from(payload),
        });
    }

    fn handle_client_version_negotiation(
        &mut self,
        now: Instant,
        handle: ConnectionHandle,
        remote: SocketAddr,
        src_cid: &ConnectionId,
        versions: &Bytes,
    ) -> Result<(), EndpointError> {
        let Some(pending) = self.pending_clients.get(&handle) else {
            return Ok(());
        };
        let Some(connection) = self.connections.get(&handle) else {
            return Ok(());
        };
        if connection.is_handshake_confirmed() || connection.is_closed() {
            return Ok(());
        }
        // RFC 9000 §6: the source CID must echo the destination CID we sent,
        // and the version list must not contain the version we are using.
        if src_cid != connection.remote_cid() {
            return Ok(());
        }
        if versions.is_empty() || !versions.len().is_multiple_of(4) {
            return Ok(());
        }
        let current = connection.version().to_u32();
        let mut chosen = None;
        let mut seen: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
        let (chunks, _) = versions.as_chunks::<4>();
        for chunk in chunks {
            let value = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if value == 0 || seen.contains(&value) {
                return Ok(());
            }
            if value == current {
                // Spurious: a server that accepts our version must not send VN.
                return Ok(());
            }
            seen.push(value);
            if chosen.is_none()
                && Version::from_u32(value).is_some()
                && pending.client.supported_versions.contains(&value)
            {
                chosen = Some(value);
            }
        }
        let Some(value) = chosen else {
            if let Some(connection) = self.connections.get_mut(&handle) {
                connection.fail_handshake("no mutually supported QUIC version");
            }
            self.pending_clients.remove(&handle);
            return Err(EndpointError::UnsupportedVersion);
        };
        let version = Version::from_u32(value).expect("checked above");
        let connection = Connection::new_client_with_version(
            now,
            remote,
            &pending.server_name,
            pending.client.clone(),
            version,
            &self.config,
            &mut *self.rng,
        )
        .map_err(|error| EndpointError::Transport(tls_transport_error(error.to_string())))?;
        // Replace the connection while preserving the external handle.
        if let Some(ids) = self.route_ids.remove(&handle) {
            for id in ids {
                self.routes.remove(&id);
            }
        }
        let local_cid = connection.local_cid().clone();
        self.connections.insert(handle, connection);
        self.register_route(handle, local_cid);
        if let Some(pending) = self.pending_clients.get_mut(&handle) {
            pending.version = version;
        }
        Ok(())
    }

    fn send_version_negotiation(
        &mut self,
        remote: SocketAddr,
        datagram: &[u8],
        version: u32,
    ) -> Result<(), EndpointError> {
        let Some((dst_cid, src_cid)) = parse_version_negotiation_cids(datagram) else {
            return Ok(());
        };
        let mut out = Vec::new();
        packet::encode_version_negotiation(&mut out, &src_cid, &dst_cid, &self.config.supported_versions);
        let _ = version;
        self.save_pending(remote, out);
        Ok(())
    }

    fn send_retry(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        version: Version,
        client_scid: &ConnectionId,
        original_dcid: &ConnectionId,
        token_key: &TokenKey,
        server: &ServerConfig,
    ) -> Result<(), EndpointError> {
        let retry_scid = random_cid(&mut *self.rng, self.config.cid_len);
        let Some(token) = token_key
            .seal(
                &mut *self.rng,
                version,
                TokenKind::Retry,
                now.to_micros(),
                remote,
                original_dcid.clone(),
            )
            .map_err(|_| EndpointError::Transport(tls_transport_error("token generation failed")))?
        else {
            return Ok(());
        };
        let mut out = Vec::new();
        out.push(0xc0 | (version.packet_type_bits(PacketType::Retry) << 4));
        out.extend_from_slice(&version.to_u32().to_be_bytes());
        client_scid.encode_long(&mut out);
        retry_scid.encode_long(&mut out);
        out.extend_from_slice(&token);
        let tag = server.tls.retry_tag(version.to_u32(), original_dcid, &out);
        out.extend_from_slice(&tag);
        self.save_pending(remote, out);
        Ok(())
    }

    fn send_stateless_reset(
        &mut self,
        remote: SocketAddr,
        dcid: &ConnectionId,
        received_len: usize,
    ) -> Result<(), EndpointError> {
        let Some(key) = self.config.reset_key.as_ref() else {
            return Ok(());
        };
        if received_len <= 21 {
            return Ok(());
        }
        let len = (received_len - 1).clamp(21, 1200);
        let mut out = vec![0u8; len];
        self.rng
            .fill(&mut out[..len - 16])
            .map_err(|_| EndpointError::Transport(tls_transport_error("random source failed")))?;
        // Format as a short-header packet (header form 0, fixed bit 1).
        out[0] &= 0x7f;
        out[0] |= 0x40;
        out[len - 16..].copy_from_slice(&key.token(dcid));
        self.save_pending(remote, out);
        Ok(())
    }
}

fn random_cid(rng: &mut dyn RandomSource, len: usize) -> ConnectionId {
    let len = len.min(crate::protocol::cid::MAX_CID_LEN);
    let mut bytes = [0u8; crate::protocol::cid::MAX_CID_LEN];
    let _ = rng.fill(&mut bytes[..len]);
    ConnectionId::new(&bytes[..len]).unwrap_or_else(|| ConnectionId::new(&[]).expect("empty CID"))
}

fn token_matches(token: &Token, now: Instant, remote: SocketAddr, version: Version, kind: TokenKind) -> bool {
    token.version == version
        && token.kind == kind
        && token.address == remote
        && now.to_micros().saturating_sub(token.issued_at) <= 60_000_000
}

fn parse_version_negotiation_cids(datagram: &[u8]) -> Option<(ConnectionId, ConnectionId)> {
    if datagram.len() < 7 || datagram[0] & 0x80 == 0 {
        return None;
    }
    let mut cursor = 5usize;
    let (dcid, consumed) = ConnectionId::decode_long(&datagram[cursor..])?;
    cursor += consumed;
    let (scid, _) = ConnectionId::decode_long(&datagram[cursor..])?;
    Some((dcid, scid))
}
