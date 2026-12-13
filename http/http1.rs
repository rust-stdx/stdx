//! HTTP/1.1 codec and client connection.
//!
//! This module is intentionally usable without the high-level [`crate::Client`]:
//! the parsers, encoders, and the connection driver are public so other
//! packages can use the low-level HTTP/1.1 implementation directly.
//!
//! The codec is strict about message framing. It rejects header folding,
//! conflicting `Content-Length` values, invalid chunk framing, oversized
//! header sections, and body-length mismatches instead of guessing.
//!
//! The connection driver accumulates head bytes in a buffer that grows with
//! the received data and stops at [`Limits::max_header_bytes`]; body chunks
//! are sliced from that buffer and bounded by the chunk/trailer limits. Bare
//! LF line endings are accepted by default; enable [`Limits::require_crlf`] to
//! reject them.

pub mod chunked;
pub(crate) mod conn;
pub mod decode;
pub mod encode;

pub use chunked::{ChunkedDecoder, ChunkedError, ChunkedLimits, ChunkedOutput};
pub use conn::{IncomingBody, IncomingResponse, SendRequest, Upgrade, Upgraded, handshake};
pub use decode::{
    BodyLength, HeadEndScanner, Limits, RequestHead, ResponseHead, find_head_end, parse_request_head_bytes,
    parse_response_head_bytes,
};
pub use encode::{RequestFraming, encode_request, encode_request_head};

/// Errors produced by the HTTP/1.1 codec.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The message is not complete yet.
    #[error("incomplete HTTP/1 message")]
    Incomplete,
    /// The status line is malformed.
    #[error("invalid HTTP/1 status line: {0}")]
    BadStatusLine(String),
    /// A header line is malformed.
    #[error("invalid HTTP/1 header: {0}")]
    BadHeader(String),
    /// The header section exceeds the configured limit.
    #[error("HTTP/1 header section exceeds {limit} bytes")]
    HeaderTooLarge {
        /// The configured limit.
        limit: usize,
    },
    /// There are more headers than the configured limit allows.
    #[error("too many HTTP/1 headers (limit {limit})")]
    TooManyHeaders {
        /// The configured limit.
        limit: usize,
    },
    /// The body framing is invalid or ambiguous.
    #[error("invalid HTTP/1 body framing: {0}")]
    BadFraming(String),
    /// The body was shorter or longer than its declared length.
    #[error("HTTP/1 body length mismatch: expected {expected}, got {actual}")]
    BodyLengthMismatch {
        /// The declared length.
        expected: u64,
        /// The received length.
        actual: u64,
    },
    /// Chunked body decoding failed.
    #[error("chunked encoding error: {0}")]
    Chunked(#[from] ChunkedError),
    /// The connection failed at the I/O layer.
    #[error("HTTP/1 I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The connection was closed.
    #[error("HTTP/1 connection closed")]
    Closed,
    /// The request future was cancelled before a response was received.
    #[error("HTTP/1 request cancelled")]
    Cancelled,
    /// The request cannot be encoded faithfully.
    #[error("unsupported HTTP/1 request framing: {0}")]
    UnsupportedFraming(String),
}
