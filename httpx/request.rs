//! Request construction.

use std::{fmt, time::Duration};

use bytes::Bytes;
use http::Method;

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
use crate::Http3;
use crate::redirect::RedirectPolicy;

/// Controls how request framing headers are handled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FramingPolicy {
    /// The library owns `Host`, `Content-Length`, `Transfer-Encoding`, and
    /// `Expect`. This is the safe default.
    #[default]
    Normalize,
    /// Write the caller's framing headers and body exactly as supplied.
    ///
    /// This mode is intended for server-correctness and request-smuggling
    /// tests. The request is isolated: the client never reuses the connection,
    /// retries the request, or follows a redirect from it. Never use this mode
    /// with untrusted input.
    ///
    /// Header names and values still have to be valid `http` types. For
    /// byte-exact requests with invalid syntax, use a raw socket instead.
    Verbatim,
}

/// Per-request timeout override.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum Override<T> {
    /// Use the client default.
    #[default]
    Inherit,
    /// Disable the timeout even if the client sets one.
    Disabled,
    /// Use this value.
    Set(T),
}

impl<T: Copy> Override<T> {
    pub(crate) fn resolve(self, client: Option<T>) -> Option<T> {
        match self {
            Override::Inherit => client,
            Override::Disabled => None,
            Override::Set(value) => Some(value),
        }
    }
}

/// A fluent HTTP request builder.
///
/// Construct one with [`Request::new`] and send it with
/// [`Client::send`](crate::Client::send).
///
/// Relative URLs are resolved against
/// [`ClientBuilder::base_url`](crate::ClientBuilder::base_url). Header and URL
/// validation is deferred to [`Client::send`](crate::Client::send), so the
/// builder itself is infallible and never panics on invalid input.
#[derive(Clone)]
pub struct Request {
    pub(crate) method: Method,
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Bytes,
    pub(crate) timeout: Override<Duration>,
    pub(crate) headers_timeout: Override<Duration>,
    pub(crate) read_timeout: Override<Duration>,
    pub(crate) write_timeout: Override<Duration>,
    pub(crate) acquire_timeout: Override<Duration>,
    pub(crate) redirect_policy: Option<RedirectPolicy>,
    pub(crate) framing_policy: Option<FramingPolicy>,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) http3: Option<Http3>,
}

impl Request {
    /// Creates a request with the given method and URL or path.
    ///
    /// `url` may be absolute (`https://example.com/path`) or relative
    /// (`/v1/things`). A relative URL requires the client to have a base URL.
    /// An absolute URL always wins over the client base URL.
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Request {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: Bytes::new(),
            timeout: Override::Inherit,
            headers_timeout: Override::Inherit,
            read_timeout: Override::Inherit,
            write_timeout: Override::Inherit,
            acquire_timeout: Override::Inherit,
            redirect_policy: None,
            framing_policy: None,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3: None,
        }
    }

    /// Appends a header.
    ///
    /// The name and value are validated when the request is sent. A request
    /// header replaces a client default header with the same name.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Appends several headers.
    pub fn headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in headers {
            self.headers.push((name.into(), value.into()));
        }
        self
    }

    /// Replaces the request body.
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    /// Sets a total timeout for this request.
    ///
    /// This overrides the client total timeout. It includes connection
    /// acquisition, DNS, connect, TLS, redirects, and reading the response
    /// body.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Override::Set(timeout);
        self
    }

    /// Disables the total timeout for this request.
    pub fn no_timeout(mut self) -> Self {
        self.timeout = Override::Disabled;
        self
    }

    /// Sets how long to wait for response headers after the request body has
    /// been handed to the protocol encoder.
    pub fn headers_timeout(mut self, timeout: Duration) -> Self {
        self.headers_timeout = Override::Set(timeout);
        self
    }

    /// Disables the response-headers timeout for this request.
    pub fn no_headers_timeout(mut self) -> Self {
        self.headers_timeout = Override::Disabled;
        self
    }

    /// Sets how long a response-body read may remain idle.
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = Override::Set(timeout);
        self
    }

    /// Disables the response-body read timeout for this request.
    pub fn no_read_timeout(mut self) -> Self {
        self.read_timeout = Override::Disabled;
        self
    }

    /// Sets how long the request may wait for the protocol encoder to accept it
    /// (stream credit, a pending HTTP/2 stream slot, or a blocked body write).
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = Override::Set(timeout);
        self
    }

    /// Disables the request-write timeout.
    pub fn no_write_timeout(mut self) -> Self {
        self.write_timeout = Override::Disabled;
        self
    }

    /// Sets how long to wait for a pooled connection or an HTTP/3 stream permit.
    pub fn acquire_timeout(mut self, timeout: Duration) -> Self {
        self.acquire_timeout = Override::Set(timeout);
        self
    }

    /// Disables the pool-acquisition timeout for this request.
    pub fn no_acquire_timeout(mut self) -> Self {
        self.acquire_timeout = Override::Disabled;
        self
    }

    /// Overrides the client redirect policy for this request.
    pub fn redirect_policy(mut self, policy: RedirectPolicy) -> Self {
        self.redirect_policy = Some(policy);
        self
    }

    /// Overrides the client framing policy for this request.
    ///
    /// [`FramingPolicy::Verbatim`] is intended for server-correctness tests.
    /// It disables connection reuse, automatic retries, and redirect
    /// following for this request.
    pub fn framing_policy(mut self, policy: FramingPolicy) -> Self {
        self.framing_policy = Some(policy);
        self
    }

    /// Overrides the client HTTP/3 mode for this request.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3(mut self, mode: Http3) -> Self {
        self.http3 = Some(mode);
        self
    }

    /// Disables HTTP/3 for this request.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn no_http3(self) -> Self {
        self.http3(Http3::Disabled)
    }

    /// Returns the request method.
    pub fn method(&self) -> &Method {
        &self.method
    }

    /// Returns the request URL or path as supplied.
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("header_names", &self.headers.iter().map(|(name, _)| name).collect::<Vec<_>>())
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}
