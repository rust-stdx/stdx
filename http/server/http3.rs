//! HTTP/3 server over QUIC.

use std::{
    io,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use ::crypto::Aead;
use bytes::{Bytes, BytesMut};
use futures_util::{FutureExt, StreamExt};
use quinn::{Connection, Endpoint, IdleTimeout, RecvStream, SendStream, VarInt};
use random::TryRng;
use tokio::{
    task::JoinSet,
    time::{Instant, timeout},
};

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
        tls::{HandshakeData, QuicServerConfig},
    },
    request::BodyLimitError,
    request_context::{ConnectionContext, LocalAddr, PeerAddr, RequestLimits, ServerContext},
    server::{handler::BoxedHandler, listener::Http3Listener},
};

const STREAM_CONTROL: u64 = 0x00;
const STREAM_PUSH: u64 = 0x01;
const STREAM_QPACK_ENCODER: u64 = 0x02;
const STREAM_QPACK_DECODER: u64 = 0x03;
const MAX_CONTROL_FRAME: usize = 64 * 1024;
const MAX_UNKNOWN_STREAM_BYTES: usize = 1024 * 1024;
const BODY_CHUNK: usize = 16 * 1024;

pub(crate) fn bind_endpoint(
    addr: std::net::SocketAddr,
    tls: Arc<rustls::ServerConfig>,
    common: HttpCommon,
    config: Http3Config,
    migration: bool,
) -> Result<Endpoint, Error> {
    let socket = std::net::UdpSocket::bind(addr).map_err(Error::Io)?;
    endpoint_from_socket(socket, tls, common, config, migration)
}

pub(crate) fn endpoint_from_socket(
    socket: std::net::UdpSocket,
    tls: Arc<rustls::ServerConfig>,
    common: HttpCommon,
    config: Http3Config,
    migration: bool,
) -> Result<Endpoint, Error> {
    if tls.max_early_data_size != 0 {
        return Err(Error::Listener("HTTP/3 0-RTT is not supported".into()));
    }
    let crypto = QuicServerConfig::new(tls)?;
    let token_key = TokenKey::new()?;
    let mut server = quinn::ServerConfig::new(Arc::new(crypto), Arc::new(token_key));
    server.migration(migration);
    let idle = IdleTimeout::try_from(common.idle_timeout).map_err(|error| Error::Listener(error.to_string()))?;
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(idle));
    transport.keep_alive_interval(None);
    transport.datagram_receive_buffer_size(None);
    transport.max_concurrent_bidi_streams(VarInt::from_u32(config.max_concurrent_bidi_streams));
    transport.max_concurrent_uni_streams(VarInt::from_u32(config.max_concurrent_uni_streams));
    transport.receive_window(VarInt::from_u32(1024 * 1024));
    transport.stream_receive_window(VarInt::from_u32(128 * 1024));
    transport.send_window(1024 * 1024);
    server.transport_config(Arc::new(transport));
    server.max_incoming(1024);
    server.incoming_buffer_size(64 * 1024);
    server.incoming_buffer_size_total(8 * 1024 * 1024);

    socket.set_nonblocking(true)?;
    let runtime = quinn::default_runtime().ok_or_else(|| Error::Listener("no async runtime for QUIC".into()))?;
    let reset_key = crate::http3::tls::ResetKey::new().map_err(Error::Listener)?;
    let endpoint_config = quinn::EndpointConfig::new(Arc::new(reset_key));
    Endpoint::new(endpoint_config, Some(server), socket, runtime).map_err(|error| Error::Listener(error.to_string()))
}

struct TokenKey {
    key: [u8; 32],
}

impl TokenKey {
    fn new() -> Result<Self, Error> {
        let mut key = [0u8; 32];
        random::SystemRng
            .try_fill_bytes(&mut key)
            .map_err(|error| Error::Listener(format!("QUIC token key: {error}")))?;
        Ok(TokenKey {
            key,
        })
    }
}

impl quinn_proto::crypto::HandshakeTokenKey for TokenKey {
    fn aead_from_hkdf(&self, random_bytes: &[u8]) -> Box<dyn quinn_proto::crypto::AeadKey> {
        let tag = ::crypto::hmac::Hmac::<::crypto::sha2::Sha256>::mac(&self.key, random_bytes);
        let mut key = [0u8; 16];
        key.copy_from_slice(&tag.as_ref()[..16]);
        Box::new(TokenAead {
            key,
        })
    }
}

struct TokenAead {
    key: [u8; 16],
}

impl quinn_proto::crypto::AeadKey for TokenAead {
    fn seal(&self, data: &mut Vec<u8>, additional_data: &[u8]) -> Result<(), quinn_proto::crypto::CryptoError> {
        let cipher = ::crypto::aes::Aes128Gcm::new(&self.key);
        let mut plaintext = std::mem::take(data);
        let tag = cipher
            .encrypt_in_place(&mut plaintext, &[0u8; 12], additional_data)
            .map_err(|_| quinn_proto::crypto::CryptoError)?;
        data.extend_from_slice(&plaintext);
        data.extend_from_slice(tag.as_ref());
        Ok(())
    }

    fn open<'a>(
        &self,
        data: &'a mut [u8],
        additional_data: &[u8],
    ) -> Result<&'a mut [u8], quinn_proto::crypto::CryptoError> {
        if data.len() < 16 {
            return Err(quinn_proto::crypto::CryptoError);
        }
        let split = data.len() - 16;
        let (plaintext, tag) = data.split_at_mut(split);
        let cipher = ::crypto::aes::Aes128Gcm::new(&self.key);
        cipher
            .decrypt_in_place(plaintext, &[0u8; 12], additional_data, tag)
            .map_err(|_| quinn_proto::crypto::CryptoError)?;
        Ok(plaintext)
    }
}

pub(crate) async fn run(
    listener: Http3Listener,
    state: Arc<ServerState>,
    config: Http3Config,
    common: HttpCommon,
    retry: bool,
    default_headers: Arc<HeaderMap>,
    shutdown: Option<BoxFuture<'static, ()>>,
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
                if retry && incoming.may_retry() {
                    let _ = incoming.retry();
                    continue;
                }
                let state = state.clone();
                let local = local.clone();
                let default_headers = default_headers.clone();
                connections.spawn(async move {
                    let Ok(connecting) = incoming.accept() else {
                        return;
                    };
                    let Ok(Ok(connection)) = timeout(state.limits.handshake_timeout, connecting).await else {
                        return;
                    };
                    let protocol = connection
                        .handshake_data()
                        .and_then(|data| data.downcast::<HandshakeData>().ok())
                        .and_then(|data| data.protocol);
                    if protocol.as_deref() != Some(b"h3") {
                        connection.close(VarInt::from_u32(http3::H3_NO_ERROR as u32), b"ALPN is not h3");
                        return;
                    }
                    let peer = PeerAddr::Inet(connection.remote_address());
                    let Some(guard) = state.try_admit(&peer) else {
                        connection.close(VarInt::from_u32(0), b"overloaded");
                        return;
                    };
                    let _guard = guard;
                    let context = ConnectionContext {
                        peer,
                        local,
                        tls: None,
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
                    )
                    .await;
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    state.request_shutdown();
    let deadline = Instant::now() + state.limits.shutdown_timeout;
    drain_connections(&mut connections, deadline).await;
    listener
        .endpoint()
        .close(VarInt::from_u32(http3::H3_NO_ERROR as u32), b"shutdown");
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
) -> Result<(), Error> {
    let mut control = open_uni(&connection, STREAM_CONTROL).await?;
    send_settings(&mut control, &config).await?;
    let _encoder_stream = open_uni(&connection, STREAM_QPACK_ENCODER).await?;
    let _decoder_stream = open_uni(&connection, STREAM_QPACK_DECODER).await?;

    let qpack = Arc::new(Mutex::new(QpackDecoder::with_table_capacity(
        config.max_field_section_size,
        common.max_header_fields,
        0,
    )));
    let closed = Arc::new(AtomicBool::new(false));
    let mut request_count = 0u32;
    let mut requests = JoinSet::new();
    let mut goaway = false;
    let mut shutdown = state.subscribe();
    let driver = tokio::spawn(uni_driver(connection.clone(), qpack.clone(), closed.clone()));

    loop {
        if (state.is_shutdown() || request_count >= config.max_requests_per_connection) && !goaway {
            send_goaway(&mut control).await;
            goaway = true;
        }
        if closed.load(Ordering::Acquire) {
            break;
        }
        if goaway && requests.is_empty() {
            break;
        }
        let accepted = tokio::select! {
            _ = shutdown.changed() => continue,
            accepted = connection.accept_bi(), if !goaway => accepted,
            Some(_) = requests.join_next(), if !requests.is_empty() => continue,
        };
        let Ok((send, recv)) = accepted else {
            break;
        };
        request_count = request_count.saturating_add(1);
        let qpack = qpack.clone();
        let handler = state.handler.clone();
        let context = context.clone();
        let limits = limits.clone();
        let closed = closed.clone();
        let connection = connection.clone();
        let default_headers = default_headers.clone();
        requests.spawn(async move {
            match timeout(
                common.request_timeout,
                handle_request(recv, send, qpack, handler, context, limits, config, common, default_headers),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(RequestFailure::Connection(code))) => {
                    connection.close(VarInt::from_u32(code), b"request error");
                    closed.store(true, Ordering::Release);
                }
                Ok(Err(RequestFailure::Stream)) | Err(_) => {}
            }
        });
    }
    if goaway {
        while requests.join_next().await.is_some() {}
    } else {
        requests.abort_all();
        while requests.join_next().await.is_some() {}
    }
    driver.abort();
    connection.close(VarInt::from_u32(http3::H3_NO_ERROR as u32), b"shutdown");
    Ok(())
}

async fn send_goaway(send: &mut SendStream) {
    let mut payload = BytesMut::new();
    frame::encode_varint(0, &mut payload);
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

async fn send_settings(send: &mut SendStream, config: &Http3Config) -> Result<(), Error> {
    let pairs = Settings::local_pairs_with_qpack(config.max_field_section_size as u64, 0);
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

async fn uni_driver(connection: Connection, qpack: Arc<Mutex<QpackDecoder>>, closed: Arc<AtomicBool>) {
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
                    connection.close(
                        VarInt::from_u32(http3::H3_STREAM_CREATION_ERROR as u32),
                        b"duplicate control stream",
                    );
                    break;
                }
                control_seen = true;
                let conn = connection.clone();
                tokio::spawn(async move {
                    if let Err((code, reason)) = read_control_stream(recv).await {
                        conn.close(VarInt::from_u32(code as u32), reason.as_bytes());
                    }
                });
            }
            STREAM_QPACK_ENCODER => {
                if encoder_seen {
                    connection.close(
                        VarInt::from_u32(http3::H3_STREAM_CREATION_ERROR as u32),
                        b"duplicate QPACK encoder stream",
                    );
                    break;
                }
                encoder_seen = true;
                let conn = connection.clone();
                let qpack = qpack.clone();
                tokio::spawn(async move {
                    if feed_encoder_stream(recv, qpack).await.is_err() {
                        conn.close(
                            VarInt::from_u32(http3::QPACK_ENCODER_STREAM_ERROR as u32),
                            b"QPACK encoder stream error",
                        );
                    }
                });
            }
            STREAM_QPACK_DECODER => {
                if decoder_seen {
                    connection.close(
                        VarInt::from_u32(http3::H3_STREAM_CREATION_ERROR as u32),
                        b"duplicate QPACK decoder stream",
                    );
                    break;
                }
                decoder_seen = true;
                tokio::spawn(drain_stream(recv, MAX_CONTROL_FRAME));
            }
            STREAM_PUSH => {
                connection.close(
                    VarInt::from_u32(http3::H3_STREAM_CREATION_ERROR as u32),
                    b"unexpected push stream",
                );
                break;
            }
            _ => {
                unknown = unknown.saturating_add(1);
                if unknown > 1024 {
                    connection.close(
                        VarInt::from_u32(http3::H3_EXCESSIVE_LOAD as u32),
                        b"too many unknown unidirectional streams",
                    );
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

async fn read_control_stream(mut recv: RecvStream) -> Result<(), (u64, &'static str)> {
    let mut first = true;
    let mut unknown = 0u32;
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
                    return Err((http3::H3_SETTINGS_ERROR, "duplicate SETTINGS"));
                }
                first = false;
                let mut parsed = Settings::default();
                if parsed.apply(&settings).is_err() {
                    return Err((http3::H3_SETTINGS_ERROR, "invalid SETTINGS"));
                }
            }
            Frame::GoAway(_) | Frame::MaxPushId(_) => {}
            Frame::Headers(_)
            | Frame::Data {
                ..
            }
            | Frame::PushPromise {
                ..
            }
            | Frame::CancelPush(_) => {
                return Err((http3::H3_FRAME_UNEXPECTED, "unexpected control frame"));
            }
            _ => {}
        }
    }
}

async fn feed_encoder_stream(mut recv: RecvStream, qpack: Arc<Mutex<QpackDecoder>>) -> Result<(), Error> {
    loop {
        let chunk = recv
            .read_chunk(16 * 1024, true)
            .await
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let Some(chunk) = chunk else {
            return Ok(());
        };
        if chunk.bytes.is_empty() {
            continue;
        }
        let mut decoder = qpack.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        decoder
            .feed_encoder_stream(&chunk.bytes)
            .map_err(|error| Error::Protocol(error.to_string()))?;
        let _ = decoder.take_instructions();
    }
}

async fn drain_stream(mut recv: RecvStream, limit: usize) {
    let mut total = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        match recv.read(&mut buf).await {
            Ok(None) | Ok(Some(0)) | Err(_) => return,
            Ok(Some(read)) => {
                total += read;
                if total > limit {
                    let _ = recv.stop(VarInt::from_u32(http3::H3_EXCESSIVE_LOAD as u32));
                    return;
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
                    let _ = recv.stop(VarInt::from_u32(http3::H3_EXCESSIVE_LOAD as u32));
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
    finished: bool,
    qpack_failed: Arc<AtomicBool>,
    length_mismatch: Arc<AtomicBool>,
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
                    self.remaining = length;
                }
                FrameType::Headers => {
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
                    if decoded.is_err() {
                        self.qpack_failed.store(true, Ordering::Release);
                        self.finished = true;
                        return Some(Err(io::Error::new(io::ErrorKind::InvalidData, "QPACK trailer error")));
                    }
                }
                FrameType::Unknown(_) => {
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
) -> Result<(), RequestFailure> {
    let Some((frame_type, length)) = frame::read_frame_header(&mut recv, config.max_header_block)
        .await
        .map_err(|_| RequestFailure::Connection(http3::H3_FRAME_ERROR as u32))?
    else {
        return Ok(());
    };
    if frame_type != FrameType::Headers {
        reset(&mut send, &mut recv, http3::H3_FRAME_UNEXPECTED);
        return Ok(());
    }
    let payload = frame::read_payload(&mut recv, length, config.max_header_block)
        .await
        .map_err(|_| RequestFailure::Connection(http3::H3_FRAME_ERROR as u32))?;
    let head = {
        let mut decoder = qpack.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        decoder.decode_request(&payload)
    };
    let head = match head {
        Ok(head) => head,
        Err(_) => {
            reset(&mut send, &mut recv, http3::QPACK_DECOMPRESSION_FAILED);
            return Err(RequestFailure::Connection(http3::QPACK_DECOMPRESSION_FAILED as u32));
        }
    };
    if head.scheme.as_deref() != Some("https") {
        reset(&mut send, &mut recv, http3::H3_MESSAGE_ERROR);
        return Ok(());
    }
    if head.method == Method::CONNECT {
        reset(&mut send, &mut recv, http3::H3_MESSAGE_ERROR);
        return Ok(());
    }
    if head.headers.get(EXPECT).is_some_and(|value| {
        value
            .to_str()
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("100-continue"))
    }) {
        let block = QpackEncoder::new().encode(&[(b":status", b"100")]);
        let mut out = BytesMut::new();
        frame::encode_frame(FrameType::Headers, &block, &mut out);
        send.write_all(&out).await.map_err(|_| RequestFailure::Stream)?;
    }
    let declared = match content_length(&head.headers) {
        Ok(declared) => declared,
        Err(_) => {
            return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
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
    if let Some(host) = head.headers.get(HOST).and_then(|value| value.to_str().ok())
        && let Some(authority) = head.authority.as_deref()
        && !host.eq_ignore_ascii_case(authority)
    {
        return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
    }
    if head.method == Method::QUERY && !head.headers.contains_key(CONTENT_TYPE) {
        return reject(&mut send, &mut recv, StatusCode::BAD_REQUEST, common, &default_headers).await;
    }
    let head_request = head.method == Method::HEAD;
    let uri = head
        .path
        .parse()
        .map_err(|_| RequestFailure::Connection(http3::H3_MESSAGE_ERROR as u32))?;
    let qpack_failed = Arc::new(AtomicBool::new(false));
    let length_mismatch = Arc::new(AtomicBool::new(false));
    let recv = Arc::new(tokio::sync::Mutex::new(Some(recv)));
    let reader = BodyReader {
        recv: recv.clone(),
        qpack,
        config,
        common,
        declared,
        received: 0,
        remaining: 0,
        unknown_bytes: 0,
        finished: false,
        qpack_failed: qpack_failed.clone(),
        length_mismatch: length_mismatch.clone(),
    };
    let body = RequestBody::stream(futures_util::stream::unfold(reader, |mut reader| async move {
        reader.next_chunk().await.map(|item| (item, reader))
    }));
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
    let parts = Parts {
        method: head.method,
        uri,
        version: Version::HTTP_3,
        headers: head.headers,
        extensions: Default::default(),
        server: Some(server),
    };
    let request = Request::from_parts(parts, body);
    let response = match timeout(common.request_timeout, AssertUnwindSafe(handler.call(request)).catch_unwind()).await {
        Ok(Ok(Ok(response))) | Ok(Ok(Err(response))) => response,
        Ok(Err(_)) => Response::from(StatusCode::INTERNAL_SERVER_ERROR),
        Err(_) => {
            let _ = send.reset(VarInt::from_u32(http3::H3_REQUEST_CANCELLED as u32));
            let mut guard = recv.lock().await;
            if let Some(mut stream) = guard.take() {
                let _ = stream.stop(VarInt::from_u32(http3::H3_REQUEST_CANCELLED as u32));
            }
            return Ok(());
        }
    };
    if qpack_failed.load(Ordering::Acquire) {
        return Err(RequestFailure::Connection(http3::QPACK_DECOMPRESSION_FAILED as u32));
    }
    if length_mismatch.load(Ordering::Acquire) {
        let _ = send.reset(VarInt::from_u32(http3::H3_MESSAGE_ERROR as u32));
        return Ok(());
    }
    let max_response = common.max_response_body_bytes;
    let response = match response.body().len() {
        Some(length) if max_response != 0 && length > max_response as u64 => {
            Response::from(StatusCode::INTERNAL_SERVER_ERROR)
        }
        _ => response,
    };
    let (result, ()) = tokio::join!(
        send_response(&mut send, response, head_request, common, &default_headers),
        drain_body(recv.clone(), common.max_body_bytes),
    );
    let mut guard = recv.lock().await;
    if let Some(mut stream) = guard.take() {
        let _ = stream.stop(VarInt::from_u32(http3::H3_REQUEST_CANCELLED as u32));
    }
    drop(guard);
    result.map_err(|_| RequestFailure::Stream)
}

async fn drain_body(recv: Arc<tokio::sync::Mutex<Option<RecvStream>>>, limit: usize) {
    let mut guard = recv.lock().await;
    let Some(recv) = guard.as_mut() else {
        return;
    };
    let mut total = 0u64;
    loop {
        let header = frame::read_frame_header(recv, MAX_CONTROL_FRAME).await;
        let Some((frame_type, length)) = (match header {
            Ok(header) => header,
            Err(_) => return,
        }) else {
            return;
        };
        match frame_type {
            FrameType::Data => {
                if frame::skip_payload(recv, length).await.is_err() {
                    return;
                }
                total = total.saturating_add(length);
                if limit != 0 && total > limit as u64 {
                    return;
                }
            }
            FrameType::Headers => {
                if frame::read_payload(recv, length, MAX_CONTROL_FRAME).await.is_err() {
                    return;
                }
            }
            FrameType::Unknown(_) => {
                if frame::skip_payload(recv, length).await.is_err() {
                    return;
                }
            }
            _ => return,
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
    send_response(send, Response::from(status), false, common, default_headers)
        .await
        .map_err(|_| RequestFailure::Stream)?;
    let _ = recv.stop(VarInt::from_u32(http3::H3_REQUEST_CANCELLED as u32));
    Ok(())
}

async fn send_response(
    send: &mut SendStream,
    response: Response,
    head_request: bool,
    common: HttpCommon,
    default_headers: &HeaderMap,
) -> Result<(), Error> {
    let max_body = common.max_response_body_bytes;
    let (mut parts, mut body) = response.into_parts();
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
    if !parts.headers.contains_key(DATE)
        && let Ok(value) = HeaderValue::from_str(&super::date::http_date())
    {
        parts.headers.insert(DATE, value);
    }
    parts.headers.remove(CONTENT_LENGTH);
    if let Some(length) = body.len() {
        if max_body != 0 && length > max_body as u64 {
            return Err(Error::BodyTooLarge {
                limit: max_body,
            });
        }
        if head_request || !no_body {
            parts.headers.insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&length.to_string()).expect("valid content length"),
            );
        }
    }
    for (name, value) in default_headers {
        if !parts.headers.contains_key(name) {
            parts.headers.insert(name.clone(), value.clone());
        }
    }
    let mut fields: Vec<(&[u8], &[u8])> = Vec::with_capacity(parts.headers.iter().count() + 1);
    let status = parts.status.as_u16().to_string();
    fields.push((b":status", status.as_bytes()));
    for (name, value) in &parts.headers {
        fields.push((name.as_str().as_bytes(), value.as_bytes()));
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
            let _ = send.reset(VarInt::from_u32(http3::H3_INTERNAL_ERROR as u32));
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

fn reset(send: &mut SendStream, recv: &mut RecvStream, code: u64) {
    let code = VarInt::from_u64(code).unwrap_or(VarInt::from_u32(0));
    let _ = send.reset(code);
    let _ = recv.stop(code);
}

fn content_length(headers: &HeaderMap) -> Result<Option<u64>, Error> {
    let mut values = headers.get_all(CONTENT_LENGTH).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(Error::BadRequest("duplicate Content-Length".into()));
    }
    first
        .to_str()
        .map_err(|_| Error::BadRequest("invalid Content-Length".into()))?
        .parse()
        .map(Some)
        .map_err(|_| Error::BadRequest("invalid Content-Length".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_content_length_is_rejected() {
        let mut headers = HeaderMap::new();
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("1"));
        headers.append(CONTENT_LENGTH, HeaderValue::from_static("1"));
        assert!(content_length(&headers).is_err());
    }

    #[test]
    fn token_aead_round_trips() {
        use quinn_proto::crypto::HandshakeTokenKey;
        let key = TokenKey::new().unwrap();
        let aead = key.aead_from_hkdf(b"random");
        let mut data = b"token".to_vec();
        aead.seal(&mut data, b"aad").unwrap();
        let opened = aead.open(&mut data, b"aad").unwrap();
        assert_eq!(opened, b"token");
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
