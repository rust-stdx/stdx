//! The HTTP/3 response body stream.

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_util::Stream;

use super::{
    Http3Error,
    client::IncomingBody,
    connection::{H3Conn, H3Response},
    request::response_has_no_body,
};
use crate::{
    error::Error,
    http_types::{Method, StatusCode},
};

/// The receive half of an HTTP/3 request stream.
pub(crate) struct H3Body {
    body: Option<IncomingBody>,
    conn: std::sync::Arc<H3Conn>,
    slot: Option<super::connection::StreamSlot>,
    method: Method,
    status: StatusCode,
    declared_length: Option<u64>,
    received: u64,
    finished: bool,
}

impl H3Body {
    pub(crate) fn new(response: H3Response) -> (Self, crate::http_types::response::Parts) {
        let parts = response.parts;
        let body = H3Body {
            body: Some(response.body),
            conn: response.conn,
            slot: Some(response.slot),
            method: response.method,
            status: parts.status,
            declared_length: response.declared_length,
            received: 0,
            finished: false,
        };
        (body, parts)
    }

    fn finish(&mut self) -> Result<(), Error> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.body.take();
        self.slot.take();
        self.conn.touch();

        if response_has_no_body(&self.method, self.status) {
            return Ok(());
        }
        if let Some(declared) = self.declared_length
            && self.received != declared
        {
            return Err(Error::Http3(Http3Error::InvalidResponse(format!(
                "Content-Length is {declared} but the body has {} bytes",
                self.received
            ))));
        }
        Ok(())
    }

    fn check_length(&self) -> Result<(), Error> {
        if let Some(declared) = self.declared_length
            && self.received > declared
        {
            return Err(Error::Http3(Http3Error::InvalidResponse(format!(
                "the body exceeds the declared Content-Length of {declared}"
            ))));
        }
        Ok(())
    }
}

impl Stream for H3Body {
    type Item = Result<Bytes, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        let Some(body) = this.body.as_mut() else {
            this.finished = true;
            return Poll::Ready(None);
        };

        match Pin::new(body).poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                this.received = this.received.saturating_add(bytes.len() as u64);
                if let Err(error) = this.check_length() {
                    this.finished = true;
                    this.body.take();
                    this.slot.take();
                    this.conn.touch();
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(error))) => {
                this.finished = true;
                this.body.take();
                this.slot.take();
                this.conn.touch();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => match this.finish() {
                Ok(()) => Poll::Ready(None),
                Err(error) => Poll::Ready(Some(Err(error))),
            },
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for H3Body {
    fn drop(&mut self) {
        // Dropping `IncomingBody` cancels the response task, which sends
        // STOP_SENDING for the underlying QUIC stream.
        self.body.take();
        self.slot.take();
        self.conn.touch();
    }
}
