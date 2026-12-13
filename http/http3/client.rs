//! In-tree HTTP/3 client protocol over QUIC.
//!
//! The client creates the control and QPACK streams, sends stateless QPACK
//! request headers, and reads each response on its own QUIC bidirectional
//! stream. A single QPACK decoder is shared by every response stream and is
//! fed by the peer's encoder stream. A small driver task owns the server's
//! unidirectional streams and enforces SETTINGS/GOAWAY/critical-stream rules.

use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use quic::{Connection, RecvStream, SendStream};
use small_collections::SmallVec;
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
    time::Instant,
};
use url::Url;

use super::{
    Http3Error,
    frame::{self, Frame, FrameType},
    qpack::{QpackDecoder, QpackError},
    qpack_failure, request,
    settings::Settings,
};
use crate::{
    Error,
    http_types::{HeaderMap, Method, StatusCode, Version},
    http3,
};

const BODY_CHANNEL_CAPACITY: usize = 4;
const READ_CHUNK: usize = 16 * 1024;
/// Maximum bytes reserved across concurrent HEADERS payload reads.
const MAX_HEADER_FRAME_BUDGET: usize = 4 * 1024 * 1024;

fn err(error: Http3Error) -> Error {
    Error::Http3(error)
}

fn closed(reason: impl Into<String>) -> Error {
    err(Http3Error::ConnectionClosed {
        code: 0,
        reason: crate::CloseReason::new(reason),
    })
}

/// Bounds the total bytes reserved for concurrently-read HEADERS payloads.
///
/// Permits are byte-sized; waiting for a permit applies backpressure to a
/// single response stream instead of closing the connection. Reserving is
/// cancellation-aware: dropping the response body releases any waiter.
struct HeaderBudget {
    permits: Arc<Semaphore>,
    max: usize,
}

#[derive(Debug)]
enum HeaderBudgetError {
    TooLarge,
    Cancelled,
    Closed,
}

impl HeaderBudget {
    fn new(max: usize) -> Self {
        HeaderBudget {
            permits: Arc::new(Semaphore::new(max)),
            max,
        }
    }

    async fn reserve(
        self: &Arc<Self>,
        bytes: usize,
        cancel: &mut oneshot::Receiver<()>,
    ) -> Result<HeaderPermit, HeaderBudgetError> {
        if bytes > self.max || bytes > u32::MAX as usize {
            return Err(HeaderBudgetError::TooLarge);
        }
        let acquire = self.permits.clone().acquire_many_owned(bytes as u32);
        tokio::select! {
            _ = cancel => Err(HeaderBudgetError::Cancelled),
            result = acquire => result.map(|permit| HeaderPermit { _permit: permit }).map_err(|_| HeaderBudgetError::Closed),
        }
    }
}

struct HeaderPermit {
    _permit: OwnedSemaphorePermit,
}

/// Connection-wide QPACK decoder state and its decoder-stream channel.
pub(crate) struct QpackShared {
    decoder: Mutex<QpackDecoder>,
    instructions: mpsc::Sender<Bytes>,
    connection: Connection,
}

impl QpackShared {
    fn new(decoder: QpackDecoder, instructions: mpsc::Sender<Bytes>, connection: Connection) -> Self {
        QpackShared {
            decoder: Mutex::new(decoder),
            instructions,
            connection,
        }
    }

    fn send_instructions(&self, instructions: BytesMut) {
        if instructions.is_empty() {
            return;
        }
        if self.instructions.try_send(instructions.freeze()).is_err() {
            close_with(
                &self.connection,
                http3::H3_INTERNAL_ERROR,
                "QPACK decoder instruction queue full",
            );
        }
    }

    fn decode_response(&self, stream_id: u64, block: &[u8]) -> Result<(StatusCode, HeaderMap), QpackError> {
        let mut decoder = self.decoder.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = decoder.decode_response_on(stream_id, block);
        let instructions = decoder.take_instructions();
        drop(decoder);
        self.send_instructions(instructions);
        result
    }

    fn decode_trailers(&self, stream_id: u64, block: &[u8]) -> Result<HeaderMap, QpackError> {
        let mut decoder = self.decoder.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = decoder.decode_trailers_on(stream_id, block);
        let instructions = decoder.take_instructions();
        drop(decoder);
        self.send_instructions(instructions);
        result
    }

    fn cancel_stream(&self, stream_id: u64) {
        let mut decoder = self.decoder.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        decoder.cancel_stream(stream_id);
        let instructions = decoder.take_instructions();
        drop(decoder);
        self.send_instructions(instructions);
    }
}

/// The streamed response body.
pub(crate) struct IncomingBody {
    rx: mpsc::Receiver<Result<Bytes, Error>>,
    cancel: Option<oneshot::Sender<()>>,
}

impl IncomingBody {
    fn new(rx: mpsc::Receiver<Result<Bytes, Error>>, cancel: oneshot::Sender<()>) -> Self {
        IncomingBody {
            rx,
            cancel: Some(cancel),
        }
    }
}

impl Stream for IncomingBody {
    type Item = Result<Bytes, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl Drop for IncomingBody {
    fn drop(&mut self) {
        // Dropping the sender cancels the response task, which sends
        // STOP_SENDING for the request stream.
        self.cancel.take();
    }
}

/// A response whose body is still being received.
pub(crate) struct Response {
    pub(crate) parts: crate::http_types::response::Parts,
    pub(crate) body: IncomingBody,
}

/// An extended `CONNECT` exchange whose request stream is still open.
///
/// Unlike [`Response`], the caller owns both halves: the `SendStream` can keep
/// carrying DATA (WebSocket frames) after the response headers arrive.
pub(crate) struct OpenedExchange {
    pub(crate) parts: crate::http_types::response::Parts,
    pub(crate) body: IncomingBody,
    pub(crate) send: SendStream,
}

/// An in-tree HTTP/3 client connection.
pub(crate) struct Client {
    connection: Connection,
    driver: JoinHandle<()>,
    qpack_writer: JoinHandle<()>,
    qpack: Arc<QpackShared>,
    header_budget: Arc<HeaderBudget>,
    closed: Arc<AtomicBool>,
    goaway: Arc<AtomicU64>,
    peer_max_field_section_size: Arc<AtomicU64>,
    local_max_field_section_size: usize,
    connect_protocol: watch::Receiver<Option<bool>>,
    _control: SendStream,
    _qpack_encoder: SendStream,
}

impl Client {
    /// Creates the HTTP/3 streams and starts the connection driver.
    pub(crate) async fn connect(
        connection: Connection,
        max_field_section_size: usize,
        qpack_max_table_capacity: usize,
    ) -> Result<Self, Error> {
        let closed = Arc::new(AtomicBool::new(false));
        let goaway = Arc::new(AtomicU64::new(u64::MAX));
        let peer_max = Arc::new(AtomicU64::new(u64::MAX));

        let mut control = open_typed_uni(&connection, 0x00).await?;
        let qpack_encoder = open_typed_uni(&connection, 0x02).await?;
        let qpack_decoder = open_typed_uni(&connection, 0x03).await?;
        let mut settings_frame = BytesMut::new();
        let mut settings_payload = BytesMut::new();
        for (id, value) in
            Settings::local_pairs_with_qpack(max_field_section_size as u64, qpack_max_table_capacity as u64)
        {
            frame::encode_varint(id, &mut settings_payload);
            frame::encode_varint(value, &mut settings_payload);
        }
        frame::encode_frame(FrameType::Settings, &settings_payload, &mut settings_frame);
        write_all(&mut control, &settings_frame).await?;

        let (connect_tx, connect_protocol) = watch::channel(None);
        let (instructions_tx, instructions_rx) = mpsc::channel::<Bytes>(64);
        let qpack = Arc::new(QpackShared::new(
            QpackDecoder::with_table_capacity(max_field_section_size, 128, qpack_max_table_capacity),
            instructions_tx,
            connection.clone(),
        ));
        let header_budget = Arc::new(HeaderBudget::new(MAX_HEADER_FRAME_BUDGET));
        let qpack_writer = tokio::spawn(qpack_decoder_writer(
            qpack_decoder,
            instructions_rx,
            connection.clone(),
            closed.clone(),
        ));

        let driver_connection = connection.clone();
        let driver_closed = closed.clone();
        let driver_goaway = goaway.clone();
        let driver_peer = peer_max.clone();
        let driver_qpack = qpack.clone();
        let driver = tokio::spawn(async move {
            if driver(
                driver_connection.clone(),
                driver_closed.clone(),
                driver_goaway,
                driver_peer,
                driver_qpack,
                connect_tx,
            )
            .await
            .is_err()
            {
                driver_closed.store(true, Ordering::Release);
                close_with(&driver_connection, http3::H3_INTERNAL_ERROR, "HTTP/3 driver stopped");
            }
        });

        Ok(Client {
            connection,
            driver,
            qpack_writer,
            qpack,
            header_budget,
            closed,
            goaway,
            peer_max_field_section_size: peer_max,
            local_max_field_section_size: max_field_section_size,
            connect_protocol,
            _control: control,
            _qpack_encoder: qpack_encoder,
        })
    }

    /// Aborts the driver and closes the connection.
    pub(crate) fn close(&self, code: u64, reason: &str) {
        self.closed.store(true, Ordering::Release);
        self.connection.close(code, reason.as_bytes());
        self.driver.abort();
        self.qpack_writer.abort();
    }

    /// Returns whether the peer sent a GOAWAY, meaning this connection must
    /// not be used for new requests.
    pub(crate) fn is_going_away(&self) -> bool {
        self.goaway.load(Ordering::Acquire) != u64::MAX
    }

    /// Waits for the peer's SETTINGS and returns
    /// `SETTINGS_ENABLE_CONNECT_PROTOCOL`.
    pub(crate) async fn wait_connect_protocol(&self, deadline: Option<Instant>) -> Result<bool, Error> {
        let mut settings = self.connect_protocol.clone();
        let wait = async {
            loop {
                if let Some(value) = *settings.borrow_and_update() {
                    return Ok(value);
                }
                if settings.changed().await.is_err() {
                    return Err(closed("HTTP/3 connection closed before SETTINGS"));
                }
            }
        };
        match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, wait)
                .await
                .map_err(|_| Error::Timeout {
                    phase: crate::error::TimeoutPhase::Headers,
                })?,
            None => wait.await,
        }
    }

    /// Sends one request and waits for the final response headers.
    pub(crate) async fn send_request(
        &self,
        url: &Url,
        method: Method,
        headers: HeaderMap,
        body: crate::RequestBody,
        body_done: Arc<Notify>,
        verbatim: bool,
    ) -> Result<Response, Error> {
        if self.closed.load(Ordering::Acquire) || self.connection.close_reason().is_some() {
            return Err(closed("HTTP/3 connection is closed"));
        }
        if self.goaway.load(Ordering::Acquire) != u64::MAX {
            return Err(err(Http3Error::GoAway));
        }
        let (mut send, recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|error| closed(format!("open request stream: {error}")))?;

        let authority = authority(url);
        let path = path_and_query(url);
        let prepared = if verbatim {
            headers
        } else {
            request::prepare_headers(headers, body.len())?
        };
        let mut fields: SmallVec<(&[u8], &[u8]), 12> = SmallVec::new();
        fields.push((b":method", method.as_str().as_bytes()));
        fields.push((b":scheme", b"https"));
        fields.push((b":authority", authority.as_bytes()));
        fields.push((b":path", path.as_bytes()));
        for (name, value) in &prepared {
            if name.as_str().starts_with(':') {
                continue;
            }
            fields.push((name.as_str().as_bytes(), value.as_bytes()));
        }
        // SETTINGS_MAX_FIELD_SECTION_SIZE is defined over the decoded field
        // list (`name + value + 32` per field), not the compressed block.
        let decoded_size = fields.iter().fold(0usize, |size, (name, value)| {
            size.saturating_add(name.len())
                .saturating_add(value.len())
                .saturating_add(32)
        });
        let peer_limit = self.peer_max_field_section_size.load(Ordering::Acquire);
        if decoded_size as u64 > peer_limit {
            let _ = send.reset(http3::H3_REQUEST_CANCELLED);
            return Err(err(Http3Error::HeaderTooLarge {
                size: decoded_size,
                max: usize::try_from(peer_limit).unwrap_or(usize::MAX),
            }));
        }
        let block = super::qpack::QpackEncoder::new().encode(&fields);
        drop(fields);
        let mut out = BytesMut::with_capacity(block.len() + 32);
        frame::encode_frame(FrameType::Headers, &block, &mut out);
        write_all(&mut send, &out).await?;

        let declared = body.len();
        let mut sent = 0u64;
        let mut body = body;
        let mut stopped = false;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(Error::Io)?;
            if chunk.is_empty() {
                continue;
            }
            sent = sent.saturating_add(chunk.len() as u64);
            if let Some(declared) = declared
                && sent > declared
            {
                return Err(err(Http3Error::InvalidResponse(
                    "request body exceeds its declared Content-Length".into(),
                )));
            }
            let mut data_header = BytesMut::new();
            frame::encode_data_header(chunk.len() as u64, &mut data_header);
            if let Err(error) = send.write_all(&data_header).await {
                if is_stopped(&error) {
                    stopped = true;
                } else {
                    return Err(closed(format!("HTTP/3 write: {error}")));
                }
            }
            if !stopped && let Err(error) = send.write_bytes(chunk).await {
                if is_stopped(&error) {
                    stopped = true;
                } else {
                    return Err(closed(format!("HTTP/3 write: {error}")));
                }
            }
            if stopped {
                break;
            }
        }
        if !stopped {
            if let Some(declared) = declared
                && sent != declared
            {
                return Err(err(Http3Error::InvalidResponse(
                    "request body is shorter than its declared Content-Length".into(),
                )));
            }
            send.finish().map_err(|_| closed("request stream closed"))?;
        }
        body_done.notify_one();

        let (head_rx, body) = self.spawn_response(recv, method);
        let parts = head_rx.await.map_err(|_| closed("HTTP/3 response task stopped"))??;
        Ok(Response {
            parts,
            body,
        })
    }

    /// Starts an extended `CONNECT` exchange and leaves the request stream
    /// open for application data.
    ///
    /// The caller must have checked the peer's
    /// `SETTINGS_ENABLE_CONNECT_PROTOCOL` first.
    pub(crate) async fn open_extended_connect(&self, url: &Url, headers: HeaderMap) -> Result<OpenedExchange, Error> {
        if self.closed.load(Ordering::Acquire) || self.connection.close_reason().is_some() {
            return Err(closed("HTTP/3 connection is closed"));
        }
        if self.goaway.load(Ordering::Acquire) != u64::MAX {
            return Err(err(Http3Error::GoAway));
        }
        let (send, recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|error| closed(format!("open request stream: {error}")))?;
        // Reset the request stream on every early return: a half-open stream
        // would otherwise stay in the peer's state until the connection closes.
        let mut send = OpenSend::new(send);

        let authority = authority(url);
        let path = path_and_query(url);
        let prepared = request::prepare_headers(headers, None)?;
        let mut fields: SmallVec<(&[u8], &[u8]), 12> = SmallVec::new();
        fields.push((b":method", Method::CONNECT.as_str().as_bytes()));
        fields.push((b":protocol", b"websocket"));
        fields.push((b":scheme", b"https"));
        fields.push((b":authority", authority.as_bytes()));
        fields.push((b":path", path.as_bytes()));
        for (name, value) in &prepared {
            if name.as_str().starts_with(':') {
                continue;
            }
            fields.push((name.as_str().as_bytes(), value.as_bytes()));
        }
        let decoded_size = fields.iter().fold(0usize, |size, (name, value)| {
            size.saturating_add(name.len())
                .saturating_add(value.len())
                .saturating_add(32)
        });
        let peer_limit = self.peer_max_field_section_size.load(Ordering::Acquire);
        if decoded_size as u64 > peer_limit {
            return Err(err(Http3Error::HeaderTooLarge {
                size: decoded_size,
                max: usize::try_from(peer_limit).unwrap_or(usize::MAX),
            }));
        }
        let block = super::qpack::QpackEncoder::new().encode(&fields);
        drop(fields);
        let mut out = BytesMut::with_capacity(block.len() + 32);
        frame::encode_frame(FrameType::Headers, &block, &mut out);
        write_all(send.as_mut(), &out).await?;

        let (head_rx, body) = self.spawn_response(recv, Method::CONNECT);
        let parts = match head_rx.await {
            Ok(Ok(parts)) => parts,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(closed("HTTP/3 response task stopped")),
        };
        Ok(OpenedExchange {
            parts,
            body,
            send: send.keep(),
        })
    }

    fn spawn_response(
        &self,
        recv: RecvStream,
        method: Method,
    ) -> (
        oneshot::Receiver<Result<crate::http_types::response::Parts, Error>>,
        IncomingBody,
    ) {
        let (head_tx, head_rx) = oneshot::channel();
        let (body_tx, body_rx) = mpsc::channel(BODY_CHANNEL_CAPACITY);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let max_field = self.local_max_field_section_size;
        let connection = self.connection.clone();
        let qpack = self.qpack.clone();
        let header_budget = self.header_budget.clone();
        let stream_id = u64::from(recv.id());
        tokio::spawn(async move {
            response_task(
                recv,
                connection,
                qpack,
                header_budget,
                stream_id,
                head_tx,
                body_tx,
                cancel_rx,
                method,
                max_field,
            )
            .await;
        });
        (head_rx, IncomingBody::new(body_rx, cancel_tx))
    }
}

/// Resets an extended `CONNECT` request stream unless it was handed over.
struct OpenSend {
    send: Option<SendStream>,
}

impl OpenSend {
    fn new(send: SendStream) -> Self {
        OpenSend {
            send: Some(send),
        }
    }

    fn as_mut(&mut self) -> &mut SendStream {
        self.send.as_mut().expect("request stream is present until keep")
    }

    fn keep(mut self) -> SendStream {
        self.send.take().expect("request stream is present until keep")
    }
}

impl Drop for OpenSend {
    fn drop(&mut self) {
        if let Some(mut send) = self.send.take() {
            let _ = send.reset(http3::H3_REQUEST_CANCELLED);
        }
    }
}

fn is_stopped(error: &quic::WriteError) -> bool {
    matches!(error, quic::WriteError::Stopped(_) | quic::WriteError::ClosedStream)
}

async fn write_all(send: &mut SendStream, data: &[u8]) -> Result<(), Error> {
    send.write_all(data)
        .await
        .map_err(|error| closed(format!("HTTP/3 write: {error}")))
}

fn authority(url: &Url) -> String {
    crate::connector::authority_of(url)
}

fn path_and_query(url: &Url) -> String {
    let mut path = url.path().to_owned();
    if let Some(query) = url.query() {
        path.push('?');
        path.push_str(query);
    }
    path
}

/// Opens one unidirectional stream with its HTTP/3 stream type.
async fn open_typed_uni(connection: &Connection, stream_type: u64) -> Result<SendStream, Error> {
    let mut send = connection
        .open_uni()
        .await
        .map_err(|error| closed(format!("open unidirectional stream: {error}")))?;
    let mut out = BytesMut::new();
    frame::encode_varint(stream_type, &mut out);
    write_all(&mut send, &out).await?;
    Ok(send)
}

async fn driver(
    connection: Connection,
    closed_flag: Arc<AtomicBool>,
    goaway: Arc<AtomicU64>,
    peer_max: Arc<AtomicU64>,
    qpack: Arc<QpackShared>,
    settings: watch::Sender<Option<bool>>,
) -> Result<(), Error> {
    let mut control_seen = false;
    let mut encoder_seen = false;
    let mut decoder_seen = false;
    let mut unknown_uni = 0u32;
    loop {
        tokio::select! {
            uni = connection.accept_uni() => {
                let Ok(mut recv) = uni else {
                    break;
                };
                let Some(stream_type) = frame::read_varint(&mut recv).await.map_err(|_| closed("bad stream type"))? else {
                    continue;
                };
                match stream_type {
                    0x00 => {
                        if control_seen {
                            close_with(&connection, http3::H3_STREAM_CREATION_ERROR, "duplicate control stream");
                            break;
                        }
                        control_seen = true;
                        // The control stream stays open for the connection's
                        // lifetime, so it must not block `accept_uni`.
                        let task_connection = connection.clone();
                        let task_closed = closed_flag.clone();
                        let task_goaway = goaway.clone();
                        let task_peer_max = peer_max.clone();
                        let task_settings = settings.clone();
                        tokio::spawn(async move {
                            if let Err((code, reason)) =
                                control_stream(recv, task_goaway, task_peer_max, task_settings).await
                            {
                                task_closed.store(true, Ordering::Release);
                                close_with(&task_connection, code, &reason);
                            }
                        });
                    }
                    0x02 => {
                        if encoder_seen {
                            close_with(&connection, http3::H3_STREAM_CREATION_ERROR, "duplicate QPACK encoder stream");
                            break;
                        }
                        encoder_seen = true;
                        let task_connection = connection.clone();
                        let task_closed = closed_flag.clone();
                        let task_qpack = qpack.clone();
                        tokio::spawn(async move {
                            if let Err((code, reason)) =
                                qpack_encoder_stream(recv, task_qpack).await
                            {
                                task_closed.store(true, Ordering::Release);
                                close_with(&task_connection, code, &reason);
                            }
                        });
                    }
                    0x03 => {
                        if decoder_seen {
                            close_with(&connection, http3::H3_STREAM_CREATION_ERROR, "duplicate QPACK decoder stream");
                            break;
                        }
                        decoder_seen = true;
                        let task_connection = connection.clone();
                        let task_closed = closed_flag.clone();
                        tokio::spawn(async move {
                            if let Err((code, reason)) =
                                drain_stream(recv, 64 * 1024, http3::QPACK_DECODER_STREAM_ERROR).await
                            {
                                task_closed.store(true, Ordering::Release);
                                close_with(&task_connection, code, &reason);
                            }
                        });
                    }
                    0x01 => {
                        // Server push was never enabled: we never sent a
                        // MAX_PUSH_ID frame.
                        close_with(&connection, http3::H3_ID_ERROR, "unexpected push stream");
                        break;
                    }
                    _ => {
                        // RFC 9114 §6.2: unknown stream types MUST NOT be a
                        // connection error. Drain and discard them, or abort
                        // just that stream once it becomes excessive.
                        unknown_uni = unknown_uni.saturating_add(1);
                        if unknown_uni > 1024 {
                            close_with(
                                &connection,
                                http3::H3_EXCESSIVE_LOAD,
                                "too many unknown unidirectional streams",
                            );
                            break;
                        }
                        tokio::spawn(drain_unknown(recv));
                    }
                }
            }
            bi = connection.accept_bi() => {
                if bi.is_ok() {
                    close_with(&connection, http3::H3_STREAM_CREATION_ERROR, "server opened a bidirectional stream");
                    break;
                }
                break;
            }
        }
    }
    closed_flag.store(true, Ordering::Release);
    Ok(())
}

/// Writes decoder instructions (Section Acknowledgement, Stream Cancellation,
/// Insert Count Increment) on the peer-facing QPACK decoder stream.
async fn qpack_decoder_writer(
    mut send: SendStream,
    mut rx: mpsc::Receiver<Bytes>,
    connection: Connection,
    closed: Arc<AtomicBool>,
) {
    while let Some(instructions) = rx.recv().await {
        if send.write_all(&instructions).await.is_err() {
            break;
        }
    }
    closed.store(true, Ordering::Release);
    close_with(&connection, http3::H3_NO_ERROR, "QPACK decoder stream stopped");
}

/// Reads the peer's QPACK encoder stream and applies its instructions to the
/// shared dynamic table.
async fn qpack_encoder_stream(mut recv: RecvStream, qpack: Arc<QpackShared>) -> ControlResult<()> {
    loop {
        let chunk = recv
            .read_chunk(READ_CHUNK, true)
            .await
            .map_err(|error| (http3::H3_CLOSED_CRITICAL_STREAM, format!("QPACK encoder stream: {error}")))?;
        let Some(chunk) = chunk else {
            return Err((http3::H3_CLOSED_CRITICAL_STREAM, "QPACK encoder stream closed".into()));
        };
        if chunk.bytes.is_empty() {
            continue;
        }
        let instructions = {
            let mut decoder = qpack.decoder.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            decoder
                .feed_encoder_stream(&chunk.bytes)
                .map_err(|error| (http3::QPACK_ENCODER_STREAM_ERROR, error.to_string()))?;
            decoder.take_instructions()
        };
        qpack.send_instructions(instructions);
    }
}

/// Errors on the control stream carry the HTTP/3 error code to send.
type ControlResult<T> = Result<T, (u64, String)>;

async fn control_stream(
    mut recv: RecvStream,
    goaway: Arc<AtomicU64>,
    peer_max: Arc<AtomicU64>,
    connect_watch: watch::Sender<Option<bool>>,
) -> ControlResult<()> {
    const CONTROL_MAX_FRAME: usize = 64 * 1024;
    let mut first = true;
    let mut unknown_frames = 0u32;
    let mut known_frames = 0u32;
    loop {
        let Some((frame_type, length)) = frame::read_frame_header(&mut recv, CONTROL_MAX_FRAME)
            .await
            .map_err(|error| (http3::H3_FRAME_ERROR, format!("control stream: {error}")))?
        else {
            return Err((http3::H3_CLOSED_CRITICAL_STREAM, "control stream closed".into()));
        };
        if matches!(frame_type, FrameType::Settings) && length > 16 * 1024 {
            return Err((http3::H3_SETTINGS_ERROR, "SETTINGS frame is too large".into()));
        }
        if matches!(frame_type, FrameType::Reserved(_)) {
            return Err((http3::H3_FRAME_UNEXPECTED, "reserved HTTP/2 frame type".into()));
        }
        if matches!(frame_type, FrameType::Data) {
            return Err((http3::H3_FRAME_UNEXPECTED, "DATA on the control stream".into()));
        }
        if matches!(frame_type, FrameType::Unknown(_)) {
            if first {
                return Err((http3::H3_MISSING_SETTINGS, "first control frame is not SETTINGS".into()));
            }
            frame::skip_payload(&mut recv, length)
                .await
                .map_err(|error| (http3::H3_FRAME_ERROR, format!("control stream: {error}")))?;
            unknown_frames = unknown_frames.saturating_add(1);
            if unknown_frames > 1024 {
                return Err((http3::H3_EXCESSIVE_LOAD, "too many unknown control frames".into()));
            }
            continue;
        }
        let payload = frame::read_payload(&mut recv, length, CONTROL_MAX_FRAME)
            .await
            .map_err(|error| (http3::H3_FRAME_ERROR, format!("control stream: {error}")))?;
        let frame = frame::parse_frame(frame_type, payload)
            .map_err(|error| (http3::H3_FRAME_ERROR, format!("control stream: {error}")))?;
        if first && !matches!(frame, Frame::Settings(_)) {
            return Err((http3::H3_MISSING_SETTINGS, "first control frame is not SETTINGS".into()));
        }
        match frame {
            Frame::Settings(settings) => {
                if !first {
                    return Err((http3::H3_FRAME_UNEXPECTED, "duplicate SETTINGS on control stream".into()));
                }
                first = false;
                let mut parsed = Settings::default();
                parsed
                    .apply(&settings)
                    .map_err(|reason| (http3::H3_SETTINGS_ERROR, format!("invalid SETTINGS: {reason}")))?;
                peer_max.store(parsed.max_field_section_size, Ordering::Release);
                connect_watch.send_replace(Some(parsed.enable_connect_protocol));
            }
            Frame::GoAway(id) => {
                known_frames = known_frames.saturating_add(1);
                if known_frames > 10_000 {
                    return Err((http3::H3_EXCESSIVE_LOAD, "too many control frames".into()));
                }
                // Server-to-client GOAWAY carries a client-initiated
                // bidirectional stream ID.
                if id & 0b11 != 0 {
                    return Err((http3::H3_ID_ERROR, "GOAWAY carries an invalid stream ID".into()));
                }
                let previous = goaway.load(Ordering::Acquire);
                if previous != u64::MAX && id > previous {
                    return Err((http3::H3_ID_ERROR, "GOAWAY ID increased".into()));
                }
                goaway.store(id, Ordering::Release);
            }
            Frame::MaxPushId(_) => {
                return Err((http3::H3_FRAME_UNEXPECTED, "server sent MAX_PUSH_ID".into()));
            }
            Frame::CancelPush(_) => {
                // We never sent a MAX_PUSH_ID, so no push ID is allowed.
                return Err((http3::H3_ID_ERROR, "CANCEL_PUSH for an unknown push ID".into()));
            }
            Frame::PushPromise {
                ..
            } => {
                return Err((http3::H3_FRAME_UNEXPECTED, "PUSH_PROMISE on control stream".into()));
            }
            Frame::Headers(_)
            | Frame::Data {
                ..
            } => {
                return Err((http3::H3_FRAME_UNEXPECTED, "request frame on control stream".into()));
            }
            Frame::Unknown {
                ..
            } => {}
        }
    }
}

async fn drain_stream(mut recv: RecvStream, limit: usize, code: u64) -> ControlResult<()> {
    let mut total = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        let n = recv
            .read(&mut buf)
            .await
            .map_err(|error| (http3::H3_CLOSED_CRITICAL_STREAM, format!("critical stream read: {error}")))?;
        match n {
            None | Some(0) => {
                return Err((http3::H3_CLOSED_CRITICAL_STREAM, "critical stream closed".into()));
            }
            Some(n) => {
                total += n;
                if total > limit {
                    return Err((code, "critical stream exceeded its limit".into()));
                }
            }
        }
    }
}

/// Drains an unknown unidirectional stream without closing the connection.
async fn drain_unknown(mut recv: RecvStream) {
    let mut total = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        match recv.read(&mut buf).await {
            Ok(None) | Ok(Some(0)) | Err(_) => return,
            Ok(Some(n)) => {
                total += n;
                if total > 1024 * 1024 {
                    let _ = recv.stop(http3::H3_STREAM_CREATION_ERROR);
                    return;
                }
            }
        }
    }
}

fn close_with(connection: &Connection, code: u64, reason: &str) {
    connection.close(code, reason.as_bytes());
}

fn h3_code(code: u64) -> u64 {
    code
}

/// Classifies a QPACK failure.
///
async fn read_payload_cancel(
    recv: &mut RecvStream,
    length: u64,
    max_frame: usize,
    cancel: &mut oneshot::Receiver<()>,
) -> Result<Option<Bytes>, frame::FrameError> {
    tokio::select! {
        _ = cancel => Ok(None),
        result = frame::read_payload(recv, length, max_frame) => result.map(Some),
    }
}

async fn skip_payload_cancel(
    recv: &mut RecvStream,
    length: u64,
    cancel: &mut oneshot::Receiver<()>,
) -> Result<Option<()>, frame::FrameError> {
    tokio::select! {
        _ = cancel => Ok(None),
        result = frame::skip_payload(recv, length) => result.map(Some),
    }
}

async fn response_task(
    mut recv: RecvStream,
    connection: Connection,
    qpack: Arc<QpackShared>,
    header_budget: Arc<HeaderBudget>,
    stream_id: u64,
    head_tx: oneshot::Sender<Result<crate::http_types::response::Parts, Error>>,
    body_tx: mpsc::Sender<Result<Bytes, Error>>,
    mut cancel: oneshot::Receiver<()>,
    method: Method,
    max_field_section_size: usize,
) {
    let max_frame = max_field_section_size.saturating_mul(4).max(64 * 1024);
    let mut head_sent = false;
    let mut declared: Option<u64> = None;
    let mut received: u64 = 0;
    let mut no_body = false;
    let mut trailers = false;
    let mut informational = 0usize;
    let mut cheap_frames = 0u32;
    let mut head_tx = Some(head_tx);

    macro_rules! deliver {
        ($error:expr) => {{
            let error = $error;
            if !head_sent {
                if let Some(tx) = head_tx.take() {
                    let _ = tx.send(Err(error));
                }
            } else {
                let _ = body_tx.send(Err(error)).await;
            }
        }};
    }
    macro_rules! stream_fail {
        ($error:expr, $code:expr) => {{
            deliver!($error);
            let _ = recv.stop(h3_code($code));
            return;
        }};
    }
    macro_rules! connection_fail {
        ($error:expr, $code:expr) => {{
            let error = $error;
            let reason = error.to_string();
            deliver!(error);
            close_with(&connection, $code, &reason);
            return;
        }};
    }

    loop {
        let header = tokio::select! {
            _ = &mut cancel => {
                qpack.cancel_stream(stream_id);
                let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
                return;
            }
            result = frame::read_frame_header(&mut recv, max_frame) => result,
        };
        let Some((frame_type, length)) = (match header {
            Ok(value) => value,
            Err(frame::FrameError::Reset(code)) => {
                deliver!(err(Http3Error::StreamReset {
                    code
                }));
                return;
            }
            Err(error) => connection_fail!(
                err(Http3Error::InvalidResponse(format!("frame: {error}"))),
                http3::H3_FRAME_ERROR
            ),
        }) else {
            break;
        };
        match frame_type {
            FrameType::Reserved(_) => {
                connection_fail!(
                    err(Http3Error::InvalidResponse("reserved HTTP/2 frame type".into())),
                    http3::H3_FRAME_UNEXPECTED
                );
            }
            FrameType::Headers => {
                let header_permit = match header_budget
                    .reserve(usize::try_from(length).unwrap_or(usize::MAX), &mut cancel)
                    .await
                {
                    Ok(permit) => permit,
                    Err(HeaderBudgetError::Cancelled) => {
                        qpack.cancel_stream(stream_id);
                        let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
                        return;
                    }
                    Err(HeaderBudgetError::TooLarge) => {
                        stream_fail!(
                            err(Http3Error::InvalidResponse("header frame exceeds the budget".into())),
                            http3::H3_EXCESSIVE_LOAD
                        );
                    }
                    Err(HeaderBudgetError::Closed) => {
                        connection_fail!(
                            err(Http3Error::InvalidResponse("header budget closed".into())),
                            http3::H3_INTERNAL_ERROR
                        );
                    }
                };
                let payload = match read_payload_cancel(&mut recv, length, max_frame, &mut cancel).await {
                    Ok(Some(payload)) => payload,
                    Ok(None) => {
                        qpack.cancel_stream(stream_id);
                        let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
                        return;
                    }
                    Err(frame::FrameError::Reset(code)) => {
                        deliver!(err(Http3Error::StreamReset {
                            code
                        }));
                        return;
                    }
                    Err(error) => connection_fail!(
                        err(Http3Error::InvalidResponse(format!("headers: {error}"))),
                        http3::H3_FRAME_ERROR
                    ),
                };
                drop(header_permit);
                if !head_sent {
                    let (status, headers) = match qpack.decode_response(stream_id, &payload) {
                        Ok(value) => value,
                        Err(error) => {
                            let (fatal, code) = qpack_failure(&error);
                            let error = err(Http3Error::InvalidResponse(format!("QPACK: {error}")));
                            if fatal {
                                connection_fail!(error, code);
                            } else {
                                stream_fail!(error, code);
                            }
                        }
                    };
                    if status == StatusCode::SWITCHING_PROTOCOLS {
                        stream_fail!(
                            err(Http3Error::InvalidResponse("101 over HTTP/3".into())),
                            http3::H3_MESSAGE_ERROR
                        );
                    }
                    if status.is_informational() {
                        informational += 1;
                        if informational > 16 {
                            stream_fail!(
                                err(Http3Error::InvalidResponse("too many informational responses".into())),
                                http3::H3_MESSAGE_ERROR
                            );
                        }
                        continue;
                    }
                    match parse_content_length(&headers) {
                        Ok(value) => declared = value,
                        Err(error) => {
                            stream_fail!(error, http3::H3_MESSAGE_ERROR);
                        }
                    }
                    no_body = method == Method::HEAD
                        || status == StatusCode::NO_CONTENT
                        || status == StatusCode::NOT_MODIFIED;
                    let parts = crate::http_types::response::Parts {
                        status,
                        version: Version::HTTP_3,
                        headers,
                        extensions: crate::http_types::Extensions::new(),
                    };
                    if let Some(tx) = head_tx.take()
                        && tx.send(Ok(parts)).is_err()
                    {
                        qpack.cancel_stream(stream_id);
                        let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
                        return;
                    }
                    head_sent = true;
                } else {
                    if trailers {
                        connection_fail!(
                            err(Http3Error::InvalidResponse("multiple trailer field sections".into())),
                            http3::H3_FRAME_UNEXPECTED
                        );
                    }
                    if let Err(error) = qpack.decode_trailers(stream_id, &payload) {
                        let (fatal, code) = qpack_failure(&error);
                        let error = err(Http3Error::InvalidResponse(format!("QPACK trailers: {error}")));
                        if fatal {
                            connection_fail!(error, code);
                        } else {
                            stream_fail!(error, code);
                        }
                    }
                    trailers = true;
                }
            }
            FrameType::Data => {
                if !head_sent {
                    connection_fail!(
                        err(Http3Error::InvalidResponse("DATA before HEADERS".into())),
                        http3::H3_FRAME_UNEXPECTED
                    );
                }
                if trailers {
                    connection_fail!(
                        err(Http3Error::InvalidResponse("DATA after trailers".into())),
                        http3::H3_FRAME_UNEXPECTED
                    );
                }
                if no_body && length > 0 {
                    stream_fail!(
                        err(Http3Error::InvalidResponse("DATA on a no-content response".into())),
                        http3::H3_MESSAGE_ERROR
                    );
                }
                if length == 0 {
                    cheap_frames = cheap_frames.saturating_add(1);
                    if cheap_frames > 10_000 {
                        connection_fail!(
                            err(Http3Error::InvalidResponse("too many empty DATA frames".into())),
                            http3::H3_EXCESSIVE_LOAD
                        );
                    }
                } else {
                    cheap_frames = 0;
                }
                let mut remaining = length;
                while remaining > 0 {
                    let limit = usize::try_from(remaining.min(READ_CHUNK as u64)).unwrap_or(READ_CHUNK);
                    if limit == 0 {
                        break;
                    }
                    let chunk = tokio::select! {
                            _ = &mut cancel => {
                                qpack.cancel_stream(stream_id);
                    let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
                                return;
                            }
                            result = recv.read_chunk(limit, true) => result,
                        };
                    let chunk = match chunk {
                        Ok(Some(chunk)) if !chunk.bytes.is_empty() => chunk.bytes,
                        Ok(_) => connection_fail!(
                            err(Http3Error::InvalidResponse("truncated DATA frame".into())),
                            http3::H3_FRAME_ERROR
                        ),
                        Err(quic::ReadError::Reset(code)) => {
                            deliver!(err(Http3Error::StreamReset {
                                code
                            }));
                            return;
                        }
                        Err(error) => stream_fail!(
                            err(Http3Error::ConnectionClosed {
                                code: 0,
                                reason: error.to_string().into(),
                            }),
                            http3::H3_REQUEST_INCOMPLETE
                        ),
                    };
                    let take = chunk.len().min(limit);
                    remaining -= take as u64;
                    received = received.saturating_add(take as u64);
                    if declared.is_some_and(|declared| received > declared) {
                        stream_fail!(
                            err(Http3Error::InvalidResponse("response body exceeds Content-Length".into())),
                            http3::H3_MESSAGE_ERROR
                        );
                    }
                    if body_tx.send(Ok(chunk)).await.is_err() {
                        qpack.cancel_stream(stream_id);
                        let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
                        return;
                    }
                }
            }
            FrameType::PushPromise => {
                // We never sent MAX_PUSH_ID, so no push is allowed.
                connection_fail!(
                    err(Http3Error::InvalidResponse("PUSH_PROMISE without MAX_PUSH_ID".into())),
                    http3::H3_ID_ERROR
                );
            }
            FrameType::Settings | FrameType::CancelPush | FrameType::MaxPushId => {
                connection_fail!(
                    err(Http3Error::InvalidResponse("unexpected frame on request stream".into())),
                    http3::H3_FRAME_UNEXPECTED
                );
            }
            FrameType::GoAway => {
                connection_fail!(
                    err(Http3Error::InvalidResponse("GOAWAY on a request stream".into())),
                    http3::H3_FRAME_UNEXPECTED
                );
            }
            FrameType::Unknown {
                ..
            } => {
                cheap_frames = cheap_frames.saturating_add(1);
                if cheap_frames > 10_000 {
                    connection_fail!(
                        err(Http3Error::InvalidResponse("too many unknown frames".into())),
                        http3::H3_EXCESSIVE_LOAD
                    );
                }
                match skip_payload_cancel(&mut recv, length, &mut cancel).await {
                    Ok(Some(())) => {}
                    Ok(None) => {
                        qpack.cancel_stream(stream_id);
                        let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
                        return;
                    }
                    Err(frame::FrameError::Reset(code)) => {
                        deliver!(err(Http3Error::StreamReset {
                            code
                        }));
                        return;
                    }
                    Err(error) => connection_fail!(
                        err(Http3Error::InvalidResponse(format!("unknown frame: {error}"))),
                        http3::H3_FRAME_ERROR
                    ),
                }
            }
        }
    }

    if !head_sent {
        if let Some(tx) = head_tx.take() {
            let _ = tx.send(Err(err(Http3Error::InvalidResponse(
                "stream ended before response headers".into(),
            ))));
        }
        return;
    }
    if !no_body && declared.is_some_and(|declared| received != declared) {
        let _ = body_tx
            .send(Err(err(Http3Error::InvalidResponse(format!(
                "Content-Length is {} but the body has {received} bytes",
                declared.unwrap_or_default()
            )))))
            .await;
    }
}

fn parse_content_length(headers: &HeaderMap) -> Result<Option<u64>, Error> {
    let mut value = None;
    for header in headers.get_all(crate::http_types::header::CONTENT_LENGTH).iter() {
        let header = header
            .to_str()
            .map_err(|_| err(Http3Error::InvalidResponse("invalid Content-Length".into())))?;
        for part in header.split(',').map(str::trim) {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(err(Http3Error::InvalidResponse("invalid Content-Length".into())));
            }
            let parsed = part
                .parse::<u64>()
                .map_err(|_| err(Http3Error::InvalidResponse("invalid Content-Length".into())))?;
            match value {
                None => value = Some(parsed),
                Some(existing) if existing == parsed => {}
                Some(_) => {
                    return Err(err(Http3Error::InvalidResponse("conflicting Content-Length values".into())));
                }
            }
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn authority_default_port_is_omitted() {
        let url = url::Url::parse("https://example.com/").unwrap();
        assert_eq!(super::authority(&url), "example.com");
    }

    #[test]
    fn authority_non_default_port_is_kept() {
        let url = url::Url::parse("https://example.com:8443/").unwrap();
        assert_eq!(super::authority(&url), "example.com:8443");
    }

    #[test]
    fn authority_brackets_ipv6_once() {
        let url = url::Url::parse("https://[::1]/").unwrap();
        assert_eq!(super::authority(&url), "[::1]");
        let url = url::Url::parse("https://[2001:db8::1]:8443/").unwrap();
        assert_eq!(super::authority(&url), "[2001:db8::1]:8443");
    }

    #[tokio::test]
    async fn header_budget_applies_backpressure_without_lost_wakeups() {
        use std::{sync::Arc, time::Duration};

        use tokio::{sync::oneshot, time::timeout};

        let budget = Arc::new(super::HeaderBudget::new(8));
        let (_tx, mut cancel) = oneshot::channel();
        let first = budget.reserve(6, &mut cancel).await.unwrap();
        let mut second = Box::pin(budget.reserve(4, &mut cancel));
        assert!(
            timeout(Duration::from_millis(20), &mut second).await.is_err(),
            "the second reservation must wait"
        );
        drop(first);
        let second = timeout(Duration::from_secs(1), &mut second)
            .await
            .expect("dropping a permit must wake the waiter")
            .unwrap();
        drop(second);
    }

    #[tokio::test]
    async fn header_budget_cancellation_releases_waiters() {
        use std::{sync::Arc, time::Duration};

        use tokio::{sync::oneshot, time::timeout};

        let budget = Arc::new(super::HeaderBudget::new(4));
        let (_tx, mut cancel) = oneshot::channel();
        let permit = budget.reserve(4, &mut cancel).await.unwrap();
        let (cancel_tx, mut cancel) = oneshot::channel();
        let mut waiter = Box::pin(budget.reserve(1, &mut cancel));
        assert!(timeout(Duration::from_millis(20), &mut waiter).await.is_err());
        drop(cancel_tx);
        let result = timeout(Duration::from_secs(1), &mut waiter)
            .await
            .expect("cancellation must wake the waiter");
        assert!(matches!(result, Err(super::HeaderBudgetError::Cancelled)));
        drop(permit);
    }
}
