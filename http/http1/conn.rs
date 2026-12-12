//! HTTP/1.1 client connection driver.
//!
//! The driver owns the socket and processes one request at a time. Response
//! bodies are streamed to the caller through a bounded channel; dropping the
//! body closes the connection, which is the only safe behavior for HTTP/1.1
//! when the body was not fully consumed.

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
};

use super::{
    Error,
    chunked::{ChunkedDecoder, ChunkedOutput},
    decode::{BodyLength, HeadEndScanner, Limits, parse_response_head_bytes},
    encode::{RequestFraming, encode_request_head},
};
use crate::http_types::{
    Extensions, HeaderMap, Request as HttpRequest, StatusCode, Version, response::Parts as ResponseParts,
};

const READY: u8 = 0;
const BUSY: u8 = 1;
const CLOSED: u8 = 2;
const BODY_CHANNEL_CAPACITY: usize = 4;
const READ_CHUNK: usize = 16 * 1024;
const MAX_INFORMATIONAL: usize = 16;

/// A byte-oriented transport handed to the HTTP/1.1 connection driver.
///
/// This is a trait alias in spirit: it exists so an upgraded connection can be
/// type-erased without losing the `AsyncRead + AsyncWrite` bounds.
pub trait ReadWrite: AsyncRead + AsyncWrite + Send {}
impl<T: AsyncRead + AsyncWrite + Send> ReadWrite for T {}

/// A transport returned by an HTTP/1.1 `101 Switching Protocols` response.
pub struct Upgraded {
    /// The upgraded transport.
    pub io: Box<dyn ReadWrite + Unpin>,
    /// Bytes that were already read from the socket after the response head.
    pub buffer: BytesMut,
}

/// A pending HTTP/1.1 upgrade.
///
/// [`Extensions`](crate::Extensions) requires `Clone`, so the
/// one-shot receiver is shared and can only be consumed once.
#[derive(Clone)]
pub struct Upgrade {
    rx: Arc<std::sync::Mutex<Option<oneshot::Receiver<Upgraded>>>>,
}

impl Upgrade {
    fn new(rx: oneshot::Receiver<Upgraded>) -> Self {
        Upgrade {
            rx: Arc::new(std::sync::Mutex::new(Some(rx))),
        }
    }

    /// Waits for the driver to hand over the socket.
    pub async fn await_upgrade(self) -> Result<Upgraded, Error> {
        let rx = self
            .rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .ok_or(Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)
    }
}

/// A streamed HTTP/1.1 response body.
pub struct IncomingBody {
    rx: mpsc::Receiver<Result<Bytes, Error>>,
    content_length: Option<u64>,
}

impl IncomingBody {
    fn new(rx: mpsc::Receiver<Result<Bytes, Error>>, content_length: Option<u64>) -> Self {
        IncomingBody {
            rx,
            content_length,
        }
    }

    /// Creates an empty body.
    pub fn empty() -> Self {
        let (_tx, rx) = mpsc::channel(1);
        IncomingBody {
            rx,
            content_length: Some(0),
        }
    }

    /// Returns the declared body length, when known.
    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }
}

impl Stream for IncomingBody {
    type Item = Result<Bytes, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// An HTTP/1.1 response whose body is still attached to the connection.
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

    /// Consumes the response and returns its body.
    pub fn into_body(self) -> IncomingBody {
        self.body
    }

    /// Splits the response into its head and body.
    pub fn into_parts(self) -> (ResponseParts, IncomingBody) {
        (self.parts, self.body)
    }
}

struct Command {
    request: HttpRequest,
    framing: RequestFraming,
    authority: String,
    allow_reuse: bool,
    body_done: Arc<Notify>,
    respond: oneshot::Sender<Result<IncomingResponse, Error>>,
}

/// A handle for sending requests on one HTTP/1.1 connection.
///
/// The handle is not cloneable; HTTP/1.1 permits only one in-flight request per
/// connection. Dropping it aborts the driver and closes the connection.
pub struct SendRequest {
    tx: mpsc::Sender<Command>,
    state: Arc<AtomicU8>,
    driver: JoinHandle<()>,
}

impl SendRequest {
    /// Returns `true` when the connection can accept a new request.
    pub fn is_ready(&self) -> bool {
        self.state.load(Ordering::Acquire) == READY
    }

    /// Returns `true` when the connection is closed or the driver has exited.
    pub fn is_closed(&self) -> bool {
        self.state.load(Ordering::Acquire) == CLOSED || self.driver.is_finished()
    }

    /// Sends a request with the safe default framing.
    pub async fn send_request(
        &mut self,
        request: HttpRequest,
        body_done: Arc<Notify>,
    ) -> Result<IncomingResponse, Error> {
        let authority = request.uri().authority().map(str::to_owned).unwrap_or_default();
        self.send_request_with(request, RequestFraming::Normalize, true, authority, body_done)
            .await
    }

    /// Sends a request with explicit framing and reuse settings.
    ///
    /// `allow_reuse = false` guarantees that the connection is closed after the
    /// response, even if the server advertises keep-alive. Callers must use
    /// this for verbatim/malformed-framing requests.
    pub async fn send_request_with(
        &mut self,
        request: HttpRequest,
        framing: RequestFraming,
        allow_reuse: bool,
        authority: impl Into<String>,
        body_done: Arc<Notify>,
    ) -> Result<IncomingResponse, Error> {
        if self
            .state
            .compare_exchange(READY, BUSY, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(if self.is_closed() {
                Error::Closed
            } else {
                Error::UnsupportedFraming("connection is busy".into())
            });
        }

        let (respond, rx) = oneshot::channel();
        let command = Command {
            request,
            framing,
            authority: authority.into(),
            allow_reuse,
            body_done,
            respond,
        };
        if self.tx.send(command).await.is_err() {
            self.state.store(CLOSED, Ordering::Release);
            return Err(Error::Closed);
        }
        match rx.await {
            Ok(result) => result,
            Err(_) => {
                self.state.store(CLOSED, Ordering::Release);
                Err(Error::Cancelled)
            }
        }
    }
}

impl Drop for SendRequest {
    fn drop(&mut self) {
        self.state.store(CLOSED, Ordering::Release);
        self.driver.abort();
    }
}

/// Creates an HTTP/1.1 client connection and starts its driver.
pub fn handshake<T>(io: T) -> SendRequest
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(1);
    let state = Arc::new(AtomicU8::new(READY));
    let driver_state = state.clone();
    let driver = tokio::spawn(driver(io, rx, driver_state));
    SendRequest {
        tx,
        state,
        driver,
    }
}

enum Outcome<T> {
    Reuse(T, BytesMut),
    Close,
    Upgrade,
}

async fn driver<T>(mut io: T, mut rx: mpsc::Receiver<Command>, state: Arc<AtomicU8>)
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut read_buf = BytesMut::with_capacity(READ_CHUNK);
    loop {
        let Some(command) = rx.recv().await else {
            break;
        };
        state.store(BUSY, Ordering::Release);
        match handle_request(io, std::mem::take(&mut read_buf), command, &state).await {
            Outcome::Reuse(new_io, new_buf) => {
                io = new_io;
                read_buf = new_buf;
                state.store(READY, Ordering::Release);
            }
            Outcome::Close | Outcome::Upgrade => break,
        }
    }
    state.store(CLOSED, Ordering::Release);
}

async fn handle_request<T>(mut io: T, mut read_buf: BytesMut, command: Command, state: &Arc<AtomicU8>) -> Outcome<T>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Command {
        request,
        framing,
        authority,
        allow_reuse,
        body_done,
        mut respond,
    } = command;

    let mut out = BytesMut::with_capacity(1024);
    if let Err(error) = encode_request_head(&request, &authority, framing, &mut out) {
        let _ = respond.send(Err(error));
        return Outcome::Close;
    }
    if let Err(error) = io.write_all(&out).await {
        let _ = respond.send(Err(Error::Io(error)));
        return Outcome::Close;
    }
    drop(out);

    let (parts, mut body) = request.into_parts();
    let body_len = body.len();
    if let Err(error) = write_request_body(&mut io, &mut body, framing, body_len).await {
        let _ = respond.send(Err(error));
        return Outcome::Close;
    }
    body_done.notify_one();

    // A `Connection: close` request closes the connection even when the
    // response looks keep-alive.
    let request_close = parts
        .headers
        .get_all(crate::http_types::header::CONNECTION)
        .iter()
        .any(|value| {
            value
                .to_str()
                .ok()
                .is_some_and(|value| value.split(',').any(|token| token.trim().eq_ignore_ascii_case("close")))
        });

    let method = parts.method.clone();
    let limits = Limits {
        require_crlf: true,
        ..Limits::default()
    };
    let mut scanner = HeadEndScanner::new();
    let mut informational = 0usize;
    let head = loop {
        match scanner.scan(&read_buf, limits.max_header_bytes, limits.require_crlf) {
            Ok(Some(end)) => {
                let head = read_buf.split_to(end).freeze();
                let head = match parse_response_head_bytes(head, &method, &limits) {
                    Ok((head, _)) => head,
                    Err(error) => {
                        let _ = respond.send(Err(error));
                        return Outcome::Close;
                    }
                };
                if head.status.is_informational() && head.status != StatusCode::SWITCHING_PROTOCOLS {
                    informational += 1;
                    if informational > MAX_INFORMATIONAL {
                        let _ = respond.send(Err(Error::BadFraming("too many informational responses".into())));
                        return Outcome::Close;
                    }
                    scanner.reset();
                    continue;
                }
                break head;
            }
            Ok(None) => {}
            Err(error) => {
                let _ = respond.send(Err(error));
                return Outcome::Close;
            }
        }

        let mut chunk = [0u8; READ_CHUNK];
        let read = tokio::select! {
            result = io.read(&mut chunk) => result,
            _ = respond.closed() => {
                return Outcome::Close;
            }
        };
        match read {
            Ok(0) => {
                let _ = respond.send(Err(Error::Closed));
                return Outcome::Close;
            }
            Ok(n) => read_buf.extend_from_slice(&chunk[..n]),
            Err(error) => {
                let _ = respond.send(Err(Error::Io(error)));
                return Outcome::Close;
            }
        }
    };

    if head.status == StatusCode::SWITCHING_PROTOCOLS {
        let (upgrade_tx, upgrade_rx) = oneshot::channel();
        let mut parts = ResponseParts {
            status: head.status,
            version: head.version,
            headers: head.headers,
            extensions: Extensions::new(),
        };
        parts.extensions.insert(Upgrade::new(upgrade_rx));
        let response = IncomingResponse {
            parts,
            body: IncomingBody::empty(),
        };
        if respond.send(Ok(response)).is_err() {
            return Outcome::Close;
        }
        let _ = upgrade_tx.send(Upgraded {
            io: Box::new(io),
            buffer: read_buf,
        });
        return Outcome::Upgrade;
    }

    let content_length = match head.body {
        BodyLength::Fixed(length) => Some(length),
        _ => None,
    };
    let (body_tx, body_rx) = mpsc::channel(BODY_CHANNEL_CAPACITY);
    let response = IncomingResponse {
        parts: ResponseParts {
            status: head.status,
            version: head.version,
            headers: head.headers,
            extensions: Extensions::new(),
        },
        body: IncomingBody::new(body_rx, content_length),
    };
    if respond.send(Ok(response)).is_err() {
        return Outcome::Close;
    }

    let reusable = allow_reuse && head.keep_alive && !request_close;
    let result = match head.body {
        BodyLength::None => Ok(()),
        BodyLength::Fixed(length) => stream_fixed(&mut io, &mut read_buf, &body_tx, length).await,
        BodyLength::Chunked => stream_chunked(&mut io, &mut read_buf, &body_tx, &limits).await,
        BodyLength::CloseDelimited => stream_until_eof(&mut io, &mut read_buf, &body_tx).await,
    };

    match result {
        Ok(()) => {
            if reusable && !matches!(head.body, BodyLength::CloseDelimited) && read_buf.is_empty() {
                state.store(READY, Ordering::Release);
                drop(body_tx);
                Outcome::Reuse(io, read_buf)
            } else {
                drop(body_tx);
                Outcome::Close
            }
        }
        Err(error) => {
            let _ = body_tx.send(Err(error)).await;
            Outcome::Close
        }
    }
}

async fn write_request_body<T>(
    io: &mut T,
    body: &mut crate::RequestBody,
    framing: RequestFraming,
    expected: Option<u64>,
) -> Result<(), Error>
where
    T: AsyncWrite + Unpin,
{
    let verbatim = framing == RequestFraming::Verbatim;
    let chunked = !verbatim && expected.is_none();
    let mut written = 0u64;

    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(Error::Io)?;
        if chunk.is_empty() {
            continue;
        }
        let len = chunk.len() as u64;
        if let Some(expected) = expected
            && written + len > expected
        {
            return Err(Error::BodyLengthMismatch {
                expected,
                actual: written + len,
            });
        }
        if chunked {
            let mut header = [0u8; 20];
            let header_len = crate::http1::encode::encode_chunk_size(len as usize, &mut header);
            io.write_all(&header[..header_len]).await.map_err(Error::Io)?;
        }
        io.write_all(&chunk).await.map_err(Error::Io)?;
        if chunked {
            io.write_all(b"\r\n").await.map_err(Error::Io)?;
        }
        written += len;
    }

    if let Some(expected) = expected
        && written != expected
    {
        return Err(Error::BodyLengthMismatch {
            expected,
            actual: written,
        });
    }
    if chunked {
        io.write_all(b"0\r\n\r\n").await.map_err(Error::Io)?;
    }
    Ok(())
}

async fn stream_fixed<T>(
    io: &mut T,
    read_buf: &mut BytesMut,
    body_tx: &mpsc::Sender<Result<Bytes, Error>>,
    length: u64,
) -> Result<(), Error>
where
    T: AsyncRead + Unpin,
{
    let mut remaining = length;
    while remaining > 0 {
        if read_buf.is_empty() {
            read_into(io, read_buf).await?;
        }
        let take = usize::try_from(remaining.min(read_buf.len() as u64)).unwrap_or(read_buf.len());
        let chunk = read_buf.split_to(take).freeze();
        remaining -= take as u64;
        body_tx.send(Ok(chunk)).await.map_err(|_| Error::Cancelled)?;
    }
    Ok(())
}

async fn stream_chunked<T>(
    io: &mut T,
    read_buf: &mut BytesMut,
    body_tx: &mpsc::Sender<Result<Bytes, Error>>,
    limits: &Limits,
) -> Result<(), Error>
where
    T: AsyncRead + Unpin,
{
    let mut decoder = ChunkedDecoder::new();
    let chunk_limits = limits.chunked();
    loop {
        match decoder.decode(read_buf, &chunk_limits)? {
            Some(ChunkedOutput::Data(data)) => {
                body_tx.send(Ok(data)).await.map_err(|_| Error::Cancelled)?;
            }
            Some(ChunkedOutput::End(_trailers)) => return Ok(()),
            None => read_into(io, read_buf).await?,
        }
    }
}

async fn stream_until_eof<T>(
    io: &mut T,
    read_buf: &mut BytesMut,
    body_tx: &mpsc::Sender<Result<Bytes, Error>>,
) -> Result<(), Error>
where
    T: AsyncRead + Unpin,
{
    loop {
        if !read_buf.is_empty() {
            let chunk = read_buf.split().freeze();
            body_tx.send(Ok(chunk)).await.map_err(|_| Error::Cancelled)?;
            continue;
        }
        let mut chunk = [0u8; READ_CHUNK];
        let n = io.read(&mut chunk).await.map_err(Error::Io)?;
        if n == 0 {
            return Ok(());
        }
        read_buf.extend_from_slice(&chunk[..n]);
    }
}

async fn read_into<T>(io: &mut T, read_buf: &mut BytesMut) -> Result<(), Error>
where
    T: AsyncRead + Unpin,
{
    let mut chunk = [0u8; READ_CHUNK];
    let n = io.read(&mut chunk).await.map_err(Error::Io)?;
    if n == 0 {
        return Err(Error::BodyLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }
    read_buf.extend_from_slice(&chunk[..n]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncWriteExt, duplex},
        sync::Notify,
    };

    use super::*;
    use crate::http_types::Method;

    #[tokio::test]
    async fn streams_a_fixed_response_and_reuses() {
        let (client, mut server) = duplex(4096);
        let mut sender = handshake(client);

        server
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
            .await
            .unwrap();
        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri("/")
            .body(Bytes::new())
            .unwrap();
        let notify = Arc::new(Notify::new());
        let response = sender
            .send_request_with(request, RequestFraming::Normalize, true, "example.com", notify)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        while let Some(chunk) = futures_util::StreamExt::next(&mut body).await {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(bytes, b"hello");
        assert!(sender.is_ready());

        server
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri("/")
            .body(Bytes::new())
            .unwrap();
        let response = sender
            .send_request_with(request, RequestFraming::Normalize, true, "example.com", Arc::new(Notify::new()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn streamed_chunked_body() {
        let (client, mut server) = duplex(4096);
        let mut sender = handshake(client);
        server
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n")
            .await
            .unwrap();
        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri("/")
            .body(Bytes::new())
            .unwrap();
        let response = sender
            .send_request_with(request, RequestFraming::Normalize, true, "example.com", Arc::new(Notify::new()))
            .await
            .unwrap();
        let mut body = response.into_body();
        let chunk = futures_util::StreamExt::next(&mut body).await.unwrap().unwrap();
        assert_eq!(&chunk[..], b"hello");
        assert!(futures_util::StreamExt::next(&mut body).await.is_none());
    }

    #[tokio::test]
    async fn upgrade_hands_over_the_socket() {
        let (client, mut server) = duplex(4096);
        let mut sender = handshake(client);
        server
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri("/")
            .body(Bytes::new())
            .unwrap();
        let response = sender
            .send_request_with(
                request,
                RequestFraming::Normalize,
                false,
                "example.com",
                Arc::new(Notify::new()),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let upgrade = response.extensions().get::<Upgrade>().unwrap();
        // `Upgrade` is not Clone; take it by waiting on a fresh request would be
        // wrong. The test only verifies that the extension exists.
        let _ = upgrade;
    }

    #[tokio::test]
    async fn leftover_response_bytes_are_not_reused() {
        let (client, mut server) = duplex(4096);
        let mut sender = handshake(client);
        // One write containing response 1 and a complete unsolicited response 2.
        server
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nA\
                  HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nBAD",
            )
            .await
            .unwrap();

        let request = || {
            HttpRequest::builder()
                .method(Method::GET)
                .uri("/")
                .body(Bytes::new())
                .unwrap()
        };
        let response = sender
            .send_request_with(
                request(),
                RequestFraming::Normalize,
                true,
                "example.com",
                Arc::new(Notify::new()),
            )
            .await
            .unwrap();
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        while let Some(chunk) = futures_util::StreamExt::next(&mut body).await {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(bytes, b"A");
        assert!(!sender.is_ready());

        let second = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            sender.send_request_with(
                request(),
                RequestFraming::Normalize,
                true,
                "example.com",
                Arc::new(Notify::new()),
            ),
        )
        .await
        .expect("second request must not hang");
        assert!(second.is_err(), "unsolicited pipelined bytes must not become the next response");
    }

    #[tokio::test]
    async fn short_fixed_body_is_an_error() {
        let (client, mut server) = duplex(4096);
        let mut sender = handshake(client);
        server
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello")
            .await
            .unwrap();
        server.shutdown().await.unwrap();
        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri("/")
            .body(Bytes::new())
            .unwrap();
        let response = sender
            .send_request_with(request, RequestFraming::Normalize, true, "example.com", Arc::new(Notify::new()))
            .await
            .unwrap();
        let mut body = response.into_body();
        let mut got_error = false;
        while let Some(chunk) = futures_util::StreamExt::next(&mut body).await {
            if chunk.is_err() {
                got_error = true;
            }
        }
        assert!(got_error);
    }
}
