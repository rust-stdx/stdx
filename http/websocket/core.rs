//! The shared WebSocket frame state machine used by the client and the server.
//!
//! [`Core`] owns the transport and enforces every RFC 6455 rule that does not
//! depend on the HTTP handshake. It is role-aware:
//!
//! - [`Role::Client`] masks outgoing frames and rejects masked incoming frames.
//! - [`Role::Server`] never masks outgoing frames, requires masked incoming
//!   frames (unless explicitly allowed), and unmasks payloads in place.
//!
//! Message reassembly is bounded by [`WebSocketConfig::max_message_size`],
//! [`WebSocketConfig::max_frame_size`], and [`WebSocketConfig::max_fragments`],
//! and optionally by a shared [`MessageBudget`] so a server can cap the bytes
//! buffered across every connection.

use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use random::Rng;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::Notify,
    time::Sleep,
};

use super::{
    CloseCode, CloseFrame, Message, Text, WebSocketConfig, WebSocketError, WebSocketTimeoutPhase,
    frame::{self, FrameHeader, MAX_CONTROL_PAYLOAD, OpCode},
};

const READ_CHUNK: usize = 16 * 1024;
const INITIAL_READ_CAPACITY: usize = 8 * 1024;
const INITIAL_WRITE_CAPACITY: usize = 8 * 1024;

/// Which side of the connection this endpoint is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Client,
    Server,
}

/// A byte-oriented transport used by [`Core`].
pub(crate) trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T: AsyncRead + AsyncWrite> AsyncReadWrite for T {}

/// Connection lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Open,
    Closing,
    Closed,
}

/// Parser position inside the frame stream.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ReadState {
    Header,
    Payload {
        header: FrameHeader,
        remaining: usize,
        mask_offset: usize,
    },
}

/// A data message that has been accepted but not fully written.
#[derive(Debug)]
pub(crate) struct PendingSend {
    pub(crate) opcode: OpCode,
    pub(crate) data: Bytes,
    pub(crate) offset: usize,
    pub(crate) first: bool,
}

/// A queued control frame.
#[derive(Debug)]
pub(crate) struct ControlFrame {
    pub(crate) opcode: OpCode,
    pub(crate) payload: Bytes,
}

/// A server-wide budget for bytes buffered in partially received messages.
///
/// A budget of zero would reject every message, so callers pass `None` when no
/// limit is configured.
#[derive(Debug)]
pub(crate) struct MessageBudget {
    limit: usize,
    used: AtomicUsize,
}

impl MessageBudget {
    pub(crate) fn new(limit: usize) -> Self {
        MessageBudget {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    /// Tries to reserve `bytes`, returning `false` when the budget is exhausted.
    pub(crate) fn try_reserve(&self, bytes: usize) -> bool {
        let mut current = self.used.load(Ordering::Relaxed);
        loop {
            let Some(next) = current.checked_add(bytes) else {
                return false;
            };
            if next > self.limit {
                return false;
            }
            match self
                .used
                .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    /// Releases a previous reservation. `bytes` must have been reserved.
    pub(crate) fn release(&self, bytes: usize) {
        if bytes != 0 {
            self.used.fetch_sub(bytes, Ordering::AcqRel);
        }
    }
}

/// The shared frame state machine.
pub(crate) struct Core {
    io: Option<Box<dyn AsyncReadWrite + Send + Unpin>>,
    role: Role,
    config: WebSocketConfig,
    allow_unmasked: bool,

    read_buf: BytesMut,
    read_state: ReadState,
    message_buf: BytesMut,
    message_opcode: Option<OpCode>,
    message_len: usize,
    message_fragments: usize,
    discard_message: bool,
    utf8_tail: [u8; 4],
    utf8_tail_len: usize,
    control_payload: Vec<u8>,
    close_info: Option<CloseFrame>,
    close_sent: bool,
    state: State,
    read_done: bool,
    failed: bool,
    pending_error: Option<WebSocketError>,

    write_buf: BytesMut,
    pending_send: Option<PendingSend>,
    pending_control: VecDeque<ControlFrame>,
    read_sleep: Option<Pin<Box<Sleep>>>,
    write_sleep: Option<Pin<Box<Sleep>>>,

    budget: Option<Arc<MessageBudget>>,
    reserved: usize,
    shutdown_wait: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
}

impl Core {
    pub(crate) fn new(
        io: Box<dyn AsyncReadWrite + Send + Unpin>,
        role: Role,
        config: WebSocketConfig,
        budget: Option<Arc<MessageBudget>>,
        shutdown: Option<Arc<Notify>>,
        read_buf: Option<BytesMut>,
    ) -> Self {
        let shutdown_wait = shutdown
            .as_ref()
            .map(|notify| Box::pin(notify.clone().notified_owned()) as Pin<Box<dyn Future<Output = ()> + Send>>);
        let mut read_buf = read_buf.unwrap_or_else(|| BytesMut::with_capacity(INITIAL_READ_CAPACITY));
        if read_buf.capacity() < 1024 {
            read_buf.reserve(INITIAL_READ_CAPACITY.saturating_sub(read_buf.capacity()));
        }
        Core {
            io: Some(io),
            role,
            config,
            allow_unmasked: false,
            read_buf,
            read_state: ReadState::Header,
            message_buf: BytesMut::new(),
            message_opcode: None,
            message_len: 0,
            message_fragments: 0,
            discard_message: false,
            utf8_tail: [0; 4],
            utf8_tail_len: 0,
            control_payload: Vec::new(),
            close_info: None,
            close_sent: false,
            state: State::Open,
            read_done: false,
            failed: false,
            pending_error: None,
            write_buf: BytesMut::with_capacity(INITIAL_WRITE_CAPACITY),
            pending_send: None,
            pending_control: VecDeque::new(),
            read_sleep: None,
            write_sleep: None,
            budget,
            reserved: 0,
            shutdown_wait,
        }
    }

    pub(crate) fn state(&self) -> State {
        self.state
    }

    pub(crate) fn close_info(&self) -> Option<&CloseFrame> {
        self.close_info.as_ref()
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.failed || (self.state == State::Closed && self.read_done)
    }

    pub(crate) fn config(&self) -> &WebSocketConfig {
        &self.config
    }

    /// Polls the next reassembled message.
    pub(crate) fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Message, WebSocketError>>> {
        if self.failed {
            return Poll::Ready(None);
        }

        if let Some(error) = self.pending_error.take() {
            match self.poll_flush_inner(cx) {
                Poll::Ready(_) => {
                    self.failed = true;
                    self.release_message();
                    self.io.take();
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Pending => {
                    self.pending_error = Some(error);
                    return Poll::Pending;
                }
            }
        }

        if self.state == State::Closed && self.read_done {
            return Poll::Ready(None);
        }

        // Flush queued pongs and close replies before blocking on a read, but
        // never let a blocked write stop us from reading: the peer must still
        // be able to deliver a Close frame or a pong while we are backpressured.
        if let Poll::Ready(Err(error)) = self.poll_flush_inner(cx) {
            self.failed = true;
            self.state = State::Closed;
            self.read_done = true;
            self.release_message();
            self.io.take();
            return Poll::Ready(Some(Err(error)));
        }

        if self.shutdown_requested(cx) {
            let error = self.shutdown_error();
            self.state = State::Closed;
            self.read_done = true;
            self.pending_error = Some(error);
            return match self.poll_flush_inner(cx) {
                Poll::Ready(_) => {
                    let error = self.pending_error.take().expect("pending error");
                    self.failed = true;
                    self.release_message();
                    self.io.take();
                    Poll::Ready(Some(Err(error)))
                }
                Poll::Pending => Poll::Pending,
            };
        }

        loop {
            match self.poll_read_frame(cx) {
                Poll::Ready(Ok(Some(message))) => return Poll::Ready(Some(Ok(message))),
                Poll::Ready(Ok(None)) => continue,
                Poll::Ready(Err(error)) => {
                    self.state = State::Closed;
                    self.read_done = true;
                    self.pending_error = Some(error);
                    match self.poll_flush_inner(cx) {
                        Poll::Ready(_) => {
                            let error = self.pending_error.take().expect("pending error");
                            self.failed = true;
                            self.release_message();
                            self.io.take();
                            return Poll::Ready(Some(Err(error)));
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn shutdown_error(&mut self) -> WebSocketError {
        WebSocketError::Closed {
            code: Some(CloseCode::GOING_AWAY),
            reason: "server is shutting down".into(),
        }
    }

    /// Returns `true` once the server shutdown signal has fired.
    fn shutdown_requested(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(wait) = self.shutdown_wait.as_mut() else {
            return false;
        };
        if wait.as_mut().poll(cx).is_ready() {
            self.shutdown_wait = None;
            if self.state == State::Open {
                self.queue_close_reply(CloseCode::GOING_AWAY);
            }
            return true;
        }
        false
    }

    fn poll_read_frame(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Message>, WebSocketError>> {
        loop {
            match self.read_state {
                ReadState::Header => match frame::parse_header(&self.read_buf, self.config.max_frame_size) {
                    Ok(Some((header, consumed))) => {
                        self.read_buf.advance(consumed);
                        self.read_sleep = None;

                        match self.role {
                            Role::Client if header.mask.is_some() => {
                                let error = WebSocketError::Protocol("masked frame from server".into());
                                return Poll::Ready(Err(self.fail_with(error, CloseCode::PROTOCOL_ERROR)));
                            }
                            Role::Server if header.mask.is_none() && !self.allow_unmasked => {
                                let error = WebSocketError::Protocol("unmasked frame from client".into());
                                return Poll::Ready(Err(self.fail_with(error, CloseCode::PROTOCOL_ERROR)));
                            }
                            _ => {}
                        }

                        if let Err(error) = self.begin_frame(header) {
                            return Poll::Ready(Err(error));
                        }

                        self.read_state = ReadState::Payload {
                            header,
                            remaining: header.payload_len,
                            mask_offset: 0,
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
                    mask_offset,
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
                    let mut chunk = self.read_buf.split_to(take);
                    self.read_sleep = None;
                    self.read_state = ReadState::Payload {
                        header,
                        remaining: remaining - take,
                        mask_offset: mask_offset + take,
                    };

                    if let Some(mask) = header.mask {
                        frame::apply_mask(&mut chunk, mask, mask_offset);
                    }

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
        if self.shutdown_requested(cx) {
            let error = self.shutdown_error();
            self.state = State::Closed;
            self.read_done = true;
            return Poll::Ready(Err(error));
        }

        let mut chunk = [0u8; READ_CHUNK];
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
                        self.queue_close_reply(CloseCode::GOING_AWAY);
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
                        CloseCode::PROTOCOL_ERROR,
                    ));
                }
                self.message_opcode = Some(header.opcode);
                self.message_buf.clear();
                // Reserve a bounded hint from the first frame so a large
                // message does not grow the buffer through many reallocations.
                let hint = header.payload_len.min(1024 * 1024);
                if self.message_buf.capacity() < hint {
                    self.message_buf.reserve(hint - self.message_buf.capacity());
                }
                self.message_len = 0;
                self.message_fragments = 1;
                self.utf8_tail_len = 0;
                self.discard_message = self.state != State::Open;
            }
            OpCode::Continuation => {
                if self.message_opcode.is_none() {
                    return Err(self.fail_with(
                        WebSocketError::Protocol("continuation frame without a start frame".into()),
                        CloseCode::PROTOCOL_ERROR,
                    ));
                }
                self.message_fragments += 1;
                if self.message_fragments > self.config.max_fragments {
                    return Err(self.fail_with(
                        WebSocketError::Protocol("too many message fragments".into()),
                        CloseCode::MESSAGE_TOO_BIG,
                    ));
                }
                self.discard_message |= self.state != State::Open;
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

        // After we sent a Close frame nothing may be delivered: any data the
        // peer still sends is discarded so a half-closed peer cannot make us
        // buffer a message.
        if self.discard_message || self.state != State::Open {
            self.message_len = new_len;
            return Ok(());
        }

        if new_len > self.config.max_message_size {
            return Err(WebSocketError::MessageTooBig {
                size: new_len,
                max: self.config.max_message_size,
            });
        }
        if let Some(budget) = &self.budget
            && !budget.try_reserve(chunk.len())
        {
            return Err(WebSocketError::Overloaded);
        }
        self.reserved += chunk.len();
        if self.message_opcode == Some(OpCode::Text)
            && let Err(error) = validate_text_chunk(&mut self.utf8_tail, &mut self.utf8_tail_len, chunk)
        {
            return Err(error);
        }
        self.message_len = new_len;
        self.message_buf.extend_from_slice(chunk);
        Ok(())
    }

    fn finish_frame(&mut self, header: FrameHeader) -> Result<Option<Message>, WebSocketError> {
        match header.opcode {
            OpCode::Ping => {
                let payload = Bytes::from(std::mem::take(&mut self.control_payload));
                if self.config.auto_pong
                    && self.state == State::Open
                    && let Err(error) = self.queue_control(OpCode::Pong, payload.clone())
                {
                    return Err(self.fail_with(error, CloseCode::INTERNAL_ERROR));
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
                        self.release_message();
                        self.message_buf.clear();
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
                let discard = self.discard_message || self.state != State::Open;
                self.message_len = 0;
                self.message_fragments = 0;
                self.discard_message = false;

                if discard {
                    self.message_buf.clear();
                    self.utf8_tail_len = 0;
                    self.release_message();
                    return Ok(None);
                }

                let data = std::mem::take(&mut self.message_buf).freeze();
                self.release_message();

                match opcode {
                    OpCode::Text => {
                        if self.utf8_tail_len != 0 {
                            return Err(self.fail_with(WebSocketError::InvalidUtf8, CloseCode::INVALID_PAYLOAD));
                        }
                        // The per-chunk validator already accepted every byte;
                        // the debug check catches an incremental-validator bug.
                        debug_assert!(utf8::validate(&data));
                        Ok(Some(Message::Text(Text::from_validated(data))))
                    }
                    OpCode::Binary => Ok(Some(Message::Binary(data))),
                    _ => unreachable!("message opcode is always text or binary"),
                }
            }
        }
    }

    fn fail_with(&mut self, error: WebSocketError, code: CloseCode) -> WebSocketError {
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

    pub(crate) fn start_close(&mut self, code: Option<CloseCode>, reason: &str) -> Result<(), WebSocketError> {
        if self.close_sent {
            return Ok(());
        }
        let payload = frame::encode_close(code, reason)?;
        if self.pending_control.len() >= self.config.max_pending_control_frames {
            self.pending_control.clear();
        }
        self.pending_control.push_back(ControlFrame {
            opcode: OpCode::Close,
            payload,
        });
        self.close_sent = true;
        self.state = State::Closing;
        Ok(())
    }

    pub(crate) fn queue_close_reply(&mut self, code: CloseCode) {
        // A peer-initiated close or a protocol error abandons queued data: no
        // DATA frame may follow the Close frame.
        self.pending_send = None;
        let _ = self.start_close(Some(code), "");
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
                encode_frame(&mut self.write_buf, self.role, control.opcode, &control.payload, true);
                continue;
            }

            if self.state != State::Open {
                // Never encode DATA after a Close frame.
                self.pending_send = None;
            }
            if let Some(pending) = self.pending_send.take() {
                let write_frame_size = self.config.write_frame_size.max(1);
                let end = (pending.offset + write_frame_size).min(pending.data.len());
                let chunk = pending.data.slice(pending.offset..end);
                let fin = end == pending.data.len();
                let opcode = if pending.first {
                    pending.opcode
                } else {
                    OpCode::Continuation
                };

                encode_frame(&mut self.write_buf, self.role, opcode, &chunk, fin);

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

    /// Starts the closing handshake and waits for the peer's close frame.
    pub(crate) async fn close(&mut self, code: Option<CloseCode>, reason: &str) -> Result<(), WebSocketError> {
        if self.state == State::Closed {
            return Ok(());
        }

        // Deliver a final message accepted by `feed`/`send` before the Close
        // frame: RFC 6455 forbids DATA afterwards.
        while self.pending_send.is_some() {
            if let Err(error) = std::future::poll_fn(|cx| self.poll_flush_inner(cx)).await {
                self.state = State::Closed;
                self.read_done = true;
                self.release_message();
                self.shutdown_io().await;
                return Err(error);
            }
        }

        self.start_close(code, reason)?;

        if let Err(error) = std::future::poll_fn(|cx| self.poll_flush_inner(cx)).await {
            self.state = State::Closed;
            self.read_done = true;
            self.release_message();
            self.shutdown_io().await;
            return Err(error);
        }

        let close_timeout = self.config.close_timeout;
        // Read until the peer's Close frame, a terminal error, or the timeout.
        let wait = async {
            loop {
                let next = std::future::poll_fn(|cx| self.poll_next(cx)).await;
                match next {
                    Some(Ok(_)) => continue,
                    Some(Err(
                        WebSocketError::Closed {
                            ..
                        }
                        | WebSocketError::AbnormalClosure
                        | WebSocketError::AlreadyClosed,
                    ))
                    | None => return Ok(()),
                    Some(Err(WebSocketError::Timeout {
                        ..
                    })) => return Ok(()),
                    Some(Err(error)) => return Err(error),
                }
            }
        };

        let result = match close_timeout {
            Some(timeout) => match tokio::time::timeout(timeout, wait).await {
                Ok(result) => result,
                Err(_) => Ok(()),
            },
            None => wait.await,
        };

        self.state = State::Closed;
        self.read_done = true;
        self.release_message();
        self.shutdown_io().await;
        result
    }

    /// Shuts down the transport, bounding the wait so a peer that stopped
    /// reading cannot hang `close`.
    pub(crate) async fn shutdown_io(&mut self) {
        let Some(mut io) = self.io.take() else {
            return;
        };
        let timeout = self
            .config
            .write_timeout
            .unwrap_or(Duration::from_secs(5))
            .min(Duration::from_secs(5));
        let _ = tokio::time::timeout(timeout, std::future::poll_fn(|cx| Pin::new(&mut io).poll_shutdown(cx))).await;
    }

    fn release_message(&mut self) {
        if let Some(budget) = &self.budget {
            budget.release(self.reserved);
        }
        self.reserved = 0;
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.release_message();
    }
}

impl Core {
    pub(crate) fn start_send(&mut self, message: Message) -> Result<(), WebSocketError> {
        if self.state != State::Open {
            return Err(WebSocketError::AlreadyClosed);
        }
        if self.pending_send.is_some() {
            return Err(WebSocketError::WriteBufferFull);
        }

        match message {
            Message::Text(text) => {
                self.pending_send = Some(PendingSend {
                    opcode: OpCode::Text,
                    data: text.into_bytes(),
                    offset: 0,
                    first: true,
                });
            }
            Message::Binary(data) => {
                self.pending_send = Some(PendingSend {
                    opcode: OpCode::Binary,
                    data,
                    offset: 0,
                    first: true,
                });
            }
            Message::Ping(payload) => self.queue_control(OpCode::Ping, payload)?,
            Message::Pong(payload) => self.queue_control(OpCode::Pong, payload)?,
        }
        Ok(())
    }

    pub(crate) fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), WebSocketError>> {
        if self.state == State::Closed {
            return Poll::Ready(Ok(()));
        }
        if self.state == State::Open
            && let Err(error) = self.start_close(None, "")
        {
            return Poll::Ready(Err(error));
        }

        match self.poll_flush_inner(cx) {
            Poll::Ready(Ok(())) => {
                self.state = State::Closed;
                self.read_done = true;
                self.release_message();
                match self.io.as_mut() {
                    Some(io) => match Pin::new(io).poll_shutdown(cx) {
                        Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
                        Poll::Ready(Err(error)) => Poll::Ready(Err(WebSocketError::Io(error))),
                        Poll::Pending => Poll::Pending,
                    },
                    None => Poll::Ready(Ok(())),
                }
            }
            Poll::Ready(Err(error)) => {
                self.state = State::Closed;
                self.read_done = true;
                self.release_message();
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

fn encode_frame(buf: &mut BytesMut, role: Role, opcode: OpCode, payload: &[u8], fin: bool) {
    let mask = match role {
        Role::Client => {
            let mut mask = [0u8; 4];
            random::thread_rng().fill_bytes(&mut mask);
            Some(mask)
        }
        Role::Server => None,
    };
    frame::encode_header(buf, fin, opcode, payload.len(), mask);

    let start = buf.len();
    buf.put_slice(payload);
    if let Some(mask) = mask {
        frame::apply_mask(&mut buf[start..], mask, 0);
    }
}

fn close_code_for(error: &WebSocketError) -> CloseCode {
    match error {
        WebSocketError::MessageTooBig {
            ..
        }
        | WebSocketError::FrameTooBig {
            ..
        } => CloseCode::MESSAGE_TOO_BIG,
        WebSocketError::Overloaded => CloseCode::TRY_AGAIN_LATER,
        WebSocketError::InvalidUtf8 => CloseCode::INVALID_PAYLOAD,
        WebSocketError::Protocol(_) => CloseCode::PROTOCOL_ERROR,
        _ => CloseCode::INTERNAL_ERROR,
    }
}

/// Validates one chunk of an incrementally received text message.
///
/// `tail` holds up to three bytes of an incomplete code point from the previous
/// chunk. Only the missing bytes of that code point are consumed, never more,
/// so no byte of `chunk` is skipped.
fn validate_text_chunk(tail: &mut [u8; 4], tail_len: &mut usize, chunk: &[u8]) -> Result<(), WebSocketError> {
    let mut start = 0usize;
    if *tail_len > 0 {
        let pending = *tail_len;
        // `tail` only ever holds a prefix of a single code point, so the lead
        // byte determines exactly how many bytes complete it.
        let total = utf8_sequence_len(tail[0]).ok_or(WebSocketError::InvalidUtf8)?;
        if total <= pending {
            return Err(WebSocketError::InvalidUtf8);
        }
        let need = total - pending;
        let take = chunk.len().min(need);
        let take = take.min(need);
        if take < need {
            // The chunk ended before this code point was complete.
            let mut small = [0u8; 4];
            small[..pending].copy_from_slice(&tail[..pending]);
            small[pending..pending + take].copy_from_slice(&chunk[..take]);
            match utf8::from_utf8(&small[..pending + take]) {
                Ok(_) => return Err(WebSocketError::InvalidUtf8),
                Err(error) if error.error_len().is_some() => return Err(WebSocketError::InvalidUtf8),
                Err(_) => {
                    tail[..pending + take].copy_from_slice(&small[..pending + take]);
                    *tail_len = pending + take;
                    return Ok(());
                }
            }
        }

        let mut small = [0u8; 4];
        small[..pending].copy_from_slice(&tail[..pending]);
        small[pending..total].copy_from_slice(&chunk[..need]);
        utf8::from_utf8(&small[..total]).map_err(|_| WebSocketError::InvalidUtf8)?;
        *tail_len = 0;
        start = need;
    }
    match utf8::from_utf8(&chunk[start..]) {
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
            tail[..remainder.len()].copy_from_slice(remainder);
            *tail_len = remainder.len();
            Ok(())
        }
    }
}

/// Returns the encoded length of the code point that starts with `byte`.
fn utf8_sequence_len(byte: u8) -> Option<usize> {
    match byte {
        0x00..=0x7F => Some(1),
        0xC2..=0xDF => Some(2),
        0xE0..=0xEF => Some(3),
        0xF0..=0xF4 => Some(4),
        _ => None,
    }
}

/// Drives the state machine over a fixed byte slice for fuzzing.
///
/// Returns nothing; the only contract is that arbitrary input must not panic,
/// allocate without bound, or loop forever.
#[cfg(feature = "websocket")]
#[doc(hidden)]
pub(crate) fn fuzz(data: &[u8], server: bool) {
    struct MockIo {
        input: Vec<u8>,
        position: usize,
    }

    impl tokio::io::AsyncRead for MockIo {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.position >= self.input.len() {
                return std::task::Poll::Ready(Ok(()));
            }
            let take = (self.input.len() - self.position).min(buf.remaining());
            let position = self.position;
            buf.put_slice(&self.input[position..position + take]);
            self.position += take;
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl tokio::io::AsyncWrite for MockIo {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    let config = WebSocketConfig {
        max_message_size: 64 * 1024,
        max_frame_size: 64 * 1024,
        max_fragments: 32,
        write_frame_size: 1024,
        max_pending_control_frames: 8,
        read_timeout: None,
        write_timeout: None,
        close_timeout: None,
        auto_pong: true,
    };
    let role = if server { Role::Server } else { Role::Client };
    let io = MockIo {
        input: data.to_vec(),
        position: 0,
    };
    let mut core = Core::new(Box::new(io), role, config, None, None, None);
    let waker = futures_util::task::noop_waker();
    let mut cx = std::task::Context::from_waker(&waker);
    for _ in 0..65_536 {
        match core.poll_next(&mut cx) {
            std::task::Poll::Ready(Some(_)) => continue,
            _ => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(bytes: &[u8], splits: &[usize]) -> Result<(), WebSocketError> {
        let mut tail = [0u8; 4];
        let mut tail_len = 0usize;
        let mut start = 0;
        for &split in splits {
            let end = split.min(bytes.len());
            validate_text_chunk(&mut tail, &mut tail_len, &bytes[start..end])?;
            start = end;
        }
        validate_text_chunk(&mut tail, &mut tail_len, &bytes[start..])?;
        if tail_len != 0 {
            return Err(WebSocketError::InvalidUtf8);
        }
        Ok(())
    }

    #[test]
    fn validates_every_split_of_mixed_text() {
        let text = "abc\u{00e9}\u{20ac}\u{1f600}xyz".as_bytes();
        for first in 0..=text.len() {
            for second in first..=text.len() {
                assert!(feed(text, &[first, second]).is_ok(), "split {first}/{second}");
            }
        }
    }

    #[test]
    fn does_not_skip_bytes_after_an_incomplete_tail() {
        // First chunk ends with three bytes of a four-byte code point. The
        // second chunk completes it, then contains an invalid byte that the
        // old tail logic would have skipped.
        let first = [0xF0, 0x9F, 0x98];
        let second = [0x80, b'A', b'B', b'C', 0xE2, 0xFF, 0xAC];
        let mut tail = [0u8; 4];
        let mut tail_len = 0usize;
        validate_text_chunk(&mut tail, &mut tail_len, &first).unwrap();
        assert_eq!(tail_len, 3);
        assert!(matches!(
            validate_text_chunk(&mut tail, &mut tail_len, &second),
            Err(WebSocketError::InvalidUtf8)
        ));
    }

    #[test]
    fn accepts_the_valid_variant_of_the_tail_boundary() {
        let first = [0xF0, 0x9F, 0x98];
        let second = [0x80, b'A', b'B', b'C', 0xE2, 0x82, 0xAC];
        let mut tail = [0u8; 4];
        let mut tail_len = 0usize;
        validate_text_chunk(&mut tail, &mut tail_len, &first).unwrap();
        validate_text_chunk(&mut tail, &mut tail_len, &second).unwrap();
        assert_eq!(tail_len, 0);
    }

    #[test]
    fn rejects_overlong_and_surrogate_encodings() {
        // Overlong '/', overlong NUL, UTF-16 surrogate, > U+10FFFF.
        for sequence in [
            vec![0xC0, 0xAF],
            vec![0xE0, 0x80, 0x80],
            vec![0xED, 0xA0, 0x80],
            vec![0xF4, 0x90, 0x80, 0x80],
        ] {
            let mut tail = [0u8; 4];
            let mut tail_len = 0;
            assert!(matches!(
                validate_text_chunk(&mut tail, &mut tail_len, &sequence),
                Err(WebSocketError::InvalidUtf8)
            ));
        }
    }

    #[test]
    fn budget_is_bounded_and_released() {
        let budget = MessageBudget::new(10);
        assert!(budget.try_reserve(4));
        assert!(budget.try_reserve(6));
        assert!(!budget.try_reserve(1));
        budget.release(10);
        assert!(budget.try_reserve(10));
    }

    #[test]
    fn budget_rejects_overflowing_reservations() {
        let budget = MessageBudget::new(10);
        assert!(!budget.try_reserve(usize::MAX));
        assert!(budget.try_reserve(9));
        assert!(!budget.try_reserve(2));
    }
}
