//! HTTP/3 server over QUIC.

use std::{
    io,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use bytes::{Bytes, BytesMut};
use futures_util::{FutureExt, StreamExt};
use quic::{Connection, Endpoint, IdleTimeout, RecvStream, SendStream};
#[cfg(feature = "websocket")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::{
    task::JoinSet,
    time::{Instant, timeout},
};

#[cfg(feature = "websocket")]
use super::websocket::{ExtendedWebSocket, WebSocketSupport, serve_upgraded, take_on_upgrade};
use super::{
    config::{Http3Config, HttpCommon, ServerState, drain_connections},
    error::Error,
    handler::BoxFuture,
};
use crate::{
    RequestBody,
    http_types::{
        HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Version,
        header::{CONTENT_LENGTH, CONTENT_TYPE, DATE, EXPECT, HOST},
        request::Parts,
    },
    http3::{
        self,
        frame::{self, Frame, FrameType},
        qpack::{QpackDecoder, QpackEncoder},
        settings::Settings,
        tls::{self, HandshakeData, QuicServerConfig},
    },
    request::BodyLimitError,
    request_context::{ConnectionContext, LocalAddr, PeerAddr, RequestLimits, ServerContext, TlsInfo},
    server::{handler::BoxedHandler, listener::Http3Listener},
};

const STREAM_CONTROL: u64 = 0x00;
const STREAM_PUSH: u64 = 0x01;
const STREAM_QPACK_ENCODER: u64 = 0x02;
const STREAM_QPACK_DECODER: u64 = 0x03;
const MAX_CONTROL_FRAME: usize = 64 * 1024;
const MAX_UNKNOWN_STREAM_BYTES: usize = 1024 * 1024;
const BODY_CHUNK: usize = 16 * 1024;

/// Per-connection handler dispatch budget.
///
/// Streams that are accepted and then immediately reset must not consume the
/// budget, so tokens are acquired immediately before the handler is invoked
/// rather than when the stream is accepted.
struct DispatchBudget {
    burst: f64,
    rate: f64,
    state: Mutex<DispatchBudgetState>,
}

struct DispatchBudgetState {
    tokens: f64,
    last_refill: Instant,
}

impl DispatchBudget {
    fn new(burst: u32, rate: u32) -> Self {
        let burst = f64::from(burst);
        Self {
            burst,
            rate: f64::from(rate),
            state: Mutex::new(DispatchBudgetState {
                tokens: burst,
                last_refill: Instant::now(),
            }),
        }
    }

    fn try_acquire(&self) -> bool {
        if self.burst == 0.0 || self.rate == 0.0 {
            return true;
        }
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        let elapsed = now.duration_since(state.last_refill).as_secs_f64();
        state.tokens = (state.tokens + elapsed * self.rate).min(self.burst);
        state.last_refill = now;
        if state.tokens >= 1.0 {
            state.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn refund(&self) {
        if self.burst == 0.0 || self.rate == 0.0 {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.tokens = (state.tokens + 1.0).min(self.burst);
    }
}

pub(crate) fn bind_endpoint(
    addr: std::net::SocketAddr,
    tls: Arc<rustls::ServerConfig>,
    common: HttpCommon,
    config: Http3Config,
    migration: bool,
    retry: bool,
) -> Result<Endpoint, Error> {
    let socket = std::net::UdpSocket::bind(addr).map_err(Error::Io)?;
    endpoint_from_socket(socket, tls, common, config, migration, retry)
}

pub(crate) fn endpoint_from_socket(
    socket: std::net::UdpSocket,
    tls: Arc<rustls::ServerConfig>,
    common: HttpCommon,
    config: Http3Config,
    migration: bool,
    retry: bool,
) -> Result<Endpoint, Error> {
    if tls.max_early_data_size != 0 {
        return Err(Error::Listener("HTTP/3 0-RTT is not supported".into()));
    }
    let crypto = QuicServerConfig::new(tls)?;
    let token_key = tls::token_key().map_err(Error::Listener)?;
    let mut server = quic::ServerConfig::new(Arc::new(crypto), token_key);
    server.migration(migration);
    let idle = IdleTimeout::try_from(common.idle_timeout).map_err(|error| Error::Listener(error.to_string()))?;
    let mut transport = quic::TransportConfig::default();
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(None);
    transport.datagram_receive_buffer_size(None);
    transport.max_concurrent_bidi_streams(quic::VarInt::from_u32(config.max_concurrent_bidi_streams));
    transport.max_concurrent_uni_streams(quic::VarInt::from_u32(config.max_concurrent_uni_streams));
    transport.receive_window(quic::VarInt::from_u32(1024 * 1024));
    transport.stream_receive_window(quic::VarInt::from_u32(128 * 1024));
    server.transport_config(Arc::new(transport));
    server.max_incoming(1024);

    socket.set_nonblocking(true)?;
    let runtime = quic::default_runtime().ok_or_else(|| Error::Listener("no async runtime for QUIC".into()))?;
    let reset_key = tls::reset_key().map_err(Error::Listener)?;
    let mut endpoint_config = quic::EndpointConfig::new(reset_key);
    endpoint_config.retry(retry);
    Endpoint::new(endpoint_config, Some(server), socket, runtime).map_err(|error| Error::Listener(error.to_string()))
}

pub(crate) async fn run(
    listener: Http3Listener,
    state: Arc<ServerState>,
    config: Http3Config,
    common: HttpCommon,
    default_headers: Arc<HeaderMap>,
    shutdown: Option<BoxFuture<'static, ()>>,
    #[cfg(feature = "websocket")] websocket: Option<Arc<WebSocketSupport>>,
) -> Result<(), Error> {
    let local = LocalAddr::Inet(listener.local_address());
    let mut connections = JoinSet::new();
    let mut shutdown = shutdown;
    let shutdown = async {
        match shutdown.as_mut() {
            Some(future) => future.as_mut().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.endpoint().accept() => {
                let Some(incoming) = accepted else {
                    break;
                };
                let state = state.clone();
                let local = local.clone();
                let default_headers = default_headers.clone();
                #[cfg(feature = "websocket")]
                let websocket = websocket.clone();
                connections.spawn(async move {
                    let Ok(connecting) = incoming.accept() else {
                        return;
                    };
                    let Ok(Ok(connection)) = timeout(state.limits.handshake_timeout, connecting).await else {
                        return;
                    };
                    let handshake = connection
                        .handshake_data()
                        .and_then(|data| data.downcast::<HandshakeData>().ok());
                    let protocol = handshake.as_ref().and_then(|data| data.protocol.clone());
                    if protocol.as_deref() != Some(b"h3") {
                        connection.close(http3::H3_NO_ERROR, b"ALPN is not h3");
                        return;
                    }
                    let peer = PeerAddr::Inet(connection.remote_address());
                    let Some(guard) = state.try_admit(&peer) else {
                        connection.close(0, b"overloaded");
                        return;
                    };
                    let _guard = guard;
                    let local = connection
                        .local_ip()
                        .map(|ip| {
                            let port = match &local {
                                LocalAddr::Inet(address) => address.port(),
                                _ => 0,
                            };
                            LocalAddr::Inet(std::net::SocketAddr::new(ip, port))
                        })
                        .unwrap_or(local);
                    let tls = handshake.map(|data| {
                        Arc::new(TlsInfo {
                            alpn: data.protocol,
                            server_name: data.server_name,
                            peer_certificate: data.peer_certificate,
                        })
                    });
                    let context = ConnectionContext {
                        peer,
                        local,
                        tls,
                    };
                    let limits = state.request_limits(
                        common.max_body_bytes,
                        common.idle_timeout,
                        common.request_timeout,
                        common.max_response_body_bytes,
                    );
                    let _ = serve_connection(
                        connection,
                        state,
                        config,
                        common,
                        default_headers,
                        context,
                        limits,
                        #[cfg(feature = "websocket")]
                        websocket.clone(),
                    )
                    .await;
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    state.request_shutdown();
    // Refuse new QUIC handshakes while the existing connections drain. The
    // endpoint socket cannot be closed without killing them.
    listener.endpoint().set_server_config(None);
    let deadline = Instant::now() + state.limits.shutdown_timeout;
    drain_connections(&mut connections, deadline).await;
    listener.endpoint().close(http3::H3_NO_ERROR, b"shutdown");
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _ = timeout(remaining, listener.endpoint().wait_idle()).await;
    Ok(())
}

pub(crate) async fn serve_connection(
    connection: Connection,
    state: Arc<ServerState>,
    config: Http3Config,
    common: HttpCommon,
    default_headers: Arc<HeaderMap>,
    context: ConnectionContext,
    limits: Arc<RequestLimits>,
    #[cfg(feature = "websocket")] websocket: Option<Arc<WebSocketSupport>>,
) -> Result<(), Error> {
    // The peer must grant at least the three unidirectional streams required
    // by RFC 9114 §6.2. A malicious peer can otherwise pin this connection
    // (and its admission permit) forever by refusing stream credit.
    #[cfg(feature = "websocket")]
    let connect_protocol = websocket.is_some();
    #[cfg(not(feature = "websocket"))]
    let connect_protocol = false;
    let setup = async {
        let mut control = open_uni(&connection, STREAM_CONTROL).await?;
        send_settings(&mut control, &config, connect_protocol).await?;
        let encoder = open_uni(&connection, STREAM_QPACK_ENCODER).await?;
        let decoder = open_uni(&connection, STREAM_QPACK_DECODER).await?;
        Ok::<_, Error>((control, encoder, decoder))
    };
    let (mut control, _encoder_stream, _decoder_stream) = match timeout(common.header_read_timeout, setup).await {
        Ok(Ok(streams)) => streams,
        _ => {
            connection.close(http3::H3_INTERNAL_ERROR, b"HTTP/3 stream setup timed out");
            return Err(Error::Timeout);
        }
    };

    let qpack = Arc::new(Mutex::new(QpackDecoder::with_table_capacity(
        config.max_field_section_size,
        common.max_header_fields,
        0,
    )));
    let closed = Arc::new(AtomicBool::new(false));
    // If the peer omits SETTINGS_MAX_FIELD_SECTION_SIZE, keep our local cap
    // rather than treating the peer as willing to accept unbounded headers.
    let peer_max_field_section = Arc::new(AtomicU64::new(config.max_field_section_size as u64));
    let mut request_count = 0u32;
    let mut last_stream_id = 0u64;
    let mut requests = JoinSet::new();
    let mut goaway = false;
    let mut shutdown = state.subscribe();
    // Opening and immediately resetting request streams must not let a peer
    // burn unbounded handler CPU. The budget is consumed only when a handler
    // is actually about to run.
    let dispatch = Arc::new(DispatchBudget::new(config.request_dispatch_burst, config.request_dispatch_rate));
    let driver = tokio::spawn(uni_driver(
        connection.clone(),
        qpack.clone(),
        closed.clone(),
        peer_max_field_section.clone(),
    ));

    loop {
        if (state.is_shutdown()
            || (config.max_requests_per_connection != 0 && request_count >= config.max_requests_per_connection))
            && !goaway
        {
            let id = if request_count == 0 {
                0
            } else {
                last_stream_id.saturating_add(4)
            };
            send_goaway(&mut control, id).await;
            goaway = true;
        }
        if closed.load(Ordering::Acquire) {
            break;
        }
        if goaway {
            // No new streams may be accepted: drain the in-flight requests
            // after the loop and close the connection.
            break;
        }
        // Reap finished request tasks without racing `accept_bi`: a cancelled
        // accept can strand a stream the peer already opened.
        while requests.try_join_next().is_some() {}
        let accepted = tokio::select! {
            _ = shutdown.changed() => continue,
            accepted = connection.accept_bi() => accepted,
        };
        let Ok((send, recv)) = accepted else {
            break;
        };
        last_stream_id = last_stream_id.max(u64::from(send.id()));
        request_count = request_count.saturating_add(1);
        let qpack = qpack.clone();
        let handler = state.handler.clone();
        let context = context.clone();
        let limits = limits.clone();
        let closed = closed.clone();
        let connection = connection.clone();
        let default_headers = default_headers.clone();
        let peer_max_field_section = peer_max_field_section.clone();
        let dispatch = dispatch.clone();
        #[cfg(feature = "websocket")]
        let websocket = websocket.clone();
        #[cfg(feature = "websocket")]
        let websocket_shutdown = state.websocket_shutdown();
        let mut timeout_send = send.clone();
        let mut timeout_recv = recv.clone();
        requests.spawn(async move {
            match handle_request(
                recv,
                send,
                qpack,
                handler,
                context,
                limits,
                config,
                common,
                default_headers,
                peer_max_field_section.clone(),
                dispatch,
                #[cfg(feature = "websocket")]
                websocket,
                #[cfg(feature = "websocket")]
                websocket_shutdown,
            )
            .await
            {
                Ok(()) => {}
                Err(RequestFailure::Connection(code)) => {
                    connection.close(u64::from(code), b"request error");
                    closed.store(true, Ordering::Release);
                }
                Err(RequestFailure::Stream) => {}
            }
            // A cancelled or failed request may leave a half-open stream.
            let _ = timeout_send.finish();
            let _ = timeout_recv.stop(http3::H3_REQUEST_CANCELLED);
        });
    }
    if goaway {
        while requests.join_next().await.is_some() {}
    } else {
        requests.abort_all();
        while requests.join_next().await.is_some() {}
    }
    driver.abort();
    connection.close(http3::H3_NO_ERROR, b"shutdown");
    Ok(())
}

async fn send_goaway(send: &mut SendStream, id: u64) {
    let mut payload = BytesMut::new();
    frame::encode_varint(id, &mut payload);
    let mut out = BytesMut::new();
    frame::encode_frame(FrameType::GoAway, &payload, &mut out);
    let _ = send.write_all(&out).await;
}

async fn open_uni(connection: &Connection, stream_type: u64) -> Result<SendStream, Error> {
    let mut send = connection
        .open_uni()
        .await
        .map_err(|error| Error::Protocol(format!("open unidirectional stream: {error}")))?;
    let mut out = BytesMut::new();
    frame::encode_varint(stream_type, &mut out);
    send.write_all(&out)
        .await
        .map_err(|error| Error::Protocol(error.to_string()))?;
    Ok(send)
}

async fn send_settings(
    send: &mut SendStream,
    config: &Http3Config,
    enable_connect_protocol: bool,
) -> Result<(), Error> {
    let pairs =
        Settings::local_pairs_with_qpack_and_connect(config.max_field_section_size as u64, 0, enable_connect_protocol);
    let mut payload = BytesMut::new();
    for (id, value) in pairs {
        frame::encode_varint(id, &mut payload);
        frame::encode_varint(value, &mut payload);
    }
    let mut out = BytesMut::new();
    frame::encode_frame(FrameType::Settings, &payload, &mut out);
    send.write_all(&out)
        .await
        .map_err(|error| Error::Protocol(error.to_string()))
}

async fn uni_driver(
    connection: Connection,
    qpack: Arc<Mutex<QpackDecoder>>,
    closed: Arc<AtomicBool>,
    peer_max_field_section: Arc<AtomicU64>,
) {
    let mut control_seen = false;
    let mut encoder_seen = false;
    let mut decoder_seen = false;
    let mut unknown = 0u32;
    loop {
        let Ok(mut recv) = connection.accept_uni().await else {
            break;
        };
        let Ok(Some(stream_type)) = frame::read_varint(&mut recv).await else {
            continue;
        };
        match stream_type {
            STREAM_CONTROL => {
                if control_seen {
                    connection.close(http3::H3_STREAM_CREATION_ERROR, b"duplicate control stream");
                    break;
                }
                control_seen = true;
                let conn = connection.clone();
                let task_peer_max = peer_max_field_section.clone();
                tokio::spawn(async move {
                    if let Err((code, reason)) = read_control_stream(recv, task_peer_max).await {
                        conn.close(code, reason.as_bytes());
                    }
                });
            }
            STREAM_QPACK_ENCODER => {
                if encoder_seen {
                    connection.close(http3::H3_STREAM_CREATION_ERROR, b"duplicate QPACK encoder stream");
                    break;
                }
                encoder_seen = true;
                let conn = connection.clone();
                let qpack = qpack.clone();
                tokio::spawn(async move {
                    if let Err((code, reason)) = feed_encoder_stream(recv, qpack).await {
                        conn.close(code, reason.as_bytes());
                    }
                });
            }
            STREAM_QPACK_DECODER => {
                if decoder_seen {
                    connection.close(http3::H3_STREAM_CREATION_ERROR, b"duplicate QPACK decoder stream");
                    break;
                }
                decoder_seen = true;
                let conn = connection.clone();
                tokio::spawn(async move {
                    if let Err((code, reason)) = drain_stream(recv, MAX_CONTROL_FRAME).await {
                        conn.close(code, reason.as_bytes());
                    }
                });
            }
            STREAM_PUSH => {
                connection.close(http3::H3_STREAM_CREATION_ERROR, b"unexpected push stream");
                break;
            }
            _ => {
                unknown = unknown.saturating_add(1);
                if unknown > 1024 {
                    connection.close(http3::H3_EXCESSIVE_LOAD, b"too many unknown unidirectional streams");
                    break;
                }
                tokio::spawn(drain_unknown(recv));
            }
        }
    }
    closed.store(true, Ordering::Release);
}

fn first_control_frame_error(first: bool, frame_type: FrameType) -> Option<(u64, &'static str)> {
    if first && frame_type != FrameType::Settings {
        Some((http3::H3_MISSING_SETTINGS, "first control frame is not SETTINGS"))
    } else {
        None
    }
}

async fn read_control_stream(
    mut recv: RecvStream,
    peer_max_field_section: Arc<AtomicU64>,
) -> Result<(), (u64, &'static str)> {
    let mut first = true;
    let mut unknown = 0u32;
    let mut known = 0u32;
    loop {
        let header = frame::read_frame_header(&mut recv, MAX_CONTROL_FRAME).await;
        let Some((frame_type, length)) = (match header {
            Ok(header) => header,
            Err(_) => return Err((http3::H3_FRAME_ERROR, "malformed control frame")),
        }) else {
            return Err((http3::H3_CLOSED_CRITICAL_STREAM, "control stream closed"));
        };
        if let Some(error) = first_control_frame_error(first, frame_type) {
            return Err(error);
        }
        if matches!(frame_type, FrameType::Reserved(_)) {
            return Err((http3::H3_FRAME_UNEXPECTED, "reserved HTTP/2 frame type"));
        }
        if matches!(frame_type, FrameType::Data) {
            return Err((http3::H3_FRAME_UNEXPECTED, "DATA on the control stream"));
        }
        if matches!(frame_type, FrameType::Unknown(_)) {
            unknown = unknown.saturating_add(1);
            if unknown > 1024 {
                return Err((http3::H3_EXCESSIVE_LOAD, "too many unknown control frames"));
            }
            if frame::skip_payload(&mut recv, length).await.is_err() {
                return Err((http3::H3_FRAME_ERROR, "malformed control frame"));
            }
            continue;
        }
        let payload = match frame::read_payload(&mut recv, length, MAX_CONTROL_FRAME).await {
            Ok(payload) => payload,
            Err(_) => return Err((http3::H3_FRAME_ERROR, "malformed control frame")),
        };
        let frame = match frame::parse_frame(frame_type, payload) {
            Ok(frame) => frame,
            Err(_) => return Err((http3::H3_FRAME_ERROR, "malformed control frame")),
        };
        match frame {
            Frame::Settings(settings) => {
                if !first {
                    return Err((http3::H3_FRAME_UNEXPECTED, "duplicate SETTINGS"));
                }
                first = false;
                let mut parsed = Settings::default();
                if parsed.apply(&settings).is_err() {
                    return Err((http3::H3_SETTINGS_ERROR, "invalid SETTINGS"));
                }
                peer_max_field_section.store(parsed.max_field_section_size, Ordering::Release);
            }
            Frame::GoAway(_) | Frame::MaxPushId(_) => {
                known = known.saturating_add(1);
                if known > 10_000 {
                    return Err((http3::H3_EXCESSIVE_LOAD, "too many control frames"));
                }
            }
            Frame::Headers(_)
            | Frame::PushPromise {
                ..
            } => {
                return Err((http3::H3_FRAME_UNEXPECTED, "unexpected control frame"));
            }
            Frame::CancelPush(_) => {
                // This server never sends PUSH_PROMISE, so no push ID is valid.
                return Err((http3::H3_ID_ERROR, "CANCEL_PUSH for an unknown push ID"));
            }
            Frame::Data {
                ..
            } => {
                return Err((http3::H3_FRAME_UNEXPECTED, "DATA on the control stream"));
            }
            _ => {}
        }
    }
}

async fn feed_encoder_stream(mut recv: RecvStream, qpack: Arc<Mutex<QpackDecoder>>) -> Result<(), (u64, &'static str)> {
    loop {
        let chunk = recv
            .read_chunk(16 * 1024, true)
            .await
            .map_err(|_| (http3::H3_CLOSED_CRITICAL_STREAM, "QPACK encoder stream read error"))?;
        let Some(chunk) = chunk else {
            return Err((http3::H3_CLOSED_CRITICAL_STREAM, "QPACK encoder stream closed"));
        };
        if chunk.bytes.is_empty() {
            continue;
        }
        let mut decoder = qpack.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        decoder
            .feed_encoder_stream(&chunk.bytes)
            .map_err(|_| (http3::QPACK_ENCODER_STREAM_ERROR, "QPACK encoder stream error"))?;
        let _ = decoder.take_instructions();
    }
}

async fn drain_stream(mut recv: RecvStream, limit: usize) -> Result<(), (u64, &'static str)> {
    let mut total = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        match recv.read(&mut buf).await {
            Ok(None) | Ok(Some(0)) | Err(_) => {
                return Err((http3::H3_CLOSED_CRITICAL_STREAM, "QPACK decoder stream closed"));
            }
            Ok(Some(read)) => {
                total += read;
                if total > limit {
                    return Err((http3::H3_EXCESSIVE_LOAD, "QPACK decoder stream exceeded its limit"));
                }
            }
        }
    }
}

async fn drain_unknown(mut recv: RecvStream) {
    let mut total = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        match recv.read(&mut buf).await {
            Ok(None) | Ok(Some(0)) | Err(_) => return,
            Ok(Some(read)) => {
                total += read;
                if total > MAX_UNKNOWN_STREAM_BYTES {
                    let _ = recv.stop(http3::H3_EXCESSIVE_LOAD);
                    return;
                }
            }
        }
    }
}

enum RequestFailure {
    Connection(u32),
    Stream,
}

struct BodyReader {
    recv: Arc<tokio::sync::Mutex<Option<RecvStream>>>,
    qpack: Arc<Mutex<QpackDecoder>>,
    config: Http3Config,
    common: HttpCommon,
    declared: Option<u64>,
    received: u64,
    remaining: u64,
    unknown_bytes: usize,
    cheap_frames: u32,
    trailers_seen: bool,
    finished: bool,
    qpack_failed: Arc<AtomicBool>,
    length_mismatch: Arc<AtomicBool>,
    connection_error: Arc<AtomicU64>,
    body_received: Arc<AtomicU64>,
}

impl BodyReader {
    async fn next_chunk(&mut self) -> Option<Result<Bytes, io::Error>> {
        let mut guard = self.recv.lock().await;
        let Some(recv) = guard.as_mut() else {
            self.finished = true;
            return None;
        };
        loop {
            if self.finished {
                return None;
            }
            if self.remaining > 0 {
                let take = self.remaining.min(BODY_CHUNK as u64) as usize;
                let chunk = match recv.read_chunk(take, true).await {
                    Ok(Some(chunk)) => chunk.bytes,
                    Ok(None) => {
                        self.finished = true;
                        return Some(Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete DATA frame")));
                    }
                    Err(_) => {
                        self.finished = true;
                        return Some(Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete DATA frame")));
                    }
                };
                if chunk.is_empty() {
                    self.finished = true;
                    return Some(Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete DATA frame")));
                }
                self.remaining -= chunk.len() as u64;
                self.received = self.received.saturating_add(chunk.len() as u64);
                self.body_received.store(self.received, Ordering::Release);
                if let Some(declared) = self.declared
                    && self.received > declared
                {
                    self.length_mismatch.store(true, Ordering::Release);
                    self.finished = true;
                    return Some(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Content-Length does not match the body",
                    )));
                }
                if self.common.max_body_bytes != 0 && self.received > self.common.max_body_bytes as u64 {
                    self.finished = true;
                    return Some(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        BodyLimitError {
                            limit: self.common.max_body_bytes,
                        },
                    )));
                }
                return Some(Ok(chunk));
            }

            let header = frame::read_frame_header(recv, self.config.max_header_block).await;
            let Some((frame_type, length)) = (match header {
                Ok(header) => header,
                Err(error) => {
                    self.finished = true;
                    return Some(Err(io::Error::new(io::ErrorKind::InvalidData, error.to_string())));
                }
            }) else {
                self.finished = true;
                if let Some(declared) = self.declared
                    && declared != self.received
                {
                    self.length_mismatch.store(true, Ordering::Release);
                    return Some(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Content-Length does not match the body",
                    )));
                }
                return None;
            };

            match frame_type {
                FrameType::Data => {
                    if self.trailers_seen {
                        self.finished = true;
                        return Some(Err(io::Error::new(io::ErrorKind::InvalidData, "DATA after trailers")));
                    }
                    if length == 0 {
                        self.cheap_frames = self.cheap_frames.saturating_add(1);
                        if self.cheap_frames > 10_000 {
                            self.finished = true;
                            return Some(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "too many empty request frames",
                            )));
                        }
                    } else {
                        self.cheap_frames = 0;
                    }
                    self.remaining = length;
                }
                FrameType::Headers => {
                    if self.trailers_seen {
                        self.finished = true;
                        self.connection_error
                            .store(http3::H3_FRAME_UNEXPECTED, Ordering::Release);
                        return Some(Err(io::Error::new(io::ErrorKind::InvalidData, "multiple trailer sections")));
                    }
                    self.trailers_seen = true;
                    let payload = match frame::read_payload(recv, length, self.config.max_header_block).await {
                        Ok(payload) => payload,
                        Err(error) => {
                            self.finished = true;
                            return Some(Err(io::Error::new(io::ErrorKind::InvalidData, error.to_string())));
                        }
                    };
                    let decoded = {
                        let mut decoder = self.qpack.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        decoder.decode_trailers(&payload)
                    };
                    if let Err(error) = decoded {
                        let (fatal, _) = crate::http3::qpack_failure(&error);
                        if fatal {
                            self.qpack_failed.store(true, Ordering::Release);
                        } else {
                            self.length_mismatch.store(true, Ordering::Release);
                        }
                        self.finished = true;
                        return Some(Err(io::Error::new(io::ErrorKind::InvalidData, "QPACK trailer error")));
                    }
                }
                FrameType::Reserved(_) => {
                    self.finished = true;
                    self.connection_error
                        .store(http3::H3_FRAME_UNEXPECTED, Ordering::Release);
                    return Some(Err(io::Error::new(io::ErrorKind::InvalidData, "reserved HTTP/2 frame type")));
                }
                FrameType::Unknown(_) => {
                    self.cheap_frames = self.cheap_frames.saturating_add(1);
                    if self.cheap_frames > 10_000 {
                        self.finished = true;
                        return Some(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "too many unknown request frames",
                        )));
                    }
                    self.unknown_bytes = self.unknown_bytes.saturating_add(length as usize);
                    if self.unknown_bytes > MAX_UNKNOWN_STREAM_BYTES {
                        self.finished = true;
                        return Some(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "too many unknown request frames",
                        )));
                    }
                    if let Err(error) = frame::skip_payload(recv, length).await {
                        self.finished = true;
                        return Some(Err(io::Error::new(io::ErrorKind::InvalidData, error.to_string())));
                    }
                }
                _ => {
                    self.finished = true;
                    return Some(Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected request frame")));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_request(
    mut recv: RecvStream,
    mut send: SendStream,
    qpack: Arc<Mutex<QpackDecoder>>,
    handler: BoxedHandler,
    context: ConnectionContext,
    limits: Arc<RequestLimits>,
    config: Http3Config,
    common: HttpCommon,
    default_headers: Arc<HeaderMap>,
    peer_max_field_section: Arc<AtomicU64>,
    dispatch: Arc<DispatchBudget>,
    #[cfg(feature = "websocket")] websocket: Option<Arc<WebSocketSupport>>,
    #[cfg(feature = "websocket")] websocket_shutdown: Arc<tokio::sync::Notify>,
) -> Result<(), RequestFailure> {
    let frame_type_and_length = match frame::read_frame_header(&mut recv, config.max_header_block).await {
        Ok(value) => value,
        Err(frame::FrameError::Reset(code)) => {
            // A reset before the request head is a cancelled request, not a
            // connection error. Close the send side so the stream is reaped.
            reset(&mut send, &mut recv, code);
            return Ok(());
        }
        Err(_) => return Err(RequestFailure::Connection(http3::H3_FRAME_ERROR as u32)),
    };
    let Some((frame_type, length)) = frame_type_and_length else {
        return Ok(());
    };
    if frame_type != FrameType::Headers {
        return Err(RequestFailure::Connection(http3::H3_FRAME_UNEXPECTED as u32));
    }
    let payload = match frame::read_payload(&mut recv, length, config.max_header_block).await {
        Ok(payload) => payload,
        Err(frame::FrameError::Reset(code)) => {
            reset(&mut send, &mut recv, code);
            return Ok(());
        }
        Err(_) => return Err(RequestFailure::Connection(http3::H3_FRAME_ERROR as u32)),
    };
    let head = {
        let mut decoder = qpack.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        decoder.decode_request(&payload)
    };
    let head = match head {
        Ok(head) => head,
        Err(error) => {
            let (fatal, code) = crate::http3::qpack_failure(&error);
            reset(&mut send, &mut recv, code);
            if fatal {
                return Err(RequestFailure::Connection(code as u32));
            }
            return Ok(());
        }
    };
    if recv.is_reset().await || send.is_stopped().await {
        reset(&mut send, &mut recv, http3::H3_REQUEST_CANCELLED);
        return Ok(());
    }
    if head.scheme.as_deref() != Some("https") {
        reset(&mut send, &mut recv, http3::H3_MESSAGE_ERROR);
        return Ok(());
    }
    #[cfg(feature = "websocket")]
    let extended_websocket =
        head.method == Method::CONNECT && head.protocol.as_deref() == Some("websocket") && websocket.is_some();
    #[cfg(not(feature = "websocket"))]
    #[allow(unused_variables)]
    let extended_websocket = false;
    if head.method == Method::CONNECT && !extended_websocket {
        reset(&mut send, &mut recv, http3::H3_MESSAGE_ERROR);
        return Ok(());
    }
    if extended_websocket
        && (head.headers.contains_key(CONTENT_LENGTH)
            || head.headers.contains_key(crate::http_types::header::TRANSFER_ENCODING))
    {
        reset(&mut send, &mut recv, http3::H3_MESSAGE_ERROR);
        return Ok(());
    }
    if !extended_websocket
        && head.headers.get(EXPECT).is_some_and(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.trim().eq_ignore_ascii_case("100-continue"))
        })
    {
        let block = QpackEncoder::new().encode(&[(b":status", b"100")]);
        let mut out = BytesMut::new();
        frame::encode_frame(FrameType::Headers, &block, &mut out);
        send.write_all(&out).await.map_err(|_| RequestFailure::Stream)?;
    }
    let declared = if extended_websocket {
        None
    } else {
        match content_length(&head.headers) {
            Ok(declared) => declared,
            Err(_) => {
                return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
            }
        }
    };
    if common.max_body_bytes != 0
        && let Some(declared) = declared
        && declared > common.max_body_bytes as u64
    {
        return reject(&mut send, &mut recv, StatusCode::PAYLOAD_TOO_LARGE, common, &default_headers).await;
    }
    if head.authority.is_none() && head.headers.get(HOST).is_none() {
        return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
    }
    if head.headers.get_all(HOST).len() > 1 {
        return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
    }
    if let Some(host) = head.headers.get(HOST) {
        let Ok(host) = host.to_str() else {
            return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
        };
        if host.is_empty() || crate::http_types::uri::validate_authority(host).is_err() {
            return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
        }
        if let Some(authority) = head.authority.as_deref()
            && !host.eq_ignore_ascii_case(authority)
        {
            return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
        }
    }
    if head.method == Method::QUERY && !head.headers.contains_key(CONTENT_TYPE) {
        return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
    }
    let head_request = head.method == Method::HEAD;
    let uri = match crate::http_types::uri::parse_path_and_query(&head.path, head.method == Method::OPTIONS) {
        Ok(uri) => uri,
        Err(_) => {
            reset(&mut send, &mut recv, http3::H3_MESSAGE_ERROR);
            return Ok(());
        }
    };
    let qpack_failed = Arc::new(AtomicBool::new(false));
    let length_mismatch = Arc::new(AtomicBool::new(false));
    let connection_error = Arc::new(AtomicU64::new(0));
    let body_received = Arc::new(AtomicU64::new(0));
    let recv = Arc::new(tokio::sync::Mutex::new(Some(recv)));
    // A WebSocket tunnel is not an HTTP request body: message-level limits and
    // the server-wide budget bound it, and a cumulative `max_body_bytes` cap
    // would otherwise terminate a long-lived stream.
    let reader_common = if extended_websocket {
        HttpCommon {
            max_body_bytes: 0,
            ..common
        }
    } else {
        common
    };
    let reader = BodyReader {
        recv: recv.clone(),
        qpack,
        config,
        common: reader_common,
        declared,
        received: 0,
        remaining: 0,
        unknown_bytes: 0,
        cheap_frames: 0,
        trailers_seen: false,
        finished: false,
        qpack_failed: qpack_failed.clone(),
        length_mismatch: length_mismatch.clone(),
        connection_error: connection_error.clone(),
        body_received: body_received.clone(),
    };
    #[cfg_attr(not(feature = "websocket"), allow(unused_variables))]
    let (body, upgrade_reader) = if extended_websocket {
        (RequestBody::empty(), Some(reader))
    } else {
        (
            RequestBody::stream(futures_util::stream::unfold(reader, |mut reader| async move {
                reader.next_chunk().await.map(|item| (item, reader))
            })),
            None,
        )
    };
    let server = ServerContext {
        connection: Arc::new(context),
        limits,
        authority: head
            .authority
            .as_deref()
            .map(|value| Bytes::copy_from_slice(value.as_bytes())),
        route: None,
        params: small_collections::SmallVec::new(),
    };
    #[cfg_attr(not(feature = "websocket"), allow(unused_mut))]
    let mut parts = Parts {
        method: head.method,
        uri,
        version: Version::HTTP_3,
        headers: head.headers,
        extensions: Default::default(),
        server: Some(server),
    };
    #[cfg(feature = "websocket")]
    if extended_websocket {
        let support = websocket.as_ref().expect("checked above");
        parts.extensions.insert(ExtendedWebSocket {
            config: support.config.connection,
        });
    }
    let request = Request::from_parts(parts, body);
    let recv_reset = {
        let guard = recv.lock().await;
        match guard.as_ref() {
            Some(recv) => recv.is_reset().await,
            None => false,
        }
    };
    if recv_reset || send.is_stopped().await {
        cancel_shared(&mut send, &recv).await;
        return Ok(());
    }
    loop {
        let recv_reset = {
            let guard = recv.lock().await;
            match guard.as_ref() {
                Some(recv) => recv.is_reset().await,
                None => false,
            }
        };
        if recv_reset || send.is_stopped().await {
            cancel_shared(&mut send, &recv).await;
            return Ok(());
        }
        if dispatch.try_acquire() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let recv_reset = {
        let guard = recv.lock().await;
        match guard.as_ref() {
            Some(recv) => recv.is_reset().await,
            None => false,
        }
    };
    if recv_reset || send.is_stopped().await {
        dispatch.refund();
        cancel_shared(&mut send, &recv).await;
        return Ok(());
    }
    #[cfg_attr(not(feature = "websocket"), allow(unused_mut))]
    let mut response =
        match timeout(common.request_timeout, AssertUnwindSafe(handler.call(request)).catch_unwind()).await {
            Ok(Ok(Ok(response))) | Ok(Ok(Err(response))) => response,
            Ok(Err(_)) => Response::from(StatusCode::INTERNAL_SERVER_ERROR),
            Err(_) => {
                let _ = send.reset(http3::H3_REQUEST_CANCELLED);
                let mut guard = recv.lock().await;
                if let Some(mut stream) = guard.take() {
                    let _ = stream.stop(http3::H3_REQUEST_CANCELLED);
                }
                return Ok(());
            }
        };
    if qpack_failed.load(Ordering::Acquire) {
        return Err(RequestFailure::Connection(http3::QPACK_DECOMPRESSION_FAILED as u32));
    }
    let protocol_error = connection_error.load(Ordering::Acquire);
    if protocol_error != 0 {
        return Err(RequestFailure::Connection(protocol_error as u32));
    }
    if length_mismatch.load(Ordering::Acquire) {
        let _ = send.reset(http3::H3_MESSAGE_ERROR);
        return Ok(());
    }
    #[cfg(feature = "websocket")]
    if let Some(on_upgrade) = take_on_upgrade(&mut response) {
        if let Some(support) = websocket
            && on_upgrade.is_extended_connect()
        {
            let mut response = response;
            response.status_mut().clone_from(&StatusCode::OK);
            for name in [
                "sec-websocket-accept",
                "sec-websocket-key",
                "sec-websocket-extensions",
                "content-length",
                "transfer-encoding",
            ] {
                response.headers_mut().remove(name);
            }
            let mut fields: Vec<(&[u8], &[u8])> = Vec::with_capacity(2);
            fields.push((b":status", b"200"));
            if let Some(protocol) = on_upgrade.protocol() {
                fields.push((b"sec-websocket-protocol", protocol.as_bytes()));
            }
            let block = QpackEncoder::new().encode(&fields);
            let mut out = BytesMut::new();
            frame::encode_frame(FrameType::Headers, &block, &mut out);
            if send.write_all(&out).await.is_err() {
                return Ok(());
            }
            let Some(mut reader) = upgrade_reader else {
                return Ok(());
            };
            let (client_io, server_io) = tokio::io::duplex(8 * 1024);
            let (mut read_half, mut write_half) = tokio::io::split(server_io);
            let mut outbound_send = send.clone();
            let outbound = tokio::spawn(async move {
                let mut buf = [0u8; 8 * 1024];
                loop {
                    match read_half.read(&mut buf).await {
                        Ok(0) => {
                            let _ = outbound_send.finish();
                            break;
                        }
                        Ok(n) => {
                            let mut out = BytesMut::with_capacity(n + 16);
                            frame::encode_frame(FrameType::Data, &buf[..n], &mut out);
                            if outbound_send.write_all(&out).await.is_err() {
                                let _ = outbound_send.reset(http3::H3_REQUEST_CANCELLED);
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = outbound_send.reset(http3::H3_REQUEST_CANCELLED);
                            break;
                        }
                    }
                }
            });
            let inbound = tokio::spawn(async move {
                while let Some(chunk) = reader.next_chunk().await {
                    match chunk {
                        Ok(chunk) => {
                            if write_half.write_all(&chunk).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = write_half.shutdown().await;
            });
            serve_upgraded(on_upgrade, Box::new(client_io), None, &support, Some(websocket_shutdown)).await;
            for mut handle in [inbound, outbound] {
                if timeout(std::time::Duration::from_secs(1), &mut handle).await.is_err() {
                    handle.abort();
                }
            }
            return Ok(());
        }
        response = Response::from(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let max_response = common.max_response_body_bytes;
    let response = match response.body().len() {
        Some(length) if max_response != 0 && length > max_response as u64 => {
            Response::from(StatusCode::INTERNAL_SERVER_ERROR)
        }
        _ => response,
    };
    let (result, drained) = tokio::join!(
        send_response(
            &mut send,
            response,
            head_request,
            common,
            &default_headers,
            peer_max_field_section.load(Ordering::Acquire),
        ),
        drain_body(recv.clone(), common.max_body_bytes, declared, body_received),
    );
    match drained {
        Ok(()) => {}
        Err(RequestFailure::Stream) => {
            let _ = send.reset(http3::H3_MESSAGE_ERROR);
            return Ok(());
        }
        Err(RequestFailure::Connection(code)) => {
            return Err(RequestFailure::Connection(code));
        }
    }
    let mut guard = recv.lock().await;
    if let Some(mut stream) = guard.take() {
        let _ = stream.stop(http3::H3_REQUEST_CANCELLED);
    }
    drop(guard);
    result.map_err(|_| RequestFailure::Stream)
}

async fn drain_body(
    recv: Arc<tokio::sync::Mutex<Option<RecvStream>>>,
    limit: usize,
    declared: Option<u64>,
    body_received: Arc<AtomicU64>,
) -> Result<(), RequestFailure> {
    let already = body_received.load(Ordering::Acquire);
    let mut guard = recv.lock().await;
    let Some(recv) = guard.as_mut() else {
        return if declared.is_none_or(|declared| already == declared) {
            Ok(())
        } else {
            Err(RequestFailure::Stream)
        };
    };
    let mut total = 0u64;
    let mut trailers_seen = false;
    let mut cheap_frames = 0u32;
    loop {
        let Some((frame_type, length)) = (match frame::read_frame_header(recv, MAX_CONTROL_FRAME).await {
            Ok(header) => header,
            Err(frame::FrameError::Reset(_)) => return Ok(()),
            Err(_) => return Err(RequestFailure::Connection(http3::H3_FRAME_ERROR as u32)),
        }) else {
            return if declared.is_none_or(|declared| already.saturating_add(total) == declared) {
                Ok(())
            } else {
                Err(RequestFailure::Stream)
            };
        };
        match frame_type {
            FrameType::Data => {
                if trailers_seen {
                    return Err(RequestFailure::Connection(http3::H3_FRAME_UNEXPECTED as u32));
                }
                if (limit != 0 && total.saturating_add(length) > limit as u64)
                    || declared.is_some_and(|declared| total.saturating_add(length) > declared)
                {
                    return Err(RequestFailure::Stream);
                }
                if length == 0 {
                    cheap_frames = cheap_frames.saturating_add(1);
                    if cheap_frames > 10_000 {
                        return Err(RequestFailure::Connection(http3::H3_EXCESSIVE_LOAD as u32));
                    }
                } else {
                    cheap_frames = 0;
                }
                if frame::skip_payload(recv, length).await.is_err() {
                    return Err(RequestFailure::Connection(http3::H3_FRAME_ERROR as u32));
                }
                total = total.saturating_add(length);
            }
            FrameType::Headers => {
                if trailers_seen {
                    return Err(RequestFailure::Connection(http3::H3_FRAME_UNEXPECTED as u32));
                }
                trailers_seen = true;
                if frame::read_payload(recv, length, MAX_CONTROL_FRAME).await.is_err() {
                    return Err(RequestFailure::Connection(http3::H3_FRAME_ERROR as u32));
                }
            }
            FrameType::Unknown(_) => {
                cheap_frames = cheap_frames.saturating_add(1);
                if cheap_frames > 10_000 {
                    return Err(RequestFailure::Connection(http3::H3_EXCESSIVE_LOAD as u32));
                }
                if frame::skip_payload(recv, length).await.is_err() {
                    return Err(RequestFailure::Connection(http3::H3_FRAME_ERROR as u32));
                }
            }
            FrameType::Reserved(_) => {
                return Err(RequestFailure::Connection(http3::H3_FRAME_UNEXPECTED as u32));
            }
            _ => return Err(RequestFailure::Connection(http3::H3_FRAME_UNEXPECTED as u32)),
        }
    }
}

async fn reject(
    send: &mut SendStream,
    recv: &mut RecvStream,
    status: StatusCode,
    common: HttpCommon,
    default_headers: &HeaderMap,
) -> Result<(), RequestFailure> {
    send_response(send, Response::from(status), false, common, default_headers, u64::MAX)
        .await
        .map_err(|_| RequestFailure::Stream)?;
    let _ = recv.stop(http3::H3_REQUEST_CANCELLED);
    Ok(())
}

async fn send_response(
    send: &mut SendStream,
    response: Response,
    head_request: bool,
    common: HttpCommon,
    default_headers: &HeaderMap,
    peer_max_field_section: u64,
) -> Result<(), Error> {
    let max_body = common.max_response_body_bytes;
    let (mut parts, mut body) = response.into_parts();
    if parts.status.is_informational() {
        parts.status = StatusCode::INTERNAL_SERVER_ERROR;
        parts.headers.clear();
    }
    let no_body = head_request
        || parts.status == StatusCode::NO_CONTENT
        || parts.status == StatusCode::NOT_MODIFIED
        || parts.status.is_informational();
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
    ] {
        parts.headers.remove(name);
    }
    if !parts.headers.contains_key(DATE) {
        let _ = parts.headers.try_insert(DATE, super::date::http_date_value());
    }
    parts.headers.remove(CONTENT_LENGTH);
    if let Some(length) = body.len() {
        if max_body != 0 && length > max_body as u64 {
            return Err(Error::BodyTooLarge {
                limit: max_body,
            });
        }
        if head_request || !no_body {
            let _ = parts.headers.try_insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&length.to_string()).expect("valid content length"),
            );
        }
    }
    for (name, value) in default_headers {
        if is_connection_specific(name) {
            continue;
        }
        if !parts.headers.contains_key(name) {
            let _ = parts.headers.try_insert(name.clone(), value.clone());
        }
    }
    let mut fields: Vec<(&[u8], &[u8])> = Vec::with_capacity(parts.headers.len() + 1);
    let status = parts.status.as_u16().to_string();
    fields.push((b":status", status.as_bytes()));
    let mut decoded_size = 32 + status.len();
    for (name, value) in &parts.headers {
        decoded_size = decoded_size
            .saturating_add(name.as_str().len())
            .saturating_add(value.as_bytes().len())
            .saturating_add(32);
        fields.push((name.as_str().as_bytes(), value.as_bytes()));
    }
    if peer_max_field_section != u64::MAX && decoded_size as u64 > peer_max_field_section {
        let _ = send.reset(http3::H3_INTERNAL_ERROR);
        return Err(Error::Protocol("response headers exceed the peer's field-section limit".into()));
    }
    let block = QpackEncoder::new().encode(&fields);
    let mut out = BytesMut::new();
    frame::encode_frame(FrameType::Headers, &block, &mut out);
    send.write_all(&out)
        .await
        .map_err(|error| Error::Protocol(error.to_string()))?;
    if no_body {
        send.finish()
            .map_err(|_| Error::Protocol("request stream already closed".into()))?;
        return Ok(());
    }
    let mut total = 0usize;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|error| Error::Protocol(error.to_string()))?;
        total = total.saturating_add(chunk.len());
        if max_body != 0 && total > max_body {
            let _ = send.reset(http3::H3_INTERNAL_ERROR);
            return Err(Error::BodyTooLarge {
                limit: max_body,
            });
        }
        if chunk.is_empty() {
            continue;
        }
        let mut header = BytesMut::new();
        frame::encode_data_header(chunk.len() as u64, &mut header);
        send.write_all(&header)
            .await
            .map_err(|error| Error::Protocol(error.to_string()))?;
        send.write_all(&chunk)
            .await
            .map_err(|error| Error::Protocol(error.to_string()))?;
    }
    send.finish()
        .map_err(|_| Error::Protocol("request stream already closed".into()))?;
    Ok(())
}

async fn cancel_shared(send: &mut SendStream, recv: &Arc<tokio::sync::Mutex<Option<RecvStream>>>) {
    let _ = send.reset(http3::H3_REQUEST_CANCELLED);
    let mut guard = recv.lock().await;
    if let Some(recv) = guard.as_mut() {
        let _ = recv.stop(http3::H3_REQUEST_CANCELLED);
    }
}

fn reset(send: &mut SendStream, recv: &mut RecvStream, code: u64) {
    let _ = send.reset(code);
    let _ = recv.stop(code);
}

fn is_connection_specific(name: &crate::http_types::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection" | "proxy-connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "te"
    )
}

fn content_length(headers: &HeaderMap) -> Result<Option<u64>, Error> {
    let mut values = headers.get_all(CONTENT_LENGTH).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(Error::BadRequest("duplicate Content-Length".into()));
    }
    let text = first
        .to_str()
        .map_err(|_| Error::BadRequest("invalid Content-Length".into()))?;
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::BadRequest("invalid Content-Length".into()));
    }
    text.parse()
        .map(Some)
        .map_err(|_| Error::BadRequest("invalid Content-Length".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plus_content_length_is_rejected() {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("+5"));
        assert!(content_length(&headers).is_err());
    }

    #[test]
    fn duplicate_content_length_is_rejected() {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("1"));
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("1"));
        assert!(content_length(&headers).is_err());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn setup_timeout_closes_a_peer_that_grants_no_uni_streams() {
        use std::{net::SocketAddr, sync::Arc, time::Duration};

        use quic::{ClientConfig, Endpoint, EndpointConfig, IdleTimeout, TransportConfig, VarInt};
        use rustls::{
            RootCertStore,
            pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
            version,
        };
        use tokio::time::timeout as tokio_timeout;

        use crate::server::{Http3Server, Http3ServerConfig};

        let certs = vec![
            CertificateDer::from(include_bytes!("../tests/assets/mldsa65-leaf-cert.der").to_vec()),
            CertificateDer::from(include_bytes!("../tests/assets/mldsa65-ca-cert.der").to_vec()),
        ];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            include_bytes!("../tests/assets/mldsa65-leaf-key.der").to_vec(),
        ));
        let provider = Arc::new(crypto_rustls::default_provider());
        let mut server_tls = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        server_tls.alpn_protocols = vec![b"h3".to_vec()];

        let socket = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let addr: SocketAddr = socket.local_addr().unwrap();
        let (stop, stop_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(
            Http3Server::new(
                |_request: Request| async { Ok::<_, Response>(Response::from_text("ok")) },
                Http3ServerConfig {
                    tls: Some(Arc::new(server_tls)),
                    request_timeout: Duration::from_millis(100),
                    ..Default::default()
                },
            )
            .shutdown(async move {
                let _ = stop_rx.await;
            })
            .serve(socket),
        );

        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(
                include_bytes!("../tests/assets/mldsa65-ca-cert.der").to_vec(),
            ))
            .unwrap();
        let mut client_tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_tls.alpn_protocols = vec![b"h3".to_vec()];
        client_tls.enable_early_data = false;
        let crypto = crate::http3::tls::QuicClientConfig::new(Arc::new(client_tls)).unwrap();
        let mut client_config = ClientConfig::new(Arc::new(crypto));
        let mut transport = TransportConfig::default();
        // Withhold all unidirectional stream credit so the server blocks while
        // opening its control/QPACK streams.
        transport.max_concurrent_uni_streams(VarInt::from_u32(0));
        transport.max_idle_timeout(Some(IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
        client_config.transport_config(Arc::new(transport));

        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let runtime = quic::default_runtime().unwrap();
        let reset_key = crate::http3::tls::reset_key().unwrap();
        let endpoint = Endpoint::new(EndpointConfig::new(reset_key), None, socket, runtime).unwrap();
        let connection = tokio_timeout(
            Duration::from_secs(5),
            endpoint.connect_with(client_config, addr, "example.com").unwrap(),
        )
        .await
        .expect("handshake must complete")
        .expect("connection");

        let closed = tokio_timeout(Duration::from_secs(5), connection.closed())
            .await
            .expect("the server must not wait forever for stream credit");
        match closed {
            quic::ConnectionError::ConnectionClosed {
                code,
                reason,
            } => {
                assert_eq!(code, http3::H3_INTERNAL_ERROR);
                assert!(reason.contains("HTTP/3 stream setup timed out"));
            }
            other => panic!("unexpected close: {other:?}"),
        }

        endpoint.close(0, b"done");
        endpoint.wait_idle().await;
        let _ = stop.send(());
        let _ = tokio_timeout(Duration::from_secs(5), server).await;
    }

    #[test]
    fn first_control_frame_must_be_settings() {
        assert_eq!(
            first_control_frame_error(true, FrameType::Headers).map(|error| error.0),
            Some(http3::H3_MISSING_SETTINGS)
        );
        assert!(first_control_frame_error(true, FrameType::Settings).is_none());
        assert!(first_control_frame_error(false, FrameType::Headers).is_none());
    }
}
