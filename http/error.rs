//! Error types returned by [`crate::Client`].

use std::{borrow::Cow, fmt};

#[cfg(feature = "websocket")]
use crate::websocket::{HandshakeError, WebSocketError};

/// An error returned by a custom [`crate::DnsResolver`].
pub type DnsError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Escapes control characters in peer-provided text.
///
/// Error messages are commonly logged; a malicious peer must not be able to
/// inject newlines or terminal escape sequences through a close reason.
pub(crate) fn sanitize_reason(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len());
    for character in reason.chars() {
        if is_unsafe_reason_char(character) {
            for escaped in character.escape_default() {
                out.push(escaped);
            }
        } else {
            out.push(character);
        }
    }
    out
}

/// Control characters and Unicode format characters (bidi overrides, zero-width
/// joiners, BOM) can spoof or break a log line. Escape both classes.
fn is_unsafe_reason_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
        )
}

/// A peer-provided close or error reason.
///
/// The raw text is available through [`as_str`](Self::as_str). Control
/// characters are escaped by [`escaped`](Self::escaped) and by the `Display`
/// implementation, so a reason can be written to logs without injecting
/// newlines or terminal escape sequences.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CloseReason(String);

impl CloseReason {
    /// Creates a close reason from peer-provided text.
    pub fn new(reason: impl Into<String>) -> Self {
        CloseReason(reason.into())
    }

    /// Returns the raw reason exactly as received.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the reason with control characters escaped.
    ///
    /// No allocation is made when the reason contains no control characters.
    pub fn escaped(&self) -> Cow<'_, str> {
        if self.0.chars().any(is_unsafe_reason_char) {
            Cow::Owned(sanitize_reason(&self.0))
        } else {
            Cow::Borrowed(&self.0)
        }
    }

    /// Returns the reason length in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` when the peer sent no reason.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Consumes the reason and returns the raw text.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for CloseReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.escaped())
    }
}

impl std::ops::Deref for CloseReason {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for CloseReason {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for CloseReason {
    fn from(value: String) -> Self {
        CloseReason(value)
    }
}

impl From<&str> for CloseReason {
    fn from(value: &str) -> Self {
        CloseReason(value.to_owned())
    }
}

impl PartialEq<str> for CloseReason {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for CloseReason {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for CloseReason {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

/// The phase of a request that timed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutPhase {
    /// Resolving the host name with DNS.
    Dns,
    /// Establishing a TCP connection.
    Connect,
    /// Performing the TLS handshake.
    Tls,
    /// Waiting for a pooled connection or an HTTP/3 stream permit.
    Acquire,
    /// Waiting for the protocol encoder to accept the request (stream credit,
    /// a pending HTTP/2 stream slot, or a blocked request-body write).
    Write,
    /// Waiting for response headers after the request body was written.
    Headers,
    /// Waiting for the next chunk of the response body.
    Read,
    /// The overall request deadline.
    Total,
}

impl fmt::Display for TimeoutPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            TimeoutPhase::Dns => "DNS lookup",
            TimeoutPhase::Connect => "connect",
            TimeoutPhase::Tls => "TLS handshake",
            TimeoutPhase::Acquire => "connection acquisition",
            TimeoutPhase::Write => "request write",
            TimeoutPhase::Headers => "response headers",
            TimeoutPhase::Read => "response body read",
            TimeoutPhase::Total => "total request",
        };
        f.write_str(name)
    }
}

/// An error produced by the HTTP client.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The request URL is invalid.
    #[error("invalid URL: {0}")]
    InvalidUrl(#[from] url::ParseError),
    /// Only `http` and `https` URLs are supported.
    #[error("unsupported URL scheme `{0}`")]
    UnsupportedScheme(String),
    /// A header name is invalid.
    #[error("invalid header name: {0}")]
    InvalidHeaderName(#[from] crate::http_types::header::InvalidHeaderName),
    /// A header value is invalid.
    #[error("invalid header value: {0}")]
    InvalidHeaderValue(#[from] crate::http_types::header::InvalidHeaderValue),
    /// The request target is invalid.
    #[error("invalid request target: {0}")]
    InvalidUri(#[from] crate::http_types::InvalidUri),
    /// A request could not be constructed.
    #[error("invalid request: {0}")]
    Http(crate::http_types::Error),
    /// A request contains too many headers.
    #[error("too many headers (limit {limit})")]
    TooManyHeaders {
        /// The configured header limit.
        limit: usize,
    },
    /// A DNS lookup failed.
    #[error("DNS lookup failed: {0}")]
    Dns(#[source] DnsError),
    /// An I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// TLS configuration or handshake failed.
    #[error("TLS error: {0}")]
    Tls(#[from] rustls::Error),
    /// The HTTP/1.1 codec failed.
    #[error(transparent)]
    Http1(#[from] crate::http1::Error),
    /// The HTTP/2 implementation failed.
    #[error(transparent)]
    Http2(#[from] crate::http2::Error),
    /// Verbatim request framing is not supported by the selected protocol yet.
    #[error("unsupported request framing: {0}")]
    UnsupportedFraming(String),
    /// Connecting to the server failed.
    #[error("connection failed: {0}")]
    Connect(String),
    /// The request exceeded a configured deadline.
    #[error("request timed out during the {phase}")]
    Timeout {
        /// The phase that exceeded its deadline.
        phase: TimeoutPhase,
    },
    /// A redirect chain exceeded the configured limit.
    #[error("too many redirects (limit {limit})")]
    TooManyRedirects {
        /// The configured redirect limit.
        limit: usize,
    },
    /// A redirect requires replaying a request body that is a single-use
    /// stream.
    #[error("cannot follow redirect with status {status} because the request body cannot be replayed")]
    NonReplayableBodyRedirect {
        /// The redirect status that requires the request body.
        status: crate::http_types::StatusCode,
    },
    /// The server returned a response that could not be processed.
    #[error("invalid response: {0}")]
    InvalidResponse(String),
    /// The response body exceeds the configured limit.
    #[error("response body exceeds the limit of {limit} bytes")]
    BodyTooLarge {
        /// The configured limit.
        limit: usize,
    },
    /// JSON encoding or decoding failed.
    #[cfg(feature = "json")]
    #[error("JSON error: {0}")]
    Json(#[from] json::Error),
    /// The WebSocket opening handshake failed.
    #[cfg(feature = "websocket")]
    #[error("WebSocket handshake failed: {0}")]
    WebSocketHandshake(#[from] HandshakeError),
    /// A WebSocket operation failed.
    #[cfg(feature = "websocket")]
    #[error(transparent)]
    WebSocket(#[from] WebSocketError),
    /// The WebSocket URL is invalid.
    #[cfg(feature = "websocket")]
    #[error("invalid WebSocket URL: {0}")]
    WebSocketUrl(String),
    /// The WebSocket configuration is invalid.
    #[cfg(feature = "websocket")]
    #[error("invalid WebSocket configuration: {0}")]
    WebSocketConfig(String),
    /// An HTTP/3 operation failed.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    #[error(transparent)]
    Http3(#[from] crate::http3::Http3Error),
}

impl Error {
    /// Returns `true` when this error was caused by a timeout.
    pub fn is_timeout(&self) -> bool {
        match self {
            Error::Timeout {
                ..
            } => true,
            #[cfg(feature = "websocket")]
            Error::WebSocket(WebSocketError::Timeout {
                ..
            }) => true,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            Error::Http3(crate::http3::Http3Error::Timeout {
                ..
            }) => true,
            _ => false,
        }
    }

    /// Returns `true` when the error indicates a closed or canceled connection.
    pub fn is_connection_closed(&self) -> bool {
        match self {
            Error::Http2(err) => match err {
                crate::http2::Error::Closed
                | crate::http2::Error::Cancelled
                | crate::http2::Error::GoAway {
                    ..
                }
                | crate::http2::Error::StreamReset {
                    ..
                }
                | crate::http2::Error::RefusedStream(_) => true,
                crate::http2::Error::Io(err) => matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof
                ),
                _ => false,
            },
            Error::Http1(err) => match err {
                crate::http1::Error::Closed | crate::http1::Error::Cancelled => true,
                crate::http1::Error::Io(err) => matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof
                ),
                _ => false,
            },
            Error::Io(err) => matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::UnexpectedEof
            ),
            #[cfg(feature = "websocket")]
            Error::WebSocket(err) => err.is_closed(),
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            Error::Http3(err) => err.is_closed(),
            _ => false,
        }
    }

    /// Returns `true` when the error happened before any response was received.
    pub fn is_connect(&self) -> bool {
        match self {
            Error::Connect(_) | Error::Dns(_) | Error::Tls(_) => true,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            Error::Http3(
                crate::http3::Http3Error::Connect(_)
                | crate::http3::Http3Error::Handshake(_)
                | crate::http3::Http3Error::Unsupported,
            ) => true,
            _ => false,
        }
    }
}

impl From<DnsError> for Error {
    fn from(error: DnsError) -> Self {
        Error::Dns(error)
    }
}

impl From<std::convert::Infallible> for Error {
    fn from(error: std::convert::Infallible) -> Self {
        match error {}
    }
}

impl From<crate::http_types::Error> for Error {
    fn from(error: crate::http_types::Error) -> Self {
        match error {
            crate::http_types::Error::InvalidHeaderName(error) => Error::InvalidHeaderName(error),
            crate::http_types::Error::InvalidHeaderValue(error) => Error::InvalidHeaderValue(error),
            crate::http_types::Error::InvalidUri(error) => Error::InvalidUri(error),
            other => Error::Http(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_reason_exposes_raw_and_escaped_text() {
        let reason = CloseReason::new("line\none\u{1b}[31m");
        assert_eq!(reason.as_str(), "line\none\u{1b}[31m");
        assert!(!reason.escaped().contains('\n'));
        assert!(!reason.escaped().contains('\u{1b}'));
        assert!(!reason.to_string().contains('\n'));
        assert_eq!(reason.len(), 13);
    }

    #[test]
    fn close_reason_escapes_unicode_format_characters() {
        let reason = CloseReason::new("safe\u{202e}txet\u{200b}hidden");
        let escaped = reason.escaped();
        assert!(!escaped.contains('\u{202e}'));
        assert!(!escaped.contains('\u{200b}'));
        assert!(escaped.contains("\\u{202e}"));
        assert!(escaped.contains("\\u{200b}"));
    }

    #[test]
    fn clean_close_reason_borrows_without_escaping() {
        let reason = CloseReason::from("done");
        assert!(matches!(reason.escaped(), Cow::Borrowed("done")));
        assert_eq!(reason, "done");
        assert_eq!(reason.into_string(), "done");
    }
}
