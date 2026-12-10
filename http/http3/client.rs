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
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use quinn::{Connection, RecvStream, SendStream, VarInt};
use small_collections::SmallVec;
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
};
use url::Url;

use super::{
    Http3Error,
    frame::{self, Frame, FrameType},
    qpack::{QpackDecoder, QpackError},
    request,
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
struct HeaderBudget {
    used: AtomicUsize,
    max: usize,
}

impl HeaderBudget {
    fn new(max: usize) -> Self {
        HeaderBudget {
            used: AtomicUsize::new(0),
            max,
        }
    }

    fn reserve(self: &Arc<Self>, bytes: usize) -> Option<HeaderPermit> {
        let mut current = self.used.load(Ordering::Acquire);
        loop {
            let next = current.checked_add(bytes)?;
            if next > self.max {
                return None;
            }
            match self
                .used
                .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    return Some(HeaderPermit {
                        budget: self.clone(),
                        bytes,
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

struct HeaderPermit {
    budget: Arc<HeaderBudget>,
    bytes: usize,
}

impl Drop for HeaderPermit {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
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

/// An in-tree HTTP/3 client connection.
pub(crate) struct Client {
    quinn: Connection,
    driver: JoinHandle<()>,
    qpack_writer: JoinHandle<()>,
    qpack: Arc<QpackShared>,
    header_budget: Arc<HeaderBudget>,
    closed: Arc<AtomicBool>,
    goaway: Arc<AtomicBool>,
    peer_max_field_section_size: Arc<AtomicU64>,
    local_max_field_section_size: usize,
    _control: SendStream,
    _qpack_encoder: SendStream,
}

impl Client {
    /// Creates the HTTP/3 streams and starts the connection driver.
    pub(crate) async fn connect(
        quinn: Connection,
        max_field_section_size: usize,
        qpack_max_table_capacity: usize,
    ) -> Result<Self, Error> {
        let closed = Arc::new(AtomicBool::new(false));
        let goaway = Arc::new(AtomicBool::new(false));
        let peer_max = Arc::new(AtomicU64::new(u64::MAX));

        let mut control = open_typed_uni(&quinn, 0x00).await?;
        let qpack_encoder = open_typed_uni(&quinn, 0x02).await?;
        let qpack_decoder = open_typed_uni(&quinn, 0x03).await?;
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

        let (instructions_tx, instructions_rx) = mpsc::channel::<Bytes>(64);
        let qpack = Arc::new(QpackShared::new(
            QpackDecoder::with_table_capacity(max_field_section_size, 128, qpack_max_table_capacity),
            instructions_tx,
            quinn.clone(),
        ));
        let header_budget = Arc::new(HeaderBudget::new(MAX_HEADER_FRAME_BUDGET));
        let qpack_writer = tokio::spawn(qpack_decoder_writer(
            qpack_decoder,
            instructions_rx,
            quinn.clone(),
            closed.clone(),
        ));

        let driver_quinn = quinn.clone();
        let driver_closed = closed.clone();
        let driver_goaway = goaway.clone();
        let driver_peer = peer_max.clone();
        let driver_qpack = qpack.clone();
        let driver = tokio::spawn(async move {
            let _ = driver(driver_quinn, driver_closed, driver_goaway, driver_peer, driver_qpack).await;
        });

        Ok(Client {
            quinn,
            driver,
            qpack_writer,
            qpack,
            header_budget,
            closed,
            goaway,
            peer_max_field_section_size: peer_max,
            local_max_field_section_size: max_field_section_size,
            _control: control,
            _qpack_encoder: qpack_encoder,
        })
    }

    /// Aborts the driver and closes the connection.
    pub(crate) fn close(&self, code: u64, reason: &str) {
        self.closed.store(true, Ordering::Release);
        self.quinn
            .close(VarInt::from_u64(code).unwrap_or(VarInt::from_u32(0)), reason.as_bytes());
        self.driver.abort();
        self.qpack_writer.abort();
    }

    /// Returns whether the peer sent a GOAWAY, meaning this connection must
    /// not be used for new requests.
    pub(crate) fn is_going_away(&self) -> bool {
        self.goaway.load(Ordering::Acquire)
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
        if self.closed.load(Ordering::Acquire) || self.quinn.close_reason().is_some() {
            return Err(closed("HTTP/3 connection is closed"));
        }
        if self.goaway.load(Ordering::Acquire) {
            return Err(closed("HTTP/3 GOAWAY received"));
        }
        let (mut send, recv) = self
            .quinn
            .open_bi()
            .await
            .map_err(|error| closed(format!("open request stream: {error}")))?;

        let authority = authority(url);
        let mut path = url.path().to_owned();
        if let Some(query) = url.query() {
            path.push('?');
            path.push_str(query);
        }
        let prepared = if verbatim {
            headers
        } else {
            request::prepare_headers(headers, body.len())?
        };
        let mut fields: SmallVec<(Vec<u8>, Vec<u8>), 12> = SmallVec::new();
        fields.push((b":method".to_vec(), method.as_str().as_bytes().to_vec()));
        fields.push((b":scheme".to_vec(), b"https".to_vec()));
        fields.push((b":authority".to_vec(), authority.into_bytes()));
        fields.push((b":path".to_vec(), path.as_bytes().to_vec()));
        for (name, value) in &prepared {
            if name.as_str().starts_with(':') {
                continue;
            }
            fields.push((name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()));
        }
        let field_refs: SmallVec<(&[u8], &[u8]), 12> = fields
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice()))
            .collect();
        let block = super::qpack::QpackEncoder::new().encode(&field_refs);
        let peer_limit = self.peer_max_field_section_size.load(Ordering::Acquire);
        if block.len() as u64 > peer_limit || block.len() > self.local_max_field_section_size {
            let _ = send.reset(VarInt::from_u32(http3::H3_REQUEST_CANCELLED as u32));
            return Err(err(Http3Error::HeaderTooLarge {
                size: block.len(),
                max: self.local_max_field_section_size.min(peer_limit as usize),
            }));
        }
        let mut out = BytesMut::with_capacity(block.len() + 32);
        frame::encode_frame(FrameType::Headers, &block, &mut out);
        write_all(&mut send, &out).await?;

        let declared = body.len();
        let mut sent = 0u64;
        let mut body = body;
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
            write_all(&mut send, &data_header).await?;
            write_all(&mut send, &chunk).await?;
        }
        if let Some(declared) = declared
            && sent != declared
        {
            return Err(err(Http3Error::InvalidResponse(
                "request body is shorter than its declared Content-Length".into(),
            )));
        }
        send.finish().map_err(|_| closed("request stream closed"))?;
        body_done.notify_one();

        let (head_tx, head_rx) = oneshot::channel();
        let (body_tx, body_rx) = mpsc::channel(BODY_CHANNEL_CAPACITY);
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let max_field = self.local_max_field_section_size;
        let connection = self.quinn.clone();
        let qpack = self.qpack.clone();
        let header_budget = self.header_budget.clone();
        let stream_id = recv.id().index();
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

        let parts = head_rx.await.map_err(|_| closed("HTTP/3 response task stopped"))??;
        Ok(Response {
            parts,
            body: IncomingBody::new(body_rx, cancel_tx),
        })
    }
}

async fn write_all(send: &mut SendStream, data: &[u8]) -> Result<(), Error> {
    send.write_all(data)
        .await
        .map_err(|error| closed(format!("HTTP/3 write: {error}")))
}

fn authority(url: &Url) -> String {
    crate::connector::authority_of(url)
}

/// Opens one unidirectional stream with its HTTP/3 stream type.
async fn open_typed_uni(quinn: &Connection, stream_type: u64) -> Result<SendStream, Error> {
    let mut send = quinn
        .open_uni()
        .await
        .map_err(|error| closed(format!("open unidirectional stream: {error}")))?;
    let mut out = BytesMut::new();
    frame::encode_varint(stream_type, &mut out);
    write_all(&mut send, &out).await?;
    Ok(send)
}

async fn driver(
    quinn: Connection,
    closed_flag: Arc<AtomicBool>,
    goaway: Arc<AtomicBool>,
    peer_max: Arc<AtomicU64>,
    qpack: Arc<QpackShared>,
) -> Result<(), Error> {
    let mut control_seen = false;
    let mut encoder_seen = false;
    let mut decoder_seen = false;
    let mut unknown_uni = 0u32;
    loop {
        tokio::select! {
            uni = quinn.accept_uni() => {
                let Ok(mut recv) = uni else {
                    break;
                };
                let Some(stream_type) = frame::read_varint(&mut recv).await.map_err(|_| closed("bad stream type"))? else {
                    continue;
                };
                match stream_type {
                    0x00 => {
                        if control_seen {
                            close_with(&quinn, http3::H3_STREAM_CREATION_ERROR, "duplicate control stream");
                            break;
                        }
                        control_seen = true;
                        // The control stream stays open for the connection's
                        // lifetime, so it must not block `accept_uni`.
                        let task_quinn = quinn.clone();
                        let task_closed = closed_flag.clone();
                        let task_goaway = goaway.clone();
                        let task_peer_max = peer_max.clone();
                        tokio::spawn(async move {
                            if let Err((code, reason)) =
                                control_stream(recv, task_goaway, task_peer_max).await
                            {
                                task_closed.store(true, Ordering::Release);
                                close_with(&task_quinn, code, &reason);
                            }
                        });
                    }
                    0x02 => {
                        if encoder_seen {
                            close_with(&quinn, http3::H3_STREAM_CREATION_ERROR, "duplicate QPACK encoder stream");
                            break;
                        }
                        encoder_seen = true;
                        let task_quinn = quinn.clone();
                        let task_closed = closed_flag.clone();
                        let task_qpack = qpack.clone();
                        tokio::spawn(async move {
                            if let Err((code, reason)) =
                                qpack_encoder_stream(recv, task_qpack).await
                            {
                                task_closed.store(true, Ordering::Release);
                                close_with(&task_quinn, code, &reason);
                            }
                        });
                    }
                    0x03 => {
                        if decoder_seen {
                            close_with(&quinn, http3::H3_STREAM_CREATION_ERROR, "duplicate QPACK decoder stream");
                            break;
                        }
                        decoder_seen = true;
                        let task_quinn = quinn.clone();
                        let task_closed = closed_flag.clone();
                        tokio::spawn(async move {
                            if let Err((code, reason)) =
                                drain_stream(recv, 64 * 1024, http3::QPACK_DECODER_STREAM_ERROR).await
                            {
                                task_closed.store(true, Ordering::Release);
                                close_with(&task_quinn, code, &reason);
                            }
                        });
                    }
                    0x01 => {
                        // Server push was never enabled: we never sent a
                        // MAX_PUSH_ID frame.
                        close_with(&quinn, http3::H3_ID_ERROR, "unexpected push stream");
                        break;
                    }
                    _ => {
                        // RFC 9114 §6.2: unknown stream types MUST NOT be a
                        // connection error. Drain and discard them, or abort
                        // just that stream once it becomes excessive.
                        unknown_uni = unknown_uni.saturating_add(1);
                        if unknown_uni > 1024 {
                            close_with(
                                &quinn,
                                http3::H3_EXCESSIVE_LOAD,
                                "too many unknown unidirectional streams",
                            );
                            break;
                        }
                        tokio::spawn(drain_unknown(recv));
                    }
                }
            }
            bi = quinn.accept_bi() => {
                if bi.is_ok() {
                    close_with(&quinn, http3::H3_STREAM_CREATION_ERROR, "server opened a bidirectional stream");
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
    quinn: Connection,
    closed: Arc<AtomicBool>,
) {
    while let Some(instructions) = rx.recv().await {
        if send.write_all(&instructions).await.is_err() {
            break;
        }
    }
    closed.store(true, Ordering::Release);
    close_with(&quinn, http3::H3_NO_ERROR, "QPACK decoder stream stopped");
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

async fn control_stream(mut recv: RecvStream, goaway: Arc<AtomicBool>, peer_max: Arc<AtomicU64>) -> ControlResult<()> {
    const CONTROL_MAX_FRAME: usize = 64 * 1024;
    let mut first = true;
    let mut unknown_frames = 0u32;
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
                    return Err((http3::H3_SETTINGS_ERROR, "duplicate SETTINGS on control stream".into()));
                }
                first = false;
                let mut parsed = Settings::default();
                parsed
                    .apply(&settings)
                    .map_err(|reason| (http3::H3_SETTINGS_ERROR, format!("invalid SETTINGS: {reason}")))?;
                peer_max.store(parsed.max_field_section_size, Ordering::Release);
            }
            Frame::GoAway(id) => {
                // Server-to-client GOAWAY carries a client-initiated
                // bidirectional stream ID.
                if id & 0b11 != 0 {
                    return Err((http3::H3_ID_ERROR, "GOAWAY carries an invalid stream ID".into()));
                }
                goaway.store(true, Ordering::Release);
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
                    let _ = recv.stop(VarInt::from_u32(http3::H3_STREAM_CREATION_ERROR as u32));
                    return;
                }
            }
        }
    }
}

fn close_with(quinn: &Connection, code: u64, reason: &str) {
    quinn.close(VarInt::from_u64(code).unwrap_or(VarInt::from_u32(0)), reason.as_bytes());
}

fn h3_code(code: u64) -> VarInt {
    VarInt::from_u64(code).unwrap_or(VarInt::from_u32(0))
}

/// Classifies a QPACK failure.
///
/// Returns `(connection_error, code)`. Implementation limits are stream
/// errors (RFC 9204 §7.4); malformed fields are HTTP message errors (RFC 9114
/// §4.1.2); compression-context failures are connection errors.
fn qpack_failure(error: &super::qpack::QpackError) -> (bool, u64) {
    use super::qpack::QpackError;
    match error {
        QpackError::HeaderTooLarge {
            ..
        }
        | QpackError::TooManyFields {
            ..
        } => (false, http3::QPACK_DECOMPRESSION_FAILED),
        QpackError::InvalidHeader
        | QpackError::InvalidStatus
        | QpackError::MissingStatus
        | QpackError::MissingMethod => (false, http3::H3_MESSAGE_ERROR),
        QpackError::Truncated
        | QpackError::BadInteger
        | QpackError::BadPrefix
        | QpackError::Huffman
        | QpackError::InvalidIndex
        | QpackError::Blocked {
            ..
        }
        | QpackError::DynamicTableUnsupported => (true, http3::QPACK_DECOMPRESSION_FAILED),
        QpackError::EncoderStream(_) => (true, http3::QPACK_ENCODER_STREAM_ERROR),
    }
}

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
            Err(error) => connection_fail!(
                err(Http3Error::InvalidResponse(format!("frame: {error}"))),
                http3::H3_FRAME_ERROR
            ),
        }) else {
            break;
        };
        match frame_type {
            FrameType::Headers => {
                let Some(header_permit) = header_budget.reserve(usize::try_from(length).unwrap_or(usize::MAX)) else {
                    connection_fail!(
                        err(Http3Error::InvalidResponse("too many concurrent header frames".into())),
                        http3::H3_EXCESSIVE_LOAD
                    );
                };
                let payload = match read_payload_cancel(&mut recv, length, max_frame, &mut cancel).await {
                    Ok(Some(payload)) => payload,
                    Ok(None) => {
                        qpack.cancel_stream(stream_id);
                        let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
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
                        Ok(_) => stream_fail!(
                            err(Http3Error::InvalidResponse("truncated DATA frame".into())),
                            http3::H3_MESSAGE_ERROR
                        ),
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
            } => match skip_payload_cancel(&mut recv, length, &mut cancel).await {
                Ok(Some(())) => {}
                Ok(None) => {
                    qpack.cancel_stream(stream_id);
                    let _ = recv.stop(h3_code(http3::H3_REQUEST_CANCELLED));
                    return;
                }
                Err(error) => connection_fail!(
                    err(Http3Error::InvalidResponse(format!("unknown frame: {error}"))),
                    http3::H3_FRAME_ERROR
                ),
            },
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
}
