//! QUIC stream state (RFC 9000 §2–§4).

use alloc::collections::VecDeque;
use core::ops::Range;

use bytes::Bytes;
use small_collections::SmallVec;

use crate::protocol::{
    Side,
    assembler::{Assembler, AssemblerError, Chunk},
    error::ReadError,
    flow_control::{RecvControl, SendControl},
    varint::MAX,
};

/// Stream direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dir {
    /// Bidirectional.
    Bi,
    /// Unidirectional.
    Uni,
}

/// A QUIC stream ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId(u64);

impl StreamId {
    /// Creates a stream ID from a wire value.
    pub const fn from_u64(value: u64) -> Self {
        Self(value)
    }

    /// Returns the wire value.
    pub const fn into_inner(self) -> u64 {
        self.0
    }

    /// Returns the stream direction.
    pub const fn dir(self) -> Dir {
        if self.0 & 0x02 == 0 { Dir::Bi } else { Dir::Uni }
    }

    /// Returns the initiating side.
    pub const fn initiator(self) -> Side {
        if self.0 & 0x01 == 0 { Side::Client } else { Side::Server }
    }

    /// Returns the zero-based stream index within its type.
    pub const fn index(self) -> u64 {
        self.0 >> 2
    }

    /// Returns `true` if the stream is bidirectional.
    pub const fn is_bidi(self) -> bool {
        matches!(self.dir(), Dir::Bi)
    }

    /// Returns `true` if the stream is unidirectional.
    pub const fn is_uni(self) -> bool {
        matches!(self.dir(), Dir::Uni)
    }

    /// Constructs a locally initiated stream ID.
    pub const fn local(side: Side, dir: Dir, index: u64) -> Self {
        let initiator = match side {
            Side::Client => 0,
            Side::Server => 1,
        };
        let direction = match dir {
            Dir::Bi => 0,
            Dir::Uni => 1,
        };
        Self((index << 2) | (direction << 1) | initiator)
    }

    /// Returns the next stream ID of the same type.
    pub const fn next(self) -> Self {
        Self(self.0 + 4)
    }
}

impl From<StreamId> for u64 {
    fn from(value: StreamId) -> Self {
        value.0
    }
}

impl From<u64> for StreamId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl core::fmt::Display for StreamId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

/// A stream I/O failure at the transport layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamOpError {
    /// The stream does not exist (or has already been collected).
    UnknownStream,
    /// The stream's sending side is already finished or reset.
    Closed,
    /// The peer reset the stream.
    Reset(u64),
    /// The peer stopped the stream.
    Stopped(u64),
    /// The operation would exceed the stream's local send buffer.
    BufferFull,
}

/// Sending half of a stream.
#[derive(Debug)]
pub struct SendStreamState {
    chunks: VecDeque<Bytes>,
    base_offset: u64,
    next_offset: u64,
    acked_offset: u64,
    acked: SmallVec<Range<u64>, 8>,
    fin_offset: Option<u64>,
    fin_sent: bool,
    fin_acked: bool,
    reset: Option<u64>,
    reset_sent: bool,
    stopped: Option<u64>,
    retransmit_from: Option<u64>,
    flow: SendControl,
    max_buffered: usize,
    buffered: usize,
}

impl SendStreamState {
    fn new(limit: u64, max_buffered: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            base_offset: 0,
            next_offset: 0,
            acked_offset: 0,
            acked: SmallVec::new(),
            fin_offset: None,
            fin_sent: false,
            fin_acked: false,
            reset: None,
            reset_sent: false,
            stopped: None,
            retransmit_from: None,
            flow: SendControl::new(limit),
            max_buffered: max_buffered.max(1),
            buffered: 0,
        }
    }

    /// Returns the next offset that needs to be sent.
    pub fn next_offset(&self) -> u64 {
        self.next_offset
    }

    /// Returns whether there is data or a control frame to send.
    pub fn has_pending(&self) -> bool {
        if self.reset.is_some() {
            return !self.reset_sent;
        }
        self.fin_sent && !self.fin_acked
            || self.reset.is_some() && !self.reset_sent
            || self.retransmit_from.is_some()
            || self.next_offset < self.base_offset + self.buffered as u64
            || self.next_offset > self.acked_offset
            || (self.fin_offset.is_some() && !self.fin_sent)
    }

    /// Returns whether the application may write.
    pub fn writable(&self) -> bool {
        self.reset.is_none() && self.stopped.is_none() && self.fin_offset.is_none() && self.buffered < self.max_buffered
    }

    /// Queues data. Returns the number of bytes accepted.
    pub fn write(&mut self, data: Bytes, fin: bool) -> Result<usize, StreamOpError> {
        if self.reset.is_some() || self.stopped.is_some() {
            return Err(StreamOpError::Closed);
        }
        if self.fin_offset.is_some() {
            return Err(StreamOpError::Closed);
        }
        let available = self.max_buffered.saturating_sub(self.buffered);
        let take = data.len().min(available);
        if take == 0 && !data.is_empty() {
            return Ok(0);
        }
        if take > 0 {
            let data = if take == data.len() { data } else { data.slice(..take) };
            self.buffered += data.len();
            self.chunks.push_back(data);
        }
        if fin {
            self.fin_offset = Some(self.base_offset + self.buffered as u64);
        }
        Ok(take)
    }

    /// Finishes the stream after all queued data.
    pub fn finish(&mut self) -> Result<(), StreamOpError> {
        if self.reset.is_some() || self.stopped.is_some() {
            return Err(StreamOpError::Closed);
        }
        if self.fin_sent {
            return Err(StreamOpError::Closed);
        }
        self.fin_offset = Some(self.base_offset + self.buffered as u64);
        Ok(())
    }

    /// Resets the sending half.
    pub fn reset(&mut self, code: u64) -> Result<(), StreamOpError> {
        if self.reset.is_some() || self.fin_sent {
            return Err(StreamOpError::Closed);
        }
        self.reset = Some(code);
        self.chunks.clear();
        self.buffered = 0;
        Ok(())
    }

    /// Records a STOP_SENDING frame.
    ///
    /// RFC 9000 §3.5 requires the sender to answer with RESET_STREAM unless
    /// the stream already finished successfully.
    pub fn stop(&mut self, code: u64) {
        self.stopped = Some(code);
        if self.reset.is_none() && !self.fin_acked {
            self.reset = Some(code);
            self.reset_sent = false;
        }
        self.chunks.clear();
        self.buffered = 0;
    }

    /// Returns a pending RESET_STREAM frame.
    pub fn take_reset(&mut self) -> Option<(u64, u64)> {
        if self.reset_sent {
            return None;
        }
        let code = self.reset?;
        self.reset_sent = true;
        Some((code, self.final_size()))
    }

    /// Requeues a RESET_STREAM frame after its packet was declared lost.
    pub fn requeue_reset(&mut self) {
        if self.reset.is_some() {
            self.reset_sent = false;
        }
    }

    /// Returns a pending STOP_SENDING frame code.
    pub fn take_stop(&mut self) -> Option<u64> {
        self.stopped.take()
    }

    /// Produces the next STREAM frame payload, given a maximum data length and
    /// the current flow-control credit.
    ///
    /// The payload is returned as borrowed `Bytes` slices so the caller can
    /// append them directly without concatenating stream data first.
    pub fn poll_send(&mut self, max_len: usize) -> Option<(u64, SmallVec<Bytes, 2>, bool)> {
        if let Some(code) = self.reset {
            let _ = code;
            return None;
        }
        if let Some(offset) = self.retransmit_from {
            if offset < self.next_offset {
                // Retransmit from the loss point. The buffer retains data
                // until it is acknowledged, so this is a copy-free slice.
                return self.frame_at(offset.max(self.base_offset), max_len, true);
            }
            self.retransmit_from = None;
        }
        if self.next_offset < self.base_offset + self.buffered as u64 {
            return self.frame_at(self.next_offset, max_len, false);
        }
        if self.fin_offset.is_some() && !self.fin_sent && self.next_offset == self.fin_offset.unwrap() {
            self.fin_sent = true;
            return Some((self.next_offset, SmallVec::new(), true));
        }
        None
    }

    fn frame_at(&mut self, offset: u64, max_len: usize, retransmit: bool) -> Option<(u64, SmallVec<Bytes, 2>, bool)> {
        let offset = offset.max(self.base_offset);
        let credit = self.flow.available();
        let max = if retransmit {
            // Retransmission must never append new data beyond what was
            // already sent: the new tail must be charged to stream and
            // connection flow control separately.
            max_len.min(usize::try_from(self.next_offset.saturating_sub(offset)).unwrap_or(usize::MAX))
        } else {
            max_len.min(usize::try_from(credit).unwrap_or(usize::MAX))
        };
        if max == 0 {
            return None;
        }
        let remaining = max;
        let mut index = 0usize;
        let mut chunk_offset = self.base_offset;
        while chunk_offset < offset {
            let len = self.chunks.get(index)?.len() as u64;
            if chunk_offset + len > offset {
                break;
            }
            chunk_offset += len;
            index += 1;
        }
        let mut data: SmallVec<Bytes, 2> = SmallVec::new();
        let mut used = 0usize;
        while used < remaining {
            let Some(chunk) = self.chunks.get(index) else {
                break;
            };
            let skip = (offset + used as u64).saturating_sub(chunk_offset) as usize;
            if skip >= chunk.len() {
                chunk_offset += chunk.len() as u64;
                index += 1;
                continue;
            }
            let take = (chunk.len() - skip).min(remaining - used);
            data.push(chunk.slice(skip..skip + take));
            used += take;
            if skip + take < chunk.len() {
                break;
            }
            chunk_offset += chunk.len() as u64;
            index += 1;
        }
        if data.is_empty() {
            return None;
        }
        let total = data.iter().map(Bytes::len).sum::<usize>();
        let end = offset + total as u64;
        if !retransmit && end > self.flow.limit() {
            return None;
        }
        let fin = self.fin_offset.is_some_and(|fin| fin == end) && !self.fin_acked;
        if !retransmit {
            self.flow.on_sent(total as u64);
        }
        if end > self.next_offset {
            self.next_offset = end;
        }
        if retransmit {
            self.retransmit_from = if end >= self.next_offset { None } else { Some(end) };
        }
        if fin {
            self.fin_sent = true;
        }
        Some((offset, data, fin))
    }

    /// Records acknowledged bytes.
    pub fn on_ack(&mut self, offset: u64, len: u64, fin: bool) {
        if len > 0 {
            self.insert_acked(offset, offset.saturating_add(len));
        }
        if fin {
            self.fin_acked = true;
        }
        self.drop_acked();
    }

    fn insert_acked(&mut self, start: u64, end: u64) {
        let mut start = start;
        let mut end = end;
        let mut index = 0;
        while index < self.acked.len() {
            let range = &self.acked[index];
            if range.end < start {
                index += 1;
            } else if range.start > end {
                break;
            } else {
                start = start.min(range.start);
                end = end.max(range.end);
                self.acked.remove(index);
            }
        }
        self.acked.insert(index, start..end);
        // Keep the range list bounded. A malicious ACK pattern can only make
        // us retain data longer, never drop unacknowledged data.
        while self.acked.len() > 64 {
            self.acked.remove(0);
        }
    }

    fn is_acked(&self, offset: u64) -> bool {
        self.acked.iter().any(|range| range.contains(&offset))
    }

    fn contiguous_acked(&self) -> u64 {
        let mut end = self.base_offset;
        for range in &self.acked {
            if range.end <= end {
                continue;
            }
            if range.start > end {
                break;
            }
            end = range.end;
        }
        end
    }

    /// Marks data from `offset` as lost.
    pub fn on_lost(&mut self, offset: u64) {
        if offset < self.base_offset || self.is_acked(offset) {
            return;
        }
        self.retransmit_from = Some(match self.retransmit_from {
            Some(existing) => existing.min(offset),
            None => offset,
        });
    }

    /// Applies a MAX_STREAM_DATA increase.
    pub fn increase_limit(&mut self, limit: u64) {
        self.flow.increase(limit);
    }

    /// Returns whether the peer asked us to stop sending.
    pub fn is_stopped(&self) -> bool {
        self.stopped.is_some()
    }

    /// Returns whether the stream is fully closed locally.
    pub fn is_finished(&self) -> bool {
        // Once RESET_STREAM has been sent, a peer STOP_SENDING is satisfied;
        // otherwise the stream could never be reaped after a reset. For a
        // graceful FIN, all preceding data must be acknowledged too; a FIN
        // ACK alone can arrive while an earlier packet is still missing.
        self.reset_sent || (self.fin_acked && self.acked_offset >= self.next_offset)
    }

    /// Returns whether the stream can be collected (both directions closed).
    pub fn is_send_complete(&self) -> bool {
        self.is_finished()
    }

    /// Returns the final size.
    ///
    /// A reset must not report less than the highest offset already sent, or
    /// the peer would reject it with `FINAL_SIZE_ERROR`.
    pub fn final_size(&self) -> u64 {
        self.fin_offset.unwrap_or(self.next_offset)
    }

    fn drop_acked(&mut self) {
        loop {
            self.acked_offset = self.contiguous_acked();
            let Some(front) = self.chunks.front() else {
                break;
            };
            let end = self.base_offset + front.len() as u64;
            if end <= self.acked_offset {
                let front = self.chunks.pop_front().expect("front checked above");
                self.buffered = self.buffered.saturating_sub(front.len());
                self.base_offset = end;
            } else {
                break;
            }
        }
        while self.acked.first().is_some_and(|range| range.end <= self.base_offset) {
            self.acked.remove(0);
        }
        self.acked_offset = self.contiguous_acked();
    }
}

/// Receiving half of a stream.
#[derive(Debug)]
pub struct RecvStreamState {
    assembler: Assembler,
    flow: RecvControl,
    final_size: Option<u64>,
    fin_received: bool,
    reset: Option<u64>,
    stop_pending: Option<u64>,
    stop_sent: Option<u64>,
    stopped: bool,
    finished: bool,
}

impl RecvStreamState {
    fn new(limit: u64, window: u64, max_chunks: usize) -> Self {
        Self {
            assembler: Assembler::new(max_chunks, usize::try_from(window).unwrap_or(usize::MAX)),
            flow: RecvControl::new(limit, window),
            final_size: None,
            fin_received: false,
            reset: None,
            stop_pending: None,
            stop_sent: None,
            stopped: false,
            finished: false,
        }
    }

    /// Returns whether there is data available.
    pub fn readable(&self) -> bool {
        self.reset.is_some() || self.assembler.has_readable()
    }

    /// Returns whether the stream is finished.
    pub fn is_finished(&self) -> bool {
        self.finished || self.reset.is_some()
    }

    /// Processes a STREAM frame.
    pub fn on_stream(&mut self, offset: u64, data: Bytes, fin: bool) -> Result<(), StreamError> {
        let end = offset.checked_add(data.len() as u64).ok_or(StreamError::Frame)?;
        if end > MAX {
            return Err(StreamError::Frame);
        }
        if let Some(final_size) = self.final_size {
            if end > final_size || (fin && end != final_size) {
                return Err(StreamError::FinalSize);
            }
        } else if fin {
            self.final_size = Some(end);
        }
        if !self.flow.can_receive(end) {
            return Err(StreamError::FlowControl);
        }
        self.flow.on_received(end);
        self.assembler.insert(offset, data).map_err(|error| match error {
            AssemblerError::TooManyChunks | AssemblerError::BufferLimit => StreamError::FlowControl,
            AssemblerError::OffsetOverflow => StreamError::Frame,
        })?;
        if fin {
            self.fin_received = true;
        }
        Ok(())
    }

    /// Processes RESET_STREAM.
    pub fn on_reset(&mut self, code: u64, final_size: u64) -> Result<(), StreamError> {
        if let Some(expected) = self.final_size
            && expected != final_size
        {
            return Err(StreamError::FinalSize);
        }
        if final_size < self.assembler.end() {
            return Err(StreamError::FinalSize);
        }
        if final_size > self.flow.limit() {
            return Err(StreamError::FlowControl);
        }
        self.final_size = Some(final_size);
        self.reset = Some(code);
        self.assembler.clear();
        Ok(())
    }

    /// Processes STOP_SENDING.
    pub fn on_stop(&mut self, code: u64) {
        self.stop_pending = Some(code);
        self.stopped = true;
    }

    /// Takes a pending STOP_SENDING code to send.
    pub fn take_stop(&mut self) -> Option<u64> {
        self.stop_sent = self.stop_pending.take();
        self.stop_sent
    }

    /// Returns whether a STOP_SENDING frame is waiting to be sent.
    pub fn has_pending_stop(&self) -> bool {
        self.stop_pending.is_some()
    }

    /// Requeues a STOP_SENDING frame after its packet was declared lost.
    pub fn requeue_stop(&mut self) {
        if self.stop_pending.is_none() {
            self.stop_pending = self.stop_sent;
        }
    }

    /// Requests a STOP_SENDING frame.
    pub fn stop(&mut self, code: u64) {
        self.stop_pending = Some(code);
    }

    /// Reads up to `max` bytes.
    pub fn read(&mut self, max: usize) -> Result<Option<Chunk>, ReadError> {
        if let Some(code) = self.reset {
            return Err(ReadError::Reset(code));
        }
        let Some(chunk) = self.assembler.read(max) else {
            if self.fin_received
                && self
                    .final_size
                    .is_some_and(|final_size| self.assembler.read_offset() == final_size)
            {
                self.finished = true;
            }
            return Ok(None);
        };
        self.flow.on_consumed(chunk.bytes.len() as u64);
        if self.fin_received
            && self
                .final_size
                .is_some_and(|final_size| self.assembler.read_offset() == final_size)
        {
            self.finished = true;
        }
        Ok(Some(chunk))
    }

    /// Returns whether a flow-control update is pending.
    pub fn flow_update_pending(&self) -> bool {
        self.flow.update_pending()
    }

    /// Forces a flow-control update to be emitted.
    pub fn force_flow_update(&mut self) {
        self.flow.force_update();
    }

    /// Returns whether a flow-control update is pending.
    pub fn take_flow_update(&mut self) -> Option<u64> {
        self.flow.take_update()
    }

    /// Returns whether the peer reset this stream.
    pub fn is_reset(&self) -> bool {
        self.reset.is_some()
    }

    /// Returns whether the receive side is complete.
    pub fn is_recv_complete(&self) -> bool {
        self.reset.is_some()
            || self.finished
            || (self.fin_received
                && self
                    .final_size
                    .is_some_and(|final_size| self.assembler.read_offset() == final_size))
    }

    /// Returns the final size, if known.
    pub fn final_size(&self) -> Option<u64> {
        self.final_size
    }

    /// Returns the read offset.
    pub fn read_offset(&self) -> u64 {
        self.assembler.read_offset()
    }

    /// Returns the highest stream offset accepted by flow control.
    pub fn highest_received(&self) -> u64 {
        self.flow.received()
    }

    /// Clears buffered data.
    pub fn clear(&mut self) {
        self.assembler.clear();
    }
}

/// A transport-level stream error, mapped to a connection close or stream
/// reset by the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamError {
    /// Malformed frame or offset.
    Frame,
    /// Flow-control violation.
    FlowControl,
    /// Final-size violation.
    FinalSize,
    /// Stream-state violation.
    State,
}

/// A complete stream, with zero, one, or two directions.
#[derive(Debug)]
pub struct Stream {
    /// Stream ID.
    pub id: StreamId,
    /// Sending half, if the stream is bidirectional or locally initiated.
    pub send: Option<SendStreamState>,
    /// Receiving half, if the stream is bidirectional or peer initiated.
    pub recv: Option<RecvStreamState>,
    /// Whether the application has accepted this stream.
    pub accepted: bool,
    /// Whether peer stream credit has already been returned for this stream.
    pub credit_returned: bool,
}

impl Stream {
    /// Creates a locally initiated stream.
    pub fn local(
        id: StreamId,
        send_limit: u64,
        recv_limit: u64,
        recv_window: u64,
        max_chunks: usize,
        max_send_buffer: usize,
    ) -> Self {
        let send = Some(SendStreamState::new(send_limit, max_send_buffer));
        let recv = id
            .is_bidi()
            .then(|| RecvStreamState::new(recv_limit, recv_window, max_chunks));
        Self {
            id,
            send,
            recv,
            accepted: true,
            credit_returned: false,
        }
    }

    /// Creates a peer-initiated stream.
    pub fn remote(
        id: StreamId,
        send_limit: u64,
        recv_limit: u64,
        recv_window: u64,
        max_chunks: usize,
        max_send_buffer: usize,
    ) -> Self {
        let recv = Some(RecvStreamState::new(recv_limit, recv_window, max_chunks));
        let send = id.is_bidi().then(|| SendStreamState::new(send_limit, max_send_buffer));
        Self {
            id,
            send,
            recv,
            accepted: false,
            credit_returned: false,
        }
    }

    /// Returns whether the stream is fully closed.
    pub fn is_closed(&self) -> bool {
        let send_done = self.send.as_ref().is_none_or(|send| send.is_finished());
        let recv_done = self.recv.as_ref().is_none_or(|recv| recv.is_recv_complete());
        send_done && recv_done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_id_layout() {
        assert_eq!(StreamId::local(Side::Client, Dir::Bi, 0).into_inner(), 0);
        assert_eq!(StreamId::local(Side::Client, Dir::Uni, 0).into_inner(), 2);
        assert_eq!(StreamId::local(Side::Server, Dir::Bi, 0).into_inner(), 1);
        assert_eq!(StreamId::local(Side::Server, Dir::Uni, 0).into_inner(), 3);
        let id = StreamId::from_u64(10);
        assert_eq!(id.dir(), Dir::Uni);
        assert_eq!(id.initiator(), Side::Client);
        assert_eq!(id.index(), 2);
    }

    #[test]
    fn send_stream_round_trip() {
        let mut send = SendStreamState::new(100, 1024);
        assert_eq!(send.write(Bytes::from_static(b"hello"), false).unwrap(), 5);
        send.finish().unwrap();
        let (offset, data, fin) = send.poll_send(10).unwrap();
        assert_eq!(offset, 0);
        assert_eq!(data.len(), 1);
        assert_eq!(&data[0][..], b"hello");
        assert!(fin);
        send.on_ack(0, 5, true);
        assert!(send.is_finished());
    }

    #[test]
    fn send_returns_borrowed_slices() {
        let first = Bytes::from_static(b"hello");
        let second = Bytes::from_static(b"world");
        let first_ptr = first.as_ptr();
        let second_ptr = second.as_ptr();
        let mut send = SendStreamState::new(100, 1024);
        send.write(first, false).unwrap();
        send.write(second, false).unwrap();
        let (_, parts, _) = send.poll_send(10).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].as_ptr(), first_ptr);
        assert_eq!(parts[1].as_ptr(), second_ptr);
    }

    #[test]
    fn partial_retransmission_advances() {
        let mut send = SendStreamState::new(100, 1024);
        send.write(Bytes::from_static(b"abcdefghij"), false).unwrap();
        let (_, all, _) = send.poll_send(10).unwrap();
        assert_eq!(all.len(), 1);
        send.on_lost(0);
        let (offset, first, _) = send.poll_send(3).unwrap();
        assert_eq!(offset, 0);
        assert_eq!(&first[0][..], b"abc");
        let (offset, second, _) = send.poll_send(3).unwrap();
        assert_eq!(offset, 3);
        assert_eq!(&second[0][..], b"def");
    }

    #[test]
    fn out_of_order_ack_keeps_the_gap_retransmittable() {
        let mut send = SendStreamState::new(100, 1024);
        for value in *b"012" {
            send.write(Bytes::copy_from_slice(&[value]), false).unwrap();
        }
        for expected in [0u64, 1, 2] {
            let (offset, data, _) = send.poll_send(1).unwrap();
            assert_eq!(offset, expected);
            assert_eq!(data.len(), 1);
        }
        // Acknowledge the later bytes but not the first one.
        send.on_ack(1, 1, false);
        send.on_ack(2, 1, false);
        send.on_lost(0);
        let (offset, data, _) = send.poll_send(1).unwrap();
        assert_eq!(offset, 0);
        assert_eq!(&data[0][..], b"0");
    }

    #[test]
    fn reset_is_requeued_after_loss() {
        let mut send = SendStreamState::new(100, 1024);
        send.write(Bytes::from_static(b"hello"), false).unwrap();
        assert!(send.poll_send(10).is_some());
        send.reset(42).unwrap();
        assert_eq!(send.take_reset(), Some((42, 5)));
        assert_eq!(send.take_reset(), None);
        send.requeue_reset();
        assert_eq!(send.take_reset(), Some((42, 5)));
    }

    #[test]
    fn reset_does_not_keep_data_pending() {
        let mut send = SendStreamState::new(100, 1024);
        send.write(Bytes::from_static(b"hello"), false).unwrap();
        assert!(send.poll_send(10).is_some());
        send.reset(42).unwrap();
        assert!(send.take_reset().is_some());
        assert!(!send.has_pending());
    }

    #[test]
    fn stop_sending_is_requeued_after_loss() {
        let mut recv = RecvStreamState::new(100, 100, 8);
        recv.stop(7);
        assert!(recv.has_pending_stop());
        assert_eq!(recv.take_stop(), Some(7));
        assert!(!recv.has_pending_stop());
        recv.requeue_stop();
        assert_eq!(recv.take_stop(), Some(7));
    }

    #[test]
    fn retransmit_catches_up_with_new_data() {
        let mut send = SendStreamState::new(1024, 1024);
        send.write(Bytes::from_static(b"abcdefghij"), false).unwrap();
        let (first_offset, first, _) = send.poll_send(5).unwrap();
        assert_eq!(first_offset, 0);
        assert_eq!(first.len(), 1);
        assert_eq!(&first[0][..], b"abcde");
        send.on_lost(0);
        let (retry_offset, retry, _) = send.poll_send(5).unwrap();
        assert_eq!(retry_offset, 0);
        assert_eq!(retry.len(), 1);
        assert_eq!(&retry[0][..], b"abcde");
        let (next_offset, next, _) = send.poll_send(5).unwrap();
        assert_eq!(next_offset, 5);
        assert_eq!(next.len(), 1);
        assert_eq!(&next[0][..], b"fghij");
    }

    #[test]
    fn recv_stream_round_trip() {
        let mut recv = RecvStreamState::new(100, 100, 8);
        recv.on_stream(0, Bytes::from_static(b"hello"), true).unwrap();
        let chunk = recv.read(10).unwrap().unwrap();
        assert_eq!(&chunk.bytes[..], b"hello");
        assert!(recv.read(10).unwrap().is_none());
        assert!(recv.is_recv_complete());
    }

    #[test]
    fn stream_flow_control_violation_is_rejected() {
        let mut recv = RecvStreamState::new(10, 10, 8);
        assert_eq!(
            recv.on_stream(0, Bytes::from_static(b"12345678901"), false),
            Err(StreamError::FlowControl)
        );
    }

    #[test]
    fn final_size_change_is_rejected() {
        let mut recv = RecvStreamState::new(100, 100, 8);
        recv.on_stream(0, Bytes::from_static(b"hello"), true).unwrap();
        assert_eq!(recv.on_stream(5, Bytes::from_static(b"!"), true), Err(StreamError::FinalSize));
    }

    #[test]
    fn zero_length_fin_is_legal() {
        let mut recv = RecvStreamState::new(100, 100, 8);
        recv.on_stream(0, Bytes::new(), true).unwrap();
        assert!(recv.read(10).unwrap().is_none());
        assert!(recv.is_recv_complete());
    }
}
