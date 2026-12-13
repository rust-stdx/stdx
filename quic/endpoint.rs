//! Tokio async facade for the sans-IO QUIC endpoint.

use alloc::string::String;
use core::{
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll},
    time::Duration,
};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, RwLock};

use bytes::Bytes;
use tokio::{
    net::UdpSocket,
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
    time::sleep,
};

pub(crate) use crate::protocol::config::TransportConfig;
use crate::{
    connection::{ClientFactory, Command, Connection},
    protocol::{
        self, config as proto_config, crypto,
        endpoint::ConnectionHandle,
        error::{ConnectionError, SendDatagramError},
        token::{ResetKey, TokenKey},
    },
};

/// A Tokio runtime marker used by [`Endpoint::new`].
#[derive(Debug, Clone, Copy)]
pub struct Runtime;

/// Returns a Tokio runtime marker.
pub fn default_runtime() -> Option<Runtime> {
    Some(Runtime)
}

/// Endpoint configuration.
#[derive(Clone, Default)]
pub struct EndpointConfig {
    pub(crate) inner: proto_config::EndpointConfig,
}

impl EndpointConfig {
    /// Creates a configuration with a stateless-reset key.
    pub fn new(reset_key: Arc<ResetKey>) -> Self {
        Self {
            inner: proto_config::EndpointConfig {
                reset_key: Some(reset_key),
                ..Default::default()
            },
        }
    }

    /// Sets the connection ID length.
    pub fn cid_len(&mut self, value: usize) {
        self.inner.cid_len = value;
    }

    /// Sets the maximum number of live connections.
    pub fn max_connections(&mut self, value: usize) {
        self.inner.max_connections = value;
    }

    /// Sets the maximum number of pre-handshake connections.
    pub fn max_incoming(&mut self, value: usize) {
        self.inner.max_incoming = value;
    }

    /// Enables or disables Retry.
    pub fn retry(&mut self, value: bool) {
        self.inner.retry = value;
    }

    /// Sets the address-validation token key.
    pub fn token_key(&mut self, value: Arc<TokenKey>) {
        self.inner.token_key = Some(value);
    }

    /// Sets the supported versions.
    pub fn supported_versions(&mut self, versions: alloc::vec::Vec<u32>) {
        self.inner.supported_versions = versions;
    }
}

/// Client connection configuration.
#[derive(Clone)]
pub struct ClientConfig {
    pub(crate) inner: proto_config::ClientConfig,
}

impl ClientConfig {
    /// Creates a client configuration from a TLS adapter.
    pub fn new(tls: Arc<dyn crypto::ClientConfig>) -> Self {
        Self {
            inner: proto_config::ClientConfig::new(tls),
        }
    }

    /// Sets the transport configuration.
    pub fn transport_config(&mut self, transport: Arc<TransportConfig>) {
        self.inner.transport = transport;
    }

    /// Sets the preferred QUIC version.
    pub fn version(&mut self, version: crate::protocol::version::Version) {
        self.inner.version = version;
    }

    /// Sets the versions advertised in `version_information`, in preference
    /// order. A Version Negotiation fallback must appear in this list.
    pub fn supported_versions(&mut self, versions: alloc::vec::Vec<u32>) {
        self.inner.supported_versions = versions;
    }
}

/// Server connection configuration.
#[derive(Clone)]
pub struct ServerConfig {
    pub(crate) inner: proto_config::ServerConfig,
    pub(crate) token_key: Option<Arc<TokenKey>>,
}

impl ServerConfig {
    /// Creates a server configuration from a TLS adapter and token key.
    pub fn new(tls: Arc<dyn crypto::ServerConfig>, token_key: Arc<TokenKey>) -> Self {
        Self {
            inner: proto_config::ServerConfig::new(tls),
            token_key: Some(token_key),
        }
    }

    /// Sets the transport configuration.
    pub fn transport_config(&mut self, transport: Arc<TransportConfig>) {
        self.inner.transport = transport;
    }

    /// Enables or disables NAT rebinding path validation.
    pub fn migration(&mut self, value: bool) {
        self.inner.migration = value;
    }

    /// Sets the maximum number of concurrent incoming handshakes.
    pub fn max_incoming(&mut self, value: usize) {
        self.inner.max_incoming = value;
    }
}

pub(crate) struct ConnectionInfo {
    pub(crate) remote: SocketAddr,
    pub(crate) remote_cid: Option<crate::ConnectionId>,
    pub(crate) handshake: Option<crypto::HandshakeData>,
    pub(crate) established: bool,
    pub(crate) migration_disabled: bool,
    pub(crate) migrating: bool,
    pub(crate) datagram_max_peer: usize,
    pub(crate) datagram_send_capacity: usize,
    pub(crate) datagram_recv_capacity: usize,
}

impl ConnectionInfo {
    fn new(connection: &protocol::connection::Connection) -> Self {
        Self {
            remote: connection.remote_address(),
            remote_cid: Some(connection.remote_cid().clone()),
            handshake: connection.handshake_data(),
            established: connection.is_handshake_confirmed(),
            migration_disabled: connection.migration_disabled(),
            migrating: false,
            datagram_max_peer: connection.datagram_max_peer(),
            datagram_send_capacity: connection.datagram_send_buffer_size(),
            datagram_recv_capacity: connection.datagram_receive_buffer_size(),
        }
    }
}

pub(crate) struct ConnectionShared {
    watch: watch::Sender<u64>,
    pub(crate) closed: AtomicBool,
    pub(crate) error: StdMutex<Option<ConnectionError>>,
    pub(crate) info: StdMutex<ConnectionInfo>,
    send_datagrams: StdMutex<alloc::collections::VecDeque<Bytes>>,
    send_datagram_bytes: core::sync::atomic::AtomicUsize,
    recv_datagrams: StdMutex<alloc::collections::VecDeque<Bytes>>,
    recv_datagram_bytes: core::sync::atomic::AtomicUsize,
}

impl ConnectionShared {
    fn new(connection: &protocol::connection::Connection) -> Self {
        Self {
            watch: watch::channel(0).0,
            closed: AtomicBool::new(false),
            error: StdMutex::new(None),
            info: StdMutex::new(ConnectionInfo::new(connection)),
            send_datagrams: StdMutex::new(alloc::collections::VecDeque::new()),
            send_datagram_bytes: core::sync::atomic::AtomicUsize::new(0),
            recv_datagrams: StdMutex::new(alloc::collections::VecDeque::new()),
            recv_datagram_bytes: core::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(crate) fn set_closed(&self, error: ConnectionError) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            *lock(&self.error) = Some(error);
            self.watch.send_modify(|value| *value = value.wrapping_add(1));
        }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.watch.subscribe()
    }

    pub(crate) fn wake(&self) {
        self.watch.send_modify(|value| *value = value.wrapping_add(1));
    }

    pub(crate) fn push_send(&self, data: Bytes) -> Result<(), SendDatagramError> {
        let (max, capacity) = {
            let info = lock(&self.info);
            (info.datagram_max_peer, info.datagram_send_capacity)
        };
        if max == 0 {
            return Err(SendDatagramError::UnsupportedByPeer);
        }
        if data.len() > max {
            return Err(SendDatagramError::TooLarge);
        }
        let mut queue = lock(&self.send_datagrams);
        let bytes = self.send_datagram_bytes.load(Ordering::Acquire);
        if queue.len() >= 1024 || bytes.saturating_add(data.len()) > capacity {
            return Err(SendDatagramError::Full);
        }
        queue.push_back(data.clone());
        self.send_datagram_bytes.fetch_add(data.len(), Ordering::AcqRel);
        Ok(())
    }

    pub(crate) fn pop_send(&self) -> Option<Bytes> {
        let mut queue = lock(&self.send_datagrams);
        let data = queue.pop_front()?;
        self.send_datagram_bytes.fetch_sub(data.len(), Ordering::AcqRel);
        Some(data)
    }

    pub(crate) fn requeue_send(&self, data: Bytes) {
        let mut queue = lock(&self.send_datagrams);
        queue.push_front(data.clone());
        self.send_datagram_bytes.fetch_add(data.len(), Ordering::AcqRel);
    }

    pub(crate) fn push_recv(&self, data: Bytes) {
        let capacity = lock(&self.info).datagram_recv_capacity;
        let mut queue = lock(&self.recv_datagrams);
        let bytes = self.recv_datagram_bytes.load(Ordering::Acquire);
        if queue.len() >= 1024 || bytes.saturating_add(data.len()) > capacity {
            return;
        }
        queue.push_back(data.clone());
        self.recv_datagram_bytes.fetch_add(data.len(), Ordering::AcqRel);
        self.wake();
    }

    pub(crate) fn pop_recv(&self) -> Option<Bytes> {
        let mut queue = lock(&self.recv_datagrams);
        let data = queue.pop_front()?;
        self.recv_datagram_bytes.fetch_sub(data.len(), Ordering::AcqRel);
        Some(data)
    }

    pub(crate) fn datagram_readable(&self) -> bool {
        !lock(&self.recv_datagrams).is_empty()
    }
}

pub(crate) struct ActorHandle {
    pub(crate) datagrams: mpsc::Sender<(SocketAddr, Bytes)>,
    pub(crate) commands: mpsc::UnboundedSender<Command>,
    pub(crate) shared: Arc<ConnectionShared>,
}

struct ActorEntry {
    actor: Arc<ActorHandle>,
    cids: alloc::vec::Vec<crate::ConnectionId>,
    established: AtomicBool,
}

pub(crate) enum ActorEvent {
    Routes {
        handle: ConnectionHandle,
        cids: alloc::vec::Vec<crate::ConnectionId>,
    },
    Established {
        handle: ConnectionHandle,
    },
    Transmit {
        destination: SocketAddr,
        packet: alloc::vec::Vec<u8>,
    },
    Closed {
        handle: ConnectionHandle,
    },
}

pub(crate) struct EndpointInner {
    pub(crate) router: StdMutex<protocol::endpoint::Endpoint>,
    pub(crate) socket: Arc<UdpSocket>,
    pub(crate) cid_len: usize,
    pub(crate) grease_quic_bit: bool,
    // The driver task reads and writes this map, so the lock is uncontended on
    // the server data path. If route access becomes concurrent, a concurrent
    // map (for example DashMap with a fast hasher) is likely a better fit than
    // hand-sharding this lock.
    routes: RwLock<hashbrown::HashMap<crate::ConnectionId, Arc<ActorHandle>>>,
    actors: StdMutex<hashbrown::HashMap<ConnectionHandle, ActorEntry>>,
    accept_watch: watch::Sender<u64>,
    accepts: StdMutex<alloc::collections::VecDeque<ConnectionHandle>>,
    pub(crate) event_tx: mpsc::Sender<ActorEvent>,
    pub(crate) wake: Notify,
    pub(crate) closed: AtomicBool,
    pub(crate) local_addr: SocketAddr,
    pub(crate) clock: Clock,
    max_udp: core::sync::atomic::AtomicUsize,
    handshaking: AtomicUsize,
}

impl EndpointInner {
    fn wake_accepts(&self) {
        self.accept_watch.send_modify(|value| *value = value.wrapping_add(1));
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Clock {
    base: std::time::Instant,
}

impl Clock {
    fn new() -> Self {
        Self {
            base: std::time::Instant::now(),
        }
    }

    pub(crate) fn now(self) -> protocol::time::Instant {
        protocol::time::Instant::from_micros(self.base.elapsed().as_micros() as u64)
    }

    pub(crate) fn duration_until(self, instant: protocol::time::Instant) -> Duration {
        instant.duration_since(self.now())
    }
}

/// A Tokio QUIC endpoint.
#[derive(Clone)]
pub struct Endpoint {
    pub(crate) inner: Arc<EndpointInner>,
    _driver: Arc<JoinHandle<()>>,
    _lifetime: Arc<()>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // Cloning an endpoint must not close it; only the last handle does.
        if Arc::strong_count(&self._lifetime) == 1 {
            self.close(0, b"endpoint dropped");
        }
    }
}

impl Endpoint {
    /// Creates an endpoint from a bound standard UDP socket.
    pub fn new(
        config: EndpointConfig,
        server: Option<ServerConfig>,
        socket: std::net::UdpSocket,
        _runtime: Runtime,
    ) -> std::io::Result<Self> {
        socket.set_nonblocking(true)?;
        let socket = UdpSocket::from_std(socket)?;
        Self::from_tokio(config, server, socket)
    }

    /// Creates a client endpoint from a socket.
    pub fn client(config: EndpointConfig, socket: std::net::UdpSocket) -> std::io::Result<Self> {
        Self::new(config, None, socket, Runtime)
    }

    /// Creates a server endpoint from a socket.
    pub fn server(config: EndpointConfig, server: ServerConfig, socket: std::net::UdpSocket) -> std::io::Result<Self> {
        Self::new(config, Some(server), socket, Runtime)
    }

    fn from_tokio(config: EndpointConfig, server: Option<ServerConfig>, socket: UdpSocket) -> std::io::Result<Self> {
        let local_addr = socket.local_addr()?;
        let max_udp = server
            .as_ref()
            .map(|server| usize::from(server.inner.transport.max_udp_payload_size.max(1200)))
            .unwrap_or(2048)
            .max(2048);
        let mut core_config = config.inner;
        if let Some(server) = &server {
            core_config.max_incoming = server.inner.max_incoming;
        }
        let cid_len = core_config.cid_len;
        let grease_quic_bit = core_config.grease_quic_bit;
        let proto_server = server.map(|server| {
            core_config.token_key = server.token_key.clone();
            Arc::new(server.inner)
        });
        let core =
            protocol::endpoint::Endpoint::new(core_config, None, proto_server, Box::new(crate::SystemRandom::new()));
        let (event_tx, event_rx) = mpsc::channel(2048);
        let inner = Arc::new(EndpointInner {
            router: StdMutex::new(core),
            socket: Arc::new(socket),
            cid_len,
            grease_quic_bit,
            routes: RwLock::new(hashbrown::HashMap::new()),
            actors: StdMutex::new(hashbrown::HashMap::new()),
            accept_watch: watch::channel(0).0,
            accepts: StdMutex::new(alloc::collections::VecDeque::new()),
            event_tx,
            wake: Notify::new(),
            closed: AtomicBool::new(false),
            local_addr,
            clock: Clock::new(),
            max_udp: core::sync::atomic::AtomicUsize::new(max_udp),
            handshaking: AtomicUsize::new(0),
        });
        let driver = tokio::spawn(driver(inner.clone(), event_rx));
        Ok(Self {
            inner,
            _driver: Arc::new(driver),
            _lifetime: Arc::new(()),
        })
    }

    /// Returns the bound address.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.inner.local_addr)
    }

    /// Accepts an incoming server connection.
    pub async fn accept(&self) -> Option<Incoming> {
        loop {
            let mut changed = self.inner.accept_watch.subscribe();
            let handle = lock(&self.inner.accepts).pop_front();
            if let Some(handle) = handle {
                let actor = lock(&self.inner.actors).get(&handle).map(|entry| entry.actor.clone());
                if let Some(actor) = actor {
                    let remote = lock(&actor.shared.info).remote;
                    return Some(Incoming {
                        endpoint: self.clone(),
                        handle,
                        actor,
                        remote,
                        consumed: false,
                    });
                }
                continue;
            }
            if self.inner.closed.load(Ordering::Acquire) {
                return None;
            }
            let _ = changed.changed().await;
        }
    }

    /// Connects to a remote server.
    pub fn connect_with(
        &self,
        config: ClientConfig,
        addr: SocketAddr,
        server_name: &str,
    ) -> Result<Connecting, ConnectionError> {
        let addr = protocol::normalize_addr(addr);
        let now = self.inner.clock.now();
        let client = Arc::new(config.inner);
        self.inner
            .max_udp
            .fetch_max(usize::from(client.transport.max_udp_payload_size.max(1200)), Ordering::AcqRel);
        let (handle, connection) = {
            let mut router = lock(&self.inner.router);
            router
                .create_client_connection(now, addr, server_name, client.clone())
                .map_err(map_connect)?
        };
        let factory = ClientFactory {
            config: client,
            server_name: server_name.into(),
            endpoint_config: lock(&self.inner.router).endpoint_config().clone(),
        };
        let actor = spawn_actor(&self.inner, handle, connection, Some(factory), false);
        Ok(Connecting::new(Connection::from_actor(self.clone(), handle, actor)))
    }

    /// Closes the endpoint and all connections.
    pub fn close(&self, code: u64, reason: &[u8]) {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        lock(&self.inner.router).close();
        let actors: alloc::vec::Vec<_> = lock(&self.inner.actors)
            .values()
            .map(|entry| entry.actor.commands.clone())
            .collect();
        for commands in actors {
            let _ = commands.send(Command::Close {
                code,
                reason: Bytes::copy_from_slice(reason),
            });
        }
        self.inner.wake_accepts();
        self.inner.wake.notify_one();
    }

    /// Returns the number of live connections.
    pub fn connection_count(&self) -> usize {
        lock(&self.inner.router).connection_count()
    }

    /// Waits until all connections are closed.
    pub async fn wait_idle(&self) {
        loop {
            if lock(&self.inner.actors).is_empty() {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// Replaces the server configuration.
    pub fn set_server_config(&self, server: Option<ServerConfig>) {
        if let Some(server) = &server {
            self.inner.max_udp.fetch_max(
                usize::from(server.inner.transport.max_udp_payload_size.max(1200)),
                Ordering::AcqRel,
            );
        }
        let mut router = lock(&self.inner.router);
        router.set_server_config(server.map(|server| Arc::new(server.inner)));
    }
}

/// An incoming server connection.
pub struct Incoming {
    endpoint: Endpoint,
    handle: ConnectionHandle,
    actor: Arc<ActorHandle>,
    remote: SocketAddr,
    consumed: bool,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        // An incoming connection that is never accepted has no way to be used
        // or closed by the application. Closing it here frees the handshaking
        // slot immediately instead of waiting for the idle timeout.
        if !self.consumed {
            let _ = self.actor.commands.send(Command::Close {
                code: 0,
                reason: Bytes::from_static(b"incoming connection dropped"),
            });
        }
    }
}

impl Incoming {
    /// Returns the remote address.
    pub fn remote_address(&self) -> SocketAddr {
        self.remote
    }

    /// Returns whether the connection may be retried.
    pub fn may_retry(&self) -> bool {
        false
    }

    /// Retries the connection.
    pub fn retry(&self) -> Result<(), RetryError> {
        Err(RetryError)
    }

    /// Accepts the connection and waits for the handshake.
    pub fn accept(mut self) -> Result<Connecting, ConnectionError> {
        self.consumed = true;
        let endpoint = self.endpoint.clone();
        let connection = Connection::from_actor(endpoint, self.handle, self.actor.clone());
        Ok(Connecting::new(connection))
    }
}

/// A Retry failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryError;

impl core::fmt::Display for RetryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("retry is handled by the endpoint")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RetryError {}

/// A future that resolves once the handshake completes.
pub struct Connecting {
    fut: Pin<Box<dyn Future<Output = Result<Connection, ConnectionError>> + Send>>,
}

impl Connecting {
    fn new(connection: Connection) -> Self {
        let future_connection = connection.clone();
        Self {
            fut: Box::pin(async move {
                future_connection.wait_handshake().await?;
                Ok(future_connection)
            }),
        }
    }
}

impl Future for Connecting {
    type Output = Result<Connection, ConnectionError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.fut.as_mut().poll(cx)
    }
}

fn spawn_actor(
    inner: &Arc<EndpointInner>,
    handle: ConnectionHandle,
    connection: protocol::connection::Connection,
    factory: Option<ClientFactory>,
    accept: bool,
) -> Arc<ActorHandle> {
    let (datagram_tx, datagram_rx) = mpsc::channel(2048);
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let shared = Arc::new(ConnectionShared::new(&connection));
    let cids = connection.route_cids();
    lock(&inner.router).update_routes(handle, &cids);
    let actor = Arc::new(ActorHandle {
        datagrams: datagram_tx,
        commands: command_tx,
        shared: shared.clone(),
    });
    {
        let mut routes = inner.routes.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        for cid in &cids {
            routes.insert(cid.clone(), actor.clone());
        }
    }
    lock(&inner.actors).insert(
        handle,
        ActorEntry {
            actor: actor.clone(),
            cids,
            established: AtomicBool::new(false),
        },
    );
    if accept {
        inner.handshaking.fetch_add(1, Ordering::AcqRel);
        lock(&inner.accepts).push_back(handle);
        inner.wake_accepts();
    }
    tokio::spawn(crate::connection::run_actor(
        connection,
        command_rx,
        datagram_rx,
        shared,
        handle,
        inner.clock,
        inner.event_tx.clone(),
        factory,
    ));
    let _ = actor.commands.send(Command::Wake);
    actor
}

async fn driver(inner: Arc<EndpointInner>, mut events: mpsc::Receiver<ActorEvent>) {
    loop {
        if inner.closed.load(Ordering::Acquire) && lock(&inner.actors).is_empty() {
            break;
        }
        let max_udp = inner.max_udp.load(Ordering::Acquire).max(1200);
        let mut recv_buf = bytes::BytesMut::with_capacity(max_udp);
        tokio::select! {
            result = inner.socket.recv_buf_from(&mut recv_buf) => {
                if let Ok((len, remote)) = result
                    && len > 0
                {
                    route_datagram(&inner, remote, recv_buf.freeze()).await;
                }
            }
            Some(event) = events.recv() => handle_event(&inner, event).await,
            _ = inner.wake.notified() => {}
        }
    }
}

async fn route_datagram(inner: &Arc<EndpointInner>, remote: SocketAddr, data: Bytes) {
    let remote = protocol::normalize_addr(remote);
    if let Ok((header, _)) = protocol::packet::parse_invariant(&data, inner.cid_len, inner.grease_quic_bit)
        && let Some(actor) = inner
            .routes
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(header.dst_cid())
            .cloned()
    {
        if let protocol::packet::PacketHeader::VersionNegotiate {
            src_cid,
            versions,
            ..
        } = header
        {
            let _ = actor.commands.send(Command::VersionNegotiate {
                src_cid,
                versions,
            });
        } else {
            let _ = actor.datagrams.try_send((remote, data));
        }
        return;
    }

    let now = inner.clock.now();
    if matches!(
        protocol::packet::parse_invariant(&data, inner.cid_len, inner.grease_quic_bit),
        Ok((
            protocol::packet::PacketHeader::Long {
                packet_type: protocol::packet::PacketType::Initial,
                ..
            },
            _
        ))
    ) {
        let max_incoming = lock(&inner.router).endpoint_config().max_incoming;
        if inner.handshaking.load(Ordering::Acquire) >= max_incoming {
            return;
        }
    }
    let route = {
        let mut router = lock(&inner.router);
        router.route_datagram(now, remote, &data)
    };
    match route {
        Ok(protocol::endpoint::Route::Existing(handle)) => {
            let actor = lock(&inner.actors).get(&handle).map(|entry| entry.actor.clone());
            if let Some(actor) = actor {
                let _ = actor.datagrams.try_send((remote, data));
            }
        }
        Ok(protocol::endpoint::Route::VersionNegotiate {
            handle,
            src_cid,
            versions,
        }) => {
            let commands = lock(&inner.actors)
                .get(&handle)
                .map(|entry| entry.actor.commands.clone());
            if let Some(commands) = commands {
                let _ = commands.send(Command::VersionNegotiate {
                    src_cid,
                    versions,
                });
            }
        }
        Ok(protocol::endpoint::Route::Created {
            handle,
            connection,
        }) => {
            let actor = spawn_actor(inner, handle, *connection, None, true);
            let _ = actor.datagrams.try_send((remote, data));
        }
        Ok(protocol::endpoint::Route::Handled) => {}
        Err(_) => {}
    }

    let pending: alloc::vec::Vec<_> = {
        let mut router = lock(&inner.router);
        let mut pending = alloc::vec::Vec::new();
        while let Some(datagram) = router.take_pending_datagram() {
            pending.push(datagram);
        }
        pending
    };
    for datagram in pending {
        let destination = socket_destination(inner.local_addr, datagram.destination);
        let _ = inner.socket.send_to(&datagram.payload, destination).await;
    }
}

async fn handle_event(inner: &Arc<EndpointInner>, event: ActorEvent) {
    match event {
        ActorEvent::Routes {
            handle,
            cids,
        } => {
            let old = {
                let mut actors = lock(&inner.actors);
                let Some(entry) = actors.get_mut(&handle) else {
                    return;
                };
                core::mem::replace(&mut entry.cids, cids.clone())
            };
            {
                let mut routes = inner.routes.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                for cid in &old {
                    if !cids.contains(cid) {
                        routes.remove(cid);
                    }
                }
                let actor = lock(&inner.actors).get(&handle).map(|entry| entry.actor.clone());
                if let Some(actor) = actor {
                    for cid in &cids {
                        routes.insert(cid.clone(), actor.clone());
                    }
                }
            }
            lock(&inner.router).update_routes(handle, &cids);
        }
        ActorEvent::Established {
            handle,
        } => {
            let newly = lock(&inner.actors)
                .get(&handle)
                .is_some_and(|entry| !entry.established.swap(true, Ordering::AcqRel));
            if newly {
                inner.handshaking.fetch_sub(1, Ordering::AcqRel);
            }
        }
        ActorEvent::Transmit {
            destination,
            packet,
        } => {
            let destination = socket_destination(inner.local_addr, destination);
            let _ = inner.socket.send_to(&packet, destination).await;
        }
        ActorEvent::Closed {
            handle,
        } => {
            let (cids, established) = {
                let mut actors = lock(&inner.actors);
                match actors.remove(&handle) {
                    Some(entry) => (entry.cids, entry.established.load(Ordering::Acquire)),
                    None => (alloc::vec::Vec::new(), true),
                }
            };
            if !established {
                inner.handshaking.fetch_sub(1, Ordering::AcqRel);
            }
            if !cids.is_empty() {
                let mut routes = inner.routes.write().unwrap_or_else(|poisoned| poisoned.into_inner());
                for cid in cids {
                    routes.remove(&cid);
                }
            }
            lock(&inner.router).remove_connection(handle);
            lock(&inner.accepts).retain(|value| *value != handle);
            inner.wake_accepts();
        }
    }
}

pub(crate) fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Maps an IPv4 destination to an IPv4-mapped IPv6 address when the socket is
/// IPv6.
///
/// Linux accepts a raw IPv4 `sockaddr` on a dual-stack IPv6 socket, but
/// BSD-derived platforms such as macOS reject it. Sending to an IPv4-mapped
/// destination avoids that rejection and also works on dual-stack Linux
/// sockets.
fn socket_destination(local: SocketAddr, destination: SocketAddr) -> SocketAddr {
    if local.is_ipv6()
        && let SocketAddr::V4(v4) = destination
    {
        return SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port());
    }
    destination
}

fn map_connect(error: protocol::endpoint::EndpointError) -> ConnectionError {
    match error {
        protocol::endpoint::EndpointError::TooManyConnections => ConnectionError::ConnectionClosed {
            code: 0,
            reason: String::from("too many connections"),
        },
        protocol::endpoint::EndpointError::Closed => ConnectionError::LocallyClosed,
        other => ConnectionError::Handshake(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use core::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    fn v4(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    fn v6(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)
    }

    #[test]
    fn ipv4_destinations_are_mapped_for_ipv6_sockets() {
        let local = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
        assert_eq!(
            socket_destination(local, v4(8443)),
            SocketAddr::new(IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()), 8443)
        );
    }

    #[test]
    fn ipv4_destinations_stay_native_for_ipv4_sockets() {
        assert_eq!(socket_destination(v4(0), v4(8443)), v4(8443));
    }

    #[test]
    fn ipv6_destinations_are_unchanged() {
        let local = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
        assert_eq!(socket_destination(local, v6(8443)), v6(8443));
    }
}
