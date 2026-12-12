//! HTTP/3 frame and varint codec.
//!
//! Non-DATA frames are bounded and fully buffered before decoding. DATA frame
//! payloads are never buffered here: the caller streams them from the QUIC
//! receive stream.

use bytes::{Bytes, BytesMut};
use quic::RecvStream;

/// HTTP/3 frame types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameType {
    /// DATA.
    Data,
    /// HEADERS.
    Headers,
    /// CANCEL_PUSH.
    CancelPush,
    /// SETTINGS.
    Settings,
    /// PUSH_PROMISE.
    PushPromise,
    /// GOAWAY.
    GoAway,
    /// MAX_PUSH_ID.
    MaxPushId,
    /// A frame type reserved by HTTP/2 (0x02, 0x06, 0x08, 0x09).
    Reserved(u64),
    /// An unknown frame type.
    Unknown(u64),
}

impl FrameType {
    /// Converts a wire frame type.
    pub fn from_u64(value: u64) -> Self {
        match value {
            0x00 => FrameType::Data,
            0x01 => FrameType::Headers,
            0x03 => FrameType::CancelPush,
            0x04 => FrameType::Settings,
            0x05 => FrameType::PushPromise,
            0x07 => FrameType::GoAway,
            0x0D => FrameType::MaxPushId,
            0x02 | 0x06 | 0x08 | 0x09 => FrameType::Reserved(value),
            other => FrameType::Unknown(other),
        }
    }

    /// Returns the wire frame type.
    pub fn as_u64(self) -> u64 {
        match self {
            FrameType::Data => 0x00,
            FrameType::Headers => 0x01,
            FrameType::CancelPush => 0x03,
            FrameType::Settings => 0x04,
            FrameType::PushPromise => 0x05,
            FrameType::GoAway => 0x07,
            FrameType::MaxPushId => 0x0D,
            FrameType::Reserved(value) | FrameType::Unknown(value) => value,
        }
    }
}

/// A decoded HTTP/3 frame.
#[derive(Debug)]
pub enum Frame {
    /// A DATA frame; the caller must read `len` bytes.
    Data {
        /// Payload length.
        len: u64,
    },
    /// A HEADERS frame with its QPACK block.
    Headers(Bytes),
    /// A SETTINGS frame.
    Settings(Vec<(u64, u64)>),
    /// A GOAWAY frame.
    GoAway(u64),
    /// A CANCEL_PUSH frame.
    CancelPush(u64),
    /// A PUSH_PROMISE frame.
    PushPromise {
        /// The push ID.
        push_id: u64,
        /// The QPACK block.
        headers: Bytes,
    },
    /// A MAX_PUSH_ID frame.
    MaxPushId(u64),
    /// An unknown frame with its payload.
    Unknown {
        /// The frame type.
        frame_type: u64,
        /// The payload.
        payload: Bytes,
    },
}

/// Errors produced by the HTTP/3 frame codec.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// The stream ended in the middle of a frame.
    #[error("truncated HTTP/3 frame")]
    Truncated,
    /// A varint is malformed.
    #[error("invalid HTTP/3 varint")]
    BadVarint,
    /// The peer reset the stream with an application error code.
    #[error("HTTP/3 stream reset with code {0}")]
    Reset(u64),
    /// A frame exceeds the configured maximum.
    #[error("HTTP/3 frame of {length} bytes exceeds the maximum of {max}")]
    FrameTooLarge {
        /// Observed length.
        length: u64,
        /// Configured maximum.
        max: usize,
    },
    /// A frame payload is malformed.
    #[error("malformed HTTP/3 frame: {0}")]
    BadFrame(&'static str),
    /// A frame type reserved by HTTP/2 was received.
    #[error("HTTP/2-reserved frame type {0:#x} on an HTTP/3 stream")]
    Reserved(u64),
}

fn map_read_error(error: quic::ReadError) -> FrameError {
    match error {
        quic::ReadError::Reset(code) => FrameError::Reset(code),
        _ => FrameError::Truncated,
    }
}

fn map_read_exact_error(error: quic::ReadExactError) -> FrameError {
    match error {
        quic::ReadExactError::ReadError(error) => map_read_error(error),
        quic::ReadExactError::FinishedEarly(_) => FrameError::Truncated,
    }
}

/// Reads a QUIC/HTTP3 variable-length integer.
///
/// Returns `Ok(None)` on a clean end of stream before the first byte.
pub async fn read_varint(recv: &mut RecvStream) -> Result<Option<u64>, FrameError> {
    let mut first = [0u8; 1];
    match recv.read(&mut first).await.map_err(map_read_error)? {
        None => return Ok(None),
        Some(0) => return Ok(None),
        Some(_) => {}
    }
    let length = 1usize << (first[0] >> 6);
    let mut value = (first[0] & 0x3F) as u64;
    if length > 1 {
        let mut rest = [0u8; 7];
        recv.read_exact(&mut rest[..length - 1])
            .await
            .map_err(map_read_exact_error)?;
        for byte in &rest[..length - 1] {
            value = (value << 8) | *byte as u64;
        }
    }
    if value > (1u64 << 62) - 1 {
        return Err(FrameError::BadVarint);
    }
    Ok(Some(value))
}

/// Reads the next frame header.
///
/// Returns `(type, payload length)`; DATA payloads are left on the stream.
pub async fn read_frame_header(
    recv: &mut RecvStream,
    max_frame_len: usize,
) -> Result<Option<(FrameType, u64)>, FrameError> {
    let Some(frame_type) = read_varint(recv).await? else {
        return Ok(None);
    };
    let Some(length) = read_varint(recv).await? else {
        return Err(FrameError::Truncated);
    };
    let frame_type = FrameType::from_u64(frame_type);
    if frame_type != FrameType::Data && length > max_frame_len as u64 {
        return Err(FrameError::FrameTooLarge {
            length,
            max: max_frame_len,
        });
    }
    Ok(Some((frame_type, length)))
}

/// Reads a non-DATA frame payload.
///
/// The buffer grows only as bytes actually arrive; a peer cannot force a large
/// allocation by declaring a large frame and then stalling.
pub async fn read_payload(recv: &mut RecvStream, length: u64, max_frame_len: usize) -> Result<Bytes, FrameError> {
    let length = usize::try_from(length).map_err(|_| FrameError::FrameTooLarge {
        length,
        max: max_frame_len,
    })?;
    if length > max_frame_len {
        return Err(FrameError::FrameTooLarge {
            length: length as u64,
            max: max_frame_len,
        });
    }
    let mut out: Option<BytesMut> = None;
    let mut remaining = length;
    while remaining > 0 {
        let take = remaining.min(16 * 1024);
        let chunk = match recv.read_chunk(take, true).await {
            Ok(Some(chunk)) if !chunk.bytes.is_empty() => chunk.bytes,
            Ok(_) => return Err(FrameError::Truncated),
            Err(error) => return Err(map_read_error(error)),
        };
        remaining -= chunk.len();
        if out.is_none() && remaining == 0 {
            // The common case: the whole frame arrived in one QUIC chunk.
            return Ok(chunk);
        }
        match &mut out {
            Some(buffer) => buffer.extend_from_slice(&chunk),
            None => {
                let mut buffer = BytesMut::with_capacity(chunk.len());
                buffer.extend_from_slice(&chunk);
                out = Some(buffer);
            }
        }
    }
    Ok(out.map(BytesMut::freeze).unwrap_or_default())
}

/// Discards exactly `length` bytes without allocating a payload buffer.
pub(crate) async fn skip_payload(recv: &mut RecvStream, length: u64) -> Result<(), FrameError> {
    let mut remaining = length;
    while remaining > 0 {
        let limit = usize::try_from(remaining.min(16 * 1024)).unwrap_or(16 * 1024);
        match recv.read_chunk(limit, true).await {
            Ok(Some(chunk)) if !chunk.bytes.is_empty() => {
                remaining = remaining.saturating_sub(chunk.bytes.len() as u64);
            }
            Ok(_) => return Err(FrameError::Truncated),
            Err(error) => return Err(map_read_error(error)),
        }
    }
    Ok(())
}

/// Parses a non-DATA frame payload.
pub fn parse_frame(frame_type: FrameType, payload: Bytes) -> Result<Frame, FrameError> {
    match frame_type {
        FrameType::Headers => Ok(Frame::Headers(payload)),
        FrameType::Settings => {
            // SETTINGS is small. Reject an unreasonable number of pairs before
            // building a Vec/HashSet proportional to attacker-controlled input.
            const MAX_SETTINGS: usize = 64;
            let mut settings = Vec::with_capacity(8);
            let mut pos = 0usize;
            while pos < payload.len() {
                if settings.len() >= MAX_SETTINGS {
                    return Err(FrameError::BadFrame("too many settings"));
                }
                let (id, id_len) = decode_varint(&payload[pos..])?;
                pos += id_len;
                let (value, value_len) = decode_varint(&payload[pos..])?;
                pos += value_len;
                settings.push((id, value));
            }
            Ok(Frame::Settings(settings))
        }
        FrameType::GoAway => {
            let (id, consumed) = decode_varint(&payload)?;
            if consumed != payload.len() {
                return Err(FrameError::BadFrame("GOAWAY length does not match its fields"));
            }
            Ok(Frame::GoAway(id))
        }
        FrameType::CancelPush => {
            let (id, consumed) = decode_varint(&payload)?;
            if consumed != payload.len() {
                return Err(FrameError::BadFrame("CANCEL_PUSH length does not match its fields"));
            }
            Ok(Frame::CancelPush(id))
        }
        FrameType::MaxPushId => {
            let (id, consumed) = decode_varint(&payload)?;
            if consumed != payload.len() {
                return Err(FrameError::BadFrame("MAX_PUSH_ID length does not match its fields"));
            }
            Ok(Frame::MaxPushId(id))
        }
        FrameType::PushPromise => {
            let (push_id, consumed) = decode_varint(&payload)?;
            Ok(Frame::PushPromise {
                push_id,
                headers: payload.slice(consumed..),
            })
        }
        FrameType::Data => Err(FrameError::BadFrame("DATA payload must be streamed")),
        FrameType::Reserved(frame_type) => Err(FrameError::Reserved(frame_type)),
        FrameType::Unknown(frame_type) => Ok(Frame::Unknown {
            frame_type,
            payload,
        }),
    }
}

/// Decodes a varint from a byte slice.
pub fn decode_varint(data: &[u8]) -> Result<(u64, usize), FrameError> {
    let first = *data.first().ok_or(FrameError::Truncated)?;
    let length = 1usize << (first >> 6);
    if data.len() < length {
        return Err(FrameError::Truncated);
    }
    let mut value = (first & 0x3F) as u64;
    for byte in &data[1..length] {
        value = (value << 8) | *byte as u64;
    }
    if value > (1u64 << 62) - 1 {
        return Err(FrameError::BadVarint);
    }
    Ok((value, length))
}

/// Appends a varint to `out`.
pub fn encode_varint(mut value: u64, out: &mut BytesMut) {
    let length = if value < 64 {
        1
    } else if value < 16_384 {
        2
    } else if value < 1_073_741_824 {
        4
    } else {
        8
    };
    let prefix = match length {
        1 => 0u8,
        2 => 0b01 << 6,
        4 => 0b10 << 6,
        _ => 0b11 << 6,
    };
    let mut bytes = [0u8; 8];
    for index in (0..length).rev() {
        bytes[index] = (value & 0xFF) as u8;
        value >>= 8;
    }
    bytes[0] |= prefix;
    out.extend_from_slice(&bytes[..length]);
}

/// Appends a complete non-DATA frame.
pub fn encode_frame(frame_type: FrameType, payload: &[u8], out: &mut BytesMut) {
    encode_varint(frame_type.as_u64(), out);
    encode_varint(payload.len() as u64, out);
    out.extend_from_slice(payload);
}

/// Appends a DATA frame header; the caller writes the payload.
pub fn encode_data_header(length: u64, out: &mut BytesMut) {
    encode_varint(FrameType::Data.as_u64(), out);
    encode_varint(length, out);
}

#[cfg(test)]
mod tests {
    use bytes::BufMut;

    use super::*;

    #[test]
    fn varint_roundtrip() {
        for value in [0, 1, 63, 64, 16_383, 16_384, 1_073_741_823, (1u64 << 62) - 1] {
            let mut out = BytesMut::new();
            encode_varint(value, &mut out);
            let (decoded, consumed) = decode_varint(&out).unwrap();
            assert_eq!(decoded, value);
            assert_eq!(consumed, out.len());
        }
    }

    #[test]
    fn settings_roundtrip() {
        let mut payload = BytesMut::new();
        encode_varint(0x06, &mut payload);
        encode_varint(65_536, &mut payload);
        encode_varint(0x01, &mut payload);
        encode_varint(0, &mut payload);
        match parse_frame(FrameType::Settings, payload.freeze()).unwrap() {
            Frame::Settings(settings) => {
                assert_eq!(settings, vec![(0x06, 65_536), (0x01, 0)]);
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    #[test]
    fn rejects_huge_frame() {
        let mut payload = BytesMut::new();
        for id in 0..65 {
            encode_varint(id as u64, &mut payload);
            encode_varint(1, &mut payload);
        }
        let mut out = BytesMut::new();
        encode_varint(FrameType::Settings.as_u64(), &mut out);
        encode_varint(payload.len() as u64, &mut out);
        out.extend_from_slice(&payload);
        let (ty, ty_len) = decode_varint(&out).unwrap();
        assert_eq!(FrameType::from_u64(ty), FrameType::Settings);
        let (len, len_len) = decode_varint(&out[ty_len..]).unwrap();
        let start = ty_len + len_len;
        let payload = &out[start..start + len as usize];
        assert!(parse_frame(FrameType::Settings, Bytes::copy_from_slice(payload)).is_err());
    }

    #[test]
    fn exact_payload_lengths_are_enforced() {
        // GOAWAY with a valid ID followed by trailing bytes.
        let mut goaway = BytesMut::new();
        encode_varint(0, &mut goaway);
        goaway.put_u8(0xFF);
        assert!(parse_frame(FrameType::GoAway, goaway.freeze()).is_err());

        let mut cancel = BytesMut::new();
        encode_varint(1, &mut cancel);
        cancel.put_u8(0);
        assert!(parse_frame(FrameType::CancelPush, cancel.freeze()).is_err());

        let mut max_push = BytesMut::new();
        encode_varint(1, &mut max_push);
        max_push.put_u8(0);
        assert!(parse_frame(FrameType::MaxPushId, max_push.freeze()).is_err());
    }
}

#[cfg(test)]
mod allocation_tests {
    use alloc_counter::measure;

    use super::*;

    #[test]
    fn varint_decode_is_allocation_free() {
        let mut out = bytes::BytesMut::new();
        encode_varint(16_384, &mut out);
        let (value, counters) = measure(|| decode_varint(&out));
        assert_eq!(value.unwrap().0, 16_384);
        assert_eq!(counters.calls, 0);
    }
    #[test]
    fn random_inputs_do_not_panic() {
        let mut state = 0x0fed_cba9_8765_4321u64;
        for _ in 0..10_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (state as usize) & 0xff;
            let mut input = vec![0u8; len];
            for byte in &mut input {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (state >> 32) as u8;
            }
            let _ = decode_varint(&input);
            let payload = Bytes::copy_from_slice(&input);
            for frame_type in [
                FrameType::Data,
                FrameType::Headers,
                FrameType::CancelPush,
                FrameType::Settings,
                FrameType::PushPromise,
                FrameType::GoAway,
                FrameType::MaxPushId,
                FrameType::Unknown(0x21),
            ] {
                let _ = parse_frame(frame_type, payload.clone());
            }
        }
    }
}
