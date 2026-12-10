//! HTTP/2 frame codec, HPACK, and client connection.
//!
//! The low-level frame and header codecs are public. The connection driver is
//! crate-private and is used by the high-level client and the WebSocket layer.
//!
//! # Protocol behaviour
//!
//! - A response with status `101` is rejected: HTTP/2 switches protocols with
//!   RFC 8441 extended `CONNECT`, not with `101 Switching Protocols`.
//! - Dropping a response body sends `RST_STREAM` with `CANCEL`, so an aborted
//!   download does not leak the stream or the connection.
//! - `SETTINGS_ENABLE_PUSH` is a client-only setting. A server that sends it is
//!   treated as having committed a connection error.
//! - A declared `Content-Length` is enforced even when the stream ends through
//!   trailers or a reset, so a truncated body is never reported as a clean EOF.
//! - The decoder accepts a bounded 4096-byte HPACK dynamic table. Header blocks
//!   for cancelled or closed streams are still parsed to keep the compression
//!   context synchronized. A block that cannot be decoded completely is a
//!   connection error of type `COMPRESSION_ERROR`; semantic header errors are
//!   stream errors and send `RST_STREAM`.

pub(crate) mod conn;
pub mod frame;
pub mod hpack;
pub mod settings;

pub use conn::{IncomingBody, IncomingResponse, SendRequest, handshake};
pub use frame::{Frame, FrameDecoder, FrameType};
pub use hpack::{HpackDecoder, HpackEncoder, RequestHead};
pub use settings::{SettingId, Settings};

/// The HTTP/2 client connection preface.
pub const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// The default maximum frame size we advertise.
pub const DEFAULT_MAX_FRAME_SIZE: u32 = 16 * 1024;
/// The default initial stream/connection window.
pub const DEFAULT_INITIAL_WINDOW_SIZE: u32 = 65_535;
/// The default maximum decoded header list size we advertise.
pub const DEFAULT_MAX_HEADER_LIST_SIZE: usize = 64 * 1024;
/// The default maximum number of header fields we accept.
pub const DEFAULT_MAX_HEADER_FIELDS: usize = 128;
/// The default maximum encoded header block we accept.
///
/// A live response that exceeds this block size, or whose decoded list exceeds
/// [`DEFAULT_MAX_HEADER_LIST_SIZE`] or [`DEFAULT_MAX_HEADER_FIELDS`], closes
/// the connection. HPACK state is connection-wide, so a partially decoded
/// block cannot be safely skipped. Blocks for already-closed client streams
/// are still parsed and discarded to keep that state synchronized.
///
/// Note that Huffman encoding can expand a decoded byte to as much as 30 bits
/// (3.75x), so this is a strict wire-size bound rather than an exact multiple
/// of the decoded limit.
pub const DEFAULT_MAX_HEADER_BLOCK: usize = 64 * 1024;

/// Errors produced by the HTTP/2 implementation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The connection failed at the I/O layer.
    #[error("HTTP/2 I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The connection is closed.
    #[error("HTTP/2 connection closed")]
    Closed,
    /// The peer violated the protocol.
    #[error("HTTP/2 protocol error: {0}")]
    Protocol(String),
    /// A frame is malformed.
    #[error("HTTP/2 frame error: {0}")]
    Frame(#[from] frame::FrameError),
    /// HPACK decoding failed.
    #[error("HTTP/2 header compression error: {0}")]
    Hpack(#[from] hpack::HpackError),
    /// The peer sent GOAWAY.
    #[error("HTTP/2 GOAWAY: last stream {last_stream_id}, error {error_code}")]
    GoAway {
        /// The last stream ID the peer will process.
        last_stream_id: u32,
        /// The peer's error code.
        error_code: u32,
    },
    /// A stream was reset.
    #[error("HTTP/2 stream {stream_id} reset with error {error_code}")]
    StreamReset {
        /// The stream ID.
        stream_id: u32,
        /// The reset error code.
        error_code: u32,
    },
    /// The peer refused a stream.
    #[error("HTTP/2 stream refused: {0}")]
    RefusedStream(u32),
    /// The request was cancelled.
    #[error("HTTP/2 request cancelled")]
    Cancelled,
    /// A header section exceeded a limit.
    #[error("HTTP/2 header section exceeds {limit} bytes")]
    HeaderTooLarge {
        /// The configured limit.
        limit: usize,
    },
    /// Too many header fields.
    #[error("too many HTTP/2 header fields (limit {limit})")]
    TooManyHeaders {
        /// The configured limit.
        limit: usize,
    },
    /// A flow-control violation.
    #[error("HTTP/2 flow-control error: {0}")]
    FlowControl(String),
}
