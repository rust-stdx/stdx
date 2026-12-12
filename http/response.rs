//! Response body streaming and client response context.

use std::{
    fmt,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use tokio::time::{Instant, Sleep};
use url::Url;

#[cfg(feature = "http2")]
use crate::pool::H2Lease;
use crate::{
    error::{Error, TimeoutPhase},
    http_types::{Response, header::CONTENT_LENGTH},
    pool::H1Lease,
    timeout::{deadline_after, min_deadline},
};

/// Upper bound on the buffer reserved from an untrusted `Content-Length`.
///
/// A peer can advertise an arbitrarily large length, so the hint is capped
/// before it influences the allocation size.
const MAX_BODY_PREALLOC: usize = 2 * 1024 * 1024;

/// Client-only context attached to [`ResponseBody`].
#[derive(Clone, Debug)]
pub(crate) struct ClientResponseContext {
    pub(crate) url: Url,
    pub(crate) max_body_size: Option<usize>,
}

pub(crate) enum BodyGuard {
    Http1(H1Lease),
    #[cfg(feature = "http2")]
    Http2(H2Lease),
}

impl BodyGuard {
    fn finish(self) {
        match self {
            BodyGuard::Http1(lease) => lease.return_to_pool(),
            #[cfg(feature = "http2")]
            BodyGuard::Http2(lease) => drop(lease),
        }
    }
}

enum BodyInner {
    Empty,
    Bytes(Option<Bytes>),
    Stream(Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send>>),
}

/// The body of an HTTP response.
///
/// A body may be empty, an in-memory byte buffer, or a single-use stream.
/// Dropping a streaming body before it is fully read discards the underlying
/// HTTP/1.1 connection, releases the HTTP/2 stream slot, or cancels the
/// HTTP/3 request stream.
pub struct ResponseBody {
    inner: BodyInner,
    guard: Option<BodyGuard>,
    total_deadline: Option<Instant>,
    read_timeout: Option<Duration>,
    sleep: Option<Pin<Box<Sleep>>>,
    finished: bool,
    client: Option<ClientResponseContext>,
}

impl ResponseBody {
    /// Creates an empty body.
    pub fn empty() -> Self {
        ResponseBody {
            inner: BodyInner::Empty,
            guard: None,
            total_deadline: None,
            read_timeout: None,
            sleep: None,
            finished: false,
            client: None,
        }
    }

    /// Creates an in-memory body.
    pub fn from_bytes(bytes: impl Into<Bytes>) -> Self {
        let bytes = bytes.into();
        ResponseBody {
            inner: if bytes.is_empty() {
                BodyInner::Empty
            } else {
                BodyInner::Bytes(Some(bytes))
            },
            guard: None,
            total_deadline: None,
            read_timeout: None,
            sleep: None,
            finished: false,
            client: None,
        }
    }

    /// Creates a body from a stream.
    pub fn from_stream<S>(stream: S) -> Self
    where
        S: Stream<Item = Result<Bytes, Error>> + Send + 'static,
    {
        ResponseBody {
            inner: BodyInner::Stream(Box::pin(stream)),
            guard: None,
            total_deadline: None,
            read_timeout: None,
            sleep: None,
            finished: false,
            client: None,
        }
    }

    /// Returns the known body length for in-memory bodies.
    pub fn len(&self) -> Option<u64> {
        match &self.inner {
            BodyInner::Empty => Some(0),
            BodyInner::Bytes(bytes) => Some(bytes.as_ref().map_or(0, |bytes| bytes.len() as u64)),
            BodyInner::Stream(_) => None,
        }
    }

    /// Returns `true` when the body is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == Some(0)
    }

    /// Returns the in-memory body bytes, if the body is not a stream.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match &self.inner {
            BodyInner::Empty => Some(&[]),
            BodyInner::Bytes(bytes) => Some(bytes.as_ref().map_or(&[], Bytes::as_ref)),
            BodyInner::Stream(_) => None,
        }
    }

    /// Consumes an in-memory body and returns its bytes.
    pub fn into_bytes(self) -> Option<Bytes> {
        match self.inner {
            BodyInner::Empty => Some(Bytes::new()),
            BodyInner::Bytes(bytes) => bytes,
            BodyInner::Stream(_) => None,
        }
    }

    #[cfg(feature = "http2")]
    pub(crate) fn new_http2(
        body: crate::http2::IncomingBody,
        guard: BodyGuard,
        total_deadline: Option<Instant>,
        read_timeout: Option<Duration>,
        url: Url,
        max_body_size: Option<usize>,
    ) -> Self {
        let body = body.map(|chunk| chunk.map_err(Error::Http2));
        Self::new_stream(body, guard, total_deadline, read_timeout, url, max_body_size)
    }

    pub(crate) fn new_http1(
        body: crate::http1::IncomingBody,
        guard: BodyGuard,
        total_deadline: Option<Instant>,
        read_timeout: Option<Duration>,
        url: Url,
        max_body_size: Option<usize>,
    ) -> Self {
        let body = body.map(|chunk| chunk.map_err(Error::Http1));
        Self::new_stream(body, guard, total_deadline, read_timeout, url, max_body_size)
    }

    pub(crate) fn new_stream<S>(
        stream: S,
        guard: BodyGuard,
        total_deadline: Option<Instant>,
        read_timeout: Option<Duration>,
        url: Url,
        max_body_size: Option<usize>,
    ) -> Self
    where
        S: Stream<Item = Result<Bytes, Error>> + Send + 'static,
    {
        ResponseBody {
            inner: BodyInner::Stream(Box::pin(stream)),
            guard: Some(guard),
            total_deadline,
            read_timeout,
            sleep: None,
            finished: false,
            client: Some(ClientResponseContext {
                url,
                max_body_size,
            }),
        }
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) fn new_h3(
        body: crate::http3::body::H3Body,
        total_deadline: Option<Instant>,
        read_timeout: Option<Duration>,
        url: Url,
        max_body_size: Option<usize>,
    ) -> Self {
        ResponseBody {
            inner: BodyInner::Stream(Box::pin(body)),
            guard: None,
            total_deadline,
            read_timeout,
            sleep: None,
            finished: false,
            client: Some(ClientResponseContext {
                url,
                max_body_size,
            }),
        }
    }
}

impl fmt::Debug for ResponseBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponseBody")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl Response {
    /// Returns the final URL after redirects, for responses produced by
    /// [`Client::send`](crate::Client::send).
    pub fn url(&self) -> Option<&Url> {
        self.body.client.as_ref().map(|client| &client.url)
    }

    /// Consumes the response and returns its body stream.
    pub fn into_stream(self) -> ResponseBody {
        self.body
    }

    /// Consumes the response and buffers the complete body.
    ///
    /// This is unbounded unless
    /// [`ClientBuilder::max_response_body_size`](crate::ClientBuilder::max_response_body_size)
    /// was configured. Use [`bytes_with_limit`](Self::bytes_with_limit) for a
    /// per-call bound.
    pub async fn bytes(self) -> Result<Bytes, Error> {
        let limit = self.body.client.as_ref().and_then(|client| client.max_body_size);
        Ok(Bytes::from(self.collect_with_limit(limit).await?))
    }

    /// Consumes the response and buffers the complete body, enforcing `limit`.
    pub async fn bytes_with_limit(self, limit: usize) -> Result<Bytes, Error> {
        Ok(Bytes::from(self.collect_with_limit(Some(limit)).await?))
    }

    async fn collect_with_limit(self, limit: Option<usize>) -> Result<Vec<u8>, Error> {
        let hint = self.body_length_hint(limit);
        let mut body = self.body;
        let mut out = Vec::new();
        let mut hinted = false;
        let mut total = 0usize;
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            total = total.saturating_add(chunk.len());
            if let Some(limit) = limit
                && total > limit
            {
                return Err(Error::BodyTooLarge {
                    limit,
                });
            }
            // Reserve only once the peer has actually sent data, so a lying
            // Content-Length cannot allocate memory for a body that never
            // arrives. The hint is capped; see `MAX_BODY_PREALLOC`.
            if !hinted {
                hinted = true;
                if hint > 0 {
                    out.reserve(hint.max(chunk.len()));
                }
            }
            // Accumulate into one buffer instead of retaining every chunk and
            // copying them a second time. Peak memory is closer to the body
            // size rather than twice it.
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Returns a capped allocation hint derived from a single `Content-Length`.
    ///
    /// Invalid, duplicate, or unreasonably large values return `0` or the cap
    /// respectively. The body limit, when set, is applied as well.
    fn body_length_hint(&self, limit: Option<usize>) -> usize {
        let mut values = self.headers.get_all(CONTENT_LENGTH).iter();
        let Some(value) = values.next() else {
            return 0;
        };
        if values.next().is_some() {
            return 0;
        }
        let Ok(text) = value.to_str() else {
            return 0;
        };
        let Ok(length) = text.parse::<usize>() else {
            return 0;
        };
        let hint = length.min(MAX_BODY_PREALLOC);
        match limit {
            Some(limit) => hint.min(limit),
            None => hint,
        }
    }

    /// Consumes the response and decodes the body as UTF-8.
    ///
    /// This is unbounded unless
    /// [`ClientBuilder::max_response_body_size`](crate::ClientBuilder::max_response_body_size)
    /// was configured.
    pub async fn text(self) -> Result<String, Error> {
        let limit = self.body.client.as_ref().and_then(|client| client.max_body_size);
        let bytes = self.collect_with_limit(limit).await?;
        String::from_utf8(bytes).map_err(|error| Error::InvalidResponse(error.to_string()))
    }

    /// Consumes the response and decodes the body as UTF-8, enforcing `limit`.
    pub async fn text_with_limit(self, limit: usize) -> Result<String, Error> {
        let bytes = self.collect_with_limit(Some(limit)).await?;
        String::from_utf8(bytes).map_err(|error| Error::InvalidResponse(error.to_string()))
    }

    /// Consumes the response and decodes the body as JSON.
    ///
    /// The body is read through the normal response-size limit.
    #[cfg(feature = "json")]
    pub async fn json<T: json::DecodeOwned>(self) -> Result<T, Error> {
        let bytes = self.bytes().await?;
        Ok(json::from_slice_owned(&bytes)?)
    }
}

impl Stream for ResponseBody {
    type Item = Result<Bytes, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }

        match &mut this.inner {
            BodyInner::Empty => {
                this.finished = true;
                Poll::Ready(None)
            }
            BodyInner::Bytes(bytes) => {
                this.finished = true;
                Poll::Ready(bytes.take().map(Ok))
            }
            BodyInner::Stream(stream) => {
                if this.total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    this.finished = true;
                    this.guard.take();
                    this.inner = BodyInner::Empty;
                    return Poll::Ready(Some(Err(Error::Timeout {
                        phase: TimeoutPhase::Total,
                    })));
                }

                match stream.as_mut().poll_next(cx) {
                    Poll::Ready(Some(Ok(bytes))) => {
                        this.sleep = None;
                        Poll::Ready(Some(Ok(bytes)))
                    }
                    Poll::Ready(Some(Err(error))) => {
                        this.finished = true;
                        this.guard.take();
                        Poll::Ready(Some(Err(error)))
                    }
                    Poll::Ready(None) => {
                        this.finished = true;
                        if let Some(guard) = this.guard.take() {
                            guard.finish();
                        }
                        Poll::Ready(None)
                    }
                    Poll::Pending => {
                        if this.sleep.is_none() {
                            let read_deadline = deadline_after(this.read_timeout);
                            if let Some(deadline) = min_deadline(read_deadline, this.total_deadline) {
                                this.sleep = Some(Box::pin(tokio::time::sleep_until(deadline)));
                            }
                        }
                        if let Some(sleep) = this.sleep.as_mut()
                            && sleep.as_mut().poll(cx).is_ready()
                        {
                            this.finished = true;
                            this.guard.take();
                            this.inner = BodyInner::Empty;
                            let phase = if this.total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                                TimeoutPhase::Total
                            } else {
                                TimeoutPhase::Read
                            };
                            return Poll::Ready(Some(Err(Error::Timeout {
                                phase,
                            })));
                        }
                        Poll::Pending
                    }
                }
            }
        }
    }
}

impl From<()> for ResponseBody {
    fn from(_: ()) -> Self {
        ResponseBody::empty()
    }
}

impl From<Bytes> for ResponseBody {
    fn from(value: Bytes) -> Self {
        ResponseBody::from_bytes(value)
    }
}

impl From<Vec<u8>> for ResponseBody {
    fn from(value: Vec<u8>) -> Self {
        ResponseBody::from_bytes(Bytes::from(value))
    }
}

impl From<String> for ResponseBody {
    fn from(value: String) -> Self {
        ResponseBody::from_bytes(Bytes::from(value))
    }
}

impl From<&str> for ResponseBody {
    fn from(value: &str) -> Self {
        ResponseBody::from_bytes(Bytes::copy_from_slice(value.as_bytes()))
    }
}

impl From<&[u8]> for ResponseBody {
    fn from(value: &[u8]) -> Self {
        ResponseBody::from_bytes(Bytes::copy_from_slice(value))
    }
}

#[allow(dead_code)]
fn _assert_response_send() {
    fn assert_send<T: Send>() {}
    assert_send::<Response>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_types::HeaderValue;

    #[tokio::test]
    async fn empty_and_byte_bodies() {
        let response = Response::new(());
        assert_eq!(response.bytes().await.unwrap(), Bytes::new());

        let response = Response::new(Bytes::from_static(b"hello"));
        assert_eq!(response.bytes().await.unwrap(), Bytes::from_static(b"hello"));
    }

    #[tokio::test]
    async fn content_length_hint_is_capped_and_only_used_when_data_arrives() {
        let mut response = Response::new(Bytes::from_static(b"hello"));
        response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static("9999999999"));
        let before = alloc_counter::counters();
        let bytes = response.bytes().await.unwrap();
        let delta = alloc_counter::counters().delta(before);
        assert_eq!(&bytes[..], b"hello");
        assert!(
            delta.bytes <= (MAX_BODY_PREALLOC + 64 * 1024) as u64,
            "a huge Content-Length reserved {} bytes",
            delta.bytes
        );

        // A lying Content-Length must not allocate for a body that never
        // arrives.
        let mut response = Response::new(());
        response
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static("9999999999"));
        let before = alloc_counter::counters();
        assert!(response.bytes().await.unwrap().is_empty());
        let delta = alloc_counter::counters().delta(before);
        assert_eq!(delta.bytes, 0, "empty body reserved {} bytes", delta.bytes);
    }

    #[tokio::test]
    async fn streamed_body_enforces_limits() {
        let body = futures_util::stream::iter([Ok(Bytes::from_static(b"hello")), Ok(Bytes::from_static(b" world"))]);
        let response = Response::new(ResponseBody::from_stream(body));
        assert_eq!(response.bytes_with_limit(11).await.unwrap(), Bytes::from_static(b"hello world"));

        let body = futures_util::stream::iter([Ok(Bytes::from_static(b"hello"))]);
        let response = Response::new(ResponseBody::from_stream(body));
        assert!(matches!(
            response.bytes_with_limit(4).await,
            Err(Error::BodyTooLarge {
                limit: 4
            })
        ));
    }
}
