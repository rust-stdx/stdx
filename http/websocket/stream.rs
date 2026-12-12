//! The WebSocket frame state machine, `Stream`, and `Sink` implementations.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_util::{Sink, Stream, stream::FusedStream};
use random::Rng;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::{
    ControlFrame, Message, PendingSend, ReadState, State, WebSocket, WebSocketError, WebSocketTimeoutPhase,
    frame::{self, FrameHeader, MAX_CONTROL_PAYLOAD, OpCode},
};

impl Stream for WebSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if this.failed {
            return Poll::Ready(None);
        }

        if let Some(error) = this.pending_error.take() {
            match this.poll_flush_inner(cx) {
                Poll::Ready(_) => {
                    this.failed = true;
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Pending => {
                    this.pending_error = Some(error);
                    return Poll::Pending;
                }
            }
        }

        if this.state == State::Closed && this.read_done {
            return Poll::Ready(None);
        }

        // Flush queued pongs and close replies before blocking on a read.
        if let Poll::Ready(Err(error)) = this.poll_flush_inner(cx) {
            this.failed = true;
            this.state = State::Closed;
            this.read_done = true;
            return Poll::Ready(Some(Err(error)));
        }

        loop {
            match this.poll_read_frame(cx) {
                Poll::Ready(Ok(Some(message))) => return Poll::Ready(Some(Ok(message))),
                Poll::Ready(Ok(None)) => continue,
                Poll::Ready(Err(error)) => {
                    this.state = State::Closed;
                    this.read_done = true;
                    this.pending_error = Some(error);
                    match this.poll_flush_inner(cx) {
                        Poll::Ready(_) => {
                            let error = this.pending_error.take().expect("pending error");
                            this.failed = true;
                            return Poll::Ready(Some(Err(error)));
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl FusedStream for WebSocket {
    fn is_terminated(&self) -> bool {
        self.failed || (self.state == State::Closed && self.read_done)
    }
}

impl Sink<Message> for WebSocket {
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        if this.state != State::Open {
            return Poll::Ready(Err(WebSocketError::AlreadyClosed));
        }
        this.poll_flush_inner(cx)
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), Self::Error> {
        let this = self.get_mut();
        if this.state != State::Open {
            return Err(WebSocketError::AlreadyClosed);
        }
        if this.pending_send.is_some() {
            return Err(WebSocketError::WriteBufferFull);
        }

        match message {
            Message::Text(text) => {
                let data = text.into_bytes();
                this.pending_send = Some(PendingSend {
                    opcode: OpCode::Text,
                    data,
                    offset: 0,
                    first: true,
                });
            }
            Message::Binary(data) => {
                this.pending_send = Some(PendingSend {
                    opcode: OpCode::Binary,
                    data,
                    offset: 0,
                    first: true,
                });
            }
            Message::Ping(payload) => this.queue_control(OpCode::Ping, payload)?,
            Message::Pong(payload) => this.queue_control(OpCode::Pong, payload)?,
        }

        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_flush_inner(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        if this.state == State::Closed {
            return Poll::Ready(Ok(()));
        }
        if this.state == State::Open
            && let Err(error) = this.start_close(None, "")
        {
            return Poll::Ready(Err(error));
        }

        match this.poll_flush_inner(cx) {
            Poll::Ready(Ok(())) => match this.io.as_mut() {
                Some(io) => match Pin::new(io).poll_shutdown(cx) {
                    Poll::Ready(Ok(())) => {
                        this.state = State::Closed;
                        this.read_done = true;
                        Poll::Ready(Ok(()))
                    }
                    Poll::Ready(Err(error)) => {
                        this.state = State::Closed;
                        this.read_done = true;
                        Poll::Ready(Err(WebSocketError::Io(error)))
                    }
                    Poll::Pending => Poll::Pending,
                },
                None => {
                    this.state = State::Closed;
                    this.read_done = true;
                    Poll::Ready(Ok(()))
                }
            },
            Poll::Ready(Err(error)) => {
                this.state = State::Closed;
                this.read_done = true;
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl WebSocket {
    fn poll_read_frame(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Message>, WebSocketError>> {
        loop {
            match self.read_state {
                ReadState::Header => match frame::parse_header(&self.read_buf, self.config.max_frame_size) {
                    Ok(Some((header, consumed))) => {
                        self.read_buf.advance(consumed);
                        self.read_sleep = None;

                        if header.mask.is_some() {
                            let error = WebSocketError::Protocol("masked frame from server".into());
                            return Poll::Ready(Err(self.fail_with(error, super::CloseCode::PROTOCOL_ERROR)));
                        }

                        if let Err(error) = self.begin_frame(header) {
                            return Poll::Ready(Err(error));
                        }

                        self.read_state = ReadState::Payload {
                            header,
                            remaining: header.payload_len,
                        };
                    }
                    Ok(None) => match self.poll_read_more(cx) {
                        Poll::Ready(Ok(())) => continue,
                        Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                        Poll::Pending => return Poll::Pending,
                    },
                    Err(error) => {
                        let code = close_code_for(&error);
                        return Poll::Ready(Err(self.fail_with(error, code)));
                    }
                },
                ReadState::Payload {
                    header,
                    remaining,
                } => {
                    if remaining == 0 {
                        self.read_state = ReadState::Header;
                        match self.finish_frame(header) {
                            Ok(Some(message)) => return Poll::Ready(Ok(Some(message))),
                            Ok(None) => continue,
                            Err(error) => return Poll::Ready(Err(error)),
                        }
                    }

                    if self.read_buf.is_empty() {
                        match self.poll_read_more(cx) {
                            Poll::Ready(Ok(())) => continue,
                            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                            Poll::Pending => return Poll::Pending,
                        }
                    }

                    let take = remaining.min(self.read_buf.len());
                    let chunk = self.read_buf.split_to(take);
                    self.read_sleep = None;
                    self.read_state = ReadState::Payload {
                        header,
                        remaining: remaining - take,
                    };

                    if header.opcode.is_control() {
                        self.control_payload.extend_from_slice(&chunk);
                    } else if let Err(error) = self.append_message(&chunk) {
                        let code = close_code_for(&error);
                        return Poll::Ready(Err(self.fail_with(error, code)));
                    }
                }
            }
        }
    }

    fn poll_read_more(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), WebSocketError>> {
        let mut chunk = [0u8; 16 * 1024];
        let mut read_buf = ReadBuf::new(&mut chunk);

        let Some(io) = self.io.as_mut() else {
            return Poll::Ready(Err(WebSocketError::AlreadyClosed));
        };
        match Pin::new(io).poll_read(cx, &mut read_buf) {
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled();
                if filled.is_empty() {
                    return Poll::Ready(Err(WebSocketError::AbnormalClosure));
                }
                self.read_buf.extend_from_slice(filled);
                self.read_sleep = None;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(WebSocketError::Io(error))),
            Poll::Pending => {
                if let Some(timeout) = self.config.read_timeout {
                    if self.read_sleep.is_none() {
                        self.read_sleep = Some(Box::pin(tokio::time::sleep(timeout)));
                    }
                    if let Some(sleep) = self.read_sleep.as_mut()
                        && sleep.as_mut().poll(cx).is_ready()
                    {
                        self.queue_close_reply(super::CloseCode::GOING_AWAY);
                        return Poll::Ready(Err(WebSocketError::Timeout {
                            phase: WebSocketTimeoutPhase::Read,
                        }));
                    }
                }
                Poll::Pending
            }
        }
    }

    fn begin_frame(&mut self, header: FrameHeader) -> Result<(), WebSocketError> {
        match header.opcode {
            OpCode::Text | OpCode::Binary => {
                if self.message_opcode.is_some() {
                    return Err(self.fail_with(
                        WebSocketError::Protocol("new data frame during a fragmented message".into()),
                        super::CloseCode::PROTOCOL_ERROR,
                    ));
                }
                self.message_opcode = Some(header.opcode);
                self.message_buf.clear();
                self.message_len = 0;
                self.message_fragments = 1;
                self.utf8_tail_len = 0;
            }
            OpCode::Continuation => {
                if self.message_opcode.is_none() {
                    return Err(self.fail_with(
                        WebSocketError::Protocol("continuation frame without a start frame".into()),
                        super::CloseCode::PROTOCOL_ERROR,
                    ));
                }
                self.message_fragments += 1;
                if self.message_fragments > self.config.max_fragments {
                    return Err(self.fail_with(
                        WebSocketError::Protocol("too many message fragments".into()),
                        super::CloseCode::MESSAGE_TOO_BIG,
                    ));
                }
            }
            OpCode::Close | OpCode::Ping | OpCode::Pong => {
                self.control_payload.clear();
            }
        }
        Ok(())
    }

    fn append_message(&mut self, chunk: &[u8]) -> Result<(), WebSocketError> {
        let new_len = self
            .message_len
            .checked_add(chunk.len())
            .ok_or(WebSocketError::MessageTooBig {
                size: usize::MAX,
                max: self.config.max_message_size,
            })?;
        if new_len > self.config.max_message_size {
            return Err(WebSocketError::MessageTooBig {
                size: new_len,
                max: self.config.max_message_size,
            });
        }
        if self.message_opcode == Some(OpCode::Text) {
            self.validate_text_chunk(chunk)?;
        }
        self.message_len = new_len;
        self.message_buf.extend_from_slice(chunk);
        Ok(())
    }

    fn validate_text_chunk(&mut self, chunk: &[u8]) -> Result<(), WebSocketError> {
        let mut start = 0usize;
        if self.utf8_tail_len > 0 {
            let mut small = [0u8; 8];
            let tail = self.utf8_tail_len;
            small[..tail].copy_from_slice(&self.utf8_tail[..tail]);
            let take = chunk.len().min(8 - tail);
            small[tail..tail + take].copy_from_slice(&chunk[..take]);
            match std::str::from_utf8(&small[..tail + take]) {
                Ok(_) => {
                    self.utf8_tail_len = 0;
                    start = take;
                }
                Err(error) => {
                    if error.error_len().is_some() {
                        return Err(WebSocketError::InvalidUtf8);
                    }
                    let valid = error.valid_up_to();
                    let remainder = &small[valid..tail + take];
                    if remainder.len() > 3 {
                        return Err(WebSocketError::InvalidUtf8);
                    }
                    self.utf8_tail[..remainder.len()].copy_from_slice(remainder);
                    self.utf8_tail_len = remainder.len();
                    return Ok(());
                }
            }
        }
        match std::str::from_utf8(&chunk[start..]) {
            Ok(_) => Ok(()),
            Err(error) => {
                if error.error_len().is_some() {
                    return Err(WebSocketError::InvalidUtf8);
                }
                let valid = error.valid_up_to();
                let remainder = &chunk[start + valid..];
                if remainder.len() > 3 {
                    return Err(WebSocketError::InvalidUtf8);
                }
                self.utf8_tail[..remainder.len()].copy_from_slice(remainder);
                self.utf8_tail_len = remainder.len();
                Ok(())
            }
        }
    }

    fn finish_frame(&mut self, header: FrameHeader) -> Result<Option<Message>, WebSocketError> {
        match header.opcode {
            OpCode::Ping => {
                let payload = Bytes::from(std::mem::take(&mut self.control_payload));
                if self.config.auto_pong
                    && self.state == State::Open
                    && let Err(error) = self.queue_control(OpCode::Pong, payload.clone())
                {
                    return Err(self.fail_with(error, super::CloseCode::INTERNAL_ERROR));
                }
                Ok(Some(Message::Ping(payload)))
            }
            OpCode::Pong => {
                let payload = Bytes::from(std::mem::take(&mut self.control_payload));
                Ok(Some(Message::Pong(payload)))
            }
            OpCode::Close => {
                let payload = std::mem::take(&mut self.control_payload);
                match frame::decode_close(&payload) {
                    Ok(close) => {
                        self.close_info = close.clone();
                        match &close {
                            Some(frame) => self.queue_close_reply(frame.code),
                            None => {
                                let _ = self.start_close(None, "");
                            }
                        }
                        self.state = State::Closed;
                        self.read_done = true;
                        Err(WebSocketError::Closed {
                            code: close.as_ref().map(|frame| frame.code),
                            reason: close.map(|frame| frame.reason).unwrap_or_default().into(),
                        })
                    }
                    Err(error) => {
                        let code = close_code_for(&error);
                        Err(self.fail_with(error, code))
                    }
                }
            }
            OpCode::Text | OpCode::Binary | OpCode::Continuation => {
                if !header.fin {
                    return Ok(None);
                }

                let opcode = self.message_opcode.take().expect("data frame without message state");
                let data = std::mem::take(&mut self.message_buf).freeze();
                self.message_len = 0;
                self.message_fragments = 0;

                match opcode {
                    OpCode::Text => {
                        if utf8::from_utf8(&data).is_err() {
                            return Err(self.fail_with(WebSocketError::InvalidUtf8, super::CloseCode::INVALID_PAYLOAD));
                        }
                        Ok(Some(Message::Text(super::Text::from_validated(data))))
                    }
                    OpCode::Binary => Ok(Some(Message::Binary(data))),
                    _ => unreachable!("message opcode is always text or binary"),
                }
            }
        }
    }

    fn fail_with(&mut self, error: WebSocketError, code: super::CloseCode) -> WebSocketError {
        self.queue_close_reply(code);
        self.state = State::Closed;
        self.read_done = true;
        error
    }

    pub(crate) fn queue_control(&mut self, opcode: OpCode, payload: Bytes) -> Result<(), WebSocketError> {
        if payload.len() > MAX_CONTROL_PAYLOAD {
            return Err(WebSocketError::MessageTooBig {
                size: payload.len(),
                max: MAX_CONTROL_PAYLOAD,
            });
        }
        if self.pending_control.len() >= self.config.max_pending_control_frames {
            return Err(WebSocketError::WriteBufferFull);
        }
        self.pending_control.push_back(ControlFrame {
            opcode,
            payload,
        });
        Ok(())
    }

    pub(crate) fn poll_flush_inner(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), WebSocketError>> {
        loop {
            if !self.write_buf.is_empty() {
                let Some(io) = self.io.as_mut() else {
                    return Poll::Ready(Err(WebSocketError::AlreadyClosed));
                };
                match Pin::new(io).poll_write(cx, &self.write_buf) {
                    Poll::Ready(Ok(0)) => {
                        self.state = State::Closed;
                        self.read_done = true;
                        return Poll::Ready(Err(WebSocketError::Io(std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            "failed to write WebSocket frame",
                        ))));
                    }
                    Poll::Ready(Ok(written)) => {
                        self.write_buf.advance(written);
                        self.write_sleep = None;
                        continue;
                    }
                    Poll::Ready(Err(error)) => {
                        self.state = State::Closed;
                        self.read_done = true;
                        return Poll::Ready(Err(WebSocketError::Io(error)));
                    }
                    Poll::Pending => {
                        if let Some(timeout) = self.config.write_timeout {
                            if self.write_sleep.is_none() {
                                self.write_sleep = Some(Box::pin(tokio::time::sleep(timeout)));
                            }
                            if let Some(sleep) = self.write_sleep.as_mut()
                                && sleep.as_mut().poll(cx).is_ready()
                            {
                                self.state = State::Closed;
                                self.read_done = true;
                                return Poll::Ready(Err(WebSocketError::Timeout {
                                    phase: WebSocketTimeoutPhase::Write,
                                }));
                            }
                        }
                        return Poll::Pending;
                    }
                }
            }

            if let Some(control) = self.pending_control.pop_front() {
                encode_frame(&mut self.write_buf, control.opcode, &control.payload, true);
                continue;
            }

            if self.state != State::Open {
                // Never encode DATA after a Close frame.
                self.pending_send = None;
            }
            if let Some(pending) = self.pending_send.take() {
                let end = (pending.offset + self.config.write_frame_size).min(pending.data.len());
                let chunk = pending.data.slice(pending.offset..end);
                let fin = end == pending.data.len();
                let opcode = if pending.first {
                    pending.opcode
                } else {
                    OpCode::Continuation
                };

                encode_frame(&mut self.write_buf, opcode, &chunk, fin);

                if !fin {
                    self.pending_send = Some(PendingSend {
                        opcode: pending.opcode,
                        data: pending.data,
                        offset: end,
                        first: false,
                    });
                }
                continue;
            }

            let Some(io) = self.io.as_mut() else {
                return Poll::Ready(Err(WebSocketError::AlreadyClosed));
            };
            return match Pin::new(io).poll_flush(cx) {
                Poll::Ready(Ok(())) => {
                    self.write_sleep = None;
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(error)) => {
                    self.state = State::Closed;
                    self.read_done = true;
                    Poll::Ready(Err(WebSocketError::Io(error)))
                }
                Poll::Pending => {
                    if let Some(timeout) = self.config.write_timeout {
                        if self.write_sleep.is_none() {
                            self.write_sleep = Some(Box::pin(tokio::time::sleep(timeout)));
                        }
                        if let Some(sleep) = self.write_sleep.as_mut()
                            && sleep.as_mut().poll(cx).is_ready()
                        {
                            self.state = State::Closed;
                            self.read_done = true;
                            return Poll::Ready(Err(WebSocketError::Timeout {
                                phase: WebSocketTimeoutPhase::Write,
                            }));
                        }
                    }
                    Poll::Pending
                }
            };
        }
    }
}

fn encode_frame(buf: &mut BytesMut, opcode: OpCode, payload: &[u8], fin: bool) {
    let mut mask = [0u8; 4];
    random::thread_rng().fill_bytes(&mut mask);
    frame::encode_header(buf, fin, opcode, payload.len(), Some(mask));

    let start = buf.len();
    buf.put_slice(payload);
    frame::apply_mask(&mut buf[start..], mask, 0);
}

fn close_code_for(error: &WebSocketError) -> super::CloseCode {
    match error {
        WebSocketError::MessageTooBig {
            ..
        }
        | WebSocketError::FrameTooBig {
            ..
        } => super::CloseCode::MESSAGE_TOO_BIG,
        WebSocketError::InvalidUtf8 => super::CloseCode::INVALID_PAYLOAD,
        WebSocketError::Protocol(_) => super::CloseCode::PROTOCOL_ERROR,
        _ => super::CloseCode::INTERNAL_ERROR,
    }
}
