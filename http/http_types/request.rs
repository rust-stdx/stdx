//! HTTP requests and request builders.

use std::fmt;

use super::{
    error::Error,
    extensions::Extensions,
    header::{HeaderMap, HeaderName, HeaderValue},
    method::Method,
    uri::Uri,
    version::Version,
};
use crate::request_context::ServerContext;

/// The method, URI, version, headers, extensions, and optional server context
/// of a request.
#[derive(Clone, Debug, Default)]
pub struct Parts {
    /// The request method.
    pub method: Method,
    /// The request target.
    pub uri: Uri,
    /// The HTTP version.
    pub version: Version,
    /// The request headers.
    pub headers: HeaderMap,
    /// Request extensions.
    pub extensions: Extensions,
    /// Server-only request context. This is `None` for client requests.
    pub server: Option<ServerContext>,
}

/// An HTTP request.
///
/// The body is a concrete [`RequestBody`](crate::RequestBody) that can represent
/// replayable bytes or a single-use stream.
pub struct Request {
    pub(crate) method: Method,
    pub(crate) uri: Uri,
    pub(crate) version: Version,
    pub(crate) headers: HeaderMap,
    pub(crate) extensions: Extensions,
    pub(crate) body: crate::RequestBody,
    pub(crate) server: Option<ServerContext>,
}

impl Request {
    /// Starts building a request.
    pub fn builder() -> Builder {
        Builder::new()
    }

    /// Returns the request method.
    pub fn method(&self) -> &Method {
        &self.method
    }

    /// Returns the request target.
    pub fn uri(&self) -> &Uri {
        &self.uri
    }

    /// Returns the HTTP version.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns the request headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Returns mutable access to the request headers.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    /// Returns the request extensions.
    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Returns mutable access to the request extensions.
    pub fn extensions_mut(&mut self) -> &mut Extensions {
        &mut self.extensions
    }

    /// Returns the request body.
    pub fn body(&self) -> &crate::RequestBody {
        &self.body
    }

    /// Returns mutable access to the request body.
    pub fn body_mut(&mut self) -> &mut crate::RequestBody {
        &mut self.body
    }

    /// Consumes the request and returns its body.
    pub fn into_body(self) -> crate::RequestBody {
        self.body
    }

    /// Consumes the request and buffers its body.
    ///
    /// Server requests use the configured request-body limit. Client requests
    /// use no implicit limit; use [`bytes_with_limit`](Self::bytes_with_limit)
    /// for an explicit bound.
    pub async fn bytes(self) -> Result<bytes::Bytes, crate::Error> {
        let limit = self.server.as_ref().map_or(usize::MAX, |server| {
            if server.limits.max_body_bytes == 0 {
                usize::MAX
            } else {
                server.limits.max_body_bytes
            }
        });
        self.into_body().collect(limit).await
    }

    /// Consumes the request and buffers its body with an explicit limit.
    pub async fn bytes_with_limit(self, limit: usize) -> Result<bytes::Bytes, crate::Error> {
        self.into_body().collect(limit).await
    }

    /// Returns server-only request context.
    ///
    /// This is `None` for client requests.
    pub fn server(&self) -> Option<&ServerContext> {
        self.server.as_ref()
    }

    /// Returns the request authority (`:authority` or `Host`).
    pub fn authority(&self) -> Option<&str> {
        self.server.as_ref().and_then(ServerContext::authority).or_else(|| {
            self.headers
                .get(crate::http_types::header::HOST)
                .and_then(|value| value.to_str().ok())
        })
    }

    /// Returns the request host.
    pub fn host(&self) -> Option<&str> {
        self.authority()
    }

    /// Returns the peer address for a server request.
    pub fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.server.as_ref().and_then(|server| server.peer().as_socket_addr())
    }

    /// Returns the local address for a server request.
    pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.server.as_ref().and_then(|server| server.local().as_socket_addr())
    }

    /// Returns TLS details for a TLS server request.
    pub fn tls_info(&self) -> Option<&crate::request_context::TlsInfo> {
        self.server.as_ref().and_then(ServerContext::tls)
    }

    /// Returns a captured route parameter.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.server
            .as_ref()
            .and_then(|server| server.param_in(self.uri.path(), name))
    }

    /// Attempts to clone the request.
    ///
    /// Returns `None` when the body is a single-use stream.
    pub fn try_clone(&self) -> Option<Self> {
        Some(Request {
            method: self.method.clone(),
            uri: self.uri.clone(),
            version: self.version,
            headers: self.headers.clone(),
            extensions: self.extensions.clone(),
            body: self.body.try_clone()?,
            server: self.server.clone(),
        })
    }

    /// Splits the request into its head and body.
    pub fn into_parts(self) -> (Parts, crate::RequestBody) {
        (
            Parts {
                method: self.method,
                uri: self.uri,
                version: self.version,
                headers: self.headers,
                extensions: self.extensions,
                server: self.server,
            },
            self.body,
        )
    }

    /// Reassembles a request from its head and body.
    pub fn from_parts(parts: Parts, body: impl Into<crate::RequestBody>) -> Self {
        Request {
            method: parts.method,
            uri: parts.uri,
            version: parts.version,
            headers: parts.headers,
            extensions: parts.extensions,
            body: body.into(),
            server: parts.server,
        }
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("uri", &self.uri)
            .field("version", &self.version)
            .field("header_names", &self.headers.keys().collect::<Vec<_>>())
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// A builder for [`Request`].
#[derive(Default)]
pub struct Builder {
    parts: Parts,
    error: Option<Error>,
}

impl Builder {
    /// Creates a builder with the default method (`GET`) and version
    /// (`HTTP/1.1`).
    pub fn new() -> Self {
        Builder {
            parts: Parts::default(),
            error: None,
        }
    }

    /// Sets the request method.
    pub fn method<M>(mut self, method: M) -> Self
    where
        M: TryInto<Method>,
        M::Error: Into<Error>,
    {
        match method.try_into() {
            Ok(method) => self.parts.method = method,
            Err(error) => self.record(error.into()),
        }
        self
    }

    /// Sets the request target.
    pub fn uri<U>(mut self, uri: U) -> Self
    where
        U: TryInto<Uri>,
        U::Error: Into<Error>,
    {
        match uri.try_into() {
            Ok(uri) => self.parts.uri = uri,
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

    /// Builds the request with `body`.
    ///
    /// # Errors
    ///
    /// Returns the first error recorded by a builder method.
    pub fn body<B: Into<crate::RequestBody>>(self, body: B) -> Result<Request, Error> {
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok(Request {
            method: self.parts.method,
            uri: self.parts.uri,
            version: self.parts.version,
            headers: self.parts.headers,
            extensions: self.parts.extensions,
            body: body.into(),
            server: self.parts.server,
        })
    }

    fn record(&mut self, error: Error) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }
}
