//! QUIC frame parsing and encoding (RFC 9000 §19, RFC 9221).

use alloc::vec::Vec;
use core::ops::RangeInclusive;

use bytes::Bytes;
use small_collections::SmallVec;

use crate::protocol::{
    cid::ConnectionId,
    error::{TransportError, TransportErrorCode},
    varint::VarInt,
};

/// Minimum guaranteed frame size used for packet-space calculations.
pub const MIN_FRAME_SIZE: usize = 1;

/// The maximum number of ACK ranges retained in memory.
///
/// The wire format allows more; extra lower ranges are parsed and skipped.
pub const MAX_ACK_RANGES: usize = 32;

/// A decoded QUIC frame.
///
/// Payload-bearing frames hold [`Bytes`] slices of the decrypted packet, so
/// retaining stream, CRYPTO, or datagram data does not copy it.
#[derive(Debug, Clone)]
pub enum Frame {
    /// PADDING.
    Padding,
    /// PING.
    Ping,
    /// ACK or ACK_ECN.
    Ack(Ack),
    /// RESET_STREAM.
    ResetStream {
        /// Stream ID.
        stream_id: u64,
        /// Application error code.
        error_code: u64,
        /// Final size.
        final_size: u64,
    },
    /// STOP_SENDING.
    StopSending {
        /// Stream ID.
        stream_id: u64,
        /// Application error code.
        error_code: u64,
    },
    /// CRYPTO.
    Crypto {
        /// Offset in the CRYPTO stream.
        offset: u64,
        /// Handshake data.
        data: Bytes,
    },
    /// NEW_TOKEN.
    NewToken(Bytes),
    /// STREAM.
    Stream {
        /// Stream ID.
        stream_id: u64,
        /// Offset in the stream.
        offset: u64,
        /// Whether this frame carries the FIN bit.
        fin: bool,
        /// Data.
        data: Bytes,
    },
    /// MAX_DATA.
    MaxData(u64),
    /// MAX_STREAM_DATA.
    MaxStreamData {
        /// Stream ID.
        stream_id: u64,
        /// Maximum offset.
        maximum: u64,
    },
    /// MAX_STREAMS.
    MaxStreams {
        /// Whether the limit is for bidirectional streams.
        bidi: bool,
        /// Maximum number of streams.
        maximum: u64,
    },
    /// DATA_BLOCKED.
    DataBlocked(u64),
    /// STREAM_DATA_BLOCKED.
    StreamDataBlocked {
        /// Stream ID.
        stream_id: u64,
        /// Offset at which the sender is blocked.
        limit: u64,
    },
    /// STREAMS_BLOCKED.
    StreamsBlocked {
        /// Whether the limit is for bidirectional streams.
        bidi: bool,
        /// The limit at which the sender is blocked.
        limit: u64,
    },
    /// NEW_CONNECTION_ID.
    NewConnectionId {
        /// Sequence number.
        sequence: u64,
        /// Retire prior to.
        retire_prior_to: u64,
        /// Connection ID.
        connection_id: ConnectionId,
        /// Stateless reset token.
        reset_token: [u8; 16],
    },
    /// RETIRE_CONNECTION_ID.
    RetireConnectionId {
        /// Sequence number.
        sequence: u64,
    },
    /// PATH_CHALLENGE.
    PathChallenge([u8; 8]),
    /// PATH_RESPONSE.
    PathResponse([u8; 8]),
    /// CONNECTION_CLOSE (transport).
    ConnectionClose {
        /// Transport error code.
        error_code: u64,
        /// Frame type that caused the close, if any.
        frame_type: Option<u64>,
        /// Reason phrase.
        reason: Bytes,
    },
    /// CONNECTION_CLOSE (application).
    ApplicationClose {
        /// Application error code.
        error_code: u64,
        /// Reason phrase.
        reason: Bytes,
    },
    /// HANDSHAKE_DONE.
    HandshakeDone,
    /// DATAGRAM (RFC 9221).
    Datagram(Bytes),
    /// ACK_FREQUENCY (draft extension), parsed and ignored.
    AckFrequency,
    /// IMMEDIATE_ACK (draft extension), parsed and ignored.
    ImmediateAck,
}

impl Frame {
    /// Returns the wire frame type, if the frame maps to one type.
    pub fn frame_type(&self) -> Option<u64> {
        Some(match self {
            Self::Padding => 0x00,
            Self::Ping => 0x01,
            Self::Ack(_) => 0x02,
            Self::ResetStream {
                ..
            } => 0x04,
            Self::StopSending {
                ..
            } => 0x05,
            Self::Crypto {
                ..
            } => 0x06,
            Self::NewToken(_) => 0x07,
            Self::Stream {
                ..
            } => 0x08,
            Self::MaxData(_) => 0x10,
            Self::MaxStreamData {
                ..
            } => 0x11,
            Self::MaxStreams {
                bidi: true, ..
            } => 0x12,
            Self::MaxStreams {
                bidi: false, ..
            } => 0x13,
            Self::DataBlocked(_) => 0x14,
            Self::StreamDataBlocked {
                ..
            } => 0x15,
            Self::StreamsBlocked {
                bidi: true, ..
            } => 0x16,
            Self::StreamsBlocked {
                bidi: false, ..
            } => 0x17,
            Self::NewConnectionId {
                ..
            } => 0x18,
            Self::RetireConnectionId {
                ..
            } => 0x19,
            Self::PathChallenge(_) => 0x1a,
            Self::PathResponse(_) => 0x1b,
            Self::ConnectionClose {
                ..
            } => 0x1c,
            Self::ApplicationClose {
                ..
            } => 0x1d,
            Self::HandshakeDone => 0x1e,
            Self::Datagram(_) => 0x31,
            Self::ImmediateAck => 0x1f,
            Self::AckFrequency => 0xaf,
        })
    }

    /// Returns `true` if the frame elicits an acknowledgement.
    pub fn is_ack_eliciting(&self) -> bool {
        !matches!(
            self,
            Self::Padding | Self::Ack(_) | Self::ConnectionClose { .. } | Self::ApplicationClose { .. }
        )
    }
}

/// An ACK frame.
#[derive(Debug, Clone)]
pub struct Ack {
    /// Largest acknowledged packet number.
    pub largest: u64,
    /// Encoded ACK delay.
    pub delay: u64,
    /// Acknowledged ranges, from highest to lowest.
    pub ranges: SmallVec<RangeInclusive<u64>, 4>,
    /// ECN counts, if this was an ACK_ECN frame.
    pub ecn: Option<EcnCounts>,
}

impl Ack {
    /// Returns the ranges from lowest to highest.
    pub fn ranges_ascending(&self) -> impl Iterator<Item = RangeInclusive<u64>> + '_ {
        self.ranges.iter().rev().cloned()
    }
}

/// ECN counts carried by ACK_ECN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EcnCounts {
    /// ECT(0) count.
    pub ect0: u64,
    /// ECT(1) count.
    pub ect1: u64,
    /// CE count.
    pub ce: u64,
}

/// A lazy frame iterator over a decrypted packet payload.
pub struct FrameIter {
    bytes: Bytes,
    offset: usize,
    last_type: Option<u64>,
}

impl FrameIter {
    /// Creates an iterator.
    pub fn new(payload: Bytes) -> Result<Self, TransportError> {
        if payload.is_empty() {
            return Err(protocol("packet payload is empty"));
        }
        Ok(Self {
            bytes: payload,
            offset: 0,
            last_type: None,
        })
    }

    /// Returns the next frame, or `None` at the end of the payload.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, TransportError> {
        if self.offset >= self.bytes.len() {
            return Ok(None);
        }
        let remaining = &self.bytes[self.offset..];
        let (frame_type, type_len) = VarInt::decode(remaining).map_err(|_| protocol("truncated frame type"))?;
        let frame_type = frame_type.into_inner();
        self.last_type = Some(frame_type);

        let mut cursor = self.offset + type_len;
        let frame = match frame_type {
            0x00 => {
                // Consume the entire run of PADDING bytes in one step.
                while cursor < self.bytes.len() && self.bytes[cursor] == 0 {
                    cursor += 1;
                }
                Frame::Padding
            }
            0x01 => Frame::Ping,
            0x02 | 0x03 => {
                let (largest, n) = self.varint(cursor)?;
                cursor += n;
                let (delay, n) = self.varint(cursor)?;
                cursor += n;
                let (range_count, n) = self.varint(cursor)?;
                cursor += n;
                let (first_range, n) = self.varint(cursor)?;
                cursor += n;
                let range_count = usize::try_from(range_count).map_err(|_| protocol("ACK range count overflow"))?;
                let first_start = largest
                    .checked_sub(first_range)
                    .ok_or_else(|| frame_error(frame_type, "ACK first range underflow"))?;
                let mut ranges: SmallVec<RangeInclusive<u64>, 4> = SmallVec::new();
                ranges.push(first_start..=largest);
                let mut previous_start = first_start;
                // The RFC does not cap the number of ACK ranges. Accept any
                // count that fits in the packet, but retain only a bounded
                // number of the highest ranges; dropping lower ranges causes
                // at most spurious retransmissions, never a protocol error.
                for _ in 0..range_count {
                    let (gap, n) = self.varint(cursor)?;
                    cursor += n;
                    let (block, n) = self.varint(cursor)?;
                    cursor += n;
                    let next_largest = previous_start
                        .checked_sub(
                            gap.checked_add(2)
                                .ok_or_else(|| frame_error(frame_type, "ACK gap overflow"))?,
                        )
                        .ok_or_else(|| frame_error(frame_type, "ACK gap underflow"))?;
                    let start = next_largest
                        .checked_sub(block)
                        .ok_or_else(|| frame_error(frame_type, "ACK range underflow"))?;
                    if ranges.len() < MAX_ACK_RANGES {
                        ranges.push(start..=next_largest);
                    }
                    previous_start = start;
                }
                let ecn = if frame_type == 0x03 {
                    let (ect0, n) = self.varint(cursor)?;
                    cursor += n;
                    let (ect1, n) = self.varint(cursor)?;
                    cursor += n;
                    let (ce, n) = self.varint(cursor)?;
                    cursor += n;
                    Some(EcnCounts {
                        ect0,
                        ect1,
                        ce,
                    })
                } else {
                    None
                };
                Frame::Ack(Ack {
                    largest,
                    delay,
                    ranges,
                    ecn,
                })
            }
            0x04 => {
                let (stream_id, n) = self.varint(cursor)?;
                cursor += n;
                let (error_code, n) = self.varint(cursor)?;
                cursor += n;
                let (final_size, n) = self.varint(cursor)?;
                cursor += n;
                Frame::ResetStream {
                    stream_id,
                    error_code,
                    final_size,
                }
            }
            0x05 => {
                let (stream_id, n) = self.varint(cursor)?;
                cursor += n;
                let (error_code, n) = self.varint(cursor)?;
                cursor += n;
                Frame::StopSending {
                    stream_id,
                    error_code,
                }
            }
            0x06 => {
                let (offset, n) = self.varint(cursor)?;
                cursor += n;
                let (len, n) = self.varint(cursor)?;
                cursor += n;
                let data = self.take_bytes(cursor, len, frame_type)?;
                cursor += data.len();
                Frame::Crypto {
                    offset,
                    data,
                }
            }
            0x07 => {
                let (len, n) = self.varint(cursor)?;
                cursor += n;
                let token = self.take_bytes(cursor, len, frame_type)?;
                cursor += token.len();
                Frame::NewToken(token)
            }
            0x08..=0x0f => {
                let fin = frame_type & 0x01 != 0;
                let has_len = frame_type & 0x02 != 0;
                let has_offset = frame_type & 0x04 != 0;
                let (stream_id, n) = self.varint(cursor)?;
                cursor += n;
                let offset = if has_offset {
                    let (offset, n) = self.varint(cursor)?;
                    cursor += n;
                    offset
                } else {
                    0
                };
                let data = if has_len {
                    let (len, n) = self.varint(cursor)?;
                    cursor += n;
                    let data = self.take_bytes(cursor, len, frame_type)?;
                    cursor += data.len();
                    data
                } else {
                    let data = self.bytes.slice(cursor..);
                    cursor = self.bytes.len();
                    data
                };
                Frame::Stream {
                    stream_id,
                    offset,
                    fin,
                    data,
                }
            }
            0x10 => {
                let (value, n) = self.varint(cursor)?;
                cursor += n;
                Frame::MaxData(value)
            }
            0x11 => {
                let (stream_id, n) = self.varint(cursor)?;
                cursor += n;
                let (maximum, n) = self.varint(cursor)?;
                cursor += n;
                Frame::MaxStreamData {
                    stream_id,
                    maximum,
                }
            }
            0x12 | 0x13 => {
                let (maximum, n) = self.varint(cursor)?;
                cursor += n;
                Frame::MaxStreams {
                    bidi: frame_type == 0x12,
                    maximum,
                }
            }
            0x14 => {
                let (value, n) = self.varint(cursor)?;
                cursor += n;
                Frame::DataBlocked(value)
            }
            0x15 => {
                let (stream_id, n) = self.varint(cursor)?;
                cursor += n;
                let (limit, n) = self.varint(cursor)?;
                cursor += n;
                Frame::StreamDataBlocked {
                    stream_id,
                    limit,
                }
            }
            0x16 | 0x17 => {
                let (limit, n) = self.varint(cursor)?;
                cursor += n;
                Frame::StreamsBlocked {
                    bidi: frame_type == 0x16,
                    limit,
                }
            }
            0x18 => {
                let (sequence, n) = self.varint(cursor)?;
                cursor += n;
                let (retire_prior_to, n) = self.varint(cursor)?;
                cursor += n;
                if retire_prior_to > sequence {
                    return Err(frame_error(frame_type, "retire_prior_to exceeds sequence"));
                }
                let (len, n) = VarInt::decode(&self.bytes[cursor..])
                    .map_err(|_| frame_error(frame_type, "truncated connection ID length"))?;
                cursor += n;
                let len =
                    usize::try_from(len.into_inner()).map_err(|_| frame_error(frame_type, "CID length overflow"))?;
                if len == 0 || len > crate::protocol::cid::MAX_CID_LEN {
                    return Err(frame_error(frame_type, "invalid connection ID length"));
                }
                if self.bytes.len() < cursor + len + 16 {
                    return Err(frame_error(frame_type, "truncated NEW_CONNECTION_ID"));
                }
                let connection_id = ConnectionId::new(&self.bytes[cursor..cursor + len])
                    .ok_or_else(|| frame_error(frame_type, "invalid connection ID"))?;
                cursor += len;
                let mut reset_token = [0u8; 16];
                reset_token.copy_from_slice(&self.bytes[cursor..cursor + 16]);
                cursor += 16;
                Frame::NewConnectionId {
                    sequence,
                    retire_prior_to,
                    connection_id,
                    reset_token,
                }
            }
            0x19 => {
                let (sequence, n) = self.varint(cursor)?;
                cursor += n;
                Frame::RetireConnectionId {
                    sequence,
                }
            }
            0x1a => {
                if self.bytes.len() < cursor + 8 {
                    return Err(frame_error(frame_type, "truncated PATH_CHALLENGE"));
                }
                let mut data = [0u8; 8];
                data.copy_from_slice(&self.bytes[cursor..cursor + 8]);
                cursor += 8;
                Frame::PathChallenge(data)
            }
            0x1b => {
                if self.bytes.len() < cursor + 8 {
                    return Err(frame_error(frame_type, "truncated PATH_RESPONSE"));
                }
                let mut data = [0u8; 8];
                data.copy_from_slice(&self.bytes[cursor..cursor + 8]);
                cursor += 8;
                Frame::PathResponse(data)
            }
            0x1c => {
                let (error_code, n) = self.varint(cursor)?;
                cursor += n;
                let (cause, n) = self.varint(cursor)?;
                cursor += n;
                let (len, n) = self.varint(cursor)?;
                cursor += n;
                let reason = self.take_bytes(cursor, len, frame_type)?;
                cursor += reason.len();
                Frame::ConnectionClose {
                    error_code,
                    frame_type: (cause != 0).then_some(cause),
                    reason,
                }
            }
            0x1d => {
                let (error_code, n) = self.varint(cursor)?;
                cursor += n;
                let (len, n) = self.varint(cursor)?;
                cursor += n;
                let reason = self.take_bytes(cursor, len, frame_type)?;
                cursor += reason.len();
                Frame::ApplicationClose {
                    error_code,
                    reason,
                }
            }
            0x1e => Frame::HandshakeDone,
            0x1f => Frame::ImmediateAck,
            0x30 | 0x31 => {
                let data = if frame_type == 0x31 {
                    let (len, n) = self.varint(cursor)?;
                    cursor += n;
                    let data = self.take_bytes(cursor, len, frame_type)?;
                    cursor += data.len();
                    data
                } else {
                    let data = self.bytes.slice(cursor..);
                    cursor = self.bytes.len();
                    data
                };
                Frame::Datagram(data)
            }
            0xaf => {
                // ACK_FREQUENCY: sequence, ack-eliciting threshold,
                // request_max_ack_delay, reordering_threshold.
                for _ in 0..4 {
                    let (_, n) = self.varint(cursor)?;
                    cursor += n;
                }
                Frame::AckFrequency
            }
            _ => {
                return Err(frame_error(frame_type, "unknown frame type"));
            }
        };

        self.offset = cursor;
        Ok(Some(frame))
    }

    fn varint(&self, cursor: usize) -> Result<(u64, usize), TransportError> {
        let (value, len) = VarInt::decode(&self.bytes[cursor..])
            .map_err(|_| protocol("truncated varint in frame").with_frame(self.last_type.unwrap_or(0)))?;
        Ok((value.into_inner(), len))
    }

    fn take_bytes(&self, cursor: usize, len: u64, frame_type: u64) -> Result<Bytes, TransportError> {
        let len = usize::try_from(len).map_err(|_| frame_error(frame_type, "declared length overflow"))?;
        let end = cursor
            .checked_add(len)
            .ok_or_else(|| frame_error(frame_type, "declared length overflow"))?;
        if end > self.bytes.len() {
            return Err(frame_error(frame_type, "declared length exceeds payload"));
        }
        Ok(self.bytes.slice(cursor..end))
    }
}

impl core::iter::Iterator for FrameIter {
    type Item = Result<Frame, TransportError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_frame() {
            Ok(Some(frame)) => Some(Ok(frame)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }
}

fn protocol(reason: &'static str) -> TransportError {
    TransportError::new(TransportErrorCode::PROTOCOL_VIOLATION, reason)
}

fn frame_error(frame_type: u64, reason: &'static str) -> TransportError {
    TransportError::new(TransportErrorCode::FRAME_ENCODING_ERROR, reason).with_frame(frame_type)
}

/// Encodes a frame type and its payload length where applicable.
pub fn encode_frame_type(out: &mut Vec<u8>, frame_type: u64) {
    VarInt::from_u64_saturating(frame_type).encode(out);
}

/// Encodes a STREAM frame.
pub fn encode_stream(out: &mut Vec<u8>, stream_id: u64, offset: u64, data: &[u8], fin: bool) {
    let mut ty = 0x08u64 | 0x02; // length present
    if fin {
        ty |= 0x01;
    }
    if offset != 0 {
        ty |= 0x04;
    }
    VarInt::from_u64_saturating(ty).encode(out);
    VarInt::from_u64_saturating(stream_id).encode(out);
    if offset != 0 {
        VarInt::from_u64_saturating(offset).encode(out);
    }
    VarInt::from_u64_saturating(data.len() as u64).encode(out);
    out.extend_from_slice(data);
}

/// Encodes a STREAM frame from borrowed slices without concatenating them.
pub fn encode_stream_parts(out: &mut Vec<u8>, stream_id: u64, offset: u64, data: &[Bytes], fin: bool) {
    let len: usize = data.iter().map(Bytes::len).sum();
    let mut ty = 0x08u64 | 0x02;
    if fin {
        ty |= 0x01;
    }
    if offset != 0 {
        ty |= 0x04;
    }
    VarInt::from_u64_saturating(ty).encode(out);
    VarInt::from_u64_saturating(stream_id).encode(out);
    if offset != 0 {
        VarInt::from_u64_saturating(offset).encode(out);
    }
    VarInt::from_u64_saturating(len as u64).encode(out);
    for part in data {
        out.extend_from_slice(part);
    }
}

/// Encodes a CRYPTO frame.
pub fn encode_crypto(out: &mut Vec<u8>, offset: u64, data: &[u8]) {
    VarInt::from_u64_saturating(0x06).encode(out);
    VarInt::from_u64_saturating(offset).encode(out);
    VarInt::from_u64_saturating(data.len() as u64).encode(out);
    out.extend_from_slice(data);
}

/// Encodes a DATAGRAM frame.
pub fn encode_datagram(out: &mut Vec<u8>, data: &[u8]) {
    if data.is_empty() {
        VarInt::from_u64_saturating(0x30).encode(out);
    } else {
        VarInt::from_u64_saturating(0x31).encode(out);
        VarInt::from_u64_saturating(data.len() as u64).encode(out);
        out.extend_from_slice(data);
    }
}

/// Encodes a transport CONNECTION_CLOSE frame.
pub fn encode_connection_close(out: &mut Vec<u8>, error_code: u64, frame_type: Option<u64>, reason: &[u8]) {
    VarInt::from_u64_saturating(0x1c).encode(out);
    VarInt::from_u64_saturating(error_code).encode(out);
    VarInt::from_u64_saturating(frame_type.unwrap_or(0)).encode(out);
    VarInt::from_u64_saturating(reason.len() as u64).encode(out);
    out.extend_from_slice(reason);
}

/// Encodes an application CONNECTION_CLOSE frame.
pub fn encode_application_close(out: &mut Vec<u8>, error_code: u64, reason: &[u8]) {
    VarInt::from_u64_saturating(0x1d).encode(out);
    VarInt::from_u64_saturating(error_code).encode(out);
    VarInt::from_u64_saturating(reason.len() as u64).encode(out);
    out.extend_from_slice(reason);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_bytes(frame: &[u8]) -> Frame {
        let mut iter = FrameIter::new(Bytes::copy_from_slice(frame)).unwrap();
        iter.next_frame().unwrap().unwrap()
    }

    #[test]
    fn parses_ping_and_padding() {
        assert!(matches!(frame_bytes(&[0]), Frame::Padding));
        assert!(matches!(frame_bytes(&[1]), Frame::Ping));
        let mut iter = FrameIter::new(Bytes::from_static(&[0, 0, 0, 1])).unwrap();
        assert!(matches!(iter.next_frame().unwrap(), Some(Frame::Padding)));
        assert!(matches!(iter.next_frame().unwrap(), Some(Frame::Ping)));
        assert!(iter.next_frame().unwrap().is_none());
    }

    #[test]
    fn zero_length_stream_and_datagram_are_legal() {
        let mut stream = Vec::new();
        encode_stream(&mut stream, 0, 0, &[], false);
        assert!(matches!(frame_bytes(&stream), Frame::Stream { data, .. } if data.is_empty()));
        let mut datagram = Vec::new();
        encode_datagram(&mut datagram, &[]);
        assert!(matches!(frame_bytes(&datagram), Frame::Datagram(data) if data.is_empty()));
    }

    #[test]
    fn truncated_declared_length_is_rejected() {
        // STREAM with length 10 and only 1 byte of data.
        let bytes = [0x0a, 0x00, 0x0a, 0x01];
        let mut iter = FrameIter::new(Bytes::copy_from_slice(&bytes)).unwrap();
        assert!(iter.next_frame().is_err());
    }

    #[test]
    fn ack_ranges_are_validated() {
        // largest=10, delay=0, count=1, first=2, gap=100, len=0 -> underflow.
        let bytes = [0x02, 0x0a, 0x00, 0x01, 0x02, 0x40, 0x64, 0x00];
        let mut iter = FrameIter::new(Bytes::copy_from_slice(&bytes)).unwrap();
        assert!(iter.next_frame().is_err());
    }

    #[test]
    fn unknown_frame_types_are_rejected() {
        let mut iter = FrameIter::new(Bytes::from_static(&[0x21])).unwrap();
        assert!(iter.next_frame().is_err());
    }

    #[test]
    fn new_connection_id_validates_cid_length() {
        // sequence=0, retire=0, len=21, no data.
        let bytes = [0x18, 0x00, 0x00, 0x15];
        let mut iter = FrameIter::new(Bytes::copy_from_slice(&bytes)).unwrap();
        assert!(iter.next_frame().is_err());
    }
}
