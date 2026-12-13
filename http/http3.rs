//! Client-side HTTP/3 support.
//!
//! HTTP/3 runs over QUIC and is discovered from HTTPS DNS records
//! ([RFC 9460]) and the `Alt-Svc` response header ([RFC 7838]). The client
//! prefers HTTP/3 when an origin advertises it, races QUIC against TCP, and
//! falls back to HTTP/1.1 or HTTP/2 when QUIC is unavailable.
//!
//! [RFC 9460]: https://www.rfc-editor.org/rfc/rfc9460
//! [RFC 7838]: https://www.rfc-editor.org/rfc/rfc7838

mod alt_svc;
pub(crate) mod body;
pub(crate) mod client;
pub(crate) mod connection;
pub mod discovery;
pub mod frame;
pub mod qpack;
pub mod request;
pub mod settings;
pub(crate) mod tls;

use std::{fmt, time::Duration};

pub(crate) use connection::{Http3Config, Http3Pool};

/// HTTP/3 error code: no error.
pub const H3_NO_ERROR: u64 = 0x0100;
/// HTTP/3 error code: general protocol error.
pub const H3_GENERAL_PROTOCOL_ERROR: u64 = 0x0101;
/// HTTP/3 error code: internal error.
pub const H3_INTERNAL_ERROR: u64 = 0x0102;
/// HTTP/3 error code: stream creation error.
pub const H3_STREAM_CREATION_ERROR: u64 = 0x0103;
/// HTTP/3 error code: closed critical stream.
pub const H3_CLOSED_CRITICAL_STREAM: u64 = 0x0104;
/// HTTP/3 error code: frame unexpected.
pub const H3_FRAME_UNEXPECTED: u64 = 0x0105;
/// HTTP/3 error code: frame error.
pub const H3_FRAME_ERROR: u64 = 0x0106;
/// HTTP/3 error code: excessive load.
pub const H3_EXCESSIVE_LOAD: u64 = 0x0107;
/// HTTP/3 error code: ID error.
pub const H3_ID_ERROR: u64 = 0x0108;
/// HTTP/3 error code: settings error.
pub const H3_SETTINGS_ERROR: u64 = 0x0109;
/// HTTP/3 error code: missing settings.
pub const H3_MISSING_SETTINGS: u64 = 0x010a;
/// HTTP/3 error code: request rejected.
pub const H3_REQUEST_REJECTED: u64 = 0x010b;
/// HTTP/3 error code: request cancelled.
pub const H3_REQUEST_CANCELLED: u64 = 0x010c;
/// HTTP/3 error code: request incomplete.
pub const H3_REQUEST_INCOMPLETE: u64 = 0x010d;
/// HTTP/3 error code: message error.
pub const H3_MESSAGE_ERROR: u64 = 0x010e;
/// HTTP/3 error code: connect error.
pub const H3_CONNECT_ERROR: u64 = 0x010f;
/// HTTP/3 error code: version fallback.
pub const H3_VERSION_FALLBACK: u64 = 0x0110;
/// QPACK decompression failed.
pub const QPACK_DECOMPRESSION_FAILED: u64 = 0x0200;
/// QPACK encoder stream could not be interpreted.
pub const QPACK_ENCODER_STREAM_ERROR: u64 = 0x0201;
/// QPACK decoder stream could not be interpreted.
pub const QPACK_DECODER_STREAM_ERROR: u64 = 0x0202;

/// Returns `(connection_error, code)` for a QPACK decoding failure.
///
/// Implementation limits are stream errors (RFC 9204 §7.4); malformed fields
/// are HTTP message errors (RFC 9114 §4.1.2); compression-context failures are
/// connection errors.
pub(crate) fn qpack_failure(error: &qpack::QpackError) -> (bool, u64) {
    use qpack::QpackError;
    match error {
        QpackError::HeaderTooLarge {
            ..
        }
        | QpackError::TooManyFields {
            ..
        } => (false, QPACK_DECOMPRESSION_FAILED),
        QpackError::InvalidHeader
        | QpackError::InvalidStatus
        | QpackError::MissingStatus
        | QpackError::MissingMethod => (false, H3_MESSAGE_ERROR),
        QpackError::Truncated
        | QpackError::BadInteger
        | QpackError::BadPrefix
        | QpackError::Huffman
        | QpackError::InvalidIndex
        | QpackError::Blocked {
            ..
        }
        | QpackError::DynamicTableUnsupported => (true, QPACK_DECOMPRESSION_FAILED),
        QpackError::EncoderStream(_) => (true, QPACK_ENCODER_STREAM_ERROR),
    }
}

/// The default maximum decoded response header section accepted over HTTP/3.
///
/// Many HTTP/3 implementations default to an unlimited decoded field section.
/// A QPACK decoder can otherwise amplify a small compressed header block into a
/// very large decoded one, so this client picks a conservative bound.
pub const DEFAULT_HTTP3_MAX_FIELD_SECTION_SIZE: usize = 64 * 1024;
/// The default idle timeout for an HTTP/3 connection.
pub const DEFAULT_HTTP3_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The default head start given to QUIC when an origin advertises HTTP/3.
pub const DEFAULT_HTTP3_RACE_DELAY: Duration = Duration::from_millis(100);
/// The default time to wait for QUIC after TCP has already connected.
pub const DEFAULT_HTTP3_GRACE: Duration = Duration::from_millis(50);
/// The default time to suppress optimistic HTTP/3 after a failure.
pub const DEFAULT_HTTP3_NEGATIVE_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// The default maximum number of concurrent HTTP/3 request streams per origin.
pub const DEFAULT_HTTP3_MAX_CONCURRENT_STREAMS: usize = 100;

/// Controls whether HTTP/3 may be used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Http3 {
    /// Never use HTTP/3.
    Disabled,
    /// Use HTTP/3 when it is advertised, and optimistically race it against
    /// TCP. Fall back to HTTP/1.1 or HTTP/2 when QUIC is unavailable.
    #[default]
    Auto,
    /// Require HTTP/3. The request fails instead of falling back to TCP.
    Required,
}

/// An error produced by an HTTP/3 operation.
#[derive(Debug, thiserror::Error)]
pub enum Http3Error {
    /// HTTP/3 is not available on this platform or was not compiled in.
    #[error("HTTP/3 is not available")]
    Unsupported,
    /// HTTP/3 requires TLS (`https`).
    #[error("HTTP/3 requires an https URL")]
    RequiresTls,
    /// The QUIC handshake did not negotiate the `h3` ALPN protocol.
    #[error("the server did not negotiate HTTP/3")]
    NoSupportedProtocol,
    /// Establishing the QUIC connection failed.
    #[error("HTTP/3 connect failed: {}", crate::error::sanitize_reason(.0))]
    Connect(String),
    /// The QUIC or TLS handshake failed.
    #[error("HTTP/3 handshake failed: {}", crate::error::sanitize_reason(.0))]
    Handshake(String),
    /// The QUIC connection closed.
    #[error("HTTP/3 connection closed (code {code}): {reason}")]
    ConnectionClosed {
        /// The QUIC or HTTP/3 error code.
        code: u64,
        /// The peer-provided or local reason.
        reason: crate::CloseReason,
    },
    /// A request stream was reset.
    #[error("HTTP/3 stream reset (code {code})")]
    StreamReset {
        /// The HTTP/3 or QUIC stream error code.
        code: u64,
    },
    /// The peer sent GOAWAY; new requests must use a new connection.
    #[error("HTTP/3 connection received GOAWAY")]
    GoAway,
    /// A header section exceeded the configured limit.
    #[error("HTTP/3 header section too large: {size} bytes (limit {max})")]
    HeaderTooLarge {
        /// The observed decoded size.
        size: usize,
        /// The configured limit.
        max: usize,
    },
    /// The server did not enable RFC 8441/9220 extended `CONNECT`.
    #[error("the server did not enable HTTP/3 extended CONNECT")]
    ExtendedConnectNotSupported,
    /// The server sent a malformed response.
    #[error("invalid HTTP/3 response: {}", crate::error::sanitize_reason(.0))]
    InvalidResponse(String),
    /// An I/O operation failed.
    #[error("HTTP/3 I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// The operation exceeded a configured deadline.
    #[error("HTTP/3 request timed out during the {phase}")]
    Timeout {
        /// The phase that timed out.
        phase: crate::error::TimeoutPhase,
    },
}

impl Http3Error {
    /// Returns `true` when the connection or stream is closed.
    pub fn is_closed(&self) -> bool {
        matches!(
            self,
            Http3Error::ConnectionClosed { .. } | Http3Error::GoAway | Http3Error::Io(_)
        )
    }

    /// Returns the connection close reason, if this is a connection close.
    ///
    /// Use [`CloseReason::escaped`](crate::CloseReason::escaped) or the
    /// `Display` implementation before writing the reason to a log.
    pub fn close_reason(&self) -> Option<&crate::CloseReason> {
        match self {
            Http3Error::ConnectionClosed {
                reason, ..
            } => Some(reason),
            _ => None,
        }
    }
}

impl fmt::Display for Http3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Http3::Disabled => "disabled",
            Http3::Auto => "auto",
            Http3::Required => "required",
        })
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;

    #[test]
    fn error_codes_match_rfc_9114() {
        // RFC 9114, Section 8.1.
        assert_eq!(H3_NO_ERROR, 0x0100);
        assert_eq!(H3_GENERAL_PROTOCOL_ERROR, 0x0101);
        assert_eq!(H3_INTERNAL_ERROR, 0x0102);
        assert_eq!(H3_STREAM_CREATION_ERROR, 0x0103);
        assert_eq!(H3_CLOSED_CRITICAL_STREAM, 0x0104);
        assert_eq!(H3_FRAME_UNEXPECTED, 0x0105);
        assert_eq!(H3_FRAME_ERROR, 0x0106);
        assert_eq!(H3_EXCESSIVE_LOAD, 0x0107);
        assert_eq!(H3_ID_ERROR, 0x0108);
        assert_eq!(H3_SETTINGS_ERROR, 0x0109);
        assert_eq!(H3_MISSING_SETTINGS, 0x010a);
        assert_eq!(H3_REQUEST_REJECTED, 0x010b);
        assert_eq!(H3_REQUEST_CANCELLED, 0x010c);
        assert_eq!(H3_REQUEST_INCOMPLETE, 0x010d);
        assert_eq!(H3_MESSAGE_ERROR, 0x010e);
        assert_eq!(H3_CONNECT_ERROR, 0x010f);
        assert_eq!(H3_VERSION_FALLBACK, 0x0110);
        assert_eq!(QPACK_DECOMPRESSION_FAILED, 0x0200);
        assert_eq!(QPACK_ENCODER_STREAM_ERROR, 0x0201);
        assert_eq!(QPACK_DECODER_STREAM_ERROR, 0x0202);
    }

    #[test]
    fn connection_reason_control_characters_are_escaped() {
        let error = Http3Error::ConnectionClosed {
            code: 0,
            reason: "line\none\u{1b}[31m".into(),
        };
        let text = error.to_string();
        assert!(!text.contains('\n'));
        assert!(!text.contains('\u{1b}'));

        let reason = error.close_reason().expect("close reason");
        assert!(reason.as_str().contains('\n'));
        assert!(!reason.escaped().contains('\n'));
    }
}
