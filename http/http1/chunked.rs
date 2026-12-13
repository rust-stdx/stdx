//! Strict, incremental `Transfer-Encoding: chunked` decoding.
//!
//! The decoder consumes bytes from a [`bytes::BytesMut`] and yields either a
//! chunk of body data or the trailer section. It never allocates based on an
//! untrusted chunk size; chunk payloads are sliced from the input buffer.

use bytes::{Buf, Bytes, BytesMut};

use crate::http_types::{HeaderMap, HeaderName, HeaderValue};

/// Limits applied while decoding a chunked body.
#[derive(Clone, Copy, Debug)]
pub struct ChunkedLimits {
    /// Largest accepted chunk size.
    pub max_chunk_size: u64,
    /// Largest accepted chunk-size line or trailer line, in bytes.
    pub max_line: usize,
    /// Largest accepted trailer section, in bytes.
    pub max_trailer_bytes: usize,
    /// Largest accepted number of trailer fields.
    pub max_trailer_fields: usize,
    /// Require CRLF line endings instead of accepting bare LF.
    ///
    /// Defaults to `false`; set it to `true` together with
    /// [`Limits::require_crlf`](crate::http1::Limits::require_crlf) when strict
    /// framing is required.
    pub require_crlf: bool,
}

impl Default for ChunkedLimits {
    fn default() -> Self {
        ChunkedLimits {
            max_chunk_size: 16 * 1024 * 1024,
            max_line: 1024,
            max_trailer_bytes: 16 * 1024,
            max_trailer_fields: 64,
            require_crlf: false,
        }
    }
}

/// Errors produced while decoding a chunked body.
#[derive(Debug, thiserror::Error)]
pub enum ChunkedError {
    /// The chunk size line is malformed.
    #[error("invalid chunk size")]
    BadChunkSize,
    /// A chunk extension is malformed or too long.
    #[error("invalid chunk extension")]
    BadChunkExtension,
    /// The chunk data is not followed by CRLF.
    #[error("invalid chunk terminator")]
    BadChunkTerminator,
    /// A trailer line is malformed.
    #[error("invalid trailer")]
    BadTrailer,
    /// The trailer section or header line exceeds a limit.
    #[error("chunked/trailer section exceeds its limit")]
    TooLarge,
    /// A bare LF was used where CRLF is required.
    #[error("bare LF is not accepted")]
    BareLf,
    /// The chunk size exceeds the configured maximum.
    #[error("chunk size {size} exceeds the maximum of {max}")]
    ChunkTooLarge {
        /// The observed size.
        size: u64,
        /// The configured maximum.
        max: u64,
    },
}

/// One decoded chunked-body event.
#[derive(Debug)]
pub enum ChunkedOutput {
    /// A piece of body data.
    Data(Bytes),
    /// The terminating zero-length chunk and its trailers.
    End(HeaderMap),
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Size,
    Data {
        remaining: u64,
    },
    DataTerminator,
    Trailers {
        headers: HeaderMap,
        bytes: usize,
    },
    Done,
}

/// Incremental chunked decoder.
#[derive(Debug, Default)]
pub struct ChunkedDecoder {
    state: State,
}

impl ChunkedDecoder {
    /// Creates a decoder in the initial chunk-size state.
    pub fn new() -> Self {
        ChunkedDecoder::default()
    }

    /// Returns `true` after the terminating chunk and trailers have been read.
    pub fn is_done(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// Consumes as much of `buf` as possible.
    ///
    /// Returns `Ok(None)` when more input is needed. On success, the bytes
    /// belonging to the returned event (and the framing around them) have been
    /// removed from `buf`.
    pub fn decode(
        &mut self,
        buf: &mut BytesMut,
        limits: &ChunkedLimits,
    ) -> Result<Option<ChunkedOutput>, ChunkedError> {
        loop {
            match &mut self.state {
                State::Size => {
                    let Some((line_end, consumed)) = find_line(buf, limits.max_line, limits.require_crlf)? else {
                        return Ok(None);
                    };
                    let line = trim_line(&buf[..line_end]);
                    let size = parse_chunk_size(line, limits.max_chunk_size)?;
                    buf.advance(consumed);
                    if size == 0 {
                        self.state = State::Trailers {
                            headers: HeaderMap::new(),
                            bytes: 0,
                        };
                    } else {
                        self.state = State::Data {
                            remaining: size,
                        };
                    }
                }
                State::Data {
                    remaining,
                } => {
                    if *remaining == 0 {
                        self.state = State::DataTerminator;
                        continue;
                    }
                    if buf.is_empty() {
                        return Ok(None);
                    }
                    let take = usize::try_from((*remaining).min(buf.len() as u64)).unwrap_or(buf.len());
                    let data = buf.split_to(take).freeze();
                    *remaining -= take as u64;
                    if *remaining == 0 {
                        self.state = State::DataTerminator;
                    }
                    return Ok(Some(ChunkedOutput::Data(data)));
                }
                State::DataTerminator => match consume_crlf(buf, limits.require_crlf) {
                    Ok(true) => self.state = State::Size,
                    Ok(false) => return Ok(None),
                    Err(error) => return Err(error),
                },
                State::Trailers {
                    headers,
                    bytes,
                } => {
                    let Some((line_end, consumed)) = find_line(buf, limits.max_line, limits.require_crlf)? else {
                        return Ok(None);
                    };
                    if *bytes + consumed > limits.max_trailer_bytes {
                        return Err(ChunkedError::TooLarge);
                    }
                    let line = trim_line(&buf[..line_end]);
                    if line.is_empty() {
                        buf.advance(consumed);
                        *bytes += consumed;
                        let trailers = std::mem::take(headers);
                        self.state = State::Done;
                        return Ok(Some(ChunkedOutput::End(trailers)));
                    }
                    if headers.len() >= limits.max_trailer_fields {
                        return Err(ChunkedError::TooLarge);
                    }
                    let (name, value) = parse_trailer_line(line)?;
                    buf.advance(consumed);
                    *bytes += consumed;
                    headers.try_append(name, value).map_err(|_| ChunkedError::TooLarge)?;
                }
                State::Done => return Ok(None),
            }
        }
    }
}

fn parse_chunk_size(line: &[u8], max: u64) -> Result<u64, ChunkedError> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let size_part = match line.iter().position(|byte| *byte == b';') {
        Some(index) => {
            // The extension itself is ignored, but it must not contain a
            // control character other than HTAB.
            let extension = &line[index + 1..];
            if extension.iter().any(|byte| *byte < 0x20 && *byte != b'\t') {
                return Err(ChunkedError::BadChunkExtension);
            }
            &line[..index]
        }
        None => line,
    };
    if size_part.is_empty() || size_part.len() > 16 {
        return Err(ChunkedError::BadChunkSize);
    }
    let mut value = 0u64;
    for byte in size_part {
        let digit = match byte {
            b'0'..=b'9' => (byte - b'0') as u64,
            b'a'..=b'f' => (byte - b'a' + 10) as u64,
            b'A'..=b'F' => (byte - b'A' + 10) as u64,
            _ => return Err(ChunkedError::BadChunkSize),
        };
        value = value
            .checked_mul(16)
            .and_then(|value| value.checked_add(digit))
            .ok_or(ChunkedError::BadChunkSize)?;
    }
    if value > max {
        return Err(ChunkedError::ChunkTooLarge {
            size: value,
            max,
        });
    }
    Ok(value)
}

fn parse_trailer_line(line: &[u8]) -> Result<(HeaderName, HeaderValue), ChunkedError> {
    if line.first().is_some_and(|byte| *byte == b' ' || *byte == b'\t') {
        return Err(ChunkedError::BadTrailer);
    }
    let Some(colon) = line.iter().position(|byte| *byte == b':') else {
        return Err(ChunkedError::BadTrailer);
    };
    if colon == 0 {
        return Err(ChunkedError::BadTrailer);
    }
    let name = HeaderName::from_bytes(&line[..colon]).map_err(|_| ChunkedError::BadTrailer)?;
    let value = trim_ows(&line[colon + 1..]);
    let value = HeaderValue::from_bytes(value).map_err(|_| ChunkedError::BadTrailer)?;
    Ok((name, value))
}

fn find_line(buf: &[u8], max_line: usize, require_crlf: bool) -> Result<Option<(usize, usize)>, ChunkedError> {
    for (index, byte) in buf.iter().enumerate() {
        if *byte == b'\n' {
            let had_cr = index > 0 && buf[index - 1] == b'\r';
            if require_crlf && !had_cr {
                return Err(ChunkedError::BareLf);
            }
            let line_end = if had_cr { index - 1 } else { index };
            if line_end > max_line {
                return Err(ChunkedError::TooLarge);
            }
            return Ok(Some((line_end, index + 1)));
        }
        if index >= max_line {
            return Err(ChunkedError::TooLarge);
        }
    }
    Ok(None)
}

fn trim_line(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn trim_ows(mut value: &[u8]) -> &[u8] {
    while value.first().is_some_and(|byte| *byte == b' ' || *byte == b'\t') {
        value = &value[1..];
    }
    while value.last().is_some_and(|byte| *byte == b' ' || *byte == b'\t') {
        value = &value[..value.len() - 1];
    }
    value
}

fn consume_crlf(buf: &mut BytesMut, require_crlf: bool) -> Result<bool, ChunkedError> {
    match buf.first().copied() {
        None => Ok(false),
        Some(b'\n') => {
            if require_crlf {
                return Err(ChunkedError::BareLf);
            }
            buf.advance(1);
            Ok(true)
        }
        Some(b'\r') => {
            if buf.len() < 2 {
                return Ok(false);
            }
            if buf[1] == b'\n' {
                buf.advance(2);
                Ok(true)
            } else {
                Err(ChunkedError::BadChunkTerminator)
            }
        }
        Some(_) => Err(ChunkedError::BadChunkTerminator),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(input: &[u8]) -> (Vec<u8>, HeaderMap) {
        let mut buf = BytesMut::from(input);
        let mut decoder = ChunkedDecoder::new();
        let limits = ChunkedLimits::default();
        let mut body = Vec::new();
        loop {
            match decoder.decode(&mut buf, &limits).unwrap() {
                Some(ChunkedOutput::Data(data)) => body.extend_from_slice(&data),
                Some(ChunkedOutput::End(trailers)) => return (body, trailers),
                None => panic!("decoder needs more input"),
            }
        }
    }

    #[test]
    fn single_chunk() {
        let (body, trailers) = decode_all(b"5\r\nhello\r\n0\r\n\r\n");
        assert_eq!(body, b"hello");
        assert!(trailers.is_empty());
    }

    #[test]
    fn multiple_chunks_and_trailer() {
        let (body, trailers) = decode_all(b"4\r\npart\r\n5\r\n-two!\r\n0\r\nx-checksum: abc\r\n\r\n");
        assert_eq!(body, b"part-two!");
        assert_eq!(trailers.get("x-checksum").unwrap(), "abc");
    }

    #[test]
    fn extensions_are_ignored() {
        let (body, _) = decode_all(b"5;foo=bar\r\nhello\r\n0\r\n\r\n");
        assert_eq!(body, b"hello");
    }

    #[test]
    fn bad_chunk_size_is_rejected() {
        let mut buf = BytesMut::from(&b"+5\r\nhello\r\n0\r\n\r\n"[..]);
        let mut decoder = ChunkedDecoder::new();
        assert!(matches!(
            decoder.decode(&mut buf, &ChunkedLimits::default()),
            Err(ChunkedError::BadChunkSize)
        ));
    }

    #[test]
    fn oversized_chunk_is_rejected_without_allocation() {
        let mut buf = BytesMut::from(&b"ffffffffffffffff\r\n"[..]);
        let mut decoder = ChunkedDecoder::new();
        let limits = ChunkedLimits {
            max_chunk_size: 1024,
            ..ChunkedLimits::default()
        };
        assert!(matches!(
            decoder.decode(&mut buf, &limits),
            Err(ChunkedError::ChunkTooLarge { .. })
        ));
    }

    #[test]
    fn partial_input_is_not_consumed() {
        let mut buf = BytesMut::from(&b"5\r\nhel"[..]);
        let mut decoder = ChunkedDecoder::new();
        let limits = ChunkedLimits::default();
        let first = decoder.decode(&mut buf, &limits).unwrap().unwrap();
        match first {
            ChunkedOutput::Data(data) => assert_eq!(&data[..], b"hel"),
            _ => panic!("expected data"),
        }
        assert!(buf.is_empty());
        assert!(decoder.decode(&mut buf, &limits).unwrap().is_none());
    }

    #[test]
    fn trailer_limit() {
        let mut buf = BytesMut::from(&b"0\r\nx-a: 1\r\nx-b: 2\r\n\r\n"[..]);
        let mut decoder = ChunkedDecoder::new();
        let limits = ChunkedLimits {
            max_trailer_fields: 1,
            ..ChunkedLimits::default()
        };
        assert!(matches!(decoder.decode(&mut buf, &limits), Err(ChunkedError::TooLarge)));
    }
}
