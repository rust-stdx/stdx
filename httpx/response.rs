//! Response type and response-body streaming.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http::{HeaderMap, StatusCode, Version};
use small_collections::SmallVec;
use tokio::time::{Instant, Sleep};
use url::Url;

#[cfg(feature = "http2")]
use crate::pool::H2Lease;
use crate::{
    error::{Error, TimeoutPhase},
    pool::H1Lease,
    timeout::{deadline_after, min_deadline},
};

/// A response returned by [`crate::Client::send`].
pub struct Response {
    pub(crate) status: StatusCode,
    pub(crate) version: Version,
    pub(crate) headers: HeaderMap,
    pub(crate) url: Url,
    pub(crate) body: ResponseBody,
    pub(crate) max_body_size: Option<usize>,
}

impl Response {
    /// Returns the response status.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Returns the response headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Returns the HTTP version used for the response.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns the final URL after redirects.
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// Consumes the response and returns its body stream.
    pub fn into_stream(self) -> ResponseBody {
        self.body
    }

    /// Consumes the response and buffers the complete body.
    ///
    /// This is unbounded unless [`ClientBuilder::max_response_body_size`](crate::ClientBuilder::max_response_body_size)
    /// was configured. Use [`bytes_with_limit`](Self::bytes_with_limit) for a
    /// per-call bound.
    pub async fn bytes(self) -> Result<Bytes, Error> {
        let limit = self.max_body_size;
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
    /// This is unbounded unless [`ClientBuilder::max_response_body_size`](crate::ClientBuilder::max_response_body_size)
    /// was configured.
    pub async fn text(self) -> Result<String, Error> {
        let limit = self.max_body_size;
        let bytes = self.collect_with_limit(limit).await?;
        String::from_utf8(bytes).map_err(|error| Error::InvalidResponse(error.to_string()))
    }

    /// Consumes the response and decodes the body as UTF-8, enforcing `limit`.
    pub async fn text_with_limit(self, limit: usize) -> Result<String, Error> {
        let bytes = self.collect_with_limit(Some(limit)).await?;
        String::from_utf8(bytes).map_err(|error| Error::InvalidResponse(error.to_string()))
    }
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

/// The streaming body of a [`Response`].
///
/// Dropping the body before it is fully read discards the underlying
/// HTTP/1.1 connection, releases the HTTP/2 stream slot, or cancels the
/// HTTP/3 request stream.
pub struct ResponseBody {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send>>,
    guard: Option<BodyGuard>,
    total_deadline: Option<Instant>,
    read_timeout: Option<Duration>,
    sleep: Option<Pin<Box<Sleep>>>,
    finished: bool,
}

impl ResponseBody {
    #[cfg(feature = "http2")]
    pub(crate) fn new_http2(
        body: crate::http2::IncomingBody,
        guard: BodyGuard,
        total_deadline: Option<Instant>,
        read_timeout: Option<Duration>,
    ) -> Self {
        let body = body.map(|chunk| chunk.map_err(Error::Http2));
        Self::new_stream(body, guard, total_deadline, read_timeout)
    }

    pub(crate) fn new_http1(
        body: crate::http1::IncomingBody,
        guard: BodyGuard,
        total_deadline: Option<Instant>,
        read_timeout: Option<Duration>,
    ) -> Self {
        let body = body.map(|chunk| chunk.map_err(Error::Http1));
        Self::new_stream(body, guard, total_deadline, read_timeout)
    }

    pub(crate) fn new_stream<S>(
        stream: S,
        guard: BodyGuard,
        total_deadline: Option<Instant>,
        read_timeout: Option<Duration>,
    ) -> Self
    where
        S: Stream<Item = Result<Bytes, Error>> + Send + 'static,
    {
        ResponseBody {
            inner: Box::pin(stream),
            guard: Some(guard),
            total_deadline,
            read_timeout,
            sleep: None,
            finished: false,
        }
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) fn new_h3(
        body: crate::http3::body::H3Body,
        total_deadline: Option<Instant>,
        read_timeout: Option<Duration>,
    ) -> Self {
        ResponseBody {
            inner: Box::pin(body),
            guard: None,
            total_deadline,
            read_timeout,
            sleep: None,
            finished: false,
        }
    }
}

impl Stream for ResponseBody {
    type Item = Result<Bytes, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }

        if this.total_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            this.finished = true;
            this.guard.take();
            this.inner = Box::pin(futures_util::stream::empty());
            return Poll::Ready(Some(Err(Error::Timeout {
                phase: TimeoutPhase::Total,
            })));
        }

        match this.inner.as_mut().poll_next(cx) {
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
                    this.inner = Box::pin(futures_util::stream::empty());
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

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("version", &self.version)
            .field("header_names", &self.headers.keys().collect::<Vec<_>>())
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}
