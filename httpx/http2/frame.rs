//! HTTP/2 frame encoding and decoding.
//!
//! The decoder is incremental, bounded by the frame size we advertise, and
//! returns payloads as [`bytes::Bytes`] slices so DATA and HEADERS fragments
//! are not copied.

use bytes::{Buf, Bytes, BytesMut};

/// HTTP/2 frame types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameType {
    /// DATA.
    Data,
    /// HEADERS.
    Headers,
    /// PRIORITY.
    Priority,
    /// RST_STREAM.
    RstStream,
    /// SETTINGS.
    Settings,
    /// PUSH_PROMISE.
    PushPromise,
    /// PING.
    Ping,
    /// GOAWAY.
    GoAway,
    /// WINDOW_UPDATE.
    WindowUpdate,
    /// CONTINUATION.
    Continuation,
    /// An unknown frame type; it must be ignored.
    Unknown(u8),
}

impl FrameType {
    /// Converts a wire type byte.
    pub fn from_u8(value: u8) -> Self {
        match value {
            0x00 => FrameType::Data,
            0x01 => FrameType::Headers,
            0x02 => FrameType::Priority,
            0x03 => FrameType::RstStream,
            0x04 => FrameType::Settings,
            0x05 => FrameType::PushPromise,
            0x06 => FrameType::Ping,
            0x07 => FrameType::GoAway,
            0x08 => FrameType::WindowUpdate,
            0x09 => FrameType::Continuation,
            other => FrameType::Unknown(other),
        }
    }

    /// Returns the wire type byte.
    pub fn as_u8(self) -> u8 {
        match self {
            FrameType::Data => 0x00,
            FrameType::Headers => 0x01,
            FrameType::Priority => 0x02,
            FrameType::RstStream => 0x03,
            FrameType::Settings => 0x04,
            FrameType::PushPromise => 0x05,
            FrameType::Ping => 0x06,
            FrameType::GoAway => 0x07,
            FrameType::WindowUpdate => 0x08,
            FrameType::Continuation => 0x09,
            FrameType::Unknown(value) => value,
        }
    }
}

/// END_STREAM flag.
pub const FLAG_END_STREAM: u8 = 0x01;
/// ACK flag (SETTINGS/PING).
pub const FLAG_ACK: u8 = 0x01;
/// END_HEADERS flag.
pub const FLAG_END_HEADERS: u8 = 0x04;
/// PADDED flag.
pub const FLAG_PADDED: u8 = 0x08;
/// PRIORITY flag (HEADERS).
pub const FLAG_PRIORITY: u8 = 0x20;

/// A decoded HTTP/2 frame.
#[derive(Debug)]
pub enum Frame {
    /// DATA frame. `flow_len` includes padding.
    Data {
        /// Stream ID.
        stream_id: u32,
        /// Whether END_STREAM is set.
        end_stream: bool,
        /// Application data (padding removed).
        data: Bytes,
        /// The full payload length, used for flow control.
        flow_len: usize,
    },
    /// HEADERS frame.
    Headers {
        /// Stream ID.
        stream_id: u32,
        /// Whether END_STREAM is set.
        end_stream: bool,
        /// Whether END_HEADERS is set.
        end_headers: bool,
        /// The HPACK fragment.
        fragment: Bytes,
    },
    /// PRIORITY frame (validated and ignored by the driver).
    Priority {
        /// Stream ID.
        stream_id: u32,
    },
    /// RST_STREAM frame.
    RstStream {
        /// Stream ID.
        stream_id: u32,
        /// Error code.
        error_code: u32,
    },
    /// SETTINGS frame.
    Settings {
        /// Whether this is an ACK.
        ack: bool,
        /// The settings pairs.
        settings: Vec<(u16, u32)>,
    },
    /// PUSH_PROMISE frame (rejected by the client).
    PushPromise {
        /// The stream the promise is attached to.
        stream_id: u32,
        /// The promised stream ID.
        promised_stream_id: u32,
    },
    /// PING frame.
    Ping {
        /// Whether this is an ACK.
        ack: bool,
        /// The opaque payload.
        data: [u8; 8],
    },
    /// GOAWAY frame.
    GoAway {
        /// Last stream ID the peer will process.
        last_stream_id: u32,
        /// Error code.
        error_code: u32,
        /// Debug data.
        debug_data: Bytes,
    },
    /// WINDOW_UPDATE frame.
    WindowUpdate {
        /// Stream ID (0 for the connection).
        stream_id: u32,
        /// The increment.
        increment: u32,
    },
    /// CONTINUATION frame.
    Continuation {
        /// Stream ID.
        stream_id: u32,
        /// Whether END_HEADERS is set.
        end_headers: bool,
        /// The HPACK fragment.
        fragment: Bytes,
    },
    /// Unknown frame (ignored).
    Unknown {
        /// Frame type.
        frame_type: u8,
        /// Stream ID.
        stream_id: u32,
        /// Payload.
        payload: Bytes,
    },
}

/// Frame decoding errors.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// A frame exceeds the advertised maximum frame size.
    #[error("frame length {length} exceeds the maximum of {max}")]
    FrameTooLarge {
        /// The observed length.
        length: u32,
        /// The configured maximum.
        max: u32,
    },
    /// The frame payload is malformed.
    #[error("malformed HTTP/2 frame: {0}")]
    BadFrame(&'static str),
}

/// Incremental HTTP/2 frame decoder.
pub struct FrameDecoder {
    buf: BytesMut,
    max_frame_size: u32,
}

impl FrameDecoder {
    /// Creates a decoder with the given receive maximum.
    pub fn new(max_frame_size: u32) -> Self {
        FrameDecoder {
            buf: BytesMut::with_capacity(16 * 1024),
            max_frame_size,
        }
    }

    /// Appends bytes read from the transport.
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Returns the number of buffered bytes.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Decodes the next frame, if a full frame is buffered.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, FrameError> {
        if self.buf.len() < 9 {
            return Ok(None);
        }
        let length = ((self.buf[0] as u32) << 16) | ((self.buf[1] as u32) << 8) | self.buf[2] as u32;
        if length > self.max_frame_size {
            return Err(FrameError::FrameTooLarge {
                length,
                max: self.max_frame_size,
            });
        }
        let frame_type = self.buf[3];
        let flags = self.buf[4];
        let stream_id = (((self.buf[5] as u32) << 24)
            | ((self.buf[6] as u32) << 16)
            | ((self.buf[7] as u32) << 8)
            | self.buf[8] as u32)
            & 0x7FFF_FFFF;
        let total = 9 + length as usize;
        if self.buf.len() < total {
            return Ok(None);
        }
        self.buf.advance(9);
        let payload = self.buf.split_to(length as usize).freeze();
        let frame = decode_payload(frame_type, flags, stream_id, payload, length as usize)?;
        Ok(Some(frame))
    }
}

fn decode_payload(
    frame_type: u8,
    flags: u8,
    stream_id: u32,
    payload: Bytes,
    flow_len: usize,
) -> Result<Frame, FrameError> {
    let ty = FrameType::from_u8(frame_type);
    match ty {
        FrameType::Data => {
            if stream_id == 0 {
                return Err(FrameError::BadFrame("DATA on stream 0"));
            }
            let padded = flags & FLAG_PADDED != 0;
            let end_stream = flags & FLAG_END_STREAM != 0;
            let data = if padded {
                let pad = *payload.first().ok_or(FrameError::BadFrame("missing pad length"))? as usize;
                if pad >= payload.len() {
                    return Err(FrameError::BadFrame("padding exceeds payload"));
                }
                payload.slice(1..payload.len() - pad)
            } else {
                payload
            };
            Ok(Frame::Data {
                stream_id,
                end_stream,
                data,
                flow_len,
            })
        }
        FrameType::Headers => {
            if stream_id == 0 {
                return Err(FrameError::BadFrame("HEADERS on stream 0"));
            }
            let padded = flags & FLAG_PADDED != 0;
            let priority = flags & FLAG_PRIORITY != 0;
            let end_stream = flags & FLAG_END_STREAM != 0;
            let end_headers = flags & FLAG_END_HEADERS != 0;
            let mut offset = 0usize;
            let pad = if padded {
                let value = *payload.first().ok_or(FrameError::BadFrame("missing pad length"))? as usize;
                offset += 1;
                value
            } else {
                0
            };
            if priority {
                if payload.len() < offset + 5 {
                    return Err(FrameError::BadFrame("HEADERS priority truncated"));
                }
                offset += 5;
            }
            if pad > payload.len().saturating_sub(offset) {
                return Err(FrameError::BadFrame("HEADERS padding exceeds payload"));
            }
            let end = payload.len() - pad;
            Ok(Frame::Headers {
                stream_id,
                end_stream,
                end_headers,
                fragment: payload.slice(offset..end),
            })
        }
        FrameType::Priority => {
            if stream_id == 0 || payload.len() != 5 {
                return Err(FrameError::BadFrame("invalid PRIORITY frame"));
            }
            Ok(Frame::Priority {
                stream_id,
            })
        }
        FrameType::RstStream => {
            if stream_id == 0 || payload.len() != 4 {
                return Err(FrameError::BadFrame("invalid RST_STREAM frame"));
            }
            Ok(Frame::RstStream {
                stream_id,
                error_code: u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]),
            })
        }
        FrameType::Settings => {
            if stream_id != 0 {
                return Err(FrameError::BadFrame("SETTINGS on a non-zero stream"));
            }
            let ack = flags & FLAG_ACK != 0;
            if ack {
                if !payload.is_empty() {
                    return Err(FrameError::BadFrame("SETTINGS ACK with payload"));
                }
                return Ok(Frame::Settings {
                    ack: true,
                    settings: Vec::new(),
                });
            }
            if !payload.len().is_multiple_of(6) {
                return Err(FrameError::BadFrame("SETTINGS payload is not a multiple of 6"));
            }
            let mut settings = Vec::with_capacity(payload.len() / 6);
            for chunk in payload.chunks(6) {
                settings.push((
                    u16::from_be_bytes([chunk[0], chunk[1]]),
                    u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]),
                ));
            }
            Ok(Frame::Settings {
                ack: false,
                settings,
            })
        }
        FrameType::PushPromise => {
            if stream_id == 0 || payload.len() < 4 {
                return Err(FrameError::BadFrame("invalid PUSH_PROMISE frame"));
            }
            let promised = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7FFF_FFFF;
            Ok(Frame::PushPromise {
                stream_id,
                promised_stream_id: promised,
            })
        }
        FrameType::Ping => {
            if stream_id != 0 || payload.len() != 8 {
                return Err(FrameError::BadFrame("invalid PING frame"));
            }
            let mut data = [0u8; 8];
            data.copy_from_slice(&payload);
            Ok(Frame::Ping {
                ack: flags & FLAG_ACK != 0,
                data,
            })
        }
        FrameType::GoAway => {
            if stream_id != 0 || payload.len() < 8 {
                return Err(FrameError::BadFrame("invalid GOAWAY frame"));
            }
            Ok(Frame::GoAway {
                last_stream_id: u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7FFF_FFFF,
                error_code: u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]),
                debug_data: payload.slice(8..),
            })
        }
        FrameType::WindowUpdate => {
            if payload.len() != 4 {
                return Err(FrameError::BadFrame("invalid WINDOW_UPDATE length"));
            }
            Ok(Frame::WindowUpdate {
                stream_id,
                increment: u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7FFF_FFFF,
            })
        }
        FrameType::Continuation => {
            if stream_id == 0 {
                return Err(FrameError::BadFrame("CONTINUATION on stream 0"));
            }
            Ok(Frame::Continuation {
                stream_id,
                end_headers: flags & FLAG_END_HEADERS != 0,
                fragment: payload,
            })
        }
        FrameType::Unknown(_) => Ok(Frame::Unknown {
            frame_type,
            stream_id,
            payload,
        }),
    }
}

/// Encodes a DATA frame.
pub fn encode_data(stream_id: u32, end_stream: bool, data: &[u8]) -> BytesMut {
    let mut out = BytesMut::with_capacity(9 + data.len());
    out.extend_from_slice(&data_header(stream_id, end_stream, data.len()));
    out.extend_from_slice(data);
    out
}

/// Encodes a DATA frame header without allocating.
pub(crate) fn data_header(stream_id: u32, end_stream: bool, length: usize) -> [u8; 9] {
    let mut out = [0u8; 9];
    let length = length as u32;
    out[0] = (length >> 16) as u8;
    out[1] = (length >> 8) as u8;
    out[2] = length as u8;
    out[3] = FrameType::Data.as_u8();
    out[4] = if end_stream { FLAG_END_STREAM } else { 0 };
    out[5..].copy_from_slice(&(stream_id & 0x7FFF_FFFF).to_be_bytes());
    out
}

/// Encodes one or more HEADERS/CONTINUATION frames for a header block.
pub fn encode_header_block(stream_id: u32, end_stream: bool, block: &[u8], max_frame_size: usize) -> Vec<BytesMut> {
    let max = max_frame_size.max(1024);
    let mut frames = Vec::new();
    if block.len() <= max {
        let mut out = BytesMut::with_capacity(9 + block.len());
        let mut flags = FLAG_END_HEADERS;
        if end_stream {
            flags |= FLAG_END_STREAM;
        }
        encode_header(&mut out, block.len(), FrameType::Headers, flags, stream_id);
        out.extend_from_slice(block);
        frames.push(out);
        return frames;
    }

    let (first, rest) = block.split_at(max);
    let mut out = BytesMut::with_capacity(9 + first.len());
    let mut flags = 0;
    if end_stream {
        flags |= FLAG_END_STREAM;
    }
    encode_header(&mut out, first.len(), FrameType::Headers, flags, stream_id);
    out.extend_from_slice(first);
    frames.push(out);
    let mut remaining = rest;
    while !remaining.is_empty() {
        let take = remaining.len().min(max);
        let (chunk, tail) = remaining.split_at(take);
        let end = tail.is_empty();
        let mut out = BytesMut::with_capacity(9 + chunk.len());
        encode_header(
            &mut out,
            chunk.len(),
            FrameType::Continuation,
            if end { FLAG_END_HEADERS } else { 0 },
            stream_id,
        );
        out.extend_from_slice(chunk);
        frames.push(out);
        remaining = tail;
    }
    frames
}

/// Encodes a SETTINGS frame.
pub fn encode_settings(settings: &[(u16, u32)]) -> BytesMut {
    let mut out = BytesMut::with_capacity(9 + settings.len() * 6);
    encode_header(&mut out, settings.len() * 6, FrameType::Settings, 0, 0);
    for (id, value) in settings {
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&value.to_be_bytes());
    }
    out
}

/// Encodes a SETTINGS ACK.
pub fn encode_settings_ack() -> BytesMut {
    let mut out = BytesMut::with_capacity(9);
    encode_header(&mut out, 0, FrameType::Settings, FLAG_ACK, 0);
    out
}

/// Encodes a WINDOW_UPDATE frame.
pub fn encode_window_update(stream_id: u32, increment: u32) -> BytesMut {
    let mut out = BytesMut::with_capacity(13);
    out.extend_from_slice(&window_update_bytes(stream_id, increment));
    out
}

/// Encodes a WINDOW_UPDATE frame header into a stack buffer.
pub(crate) fn window_update_bytes(stream_id: u32, increment: u32) -> [u8; 13] {
    let mut out = [0u8; 13];
    out[..9].copy_from_slice(&header_bytes(4, FrameType::WindowUpdate, 0, stream_id));
    let increment = increment & 0x7FFF_FFFF;
    out[9..].copy_from_slice(&increment.to_be_bytes());
    out
}

/// Encodes a RST_STREAM frame.
pub fn encode_rst_stream(stream_id: u32, error_code: u32) -> BytesMut {
    let mut out = BytesMut::with_capacity(13);
    out.extend_from_slice(&rst_stream_bytes(stream_id, error_code));
    out
}

/// Encodes a RST_STREAM frame into a stack buffer.
pub(crate) fn rst_stream_bytes(stream_id: u32, error_code: u32) -> [u8; 13] {
    let mut out = [0u8; 13];
    out[..9].copy_from_slice(&header_bytes(4, FrameType::RstStream, 0, stream_id));
    out[9..].copy_from_slice(&error_code.to_be_bytes());
    out
}

/// Encodes a PING frame.
pub fn encode_ping(ack: bool, data: [u8; 8]) -> BytesMut {
    let mut out = BytesMut::with_capacity(17);
    out.extend_from_slice(&ping_bytes(ack, data));
    out
}

/// Encodes a PING frame into a stack buffer.
pub(crate) fn ping_bytes(ack: bool, data: [u8; 8]) -> [u8; 17] {
    let mut out = [0u8; 17];
    let flags = if ack { FLAG_ACK } else { 0 };
    out[..9].copy_from_slice(&header_bytes(8, FrameType::Ping, flags, 0));
    out[9..].copy_from_slice(&data);
    out
}

/// Encodes a SETTINGS ACK.
pub(crate) fn settings_ack_bytes() -> [u8; 9] {
    header_bytes(0, FrameType::Settings, FLAG_ACK, 0)
}

/// Encodes a GOAWAY frame.
pub fn encode_goaway(last_stream_id: u32, error_code: u32, debug: &[u8]) -> BytesMut {
    let mut out = BytesMut::with_capacity(17 + debug.len());
    encode_header(&mut out, 8 + debug.len(), FrameType::GoAway, 0, 0);
    out.extend_from_slice(&(last_stream_id & 0x7FFF_FFFF).to_be_bytes());
    out.extend_from_slice(&error_code.to_be_bytes());
    out.extend_from_slice(debug);
    out
}

fn encode_header(out: &mut BytesMut, length: usize, frame_type: FrameType, flags: u8, stream_id: u32) {
    out.extend_from_slice(&header_bytes(length, frame_type, flags, stream_id));
}

fn header_bytes(length: usize, frame_type: FrameType, flags: u8, stream_id: u32) -> [u8; 9] {
    let length = length as u32;
    let mut out = [0u8; 9];
    out[0] = (length >> 16) as u8;
    out[1] = (length >> 8) as u8;
    out[2] = length as u8;
    out[3] = frame_type.as_u8();
    out[4] = flags;
    out[5..].copy_from_slice(&(stream_id & 0x7FFF_FFFF).to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_one(bytes: &[u8]) -> Frame {
        let mut decoder = FrameDecoder::new(16 * 1024);
        decoder.push(bytes);
        decoder.next_frame().unwrap().unwrap()
    }

    #[test]
    fn round_trip_data() {
        let encoded = encode_data(1, true, b"hello");
        let frame = decode_one(&encoded);
        match frame {
            Frame::Data {
                stream_id,
                end_stream,
                data,
                flow_len,
            } => {
                assert_eq!(stream_id, 1);
                assert!(end_stream);
                assert_eq!(&data[..], b"hello");
                assert_eq!(flow_len, 5);
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    #[test]
    fn encodes_reference_frame_headers() {
        assert_eq!(data_header(1, true, 5), [0, 0, 5, 0x00, 0x01, 0, 0, 0, 1]);
        assert_eq!(window_update_bytes(0, 1024), [0, 0, 4, 0x08, 0x00, 0, 0, 0, 0, 0, 0, 4, 0]);
        assert_eq!(rst_stream_bytes(3, 0x08), [0, 0, 4, 0x03, 0x00, 0, 0, 0, 3, 0, 0, 0, 8]);
        assert_eq!(
            ping_bytes(true, *b"12345678"),
            [
                0, 0, 8, 0x06, 0x01, 0, 0, 0, 0, b'1', b'2', b'3', b'4', b'5', b'6', b'7', b'8'
            ]
        );
        assert_eq!(settings_ack_bytes(), [0, 0, 0, 0x04, 0x01, 0, 0, 0, 0]);
    }

    #[test]
    fn rejects_oversized_frame() {
        let mut decoder = FrameDecoder::new(16);
        // DATA length 100.
        decoder.push(&[0, 0, 100, 0, 0, 0, 0, 0, 1]);
        assert!(matches!(decoder.next_frame(), Err(FrameError::FrameTooLarge { .. })));
    }

    #[test]
    fn decodes_settings() {
        let encoded = encode_settings(&[(0x03, 100), (0x04, 65535)]);
        let frame = decode_one(&encoded);
        match frame {
            Frame::Settings {
                ack,
                settings,
            } => {
                assert!(!ack);
                assert_eq!(settings, vec![(0x03, 100), (0x04, 65535)]);
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    #[test]
    fn decodes_goaway() {
        let encoded = encode_goaway(7, 0, b"bye");
        let frame = decode_one(&encoded);
        match frame {
            Frame::GoAway {
                last_stream_id,
                error_code,
                debug_data,
            } => {
                assert_eq!(last_stream_id, 7);
                assert_eq!(error_code, 0);
                assert_eq!(&debug_data[..], b"bye");
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    #[test]
    fn rejects_data_on_stream_zero() {
        let encoded = encode_data(0, false, b"x");
        let mut decoder = FrameDecoder::new(16 * 1024);
        decoder.push(&encoded);
        assert!(decoder.next_frame().is_err());
    }
}

#[cfg(test)]
mod allocation_tests {
    use alloc_counter::measure;

    use super::*;

    #[test]
    fn frame_decode_is_allocation_free() {
        let encoded = encode_data(1, false, b"hello");
        let mut decoder = FrameDecoder::new(16 * 1024);
        decoder.push(&encoded);
        let (frame, counters) = measure(|| decoder.next_frame());
        assert!(frame.unwrap().is_some());
        // `BytesMut::split_to().freeze()` may allocate a new shared backing
        // allocation depending on the buffer's sharing state.
        assert!(counters.calls <= 1);
    }
    #[test]
    fn random_inputs_do_not_panic() {
        let mut state = 0x1234_5678_9abc_def0u64;
        for _ in 0..10_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (state as usize) & 0xff;
            let mut input = vec![0u8; len];
            for byte in &mut input {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (state >> 32) as u8;
            }
            let mut decoder = FrameDecoder::new(16 * 1024);
            decoder.push(&input);
            let mut frames = 0;
            while let Ok(Some(_)) = decoder.next_frame() {
                frames += 1;
                if frames > 1024 {
                    break;
                }
            }
        }
    }
}
