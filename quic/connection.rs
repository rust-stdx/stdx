//! Async connection facade and per-connection driver.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{
    any::Any,
    net::{IpAddr, SocketAddr},
};

use bytes::{Bytes, BytesMut};
use tokio::sync::{mpsc, oneshot};

pub use crate::protocol::{
    assembler::Chunk,
    crypto::HandshakeData,
    error::{ConnectionError, ReadError, ReadExactError, SendDatagramError, WriteError},
};
use crate::{
    endpoint::{ActorEvent, ActorHandle, Clock, ConnectionShared, Endpoint, lock},
    protocol::{
        self,
        endpoint::ConnectionHandle,
        stream::{StreamId, StreamOpError},
    },
};

/// An error returned when a stream is already closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosedStream;

impl core::fmt::Display for ClosedStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("stream is closed")
    }
}

#[cfg(feature = "std")]
impl core::error::Error for ClosedStream {}

/// Everything the actor needs to recreate a client connection after Version
/// Negotiation.
pub(crate) struct ClientFactory {
    pub(crate) config: Arc<protocol::config::ClientConfig>,
    pub(crate) server_name: String,
    pub(crate) endpoint_config: protocol::config::EndpointConfig,
}

pub(crate) enum Command {
    Wake,
    OpenBi(oneshot::Sender<OpenReply>),
    OpenUni(oneshot::Sender<OpenReply>),
    AcceptBi(oneshot::Sender<Option<StreamId>>),
    AcceptUni(oneshot::Sender<Option<StreamId>>),
    Read {
        id: StreamId,
        max: usize,
        reply: oneshot::Sender<ReadReply>,
    },
    Write {
        id: StreamId,
        data: Bytes,
        reply: oneshot::Sender<Result<usize, WriteError>>,
    },
    Finish {
        id: StreamId,
    },
    Reset {
        id: StreamId,
        code: u64,
    },
    Stop {
        id: StreamId,
        code: u64,
    },
    IsStopped {
        id: StreamId,
        reply: oneshot::Sender<bool>,
    },
    IsReset {
        id: StreamId,
        reply: oneshot::Sender<bool>,
    },
    Migrate {
        remote: SocketAddr,
    },
    KeyUpdate,
    Close {
        code: u64,
        reason: Bytes,
    },
    VersionNegotiate {
        src_cid: crate::ConnectionId,
        versions: Bytes,
    },
}

pub(crate) enum OpenReply {
    Id(StreamId),
    Blocked,
    Closed,
}

type ReadWaiters = hashbrown::HashMap<StreamId, alloc::vec::Vec<(usize, oneshot::Sender<ReadReply>)>>;

pub(crate) enum ReadReply {
    Chunk(Chunk),
    Eof,
    Error(ReadError),
}

/// A Tokio QUIC connection.
#[derive(Clone)]
pub struct Connection {
    pub(crate) endpoint: Endpoint,
    pub(crate) handle: ConnectionHandle,
    pub(crate) commands: mpsc::UnboundedSender<Command>,
    pub(crate) shared: Arc<ConnectionShared>,
    _lifetime: Arc<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Only the last handle closes the connection. This makes dropping a
        // `Connecting` future (for example the loser of a happy-eyeballs race)
        // cancel the handshake immediately instead of leaving the actor alive
        // until the handshake or idle timeout.
        if Arc::strong_count(&self._lifetime) == 1 {
            let _ = self.commands.send(Command::Close {
                code: 0,
                reason: Bytes::from_static(b"connection handle dropped"),
            });
        }
    }
}

impl core::fmt::Debug for Connection {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Connection")
            .field("handle", &self.handle)
            .field("remote", &self.remote_address())
            .finish()
    }
}

impl Connection {
    pub(crate) fn from_actor(endpoint: Endpoint, handle: ConnectionHandle, actor: Arc<ActorHandle>) -> Self {
        Self {
            endpoint,
            handle,
            commands: actor.commands.clone(),
            shared: actor.shared.clone(),
            _lifetime: Arc::new(()),
        }
    }

    /// Returns a stable numeric identifier for logging.
    pub fn stable_id(&self) -> usize {
        self.handle.into_inner() as usize
    }

    /// Returns the remote address.
    pub fn remote_address(&self) -> SocketAddr {
        lock(&self.shared.info).remote
    }

    /// Returns the current peer connection ID used for outgoing packets.
    ///
    /// This changes after a validated migration that selects a new CID.
    pub fn remote_connection_id(&self) -> Option<crate::ConnectionId> {
        lock(&self.shared.info).remote_cid.clone()
    }

    /// Returns the local IP address, if known.
    pub fn local_ip(&self) -> Option<IpAddr> {
        Some(self.endpoint.inner.local_addr.ip())
    }

    /// Returns the handshake data, once available.
    pub fn handshake_data(&self) -> Option<Box<dyn Any + Send + Sync>> {
        lock(&self.shared.info)
            .handshake
            .clone()
            .map(|data| Box::new(data) as Box<dyn Any + Send + Sync>)
    }

    /// Returns the close reason, if the connection is closing or closed.
    pub fn close_reason(&self) -> Option<ConnectionError> {
        lock(&self.shared.error).clone()
    }

    /// Returns whether the connection is closed.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Requests an active migration to `remote`.
    ///
    /// Returns `false` if the connection is not established, the peer disabled
    /// migration, or another path validation is in progress. The connection
    /// switches only after the peer answers the PATH_CHALLENGE.
    pub fn migrate(&self, remote: SocketAddr) -> bool {
        {
            let info = lock(&self.shared.info);
            if !info.established || info.migration_disabled || info.migrating {
                return false;
            }
        }
        if self
            .commands
            .send(Command::Migrate {
                remote,
            })
            .is_err()
        {
            return false;
        }
        if let Ok(mut info) = self.shared.info.lock() {
            info.migrating = true;
        }
        true
    }

    /// Forces a 1-RTT key update.
    pub fn force_key_update(&self) {
        let _ = self.commands.send(Command::KeyUpdate);
    }

    /// Closes the connection.
    ///
    /// Dropping the last [`Connection`] handle also closes it. Before the
    /// handshake completes there are no 1-RTT keys, so the close is sent as a
    /// transport-level `NO_ERROR` in the highest packet number space that has
    /// keys and `code`/`reason` are not used.
    pub fn close(&self, code: u64, reason: &[u8]) {
        let _ = self.commands.send(Command::Close {
            code,
            reason: Bytes::copy_from_slice(reason),
        });
    }

    /// Waits until the connection is closed.
    pub async fn closed(&self) -> ConnectionError {
        loop {
            let mut changed = self.shared.subscribe();
            if let Some(error) = lock(&self.shared.error).clone() {
                return error;
            }
            if self.shared.closed.load(core::sync::atomic::Ordering::Acquire) {
                return ConnectionError::LocallyClosed;
            }
            let _ = changed.changed().await;
        }
    }

    /// Waits for the handshake to complete.
    pub async fn wait_handshake(&self) -> Result<(), ConnectionError> {
        loop {
            let mut changed = self.shared.subscribe();
            {
                let info = lock(&self.shared.info);
                if info.established {
                    return Ok(());
                }
            }
            if let Some(error) = lock(&self.shared.error).clone() {
                return Err(error);
            }
            if self.shared.closed.load(core::sync::atomic::Ordering::Acquire) {
                return Err(ConnectionError::Handshake(String::from("connection closed")));
            }
            let _ = changed.changed().await;
        }
    }

    /// Opens a bidirectional stream.
    ///
    /// Cancel safety: dropping this future is safe. If the connection actor
    /// opened a stream after the future was dropped, the stream is reset and
    /// stopped, so no stream credit is retained and no data is lost.
    pub async fn open_bi(&self) -> Result<(crate::SendStream, crate::RecvStream), ConnectionError> {
        let id = self.open_stream(Command::OpenBi).await?;
        Ok((
            crate::SendStream::new(self.clone(), id),
            crate::RecvStream::new(self.clone(), id),
        ))
    }

    /// Opens a unidirectional stream.
    ///
    /// Cancel safety: dropping this future is safe. If the connection actor
    /// opened a stream after the future was dropped, the stream is reset, so
    /// no stream credit is retained.
    pub async fn open_uni(&self) -> Result<crate::SendStream, ConnectionError> {
        let id = self.open_stream(Command::OpenUni).await?;
        Ok(crate::SendStream::new(self.clone(), id))
    }

    async fn open_stream(
        &self,
        mut command: impl FnMut(oneshot::Sender<OpenReply>) -> Command,
    ) -> Result<StreamId, ConnectionError> {
        loop {
            let mut changed = self.shared.subscribe();
            let (tx, rx) = oneshot::channel();
            if self.commands.send(command(tx)).is_err() {
                return Err(self.close_reason().unwrap_or(ConnectionError::LocallyClosed));
            }
            match rx.await {
                Ok(OpenReply::Id(id)) => return Ok(id),
                Ok(OpenReply::Blocked) => {}
                Ok(OpenReply::Closed) | Err(_) => {
                    return Err(self.close_reason().unwrap_or(ConnectionError::LocallyClosed));
                }
            }
            if self.is_closed() {
                return Err(self.close_reason().unwrap_or(ConnectionError::LocallyClosed));
            }
            let _ = changed.changed().await;
        }
    }

    /// Accepts a peer-initiated bidirectional stream.
    ///
    /// Cancel safety: dropping this future is safe. If the connection actor
    /// popped a queued stream after the future was dropped, the stream is
    /// returned to the accept queue, so a later accept still yields it.
    pub async fn accept_bi(&self) -> Result<(crate::SendStream, crate::RecvStream), ConnectionError> {
        let id = self.accept_stream(Command::AcceptBi).await?;
        Ok((
            crate::SendStream::new(self.clone(), id),
            crate::RecvStream::new(self.clone(), id),
        ))
    }

    /// Accepts a peer-initiated unidirectional stream.
    ///
    /// Cancel safety: dropping this future is safe; a queued stream popped
    /// for a dropped future is returned to the accept queue.
    pub async fn accept_uni(&self) -> Result<crate::RecvStream, ConnectionError> {
        let id = self.accept_stream(Command::AcceptUni).await?;
        Ok(crate::RecvStream::new(self.clone(), id))
    }

    async fn accept_stream(
        &self,
        mut command: impl FnMut(oneshot::Sender<Option<StreamId>>) -> Command,
    ) -> Result<StreamId, ConnectionError> {
        loop {
            let mut changed = self.shared.subscribe();
            let (tx, rx) = oneshot::channel();
            if self.commands.send(command(tx)).is_err() {
                return Err(self.close_reason().unwrap_or(ConnectionError::LocallyClosed));
            }
            match rx.await {
                Ok(Some(id)) => return Ok(id),
                Ok(None) => {}
                Err(_) => return Err(self.close_reason().unwrap_or(ConnectionError::LocallyClosed)),
            }
            if self.is_closed() {
                return Err(self.close_reason().unwrap_or(ConnectionError::LocallyClosed));
            }
            let _ = changed.changed().await;
        }
    }

    /// Reads up to `buf.len()` bytes from a stream.
    pub async fn read(&self, id: StreamId, buf: &mut [u8]) -> Result<Option<usize>, ReadError> {
        match self.read_reply(id, buf.len()).await? {
            ReadReply::Chunk(chunk) => {
                let n = chunk.bytes.len();
                buf[..n].copy_from_slice(&chunk.bytes);
                Ok(Some(n))
            }
            ReadReply::Eof => Ok(None),
            ReadReply::Error(error) => Err(error),
        }
    }

    /// Reads the next chunk from a stream.
    pub async fn read_chunk(&self, id: StreamId, max: usize, _ordered: bool) -> Result<Option<Chunk>, ReadError> {
        match self.read_reply(id, max).await? {
            ReadReply::Chunk(chunk) => Ok(Some(chunk)),
            ReadReply::Eof => Ok(None),
            ReadReply::Error(error) => Err(error),
        }
    }

    async fn read_reply(&self, id: StreamId, max: usize) -> Result<ReadReply, ReadError> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Read {
                id,
                max,
                reply: tx,
            })
            .map_err(|_| ReadError::ConnectionLost(self.close_reason().unwrap_or(ConnectionError::LocallyClosed)))?;
        rx.await
            .map_err(|_| ReadError::ConnectionLost(self.close_reason().unwrap_or(ConnectionError::LocallyClosed)))
    }

    /// Writes all bytes to a stream.
    pub async fn write_all(&self, id: StreamId, data: &[u8]) -> Result<(), WriteError> {
        let data = Bytes::copy_from_slice(data);
        self.write_bytes(id, data).await
    }

    /// Writes all bytes to a stream, taking ownership without copying.
    pub async fn write_bytes(&self, id: StreamId, data: Bytes) -> Result<(), WriteError> {
        let mut offset = 0usize;
        while offset < data.len() {
            let mut changed = self.shared.subscribe();
            let (tx, rx) = oneshot::channel();
            self.commands
                .send(Command::Write {
                    id,
                    data: data.slice(offset..),
                    reply: tx,
                })
                .map_err(|_| {
                    WriteError::ConnectionLost(self.close_reason().unwrap_or(ConnectionError::LocallyClosed))
                })?;
            match rx.await {
                Ok(Ok(0)) => {
                    if self.is_closed() {
                        return Err(WriteError::ConnectionLost(
                            self.close_reason().unwrap_or(ConnectionError::LocallyClosed),
                        ));
                    }
                    let _ = changed.changed().await;
                }
                Ok(Ok(n)) => offset += n,
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(WriteError::ConnectionLost(
                        self.close_reason().unwrap_or(ConnectionError::LocallyClosed),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Finishes a stream.
    pub fn finish(&self, id: StreamId) -> Result<(), ClosedStream> {
        self.commands
            .send(Command::Finish {
                id,
            })
            .map_err(|_| ClosedStream)
    }

    /// Resets a stream.
    pub fn reset(&self, id: StreamId, code: u64) -> Result<(), ClosedStream> {
        self.commands
            .send(Command::Reset {
                id,
                code,
            })
            .map_err(|_| ClosedStream)
    }

    /// Requests STOP_SENDING on a stream.
    pub fn stop(&self, id: StreamId, code: u64) -> Result<(), ClosedStream> {
        self.commands
            .send(Command::Stop {
                id,
                code,
            })
            .map_err(|_| ClosedStream)
    }

    /// Returns whether the peer asked us to stop sending.
    pub async fn is_stopped(&self, id: StreamId) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .commands
            .send(Command::IsStopped {
                id,
                reply: tx,
            })
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Returns whether the peer reset this stream.
    pub async fn is_reset(&self, id: StreamId) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .commands
            .send(Command::IsReset {
                id,
                reply: tx,
            })
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Sends a datagram.
    pub fn send_datagram(&self, data: Bytes) -> Result<(), SendDatagramError> {
        if self.is_closed() {
            return Err(SendDatagramError::ConnectionLost(
                self.close_reason().unwrap_or(ConnectionError::LocallyClosed),
            ));
        }
        self.shared.push_send(data)?;
        let _ = self.commands.send(Command::Wake);
        Ok(())
    }

    /// Receives a datagram.
    pub fn recv_datagram(&self) -> Option<Bytes> {
        self.shared.pop_recv()
    }

    /// Returns whether a datagram is available.
    pub fn datagram_readable(&self) -> bool {
        self.shared.datagram_readable()
    }
}

pub(crate) async fn run_actor(
    mut core: protocol::connection::Connection,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut datagrams: mpsc::Receiver<(SocketAddr, Bytes)>,
    shared: Arc<ConnectionShared>,
    handle: ConnectionHandle,
    clock: Clock,
    events: mpsc::Sender<ActorEvent>,
    mut factory: Option<ClientFactory>,
) {
    let mut last_cids = core.route_cids();
    let mut established_sent = false;
    let mut read_waiters = ReadWaiters::new();
    loop {
        let timeout = core.poll_timeout();
        let sleep = async {
            match timeout {
                Some(deadline) => tokio::time::sleep_until(TokioInstant::now() + clock.duration_until(deadline)).await,
                None => core::future::pending::<()>().await,
            }
        };
        let mut wake_waiters = false;
        tokio::select! {
            Some((remote, data)) = datagrams.recv() => {
                wake_waiters = true;
                let data = match data.try_into_mut() {
                    Ok(data) => data,
                    Err(data) => BytesMut::from(&data[..]),
                };
                core.on_datagram_mut(clock.now(), remote, data);
            }
            Some(command) = commands.recv() => {
                match command {
                    Command::Wake => {}
                    Command::OpenBi(reply) => match core.open_bi() {
                        Ok(id) => {
                            if reply.send(OpenReply::Id(id)).is_err() {
                                // The caller went away after the stream was
                                // opened. Abandon the stream so it does not
                                // leak peer stream credit.
                                let _ = core.reset(id, 0);
                                let _ = core.stop(id, 0);
                                wake_waiters = true;
                            }
                        }
                        Err(StreamOpError::BufferFull) => {
                            let _ = reply.send(OpenReply::Blocked);
                        }
                        Err(_) => {
                            let _ = reply.send(OpenReply::Closed);
                        }
                    },
                    Command::OpenUni(reply) => match core.open_uni() {
                        Ok(id) => {
                            if reply.send(OpenReply::Id(id)).is_err() {
                                let _ = core.reset(id, 0);
                                wake_waiters = true;
                            }
                        }
                        Err(StreamOpError::BufferFull) => {
                            let _ = reply.send(OpenReply::Blocked);
                        }
                        Err(_) => {
                            let _ = reply.send(OpenReply::Closed);
                        }
                    },
                    Command::AcceptBi(reply) => match core.accept_bi() {
                        Some(id) => {
                            if reply.send(Some(id)).is_err() {
                                // A cancelled accept: the stream was popped
                                // for a caller that no longer exists. Put it
                                // back so the next accept sees it.
                                core.requeue_accepted_bi(id);
                            }
                        }
                        None => {
                            let _ = reply.send(None);
                        }
                    },
                    Command::AcceptUni(reply) => match core.accept_uni() {
                        Some(id) => {
                            if reply.send(Some(id)).is_err() {
                                core.requeue_accepted_uni(id);
                            }
                        }
                        None => {
                            let _ = reply.send(None);
                        }
                    },
                    Command::Read { id, max, reply } => match read_once(&mut core, id, max) {
                        Some(reply_value) => {
                            let _ = reply.send(reply_value);
                        }
                        None => {
                            let waiters = read_waiters.entry(id).or_default();
                            if waiters.len() < 8 {
                                waiters.push((max, reply));
                            }
                        }
                    },
                    Command::Write { id, data, reply } => {
                        let result = core.write(id, data, false);
                        let _ = reply.send(result);
                    }
                    Command::Finish { id } => {
                        let _ = core.finish(id);
                        wake_waiters = true;
                    }
                    Command::Reset { id, code } => {
                        let _ = core.reset(id, code);
                        wake_waiters = true;
                    }
                    Command::Stop { id, code } => {
                        let _ = core.stop(id, code);
                        wake_waiters = true;
                    }
                    Command::IsStopped { id, reply } => {
                        let _ = reply.send(core.is_send_stopped(id));
                    }
                    Command::IsReset { id, reply } => {
                        let result = core.is_recv_reset(id);
                        let _ = reply.send(result);
                    }
                    Command::Migrate { remote } => {
                        let _ = core.migrate(remote);
                    }
                    Command::KeyUpdate => core.initiate_key_update(),
                    Command::Close { code, reason } => {
                        if core.is_handshake_confirmed() {
                            core.close(code, &reason);
                        } else {
                            // An application close needs 1-RTT keys. Before the
                            // handshake is confirmed, send a transport close in
                            // the highest space that has keys so the peer stops
                            // waiting immediately.
                            core.close_handshake("connection closed before the handshake completed");
                        }
                    }
                    Command::VersionNegotiate { src_cid, versions } => {
                        if let Some(factory) = factory.as_mut()
                            && let Some(version) = choose_version(&core, factory, &src_cid, &versions)
                            && let Ok(connection) = protocol::connection::Connection::new_client_with_version(
                                clock.now(),
                                core.remote_address(),
                                &factory.server_name,
                                factory.config.clone(),
                                version,
                                &factory.endpoint_config,
                                &mut crate::SystemRandom::new(),
                            )
                        {
                            core = connection;
                        }
                    }
                }
            }
            _ = sleep => {
                core.handle_timeout(clock.now());
                wake_waiters = true;
            }
        }

        flush_read_waiters(&mut core, &mut read_waiters);

        sync_info(&core, &shared);
        if !established_sent && core.is_handshake_confirmed() {
            if events
                .send(ActorEvent::Established {
                    handle,
                })
                .await
                .is_err()
            {
                return;
            }
            established_sent = true;
        }
        if let Some(data) = shared.pop_send() {
            if core.send_datagram(data.clone()).is_err() {
                shared.requeue_send(data);
            } else {
                while let Some(data) = shared.pop_send() {
                    if core.send_datagram(data.clone()).is_err() {
                        shared.requeue_send(data);
                        break;
                    }
                }
            }
        }
        while let Some(data) = core.recv_datagram() {
            shared.push_recv(data);
        }

        let cids = core.route_cids();
        if cids != last_cids {
            if events
                .send(ActorEvent::Routes {
                    handle,
                    cids: cids.clone(),
                })
                .await
                .is_err()
            {
                return;
            }
            last_cids = cids;
        }

        let max_udp = usize::from(core.max_udp_payload_size()).max(1200);
        for _ in 0..32 {
            let mut packet = alloc::vec![0u8; max_udp];
            let Some(transmit) = core.poll_transmit(clock.now(), &mut packet) else {
                break;
            };
            packet.truncate(transmit.len);
            if events
                .send(ActorEvent::Transmit {
                    destination: transmit.destination,
                    packet,
                })
                .await
                .is_err()
            {
                return;
            }
        }

        if wake_waiters {
            shared.wake();
        }
        if core.is_closing() && core.close_complete() {
            shared.set_closed(core.close_reason().unwrap_or(ConnectionError::LocallyClosed));
            let _ = events
                .send(ActorEvent::Closed {
                    handle,
                })
                .await;
            return;
        }
    }
}

fn read_once(core: &mut protocol::connection::Connection, id: StreamId, max: usize) -> Option<ReadReply> {
    match core.read(id, max) {
        Ok(Some(chunk)) => Some(ReadReply::Chunk(chunk)),
        Ok(None) if core.is_recv_finished(id) => Some(ReadReply::Eof),
        Ok(None) => None,
        Err(error) => Some(ReadReply::Error(error)),
    }
}

fn flush_read_waiters(core: &mut protocol::connection::Connection, waiters: &mut ReadWaiters) {
    if waiters.is_empty() {
        return;
    }
    let ids: alloc::vec::Vec<StreamId> = waiters.keys().copied().collect();
    for id in ids {
        let Some(mut pending) = waiters.remove(&id) else {
            continue;
        };
        let mut remaining = alloc::vec::Vec::new();
        for (max, reply) in pending.drain(..) {
            match read_once(core, id, max) {
                Some(value) => {
                    let _ = reply.send(value);
                }
                None => remaining.push((max, reply)),
            }
        }
        if !remaining.is_empty() {
            waiters.insert(id, remaining);
        }
    }
}

fn sync_info(core: &protocol::connection::Connection, shared: &ConnectionShared) {
    let mut info = lock(&shared.info);
    info.remote = core.remote_address();
    info.remote_cid = Some(core.remote_cid().clone());
    if info.handshake.is_none() {
        info.handshake = core.handshake_data();
    }
    info.established = core.is_handshake_confirmed();
    info.migration_disabled = core.migration_disabled();
    info.migrating = core.is_migrating();
    info.datagram_max_peer = core.datagram_max_peer();
    info.datagram_send_capacity = core.datagram_send_buffer_size();
    info.datagram_recv_capacity = core.datagram_receive_buffer_size();
}

fn choose_version(
    core: &protocol::connection::Connection,
    factory: &ClientFactory,
    src_cid: &crate::ConnectionId,
    versions: &Bytes,
) -> Option<protocol::version::Version> {
    if core.is_handshake_confirmed() || core.is_closed() || src_cid != core.remote_cid() {
        return None;
    }
    if versions.is_empty() || !versions.len().is_multiple_of(4) {
        return None;
    }
    let current = core.version().to_u32();
    let mut chosen = None;
    let mut seen = Vec::new();
    for chunk in versions.as_chunks::<4>().0 {
        let value = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if value == 0 || seen.contains(&value) || value == current {
            return None;
        }
        seen.push(value);
        if chosen.is_none()
            && protocol::version::Version::from_u32(value).is_some()
            && factory.config.supported_versions.contains(&value)
        {
            chosen = Some(value);
        }
    }
    let value = chosen?;
    Some(protocol::version::Version::from_u32(value).expect("checked above"))
}

use tokio::time::Instant as TokioInstant;
