//! Server-side errors and their HTTP responses.

use crate::http_types::{Response, StatusCode};

/// An error produced while accepting or serving a connection, or by a handler.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The listener could not be created.
    #[error("listener error: {0}")]
    Listener(String),
    /// A protocol or message error.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// An I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// TLS configuration or handshake failed.
    #[error("TLS error: {0}")]
    Tls(#[from] rustls::Error),
    /// The request head exceeded a limit.
    #[error("request head exceeds {limit} bytes")]
    HeaderTooLarge {
        /// The configured limit.
        limit: usize,
    },
    /// The request target exceeded a limit.
    #[error("request target too long")]
    UriTooLong,
    /// The request body exceeded a limit.
    #[error("request body exceeds {limit} bytes")]
    BodyTooLarge {
        /// The configured limit.
        limit: usize,
    },
    /// The request body could not be read completely.
    #[error("incomplete request body")]
    IncompleteBody,
    /// The request is invalid.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// A quota or connection limit was exceeded.
    #[error("server overloaded")]
    Overloaded,
    /// The operation timed out.
    #[error("request timed out")]
    Timeout,
    /// The server was shut down.
    #[error("server shutdown")]
    Shutdown,
    /// A handler returned an error.
    #[error("handler error: {0}")]
    Handler(String),
}

impl Error {
    /// Converts this error into a safe response.
    ///
    /// Internal details are never written to the response body.
    pub fn into_response(self) -> Response {
        let status = match &self {
            Error::HeaderTooLarge {
                ..
            } => StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            Error::UriTooLong => StatusCode::URI_TOO_LONG,
            Error::BodyTooLarge {
                ..
            } => StatusCode::PAYLOAD_TOO_LARGE,
            Error::IncompleteBody => StatusCode::BAD_REQUEST,
            Error::BadRequest(_) | Error::Protocol(_) => StatusCode::BAD_REQUEST,
            Error::Timeout => StatusCode::REQUEST_TIMEOUT,
            Error::Overloaded => StatusCode::SERVICE_UNAVAILABLE,
            Error::Shutdown => StatusCode::SERVICE_UNAVAILABLE,
            Error::Listener(_) | Error::Io(_) | Error::Tls(_) | Error::Handler(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        response_for_status(status)
    }
}

impl From<Error> for Response {
    fn from(error: Error) -> Self {
        error.into_response()
    }
}

impl From<crate::Error> for Response {
    fn from(_: crate::Error) -> Self {
        response_for_status(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl From<crate::http1::Error> for Error {
    fn from(error: crate::http1::Error) -> Self {
        match error {
            crate::http1::Error::HeaderTooLarge {
                limit,
            } => Error::HeaderTooLarge {
                limit,
            },
            crate::http1::Error::TooManyHeaders {
                limit,
            } => Error::HeaderTooLarge {
                limit,
            },
            crate::http1::Error::Io(error) => Error::Io(error),
            other => Error::BadRequest(other.to_string()),
        }
    }
}

impl From<crate::http2::frame::FrameError> for Error {
    fn from(error: crate::http2::frame::FrameError) -> Self {
        Error::Protocol(error.to_string())
    }
}

impl From<crate::http2::Error> for Error {
    fn from(error: crate::http2::Error) -> Self {
        Error::Protocol(error.to_string())
    }
}

/// Builds a minimal response for a status code.
pub(crate) fn response_for_status(status: StatusCode) -> Response {
    let body = match status {
        StatusCode::BAD_REQUEST => "bad request\n",
        StatusCode::REQUEST_TIMEOUT => "request timeout\n",
        StatusCode::PAYLOAD_TOO_LARGE => "payload too large\n",
        StatusCode::URI_TOO_LONG => "URI too long\n",
        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE => "request header fields too large\n",
        StatusCode::METHOD_NOT_ALLOWED => "method not allowed\n",
        StatusCode::NOT_FOUND => "not found\n",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported media type\n",
        StatusCode::EXPECTATION_FAILED => "expectation failed\n",
        StatusCode::TOO_MANY_REQUESTS => "too many requests\n",
        StatusCode::SERVICE_UNAVAILABLE => "service unavailable\n",
        StatusCode::HTTP_VERSION_NOT_SUPPORTED => "HTTP version not supported\n",
        _ => "internal server error\n",
    };
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(body)
        .expect("static response is valid")
}
