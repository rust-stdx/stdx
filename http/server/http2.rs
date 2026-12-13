//! HTTP/2 server connection driver.
//!
//! Request and response bodies are streamed: request DATA is forwarded to the
//! handler through a bounded per-stream channel with stream-level flow control,
//! and response chunks are written as the peer's windows allow. The
//! implementation is deliberately strict about framing, header-block, stream,
//! reset, empty-DATA and CONTINUATION limits, and `:authority` / `Host`
//! consistency.

#[cfg(feature = "websocket")]
use std::future::Future;
use std::{
    collections::{HashMap, VecDeque},
    io,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

#[cfg(feature = "websocket")]
use bytes::Buf;
use bytes::{Bytes, BytesMut};
use futures_util::{FutureExt, Stream, StreamExt};
use small_collections::SmallVec;
#[cfg(feature = "websocket")]
use tokio::io::ReadBuf;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf},
    sync::mpsc,
    task::JoinSet,
    time::timeout,
};

#[cfg(feature = "websocket")]
use super::websocket::{ExtendedWebSocket, WebSocketSupport, serve_upgraded, take_on_upgrade};
use super::{
    config::{Http2Config, HttpCommon, ServerState},
    error::Error,
};
use crate::{
    RequestBody,
    http_types::{
        HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Version,
        header::{CONTENT_LENGTH, CONTENT_TYPE, DATE, EXPECT, HOST},
        request::Parts,
        response::Parts as ResponseParts,
    },
    http2::{
        PREFACE,
        frame::{self, Frame, FrameDecoder},
        hpack::{HpackDecoder, HpackEncoder},
        settings::Settings,
    },
    request::BodyLimitError,
    request_context::{ConnectionContext, RequestLimits, ServerContext},
    server::handler::BoxedHandler,
};

const ERROR_PROTOCOL: u32 = 0x01;
const ERROR_INTERNAL: u32 = 0x02;
const ERROR_REFUSED_STREAM: u32 = 0x07;
const ERROR_CANCEL: u32 = 0x08;

const BODY_CHANNEL: usize = 4;
/// Number of response chunks a handler may queue before it is backpressured.
const RESPONSE_DATA_CHANNEL: usize = 4;
/// Largest single response chunk queued by a handler.
const RESPONSE_CHUNK: usize = 16 * 1024;

enum ResponseEvent {
    Head(u32, Box<ResponseParts>, Option<u64>),
    End(u32),
    Reset(u32, u32),
}

type ResponseSender = mpsc::Sender<ResponseEvent>;

enum BodyEvent {
    Consumed(u32, usize),
    Cancel(u32),
}

struct StreamState {
    content_length: Option<u64>,
    body_received: u64,
    body_end: bool,
    body_tx: Option<mpsc::Sender<Result<Bytes, io::Error>>>,
    body_pending: VecDeque<Bytes>,
    body_pending_bytes: usize,
    body_error: Option<Error>,
    body_cancelled: bool,
    reset: bool,
    send_window: i64,
    recv_window: i64,
    data_rx: Option<mpsc::Receiver<Bytes>>,
    pending_body: VecDeque<Bytes>,
    pending_body_bytes: usize,
    response_end: bool,
    end_sent: bool,
    headers_sent: bool,
    head_request: bool,
    deadline: Instant,
}

struct H2BodyStream {
    stream_id: u32,
    rx: mpsc::Receiver<Result<Bytes, io::Error>>,
    events: mpsc::UnboundedSender<BodyEvent>,
    finished: bool,
}

impl Stream for H2BodyStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(item)) => {
                if let Ok(chunk) = &item {
                    let _ = self.events.send(BodyEvent::Consumed(self.stream_id, chunk.len()));
                }
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => {
                self.finished = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for H2BodyStream {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.events.send(BodyEvent::Cancel(self.stream_id));
        }
    }
}

#[derive(Debug)]
pub(crate) struct RequestHead {
    method: Method,
    authority: Option<String>,
    path: String,
    protocol: Option<String>,
    headers: HeaderMap,
}

struct Continuation {
    stream_id: u32,
    end_stream: bool,
    block: BytesMut,
    frames: u32,
}

pub(crate) async fn serve<T>(
    io: T,
    state: Arc<ServerState>,
    config: Http2Config,
    common: HttpCommon,
    alt_svc: Option<HeaderValue>,
    default_headers: &HeaderMap,
    context: ConnectionContext,
    limits: Arc<RequestLimits>,
    #[cfg(feature = "websocket")] websocket: Option<Arc<WebSocketSupport>>,
) -> Result<(), Error>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(io);
    let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(64);
    let writer_closed = Arc::new(AtomicBool::new(false));
    let writer_flag = writer_closed.clone();
    let writer_task = tokio::spawn(async move {
        while let Some(bytes) = out_rx.recv().await {
            let written = timeout(Duration::from_secs(30), writer.write_all(&bytes)).await;
            if !matches!(written, Ok(Ok(()))) {
                writer_flag.store(true, Ordering::Release);
                return;
            }
            if writer.flush().await.is_err() {
                writer_flag.store(true, Ordering::Release);
                return;
            }
        }
    });

    let error_tx = out_tx.clone();
    let result = drive(
        &mut reader,
        &config,
        common,
        state.clone(),
        alt_svc,
        default_headers,
        context,
        limits,
        out_tx,
        writer_closed,
        #[cfg(feature = "websocket")]
        websocket,
    )
    .await;
    if result.is_err() {
        let _ = error_tx
            .send(frame::encode_goaway(0, ERROR_PROTOCOL, b"protocol error").freeze())
            .await;
    }
    drop(error_tx);
    if timeout(Duration::from_secs(1), writer_task).await.is_err() {
        // The writer task is already gone or blocked; dropping the connection
        // closes the transport either way.
    }
    result
}

async fn drive<T>(
    reader: &mut ReadHalf<T>,
    config: &Http2Config,
    common: HttpCommon,
    state: Arc<ServerState>,
    alt_svc: Option<HeaderValue>,
    default_headers: &HeaderMap,
    context: ConnectionContext,
    limits: Arc<RequestLimits>,
    out_tx: mpsc::Sender<Bytes>,
    writer_closed: Arc<AtomicBool>,
    #[cfg(feature = "websocket")] websocket: Option<Arc<WebSocketSupport>>,
) -> Result<(), Error>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let connection = Arc::new(context);
    let mut preface = [0u8; 24];
    timeout(common.header_read_timeout, reader.read_exact(&mut preface))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::Io)?;
    if &preface != PREFACE {
        return Err(Error::Protocol("invalid HTTP/2 client preface".into()));
    }

    #[cfg(feature = "websocket")]
    let settings = server_settings(config, websocket.is_some());
    #[cfg(not(feature = "websocket"))]
    let settings = server_settings(config, false);
    send(&out_tx, frame::encode_settings(&settings)).await?;
    let mut conn_recv_window: i64 = 65_535;
    if config.connection_window > 65_535 {
        let increment = config.connection_window - 65_535;
        send(&out_tx, frame::encode_window_update(0, increment)).await?;
        conn_recv_window = config.connection_window as i64;
    }

    let mut decoder = FrameDecoder::new(config.max_frame_size);
    let mut read_buf = BytesMut::with_capacity(16 * 1024);
    let mut streams: HashMap<u32, StreamState> = HashMap::new();
    let mut hpack = HpackDecoder::with_table_size(config.max_header_list_size, common.max_header_fields, 4096);
    let mut hpack_encoder = HpackEncoder::new();
    let (response_tx, mut response_rx) = mpsc::channel::<ResponseEvent>(4);
    let (body_events_tx, mut body_events_rx) = mpsc::unbounded_channel::<BodyEvent>();
    let mut continuation: Option<Continuation> = None;
    let mut peer = Settings::default();
    let mut last_client_stream = 0u32;
    let mut total_streams = 0u32;
    let mut reset_streams = 0u32;
    let mut empty_data = 0u32;
    let mut cheap_frames = 0u32;
    let data_notify = Arc::new(tokio::sync::Notify::new());
    let mut first_frame = true;
    let mut frame_deadline: Option<Instant> = None;
    let mut conn_send_window: i64 = 65_535;
    let mut goaway = false;
    let mut goaway_sent = false;
    let mut tasks = JoinSet::new();
    let mut shutdown = state.subscribe();

    loop {
        if state.is_shutdown() && !goaway_sent {
            let _ = send(&out_tx, frame::encode_goaway(last_client_stream, 0, b"")).await;
            goaway_sent = true;
            goaway = true;
        }
        if writer_closed.load(Ordering::Acquire) {
            break;
        }
        while let Some(frame) = decoder.next_frame().map_err(Error::from)? {
            if first_frame {
                if matches!(
                    frame,
                    Frame::Settings {
                        ack: false,
                        ..
                    }
                ) {
                    first_frame = false;
                } else {
                    return Err(Error::Protocol("the first client frame must be SETTINGS".into()));
                }
            }
            // RFC 9113 §6.2: no frame other than CONTINUATION may be
            // interleaved with a header block.
            if let Some(pending) = &continuation {
                match &frame {
                    Frame::Continuation {
                        stream_id, ..
                    } if *stream_id == pending.stream_id => {}
                    _ => {
                        return Err(Error::Protocol("frame interleaved with a header block".into()));
                    }
                }
            }
            let cheap = match &frame {
                Frame::Data {
                    data, ..
                } => data.is_empty(),
                Frame::Headers {
                    fragment, ..
                } => fragment.is_empty(),
                Frame::Settings {
                    ..
                }
                | Frame::Ping {
                    ..
                }
                | Frame::WindowUpdate {
                    ..
                }
                | Frame::Priority {
                    ..
                }
                | Frame::RstStream {
                    ..
                }
                | Frame::GoAway {
                    ..
                }
                | Frame::Continuation {
                    ..
                }
                | Frame::Unknown {
                    ..
                } => true,
                Frame::PushPromise {
                    ..
                } => false,
            };
            if cheap {
                cheap_frames = cheap_frames.saturating_add(1);
                if cheap_frames > config.max_cheap_frames {
                    return Err(Error::Protocol("too many control/empty frames".into()));
                }
            } else {
                cheap_frames = 0;
            }
            match frame {
                Frame::Headers {
                    stream_id,
                    end_stream,
                    end_headers,
                    fragment,
                } => {
                    if stream_id == 0 || stream_id % 2 == 0 {
                        return Err(Error::Protocol("invalid client stream id".into()));
                    }
                    if stream_id <= last_client_stream && !streams.contains_key(&stream_id) {
                        return Err(Error::Protocol("stream id did not increase".into()));
                    }
                    if stream_id > last_client_stream {
                        last_client_stream = stream_id;
                        total_streams = total_streams.saturating_add(1);
                    }
                    if total_streams > config.max_streams_per_connection {
                        return Err(Error::Protocol("too many streams on connection".into()));
                    }
                    if fragment.len() > config.max_header_block {
                        return Err(Error::Protocol("header block exceeds its limit".into()));
                    }
                    if !end_headers {
                        continuation = Some(Continuation {
                            stream_id,
                            end_stream,
                            block: BytesMut::from(&fragment[..]),
                            frames: 0,
                        });
                    } else {
                        handle_headers(
                            stream_id,
                            end_stream,
                            fragment,
                            &mut streams,
                            &mut hpack,
                            config,
                            common,
                            peer.initial_window_size as i64,
                            &connection,
                            &limits,
                            state.handler.clone(),
                            &response_tx,
                            &body_events_tx,
                            &out_tx,
                            goaway,
                            &data_notify,
                            &mut tasks,
                            #[cfg(feature = "websocket")]
                            websocket.as_ref(),
                            #[cfg(feature = "websocket")]
                            state.websocket_shutdown(),
                        )
                        .await?;
                    }
                }
                Frame::Continuation {
                    stream_id,
                    end_headers,
                    fragment,
                } => {
                    let Some(pending) = &mut continuation else {
                        return Err(Error::Protocol("CONTINUATION without HEADERS".into()));
                    };
                    if pending.stream_id != stream_id {
                        return Err(Error::Protocol("CONTINUATION on the wrong stream".into()));
                    }
                    pending.frames = pending.frames.saturating_add(1);
                    if pending.frames > config.max_continuation_frames {
                        return Err(Error::Protocol("too many CONTINUATION frames".into()));
                    }
                    if pending.block.len().saturating_add(fragment.len()) > config.max_header_block {
                        return Err(Error::Protocol("header block exceeds its limit".into()));
                    }
                    pending.block.extend_from_slice(&fragment);
                    if end_headers {
                        let pending = continuation.take().expect("checked");
                        handle_headers(
                            pending.stream_id,
                            pending.end_stream,
                            pending.block.freeze(),
                            &mut streams,
                            &mut hpack,
                            config,
                            common,
                            peer.initial_window_size as i64,
                            &connection,
                            &limits,
                            state.handler.clone(),
                            &response_tx,
                            &body_events_tx,
                            &out_tx,
                            goaway,
                            &data_notify,
                            &mut tasks,
                            #[cfg(feature = "websocket")]
                            websocket.as_ref(),
                            #[cfg(feature = "websocket")]
                            state.websocket_shutdown(),
                        )
                        .await?;
                    }
                }
                Frame::Data {
                    stream_id,
                    end_stream,
                    data,
                    flow_len,
                } => {
                    if data.is_empty() {
                        empty_data = empty_data.saturating_add(1);
                        if empty_data > config.max_empty_data_frames {
                            return Err(Error::Protocol("too many empty DATA frames".into()));
                        }
                    } else {
                        empty_data = 0;
                    }
                    conn_recv_window = conn_recv_window.saturating_sub(flow_len as i64);
                    if conn_recv_window < 0 {
                        return Err(Error::Protocol("connection flow-control violation".into()));
                    }
                    let buffered_request_bytes: usize = if data.is_empty() {
                        0
                    } else {
                        streams.values().map(|stream| stream.body_pending_bytes).sum()
                    };
                    let Some(stream) = streams.get_mut(&stream_id) else {
                        if stream_id.is_multiple_of(2) || stream_id > last_client_stream {
                            return Err(Error::Protocol("DATA on an idle stream".into()));
                        }
                        // The stream may have been reset or completed. Credit the
                        // connection window back as well as telling the peer so
                        // local accounting does not drift.
                        conn_recv_window = conn_recv_window.saturating_add(flow_len as i64);
                        if flow_len > 0 {
                            let _ = send(&out_tx, frame::encode_window_update(0, flow_len as u32)).await;
                        }
                        continue;
                    };
                    if stream.reset {
                        if flow_len > 0 {
                            let _ = send(&out_tx, frame::encode_window_update(0, flow_len as u32)).await;
                        }
                        conn_recv_window = conn_recv_window.saturating_add(flow_len as i64);
                        continue;
                    }
                    if stream.body_cancelled {
                        if flow_len > 0 {
                            let _ = send(&out_tx, frame::encode_window_update(0, flow_len as u32)).await;
                        }
                        conn_recv_window = conn_recv_window.saturating_add(flow_len as i64);
                        continue;
                    }
                    if stream.body_end {
                        // The peer already ended this stream; ignore the payload
                        // and credit the connection window rather than treating
                        // it as a connection error (RFC 9113 §5.1).
                        conn_recv_window = conn_recv_window.saturating_add(flow_len as i64);
                        if flow_len > 0 {
                            let _ = send(&out_tx, frame::encode_window_update(0, flow_len as u32)).await;
                        }
                        continue;
                    }
                    if Instant::now() > stream.deadline {
                        count_reset(&mut reset_streams, config.max_reset_streams)?;
                        stream.reset = true;
                        let _ = send(&out_tx, frame::encode_rst_stream(stream_id, ERROR_CANCEL)).await;
                        streams.remove(&stream_id);
                        continue;
                    }
                    stream.recv_window = stream.recv_window.saturating_sub(flow_len as i64);
                    if stream.recv_window < 0 {
                        return Err(Error::Protocol("stream flow-control violation".into()));
                    }
                    stream.body_received = stream.body_received.saturating_add(data.len() as u64);
                    let data_empty = data.is_empty();
                    if stream.body_error.is_none()
                        && common.max_body_bytes != 0
                        && stream.body_received > common.max_body_bytes as u64
                    {
                        stream.body_error = Some(Error::BodyTooLarge {
                            limit: common.max_body_bytes,
                        });
                    }
                    if !data_empty && stream.body_error.is_none() {
                        if buffered_request_bytes.saturating_add(data.len()) > config.max_buffered_request_bytes {
                            stream.body_error = Some(Error::BodyTooLarge {
                                limit: config.max_buffered_request_bytes,
                            });
                        } else {
                            stream.body_pending_bytes = stream.body_pending_bytes.saturating_add(data.len());
                            stream.body_pending.push_back(data);
                        }
                    }
                    if end_stream {
                        stream.body_end = true;
                        if let Some(declared) = stream.content_length
                            && declared != stream.body_received
                            && stream.body_error.is_none()
                        {
                            stream.body_error =
                                Some(Error::BadRequest("Content-Length does not match the body".into()));
                        }
                    }
                    if !data_empty {
                        let update = u32::try_from(flow_len).unwrap_or(u32::MAX);
                        let _ = send(&out_tx, frame::encode_window_update(0, update)).await;
                    }
                    conn_recv_window = conn_recv_window.saturating_add(flow_len as i64);
                    let closed = {
                        let Some(stream) = streams.get_mut(&stream_id) else {
                            continue;
                        };
                        flush_body(stream)
                    };
                    if closed {
                        count_reset(&mut reset_streams, config.max_reset_streams)?;
                        let _ = send(&out_tx, frame::encode_rst_stream(stream_id, ERROR_CANCEL)).await;
                        streams.remove(&stream_id);
                    }
                }
                Frame::Settings {
                    ack,
                    settings,
                } => {
                    if ack {
                        continue;
                    }
                    // SETTINGS floods are bounded by the cheap-frame budget,
                    // which is reset by real DATA/HEADERS progress. A lifetime
                    // cap here would disconnect long-lived but healthy peers.
                    let previous = peer.apply(&settings)?;
                    let delta = peer.initial_window_size as i64 - previous.initial_window_size as i64;
                    if delta != 0 {
                        for stream in streams.values_mut() {
                            stream.send_window = stream.send_window.saturating_add(delta);
                        }
                    }
                    let _ = send(&out_tx, frame::encode_settings_ack()).await;
                }
                Frame::WindowUpdate {
                    stream_id,
                    increment,
                } => {
                    if increment == 0 {
                        if stream_id == 0 {
                            return Err(Error::Protocol("zero connection WINDOW_UPDATE".into()));
                        }
                        if streams.contains_key(&stream_id) {
                            return Err(Error::Protocol("zero stream WINDOW_UPDATE".into()));
                        }
                        // A zero increment on a closed stream is harmless.
                        continue;
                    }
                    if stream_id != 0 && (stream_id.is_multiple_of(2) || stream_id > last_client_stream) {
                        return Err(Error::Protocol("WINDOW_UPDATE on an idle stream".into()));
                    }
                    if stream_id == 0 {
                        conn_send_window = conn_send_window.saturating_add(increment as i64);
                        if conn_send_window > 0x7FFF_FFFF {
                            return Err(Error::Protocol("connection WINDOW_UPDATE overflow".into()));
                        }
                    } else if let Some(stream) = streams.get_mut(&stream_id) {
                        stream.send_window = stream.send_window.saturating_add(increment as i64);
                        if stream.send_window > 0x7FFF_FFFF {
                            return Err(Error::Protocol("stream WINDOW_UPDATE overflow".into()));
                        }
                    }
                    flush_streams(&mut streams, config, &mut conn_send_window, &out_tx).await?;
                }
                Frame::RstStream {
                    stream_id, ..
                } => {
                    count_reset(&mut reset_streams, config.max_reset_streams)?;
                    if stream_id.is_multiple_of(2)
                        || (!streams.contains_key(&stream_id) && stream_id > last_client_stream)
                    {
                        return Err(Error::Protocol("RST_STREAM on an idle stream".into()));
                    }
                    streams.remove(&stream_id);
                }
                Frame::Ping {
                    ack,
                    data,
                } => {
                    if !ack {
                        let _ = send(&out_tx, frame::encode_ping(true, data)).await;
                    }
                }
                Frame::Priority {
                    ..
                } => {}
                Frame::GoAway {
                    ..
                } => {
                    goaway = true;
                }
                Frame::PushPromise {
                    ..
                } => {
                    return Err(Error::Protocol("clients must not send PUSH_PROMISE".into()));
                }
                Frame::Unknown {
                    ..
                } => {}
            }
        }

        if goaway && streams.is_empty() {
            break;
        }
        if decoder.buffered() == 0 {
            frame_deadline = None;
        } else if frame_deadline.is_none() {
            frame_deadline = Some(Instant::now() + common.header_read_timeout);
        }
        let read_timeout = frame_deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(common.idle_timeout);

        tokio::select! {
            read = timeout(read_timeout, reader.read_buf(&mut read_buf)) => {
                let read = read
                    .map_err(|_| Error::Timeout)?
                    .map_err(Error::Io)?;
                if read == 0 {
                    break;
                }
                decoder.push(&read_buf.split());
            }
            response = response_rx.recv() => {
                let Some(event) = response else {
                    break;
                };
                match event {
                    ResponseEvent::Head(stream_id, parts, length) => {
                        queue_response_head(
                            stream_id,
                            *parts,
                            length,
                            &mut streams,
                            &mut hpack_encoder,
                            config,
                            &peer,
                            alt_svc.as_ref(),
                            default_headers,
                            &out_tx,
                        ).await?;
                        flush_streams(&mut streams, config, &mut conn_send_window, &out_tx).await?;
                    }
                    ResponseEvent::End(stream_id) => {
                        if let Some(stream) = streams.get_mut(&stream_id) {
                            stream.response_end = true;
                        }
                        flush_streams(&mut streams, config, &mut conn_send_window, &out_tx).await?;
                    }
                    ResponseEvent::Reset(stream_id, code) => {
                        if streams.remove(&stream_id).is_some() {
                            count_reset(&mut reset_streams, config.max_reset_streams)?;
                            let _ = send(&out_tx, frame::encode_rst_stream(stream_id, code)).await;
                        }
                    }
                }
            }
            _ = data_notify.notified() => {
                flush_streams(&mut streams, config, &mut conn_send_window, &out_tx).await?;
            }
            Some(event) = body_events_rx.recv() => {
                match event {
                    BodyEvent::Consumed(stream_id, consumed) => {
                        if consumed == 0 {
                            continue;
                        }
                        let Some(update) = u32::try_from(consumed).ok() else {
                            continue;
                        };
                        let closed = {
                            let Some(stream) = streams.get_mut(&stream_id) else {
                                continue;
                            };
                            stream.recv_window = stream.recv_window.saturating_add(update as i64);
                            flush_body(stream)
                        };
                        let _ = send(&out_tx, frame::encode_window_update(stream_id, update)).await;
                        if closed {
                            streams.remove(&stream_id);
                            count_reset(&mut reset_streams, config.max_reset_streams)?;
                            let _ = send(&out_tx, frame::encode_rst_stream(stream_id, ERROR_CANCEL)).await;
                        }
                    }
                    BodyEvent::Cancel(stream_id) => {
                        if let Some(stream) = streams.get_mut(&stream_id) {
                            stream.body_cancelled = true;
                            stream.body_end = true;
                            stream.body_tx = None;
                            stream.body_pending.clear();
                            stream.body_pending_bytes = 0;
                        }
                    }
                }
            }
            _ = shutdown.changed() => {
                // The loop head sends GOAWAY and drains existing streams.
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
    if !goaway_sent {
        let _ = send(&out_tx, frame::encode_goaway(last_client_stream, 0, b"")).await;
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

/// Counts a reset in either direction and enforces the per-connection budget.
///
/// The same budget covers peer RST_STREAM frames, server timeouts, resets
/// produced by the application, and streams the server cancels itself. Without
/// this, a peer could make the server emit unbounded resets without ever
/// sending one itself.
fn count_reset(count: &mut u32, max: u32) -> Result<(), Error> {
    *count = count.saturating_add(1);
    if *count > max {
        return Err(Error::Protocol("too many reset streams".into()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_headers(
    stream_id: u32,
    end_stream: bool,
    block: Bytes,
    streams: &mut HashMap<u32, StreamState>,
    hpack: &mut HpackDecoder,
    config: &Http2Config,
    common: HttpCommon,
    initial_send_window: i64,
    connection: &Arc<ConnectionContext>,
    limits: &Arc<RequestLimits>,
    handler: BoxedHandler,
    response_tx: &ResponseSender,
    body_events: &mpsc::UnboundedSender<BodyEvent>,
    out_tx: &mpsc::Sender<Bytes>,
    goaway: bool,
    data_notify: &Arc<tokio::sync::Notify>,
    tasks: &mut JoinSet<()>,
    #[cfg(feature = "websocket")] websocket: Option<&Arc<WebSocketSupport>>,
    #[cfg(feature = "websocket")] websocket_shutdown: Arc<tokio::sync::Notify>,
) -> Result<(), Error> {
    if streams.contains_key(&stream_id) {
        // Trailer section.
        if block.len() > config.max_header_block {
            return Err(Error::Protocol("trailer block exceeds its limit".into()));
        }
        if !end_stream {
            let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_PROTOCOL)).await;
            return Ok(());
        }
        if let Err(error) = hpack.decode_trailers(&block) {
            if error.is_fatal() {
                return Err(Error::Protocol(format!("HPACK trailers: {error}")));
            }
            let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_PROTOCOL)).await;
            return Ok(());
        }
        let closed = if let Some(stream) = streams.get_mut(&stream_id) {
            stream.body_end = true;
            if let Some(declared) = stream.content_length
                && declared != stream.body_received
                && stream.body_error.is_none()
            {
                stream.body_error = Some(Error::BadRequest("Content-Length does not match the body".into()));
            }
            flush_body(stream)
        } else {
            false
        };
        if closed {
            streams.remove(&stream_id);
            let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_CANCEL)).await;
        }
        return Ok(());
    }

    if block.len() > config.max_header_block {
        return Err(Error::Protocol("header block exceeds its limit".into()));
    }
    let head = match hpack.decode_request(&block) {
        Ok(head) => head,
        Err(error) => {
            if error.is_fatal() {
                return Err(Error::Protocol(format!("HPACK: {error}")));
            }
            let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_PROTOCOL)).await;
            return Ok(());
        }
    };
    let head = RequestHead {
        method: head.method,
        authority: head.authority,
        path: head.path,
        protocol: head.protocol,
        headers: head.headers,
    };
    if goaway {
        let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_REFUSED_STREAM)).await;
        return Ok(());
    }
    #[cfg_attr(not(feature = "websocket"), allow(unused_variables))]
    let extended_websocket = head.method == Method::CONNECT && head.protocol.as_deref() == Some("websocket");
    #[cfg(feature = "websocket")]
    let extended_websocket = extended_websocket && websocket.is_some();
    #[cfg(not(feature = "websocket"))]
    #[allow(unused_variables)]
    let extended_websocket = false;
    if head.protocol.is_some() && !extended_websocket {
        // An unsupported extended CONNECT or a plain CONNECT.
        let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_PROTOCOL)).await;
        return Ok(());
    }
    if head.method == Method::CONNECT && !extended_websocket {
        let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_PROTOCOL)).await;
        return Ok(());
    }
    if extended_websocket
        && (head.headers.contains_key(crate::http_types::header::CONTENT_LENGTH)
            || head.headers.contains_key(crate::http_types::header::TRANSFER_ENCODING))
    {
        let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_PROTOCOL)).await;
        return Ok(());
    }
    if !end_stream
        && !extended_websocket
        && head.headers.get(EXPECT).is_some_and(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.trim().eq_ignore_ascii_case("100-continue"))
        })
    {
        let mut encoder = HpackEncoder::new();
        let block = encoder.encode(&[(b":status", b"100")]);
        for frame in frame::encode_header_block(stream_id, false, &block, 16 * 1024) {
            send(out_tx, frame.freeze()).await?;
        }
    }

    if streams.len() >= config.max_concurrent_streams as usize {
        let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_REFUSED_STREAM)).await;
        return Ok(());
    }

    let content_length = if extended_websocket {
        None
    } else {
        match content_length(&head.headers) {
            Ok(length) => length,
            Err(_) => {
                let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_PROTOCOL)).await;
                return Ok(());
            }
        }
    };
    let head_request = head.method == Method::HEAD;
    let (body_tx, body_rx) = if end_stream {
        (None, None)
    } else {
        let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(BODY_CHANNEL);
        (Some(tx), Some(rx))
    };
    let (data_tx, data_rx) = mpsc::channel::<Bytes>(RESPONSE_DATA_CHANNEL);
    let state = StreamState {
        content_length,
        body_received: 0,
        body_end: end_stream,
        body_tx,
        body_pending: VecDeque::new(),
        body_pending_bytes: 0,
        body_error: None,
        body_cancelled: false,
        reset: false,
        send_window: initial_send_window,
        recv_window: config.stream_window as i64,
        data_rx: Some(data_rx),
        pending_body: VecDeque::new(),
        pending_body_bytes: 0,
        response_end: false,
        end_sent: false,
        headers_sent: false,
        head_request,
        deadline: Instant::now() + common.request_timeout,
    };
    streams.insert(stream_id, state);

    if end_stream && content_length.is_some_and(|declared| declared != 0) {
        return fail_stream(stream_id, StatusCode::BAD_REQUEST, streams, response_tx).await;
    }
    if common.max_body_bytes != 0
        && let Some(declared) = content_length
        && declared > common.max_body_bytes as u64
    {
        return fail_stream(stream_id, StatusCode::PAYLOAD_TOO_LARGE, streams, response_tx).await;
    }
    let authority = head.authority.as_deref();
    if (authority.is_none() && head.headers.get(HOST).is_none())
        || head.headers.get_all(HOST).len() > 1
        || (head.method == Method::QUERY && !head.headers.contains_key(CONTENT_TYPE))
    {
        return fail_stream(stream_id, StatusCode::BAD_REQUEST, streams, response_tx).await;
    }
    if let Some(host) = head.headers.get(HOST) {
        let Ok(host) = host.to_str() else {
            return fail_stream(stream_id, StatusCode::BAD_REQUEST, streams, response_tx).await;
        };
        if host.is_empty() || crate::http_types::uri::validate_authority(host).is_err() {
            return fail_stream(stream_id, StatusCode::BAD_REQUEST, streams, response_tx).await;
        }
        if let Some(authority) = authority
            && !host.eq_ignore_ascii_case(authority)
        {
            return fail_stream(stream_id, StatusCode::BAD_REQUEST, streams, response_tx).await;
        }
    }

    let uri = match crate::http_types::uri::parse_path_and_query(&head.path, head.method == Method::OPTIONS) {
        Ok(uri) => uri,
        Err(_) => {
            let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_PROTOCOL)).await;
            streams.remove(&stream_id);
            return Ok(());
        }
    };
    let server = ServerContext {
        connection: connection.clone(),
        limits: limits.clone(),
        authority: authority.map(|value| Bytes::copy_from_slice(value.as_bytes())),
        route: None,
        params: small_collections::SmallVec::new(),
    };
    #[cfg_attr(not(feature = "websocket"), allow(unused_mut))]
    let mut parts = Parts {
        method: head.method,
        uri,
        version: Version::HTTP_2,
        headers: head.headers,
        extensions: Default::default(),
        server: Some(server),
    };
    #[cfg(feature = "websocket")]
    if extended_websocket {
        let support = websocket.expect("checked above");
        parts.extensions.insert(ExtendedWebSocket {
            config: support.config.connection,
        });
    }
    let body = match body_rx {
        Some(rx) => RequestBody::stream(H2BodyStream {
            stream_id,
            rx,
            events: body_events.clone(),
            finished: false,
        }),
        None => RequestBody::empty(),
    };
    let (request_body, upgrade_body) = if extended_websocket {
        (RequestBody::empty(), Some(body))
    } else {
        (body, None)
    };
    let request = Request::from_parts(parts, request_body);
    let response_tx = response_tx.clone();
    let limits = limits.clone();
    let max_response = common.max_response_body_bytes;
    let data_notify = data_notify.clone();
    #[cfg(feature = "websocket")]
    let websocket = websocket.cloned();
    #[cfg(feature = "websocket")]
    let shutdown = websocket_shutdown;
    tasks.spawn(async move {
        #[cfg_attr(not(feature = "websocket"), allow(unused_mut))]
        let mut response =
            match timeout(limits.request_timeout, AssertUnwindSafe(handler.call(request)).catch_unwind()).await {
                Ok(Ok(Ok(response))) | Ok(Ok(Err(response))) => response,
                Ok(Err(_)) => Response::from(StatusCode::INTERNAL_SERVER_ERROR),
                Err(_) => Response::from(StatusCode::REQUEST_TIMEOUT),
            };
        #[cfg(feature = "websocket")]
        if let Some(on_upgrade) = take_on_upgrade(&mut response) {
            if let (Some(support), Some(body)) = (websocket, upgrade_body)
                && on_upgrade.is_extended_connect()
            {
                let (mut parts, _) = response.into_parts();
                // The transport owns the upgrade response framing.
                parts.status = StatusCode::OK;
                for name in [
                    "sec-websocket-accept",
                    "sec-websocket-key",
                    "sec-websocket-extensions",
                    "content-length",
                    "transfer-encoding",
                ] {
                    parts.headers.remove(name);
                }
                if response_tx
                    .send(ResponseEvent::Head(stream_id, Box::new(parts), None))
                    .await
                    .is_ok()
                {
                    let io = H2Io::new(body, data_tx, data_notify);
                    serve_upgraded(on_upgrade, Box::new(io), None, &support, Some(shutdown)).await;
                    let _ = response_tx.send(ResponseEvent::End(stream_id)).await;
                }
                return;
            }
            response = Response::from(StatusCode::INTERNAL_SERVER_ERROR);
        }
        #[cfg(not(feature = "websocket"))]
        let _ = &upgrade_body;
        let response = match response.body().len() {
            Some(length) if max_response != 0 && length > max_response as u64 => {
                Response::from(StatusCode::INTERNAL_SERVER_ERROR)
            }
            _ => response,
        };
        let length = response.body().len();
        let (parts, mut body) = response.into_parts();
        if response_tx
            .send(ResponseEvent::Head(stream_id, Box::new(parts), length))
            .await
            .is_err()
        {
            return;
        }
        let mut total = 0usize;
        while let Some(chunk) = body.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(_) => {
                    let _ = response_tx.send(ResponseEvent::Reset(stream_id, ERROR_INTERNAL)).await;
                    return;
                }
            };
            if chunk.is_empty() {
                continue;
            }
            total = total.saturating_add(chunk.len());
            if max_response != 0 && total > max_response {
                let _ = response_tx.send(ResponseEvent::Reset(stream_id, ERROR_INTERNAL)).await;
                return;
            }
            // Split large handler chunks so a single queued item cannot pin
            // an unbounded amount of memory; `data_tx` has a small capacity.
            let mut offset = 0;
            while offset < chunk.len() {
                let end = (offset + RESPONSE_CHUNK).min(chunk.len());
                if data_tx.send(chunk.slice(offset..end)).await.is_err() {
                    return;
                }
                data_notify.notify_one();
                offset = end;
            }
        }
        // Close the data channel before announcing the end so the driver can
        // distinguish "no more data" from "handler still producing".
        drop(data_tx);
        let _ = response_tx.send(ResponseEvent::End(stream_id)).await;
    });
    Ok(())
}

async fn fail_stream(
    stream_id: u32,
    status: StatusCode,
    streams: &mut HashMap<u32, StreamState>,
    response_tx: &ResponseSender,
) -> Result<(), Error> {
    if let Some(stream) = streams.get_mut(&stream_id) {
        stream.reset = true;
        stream.body_end = true;
        stream.body_tx = None;
        stream.body_pending.clear();
        stream.body_pending_bytes = 0;
    }
    let _ = response_tx
        .send(ResponseEvent::Head(stream_id, Box::new(response_parts(status)), Some(0)))
        .await;
    Ok(())
}

fn flush_body(stream: &mut StreamState) -> bool {
    if let Some(error) = stream.body_error.as_ref() {
        let Some(tx) = &stream.body_tx else {
            return false;
        };
        match tx.try_send(Err(body_io_error(error))) {
            Ok(()) => {
                stream.body_error = None;
                stream.body_tx = None;
            }
            Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                stream.body_tx = None;
                return true;
            }
        }
        return false;
    }
    while let Some(front) = stream.body_pending.front() {
        let Some(tx) = &stream.body_tx else {
            return false;
        };
        match tx.try_send(Ok(front.clone())) {
            Ok(()) => {
                let len = front.len();
                stream.body_pending.pop_front();
                stream.body_pending_bytes = stream.body_pending_bytes.saturating_sub(len);
            }
            Err(mpsc::error::TrySendError::Full(_)) => break,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                stream.body_tx = None;
                return true;
            }
        }
    }
    if stream.body_end && stream.body_pending.is_empty() {
        stream.body_tx = None;
    }
    false
}

fn body_io_error(error: &Error) -> io::Error {
    match error {
        Error::BodyTooLarge {
            limit,
        } => io::Error::new(
            io::ErrorKind::InvalidData,
            BodyLimitError {
                limit: *limit,
            },
        ),
        Error::Timeout => io::Error::new(io::ErrorKind::TimedOut, "body read timeout"),
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

fn response_parts(status: StatusCode) -> ResponseParts {
    ResponseParts {
        status,
        version: Version::HTTP_2,
        headers: HeaderMap::new(),
        extensions: Default::default(),
    }
}

fn content_length(headers: &HeaderMap) -> Result<Option<u64>, Error> {
    if headers.get_all(CONTENT_LENGTH).len() > 1 {
        return Err(Error::BadRequest("duplicate Content-Length".into()));
    }
    let mut value = None;
    for header in headers.get_all(CONTENT_LENGTH).iter() {
        let text = header
            .to_str()
            .map_err(|_| Error::BadRequest("invalid Content-Length".into()))?;
        if text.contains(',') {
            return Err(Error::BadRequest("multiple Content-Length values".into()));
        }
        if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::BadRequest("invalid Content-Length".into()));
        }
        let parsed = text
            .parse::<u64>()
            .map_err(|_| Error::BadRequest("invalid Content-Length".into()))?;
        match value {
            None => value = Some(parsed),
            Some(existing) if existing == parsed => {}
            Some(_) => return Err(Error::BadRequest("conflicting Content-Length".into())),
        }
    }
    Ok(value)
}

#[allow(clippy::too_many_arguments)]
async fn queue_response_head(
    stream_id: u32,
    mut parts: ResponseParts,
    length: Option<u64>,
    streams: &mut HashMap<u32, StreamState>,
    encoder: &mut HpackEncoder,
    _config: &Http2Config,
    peer: &Settings,
    alt_svc: Option<&HeaderValue>,
    default_headers: &HeaderMap,
    out_tx: &mpsc::Sender<Bytes>,
) -> Result<(), Error> {
    let Some(stream) = streams.get_mut(&stream_id) else {
        return Ok(());
    };
    if stream.headers_sent || stream.end_sent {
        return Ok(());
    }
    if parts.status.is_informational() {
        parts.status = StatusCode::INTERNAL_SERVER_ERROR;
        parts.headers.clear();
    }
    let no_body = stream.head_request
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
    parts.headers.remove(CONTENT_LENGTH);
    if let Some(value) = alt_svc
        && !parts.headers.contains_key(crate::http_types::header::ALT_SVC)
    {
        let _ = parts
            .headers
            .try_insert(crate::http_types::header::ALT_SVC, value.clone());
    }
    if !parts.headers.contains_key(DATE) {
        let _ = parts.headers.try_insert(DATE, super::date::http_date_value());
    }
    if let Some(length) = length
        && (!no_body || stream.head_request)
    {
        let _ = parts.headers.try_insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&length.to_string()).expect("valid content length"),
        );
    }
    for (name, value) in default_headers {
        if is_connection_specific(name) {
            continue;
        }
        if !parts.headers.contains_key(name) {
            let _ = parts.headers.try_insert(name.clone(), value.clone());
        }
    }
    let mut fields: Vec<(&[u8], &[u8])> = Vec::with_capacity(parts.headers.iter().count() + 1);
    let status = parts.status.as_u16().to_string();
    fields.push((b":status", status.as_bytes()));
    for (name, value) in &parts.headers {
        fields.push((name.as_str().as_bytes(), value.as_bytes()));
    }
    let block = encoder.encode(&fields);
    let end_stream = no_body || stream.reset || length == Some(0);
    for frame in frame::encode_header_block(stream_id, end_stream, &block, peer.max_frame_size as usize) {
        send(out_tx, frame.freeze()).await?;
    }
    let reset;
    {
        let Some(stream) = streams.get_mut(&stream_id) else {
            return Ok(());
        };
        stream.headers_sent = true;
        reset = stream.reset;
        if end_stream {
            stream.end_sent = true;
        }
    }
    if reset {
        let _ = send(out_tx, frame::encode_rst_stream(stream_id, ERROR_CANCEL)).await;
        streams.remove(&stream_id);
        return Ok(());
    }
    if end_stream {
        streams.remove(&stream_id);
        return Ok(());
    }
    Ok(())
}

fn is_connection_specific(name: &crate::http_types::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection" | "proxy-connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "te"
    )
}

#[allow(clippy::while_let_loop)]
async fn flush_streams(
    streams: &mut HashMap<u32, StreamState>,
    config: &Http2Config,
    conn_send_window: &mut i64,
    out_tx: &mpsc::Sender<Bytes>,
) -> Result<(), Error> {
    let mut buffered_response_total: usize = streams.values().map(|stream| stream.pending_body_bytes).sum();
    let ids: SmallVec<u32, 16> = streams.keys().copied().collect();
    for id in ids {
        loop {
            let Some(stream) = streams.get_mut(&id) else {
                break;
            };
            if stream.end_sent || !stream.headers_sent {
                break;
            }

            // Pull queued handler output into `pending_body` only while under
            // the per-stream and connection-wide buffering bounds. Once these
            // are reached, the handler's bounded `data_tx` channel applies
            // backpressure and no more memory is retained.
            while stream.pending_body_bytes < config.max_buffered_response_bytes
                && buffered_response_total < config.max_buffered_response_total_bytes
            {
                let Some(rx) = stream.data_rx.as_mut() else {
                    break;
                };
                match rx.try_recv() {
                    Ok(chunk) => {
                        let len = chunk.len();
                        stream.pending_body_bytes = stream.pending_body_bytes.saturating_add(len);
                        stream.pending_body.push_back(chunk);
                        buffered_response_total = buffered_response_total.saturating_add(len);
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        stream.data_rx = None;
                        break;
                    }
                }
            }

            if let Some(front) = stream.pending_body.front() {
                let take = front
                    .len()
                    .min(stream.send_window.max(0) as usize)
                    .min((*conn_send_window).max(0) as usize)
                    .min(config.max_frame_size as usize)
                    .min(16 * 1024);
                if take == 0 {
                    break;
                }
                let bytes = frame::encode_data(id, false, &front[..take]);
                send(out_tx, bytes.freeze()).await?;
                stream.send_window -= take as i64;
                *conn_send_window -= take as i64;
                stream.pending_body_bytes = stream.pending_body_bytes.saturating_sub(take);
                buffered_response_total = buffered_response_total.saturating_sub(take);
                if take == front.len() {
                    stream.pending_body.pop_front();
                } else {
                    stream.pending_body[0] = front.slice(take..);
                }
                continue;
            }

            if stream.response_end && stream.data_rx.is_none() && stream.send_window > 0 && *conn_send_window > 0 {
                send(out_tx, frame::encode_data(id, true, b"")).await?;
                stream.end_sent = true;
            }
            break;
        }
        let done = streams.get(&id).is_some_and(|stream| stream.end_sent);
        if done {
            let cancelled = streams.get(&id).is_some_and(|stream| stream.body_cancelled);
            let pending = streams.get(&id).map(|stream| stream.pending_body_bytes).unwrap_or(0);
            buffered_response_total = buffered_response_total.saturating_sub(pending);
            streams.remove(&id);
            if cancelled {
                let _ = send(out_tx, frame::encode_rst_stream(id, 0)).await;
            }
        }
    }
    Ok(())
}

async fn send(tx: &mpsc::Sender<Bytes>, bytes: impl Into<Bytes>) -> Result<(), Error> {
    tx.send(bytes.into()).await.map_err(|_| Error::Shutdown)
}

fn server_settings(config: &Http2Config, enable_connect_protocol: bool) -> Vec<(u16, u32)> {
    let mut settings = vec![
        (0x01, 4096),
        (0x03, config.max_concurrent_streams),
        (0x04, config.stream_window),
        (0x05, config.max_frame_size),
        (0x06, config.max_header_list_size as u32),
    ];
    if enable_connect_protocol {
        // RFC 8441: SETTINGS_ENABLE_CONNECT_PROTOCOL = 1.
        settings.push((0x08, 1));
    }
    settings
}

/// Adapts an extended `CONNECT` stream to [`tokio::io::AsyncRead`] and
/// [`tokio::io::AsyncWrite`].
///
/// Inbound DATA is read from the request body stream; outbound bytes are copied
/// into the bounded response channel. Backpressure comes from reserving a
/// permit when the channel is full, never from unbounded buffering.
#[cfg(feature = "websocket")]
struct H2Io {
    inbound: RequestBody,
    read_buf: Bytes,
    out: Option<mpsc::Sender<Bytes>>,
    notify: Arc<tokio::sync::Notify>,
    pending: Option<Pin<Box<dyn Future<Output = Option<mpsc::Sender<Bytes>>> + Send>>>,
    pending_len: usize,
}

#[cfg(feature = "websocket")]
impl H2Io {
    fn new(inbound: RequestBody, out: mpsc::Sender<Bytes>, notify: Arc<tokio::sync::Notify>) -> Self {
        H2Io {
            inbound,
            read_buf: Bytes::new(),
            out: Some(out),
            notify,
            pending: None,
            pending_len: 0,
        }
    }

    fn poll_pending_write(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Some(pending) = self.pending.as_mut() else {
            return Poll::Ready(Ok(0));
        };
        match pending.as_mut().poll(cx) {
            Poll::Ready(Some(sender)) => {
                self.pending = None;
                self.out = Some(sender);
                Poll::Ready(Ok(self.pending_len))
            }
            Poll::Ready(None) => {
                self.pending = None;
                Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(feature = "websocket")]
impl AsyncRead for H2Io {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        loop {
            if !self.read_buf.is_empty() {
                let take = self.read_buf.len().min(buf.remaining());
                buf.put_slice(&self.read_buf[..take]);
                self.read_buf.advance(take);
                return Poll::Ready(Ok(()));
            }
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut self.inbound).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => self.read_buf = chunk,
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error)),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(feature = "websocket")]
impl AsyncWrite for H2Io {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if self.pending.is_some() {
            return self.poll_pending_write(cx);
        }
        let Some(out) = self.out.as_ref() else {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        };
        let bytes = Bytes::copy_from_slice(data);
        match out.try_send(bytes) {
            Ok(()) => {
                self.notify.notify_one();
                Poll::Ready(Ok(data.len()))
            }
            Err(mpsc::error::TrySendError::Full(bytes)) => {
                let sender = out.clone();
                let notify = self.notify.clone();
                self.pending = Some(Box::pin(async move {
                    match sender.reserve_owned().await {
                        Ok(permit) => {
                            let sender = permit.send(bytes);
                            notify.notify_one();
                            Some(sender)
                        }
                        Err(_) => None,
                    }
                }));
                self.pending_len = data.len();
                self.poll_pending_write(cx)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_some() {
            match self.poll_pending_write(cx) {
                Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
                Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                Poll::Pending => Poll::Pending,
            }
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_some() {
            match self.poll_pending_write(cx) {
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.out = None;
        self.notify.notify_one();
        Poll::Ready(Ok(()))
    }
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
    fn server_settings_include_the_limits() {
        let config = Http2Config {
            max_concurrent_streams: 7,
            stream_window: 1234,
            max_frame_size: 20_000,
            max_header_list_size: 4321,
            ..Default::default()
        };
        let settings = server_settings(&config, false);
        assert!(settings.contains(&(0x03, 7)));
        assert!(settings.contains(&(0x04, 1234)));
        assert!(settings.contains(&(0x05, 20_000)));
        assert!(settings.contains(&(0x06, 4321)));
    }
}
