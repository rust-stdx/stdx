//! Errors returned by the DNS resolver.

use crate::wire::{DecodeError, EncodeError};

/// An error produced while resolving a DNS name.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The network operation failed.
    #[error("DNS I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A DNS message could not be decoded.
    #[error("DNS decode error: {0}")]
    Decode(#[from] DecodeError),
    /// A DNS message could not be encoded.
    #[error("DNS encode error: {0}")]
    Encode(#[from] EncodeError),
    /// The query exceeded its per-server timeout.
    #[error("DNS query timed out")]
    Timeout,
    /// No name servers are configured.
    #[error("no DNS name servers are configured")]
    NoNameServers,
    /// The response ID did not match the query ID.
    #[error("DNS response ID does not match the query")]
    IdMismatch,
    /// The response question did not match the query question.
    #[error("DNS response question does not match the query")]
    QuestionMismatch,
    /// A response was marked truncated on a transport where a complete answer
    /// was required (TCP or DNS-over-HTTPS).
    #[error("DNS response is truncated")]
    Truncated,
    /// A response exceeded the maximum accepted size.
    #[error("DNS response exceeds {limit} bytes")]
    MessageTooLarge {
        /// The maximum accepted size.
        limit: usize,
    },
    /// The server returned a non-success response code.
    #[error("DNS server returned {code}")]
    Response {
        /// The response code reported by the server.
        code: String,
    },
    /// A CNAME or HTTPS alias chain exceeded its bound.
    #[error("DNS alias chain is too long")]
    AliasLoop,
    /// No records were found for the requested name.
    #[error("no DNS records found for `{name}`")]
    NoRecords {
        /// The queried name.
        name: String,
    },
    /// A name could not be parsed.
    #[error("invalid DNS name `{name}`: {reason}")]
    InvalidName {
        /// The rejected name.
        name: String,
        /// The parser's error message.
        reason: String,
    },
    /// A DNS-over-HTTPS exchange failed.
    #[error("DNS-over-HTTPS error: {0}")]
    Doh(String),
    /// The resolver configuration is invalid.
    #[error("DNS configuration error: {0}")]
    Config(String),
    /// The operating system random number generator failed.
    #[error("DNS random number generator failed: {0}")]
    Random(String),
    /// An error shared with another waiter in a deduplicated lookup.
    ///
    /// Match the inner error if you need a specific variant; the outer variant
    /// only indicates that other callers are observing the same allocation.
    #[error("{0}")]
    Shared(std::sync::Arc<Error>),
}

impl Error {
    /// Returns whether this error indicates that the server did not produce a
    /// usable response, as opposed to a valid response carrying an error.
    pub(crate) fn is_transport(&self) -> bool {
        matches!(self, Error::Io(_) | Error::Timeout)
    }
}
