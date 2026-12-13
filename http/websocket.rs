//! WebSocket support shared by the client and the server.
//!
//! The client implements the RFC 6455 opening handshake and framing over
//! HTTP/1.1, the RFC 8441 extended `CONNECT` handshake over HTTP/2, and the
//! RFC 9220 extended `CONNECT` handshake over HTTP/3. HTTP/3 is selected when
//! the origin advertises it (`Alt-Svc` or an HTTPS DNS record) or a connection
//! is already pooled; [`WebSocketRequest::http3`] can require or disable it,
//! and an `Auto` connection falls back to HTTP/2 or HTTP/1.1 when the server
//! does not enable extended `CONNECT`.
//! The server side lives in [`crate::server::websocket`] and reuses the same
//! frame state machine with the opposite role: it never masks outgoing frames
//! and requires masked incoming frames.
//!
//! # Example
//!
//! ```no_run
//! use http::{Client, CloseCode, Message, WebSocketRequest};
//!
//! # async fn run() -> Result<(), http::Error> {
//! let client = Client::default();
//! let mut ws = client
//!     .websocket(
//!         WebSocketRequest::new("wss://example.com/chat")
//!             .subprotocol("chat.v1")
//!             .header("authorization", "Bearer token"),
//!     )
//!     .await?;
//!
//! ws.send_text("hello").await.map_err(http::Error::WebSocket)?;
//! let message = ws.receive().await.map_err(http::Error::WebSocket)?;
//! # let _ = message;
//! ws.close(CloseCode::NORMAL, "bye").await.map_err(http::Error::WebSocket)?;
//! # Ok(())
//! # }
//! ```
//!
//! # Behavior
//!
//! - WebSocket connections are dedicated: they are not returned to the HTTP
//!   connection pool, but they do count against
//!   [`ClientBuilder::max_connections_per_host`](crate::ClientBuilder::max_connections_per_host).
//! - The opening handshake uses the client's DNS resolver, TLS configuration,
//!   default headers, and timeouts.
//! - Redirects are never followed. A 3xx response is returned as a
//!   [`HandshakeError`] so credentials are never forwarded to another origin.
//! - `permessage-deflate` is not supported and is not offered. A server that
//!   selects an extension that was not requested fails the handshake.
//! - Every client frame is masked with a fresh, unpredictable key.
//! - Message and fragment sizes are bounded; see [`WebSocketConfig`].

pub(crate) mod core;
mod frame;
mod handshake;

use core::{AsyncReadWrite, Core, Role, State};
use std::{
    fmt,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Sink, SinkExt, Stream, StreamExt, stream::FusedStream};
use tokio::sync::OwnedSemaphorePermit;
#[cfg(feature = "http2")]
use tokio::task::JoinHandle;
use url::Url;

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
use crate::http3::Http3;
use crate::{
    Client,
    error::Error,
    http_types::{HeaderMap, StatusCode, Version},
    request::Override,
};

/// The default maximum size of an incoming message.
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;
/// The default maximum size of a single incoming frame.
pub const DEFAULT_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
/// The default maximum number of frames in one incoming message.
pub const DEFAULT_MAX_FRAGMENTS: usize = 1024;
/// The default size of an outgoing frame.
pub const DEFAULT_WRITE_FRAME_SIZE: usize = 64 * 1024;
/// The default maximum number of queued control frames.
pub const DEFAULT_MAX_PENDING_CONTROL_FRAMES: usize = 64;
/// The default write timeout.
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// The default close-handshake timeout.
pub const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The default server maximum size of an incoming message.
pub const DEFAULT_SERVER_MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
/// The default server maximum size of a single incoming frame.
pub const DEFAULT_SERVER_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
/// The default server maximum number of frames in one incoming message.
pub const DEFAULT_SERVER_MAX_FRAGMENTS: usize = 1024;
/// The default server size of an outgoing frame.
pub const DEFAULT_SERVER_WRITE_FRAME_SIZE: usize = 16 * 1024;
/// The default server-wide budget for bytes buffered in partial messages.
pub const DEFAULT_SERVER_MAX_BUFFERED_BYTES: usize = 64 * 1024 * 1024;

/// Configuration for one WebSocket connection.
///
/// All values can be changed with the fluent setters. Invalid configurations
/// (any size or count of zero) are rejected by [`Client::websocket`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebSocketConfig {
    pub(crate) max_message_size: usize,
    pub(crate) max_frame_size: usize,
    pub(crate) max_fragments: usize,
    pub(crate) write_frame_size: usize,
    pub(crate) max_pending_control_frames: usize,
    /// Idle read timeout. `None` by default; set it for untrusted peers so a
    /// partial frame cannot stall the connection indefinitely.
    pub(crate) read_timeout: Option<Duration>,
    pub(crate) write_timeout: Option<Duration>,
    pub(crate) close_timeout: Option<Duration>,
    pub(crate) auto_pong: bool,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        WebSocketConfig {
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            max_fragments: DEFAULT_MAX_FRAGMENTS,
            write_frame_size: DEFAULT_WRITE_FRAME_SIZE,
            max_pending_control_frames: DEFAULT_MAX_PENDING_CONTROL_FRAMES,
            read_timeout: None,
            write_timeout: Some(DEFAULT_WRITE_TIMEOUT),
            close_timeout: Some(DEFAULT_CLOSE_TIMEOUT),
            auto_pong: true,
        }
    }
}

impl WebSocketConfig {
    /// Returns the default configuration for a server-side connection.
    ///
    /// Servers default to a smaller message and frame size than clients
    /// because a server pays for every connection at once.
    pub const fn server() -> Self {
        WebSocketConfig {
            max_message_size: DEFAULT_SERVER_MAX_MESSAGE_SIZE,
            max_frame_size: DEFAULT_SERVER_MAX_FRAME_SIZE,
            max_fragments: DEFAULT_SERVER_MAX_FRAGMENTS,
            write_frame_size: DEFAULT_SERVER_WRITE_FRAME_SIZE,
            max_pending_control_frames: DEFAULT_MAX_PENDING_CONTROL_FRAMES,
            read_timeout: None,
            write_timeout: Some(DEFAULT_WRITE_TIMEOUT),
            close_timeout: Some(DEFAULT_CLOSE_TIMEOUT),
            auto_pong: true,
        }
    }

    /// Sets the maximum size of an incoming message after reassembly.
    pub fn max_message_size(mut self, value: usize) -> Self {
        self.max_message_size = value;
        self
    }

    /// Sets the maximum size of a single incoming frame payload.
    pub fn max_frame_size(mut self, value: usize) -> Self {
        self.max_frame_size = value;
        self
    }

    /// Sets the maximum number of frames in one incoming message.
    pub fn max_fragments(mut self, value: usize) -> Self {
        self.max_fragments = value;
        self
    }

    /// Sets the maximum payload size of an outgoing frame.
    pub fn write_frame_size(mut self, value: usize) -> Self {
        self.write_frame_size = value;
        self
    }

    /// Sets the maximum number of queued control frames.
    pub fn max_pending_control_frames(mut self, value: usize) -> Self {
        self.max_pending_control_frames = value;
        self
    }

    /// Sets how long a read may wait for data before timing out.
    ///
    /// The timer restarts whenever any bytes arrive. A peer that sends a
    /// partial frame one byte at a time therefore keeps the read alive; if that
    /// matters, enforce a separate overall deadline for the message.
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = Some(timeout);
        self
    }

    /// Disables the read timeout.
    pub fn no_read_timeout(mut self) -> Self {
        self.read_timeout = None;
        self
    }

    /// Sets how long a write may remain blocked before timing out.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    /// Disables the write timeout.
    pub fn no_write_timeout(mut self) -> Self {
        self.write_timeout = None;
        self
    }

    /// Sets how long to wait for the peer's close frame.
    pub fn close_timeout(mut self, timeout: Duration) -> Self {
        self.close_timeout = Some(timeout);
        self
    }

    /// Disables the close-handshake timeout.
    pub fn no_close_timeout(mut self) -> Self {
        self.close_timeout = None;
        self
    }

    /// Enables or disables automatic pong replies.
    pub fn auto_pong(mut self, enabled: bool) -> Self {
        self.auto_pong = enabled;
        self
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.max_message_size == 0 {
            return Err(Error::WebSocketConfig("max_message_size must be non-zero".into()));
        }
        if self.max_frame_size == 0 {
            return Err(Error::WebSocketConfig("max_frame_size must be non-zero".into()));
        }
        if self.max_fragments == 0 {
            return Err(Error::WebSocketConfig("max_fragments must be non-zero".into()));
        }
        if self.write_frame_size == 0 {
            return Err(Error::WebSocketConfig("write_frame_size must be non-zero".into()));
        }
        if self.max_pending_control_frames == 0 {
            return Err(Error::WebSocketConfig("max_pending_control_frames must be non-zero".into()));
        }
        Ok(())
    }
}

/// Controls whether a WebSocket connection may use RFC 8441 over HTTP/2.
#[cfg(feature = "http2")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebSocketHttp2 {
    /// Use HTTP/1.1 over TCP (HTTP/3 is still governed by
    /// [`WebSocketRequest::http3`]).
    Disabled,
    /// Prefer HTTP/2 extended `CONNECT`, falling back to HTTP/1.1.
    ///
    /// When [`WebSocketRequest::http3`] selects HTTP/3, it takes precedence.
    #[default]
    Auto,
    /// Require HTTP/2 extended `CONNECT`.
    ///
    /// This also keeps the socket on TCP, so HTTP/3 is never attempted.
    Required,
}

/// A WebSocket close status code.
///
/// Use [`CloseCode::new`] to validate a code before sending it. The constants
/// cover the codes defined by RFC 6455 and the IANA registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CloseCode(u16);

impl CloseCode {
    /// Normal closure (1000).
    pub const NORMAL: Self = Self(1000);
    /// The endpoint is going away (1001).
    pub const GOING_AWAY: Self = Self(1001);
    /// A protocol error occurred (1002).
    pub const PROTOCOL_ERROR: Self = Self(1002);
    /// The endpoint received data it cannot accept (1003).
    pub const UNSUPPORTED_DATA: Self = Self(1003);
    /// No status code was present (1005). Never sent on the wire.
    pub const NO_STATUS: Self = Self(1005);
    /// The connection closed abnormally (1006). Never sent on the wire.
    pub const ABNORMAL: Self = Self(1006);
    /// The payload was not consistent with the message type (1007).
    pub const INVALID_PAYLOAD: Self = Self(1007);
    /// The endpoint received a message that violates its policy (1008).
    pub const POLICY_VIOLATION: Self = Self(1008);
    /// The message was too big to process (1009).
    pub const MESSAGE_TOO_BIG: Self = Self(1009);
    /// The client expected one or more extensions (1010).
    pub const MANDATORY_EXTENSION: Self = Self(1010);
    /// The server encountered an internal error (1011).
    pub const INTERNAL_ERROR: Self = Self(1011);
    /// The server is restarting (1012).
    pub const SERVICE_RESTART: Self = Self(1012);
    /// The server is overloaded (1013).
    pub const TRY_AGAIN_LATER: Self = Self(1013);
    /// The server received an invalid response from a gateway (1014).
    pub const BAD_GATEWAY: Self = Self(1014);
    /// The TLS handshake failed (1015). Never sent on the wire.
    pub const TLS_HANDSHAKE: Self = Self(1015);

    /// Creates a close code that may be sent on the wire.
    ///
    /// Returns `None` for reserved or invalid codes, including 1005, 1006,
    /// and 1015.
    pub const fn new(code: u16) -> Option<Self> {
        if Self::is_valid_send(code) {
            Some(Self(code))
        } else {
            None
        }
    }

    /// Creates a close code received from a peer.
    pub const fn from_received(code: u16) -> Option<Self> {
        if Self::is_valid_receive(code) {
            Some(Self(code))
        } else {
            None
        }
    }

    /// Returns the numeric value.
    pub const fn as_u16(self) -> u16 {
        self.0
    }

    /// Returns whether `code` is valid in a close frame.
    pub const fn is_valid_send(code: u16) -> bool {
        matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
    }

    /// Returns whether `code` is valid in a received close frame.
    pub const fn is_valid_receive(code: u16) -> bool {
        Self::is_valid_send(code)
    }
}

impl fmt::Display for CloseCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.0 {
            1000 => "normal closure",
            1001 => "going away",
            1002 => "protocol error",
            1003 => "unsupported data",
            1005 => "no status",
            1006 => "abnormal closure",
            1007 => "invalid payload",
            1008 => "policy violation",
            1009 => "message too big",
            1010 => "mandatory extension",
            1011 => "internal error",
            1012 => "service restart",
            1013 => "try again later",
            1014 => "bad gateway",
            1015 => "TLS handshake",
            _ => return write!(f, "{}", self.0),
        };
        write!(f, "{name} ({})", self.0)
    }
}

/// A WebSocket close frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloseFrame {
    /// The close status code.
    pub code: CloseCode,
    /// A short UTF-8 reason. At most 123 bytes fit in a control frame.
    pub reason: String,
}

impl CloseFrame {
    /// Creates a close frame.
    pub fn new(code: CloseCode, reason: impl Into<String>) -> Self {
        CloseFrame {
            code,
            reason: reason.into(),
        }
    }

    /// Creates a normal close frame with no reason.
    pub fn normal() -> Self {
        CloseFrame {
            code: CloseCode::NORMAL,
            reason: String::new(),
        }
    }
}

/// A UTF-8 text message payload.
///
/// The bytes are private so every `Text` value is valid UTF-8. Construct one
/// with [`Text::new`], [`Text::from_static`], or any of the `From`/`TryFrom`
/// implementations. Use [`as_str`](Self::as_str) to borrow the decoded string,
/// or [`as_bytes`](Self::as_bytes) / [`into_bytes`](Self::into_bytes) to avoid
/// constructing a `str`.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Text(Bytes);

impl Text {
    /// Creates a text payload from bytes, validating UTF-8.
    ///
    /// # Errors
    ///
    /// Returns [`Utf8Error`](std::str::Utf8Error) when the bytes are not valid
    /// UTF-8.
    pub fn new(bytes: impl Into<Bytes>) -> Result<Self, std::str::Utf8Error> {
        let bytes = bytes.into();
        utf8::from_utf8(&bytes)?;
        Ok(Text(bytes))
    }

    /// Creates a text payload from a static string without allocating.
    pub fn from_static(value: &'static str) -> Self {
        Text(Bytes::from_static(value.as_bytes()))
    }

    /// Wraps bytes that the caller has already validated as UTF-8.
    pub(crate) fn from_validated(bytes: Bytes) -> Self {
        debug_assert!(utf8::validate(&bytes));
        Text(bytes)
    }

    /// Returns the text as a string slice.
    ///
    /// This revalidates the bytes with the in-tree SIMD validator. Call
    /// [`as_bytes`](Self::as_bytes) when only the bytes are needed.
    pub fn as_str(&self) -> &str {
        utf8::from_utf8(&self.0).expect("Text is always valid UTF-8")
    }

    /// Returns the text bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Consumes the text and returns its bytes without copying.
    pub fn into_bytes(self) -> Bytes {
        self.0
    }

    /// Returns the payload length in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` when the payload is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::ops::Deref for Text {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for Text {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<String> for Text {
    fn from(value: String) -> Self {
        Text(Bytes::from(value))
    }
}

impl From<&str> for Text {
    fn from(value: &str) -> Self {
        Text(Bytes::copy_from_slice(value.as_bytes()))
    }
}

impl TryFrom<Bytes> for Text {
    type Error = std::str::Utf8Error;

    fn try_from(value: Bytes) -> Result<Self, Self::Error> {
        Text::new(value)
    }
}

impl TryFrom<Vec<u8>> for Text {
    type Error = std::str::Utf8Error;

    fn try_from(value: Vec<u8>) -> Result<Self, Self::Error> {
        Text::new(value)
    }
}

impl TryFrom<&[u8]> for Text {
    type Error = std::str::Utf8Error;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        Text::new(Bytes::copy_from_slice(value))
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for Text {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

/// A WebSocket data or control message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// A UTF-8 text message.
    Text(Text),
    /// A binary message.
    Binary(Bytes),
    /// A ping control frame.
    Ping(Bytes),
    /// A pong control frame.
    Pong(Bytes),
}

impl Message {
    /// Creates a text message.
    pub fn text(text: impl Into<Text>) -> Self {
        Message::Text(text.into())
    }

    /// Creates a binary message.
    pub fn binary(data: impl Into<Bytes>) -> Self {
        Message::Binary(data.into())
    }

    /// Creates a ping message.
    pub fn ping(data: impl Into<Bytes>) -> Self {
        Message::Ping(data.into())
    }

    /// Creates a pong message.
    pub fn pong(data: impl Into<Bytes>) -> Self {
        Message::Pong(data.into())
    }

    /// Returns the payload length in bytes.
    pub fn len(&self) -> usize {
        match self {
            Message::Text(text) => text.len(),
            Message::Binary(data) | Message::Ping(data) | Message::Pong(data) => data.len(),
        }
    }

    /// Returns `true` when the payload is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` for a text message.
    pub fn is_text(&self) -> bool {
        matches!(self, Message::Text(_))
    }

    /// Returns `true` for a binary message.
    pub fn is_binary(&self) -> bool {
        matches!(self, Message::Binary(_))
    }

    /// Returns `true` for a ping message.
    pub fn is_ping(&self) -> bool {
        matches!(self, Message::Ping(_))
    }

    /// Returns `true` for a pong message.
    pub fn is_pong(&self) -> bool {
        matches!(self, Message::Pong(_))
    }
}

impl From<String> for Message {
    fn from(value: String) -> Self {
        Message::Text(value.into())
    }
}

impl From<&str> for Message {
    fn from(value: &str) -> Self {
        Message::Text(value.into())
    }
}

impl From<Text> for Message {
    fn from(value: Text) -> Self {
        Message::Text(value)
    }
}

impl From<Bytes> for Message {
    fn from(value: Bytes) -> Self {
        Message::Binary(value)
    }
}

impl From<Vec<u8>> for Message {
    fn from(value: Vec<u8>) -> Self {
        Message::Binary(Bytes::from(value))
    }
}

impl From<&[u8]> for Message {
    fn from(value: &[u8]) -> Self {
        Message::Binary(Bytes::copy_from_slice(value))
    }
}

/// The phase of a WebSocket operation that timed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSocketTimeoutPhase {
    /// Waiting for incoming data.
    Read,
    /// Writing to the connection.
    Write,
    /// Waiting for the peer's close frame.
    Close,
}

impl fmt::Display for WebSocketTimeoutPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WebSocketTimeoutPhase::Read => "read",
            WebSocketTimeoutPhase::Write => "write",
            WebSocketTimeoutPhase::Close => "close",
        })
    }
}

/// An error produced by a WebSocket operation.
#[derive(Debug, thiserror::Error)]
pub enum WebSocketError {
    /// The peer sent a close frame.
    #[error("WebSocket closed with code {code:?}: {reason}")]
    Closed {
        /// The close code, if the peer sent one.
        code: Option<CloseCode>,
        /// The close reason.
        reason: crate::CloseReason,
    },
    /// The connection ended without a close frame.
    #[error("WebSocket connection closed abnormally")]
    AbnormalClosure,
    /// The connection is already closed.
    #[error("WebSocket connection is already closed")]
    AlreadyClosed,
    /// The peer violated RFC 6455.
    #[error("WebSocket protocol error: {0}")]
    Protocol(String),
    /// A message exceeded the configured limit.
    #[error("WebSocket message too big: {size} bytes (limit {max})")]
    MessageTooBig {
        /// The observed size.
        size: usize,
        /// The configured limit.
        max: usize,
    },
    /// A frame exceeded the configured limit.
    #[error("WebSocket frame too big: {size} bytes (limit {max})")]
    FrameTooBig {
        /// The observed size.
        size: usize,
        /// The configured limit.
        max: usize,
    },
    /// A text message or close reason was not valid UTF-8.
    #[error("invalid UTF-8 in WebSocket text data")]
    InvalidUtf8,
    /// The write buffer or control queue is full.
    #[error("WebSocket write buffer is full")]
    WriteBufferFull,
    /// The server-wide message buffer budget is exhausted.
    #[error("WebSocket server is buffering too much message data")]
    Overloaded,
    /// An I/O operation failed.
    #[error("WebSocket I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A WebSocket operation timed out.
    #[error("WebSocket {phase} timed out")]
    Timeout {
        /// The phase that timed out.
        phase: WebSocketTimeoutPhase,
    },
}

impl WebSocketError {
    /// Returns `true` for errors that directly report a closed connection.
    ///
    /// Protocol, frame-size, UTF-8, and timeout errors also close the
    /// connection, but are reported as their specific variant.
    pub fn is_closed(&self) -> bool {
        matches!(
            self,
            WebSocketError::Closed { .. } | WebSocketError::AbnormalClosure | WebSocketError::AlreadyClosed
        )
    }

    /// Returns the close code, if the peer sent one.
    pub fn close_code(&self) -> Option<CloseCode> {
        match self {
            WebSocketError::Closed {
                code, ..
            } => *code,
            _ => None,
        }
    }

    /// Returns the close reason, if the peer sent one.
    ///
    /// Use [`CloseReason::escaped`](crate::CloseReason::escaped) or the
    /// `Display` implementation before writing the reason to a log.
    pub fn close_reason(&self) -> Option<&crate::CloseReason> {
        match self {
            WebSocketError::Closed {
                reason, ..
            } => Some(reason),
            _ => None,
        }
    }
}

/// A failed WebSocket opening handshake.
#[derive(Clone)]
pub struct HandshakeError {
    status: Option<StatusCode>,
    inner: Box<HandshakeErrorInner>,
}

#[derive(Clone)]
struct HandshakeErrorInner {
    headers: HeaderMap,
    body: Bytes,
    reason: String,
}

impl HandshakeError {
    pub(crate) fn response(status: StatusCode, headers: HeaderMap, body: Bytes, reason: impl Into<String>) -> Self {
        HandshakeError {
            status: Some(status),
            inner: Box::new(HandshakeErrorInner {
                headers,
                body,
                reason: reason.into(),
            }),
        }
    }

    /// Returns the HTTP status of the handshake response, if one was received.
    pub fn status(&self) -> Option<StatusCode> {
        self.status
    }

    /// Returns the handshake response headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.inner.headers
    }

    /// Returns the (bounded) handshake response body.
    pub fn body(&self) -> &[u8] {
        &self.inner.body
    }

    /// Returns a human-readable reason.
    pub fn reason(&self) -> &str {
        &self.inner.reason
    }
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "{} (status {status})", self.inner.reason),
            None => f.write_str(&self.inner.reason),
        }
    }
}

impl fmt::Debug for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandshakeError")
            .field("status", &self.status)
            .field("reason", &self.inner.reason)
            .finish_non_exhaustive()
    }
}

impl std::error::Error for HandshakeError {}

/// A fluent WebSocket request builder.
///
/// Create it with [`WebSocketRequest::new`] and connect it with
/// [`Client::websocket`]. The builder never fails; URL, header, and
/// configuration validation happens when connecting.
#[derive(Clone)]
pub struct WebSocketRequest {
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) subprotocols: Vec<String>,
    pub(crate) origin: Option<String>,
    pub(crate) config: WebSocketConfig,
    #[cfg(feature = "http2")]
    pub(crate) http2: WebSocketHttp2,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) http3: Http3,
    pub(crate) timeout: Override<Duration>,
    pub(crate) headers_timeout: Override<Duration>,
    pub(crate) acquire_timeout: Override<Duration>,
}

impl WebSocketRequest {
    /// Creates a request for `url`.
    ///
    /// `url` may be an absolute `ws://`, `wss://`, `http://`, or `https://`
    /// URL, or a relative path resolved against the client base URL.
    pub fn new(url: impl Into<String>) -> Self {
        WebSocketRequest {
            url: url.into(),
            headers: Vec::new(),
            subprotocols: Vec::new(),
            origin: None,
            config: WebSocketConfig::default(),
            #[cfg(feature = "http2")]
            http2: WebSocketHttp2::default(),
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3: Http3::Auto,
            timeout: Override::Inherit,
            headers_timeout: Override::Inherit,
            acquire_timeout: Override::Inherit,
        }
    }

    /// Appends a header.
    ///
    /// Handshake-controlled headers (`Host`, `Connection`, `Upgrade`,
    /// `Content-Length`, `Transfer-Encoding`, and the `Sec-WebSocket-*`
    /// headers) cannot be set here; connecting returns an error if they are
    /// present.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Appends several headers.
    pub fn headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in headers {
            self.headers.push((name.into(), value.into()));
        }
        self
    }

    /// Requests one subprotocol.
    pub fn subprotocol(mut self, protocol: impl Into<String>) -> Self {
        self.subprotocols.push(protocol.into());
        self
    }

    /// Requests several subprotocols, in preference order.
    pub fn subprotocols<I, S>(mut self, protocols: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for protocol in protocols {
            self.subprotocols.push(protocol.into());
        }
        self
    }

    /// Sets the `Origin` header.
    pub fn origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = Some(origin.into());
        self
    }

    /// Replaces the WebSocket configuration.
    pub fn config(mut self, config: WebSocketConfig) -> Self {
        self.config = config;
        self
    }

    /// Sets the maximum incoming message size.
    pub fn max_message_size(mut self, value: usize) -> Self {
        self.config.max_message_size = value;
        self
    }

    /// Sets the maximum incoming frame size.
    pub fn max_frame_size(mut self, value: usize) -> Self {
        self.config.max_frame_size = value;
        self
    }

    /// Sets how long a read may wait for data.
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.config.read_timeout = Some(timeout);
        self
    }

    /// Disables the read timeout.
    pub fn no_read_timeout(mut self) -> Self {
        self.config.read_timeout = None;
        self
    }

    /// Sets how long a write may remain blocked.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.config.write_timeout = Some(timeout);
        self
    }

    /// Disables the write timeout.
    pub fn no_write_timeout(mut self) -> Self {
        self.config.write_timeout = None;
        self
    }

    /// Sets how long to wait for the peer's close frame.
    pub fn close_timeout(mut self, timeout: Duration) -> Self {
        self.config.close_timeout = Some(timeout);
        self
    }

    /// Enables or disables automatic pong replies.
    pub fn auto_pong(mut self, enabled: bool) -> Self {
        self.config.auto_pong = enabled;
        self
    }

    /// Sets a total timeout for the opening handshake.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Override::Set(timeout);
        self
    }

    /// Disables the total timeout for the opening handshake.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = Override::Disabled;
        self
    }

    /// Sets how long to wait for the handshake response headers.
    pub fn headers_timeout(mut self, timeout: Duration) -> Self {
        self.headers_timeout = Override::Set(timeout);
        self
    }

    /// Disables the handshake response-headers timeout.
    pub fn no_headers_timeout(mut self) -> Self {
        self.headers_timeout = Override::Disabled;
        self
    }

    /// Sets how long to wait for a per-host connection permit.
    pub fn acquire_timeout(mut self, timeout: Duration) -> Self {
        self.acquire_timeout = Override::Set(timeout);
        self
    }

    /// Disables the connection-permit timeout.
    pub fn no_acquire_timeout(mut self) -> Self {
        self.acquire_timeout = Override::Disabled;
        self
    }

    /// Sets the HTTP/2 WebSocket mode.
    #[cfg(feature = "http2")]
    pub fn http2(mut self, mode: WebSocketHttp2) -> Self {
        self.http2 = mode;
        self
    }

    /// Sets the HTTP/3 WebSocket mode.
    ///
    /// [`Http3::Auto`] uses RFC 9220 when the origin advertises HTTP/3
    /// (`Alt-Svc` or an HTTPS DNS record) or a connection is already pooled,
    /// and falls back to HTTP/2 or HTTP/1.1. [`Http3::Required`] never falls
    /// back, and [`Http3::Disabled`] keeps this socket on TCP.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3(mut self, mode: Http3) -> Self {
        self.http3 = mode;
        self
    }

    /// Returns the URL or path supplied to [`WebSocketRequest::new`].
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl fmt::Debug for WebSocketRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSocketRequest")
            .field("url", &self.url)
            .field("header_names", &self.headers.iter().map(|(name, _)| name).collect::<Vec<_>>())
            .field("subprotocols", &self.subprotocols)
            .field("origin", &self.origin)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Stops the HTTP/2 bridge tasks when the WebSocket is closed or dropped.
#[cfg(feature = "http2")]
pub(crate) struct BridgeGuard {
    handles: Vec<JoinHandle<()>>,
}

#[cfg(feature = "http2")]
impl BridgeGuard {
    pub(crate) fn new(handles: Vec<JoinHandle<()>>) -> Self {
        BridgeGuard {
            handles,
        }
    }

    /// Lets the bridge tasks observe the closed duplex and finish on their
    /// own, then aborts whatever is left.
    ///
    /// This must run *after* the duplex has been shut down; aborting first
    /// would leave the HTTP/2 stream without `END_STREAM` until the whole
    /// connection is closed.
    pub(crate) async fn shutdown(mut self) {
        let timeout = Duration::from_secs(1);
        for mut handle in self.handles.drain(..) {
            if tokio::time::timeout(timeout, &mut handle).await.is_err() {
                handle.abort();
            }
        }
    }
}

#[cfg(feature = "http2")]
impl Drop for BridgeGuard {
    fn drop(&mut self) {
        for handle in self.handles.drain(..) {
            handle.abort();
        }
    }
}

/// A connected WebSocket.
///
/// `WebSocket` implements [`futures_util::Stream`] and
/// [`futures_util::Sink`], so it can be split for concurrent reading and
/// writing with `futures_util::StreamExt::split`. The async [`send`](Self::send)
/// and [`receive`](Self::receive) methods are convenience wrappers.
///
/// Dropping a `WebSocket` closes the underlying connection without sending a
/// close frame. Call [`close`](Self::close) (or [`close_without_code`](Self::close_without_code))
/// for a graceful closing handshake.
pub struct WebSocket {
    pub(crate) core: Core,
    pub(crate) url: Url,
    pub(crate) version: Version,
    pub(crate) subprotocol: Option<String>,
    pub(crate) response_headers: HeaderMap,
    pub(crate) config: WebSocketConfig,
    pub(crate) _permit: Option<OwnedSemaphorePermit>,
    #[cfg(feature = "http2")]
    pub(crate) bridge: Option<BridgeGuard>,
}

impl Stream for WebSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().core.poll_next(cx)
    }
}

impl FusedStream for WebSocket {
    fn is_terminated(&self) -> bool {
        self.core.is_failed()
    }
}

impl Sink<Message> for WebSocket {
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        if this.core.state() != State::Open {
            return Poll::Ready(Err(WebSocketError::AlreadyClosed));
        }
        this.core.poll_flush_inner(cx)
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), Self::Error> {
        self.get_mut().core.start_send(message)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().core.poll_flush_inner(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().core.poll_close(cx)
    }
}

impl WebSocket {
    pub(crate) fn new(
        io: Box<dyn AsyncReadWrite + Send + Unpin>,
        url: Url,
        version: Version,
        subprotocol: Option<String>,
        response_headers: HeaderMap,
        config: WebSocketConfig,
        permit: Option<OwnedSemaphorePermit>,
        #[cfg(feature = "http2")] bridge: Option<BridgeGuard>,
    ) -> Self {
        WebSocket {
            core: Core::new(io, Role::Client, config, None, None, None),
            url,
            version,
            subprotocol,
            response_headers,
            config,
            _permit: permit,
            #[cfg(feature = "http2")]
            bridge,
        }
    }

    /// Sends a message.
    pub async fn send(&mut self, message: Message) -> Result<(), WebSocketError> {
        SinkExt::send(self, message).await
    }

    /// Sends a text message.
    pub async fn send_text(&mut self, text: impl Into<Text>) -> Result<(), WebSocketError> {
        self.send(Message::Text(text.into())).await
    }

    /// Sends a binary message.
    pub async fn send_binary(&mut self, data: impl Into<Bytes>) -> Result<(), WebSocketError> {
        self.send(Message::Binary(data.into())).await
    }

    /// Sends a ping.
    pub async fn ping(&mut self, data: impl Into<Bytes>) -> Result<(), WebSocketError> {
        self.send(Message::Ping(data.into())).await
    }

    /// Sends a pong.
    pub async fn pong(&mut self, data: impl Into<Bytes>) -> Result<(), WebSocketError> {
        self.send(Message::Pong(data.into())).await
    }

    /// Receives the next message.
    ///
    /// Returns [`WebSocketError::Closed`] when the peer sends a close frame,
    /// and [`WebSocketError::AbnormalClosure`] when the connection ends without
    /// one. After either, subsequent calls return
    /// [`WebSocketError::AlreadyClosed`].
    pub async fn receive(&mut self) -> Result<Message, WebSocketError> {
        match StreamExt::next(self).await {
            Some(result) => result,
            None => Err(WebSocketError::AlreadyClosed),
        }
    }

    /// Starts the closing handshake and waits for the peer's close frame.
    ///
    /// The returned future completes successfully once the local side is
    /// cleaned up, even if the peer does not answer within
    /// [`WebSocketConfig::close_timeout`].
    pub async fn close(&mut self, code: CloseCode, reason: impl Into<String>) -> Result<(), WebSocketError> {
        let reason = reason.into();
        if !CloseCode::is_valid_send(code.as_u16()) {
            return Err(WebSocketError::Protocol("invalid close code".into()));
        }
        if reason.len() > 123 {
            return Err(WebSocketError::Protocol("close reason exceeds 123 bytes".into()));
        }
        self.close_inner(Some(code), &reason).await
    }

    /// Starts the closing handshake with no status code.
    pub async fn close_without_code(&mut self) -> Result<(), WebSocketError> {
        self.close_inner(None, "").await
    }

    async fn close_inner(&mut self, code: Option<CloseCode>, reason: &str) -> Result<(), WebSocketError> {
        let result = self.core.close(code, reason).await;
        self._permit.take();
        // `Core::close` already shut the transport down, so the bridge tasks
        // can observe EOF and send `END_STREAM` before they are aborted.
        #[cfg(feature = "http2")]
        if let Some(bridge) = self.bridge.take() {
            bridge.shutdown().await;
        }
        result
    }

    /// Returns the negotiated subprotocol, if any.
    pub fn subprotocol(&self) -> Option<&str> {
        self.subprotocol.as_deref()
    }

    /// Returns the close code received from the peer, if any.
    pub fn close_code(&self) -> Option<CloseCode> {
        self.core.close_info().map(|frame| frame.code)
    }

    /// Returns the close reason received from the peer, if any.
    pub fn close_reason(&self) -> Option<&str> {
        self.core.close_info().map(|frame| frame.reason.as_str())
    }

    /// Returns the handshake response headers.
    pub fn response_headers(&self) -> &HeaderMap {
        &self.response_headers
    }

    /// Returns the WebSocket URL.
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// Returns the HTTP version used for the handshake.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns the connection configuration.
    pub fn config(&self) -> &WebSocketConfig {
        &self.config
    }

    /// Returns `true` for errors that directly report a closed connection.
    ///
    /// Protocol, frame-size, UTF-8, and timeout errors also close the
    /// connection, but are reported as their specific variant.
    pub fn is_closed(&self) -> bool {
        self.core.state() == State::Closed
    }
}

impl fmt::Debug for WebSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSocket")
            .field("url", &self.url)
            .field("version", &self.version)
            .field("subprotocol", &self.subprotocol)
            .field("state", &self.core.state())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Connects a WebSocket.
    ///
    /// The opening handshake uses this client's DNS resolver, TLS
    /// configuration, default headers, and timeouts. WebSocket connections are
    /// dedicated and count against
    /// [`ClientBuilder::max_connections_per_host`](crate::ClientBuilder::max_connections_per_host).
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid URL or configuration, a DNS/connect/TLS
    /// failure, a timeout, or a failed opening handshake.
    ///
    /// # Panics
    ///
    /// Handshake keys are generated from the operating system entropy source
    /// and frame masks use the stdx `random` thread RNG; both panic only if the
    /// operating system cannot provide entropy.
    pub async fn websocket(&self, request: WebSocketRequest) -> Result<WebSocket, Error> {
        handshake::connect(self, request).await
    }
}

#[allow(dead_code)]
#[doc(hidden)]
pub(crate) fn fuzz_frame(data: &[u8]) {
    let _ = frame::parse_header(data, DEFAULT_MAX_FRAME_SIZE);
    let _ = frame::decode_close(data);
    core::fuzz(data, false);
    core::fuzz(data, true);
}

#[allow(dead_code)]
#[doc(hidden)]
pub(crate) fn bench_mask(data: &mut [u8], offset: usize) {
    frame::apply_mask(data, [1, 2, 3, 4], offset);
}

#[allow(dead_code)]
#[doc(hidden)]
pub(crate) fn bench_parse_header(data: &[u8], max: usize) {
    let _ = frame::parse_header(data, max);
}

fn _assert_web_socket_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<WebSocket>();
    assert_send::<WebSocketRequest>();
}

#[cfg(test)]
mod display_tests {
    use super::*;

    #[test]
    fn close_reason_control_characters_are_escaped() {
        let error = WebSocketError::Closed {
            code: Some(CloseCode::NORMAL),
            reason: "line\none\u{1b}[31m".into(),
        };
        let text = error.to_string();
        assert!(!text.contains('\n'));
        assert!(!text.contains('\u{1b}'));
        assert!(text.contains("\\n"));

        let reason = error.close_reason().expect("close reason");
        assert!(reason.as_str().contains('\n'));
        assert!(!reason.escaped().contains('\n'));
    }
}

#[cfg(test)]
mod text_tests {
    use super::*;

    #[test]
    fn rejects_invalid_utf8() {
        assert!(Text::new(Bytes::from_static(&[0xff])).is_err());
        assert!(Text::try_from(vec![b'a', 0xff]).is_err());
    }

    #[test]
    fn round_trips_valid_text() {
        let text = Text::new(Bytes::from_static("hello".as_bytes())).unwrap();
        assert_eq!(text.as_str(), "hello");
        assert_eq!(text, "hello");
        assert_eq!(text.len(), 5);
        assert_eq!(text.as_bytes(), b"hello");
        assert_eq!(text.into_bytes(), Bytes::from_static(b"hello"));
    }

    #[test]
    fn message_text_uses_the_text_type() {
        let message = Message::text("hello");
        assert_eq!(message, Message::Text(Text::from("hello")));
        assert!(message.is_text());
    }
}
