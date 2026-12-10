//! HTTP responses and response builders.

use std::fmt;

use super::{
    error::Error,
    extensions::Extensions,
    header::{HeaderMap, HeaderName, HeaderValue},
    status::StatusCode,
    version::Version,
};

/// The status, version, headers, and extensions of a response.
#[derive(Clone, Debug, Default)]
pub struct Parts {
    /// The response status.
    pub status: StatusCode,
    /// The HTTP version.
    pub version: Version,
    /// The response headers.
    pub headers: HeaderMap,
    /// Response extensions.
    pub extensions: Extensions,
}

/// An HTTP response.
pub struct Response {
    pub(crate) status: StatusCode,
    pub(crate) version: Version,
    pub(crate) headers: HeaderMap,
    pub(crate) extensions: Extensions,
    pub(crate) body: crate::ResponseBody,
}

impl Response {
    /// Creates a response with the default status (`200 OK`), version
    /// (`HTTP/1.1`), and empty headers/extensions.
    pub fn new(body: impl Into<crate::ResponseBody>) -> Self {
        Response {
            status: StatusCode::OK,
            version: Version::HTTP_11,
            headers: HeaderMap::new(),
            extensions: Extensions::new(),
            body: body.into(),
        }
    }

    /// Creates a `200 OK` response with a UTF-8 text body.
    pub fn from_text(body: impl Into<bytes::Bytes>) -> Self {
        let body: bytes::Bytes = body.into();
        Response::builder()
            .status(crate::http_types::StatusCode::OK)
            .header("content-type", "text/plain; charset=utf-8")
            .body(body)
            .expect("static response header is valid")
    }

    /// Creates a `200 OK` response with a JSON body.
    #[cfg(feature = "json")]
    pub fn from_json<T: json::Encode + ?Sized>(value: &T) -> Self {
        Response::builder()
            .status(crate::http_types::StatusCode::OK)
            .header("content-type", "application/json")
            .body(json::to_vec(value))
            .expect("static response header is valid")
    }

    /// Starts building a response.
    pub fn builder() -> Builder {
        Builder::new()
    }

    /// Returns the response status.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Returns mutable access to the response status.
    pub fn status_mut(&mut self) -> &mut StatusCode {
        &mut self.status
    }

    /// Returns the HTTP version.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns mutable access to the HTTP version.
    pub fn version_mut(&mut self) -> &mut Version {
        &mut self.version
    }

    /// Returns the response headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Returns mutable access to the response headers.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    /// Returns the response extensions.
    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Returns mutable access to the response extensions.
    pub fn extensions_mut(&mut self) -> &mut Extensions {
        &mut self.extensions
    }

    /// Returns the response body.
    pub fn body(&self) -> &crate::ResponseBody {
        &self.body
    }

    /// Returns mutable access to the response body.
    pub fn body_mut(&mut self) -> &mut crate::ResponseBody {
        &mut self.body
    }

    /// Consumes the response and returns its body.
    pub fn into_body(self) -> crate::ResponseBody {
        self.body
    }

    /// Splits the response into its head and body.
    pub fn into_parts(self) -> (Parts, crate::ResponseBody) {
        (
            Parts {
                status: self.status,
                version: self.version,
                headers: self.headers,
                extensions: self.extensions,
            },
            self.body,
        )
    }

    /// Reassembles a response from its head and body.
    pub fn from_parts(parts: Parts, body: impl Into<crate::ResponseBody>) -> Self {
        Response {
            status: parts.status,
            version: parts.version,
            headers: parts.headers,
            extensions: parts.extensions,
            body: body.into(),
        }
    }
}

impl From<crate::http_types::StatusCode> for Response {
    fn from(status: crate::http_types::StatusCode) -> Self {
        Response {
            status,
            version: Version::HTTP_11,
            headers: HeaderMap::new(),
            extensions: Extensions::new(),
            body: crate::ResponseBody::empty(),
        }
    }
}

impl From<()> for Response {
    fn from(_: ()) -> Self {
        Response::new(())
    }
}

impl From<&str> for Response {
    fn from(value: &str) -> Self {
        Response::from_text(value.as_bytes().to_vec())
    }
}

impl From<String> for Response {
    fn from(value: String) -> Self {
        Response::from_text(value)
    }
}

impl From<bytes::Bytes> for Response {
    fn from(value: bytes::Bytes) -> Self {
        Response::new(value)
    }
}

impl<T: Into<Response>> From<(crate::http_types::StatusCode, T)> for Response {
    fn from((status, body): (crate::http_types::StatusCode, T)) -> Self {
        let mut response = body.into();
        response.status = status;
        response
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("version", &self.version)
            .field("header_names", &self.headers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// A builder for [`Response`].
#[derive(Default)]
pub struct Builder {
    parts: Parts,
    error: Option<Error>,
}

impl Builder {
    /// Creates a builder with the default status (`200 OK`) and version
    /// (`HTTP/1.1`).
    pub fn new() -> Self {
        Builder {
            parts: Parts::default(),
            error: None,
        }
    }

    /// Sets the response status.
    pub fn status<S>(mut self, status: S) -> Self
    where
        S: TryInto<StatusCode>,
        S::Error: Into<Error>,
    {
        match status.try_into() {
            Ok(status) => self.parts.status = status,
            Err(error) => self.record(error.into()),
        }
        self
    }

    /// Sets the HTTP version.
    pub fn version(mut self, version: Version) -> Self {
        self.parts.version = version;
        self
    }

    /// Appends a header.
    pub fn header<K, V>(mut self, name: K, value: V) -> Self
    where
        K: TryInto<HeaderName>,
        K::Error: Into<Error>,
        V: TryInto<HeaderValue>,
        V::Error: Into<Error>,
    {
        let name = match name.try_into() {
            Ok(name) => name,
            Err(error) => {
                self.record(error.into());
                return self;
            }
        };
        let value = match value.try_into() {
            Ok(value) => value,
            Err(error) => {
                self.record(error.into());
                return self;
            }
        };
        if let Err(error) = self.parts.headers.try_append(name, value) {
            self.record(error.into());
        }
        self
    }

    /// Adds an extension.
    pub fn extension<T: Clone + Send + Sync + 'static>(mut self, extension: T) -> Self {
        self.parts.extensions.insert(extension);
        self
    }

    /// Builds the response with `body`.
    ///
    /// # Errors
    ///
    /// Returns the first error recorded by a builder method.
    pub fn body<B: Into<crate::ResponseBody>>(self, body: B) -> Result<Response, Error> {
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok(Response {
            status: self.parts.status,
            version: self.parts.version,
            headers: self.parts.headers,
            extensions: self.parts.extensions,
            body: body.into(),
        })
    }

    fn record(&mut self, error: Error) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }
}
