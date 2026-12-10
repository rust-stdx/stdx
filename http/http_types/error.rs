//! Errors produced while constructing HTTP messages.

use std::{convert::Infallible, error::Error as StdError, fmt};

use super::{header, method, status, uri};

/// An error produced by a message builder or by URI/header parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The method token is invalid.
    InvalidMethod(method::InvalidMethod),
    /// The request target is invalid.
    InvalidUri(uri::InvalidUri),
    /// A header name is invalid.
    InvalidHeaderName(header::InvalidHeaderName),
    /// A header value is invalid.
    InvalidHeaderValue(header::InvalidHeaderValue),
    /// A status code is outside `100..=999`.
    InvalidStatusCode(status::InvalidStatusCode),
    /// The message contains too many header fields.
    TooManyHeaders,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidMethod(error) => error.fmt(f),
            Error::InvalidUri(error) => error.fmt(f),
            Error::InvalidHeaderName(error) => error.fmt(f),
            Error::InvalidHeaderValue(error) => error.fmt(f),
            Error::InvalidStatusCode(error) => error.fmt(f),
            Error::TooManyHeaders => f.write_str("too many HTTP header fields"),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Error::InvalidMethod(error) => Some(error),
            Error::InvalidUri(error) => Some(error),
            Error::InvalidHeaderName(error) => Some(error),
            Error::InvalidHeaderValue(error) => Some(error),
            Error::InvalidStatusCode(error) => Some(error),
            Error::TooManyHeaders => None,
        }
    }
}

impl From<Infallible> for Error {
    fn from(error: Infallible) -> Self {
        match error {}
    }
}

impl From<method::InvalidMethod> for Error {
    fn from(error: method::InvalidMethod) -> Self {
        Error::InvalidMethod(error)
    }
}

impl From<uri::InvalidUri> for Error {
    fn from(error: uri::InvalidUri) -> Self {
        Error::InvalidUri(error)
    }
}

impl From<header::InvalidHeaderName> for Error {
    fn from(error: header::InvalidHeaderName) -> Self {
        Error::InvalidHeaderName(error)
    }
}

impl From<header::InvalidHeaderValue> for Error {
    fn from(error: header::InvalidHeaderValue) -> Self {
        Error::InvalidHeaderValue(error)
    }
}

impl From<status::InvalidStatusCode> for Error {
    fn from(error: status::InvalidStatusCode) -> Self {
        Error::InvalidStatusCode(error)
    }
}

impl From<header::MaxSizeReached> for Error {
    fn from(_: header::MaxSizeReached) -> Self {
        Error::TooManyHeaders
    }
}
