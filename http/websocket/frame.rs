//! WebSocket frame encoding and decoding (RFC 6455 §5).

use bytes::{BufMut, Bytes, BytesMut};

use super::{CloseCode, CloseFrame, WebSocketError};

/// The maximum payload of a control frame.
pub(crate) const MAX_CONTROL_PAYLOAD: usize = 125;

/// A WebSocket frame opcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpCode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl OpCode {
    pub(crate) fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x0 => Some(OpCode::Continuation),
            0x1 => Some(OpCode::Text),
            0x2 => Some(OpCode::Binary),
            0x8 => Some(OpCode::Close),
            0x9 => Some(OpCode::Ping),
            0xA => Some(OpCode::Pong),
            _ => None,
        }
    }

    pub(crate) fn as_u8(self) -> u8 {
        self as u8
    }

    pub(crate) fn is_control(self) -> bool {
        matches!(self, OpCode::Close | OpCode::Ping | OpCode::Pong)
    }
}

/// A decoded frame header.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameHeader {
    pub(crate) fin: bool,
    pub(crate) opcode: OpCode,
    pub(crate) payload_len: usize,
    pub(crate) mask: Option<[u8; 4]>,
}

/// Parses a frame header from `buf`.
///
/// Returns `Ok(None)` when more bytes are needed. The returned `usize` is the
/// number of header bytes to consume.
pub(crate) fn parse_header(buf: &[u8], max_frame_size: usize) -> Result<Option<(FrameHeader, usize)>, WebSocketError> {
    if buf.len() < 2 {
        return Ok(None);
    }

    let b0 = buf[0];
    let b1 = buf[1];

    let fin = b0 & 0x80 != 0;
    if b0 & 0x70 != 0 {
        return Err(WebSocketError::Protocol("reserved bits set".into()));
    }

    let opcode = OpCode::from_u8(b0 & 0x0F)
        .ok_or_else(|| WebSocketError::Protocol(format!("unknown opcode {:#x}", b0 & 0x0F)))?;

    let masked = b1 & 0x80 != 0;
    let len7 = (b1 & 0x7F) as usize;

    if opcode.is_control() {
        if !fin {
            return Err(WebSocketError::Protocol("fragmented control frame".into()));
        }
        if len7 > MAX_CONTROL_PAYLOAD {
            return Err(WebSocketError::Protocol("control frame payload exceeds 125 bytes".into()));
        }
    }

    let (payload_len, mut offset) = match len7 {
        126 => {
            if buf.len() < 4 {
                return Ok(None);
            }
            let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            if len < 126 {
                return Err(WebSocketError::Protocol("non-minimal 16-bit frame length".into()));
            }
            (len, 4)
        }
        127 => {
            if buf.len() < 10 {
                return Ok(None);
            }
            let len = u64::from_be_bytes(buf[2..10].try_into().expect("10-byte slice"));
            if len & (1 << 63) != 0 {
                return Err(WebSocketError::Protocol("frame length has the reserved high bit set".into()));
            }
            if len <= u16::MAX as u64 {
                return Err(WebSocketError::Protocol("non-minimal 64-bit frame length".into()));
            }
            let len = usize::try_from(len).map_err(|_| WebSocketError::FrameTooBig {
                size: usize::MAX,
                max: max_frame_size,
            })?;
            (len, 10)
        }
        len => (len, 2),
    };

    // Control frames are capped at 125 bytes by the protocol, so the data-frame
    // limit must not reject them: a small `max_frame_size` is a data policy,
    // not a reason to fail a perfectly valid Ping.
    if !opcode.is_control() && payload_len > max_frame_size {
        return Err(WebSocketError::FrameTooBig {
            size: payload_len,
            max: max_frame_size,
        });
    }

    let mask = if masked {
        if buf.len() < offset + 4 {
            return Ok(None);
        }
        let mask = [buf[offset], buf[offset + 1], buf[offset + 2], buf[offset + 3]];
        offset += 4;
        Some(mask)
    } else {
        None
    };

    Ok(Some((
        FrameHeader {
            fin,
            opcode,
            payload_len,
            mask,
        },
        offset,
    )))
}

/// Encodes a frame header into `buf`.
pub(crate) fn encode_header(buf: &mut BytesMut, fin: bool, opcode: OpCode, payload_len: usize, mask: Option<[u8; 4]>) {
    let b0 = if fin { 0x80 } else { 0x00 } | opcode.as_u8();
    buf.put_u8(b0);

    let mask_bit = if mask.is_some() { 0x80 } else { 0x00 };
    if payload_len <= 125 {
        buf.put_u8(mask_bit | payload_len as u8);
    } else if payload_len <= u16::MAX as usize {
        buf.put_u8(mask_bit | 126);
        buf.put_u16(payload_len as u16);
    } else {
        buf.put_u8(mask_bit | 127);
        buf.put_u64(payload_len as u64);
    }

    if let Some(mask) = mask {
        buf.put_slice(&mask);
    }
}

/// Applies a masking key to `data`.
///
/// The common offset-zero path XORs eight bytes at a time; the fallback keeps
/// the function correct when a caller supplies a non-zero masking offset.
pub(crate) fn apply_mask(data: &mut [u8], key: [u8; 4], offset: usize) {
    if offset & 3 == 0 {
        let word = u64::from_ne_bytes([key[0], key[1], key[2], key[3], key[0], key[1], key[2], key[3]]);
        let (chunks, remainder) = data.as_chunks_mut::<8>();
        for chunk in chunks {
            let value = u64::from_ne_bytes(*chunk) ^ word;
            *chunk = value.to_ne_bytes();
        }
        for (index, byte) in remainder.iter_mut().enumerate() {
            *byte ^= key[index & 3];
        }
        return;
    }
    // Non-zero offset: mask the leading bytes until the position is aligned
    // to four, then use the same eight-byte XOR as the aligned path.
    let start = offset & 3;
    let head_len = (4 - start).min(data.len());
    let (head, rest) = data.split_at_mut(head_len);
    for (index, byte) in head.iter_mut().enumerate() {
        *byte ^= key[(start + index) & 3];
    }
    let word = u64::from_ne_bytes([key[0], key[1], key[2], key[3], key[0], key[1], key[2], key[3]]);
    let (chunks, remainder) = rest.as_chunks_mut::<8>();
    for chunk in chunks {
        let value = u64::from_ne_bytes(*chunk) ^ word;
        *chunk = value.to_ne_bytes();
    }
    for (index, byte) in remainder.iter_mut().enumerate() {
        *byte ^= key[index & 3];
    }
}

/// Encodes a close frame payload.
///
/// `reason` must be at most 123 bytes; callers that accept user text validate
/// it before reaching this function.
pub(crate) fn encode_close(code: Option<CloseCode>, reason: &str) -> Result<Bytes, WebSocketError> {
    let Some(code) = code else {
        return Ok(Bytes::new());
    };

    if !CloseCode::is_valid_send(code.as_u16()) {
        return Err(WebSocketError::Protocol("invalid close code".into()));
    }
    if reason.len() > MAX_CONTROL_PAYLOAD - 2 {
        return Err(WebSocketError::Protocol("close reason exceeds 123 bytes".into()));
    }

    let mut payload = Vec::with_capacity(2 + reason.len());
    payload.extend_from_slice(&code.as_u16().to_be_bytes());
    payload.extend_from_slice(reason.as_bytes());
    Ok(Bytes::from(payload))
}

/// Decodes a close frame payload.
pub(crate) fn decode_close(payload: &[u8]) -> Result<Option<CloseFrame>, WebSocketError> {
    match payload.len() {
        0 => Ok(None),
        1 => Err(WebSocketError::Protocol(
            "close frame payload must be empty or at least 2 bytes".into(),
        )),
        _ => {
            let code = u16::from_be_bytes([payload[0], payload[1]]);
            let code = CloseCode::from_received(code)
                .ok_or_else(|| WebSocketError::Protocol(format!("invalid close code {code}")))?;
            let reason = utf8::from_utf8(&payload[2..]).map_err(|_| WebSocketError::InvalidUtf8)?;
            Ok(Some(CloseFrame {
                code,
                reason: reason.to_owned(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_small_unmasked_frame() {
        let (header, consumed) = parse_header(&[0x81, 0x05, b'h', b'e', b'l', b'l', b'o'], 1024)
            .unwrap()
            .unwrap();
        assert!(header.fin);
        assert_eq!(header.opcode, OpCode::Text);
        assert_eq!(header.payload_len, 5);
        assert_eq!(consumed, 2);
        assert!(header.mask.is_none());
    }

    #[test]
    fn parses_extended_lengths() {
        let (header, consumed) = parse_header(&[0x82, 126, 0x01, 0x00], 1024).unwrap().unwrap();
        assert_eq!(header.payload_len, 256);
        assert_eq!(consumed, 4);

        let mut buf = vec![0x82, 127];
        buf.extend_from_slice(&65536u64.to_be_bytes());
        let (header, consumed) = parse_header(&buf, 1024 * 1024).unwrap().unwrap();
        assert_eq!(header.payload_len, 65536);
        assert_eq!(consumed, 10);
    }

    #[test]
    fn rejects_high_bit_length() {
        let mut buf = vec![0x82, 127];
        buf.extend_from_slice(&(1u64 << 63).to_be_bytes());
        assert!(matches!(parse_header(&buf, usize::MAX), Err(WebSocketError::Protocol(_))));
    }

    #[test]
    fn rejects_oversized_frame() {
        assert!(matches!(
            parse_header(&[0x82, 126, 0x01, 0x00], 16),
            Err(WebSocketError::FrameTooBig {
                size: 256,
                max: 16
            })
        ));
    }

    #[test]
    fn rejects_non_minimal_lengths() {
        assert!(matches!(
            parse_header(&[0x82, 126, 0x00, 0x05], 1024),
            Err(WebSocketError::Protocol(_))
        ));
        let mut buf = vec![0x82, 127];
        buf.extend_from_slice(&65535u64.to_be_bytes());
        assert!(matches!(parse_header(&buf, 1024 * 1024), Err(WebSocketError::Protocol(_))));
    }

    #[test]
    fn rejects_bad_control_frames() {
        assert!(matches!(parse_header(&[0x09, 0x00], 1024), Err(WebSocketError::Protocol(_))));
        assert!(matches!(
            parse_header(&[0x89, 0x7E, 0x00, 0x7E], 1024),
            Err(WebSocketError::Protocol(_))
        ));
    }

    #[test]
    fn round_trips_header() {
        let mut buf = BytesMut::new();
        encode_header(&mut buf, true, OpCode::Binary, 65536, Some([1, 2, 3, 4]));
        let (header, consumed) = parse_header(&buf, usize::MAX).unwrap().unwrap();
        assert!(header.fin);
        assert_eq!(header.opcode, OpCode::Binary);
        assert_eq!(header.payload_len, 65536);
        assert_eq!(header.mask, Some([1, 2, 3, 4]));
        assert_eq!(consumed, buf.len());
    }

    #[test]
    fn masks_with_offset() {
        let mut data = *b"hello";
        apply_mask(&mut data, [1, 2, 3, 4], 0);
        assert_eq!(&data, &[b'h' ^ 1, b'e' ^ 2, b'l' ^ 3, b'l' ^ 4, b'o' ^ 1]);
        apply_mask(&mut data, [1, 2, 3, 4], 0);
        assert_eq!(&data, b"hello");

        let mut data = *b"hello world";
        let mut expected = data;
        for (index, byte) in expected.iter_mut().enumerate() {
            *byte ^= [1u8, 2, 3, 4][(2 + index) & 3];
        }
        apply_mask(&mut data, [1, 2, 3, 4], 2);
        assert_eq!(data, expected);
    }

    #[test]
    fn masks_at_every_offset() {
        const KEY: [u8; 4] = [1, 2, 3, 4];
        for len in 0..=64 {
            for offset in 0..=7 {
                let original: Vec<u8> = (0..len).map(|index| (index * 37 + 11) as u8).collect();
                let mut data = original.clone();
                apply_mask(&mut data, KEY, offset);
                let mut expected = original.clone();
                for (index, byte) in expected.iter_mut().enumerate() {
                    *byte ^= KEY[(offset + index) & 3];
                }
                assert_eq!(data, expected, "len {len} offset {offset}");
                apply_mask(&mut data, KEY, offset);
                assert_eq!(data, original, "len {len} offset {offset} round trip");
            }
        }
    }

    #[test]
    fn close_payload_round_trip() {
        let frame = CloseFrame::new(CloseCode::NORMAL, "bye");
        let payload = encode_close(Some(frame.code), &frame.reason).unwrap();
        assert_eq!(decode_close(&payload).unwrap(), Some(frame));
    }

    #[test]
    fn empty_close_payload() {
        assert_eq!(decode_close(&[]).unwrap(), None);
        assert!(matches!(decode_close(&[0]), Err(WebSocketError::Protocol(_))));
    }

    #[test]
    fn rejects_invalid_close_codes() {
        assert!(matches!(decode_close(&1005u16.to_be_bytes()), Err(WebSocketError::Protocol(_))));
        assert!(matches!(decode_close(&1006u16.to_be_bytes()), Err(WebSocketError::Protocol(_))));
        assert!(matches!(decode_close(&2999u16.to_be_bytes()), Err(WebSocketError::Protocol(_))));
    }
}

#[cfg(test)]
mod allocation_tests {
    use alloc_counter::measure;

    use super::*;

    #[test]
    fn parse_header_is_allocation_free() {
        let buf = [0x82, 0x7E, 0x01, 0x00];
        let (_, counters) = measure(|| parse_header(&buf, 1024 * 1024));
        assert_eq!(counters.calls, 0);
    }

    #[test]
    fn masking_is_allocation_free() {
        let mut data = [0u8; 1024];
        let (_, counters) = measure(|| apply_mask(&mut data, [1, 2, 3, 4], 0));
        assert_eq!(counters.calls, 0);
        let (_, counters) = measure(|| apply_mask(&mut data, [1, 2, 3, 4], 3));
        assert_eq!(counters.calls, 0);
    }
}
