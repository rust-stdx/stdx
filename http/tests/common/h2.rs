//! A small HTTP/2 test server built on the public `http::http2` codecs.
//!
//! It supports multiplexing, flow control, request bodies, and RFC 8441
//! extended `CONNECT` streams for the WebSocket tests. It is intentionally
//! limited to what the client test suite needs.

use std::{collections::HashMap, sync::Arc};

use bytes::{Bytes, BytesMut};
use futures_util::future::BoxFuture;
use http::{
    HeaderMap, Method, Request, Response, StatusCode, Uri,
    http2::{
        DEFAULT_MAX_HEADER_FIELDS, DEFAULT_MAX_HEADER_LIST_SIZE, Frame, FrameDecoder, HpackDecoder, HpackEncoder,
        SettingId, Settings, frame,
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
};

use super::Handler;

const MAX_BODY: usize = 16 * 1024 * 1024;
const INITIAL_WINDOW: i64 = 65_535;
const MAX_FRAME: u32 = 16_384;

/// The callback run after an extended `CONNECT` response has been sent.
pub type ConnectCallback = Box<dyn FnOnce(tokio::io::DuplexStream) -> BoxFuture<'static, ()> + Send>;

/// Produces the handshake response and the WebSocket loop for an extended
/// `CONNECT` request.
pub type ConnectHandler = Arc<dyn Fn(Request) -> (Response, ConnectCallback) + Send + Sync>;

#[allow(clippy::large_enum_variant)]
enum Outbound {
    Response {
        stream_id: u32,
        response: Response,
        keep_open: bool,
    },
    ConnectData {
        stream_id: u32,
        data: Bytes,
        fin: bool,
    },
}

struct StreamState {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: BytesMut,
    header_block: BytesMut,
    header_end_stream: bool,
    expecting_continuation: bool,
    end_received: bool,
    sent_end: bool,
    send_window: i64,
    pending: BytesMut,
    pending_offset: usize,
    pending_fin: bool,
    connect_tx: Option<mpsc::Sender<Bytes>>,
}

impl StreamState {
    fn new(method: Method, uri: Uri, headers: HeaderMap) -> Self {
        StreamState {
            method,
            uri,
            headers,
            body: BytesMut::new(),
            header_block: BytesMut::new(),
            header_end_stream: false,
            expecting_continuation: false,
            end_received: false,
            sent_end: false,
            send_window: INITIAL_WINDOW,
            pending: BytesMut::new(),
            pending_offset: 0,
            pending_fin: false,
            connect_tx: None,
        }
    }

    fn request(&self, body: Bytes) -> Request {
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(self.uri.clone())
            .body(body)
            .unwrap();
        *request.headers_mut() = self.headers.clone();
        request
    }
}

/// Serves HTTP/2 on `io`.
pub async fn serve<S>(io: S, handler: Handler, connect: Option<ConnectHandler>, max_streams: Option<u32>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    serve_with_connect_protocol(io, handler, connect, max_streams, true, INITIAL_WINDOW as u32).await;
}

/// Serves HTTP/2 on `io`, optionally advertising `SETTINGS_ENABLE_CONNECT_PROTOCOL`
/// and with a caller-chosen `SETTINGS_INITIAL_WINDOW_SIZE`.
pub async fn serve_with_connect_protocol<S>(
    mut io: S,
    handler: Handler,
    connect: Option<ConnectHandler>,
    max_streams: Option<u32>,
    enable_connect_protocol: bool,
    initial_window: u32,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut preface = [0u8; 24];
    if io.read_exact(&mut preface).await.is_err() || &preface != http::http2::PREFACE {
        return;
    }

    let mut pairs = vec![
        (SettingId::HeaderTableSize.as_u16(), 0),
        (SettingId::MaxConcurrentStreams.as_u16(), max_streams.unwrap_or(128)),
        (SettingId::InitialWindowSize.as_u16(), initial_window),
        (SettingId::MaxFrameSize.as_u16(), MAX_FRAME),
        (SettingId::MaxHeaderListSize.as_u16(), DEFAULT_MAX_HEADER_LIST_SIZE as u32),
    ];
    if enable_connect_protocol {
        pairs.push((SettingId::EnableConnectProtocol.as_u16(), 1));
    }
    if io.write_all(&frame::encode_settings(&pairs)).await.is_err() {
        return;
    }
    let _ = io.flush().await;

    let (out_tx, mut out_rx) = mpsc::channel::<Outbound>(64);
    let mut decoder = FrameDecoder::new(MAX_FRAME);
    let mut hpack = HpackDecoder::new(DEFAULT_MAX_HEADER_LIST_SIZE, DEFAULT_MAX_HEADER_FIELDS);
    let mut streams: HashMap<u32, StreamState> = HashMap::new();
    let mut peer = Settings::default();
    let mut conn_send_window = INITIAL_WINDOW;
    let mut buf = [0u8; 8192];

    loop {
        tokio::select! {
            read = io.read(&mut buf) => {
                match read {
                    Ok(0) | Err(_) => break,
                    Ok(n) => decoder.push(&buf[..n]),
                }
            }
            message = out_rx.recv() => {
                let Some(message) = message else { break };
                match message {
                    Outbound::Response { stream_id, response, keep_open } => {
                        send_response(&mut io, stream_id, response, keep_open, &mut streams, peer.max_frame_size).await;
                    }
                    Outbound::ConnectData { stream_id, data, fin } => {
                        if let Some(stream) = streams.get_mut(&stream_id) {
                            if !data.is_empty() {
                                stream.pending.extend_from_slice(&data);
                            }
                            if fin {
                                stream.pending_fin = true;
                            }
                        }
                    }
                }
            }
        }

        while let Ok(Some(message)) = decoder.next_frame() {
            match message {
                Frame::Settings {
                    ack: false,
                    settings,
                } => {
                    let previous = peer;
                    if peer.apply(&settings).is_err() {
                        break;
                    }
                    if previous.initial_window_size != peer.initial_window_size {
                        let delta = peer.initial_window_size as i64 - previous.initial_window_size as i64;
                        for stream in streams.values_mut() {
                            stream.send_window += delta;
                        }
                    }
                    let _ = io.write_all(&frame::encode_settings_ack()).await;
                }
                Frame::Settings {
                    ack: true, ..
                } => {}
                Frame::Ping {
                    ack: false,
                    data,
                } => {
                    let _ = io.write_all(&frame::encode_ping(true, data)).await;
                }
                Frame::Headers {
                    stream_id,
                    end_stream,
                    end_headers,
                    fragment,
                } => {
                    if !end_headers {
                        let stream = streams
                            .entry(stream_id)
                            .or_insert_with(|| StreamState::new(Method::GET, Uri::from_static("/"), HeaderMap::new()));
                        if stream.header_block.len() + fragment.len() > 64 * 1024 {
                            streams.remove(&stream_id);
                            continue;
                        }
                        stream.header_block.extend_from_slice(&fragment);
                        stream.header_end_stream |= end_stream;
                        stream.expecting_continuation = true;
                        continue;
                    }
                    let block = fragment.to_vec();
                    if let Some(stream) = streams.get_mut(&stream_id)
                        && stream.expecting_continuation
                    {
                        stream.header_block.extend_from_slice(&block);
                        stream.expecting_continuation = false;
                        let block = std::mem::take(&mut stream.header_block);
                        let end = stream.header_end_stream;
                        finish_headers(stream_id, &block, end, &mut hpack, &mut streams, &handler, &connect, &out_tx);
                        continue;
                    }
                    finish_headers(
                        stream_id,
                        &block,
                        end_stream,
                        &mut hpack,
                        &mut streams,
                        &handler,
                        &connect,
                        &out_tx,
                    );
                }
                Frame::Continuation {
                    stream_id,
                    end_headers,
                    fragment,
                } => {
                    let Some(stream) = streams.get_mut(&stream_id) else {
                        continue;
                    };
                    if !stream.expecting_continuation {
                        continue;
                    }
                    if stream.header_block.len() + fragment.len() > 64 * 1024 {
                        streams.remove(&stream_id);
                        continue;
                    }
                    stream.header_block.extend_from_slice(&fragment);
                    if end_headers {
                        stream.expecting_continuation = false;
                        let block = std::mem::take(&mut stream.header_block);
                        let end = stream.header_end_stream;
                        finish_headers(stream_id, &block, end, &mut hpack, &mut streams, &handler, &connect, &out_tx);
                    }
                }
                Frame::Data {
                    stream_id,
                    end_stream,
                    data,
                    flow_len,
                } => {
                    if flow_len > 0 {
                        let _ = io.write_all(&frame::encode_window_update(0, flow_len as u32)).await;
                        let _ = io
                            .write_all(&frame::encode_window_update(stream_id, flow_len as u32))
                            .await;
                    }
                    let Some(stream) = streams.get_mut(&stream_id) else {
                        continue;
                    };
                    if let Some(tx) = stream.connect_tx.as_ref() {
                        if !data.is_empty() {
                            let _ = tx.send(data).await;
                        }
                        if end_stream {
                            stream.end_received = true;
                            stream.connect_tx = None;
                        }
                        continue;
                    }
                    if stream.body.len() + data.len() > MAX_BODY {
                        streams.remove(&stream_id);
                        let _ = io.write_all(&frame::encode_rst_stream(stream_id, 0x0B)).await;
                        continue;
                    }
                    stream.body.extend_from_slice(&data);
                    if end_stream {
                        stream.end_received = true;
                        let body = std::mem::take(&mut stream.body).freeze();
                        let request = stream.request(body);
                        let out = out_tx.clone();
                        let handler = handler.clone();
                        tokio::spawn(async move {
                            let response = match handler(request).await {
                                Ok(response) => response,
                                Err(_) => Response::builder()
                                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                                    .body(Bytes::new())
                                    .unwrap(),
                            };
                            let _ = out
                                .send(Outbound::Response {
                                    stream_id,
                                    response,
                                    keep_open: false,
                                })
                                .await;
                        });
                    }
                }
                Frame::WindowUpdate {
                    stream_id,
                    increment,
                } => {
                    if stream_id == 0 {
                        conn_send_window += increment as i64;
                    } else if let Some(stream) = streams.get_mut(&stream_id) {
                        stream.send_window += increment as i64;
                    }
                }
                Frame::RstStream {
                    stream_id, ..
                } => {
                    streams.remove(&stream_id);
                }
                Frame::GoAway {
                    ..
                } => break,
                _ => {}
            }
        }

        flush_pending(&mut io, &mut streams, &mut conn_send_window, peer.max_frame_size).await;
        streams.retain(|_, stream| !(stream.end_received && stream.sent_end));
    }
}

fn finish_headers(
    stream_id: u32,
    block: &[u8],
    end_stream: bool,
    hpack: &mut HpackDecoder,
    streams: &mut HashMap<u32, StreamState>,
    handler: &Handler,
    connect: &Option<ConnectHandler>,
    out_tx: &mpsc::Sender<Outbound>,
) {
    let Ok(head) = hpack.decode_request(block) else {
        streams.remove(&stream_id);
        return;
    };
    let uri = head.path.parse::<Uri>().unwrap_or_else(|_| Uri::from_static("/"));
    if let Some(connect) = connect
        && head.method == Method::CONNECT
        && head.protocol.as_deref() == Some("websocket")
    {
        let mut request = Request::builder()
            .method(head.method)
            .uri(uri)
            .body(Bytes::new())
            .unwrap();
        *request.headers_mut() = head.headers;
        start_connect(stream_id, request, connect, out_tx, streams);
        return;
    }
    if end_stream {
        let mut stream = StreamState::new(head.method, uri, head.headers);
        stream.end_received = true;
        let request = stream.request(Bytes::new());
        streams.insert(stream_id, stream);
        let out = out_tx.clone();
        let handler = handler.clone();
        tokio::spawn(async move {
            let response = match handler(request).await {
                Ok(response) => response,
                Err(_) => Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(Bytes::new())
                    .unwrap(),
            };
            let _ = out
                .send(Outbound::Response {
                    stream_id,
                    response,
                    keep_open: false,
                })
                .await;
        });
        return;
    }
    let stream = StreamState::new(head.method, uri, head.headers);
    streams.insert(stream_id, stream);
}

fn start_connect(
    stream_id: u32,
    request: Request,
    connect: &ConnectHandler,
    out_tx: &mpsc::Sender<Outbound>,
    streams: &mut HashMap<u32, StreamState>,
) {
    let (response, callback) = connect(request);
    let keep_open = response.status() == StatusCode::OK;
    let (driver_io, ws_io) = tokio::io::duplex(256 * 1024);
    let (mut read, mut write) = tokio::io::split(driver_io);
    let (in_tx, mut in_rx) = mpsc::channel::<Bytes>(16);

    tokio::spawn(async move {
        while let Some(data) = in_rx.recv().await {
            if write.write_all(&data).await.is_err() {
                break;
            }
        }
        let _ = write.shutdown().await;
    });

    let out = out_tx.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = Bytes::copy_from_slice(&buf[..n]);
                    if out
                        .send(Outbound::ConnectData {
                            stream_id,
                            data,
                            fin: false,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        let _ = out
            .send(Outbound::ConnectData {
                stream_id,
                data: Bytes::new(),
                fin: true,
            })
            .await;
    });

    tokio::spawn(callback(ws_io));

    let mut stream = StreamState::new(Method::CONNECT, Uri::from_static("/"), HeaderMap::new());
    stream.connect_tx = Some(in_tx);
    streams.insert(stream_id, stream);
    let _ = out_tx.try_send(Outbound::Response {
        stream_id,
        response,
        keep_open,
    });
}

async fn send_response<S>(
    io: &mut S,
    stream_id: u32,
    response: Response,
    keep_open: bool,
    streams: &mut HashMap<u32, StreamState>,
    max_frame: u32,
) where
    S: AsyncWrite + Unpin,
{
    let (parts, body) = response.into_parts();
    let mut fields: Vec<(Vec<u8>, Vec<u8>)> =
        vec![(b":status".to_vec(), parts.status.as_u16().to_string().into_bytes())];
    for (name, value) in &parts.headers {
        if matches!(
            name.as_str(),
            "connection" | "proxy-connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "te"
        ) {
            continue;
        }
        fields.push((name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()));
    }
    let refs: Vec<(&[u8], &[u8])> = fields
        .iter()
        .map(|(name, value)| (name.as_slice(), value.as_slice()))
        .collect();
    let block = HpackEncoder::new().encode(&refs);
    let body = body.as_bytes().unwrap_or_default();
    let end_stream = !keep_open && body.is_empty();
    for frame in frame::encode_header_block(stream_id, end_stream, &block, max_frame as usize) {
        let _ = io.write_all(&frame).await;
    }
    if let Some(stream) = streams.get_mut(&stream_id) {
        if end_stream {
            stream.sent_end = true;
        }
        if !body.is_empty() {
            stream.pending = BytesMut::from(body);
            stream.pending_offset = 0;
        }
    }
    let _ = io.flush().await;
}

async fn flush_pending<S>(
    io: &mut S,
    streams: &mut HashMap<u32, StreamState>,
    conn_send_window: &mut i64,
    max_frame: u32,
) where
    S: AsyncWrite + Unpin,
{
    let mut out = BytesMut::new();
    for (stream_id, stream) in streams.iter_mut() {
        while stream.pending_offset < stream.pending.len() {
            let allowed = (*conn_send_window)
                .min(stream.send_window)
                .min(max_frame as i64)
                .min((stream.pending.len() - stream.pending_offset) as i64);
            if allowed <= 0 {
                break;
            }
            let start = stream.pending_offset;
            let end = start + allowed as usize;
            let fin = end == stream.pending.len() && (stream.end_received || stream.pending_fin);
            out.extend_from_slice(&frame::encode_data(*stream_id, fin, &stream.pending[start..end]));
            stream.pending_offset = end;
            *conn_send_window -= allowed;
            stream.send_window -= allowed;
            if fin {
                stream.sent_end = true;
            }
        }
        if stream.pending_offset >= stream.pending.len() && stream.pending_fin && !stream.sent_end {
            out.extend_from_slice(&frame::encode_data(*stream_id, true, b""));
            stream.sent_end = true;
        }
    }
    if !out.is_empty() {
        let _ = io.write_all(&out).await;
        let _ = io.flush().await;
    }
}
