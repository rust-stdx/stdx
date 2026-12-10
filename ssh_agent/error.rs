//! Errors returned by the SSH agent client and its protocol parser.

use alloc::string::String;

use thiserror::Error;

use crate::protocol::MessageType;

/// An error returned while parsing an SSH agent frame.
///
/// Every parser in this crate is bounds checked. Malformed input produces one
/// of these errors instead of a panic.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProtocolError {
    /// The input ended before the four-byte frame length.
    #[error("message is shorter than the 4-byte length prefix")]
    ShortHeader,

    /// The frame length field was zero, which is not a valid SSH agent frame.
    #[error("message length is zero")]
    ZeroLength,

    /// The frame length exceeds the configured limit.
    #[error("message length {length} exceeds limit {limit}")]
    TooLarge {
        /// The length advertised by the peer.
        length: usize,
        /// The configured maximum frame length.
        limit: usize,
    },

    /// The input ended in the middle of a frame.
    #[error("truncated message")]
    Truncated,

    /// Bytes remained after a complete message.
    #[error("trailing bytes after message")]
    TrailingBytes,

    /// The advertised identity count exceeds the configured limit or the
    /// number of bytes available in the response.
    #[error("too many identities: {0}")]
    TooManyIdentities(usize),

    /// A string length did not fit in the remaining input.
    #[error("invalid string length")]
    InvalidStringLength,

    /// A string field that must be UTF-8 was not valid UTF-8.
    #[error("invalid UTF-8 in {0}")]
    InvalidUtf8(&'static str),

    /// A length or offset could not be represented.
    #[error("value is too large")]
    Overflow,

    /// A signature blob was empty or structurally invalid.
    #[error("invalid signature blob")]
    InvalidSignature,

    /// A public key blob was structurally invalid.
    #[error("invalid key blob")]
    InvalidKey,

    /// An algorithm name was longer than the implementation limit.
    #[error("algorithm name is too long")]
    AlgorithmTooLong,

    /// An algorithm name contains bytes outside the printable ASCII range.
    #[error("algorithm name contains invalid bytes")]
    InvalidAlgorithm,

    /// An extension response carried a different extension name.
    #[error("unexpected extension name")]
    UnexpectedExtensionName,

    /// The agent returned more extension names than the implementation limit.
    #[error("too many extension names")]
    TooManyExtensions,
}

/// An error returned by the SSH agent client.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// The agent refused the request.
    ///
    /// The agent protocol does not expose a reason. Common causes are a key
    /// that is not loaded, a locked agent, a denied confirmation prompt, or a
    /// destination-constraint violation.
    #[error("the SSH agent refused the request")]
    AgentFailure,

    /// The agent does not support the requested extension.
    #[error("the SSH agent does not support this extension")]
    ExtensionUnsupported,

    /// The agent supports the extension, but the operation failed.
    #[error("the SSH agent extension failed")]
    ExtensionFailure,

    /// The agent replied with a message type that is invalid for the request.
    #[error("unexpected response from SSH agent: expected {expected}, got {got}")]
    UnexpectedResponse {
        /// The response that the client expected.
        expected: &'static str,
        /// The response that the agent sent.
        got: MessageType,
    },

    /// The signature algorithm returned by the agent does not match the key
    /// and signature flags that were requested.
    #[error("SSH agent returned signature algorithm {returned}; expected {expected}")]
    AlgorithmMismatch {
        /// The algorithm that the request selected.
        expected: String,
        /// The algorithm that the agent returned.
        returned: String,
    },

    /// The key or signature algorithm is not supported by this implementation.
    #[error("unsupported SSH algorithm: {0}")]
    UnsupportedAlgorithm(String),

    /// A response frame exceeds the configured limit.
    #[error("SSH agent frame is too large (limit {limit} bytes)")]
    FrameTooLarge {
        /// The configured maximum frame length.
        limit: usize,
    },

    /// A request would not fit in the configured frame limit or in the
    /// protocol's 32-bit length field.
    #[error("request is too large for the SSH agent")]
    RequestTooLarge,

    /// An I/O operation on the agent connection failed.
    #[error("I/O error while talking to the SSH agent")]
    Io(#[from] std::io::Error),

    /// An I/O operation did not complete within the configured timeout.
    #[error("SSH agent operation timed out")]
    Timeout,

    /// The connection encountered a protocol or I/O error and must not be
    /// reused.
    #[error("the SSH agent connection is no longer usable")]
    ConnectionClosed,

    /// A signature did not verify against the supplied key and data.
    #[error("invalid signature")]
    InvalidSignature,

    /// A public key blob was malformed.
    #[error("malformed public key: {0}")]
    MalformedKey(&'static str),

    /// A caller-supplied value is invalid.
    #[error("invalid input: {0}")]
    InvalidInput(&'static str),

    /// The frame parser rejected the agent's response.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
}

/// The result type used by this crate.
pub type Result<T> = core::result::Result<T, Error>;
