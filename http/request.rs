//! Client-side request construction and per-request policy.

use std::{
    fmt,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
use crate::Http3;
use crate::{
    error::Error,
    http_types::{Extensions, HeaderMap, HeaderName, HeaderValue, Method, Request, Uri, Version, header::CONTENT_TYPE},
    redirect::RedirectPolicy,
};

/// A request stream that exceeded the server body limit.
///
/// The server wraps request body streams with this error so that
/// [`RequestBody::collect`] can report [`crate::Error::BodyTooLarge`] instead
/// of a generic I/O error.
#[derive(Debug)]
pub(crate) struct BodyLimitError {
    pub(crate) limit: usize,
}

impl fmt::Display for BodyLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "request body exceeds {} bytes", self.limit)
    }
}

impl std::error::Error for BodyLimitError {}

/// A replayable byte body or a single-use stream.
///
/// Byte bodies keep retries and redirect replay working. A stream is consumed
/// once and disables automatic retries.
pub struct RequestBody {
    inner: BodyKind,
}

enum BodyKind {
    Bytes(Option<Bytes>),
    Stream {
        stream: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
        length: Option<u64>,
    },
}

impl RequestBody {
    /// Creates an empty body.
    pub fn empty() -> Self {
        RequestBody {
            inner: BodyKind::Bytes(None),
        }
    }

    /// Creates a replayable byte body.
    pub fn bytes(bytes: impl Into<Bytes>) -> Self {
        let bytes = bytes.into();
        RequestBody {
            inner: BodyKind::Bytes((!bytes.is_empty()).then_some(bytes)),
        }
    }

    /// Creates a replayable body by copying a slice.
    pub fn slice(bytes: &[u8]) -> Self {
        RequestBody::bytes(Bytes::copy_from_slice(bytes))
    }

    /// Creates a single-use stream body.
    ///
    /// Stream errors are mapped to [`Error::Io`].
    pub fn stream<S>(stream: S) -> Self
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    {
        RequestBody {
            inner: BodyKind::Stream {
                stream: Box::pin(stream),
                length: None,
            },
        }
    }

    /// Sets the declared length of a stream body.
    ///
    /// This is ignored for replayable byte bodies, whose length is known.
    pub fn with_length(mut self, length: u64) -> Self {
        if let BodyKind::Stream {
            length: current, ..
        } = &mut self.inner
        {
            *current = Some(length);
        }
        self
    }

    /// Returns the body length when known.
    pub fn len(&self) -> Option<u64> {
        match &self.inner {
            BodyKind::Bytes(bytes) => Some(bytes.as_ref().map_or(0, |bytes| bytes.len() as u64)),
            BodyKind::Stream {
                length, ..
            } => *length,
        }
    }

    /// Returns `true` when the body is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == Some(0)
    }

    /// Returns the bytes for a replayable body.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match &self.inner {
            BodyKind::Bytes(bytes) => Some(bytes.as_ref().map_or(&[], Bytes::as_ref)),
            BodyKind::Stream {
                ..
            } => None,
        }
    }

    /// Consumes a replayable body and returns its bytes.
    pub fn into_bytes(self) -> Option<Bytes> {
        match self.inner {
            BodyKind::Bytes(bytes) => Some(bytes.unwrap_or_default()),
            BodyKind::Stream {
                ..
            } => None,
        }
    }

    /// Consumes the body and buffers it, enforcing `limit`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BodyTooLarge`] when the body exceeds `limit`, and
    /// [`Error::Io`] when the body stream fails.
    pub async fn collect(mut self, limit: usize) -> Result<Bytes, crate::Error> {
        if let BodyKind::Bytes(bytes) = &self.inner {
            let bytes = bytes.clone().unwrap_or_default();
            if bytes.len() > limit {
                return Err(crate::Error::BodyTooLarge {
                    limit,
                });
            }
            return Ok(bytes);
        }
        let mut chunks: small_collections::SmallVec<Bytes, 8> = small_collections::SmallVec::new();
        let mut total = 0usize;
        while let Some(chunk) = self.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    if let Some(limit) = error.get_ref().and_then(|inner| inner.downcast_ref::<BodyLimitError>()) {
                        return Err(crate::Error::BodyTooLarge {
                            limit: limit.limit,
                        });
                    }
                    return Err(crate::Error::Io(error));
                }
            };
            total = total.saturating_add(chunk.len());
            if total > limit {
                return Err(crate::Error::BodyTooLarge {
                    limit,
                });
            }
            chunks.push(chunk);
        }
        let mut out = Vec::with_capacity(total);
        for chunk in chunks {
            out.extend_from_slice(&chunk);
        }
        Ok(Bytes::from(out))
    }

    /// Returns `true` when the body can be sent again.
    pub fn is_replayable(&self) -> bool {
        matches!(self.inner, BodyKind::Bytes(_))
    }

    /// Attempts to clone a replayable body.
    pub fn try_clone(&self) -> Option<Self> {
        match &self.inner {
            BodyKind::Bytes(bytes) => Some(RequestBody {
                inner: BodyKind::Bytes(bytes.clone()),
            }),
            BodyKind::Stream {
                ..
            } => None,
        }
    }
}

impl Default for RequestBody {
    fn default() -> Self {
        RequestBody::empty()
    }
}

impl fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            BodyKind::Bytes(bytes) => f
                .debug_struct("RequestBody")
                .field("bytes", &bytes.as_ref().map_or(0, Bytes::len))
                .finish(),
            BodyKind::Stream {
                length, ..
            } => f
                .debug_struct("RequestBody")
                .field("stream", &true)
                .field("length", length)
                .finish(),
        }
    }
}

impl Stream for RequestBody {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match &mut this.inner {
            BodyKind::Bytes(bytes) => Poll::Ready(bytes.take().map(Ok)),
            BodyKind::Stream {
                stream, ..
            } => stream.as_mut().poll_next(cx),
        }
    }
}

impl From<()> for RequestBody {
    fn from(_: ()) -> Self {
        RequestBody::empty()
    }
}

impl From<Bytes> for RequestBody {
    fn from(value: Bytes) -> Self {
        RequestBody::bytes(value)
    }
}

impl From<Vec<u8>> for RequestBody {
    fn from(value: Vec<u8>) -> Self {
        RequestBody::bytes(Bytes::from(value))
    }
}

impl From<String> for RequestBody {
    fn from(value: String) -> Self {
        RequestBody::bytes(Bytes::from(value))
    }
}

impl From<&str> for RequestBody {
    fn from(value: &str) -> Self {
        RequestBody::slice(value.as_bytes())
    }
}

impl From<&[u8]> for RequestBody {
    fn from(value: &[u8]) -> Self {
        RequestBody::slice(value)
    }
}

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
    /// Header names and values still have to be valid typed header values. For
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

/// Client-only per-request policy.
///
/// This lives in the request's extension map so the generic HTTP message keeps
/// only the standard method/URI/version/headers/body fields.
#[derive(Clone)]
pub(crate) struct ClientOptions {
    pub(crate) timeout: Override<Duration>,
    pub(crate) headers_timeout: Override<Duration>,
    pub(crate) read_timeout: Override<Duration>,
    pub(crate) write_timeout: Override<Duration>,
    pub(crate) acquire_timeout: Override<Duration>,
    pub(crate) redirect_policy: Option<RedirectPolicy>,
    pub(crate) framing_policy: Option<FramingPolicy>,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) http3: Option<Http3>,
    /// The first invalid header or limit error recorded by an infallible
    /// builder method. Reported by [`crate::Client::send`].
    pub(crate) error: Option<crate::http_types::Error>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            timeout: Override::Inherit,
            headers_timeout: Override::Inherit,
            read_timeout: Override::Inherit,
            write_timeout: Override::Inherit,
            acquire_timeout: Override::Inherit,
            redirect_policy: None,
            framing_policy: None,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3: None,
            error: None,
        }
    }
}

impl Request {
    /// Creates a request with the given method and URL or path.
    ///
    /// `url` may be absolute (`https://example.com/path`) or relative
    /// (`/v1/things`). A relative URL requires the client to have a base URL.
    /// An absolute URL always wins over the client base URL.
    ///
    /// # Errors
    ///
    /// Returns an error when `url` is not a valid request target.
    pub fn new<U>(method: Method, url: U) -> Result<Self, Error>
    where
        U: TryInto<Uri>,
        U::Error: Into<Error>,
    {
        let uri = url.try_into().map_err(Into::into)?;
        // Per-request client options are inserted lazily, so a plain request
        // does not need an extension allocation.
        let extensions = Extensions::new();
        Ok(Request {
            method,
            uri,
            version: Version::HTTP_11,
            headers: HeaderMap::new(),
            extensions,
            body: RequestBody::empty(),
            server: None,
        })
    }

    /// Appends a header.
    ///
    /// The name and value are validated immediately. Invalid input is recorded
    /// and reported by [`crate::Client::send`], so this builder remains
    /// infallible. A request header replaces a client default header with the
    /// same name.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        let value = value.into();
        let parsed = HeaderName::try_from(name.as_str())
            .map_err(Into::into)
            .and_then(|name| {
                HeaderValue::try_from(value.as_str())
                    .map(|value| (name, value))
                    .map_err(Into::into)
            });
        match parsed {
            Ok((name, value)) => {
                if let Err(error) = self.headers.try_append(name, value) {
                    self.options_mut().record_error(error.into());
                }
            }
            Err(error) => self.options_mut().record_error(error),
        }
        self
    }

    /// Appends several headers.
    pub fn with_headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in headers {
            self = self.header(name, value);
        }
        self
    }

    /// Replaces the request body.
    pub fn with_body(mut self, body: impl Into<RequestBody>) -> Self {
        self.body = body.into();
        self
    }

    /// Sets a UTF-8 text body.
    ///
    /// Sets `Content-Type: text/plain; charset=utf-8` when no content type is
    /// already present.
    pub fn text(mut self, text: impl Into<Bytes>) -> Self {
        if !self.headers.contains_key(CONTENT_TYPE) {
            self = self.header("content-type", "text/plain; charset=utf-8");
        }
        self.body = RequestBody::bytes(text);
        self
    }

    /// Serializes `value` as a JSON body.
    ///
    /// Sets `Content-Type: application/json` when no content type is already
    /// present. Encoding is infallible; the body is replayable.
    #[cfg(feature = "json")]
    pub fn json<T: json::Encode + ?Sized>(mut self, value: &T) -> Self {
        if !self.headers.contains_key(CONTENT_TYPE) {
            self = self.header("content-type", "application/json");
        }
        self.body = RequestBody::bytes(json::to_vec(value));
        self
    }

    /// Sets a total timeout for this request.
    ///
    /// This overrides the client total timeout. It includes connection
    /// acquisition, DNS, connect, TLS, redirects, and reading the response
    /// body.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.options_mut().timeout = Override::Set(timeout);
        self
    }

    /// Disables the total timeout for this request.
    pub fn no_timeout(mut self) -> Self {
        self.options_mut().timeout = Override::Disabled;
        self
    }

    /// Sets how long to wait for response headers after the request body has
    /// been handed to the protocol encoder.
    pub fn headers_timeout(mut self, timeout: Duration) -> Self {
        self.options_mut().headers_timeout = Override::Set(timeout);
        self
    }

    /// Disables the response-headers timeout for this request.
    pub fn no_headers_timeout(mut self) -> Self {
        self.options_mut().headers_timeout = Override::Disabled;
        self
    }

    /// Sets how long a response-body read may remain idle.
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.options_mut().read_timeout = Override::Set(timeout);
        self
    }

    /// Disables the response-body read timeout for this request.
    pub fn no_read_timeout(mut self) -> Self {
        self.options_mut().read_timeout = Override::Disabled;
        self
    }

    /// Sets how long the request may wait for the protocol encoder to accept it
    /// (stream credit, a pending HTTP/2 stream slot, or a blocked body write).
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.options_mut().write_timeout = Override::Set(timeout);
        self
    }

    /// Disables the request-write timeout.
    pub fn no_write_timeout(mut self) -> Self {
        self.options_mut().write_timeout = Override::Disabled;
        self
    }

    /// Sets how long to wait for a pooled connection or an HTTP/3 stream permit.
    pub fn acquire_timeout(mut self, timeout: Duration) -> Self {
        self.options_mut().acquire_timeout = Override::Set(timeout);
        self
    }

    /// Disables the pool-acquisition timeout for this request.
    pub fn no_acquire_timeout(mut self) -> Self {
        self.options_mut().acquire_timeout = Override::Disabled;
        self
    }

    /// Overrides the client redirect policy for this request.
    pub fn redirect_policy(mut self, policy: RedirectPolicy) -> Self {
        self.options_mut().redirect_policy = Some(policy);
        self
    }

    /// Overrides the client framing policy for this request.
    ///
    /// [`FramingPolicy::Verbatim`] is intended for server-correctness tests.
    /// It disables connection reuse, automatic retries, and redirect
    /// following for this request.
    pub fn framing_policy(mut self, policy: FramingPolicy) -> Self {
        self.options_mut().framing_policy = Some(policy);
        self
    }

    /// Overrides the client HTTP/3 mode for this request.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3(mut self, mode: Http3) -> Self {
        self.options_mut().http3 = Some(mode);
        self
    }

    /// Disables HTTP/3 for this request.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn no_http3(self) -> Self {
        self.http3(Http3::Disabled)
    }

    /// Returns the request URL or path as supplied.
    pub fn url(&self) -> &str {
        self.uri.as_str()
    }

    pub(crate) fn client_options(&self) -> Option<&ClientOptions> {
        self.extensions.get::<ClientOptions>()
    }

    fn options_mut(&mut self) -> &mut ClientOptions {
        self.extensions.get_or_insert_with(ClientOptions::default)
    }
}

impl ClientOptions {
    pub(crate) fn record_error(&mut self, error: crate::http_types::Error) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }
}
