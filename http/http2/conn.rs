//! HTTP/2 client connection driver.
//!
//! The driver multiplexes requests on one connection, implements connection and
//! stream flow control, and streams response bodies through bounded channels.
//! The HPACK decoder maintains a bounded dynamic table; a header block that
//! cannot be fully decoded is a connection error, because the compression
//! context is shared by every stream.

use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Buf, Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use small_collections::SmallVec;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Notify, mpsc, oneshot},
    time::{Interval, MissedTickBehavior},
};

use super::{
    DEFAULT_MAX_HEADER_BLOCK, DEFAULT_MAX_HEADER_FIELDS, DEFAULT_MAX_HEADER_LIST_SIZE, Error, PREFACE,
    frame::{self, Frame, FrameDecoder},
    hpack::{HpackDecoder, HpackEncoder},
    settings::{LOCAL_INITIAL_WINDOW_SIZE, Settings},
};
use crate::http_types::{
    Extensions, HeaderMap, Method, Request as HttpRequest, StatusCode, Version, response::Parts as ResponseParts,
};

const BODY_CHANNEL_CAPACITY: usize = 4;
const READ_CHUNK: usize = 16 * 1024;
const ERROR_PROTOCOL: u32 = 0x01;
const ERROR_FLOW_CONTROL: u32 = 0x03;
const ERROR_COMPRESSION: u32 = 0x09;
const ERROR_ENHANCE_YOUR_CALM: u32 = 0x0B;
const ERROR_REFUSED_STREAM: u32 = 0x07;
const ERROR_CANCEL: u32 = 0x08;
/// Maximum DATA buffered for an extended CONNECT (WebSocket) stream.
const MAX_WEBSOCKET_WRITE_QUEUE: usize = 1024 * 1024;

/// Maximum response-body bytes buffered for a stream whose consumer is slower
/// than the peer. Beyond this, the stream fails instead of stalling the
/// connection (which would block every other stream).
const MAX_BUFFERED_BODY: usize = 1024 * 1024;
/// Maximum response-body bytes buffered across all streams on a connection.
///
/// A peer controls how many streams the client has open, so the per-stream
/// bound alone is not a connection-wide memory bound.
const MAX_BUFFERED_BODY_TOTAL: usize = 8 * 1024 * 1024;
/// Connection-level receive window advertised at connection start.
const CONNECTION_RECV_WINDOW: i64 = 8 * 1024 * 1024;
/// A write that makes no progress for this long closes the connection.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a partially received frame may make no progress before the
/// connection is closed. A peer can otherwise stall the framing layer forever
/// while other streams are assigned to the same connection.
const FRAME_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a control frame may wait for space in the writer queue.
const CONTROL_QUEUE_TIMEOUT: Duration = Duration::from_millis(250);
/// How often the driver checks for abandoned streams.
const SWEEP_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum number of CONTINUATION frames accepted for one header block.
const MAX_CONTINUATION_FRAMES: u32 = 64;
/// Maximum number of SETTINGS frames accepted on a connection.
/// Maximum number of cheap frames accepted without a DATA/HEADERS progress
/// frame. This bounds empty-DATA, PING, SETTINGS, RST_STREAM, WINDOW_UPDATE,
/// PRIORITY and unknown-frame floods.
const MAX_CHEAP_FRAMES: u32 = 10_000;

/// A streamed HTTP/2 response body.
pub struct IncomingBody {
    rx: mpsc::Receiver<Result<Bytes, Error>>,
    content_length: Option<u64>,
    cancel_tx: mpsc::Sender<u32>,
    drain_tx: mpsc::UnboundedSender<(u32, usize)>,
    terminal: Arc<Mutex<Option<Error>>>,
    stream_id: u32,
    received: u64,
    finished: bool,
}

impl IncomingBody {
    fn new(
        rx: mpsc::Receiver<Result<Bytes, Error>>,
        content_length: Option<u64>,
        cancel_tx: mpsc::Sender<u32>,
        drain_tx: mpsc::UnboundedSender<(u32, usize)>,
        terminal: Arc<Mutex<Option<Error>>>,
        stream_id: u32,
    ) -> Self {
        IncomingBody {
            rx,
            content_length,
            cancel_tx,
            drain_tx,
            terminal,
            stream_id,
            received: 0,
            finished: false,
        }
    }

    /// Returns the declared `Content-Length`, if any.
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }
}

impl Stream for IncomingBody {
    type Item = Result<Bytes, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        match this.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                this.received = this.received.saturating_add(bytes.len() as u64);
                if let Some(declared) = this.content_length
                    && this.received > declared
                {
                    this.finished = true;
                    return Poll::Ready(Some(Err(Error::Protocol("response body exceeds Content-Length".into()))));
                }
                // Let the driver credit the flow-control windows now that the
                // application consumed this chunk.
                let _ = this.drain_tx.send((this.stream_id, bytes.len()));
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.finished = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.finished = true;
                if let Some(error) = this
                    .terminal
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    return Poll::Ready(Some(Err(error)));
                }
                if let Some(declared) = this.content_length
                    && this.received != declared
                {
                    return Poll::Ready(Some(Err(Error::Protocol(format!(
                        "response body has {} bytes but Content-Length is {declared}",
                        this.received
                    )))));
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for IncomingBody {
    fn drop(&mut self) {
        let _ = self.cancel_tx.try_send(self.stream_id);
    }
}

/// An HTTP/2 response whose body is still attached to the connection.
pub struct IncomingResponse {
    pub(crate) parts: ResponseParts,
    pub(crate) body: IncomingBody,
}

impl IncomingResponse {
    /// Returns the response status.
    pub fn status(&self) -> StatusCode {
        self.parts.status
    }

    /// Returns the HTTP version.
    pub fn version(&self) -> Version {
        self.parts.version
    }

    /// Returns the response headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.parts.headers
    }

    /// Returns the response extensions.
    pub fn extensions(&self) -> &Extensions {
        &self.parts.extensions
    }

    /// Returns the response body.
    pub fn body(&self) -> &IncomingBody {
        &self.body
    }

    /// Consumes the response and returns its body.
    pub fn into_body(self) -> IncomingBody {
        self.body
    }

    /// Splits the response into its head and body.
    pub fn into_parts(self) -> (ResponseParts, IncomingBody) {
        (self.parts, self.body)
    }
}

type ResponseSender = oneshot::Sender<Result<(IncomingResponse, u32), Error>>;

#[allow(clippy::large_enum_variant)]
#[allow(dead_code)]
enum Command {
    Request {
        request: Box<HttpRequest>,
        scheme: String,
        authority: String,
        body_done: Arc<Notify>,
        respond: ResponseSender,
        protocol: Option<String>,
        keep_open: bool,
        verbatim: bool,
    },
    Data {
        stream_id: u32,
        data: Bytes,
        fin: bool,
        respond: oneshot::Sender<Result<(), Error>>,
    },
    Reset {
        stream_id: u32,
        code: u32,
    },
}

impl Command {
    fn request_cancelled(&self) -> bool {
        matches!(
            self,
            Command::Request {
                respond,
                ..
            } if respond.is_closed()
        )
    }
}

/// A frame queued for the writer task. DATA keeps its header separate so the
/// payload is written without copying.
enum Outbound {
    Bytes(Bytes),
    Small { len: usize, bytes: [u8; 17] },
    Data { header: [u8; 9], data: Bytes },
    Flush,
}

struct Shared {
    closed: AtomicBool,
    max_streams: AtomicUsize,
    changed: Arc<Notify>,
    cancel_tx: mpsc::Sender<u32>,
    drain_tx: mpsc::UnboundedSender<(u32, usize)>,
    settings_received: AtomicBool,
    enable_connect_protocol: AtomicBool,
    settings_notify: Arc<Notify>,
    body_notify: Arc<Notify>,
}

/// Aborts the driver and writer tasks when the last client handle is dropped.
struct DriverHandle {
    read: Mutex<Option<tokio::task::JoinHandle<()>>>,
    write: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for DriverHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.read.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            handle.abort();
        }
        if let Some(handle) = self
            .write
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

/// A cloneable handle for sending requests on one HTTP/2 connection.
#[derive(Clone)]
pub struct SendRequest {
    tx: mpsc::Sender<Command>,
    shared: Arc<Shared>,
    _driver: Arc<DriverHandle>,
}

impl SendRequest {
    /// Returns `true` when the connection is closed.
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Returns `true` when the connection can accept another request.
    pub fn is_ready(&self) -> bool {
        !self.is_closed()
    }

    /// Returns the peer's current concurrent stream limit.
    pub fn max_streams(&self) -> usize {
        self.shared.max_streams.load(Ordering::Acquire)
    }

    /// Returns a notification fired when peer SETTINGS change stream limits.
    #[allow(dead_code)]
    pub(crate) fn stream_changed(&self) -> Arc<Notify> {
        self.shared.changed.clone()
    }

    /// Sends a request and waits for the response headers.
    pub async fn send_request(
        &self,
        request: HttpRequest,
        scheme: impl Into<String>,
        authority: impl Into<String>,
        body_done: Arc<Notify>,
    ) -> Result<IncomingResponse, Error> {
        self.send_request_with_options(request, scheme, authority, body_done, None, false)
            .await
            .map(|(response, _)| response)
    }

    /// Sends a request with an optional `:protocol` pseudo-header.
    ///
    /// `keep_open` leaves the request side of the stream open for DATA after
    /// the response headers (used by RFC 8441 WebSockets).
    pub(crate) async fn send_request_with_options(
        &self,
        request: HttpRequest,
        scheme: impl Into<String>,
        authority: impl Into<String>,
        body_done: Arc<Notify>,
        protocol: Option<String>,
        keep_open: bool,
    ) -> Result<(IncomingResponse, u32), Error> {
        self.send_request_inner(request, scheme, authority, body_done, protocol, keep_open, false)
            .await
    }

    /// Sends a request with caller-supplied framing headers preserved.
    #[allow(dead_code)]
    pub(crate) async fn send_request_verbatim(
        &self,
        request: HttpRequest,
        scheme: impl Into<String>,
        authority: impl Into<String>,
        body_done: Arc<Notify>,
    ) -> Result<IncomingResponse, Error> {
        self.send_request_inner(request, scheme, authority, body_done, None, false, true)
            .await
            .map(|(response, _)| response)
    }

    async fn send_request_inner(
        &self,
        request: HttpRequest,
        scheme: impl Into<String>,
        authority: impl Into<String>,
        body_done: Arc<Notify>,
        protocol: Option<String>,
        keep_open: bool,
        verbatim: bool,
    ) -> Result<(IncomingResponse, u32), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        if protocol.is_some() {
            // RFC 8441: the extended CONNECT method is only usable after the
            // server advertises SETTINGS_ENABLE_CONNECT_PROTOCOL = 1.
            while !self.shared.settings_received.load(Ordering::Acquire) {
                let notified = self.shared.settings_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.shared.settings_received.load(Ordering::Acquire) {
                    break;
                }
                if self.is_closed() {
                    return Err(Error::Closed);
                }
                notified.await;
            }
            if !self.shared.enable_connect_protocol.load(Ordering::Acquire) {
                return Err(Error::Protocol("server did not enable extended CONNECT".into()));
            }
        }
        let (respond, rx) = oneshot::channel();
        let command = Command::Request {
            request: Box::new(request),
            scheme: scheme.into(),
            authority: authority.into(),
            body_done,
            respond,
            protocol,
            keep_open,
            verbatim,
        };
        if self.tx.send(command).await.is_err() {
            return Err(Error::Closed);
        }
        rx.await.map_err(|_| Error::Closed)?
    }

    /// Queues DATA for an extended CONNECT / WebSocket stream.
    ///
    /// Resolves once the driver has accepted the chunk. It returns an error if
    /// the stream was reset, the connection closed, or the per-stream write
    /// queue exceeded its limit (a slow reader must not grow memory without
    /// bound).
    #[allow(dead_code)]
    pub(crate) async fn send_data(&self, stream_id: u32, data: Bytes, fin: bool) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let (respond, result) = oneshot::channel();
        self.tx
            .send(Command::Data {
                stream_id,
                data,
                fin,
                respond,
            })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.unwrap_or(Err(Error::Closed))
    }

    /// Resets an extended CONNECT / WebSocket stream.
    #[allow(dead_code)]
    pub(crate) async fn reset_stream(&self, stream_id: u32, code: u32) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        self.tx
            .send(Command::Reset {
                stream_id,
                code,
            })
            .await
            .map_err(|_| Error::Closed)
    }
}

/// Starts an HTTP/2 client connection.
pub fn handshake<T>(io: T) -> SendRequest
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(64);
    let (cancel_tx, cancel_rx) = mpsc::channel(64);
    let (drain_tx, drain_rx) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        closed: AtomicBool::new(false),
        max_streams: AtomicUsize::new(1),
        changed: Arc::new(Notify::new()),
        cancel_tx,
        drain_tx,
        settings_received: AtomicBool::new(false),
        enable_connect_protocol: AtomicBool::new(false),
        settings_notify: Arc::new(Notify::new()),
        body_notify: Arc::new(Notify::new()),
    });
    let driver_shared = shared.clone();
    let (reader, writer) = tokio::io::split(io);
    let (out_tx, out_rx) = mpsc::channel::<Outbound>(64);
    let (write_err_tx, write_err_rx) = mpsc::channel::<Error>(1);
    let writer_handle = tokio::spawn(writer_loop(writer, out_rx, write_err_tx));
    let read_handle = tokio::spawn(async move {
        let mut driver = Driver::new(reader, rx, cancel_rx, drain_rx, out_tx, write_err_rx, driver_shared);
        let _ = driver.run().await;
    });
    SendRequest {
        tx,
        shared,
        _driver: Arc::new(DriverHandle {
            read: Mutex::new(Some(read_handle)),
            write: Mutex::new(Some(writer_handle)),
        }),
    }
}

async fn writer_loop<W>(mut writer: W, mut rx: mpsc::Receiver<Outbound>, errors: mpsc::Sender<Error>)
where
    W: AsyncWrite + Unpin,
{
    while let Some(frame) = rx.recv().await {
        let result = match frame {
            Outbound::Bytes(bytes) => write_with_timeout(&mut writer, &bytes).await,
            Outbound::Small {
                len,
                bytes,
            } => write_with_timeout(&mut writer, &bytes[..len]).await,
            Outbound::Data {
                header,
                data,
            } => {
                if let Err(error) = write_with_timeout(&mut writer, &header).await {
                    Err(error)
                } else {
                    write_with_timeout(&mut writer, &data).await
                }
            }
            Outbound::Flush => flush_with_timeout(&mut writer).await,
        };
        if let Err(error) = result {
            let _ = errors.try_send(error);
            return;
        }
    }
}

fn outbound(bytes: &[u8]) -> Outbound {
    if bytes.len() <= 17 {
        let mut small = [0u8; 17];
        small[..bytes.len()].copy_from_slice(bytes);
        Outbound::Small {
            len: bytes.len(),
            bytes: small,
        }
    } else {
        Outbound::Bytes(Bytes::copy_from_slice(bytes))
    }
}

async fn write_with_timeout<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> Result<(), Error> {
    tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(bytes))
        .await
        .map_err(|_| Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP/2 write timed out")))?
        .map_err(Error::Io)
}

async fn flush_with_timeout<W: AsyncWrite + Unpin>(writer: &mut W) -> Result<(), Error> {
    tokio::time::timeout(WRITE_TIMEOUT, writer.flush())
        .await
        .map_err(|_| Error::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP/2 flush timed out")))?
        .map_err(Error::Io)
}

struct StreamState {
    respond: Option<ResponseSender>,
    body_tx: Option<mpsc::Sender<Result<Bytes, Error>>>,
    terminal: Arc<Mutex<Option<Error>>>,
    write_queue: VecDeque<Bytes>,
    body_rx: Option<mpsc::Receiver<Result<Bytes, Error>>>,
    pending_body: VecDeque<Bytes>,
    pending_body_bytes: usize,
    write_fin: bool,
    end_sent: bool,
    body_done: Arc<Notify>,
    send_window: i64,
    recv_window: i64,
    headers_received: bool,
    end_received: bool,
    no_body: bool,
    head_request: bool,
    close_after: bool,
    declared: Option<u64>,
    received: u64,
    credited: u64,
    informational: usize,
}

/// A header block being reassembled across HEADERS/CONTINUATION frames.
///
/// HTTP/2 forbids interleaving any other frame with a header block, so there
/// can be at most one assembly per connection. Keeping it out of
/// [`StreamState`] means a cancelled stream cannot strand or drop the HPACK
/// decoding context.
struct HeaderAssembly {
    stream_id: u32,
    block: BytesMut,
    end_stream: bool,
    continuation_frames: u32,
}

struct Driver<T> {
    io: T,
    rx: mpsc::Receiver<Command>,
    cancel_rx: mpsc::Receiver<u32>,
    drain_rx: mpsc::UnboundedReceiver<(u32, usize)>,
    out_tx: mpsc::Sender<Outbound>,
    write_err_rx: mpsc::Receiver<Error>,
    decoder: FrameDecoder,
    hpack: HpackDecoder,
    shared: Arc<Shared>,
    peer: Settings,
    conn_send_window: i64,
    conn_recv_window: i64,
    conn_window_extended: bool,
    next_stream_id: u32,
    streams: HashMap<u32, StreamState>,
    pending: VecDeque<Command>,
    goaway: Option<u32>,
    closed: bool,
    header_assembly: Option<HeaderAssembly>,
    buffered_body_bytes: usize,
    pending_conn_credit: u64,
    last_read: tokio::time::Instant,
    peer_settings_seen: bool,
    cheap_frames: u32,
    sweep: Interval,
}

impl<T> Driver<T>
where
    T: AsyncRead + Unpin,
{
    fn new(
        io: T,
        rx: mpsc::Receiver<Command>,
        cancel_rx: mpsc::Receiver<u32>,
        drain_rx: mpsc::UnboundedReceiver<(u32, usize)>,
        out_tx: mpsc::Sender<Outbound>,
        write_err_rx: mpsc::Receiver<Error>,
        shared: Arc<Shared>,
    ) -> Self {
        let mut sweep = tokio::time::interval(SWEEP_INTERVAL);
        sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Driver {
            io,
            rx,
            cancel_rx,
            drain_rx,
            out_tx,
            write_err_rx,
            decoder: FrameDecoder::new(Settings::local().max_frame_size),
            hpack: HpackDecoder::new(DEFAULT_MAX_HEADER_LIST_SIZE, DEFAULT_MAX_HEADER_FIELDS),
            shared,
            peer: Settings {
                max_concurrent_streams: 1,
                ..Settings::default()
            },
            conn_send_window: 65_535,
            conn_recv_window: 65_535,
            conn_window_extended: false,
            next_stream_id: 1,
            streams: HashMap::new(),
            pending: VecDeque::new(),
            goaway: None,
            closed: false,
            header_assembly: None,
            buffered_body_bytes: 0,
            pending_conn_credit: 0,
            last_read: tokio::time::Instant::now(),
            peer_settings_seen: false,
            cheap_frames: 0,
            sweep,
        }
    }

    async fn run(&mut self) -> Result<(), Error> {
        let result = self.run_inner().await;
        // Any exit (protocol error, write error, reader EOF, or normal close)
        // must wake every stream and mark the connection closed before the task
        // disappears.
        self.shared.closed.store(true, Ordering::Release);
        self.shared.settings_notify.notify_waiters();
        self.fail_all(Error::Closed);
        result
    }

    async fn run_inner(&mut self) -> Result<(), Error> {
        self.write(PREFACE).await?;
        let settings = frame::encode_settings(&Settings::local_pairs());
        self.write_owned(settings.freeze()).await?;
        self.flush().await?;

        let mut buf = [0u8; READ_CHUNK];
        loop {
            if self.closed {
                break;
            }
            self.flush_conn_credit().await?;
            self.dispatch_pending().await?;
            self.pump_request_bodies().await?;
            self.drain_pending_bodies();
            loop {
                let frame = match self.decoder.next_frame() {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(error) => {
                        return self.connection_error_code(Error::Frame(error), ERROR_PROTOCOL).await;
                    }
                };
                self.handle_frame(frame).await?;
                if self.closed {
                    break;
                }
            }
            if self.closed {
                break;
            }

            let Driver {
                io,
                rx,
                cancel_rx,
                drain_rx,
                write_err_rx,
                sweep,
                ..
            } = self;
            let mut sweep_now = false;
            let mut write_error = None;
            let body_notify = self.shared.body_notify.clone();
            tokio::select! {
                cancel = cancel_rx.recv() => {
                    if let Some(stream_id) = cancel {
                        self.cancel_stream(stream_id).await?;
                    }
                },
                command = rx.recv() => match command {
                    Some(command) => self.handle_command(command).await?,
                    None => {
                        self.closed = true;
                        break;
                    }
                },
                drained = drain_rx.recv() => {
                    if let Some((stream_id, consumed)) = drained {
                        self.on_body_consumed(stream_id, consumed).await?;
                        self.drain_pending(stream_id);
                    }
                },
                _ = body_notify.notified() => {
                    self.pump_request_bodies().await?;
                },
                result = io.read(&mut buf) => {
                    let n = result.map_err(Error::Io)?;
                    if n == 0 {
                        self.closed = true;
                        break;
                    }
                    self.last_read = tokio::time::Instant::now();
                    self.decoder.push(&buf[..n]);
                },
                error = write_err_rx.recv() => {
                    write_error = error;
                },
                _ = sweep.tick() => {
                    sweep_now = true;
                }
            }
            if let Some(error) = write_error {
                self.shared.closed.store(true, Ordering::Release);
                self.fail_all(Error::Closed);
                return Err(error);
            }
            self.flush_conn_credit().await?;
            if sweep_now {
                self.sweep().await?;
            }
        }

        self.shared.closed.store(true, Ordering::Release);
        self.fail_all(Error::Closed);
        Ok(())
    }

    async fn handle_command(&mut self, command: Command) -> Result<(), Error> {
        if command.request_cancelled() {
            return Ok(());
        }
        match command {
            Command::Request {
                ..
            } => {
                if self.goaway.is_some() || self.closed {
                    if let Command::Request {
                        respond, ..
                    } = command
                    {
                        let _ = respond.send(Err(Error::Closed));
                    }
                    return Ok(());
                }
                let max = self.peer.max_concurrent_streams as usize;
                if self.streams.len() >= max {
                    self.pending.push_back(command);
                    return Ok(());
                }
                self.open_stream(command).await
            }
            Command::Data {
                stream_id,
                data,
                fin,
                respond,
            } => {
                let result = self.push_data(stream_id, data, fin).await;
                let _ = respond.send(result);
                Ok(())
            }
            Command::Reset {
                stream_id,
                code,
            } => {
                self.reset_stream(stream_id, code).await;
                Ok(())
            }
        }
    }

    async fn dispatch_pending(&mut self) -> Result<(), Error> {
        while !self.closed && self.goaway.is_none() {
            let max = self.peer.max_concurrent_streams as usize;
            if self.streams.len() >= max {
                break;
            }
            let Some(command) = self.pending.pop_front() else {
                break;
            };
            if command.request_cancelled() {
                continue;
            }
            self.open_stream(command).await?;
        }
        Ok(())
    }

    async fn open_stream(&mut self, command: Command) -> Result<(), Error> {
        let Command::Request {
            request,
            scheme,
            authority,
            body_done,
            respond,
            protocol,
            keep_open,
            verbatim,
        } = command
        else {
            return Ok(());
        };
        if respond.is_closed() {
            return Ok(());
        }
        let stream_id = self.next_stream_id;
        if stream_id == 0 || stream_id >= 0x7FFF_FFFF {
            self.closed = true;
            self.shared.closed.store(true, Ordering::Release);
            let _ = respond.send(Err(Error::Protocol("stream ID exhausted".into())));
            return Ok(());
        }
        self.next_stream_id += 2;

        if !verbatim
            && let Some(host) = request.headers().get(crate::http_types::header::HOST)
            && !host
                .to_str()
                .is_ok_and(|host| host.eq_ignore_ascii_case(authority.as_str()))
        {
            let _ = respond.send(Err(Error::Protocol(
                "the `Host` header cannot differ from `:authority` over HTTP/2".into(),
            )));
            return Ok(());
        }

        let path = request.uri().path_and_query().unwrap_or("/");
        let method = request.method().as_str().as_bytes();
        let is_connect = request.method() == Method::CONNECT && protocol.is_none();
        let body_len = request.body().len();
        let content_length = body_len.filter(|length| *length > 0).map(|length| length.to_string());
        let mut fields: SmallVec<(&[u8], &[u8]), 12> = SmallVec::new();
        fields.push((b":method", method));
        if is_connect {
            fields.push((b":authority", authority.as_bytes()));
        } else {
            fields.push((b":scheme", scheme.as_bytes()));
            fields.push((b":authority", authority.as_bytes()));
            fields.push((b":path", path.as_bytes()));
        }
        if let Some(protocol) = protocol.as_deref() {
            fields.push((b":protocol", protocol.as_bytes()));
        }
        let body_bytes = request.body().as_bytes().map(Bytes::copy_from_slice);
        let body_is_stream = body_bytes.is_none();
        let head_request = request.method() == Method::HEAD;
        for (name, value) in request.headers() {
            let name = name.as_str();
            if name.starts_with(':') {
                continue;
            }
            if !verbatim
                && matches!(
                    name,
                    "host"
                        | "connection"
                        | "proxy-connection"
                        | "keep-alive"
                        | "transfer-encoding"
                        | "upgrade"
                        | "expect"
                        | "content-length"
                )
            {
                continue;
            }
            fields.push((name.as_bytes(), value.as_bytes()));
        }
        if !verbatim && let Some(content_length) = content_length.as_deref() {
            fields.push((b"content-length", content_length.as_bytes()));
        }
        if fields.len() > DEFAULT_MAX_HEADER_FIELDS {
            let _ = respond.send(Err(Error::TooManyHeaders {
                limit: DEFAULT_MAX_HEADER_FIELDS,
            }));
            return Ok(());
        }
        let block = HpackEncoder::new().encode(&fields);
        drop(fields);
        if block.len() > DEFAULT_MAX_HEADER_BLOCK {
            let _ = respond.send(Err(Error::HeaderTooLarge {
                limit: DEFAULT_MAX_HEADER_BLOCK,
            }));
            return Ok(());
        }
        let end_stream = !body_is_stream && body_bytes.as_ref().is_none_or(Bytes::is_empty) && !keep_open;
        let frames = frame::encode_header_block(stream_id, end_stream, &block, self.peer.max_frame_size as usize);
        for frame in frames {
            self.write_owned(frame.freeze()).await?;
        }
        self.flush().await?;
        self.extend_conn_window().await?;

        let (_, body) = (*request).into_parts();
        let mut stream = StreamState {
            respond: Some(respond),
            body_tx: None,
            terminal: Arc::new(Mutex::new(None)),
            write_queue: VecDeque::new(),
            body_rx: None,
            pending_body: VecDeque::new(),
            pending_body_bytes: 0,
            write_fin: !keep_open && !body_is_stream,
            end_sent: end_stream,
            body_done: body_done.clone(),
            send_window: self.peer.initial_window_size as i64,
            recv_window: LOCAL_INITIAL_WINDOW_SIZE as i64,
            headers_received: false,
            end_received: false,
            no_body: false,
            head_request,
            close_after: verbatim,
            declared: None,
            received: 0,
            credited: 0,
            informational: 0,
        };
        if let Some(body) = body_bytes
            && !body.is_empty()
        {
            stream.write_queue.push_back(body);
        }
        if body_is_stream {
            let (body_tx, body_rx) = mpsc::channel(1);
            stream.body_rx = Some(body_rx);
            let notify = self.shared.body_notify.clone();
            tokio::spawn(async move {
                let mut body = body;
                while let Some(chunk) = body.next().await {
                    if body_tx.send(chunk.map_err(Error::Io)).await.is_err() {
                        break;
                    }
                    notify.notify_one();
                }
            });
        } else {
            // The request is now owned by the encoder. Start the headers timeout
            // even if the peer has not opened a flow-control window yet; otherwise
            // a malicious SETTINGS frame could suppress the timeout forever.
            body_done.notify_one();
        }
        self.streams.insert(stream_id, stream);
        self.pump_request_bodies().await
    }

    async fn push_data(&mut self, stream_id: u32, data: Bytes, fin: bool) -> Result<(), Error> {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return Err(Error::Closed);
        };
        let queued: usize = stream.write_queue.iter().map(Bytes::len).sum();
        if queued + data.len() > MAX_WEBSOCKET_WRITE_QUEUE {
            let message = "WebSocket send queue exceeded 1 MiB";
            self.fail_stream(stream_id, Error::Protocol(message.into()));
            let reset = frame::rst_stream_bytes(stream_id, ERROR_CANCEL);
            let _ = self.write(&reset).await;
            let _ = self.flush().await;
            return Err(Error::Protocol(message.into()));
        }
        if !data.is_empty() {
            stream.write_queue.push_back(data);
        }
        if fin {
            stream.write_fin = true;
        }
        self.flush_bodies().await
    }

    async fn reset_stream(&mut self, stream_id: u32, code: u32) {
        if self.take_stream(stream_id).is_some() {
            let frame = frame::rst_stream_bytes(stream_id, code);
            let _ = self.write(&frame).await;
            let _ = self.flush().await;
        }
    }

    #[allow(clippy::while_let_loop)]
    async fn pump_request_bodies(&mut self) -> Result<(), Error> {
        let ids: SmallVec<u32, 8> = self
            .streams
            .iter()
            .filter(|(_, stream)| stream.body_rx.is_some())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            loop {
                let Some(stream) = self.streams.get(&id) else {
                    break;
                };
                if !stream.write_queue.is_empty() || stream.send_window <= 0 || self.conn_send_window <= 0 {
                    break;
                }
                let Some(rx) = self.streams.get_mut(&id).and_then(|stream| stream.body_rx.as_mut()) else {
                    break;
                };
                match rx.try_recv() {
                    Ok(Ok(chunk)) => {
                        self.streams
                            .get_mut(&id)
                            .expect("stream exists")
                            .write_queue
                            .push_back(chunk);
                    }
                    Ok(Err(error)) => {
                        self.fail_stream(id, error);
                        self.reset_stream(id, ERROR_CANCEL).await;
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        let stream = self.streams.get_mut(&id).expect("stream exists");
                        stream.body_rx = None;
                        stream.write_fin = true;
                        break;
                    }
                }
            }
        }
        self.flush_bodies().await?;
        let more = self
            .streams
            .values()
            .any(|stream| stream.body_rx.is_some() && stream.write_queue.is_empty() && stream.send_window > 0)
            && self.conn_send_window > 0;
        if more {
            self.shared.body_notify.notify_one();
        }
        Ok(())
    }

    #[allow(clippy::while_let_loop)]
    async fn flush_bodies(&mut self) -> Result<(), Error> {
        let ids: SmallVec<u32, 8> = self
            .streams
            .iter()
            .filter(|(_, stream)| !stream.end_sent && (!stream.write_queue.is_empty() || stream.write_fin))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            loop {
                let Some(stream) = self.streams.get(&id) else {
                    break;
                };
                if stream.end_sent {
                    break;
                }
                if stream.write_queue.is_empty() {
                    if stream.write_fin {
                        let header = frame::data_header(id, true, 0);
                        self.write(&header).await?;
                        if let Some(stream) = self.streams.get_mut(&id) {
                            stream.end_sent = true;
                            stream.body_done.notify_one();
                        }
                        self.maybe_remove_stream(id);
                    }
                    break;
                }
                let front_len = stream.write_queue.front().map(Bytes::len).unwrap_or(0);
                let take = front_len
                    .min(self.peer.max_frame_size as usize)
                    .min(self.conn_send_window.max(0) as usize)
                    .min(stream.send_window.max(0) as usize);
                if take == 0 {
                    break;
                }
                let last = stream.write_fin && stream.write_queue.len() == 1 && take == front_len;
                let chunk = stream.write_queue.front().expect("queue is non-empty").slice(..take);
                let header = frame::data_header(id, last, chunk.len());
                self.write_data(header, chunk).await?;
                self.conn_send_window -= take as i64;
                if let Some(stream) = self.streams.get_mut(&id) {
                    stream.send_window -= take as i64;
                    if take == front_len {
                        stream.write_queue.pop_front();
                    } else if let Some(front) = stream.write_queue.front_mut() {
                        front.advance(take);
                    }
                    if last {
                        stream.end_sent = true;
                        stream.body_done.notify_one();
                    }
                }
                if last {
                    self.maybe_remove_stream(id);
                }
            }
        }
        self.flush().await
    }

    /// Raises the connection receive window once, after the first request
    /// headers have been written so peers that expect the request to start
    /// immediately still see the HEADERS frame first.
    async fn extend_conn_window(&mut self) -> Result<(), Error> {
        if self.conn_window_extended {
            return Ok(());
        }
        self.conn_window_extended = true;
        let increment = (CONNECTION_RECV_WINDOW - self.conn_recv_window).max(0) as u32;
        if increment > 0 {
            self.write(&frame::window_update_bytes(0, increment)).await?;
            self.conn_recv_window = self.conn_recv_window.saturating_add(i64::from(increment));
        }
        Ok(())
    }

    /// Credits flow-control windows for bytes the application actually
    /// consumed. Unlike the old auto-credit behavior this provides real
    /// backpressure and avoids resetting a merely slow consumer.
    async fn on_body_consumed(&mut self, stream_id: u32, consumed: usize) -> Result<(), Error> {
        if consumed == 0 {
            return Ok(());
        }
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return Ok(());
        };
        let credit = stream.received.saturating_sub(stream.credited).min(consumed as u64);
        if credit == 0 {
            return Ok(());
        }
        stream.credited = stream.credited.saturating_add(credit);
        stream.recv_window = stream.recv_window.saturating_add(credit as i64);
        self.conn_recv_window = self.conn_recv_window.saturating_add(credit as i64);
        let update = frame::window_update_bytes(stream_id, credit as u32);
        self.write(&update).await?;
        let update = frame::window_update_bytes(0, credit as u32);
        self.write(&update).await?;
        self.flush().await?;
        self.maybe_remove_stream(stream_id);
        Ok(())
    }

    async fn flush_conn_credit(&mut self) -> Result<(), Error> {
        while self.pending_conn_credit > 0 {
            let take = self.pending_conn_credit.min(0x7FFF_FFFF) as u32;
            let update = frame::window_update_bytes(0, take);
            self.write(&update).await?;
            self.pending_conn_credit -= u64::from(take);
        }
        Ok(())
    }

    /// Moves buffered DATA into the body channel while it has capacity.
    fn drain_pending(&mut self, stream_id: u32) {
        loop {
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                return;
            };
            let Some(front) = stream.pending_body.front() else {
                if stream.end_received {
                    stream.body_tx.take();
                }
                break;
            };
            let Some(body_tx) = stream.body_tx.as_ref() else {
                let discarded = stream.pending_body_bytes;
                stream.pending_body.clear();
                stream.pending_body_bytes = 0;
                self.buffered_body_bytes = self.buffered_body_bytes.saturating_sub(discarded);
                break;
            };
            let chunk = front.clone();
            let len = chunk.len();
            match body_tx.try_send(Ok(chunk)) {
                Ok(()) => {
                    let stream = self
                        .streams
                        .get_mut(&stream_id)
                        .expect("stream still exists while draining");
                    stream.pending_body.pop_front();
                    stream.pending_body_bytes = stream.pending_body_bytes.saturating_sub(len);
                    self.buffered_body_bytes = self.buffered_body_bytes.saturating_sub(len);
                }
                Err(mpsc::error::TrySendError::Full(_)) => break,
                Err(mpsc::error::TrySendError::Closed(_)) => return,
            }
        }
        self.maybe_remove_stream(stream_id);
    }

    fn drain_pending_bodies(&mut self) {
        let ids: SmallVec<u32, 8> = self
            .streams
            .iter()
            .filter(|(_, stream)| !stream.pending_body.is_empty())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.drain_pending(id);
        }
    }

    /// Cancels streams whose body or response consumer disappeared, and removes
    /// streams where both sides are done. This is the safety net for a client
    /// future dropped before response headers arrive.
    async fn sweep(&mut self) -> Result<(), Error> {
        if (self.decoder.buffered() > 0 || self.header_assembly.is_some())
            && self.last_read.elapsed() > FRAME_READ_TIMEOUT
        {
            return self
                .connection_error_code(Error::Protocol("HTTP/2 frame made no progress".into()), ERROR_ENHANCE_YOUR_CALM)
                .await;
        }
        let mut cancel: SmallVec<u32, 8> = SmallVec::new();
        let mut done: SmallVec<u32, 8> = SmallVec::new();
        for (id, stream) in &self.streams {
            if stream.respond.as_ref().is_some_and(|respond| respond.is_closed())
                || stream.body_tx.as_ref().is_some_and(|body| body.is_closed())
            {
                cancel.push(*id);
            } else if stream.end_sent && stream.end_received {
                done.push(*id);
            }
        }
        for id in done {
            self.maybe_remove_stream(id);
        }
        for id in cancel {
            self.cancel_stream(id).await?;
        }
        Ok(())
    }

    async fn handle_frame(&mut self, frame: Frame) -> Result<(), Error> {
        // RFC 9113 §3.4: the server connection preface is a SETTINGS frame and
        // it MUST be the first frame the server sends.
        if !self.peer_settings_seen {
            match &frame {
                Frame::Settings {
                    ack: false, ..
                } => self.peer_settings_seen = true,
                _ => {
                    return self
                        .connection_error(Error::Protocol("server did not start with SETTINGS".into()))
                        .await;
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
            Frame::Ping {
                ..
            }
            | Frame::Settings {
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
            | Frame::Unknown {
                ..
            } => true,
            Frame::Continuation {
                ..
            } => false,
            Frame::PushPromise {
                ..
            } => false,
            Frame::GoAway {
                ..
            } => true,
        };
        if cheap {
            self.cheap_frames = self.cheap_frames.saturating_add(1);
            if self.cheap_frames > MAX_CHEAP_FRAMES {
                return self
                    .connection_error_code(
                        Error::Protocol("too many control/empty frames".into()),
                        ERROR_ENHANCE_YOUR_CALM,
                    )
                    .await;
            }
        } else {
            self.cheap_frames = 0;
        }

        if let Some(assembly) = &self.header_assembly {
            match &frame {
                Frame::Continuation {
                    stream_id, ..
                } if *stream_id == assembly.stream_id => {}
                _ => {
                    return self
                        .connection_error(Error::Protocol("frame interleaved with a header block".into()))
                        .await;
                }
            }
        } else if matches!(frame, Frame::Continuation { .. }) {
            return self
                .connection_error(Error::Protocol("CONTINUATION without HEADERS".into()))
                .await;
        }
        match frame {
            Frame::Data {
                stream_id,
                end_stream,
                data,
                flow_len,
            } => self.handle_data(stream_id, end_stream, data, flow_len).await,
            Frame::Headers {
                stream_id,
                end_stream,
                end_headers,
                fragment,
            } => self.handle_headers(stream_id, end_stream, end_headers, fragment).await,
            Frame::Continuation {
                stream_id,
                end_headers,
                fragment,
            } => self.handle_continuation(stream_id, end_headers, fragment).await,
            Frame::RstStream {
                stream_id,
                error_code,
            } => {
                if stream_id.is_multiple_of(2) || stream_id >= self.next_stream_id {
                    return self
                        .connection_error(Error::Protocol("RST_STREAM on an idle stream".into()))
                        .await;
                }
                let error = if error_code == ERROR_REFUSED_STREAM {
                    Error::RefusedStream(stream_id)
                } else {
                    Error::StreamReset {
                        stream_id,
                        error_code,
                    }
                };
                self.fail_stream(stream_id, error);
                Ok(())
            }
            Frame::Settings {
                ack,
                settings,
            } => self.handle_settings(ack, settings).await,
            Frame::Ping {
                ack,
                data,
            } => {
                if !ack {
                    let frame = frame::ping_bytes(true, data);
                    if let Err(error) = self.write_control(frame).await {
                        return self.connection_error(error).await;
                    }
                }
                Ok(())
            }
            Frame::GoAway {
                last_stream_id,
                error_code,
                ..
            } => {
                if let Some(previous) = self.goaway
                    && last_stream_id > previous
                {
                    return self
                        .connection_error(Error::Protocol("GOAWAY last stream ID increased".into()))
                        .await;
                }
                self.goaway = Some(last_stream_id);
                // New requests must use a fresh connection.
                self.shared.closed.store(true, Ordering::Release);
                let ids: SmallVec<u32, 8> = self.streams.keys().copied().filter(|id| *id > last_stream_id).collect();
                for id in ids {
                    self.fail_stream(
                        id,
                        Error::GoAway {
                            last_stream_id,
                            error_code,
                        },
                    );
                }
                while let Some(command) = self.pending.pop_front() {
                    if let Command::Request {
                        respond, ..
                    } = command
                    {
                        let _ = respond.send(Err(Error::GoAway {
                            last_stream_id,
                            error_code,
                        }));
                    }
                }
                if self.streams.is_empty() {
                    self.closed = true;
                }
                Ok(())
            }
            Frame::WindowUpdate {
                stream_id,
                increment,
            } => self.handle_window_update(stream_id, increment).await,
            Frame::PushPromise {
                ..
            } => {
                self.connection_error(Error::Protocol("unexpected PUSH_PROMISE".into()))
                    .await
            }
            Frame::Priority {
                ..
            }
            | Frame::Unknown {
                ..
            } => Ok(()),
        }
    }

    async fn handle_settings(&mut self, ack: bool, settings: Vec<(u16, u32)>) -> Result<(), Error> {
        if ack {
            return Ok(());
        }
        let previous = self.peer;
        if settings.iter().any(|(id, _)| *id == 0x02) {
            return self
                .connection_error(Error::Protocol("server sent SETTINGS_ENABLE_PUSH".into()))
                .await;
        }
        if let Err(error) = self.peer.apply(&settings) {
            return self.connection_error(error).await;
        }
        self.shared.settings_received.store(true, Ordering::Release);
        self.shared
            .enable_connect_protocol
            .store(self.peer.enable_connect_protocol, Ordering::Release);
        self.shared.settings_notify.notify_waiters();
        if previous.initial_window_size != self.peer.initial_window_size {
            let delta = self.peer.initial_window_size as i64 - previous.initial_window_size as i64;
            for stream in self.streams.values_mut() {
                stream.send_window += delta;
                if stream.send_window > 0x7FFF_FFFF {
                    return self
                        .connection_error_code(
                            Error::FlowControl("stream send window overflow".into()),
                            ERROR_FLOW_CONTROL,
                        )
                        .await;
                }
            }
        }
        self.shared
            .max_streams
            .store(self.peer.max_concurrent_streams as usize, Ordering::Release);
        self.shared.changed.notify_waiters();
        let ack = frame::settings_ack_bytes();
        if let Err(error) = self.write_control(ack).await {
            return self.connection_error(error).await;
        }
        self.dispatch_pending().await?;
        self.pump_request_bodies().await
    }

    async fn handle_window_update(&mut self, stream_id: u32, increment: u32) -> Result<(), Error> {
        if increment == 0 {
            if stream_id == 0 {
                return self
                    .connection_error(Error::Protocol("zero connection WINDOW_UPDATE".into()))
                    .await;
            }
            if self.streams.contains_key(&stream_id) {
                return self
                    .fail_stream_local(stream_id, Error::Protocol("zero stream WINDOW_UPDATE".into()), ERROR_PROTOCOL)
                    .await;
            }
            if stream_id >= self.next_stream_id || stream_id.is_multiple_of(2) {
                return self
                    .connection_error(Error::Protocol("WINDOW_UPDATE on an idle stream".into()))
                    .await;
            }
            return Ok(());
        }
        if stream_id == 0 {
            self.conn_send_window += increment as i64;
            if self.conn_send_window > 0x7FFF_FFFF {
                return self
                    .connection_error_code(
                        Error::FlowControl("connection send window overflow".into()),
                        ERROR_FLOW_CONTROL,
                    )
                    .await;
            }
        } else if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.send_window += increment as i64;
            if stream.send_window > 0x7FFF_FFFF {
                return self
                    .fail_stream_local(
                        stream_id,
                        Error::FlowControl("stream send window overflow".into()),
                        ERROR_FLOW_CONTROL,
                    )
                    .await;
            }
        } else if stream_id >= self.next_stream_id || stream_id.is_multiple_of(2) {
            return self
                .connection_error(Error::Protocol("WINDOW_UPDATE on an idle stream".into()))
                .await;
        }
        self.pump_request_bodies().await
    }

    async fn handle_data(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        data: Bytes,
        flow_len: usize,
    ) -> Result<(), Error> {
        let Some(stream) = self.streams.get(&stream_id) else {
            // RFC 9113 §5.1: DATA on an idle stream is a connection error. For
            // a closed client-initiated stream the bytes must still be
            // accounted against the connection window, even though they are
            // ignored.
            if stream_id.is_multiple_of(2) || stream_id >= self.next_stream_id {
                return self
                    .connection_error(Error::Protocol("DATA on an idle stream".into()))
                    .await;
            }
            if flow_len as i64 > self.conn_recv_window {
                return self
                    .connection_error_code(
                        Error::FlowControl("connection receive window underflow".into()),
                        ERROR_FLOW_CONTROL,
                    )
                    .await;
            }
            self.conn_recv_window -= flow_len as i64;
            self.conn_recv_window += flow_len as i64;
            if flow_len > 0 {
                let update = frame::window_update_bytes(0, flow_len as u32);
                self.write(&update).await?;
                self.flush().await?;
            }
            return Ok(());
        };
        if !stream.headers_received {
            return self
                .connection_error(Error::Protocol("DATA before response HEADERS".into()))
                .await;
        }
        if stream.recv_window < flow_len as i64 || self.conn_recv_window < flow_len as i64 {
            return self
                .connection_error_code(Error::FlowControl("receive window underflow".into()), ERROR_FLOW_CONTROL)
                .await;
        }

        let no_body = stream.no_body;
        let body_closed = stream.body_tx.as_ref().is_some_and(|body| body.is_closed());
        let after_end = stream.end_received && !data.is_empty();
        let too_large = stream.pending_body_bytes.saturating_add(data.len()) > MAX_BUFFERED_BODY;
        let discard = (no_body && !data.is_empty()) || body_closed || after_end || too_large;

        // Account for the bytes on the connection and stream windows before
        // deciding what to do with the payload.
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.recv_window -= flow_len as i64;
        }
        self.conn_recv_window -= flow_len as i64;

        if discard {
            let (error, code) = if after_end {
                (Error::Protocol("DATA after END_STREAM".into()), ERROR_PROTOCOL)
            } else if too_large {
                (
                    Error::Protocol("response body exceeded the buffered limit".into()),
                    ERROR_CANCEL,
                )
            } else {
                (Error::Protocol("response body rejected".into()), ERROR_CANCEL)
            };
            self.fail_stream(stream_id, error);
            self.conn_recv_window += flow_len as i64;
            if flow_len > 0 {
                let update = frame::window_update_bytes(0, flow_len as u32);
                self.write(&update).await?;
            }
            let reset = frame::rst_stream_bytes(stream_id, code);
            self.write(&reset).await?;
            self.flush().await?;
            return Ok(());
        }

        if let Some(stream) = self.streams.get_mut(&stream_id)
            && !stream.no_body
        {
            stream.received = stream.received.saturating_add(data.len() as u64);
            if stream.declared.is_some_and(|declared| stream.received > declared) {
                return self
                    .fail_stream_local(
                        stream_id,
                        Error::Protocol("response body exceeds Content-Length".into()),
                        ERROR_PROTOCOL,
                    )
                    .await;
            }
        }

        if !data.is_empty() {
            if self.buffered_body_bytes.saturating_add(data.len()) > MAX_BUFFERED_BODY_TOTAL {
                return self
                    .connection_error_code(
                        Error::Protocol("too much buffered response body".into()),
                        ERROR_ENHANCE_YOUR_CALM,
                    )
                    .await;
            }
            let stream = self.streams.get_mut(&stream_id).expect("stream checked at entry");
            let queued = match stream.body_tx.as_ref() {
                Some(body_tx) => match body_tx.try_send(Ok(data.clone())) {
                    Ok(()) => true,
                    Err(mpsc::error::TrySendError::Full(_)) => false,
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        // The sweep will remove the stream; dropping the data is
                        // safe because the consumer is gone.
                        true
                    }
                },
                None => false,
            };
            if !queued {
                let len = data.len();
                stream.pending_body_bytes = stream.pending_body_bytes.saturating_add(len);
                stream.pending_body.push_back(data);
                self.buffered_body_bytes = self.buffered_body_bytes.saturating_add(len);
            }
        }

        if end_stream {
            let mismatch = self.streams.get(&stream_id).is_some_and(|stream| {
                !stream.no_body && stream.declared.is_some_and(|declared| stream.received != declared)
            });
            if mismatch {
                return self
                    .fail_stream_local(
                        stream_id,
                        Error::Protocol("response body does not match Content-Length".into()),
                        ERROR_PROTOCOL,
                    )
                    .await;
            }
            if let Some(stream) = self.streams.get_mut(&stream_id) {
                stream.end_received = true;
                if stream.pending_body.is_empty() {
                    stream.body_tx.take();
                }
            }
            self.maybe_remove_stream(stream_id);
        }
        self.flush().await
    }

    async fn handle_headers(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        end_headers: bool,
        fragment: Bytes,
    ) -> Result<(), Error> {
        if !end_headers {
            if fragment.len() > DEFAULT_MAX_HEADER_BLOCK {
                return self
                    .connection_error_code(
                        Error::HeaderTooLarge {
                            limit: DEFAULT_MAX_HEADER_BLOCK,
                        },
                        ERROR_ENHANCE_YOUR_CALM,
                    )
                    .await;
            }
            self.header_assembly = Some(HeaderAssembly {
                stream_id,
                block: BytesMut::from(&fragment[..]),
                end_stream,
                continuation_frames: 0,
            });
            return Ok(());
        }
        self.process_header_block(stream_id, &fragment, end_stream).await
    }

    async fn handle_continuation(&mut self, stream_id: u32, end_headers: bool, fragment: Bytes) -> Result<(), Error> {
        let Some(mut assembly) = self.header_assembly.take() else {
            return self
                .connection_error(Error::Protocol("CONTINUATION without HEADERS".into()))
                .await;
        };
        if assembly.stream_id != stream_id {
            return self
                .connection_error(Error::Protocol("CONTINUATION on the wrong stream".into()))
                .await;
        }
        assembly.continuation_frames += 1;
        if assembly.continuation_frames > MAX_CONTINUATION_FRAMES {
            return self
                .connection_error_code(Error::Protocol("too many CONTINUATION frames".into()), ERROR_ENHANCE_YOUR_CALM)
                .await;
        }
        if assembly.block.len() + fragment.len() > DEFAULT_MAX_HEADER_BLOCK {
            // The block cannot be decoded completely, so the HPACK context
            // would be lost. Close the connection rather than silently
            // desynchronizing later response blocks.
            return self
                .connection_error_code(
                    Error::HeaderTooLarge {
                        limit: DEFAULT_MAX_HEADER_BLOCK,
                    },
                    ERROR_ENHANCE_YOUR_CALM,
                )
                .await;
        }
        assembly.block.extend_from_slice(&fragment);
        if !end_headers {
            self.header_assembly = Some(assembly);
            return Ok(());
        }
        let block = assembly.block;
        let end_stream = assembly.end_stream;
        self.process_header_block(stream_id, &block, end_stream).await
    }

    /// Processes a complete field section.
    ///
    /// A header block that arrives for a stream the client already closed is
    /// still parsed for HPACK state. Dropping it would desynchronize the
    /// connection-wide dynamic table (RFC 7540 §6.8).
    async fn process_header_block(&mut self, stream_id: u32, block: &[u8], end_stream: bool) -> Result<(), Error> {
        let Some(exists) = self.streams.get(&stream_id).map(|stream| stream.headers_received) else {
            // Client-initiated odd streams below `next_stream_id` are closed
            // or cancelled; parse the block only to advance HPACK state.
            if !stream_id.is_multiple_of(2) && stream_id < self.next_stream_id {
                return match self.hpack.decode_discard(block) {
                    Ok(()) => Ok(()),
                    Err(error) => self.connection_error_code(Error::Hpack(error), ERROR_COMPRESSION).await,
                };
            }
            return self
                .connection_error(Error::Protocol("HEADERS on an idle stream".into()))
                .await;
        };

        if exists {
            // Trailers: no pseudo-headers and they must end the stream.
            if self.streams.get(&stream_id).is_some_and(|stream| stream.end_received) {
                return self
                    .fail_stream_local(stream_id, Error::Protocol("HEADERS after END_STREAM".into()), ERROR_PROTOCOL)
                    .await;
            }
            if !end_stream {
                return self
                    .fail_stream_local(stream_id, Error::Protocol("trailers without END_STREAM".into()), ERROR_PROTOCOL)
                    .await;
            }
            if let Err(error) = self.hpack.decode_trailers(block) {
                return if error.is_fatal() {
                    self.connection_error_code(Error::Hpack(error), ERROR_COMPRESSION).await
                } else {
                    self.fail_stream_local(stream_id, Error::Hpack(error), ERROR_PROTOCOL)
                        .await
                };
            }
            if let Some(stream) = self.streams.get_mut(&stream_id) {
                stream.end_received = true;
                if stream.pending_body.is_empty() {
                    stream.body_tx.take();
                }
            }
            self.maybe_remove_stream(stream_id);
            return Ok(());
        }

        let (status, headers) = match self.hpack.decode_response(block) {
            Ok(value) => value,
            Err(error) => {
                if error.is_fatal() {
                    let code = match error {
                        super::hpack::HpackError::HeaderTooLarge {
                            ..
                        }
                        | super::hpack::HpackError::TooManyFields {
                            ..
                        } => ERROR_ENHANCE_YOUR_CALM,
                        _ => ERROR_COMPRESSION,
                    };
                    return self.connection_error_code(Error::Hpack(error), code).await;
                }
                return self
                    .fail_stream_local(stream_id, Error::Hpack(error), ERROR_PROTOCOL)
                    .await;
            }
        };

        let Some(stream) = self.streams.get_mut(&stream_id) else {
            return Ok(());
        };
        if status == StatusCode::SWITCHING_PROTOCOLS {
            return self
                .fail_stream_local(stream_id, Error::Protocol("101 response over HTTP/2".into()), ERROR_PROTOCOL)
                .await;
        }
        if status.is_informational() {
            stream.informational += 1;
            if stream.informational > 16 {
                return self
                    .fail_stream_local(
                        stream_id,
                        Error::Protocol("too many informational responses".into()),
                        ERROR_PROTOCOL,
                    )
                    .await;
            }
            if end_stream {
                return self
                    .fail_stream_local(
                        stream_id,
                        Error::Protocol("informational response ended the stream".into()),
                        ERROR_PROTOCOL,
                    )
                    .await;
            }
            return Ok(());
        }

        let content_length = match parse_content_length(&headers) {
            Ok(value) => value,
            Err(error) => {
                return self.fail_stream_local(stream_id, error, ERROR_PROTOCOL).await;
            }
        };
        stream.declared = content_length;
        let no_body = stream.head_request || status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED;
        let (body_tx, body_rx) = if no_body || end_stream {
            let (_tx, rx) = mpsc::channel(1);
            (None, rx)
        } else {
            let (tx, rx) = mpsc::channel(BODY_CHANNEL_CAPACITY);
            (Some(tx), rx)
        };

        let Some(respond) = stream.respond.take() else {
            return self
                .fail_stream_local(stream_id, Error::Protocol("duplicate response headers".into()), ERROR_PROTOCOL)
                .await;
        };
        let response = IncomingResponse {
            parts: ResponseParts {
                status,
                version: Version::HTTP_2,
                headers,
                extensions: Extensions::new(),
            },
            body: IncomingBody::new(
                body_rx,
                if no_body { None } else { content_length },
                self.shared.cancel_tx.clone(),
                self.shared.drain_tx.clone(),
                stream.terminal.clone(),
                stream_id,
            ),
        };
        stream.headers_received = true;
        stream.no_body = no_body;
        stream.body_tx = body_tx;
        if end_stream {
            stream.end_received = true;
            stream.body_tx.take();
        }
        if respond.send(Ok((response, stream_id))).is_err() {
            return self.fail_stream_local(stream_id, Error::Cancelled, ERROR_CANCEL).await;
        }
        if end_stream {
            self.maybe_remove_stream(stream_id);
        }
        Ok(())
    }

    async fn cancel_stream(&mut self, stream_id: u32) -> Result<(), Error> {
        let close_after = self.streams.get(&stream_id).is_some_and(|stream| stream.close_after);
        // Do not discard an in-progress header block: if CONTINUATION frames
        // arrive after the cancellation they still must advance HPACK state.
        if self.take_stream(stream_id).is_some() {
            let reset = frame::rst_stream_bytes(stream_id, ERROR_CANCEL);
            self.write(&reset).await?;
            self.flush().await?;
        }
        if close_after {
            self.closed = true;
        }
        Ok(())
    }

    fn take_stream(&mut self, stream_id: u32) -> Option<StreamState> {
        let stream = self.streams.remove(&stream_id)?;
        self.buffered_body_bytes = self.buffered_body_bytes.saturating_sub(stream.pending_body_bytes);
        let unread = stream.received.saturating_sub(stream.credited);
        if unread > 0 {
            self.conn_recv_window = self.conn_recv_window.saturating_add(unread as i64);
            self.pending_conn_credit = self.pending_conn_credit.saturating_add(unread);
        }
        Some(stream)
    }

    fn maybe_remove_stream(&mut self, stream_id: u32) {
        let remove = self.streams.get(&stream_id).is_some_and(|stream| {
            stream.end_sent
                && stream.end_received
                && stream.pending_body.is_empty()
                && stream.body_tx.is_none()
                && stream.received <= stream.credited
        });
        if remove {
            let close_after = self.streams.get(&stream_id).is_some_and(|stream| stream.close_after);
            self.take_stream(stream_id);
            if close_after {
                self.closed = true;
            }
        }
    }

    fn fail_stream(&mut self, stream_id: u32, error: Error) {
        let Some(mut stream) = self.take_stream(stream_id) else {
            return;
        };
        if stream.close_after {
            self.closed = true;
        }
        if let Some(respond) = stream.respond.take() {
            let _ = respond.send(Err(error));
        } else if stream.body_tx.is_some() {
            // `mpsc::Sender::try_send` can fail when the body channel is full.
            // Store the terminal error on the body instead so a truncated body
            // can never look like a successful EOF.
            *stream.terminal.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error);
        }
        // Dropping the sender closes the channel after any already-buffered
        // chunks; `IncomingBody` then reports the terminal error.
        stream.body_tx.take();
    }

    /// Fails one stream and tells the peer with RST_STREAM.
    ///
    /// A stream error that stays local (malformed response, Content-Length
    /// mismatch, an abandoned response future) must send RST_STREAM so the
    /// peer stops sending and releases its stream state.
    async fn fail_stream_local(&mut self, stream_id: u32, error: Error, code: u32) -> Result<(), Error> {
        let existed = self.streams.contains_key(&stream_id);
        self.fail_stream(stream_id, error);
        if existed {
            let reset = frame::rst_stream_bytes(stream_id, code);
            self.write(&reset).await?;
            self.flush().await?;
        }
        Ok(())
    }

    fn fail_all(&mut self, _error: Error) {
        let ids: SmallVec<u32, 8> = self.streams.keys().copied().collect();
        for id in ids {
            self.fail_stream(id, Error::Closed);
        }
        while let Some(command) = self.pending.pop_front() {
            if let Command::Request {
                respond, ..
            } = command
            {
                let _ = respond.send(Err(Error::Closed));
            }
        }
    }

    async fn connection_error(&mut self, error: Error) -> Result<(), Error> {
        self.connection_error_code(error, ERROR_PROTOCOL).await
    }

    async fn connection_error_code(&mut self, error: Error, code: u32) -> Result<(), Error> {
        if !self.closed {
            self.closed = true;
            let last = self.streams.keys().copied().max().unwrap_or(0);
            let frame = frame::encode_goaway(last, code, error.to_string().as_bytes());
            let _ = self.write_owned(frame.freeze()).await;
            let _ = self.flush().await;
        }
        Err(error)
    }

    async fn write(&mut self, bytes: impl AsRef<[u8]>) -> Result<(), Error> {
        self.out_tx
            .send(outbound(bytes.as_ref()))
            .await
            .map_err(|_| Error::Closed)
    }

    /// Queues a small control frame without letting a peer that refuses to read
    /// acknowledgements block the read loop indefinitely.
    async fn write_control(&mut self, bytes: impl AsRef<[u8]>) -> Result<(), Error> {
        let mut frame = outbound(bytes.as_ref());
        match self.out_tx.try_send(frame) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(returned)) => {
                frame = returned;
                match tokio::time::timeout(CONTROL_QUEUE_TIMEOUT, self.out_tx.send(frame)).await {
                    Ok(Ok(())) => {}
                    _ => {
                        self.closed = true;
                        return Err(Error::Protocol("HTTP/2 outbound queue full".into()));
                    }
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.closed = true;
                return Err(Error::Closed);
            }
        }
        match self.out_tx.try_send(Outbound::Flush) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.closed = true;
                Err(Error::Protocol("HTTP/2 outbound queue full".into()))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.closed = true;
                Err(Error::Closed)
            }
        }
    }

    async fn write_owned(&mut self, bytes: Bytes) -> Result<(), Error> {
        self.out_tx
            .send(Outbound::Bytes(bytes))
            .await
            .map_err(|_| Error::Closed)
    }

    async fn write_data(&mut self, header: [u8; 9], data: Bytes) -> Result<(), Error> {
        self.out_tx
            .send(Outbound::Data {
                header,
                data,
            })
            .await
            .map_err(|_| Error::Closed)
    }

    async fn flush(&mut self) -> Result<(), Error> {
        self.out_tx.send(Outbound::Flush).await.map_err(|_| Error::Closed)
    }
}

fn parse_content_length(headers: &HeaderMap) -> Result<Option<u64>, Error> {
    let mut value = None;
    for header in headers.get_all(crate::http_types::header::CONTENT_LENGTH).iter() {
        let header = header
            .to_str()
            .map_err(|_| Error::Protocol("invalid Content-Length encoding".into()))?;
        for part in header.split(',').map(str::trim) {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(Error::Protocol("invalid Content-Length".into()));
            }
            let parsed = part
                .parse::<u64>()
                .map_err(|_| Error::Protocol("invalid Content-Length".into()))?;
            match value {
                None => value = Some(parsed),
                Some(existing) if existing == parsed => {}
                Some(_) => {
                    return Err(Error::Protocol("conflicting Content-Length values".into()));
                }
            }
        }
    }
    Ok(value)
}
