//! Raw HTTP/1.1 helpers for server-correctness tests.
//!
//! [`Client::send_raw_http1`](crate::Client::send_raw_http1) writes one buffer
//! and reads until EOF. [`RawHttp1Connection`] exposes the same fresh,
//! unpooled connection as a small read/write object, for tests that need to
//! interleave partial writes and reads or inspect the response incrementally.
//!
//! The connection is never pooled, reused, retried, or redirected. DNS, TCP,
//! and TLS still use the client's configured resolver, roots, and timeouts.
//! Response bytes are not parsed.

use std::time::Duration;

use bytes::Bytes;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::Instant,
};

use crate::{
    connector::Io,
    error::{Error, TimeoutPhase},
    timeout::{at, deadline_after, min_deadline},
};

/// A raw, unpooled HTTP/1.1 connection.
///
/// Create one with [`connect`](Self::connect), then write request bytes with
/// [`write_all`](Self::write_all) and read the response with
/// [`read`](Self::read) or [`read_to_end`](Self::read_to_end).
///
/// This type is intended for testing servers with request bytes that the typed
/// [`Request`](crate::Request) builder cannot represent, including invalid
/// header syntax and ambiguous framing. Never use it with untrusted input.
pub struct RawHttp1Connection {
    io: Io,
    total: Option<Instant>,
    read_timeout: Option<Duration>,
    max_response_body_size: usize,
}

impl RawHttp1Connection {
    pub(crate) fn new(
        io: Io,
        total: Option<Instant>,
        read_timeout: Option<Duration>,
        max_response_body_size: usize,
    ) -> Self {
        RawHttp1Connection {
            io,
            total,
            read_timeout,
            max_response_body_size,
        }
    }

    /// Opens a fresh HTTP/1.1 connection to `url`.
    ///
    /// Relative URLs are resolved against the client's base URL. HTTP/2 is
    /// never negotiated; TLS offers only `http/1.1`.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid URL or scheme, DNS/TCP/TLS failures, and
    /// timeouts.
    pub async fn connect(client: &crate::Client, url: impl AsRef<str>) -> Result<Self, Error> {
        client.open_raw_http1(url.as_ref()).await
    }

    /// Writes all of `bytes` to the connection.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Timeout`] with [`TimeoutPhase::Total`] when the
    /// client-wide total timeout expires, or an I/O error.
    pub async fn write_all(&mut self, bytes: &[u8]) -> Result<(), Error> {
        at(self.total, TimeoutPhase::Total, self.io.write_all(bytes)).await??;
        Ok(())
    }

    /// Flushes buffered request bytes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Timeout`] with [`TimeoutPhase::Total`] when the
    /// client-wide total timeout expires, or an I/O error.
    pub async fn flush(&mut self) -> Result<(), Error> {
        at(self.total, TimeoutPhase::Total, self.io.flush()).await??;
        Ok(())
    }

    /// Shuts down the write side of the connection.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Timeout`] with [`TimeoutPhase::Total`] when the
    /// client-wide total timeout expires, or an I/O error.
    pub async fn shutdown(&mut self) -> Result<(), Error> {
        at(self.total, TimeoutPhase::Total, self.io.shutdown()).await??;
        Ok(())
    }

    /// Reads up to `buf.len()` response bytes.
    ///
    /// Returns `0` at EOF. Each call is bounded by the client read timeout and
    /// by the client's total timeout, if configured. This method does not
    /// enforce a response-size limit; use [`read_to_end`](Self::read_to_end)
    /// for that.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Timeout`] with [`TimeoutPhase::Read`] when the read
    /// timeout or the total timeout expires, or an I/O error.
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let deadline = min_deadline(deadline_after(self.read_timeout), self.total);
        Ok(at(deadline, TimeoutPhase::Read, self.io.read(buf)).await??)
    }

    /// Reads until EOF and returns the complete response.
    ///
    /// The response is capped at
    /// [`ClientBuilder::max_response_body_size`](crate::ClientBuilder::max_response_body_size)
    /// when configured, or 8 MiB otherwise. A server that keeps the connection
    /// open until the read timeout produces [`Error::Timeout`] with
    /// [`TimeoutPhase::Read`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::BodyTooLarge`] when the cap is exceeded, or a read
    /// timeout or I/O error.
    pub async fn read_to_end(&mut self) -> Result<Bytes, Error> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let read = self.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            if out.len() + read > self.max_response_body_size {
                return Err(Error::BodyTooLarge {
                    limit: self.max_response_body_size,
                });
            }
            out.extend_from_slice(&chunk[..read]);
        }
        Ok(Bytes::from(out))
    }

    /// Returns the cap applied by [`read_to_end`](Self::read_to_end).
    pub fn max_response_body_size(&self) -> usize {
        self.max_response_body_size
    }
}
