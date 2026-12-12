//! Error types shared by the sans-IO core and the async facade.

use alloc::string::String;
use core::fmt;

/// Returned when a [`VarInt`](crate::VarInt) would exceed `2^62 - 1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VarIntBoundsExceeded;

impl fmt::Display for VarIntBoundsExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("value exceeds the QUIC variable-integer maximum (2^62 - 1)")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for VarIntBoundsExceeded {}

/// A QUIC transport error code (RFC 9000 §20.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportErrorCode(u64);

impl TransportErrorCode {
    /// No error.
    pub const NO_ERROR: Self = Self(0x00);
    /// An internal error occurred.
    pub const INTERNAL_ERROR: Self = Self(0x01);
    /// The connection was used for an invalid operation.
    pub const CONNECTION_REFUSED: Self = Self(0x02);
    /// Flow-control limits were exceeded.
    pub const FLOW_CONTROL_ERROR: Self = Self(0x03);
    /// A stream limit was exceeded.
    pub const STREAM_LIMIT_ERROR: Self = Self(0x04);
    /// A stream was used in an invalid state.
    pub const STREAM_STATE_ERROR: Self = Self(0x05);
    /// The final size of a stream changed.
    pub const FINAL_SIZE_ERROR: Self = Self(0x06);
    /// A frame was malformed.
    pub const FRAME_ENCODING_ERROR: Self = Self(0x07);
    /// A transport parameter was invalid.
    pub const TRANSPORT_PARAMETER_ERROR: Self = Self(0x08);
    /// The peer used too many connection IDs.
    pub const CONNECTION_ID_LIMIT_ERROR: Self = Self(0x09);
    /// The protocol was violated.
    pub const PROTOCOL_VIOLATION: Self = Self(0x0a);
    /// An address-validation token was invalid.
    pub const INVALID_TOKEN: Self = Self(0x0b);
    /// An application error code was used at the transport layer.
    pub const APPLICATION_ERROR: Self = Self(0x0c);
    /// The CRYPTO buffer limit was exceeded.
    pub const CRYPTO_BUFFER_EXCEEDED: Self = Self(0x0d);
    /// The peer violated the key update rules.
    pub const KEY_UPDATE_ERROR: Self = Self(0x0e);
    /// A key's AEAD confidentiality or integrity limit was reached.
    pub const AEAD_LIMIT_REACHED: Self = Self(0x0f);
    /// No viable network path exists.
    pub const NO_VIABLE_PATH: Self = Self(0x10);
    /// A TLS alert, encoded as `0x0100 | alert`.
    pub const fn crypto(alert: u8) -> Self {
        Self(0x0100 | alert as u64)
    }

    /// Creates a code from a wire value.
    pub const fn from_u64(value: u64) -> Self {
        Self(value)
    }

    /// Returns the wire value.
    pub const fn into_inner(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TransportErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "transport error {:#x}", self.0)
    }
}

/// An error that closes a QUIC connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    /// The wire error code.
    pub code: TransportErrorCode,
    /// The frame type that caused the error, if known.
    pub frame: Option<u64>,
    /// A short, human-readable reason. Never interpreted as a format string.
    pub reason: String,
}

impl TransportError {
    /// Creates a new transport error.
    pub fn new(code: TransportErrorCode, reason: impl Into<String>) -> Self {
        Self {
            code,
            frame: None,
            reason: reason.into(),
        }
    }

    /// Sets the frame type associated with the error.
    pub fn with_frame(mut self, frame: u64) -> Self {
        self.frame = Some(frame);
        self
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.code)?;
        if !self.reason.is_empty() {
            write!(f, ": {}", self.reason)?;
        }
        Ok(())
    }
}

#[cfg(feature = "std")]
impl std::error::Error for TransportError {}

/// An error returned by the async connection facade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionError {
    /// The connection was closed by the peer or by the local endpoint.
    ConnectionClosed {
        /// The transport or application code.
        code: u64,
        /// The peer-provided or local reason.
        reason: String,
    },
    /// The connection timed out.
    TimedOut,
    /// The handshake failed.
    Handshake(String),
    /// The endpoint was closed.
    LocallyClosed,
    /// A stream was reset by the peer.
    StreamReset {
        /// The application error code.
        code: u64,
    },
    /// The connection is not yet established.
    NotConnected,
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectionClosed {
                code,
                reason,
            } => {
                write!(f, "connection closed (code {code})")?;
                if !reason.is_empty() {
                    write!(f, ": {reason}")?;
                }
                Ok(())
            }
            Self::TimedOut => f.write_str("connection timed out"),
            Self::Handshake(reason) => write!(f, "handshake failed: {reason}"),
            Self::LocallyClosed => f.write_str("endpoint closed"),
            Self::StreamReset {
                code,
            } => write!(f, "stream reset (code {code})"),
            Self::NotConnected => f.write_str("connection is not established"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ConnectionError {}

/// An error returned when reading from a QUIC stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The stream was reset by the peer.
    Reset(u64),
    /// The stream was stopped by the peer.
    Stopped(u64),
    /// The connection closed.
    ConnectionLost(ConnectionError),
    /// The stream is not readable.
    ClosedStream,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reset(code) => write!(f, "stream reset (code {code})"),
            Self::Stopped(code) => write!(f, "stream stopped (code {code})"),
            Self::ConnectionLost(error) => write!(f, "{error}"),
            Self::ClosedStream => f.write_str("stream is closed"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ReadError {}

/// An error returned when reading exactly a number of bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadExactError {
    /// A lower-level read failed.
    ReadError(ReadError),
    /// The stream ended before the requested number of bytes arrived.
    FinishedEarly(usize),
}

impl fmt::Display for ReadExactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadError(error) => write!(f, "{error}"),
            Self::FinishedEarly(n) => write!(f, "stream ended {n} bytes early"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ReadExactError {}

/// An error returned when writing to a QUIC stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// The stream was reset locally or by the peer.
    ClosedStream,
    /// The connection closed.
    ConnectionLost(ConnectionError),
    /// The stream was stopped by the peer.
    Stopped(u64),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClosedStream => f.write_str("stream is closed"),
            Self::ConnectionLost(error) => write!(f, "{error}"),
            Self::Stopped(code) => write!(f, "stream stopped (code {code})"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for WriteError {}

/// An error returned when opening or accepting a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    /// The connection closed.
    ConnectionLost(ConnectionError),
    /// The peer's stream limit was reached.
    StreamLimit,
    /// The stream does not exist.
    UnknownStream,
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectionLost(error) => write!(f, "{error}"),
            Self::StreamLimit => f.write_str("stream limit reached"),
            Self::UnknownStream => f.write_str("unknown stream"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for StreamError {}

/// An error returned when sending a datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendDatagramError {
    /// The peer does not support the DATAGRAM extension.
    UnsupportedByPeer,
    /// The datagram is larger than the negotiated maximum.
    TooLarge,
    /// The send queue is full.
    Full,
    /// The connection closed.
    ConnectionLost(ConnectionError),
}

impl fmt::Display for SendDatagramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedByPeer => f.write_str("peer does not support QUIC datagrams"),
            Self::TooLarge => f.write_str("datagram is too large"),
            Self::Full => f.write_str("datagram send queue is full"),
            Self::ConnectionLost(error) => write!(f, "{error}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for SendDatagramError {}
