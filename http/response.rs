//! Response body streaming and client response context.

use std::{
    fmt,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use small_collections::SmallVec;
use tokio::time::{Instant, Sleep};
use url::Url;

#[cfg(feature = "http2")]
use crate::pool::H2Lease;
use crate::{
    error::{Error, TimeoutPhase},
    http_types::Response,
    pool::H1Lease,
    timeout::{deadline_after, min_deadline},
};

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
        let mut body = self.body;
        let mut chunks: SmallVec<Bytes, 8> = SmallVec::new();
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
            chunks.push(chunk);
        }
        // Copy once into a correctly-sized buffer instead of repeatedly
        // reallocating a growing `Vec` as chunks arrive.
        let mut out = Vec::with_capacity(total);
        for chunk in chunks {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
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

    #[tokio::test]
    async fn empty_and_byte_bodies() {
        let response = Response::new(());
        assert_eq!(response.bytes().await.unwrap(), Bytes::new());

        let response = Response::new(Bytes::from_static(b"hello"));
        assert_eq!(response.bytes().await.unwrap(), Bytes::from_static(b"hello"));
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
