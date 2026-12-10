//! Incremental HTTP/1.1 response and request head parsing.
//!
//! The parsers are strict: header folding is rejected, header names and values
//! are validated by the in-tree HTTP header types, duplicate/conflicting
//! `Content-Length` values are rejected, and the header section is bounded.

use super::{Error, chunked::ChunkedLimits};
use crate::http_types::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, Version};

/// Limits applied while parsing an HTTP/1.1 message head.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum size of the complete header section, including the start line.
    pub max_header_bytes: usize,
    /// Maximum number of header fields.
    pub max_headers: usize,
    /// Maximum size of the request/status line.
    pub max_start_line: usize,
    /// Maximum size of one header line.
    pub max_header_line: usize,
    /// Largest accepted chunk size.
    pub max_chunk_size: u64,
    /// Largest accepted trailer section size.
    pub max_trailer_bytes: usize,
    /// Largest accepted number of trailer fields.
    pub max_trailer_fields: usize,
    /// Require CRLF line endings instead of accepting bare LF.
    pub require_crlf: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_header_bytes: 64 * 1024,
            max_headers: 128,
            max_start_line: 8 * 1024,
            max_header_line: 16 * 1024,
            max_chunk_size: 16 * 1024 * 1024,
            max_trailer_bytes: 16 * 1024,
            max_trailer_fields: 64,
            require_crlf: false,
        }
    }
}

impl Limits {
    /// Returns the equivalent chunked-decoding limits.
    pub fn chunked(self) -> ChunkedLimits {
        ChunkedLimits {
            max_chunk_size: self.max_chunk_size,
            max_line: self.max_header_line,
            max_trailer_bytes: self.max_trailer_bytes,
            max_trailer_fields: self.max_trailer_fields,
        }
    }
}

/// How the body of an HTTP/1.1 message is delimited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyLength {
    /// There is no body.
    None,
    /// A fixed number of bytes.
    Fixed(u64),
    /// `Transfer-Encoding: chunked`.
    Chunked,
    /// The body ends when the connection closes.
    CloseDelimited,
}

/// A parsed HTTP/1.1 response head.
#[derive(Debug)]
pub struct ResponseHead {
    /// The response version.
    pub version: Version,
    /// The response status.
    pub status: StatusCode,
    /// The response headers.
    pub headers: HeaderMap,
    /// How the body is delimited.
    pub body: BodyLength,
    /// Whether the connection may be reused after the body is read.
    pub keep_alive: bool,
}

/// A parsed HTTP/1.1 request head.
#[derive(Debug)]
pub struct RequestHead {
    /// The request method.
    pub method: Method,
    /// The request target.
    pub target: Uri,
    /// The request version.
    pub version: Version,
    /// The request headers.
    pub headers: HeaderMap,
    /// How the request body is delimited.
    pub body: BodyLength,
    /// Whether the connection may be reused after the body is read.
    pub keep_alive: bool,
}

/// Parses a response head from `buf`.
///
/// `method` is the method of the request that produced the response; it is used
/// to suppress the body of a `HEAD` response.
///
/// Returns `Ok(None)` when more bytes are needed, or the parsed head and the
/// number of bytes consumed.
///
/// This function parses the buffer from the start on every call. For an
/// incremental connection driver, use [`HeadParser`] so complete lines are
/// appended once instead of being reparsed after every read.
pub fn parse_response_head(
    buf: &[u8],
    method: &Method,
    limits: &Limits,
) -> Result<Option<(ResponseHead, usize)>, Error> {
    let mut parser = HeadParser::new();
    let Some((start_line, headers, consumed)) = parser.parse(buf, limits, true)? else {
        return Ok(None);
    };

    Ok(Some((response_head(&start_line, headers, method)?, consumed)))
}

/// Builds a response head from an already-parsed start line and header map.
pub(crate) fn response_head(start_line: &str, headers: HeaderMap, method: &Method) -> Result<ResponseHead, Error> {
    let mut parts = start_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| Error::BadStatusLine("missing version".into()))?;
    let version = parse_version(version)?;
    let code = parts
        .next()
        .ok_or_else(|| Error::BadStatusLine("missing status code".into()))?;
    if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::BadStatusLine("status code is not three digits".into()));
    }
    let code: u16 = code
        .parse()
        .map_err(|_| Error::BadStatusLine("invalid status code".into()))?;
    let status = StatusCode::from_u16(code).map_err(|_| Error::BadStatusLine("invalid status code".into()))?;

    let (body, keep_alive) = response_framing(version, status, method, &headers)?;
    Ok(ResponseHead {
        version,
        status,
        headers,
        body,
        keep_alive,
    })
}

/// Parses a request head from `buf`.
///
/// Returns `Ok(None)` when more bytes are needed, or the parsed head and the
/// number of bytes consumed.
///
/// For incremental input, use [`HeadParser`] instead.
pub fn parse_request_head(buf: &[u8], limits: &Limits) -> Result<Option<(RequestHead, usize)>, Error> {
    let mut parser = HeadParser::new();
    parser.parse_request(buf, limits)
}

fn request_head_from_start_line(start_line: &str, headers: HeaderMap) -> Result<RequestHead, Error> {
    let mut parts = start_line.splitn(3, ' ');
    let method = parts
        .next()
        .ok_or_else(|| Error::BadStatusLine("missing method".into()))?;
    let target = parts
        .next()
        .ok_or_else(|| Error::BadStatusLine("missing request target".into()))?;
    let version = parts
        .next()
        .ok_or_else(|| Error::BadStatusLine("missing version".into()))?;
    if method.is_empty() || !method.bytes().all(is_token_byte) {
        return Err(Error::BadStatusLine("invalid method".into()));
    }
    let method = Method::from_bytes(method.as_bytes()).map_err(|_| Error::BadStatusLine("invalid method".into()))?;
    let target = Uri::try_from(target).map_err(|_| Error::BadStatusLine("invalid request target".into()))?;
    let version = parse_version(version)?;
    let (body, keep_alive) = request_framing(version, &headers)?;
    Ok(RequestHead {
        method,
        target,
        version,
        headers,
        body,
        keep_alive,
    })
}

/// Incremental HTTP/1.1 head parser.
///
/// The connection driver feeds the parser only the bytes that have arrived
/// since the previous call. Complete lines are appended to the header map once;
/// a partial final line is rescanned on the next call. This keeps the cost
/// proportional to the head size instead of reparsing the whole buffer after
/// every read.
#[derive(Debug, Default)]
pub struct HeadParser {
    start_line: Option<String>,
    headers: HeaderMap,
    pos: usize,
    header_count: usize,
}

impl HeadParser {
    /// Creates an empty parser.
    pub fn new() -> Self {
        HeadParser {
            start_line: None,
            headers: HeaderMap::with_capacity(16),
            pos: 0,
            header_count: 0,
        }
    }

    /// Resets the parser for the next message. Call after consuming a complete
    /// head and advancing the read buffer.
    /// Resets the parser for the next message.
    pub fn reset(&mut self) {
        self.start_line = None;
        self.headers.clear();
        self.pos = 0;
        self.header_count = 0;
    }

    /// Parses a complete request head, reusing the parser's header capacity.
    ///
    /// Returns `None` when more bytes are needed.
    pub fn parse_request(&mut self, buf: &[u8], limits: &Limits) -> Result<Option<(RequestHead, usize)>, Error> {
        let Some((start_line, headers, consumed)) = self.parse(buf, limits, false)? else {
            return Ok(None);
        };
        Ok(Some((request_head_from_start_line(&start_line, headers)?, consumed)))
    }

    /// Parses complete lines from `buf`, starting where the previous call
    /// stopped. Returns `None` when the head is not complete yet.
    pub fn parse(
        &mut self,
        buf: &[u8],
        limits: &Limits,
        response: bool,
    ) -> Result<Option<(String, HeaderMap, usize)>, Error> {
        loop {
            if self.pos > limits.max_header_bytes {
                return Err(Error::HeaderTooLarge {
                    limit: limits.max_header_bytes,
                });
            }
            let Some((line_end, next, had_cr)) = find_line(buf, self.pos, limits.max_header_line)? else {
                if buf.len() > limits.max_header_bytes {
                    return Err(Error::HeaderTooLarge {
                        limit: limits.max_header_bytes,
                    });
                }
                return Ok(None);
            };
            if limits.require_crlf && !had_cr {
                return Err(Error::BadHeader("bare LF is not accepted".into()));
            }
            let line = strip_cr(&buf[self.pos..line_end]);
            if line.is_empty() {
                let start_line = self
                    .start_line
                    .take()
                    .ok_or_else(|| Error::BadStatusLine("missing start line".into()))?;
                let headers = std::mem::take(&mut self.headers);
                self.pos = next;
                self.header_count = 0;
                return Ok(Some((start_line, headers, next)));
            }
            if self.start_line.is_none() {
                if line.len() > limits.max_start_line {
                    return Err(Error::HeaderTooLarge {
                        limit: limits.max_start_line,
                    });
                }
                if line
                    .iter()
                    .any(|byte| (*byte < 0x20 && *byte != b'\t') || *byte == 0x7f)
                {
                    return Err(if response {
                        Error::BadStatusLine("control character in status line".into())
                    } else {
                        Error::BadStatusLine("control character in request line".into())
                    });
                }
                self.start_line = Some(
                    std::str::from_utf8(line)
                        .map_err(|_| {
                            if response {
                                Error::BadStatusLine("status line is not UTF-8".into())
                            } else {
                                Error::BadStatusLine("request line is not UTF-8".into())
                            }
                        })?
                        .to_owned(),
                );
            } else {
                if self.header_count >= limits.max_headers {
                    return Err(Error::TooManyHeaders {
                        limit: limits.max_headers,
                    });
                }
                let (name, value) = parse_header_line(line)?;
                self.headers
                    .try_append(name, value)
                    .map_err(|_| Error::TooManyHeaders {
                        limit: limits.max_headers,
                    })?;
                self.header_count += 1;
            }
            self.pos = next;
            if self.pos > limits.max_header_bytes {
                return Err(Error::HeaderTooLarge {
                    limit: limits.max_header_bytes,
                });
            }
        }
    }
}

fn parse_header_line(line: &[u8]) -> Result<(HeaderName, HeaderValue), Error> {
    if line.first().is_some_and(|byte| *byte == b' ' || *byte == b'\t') {
        return Err(Error::BadHeader("header folding is not accepted".into()));
    }
    let Some(colon) = line.iter().position(|byte| *byte == b':') else {
        return Err(Error::BadHeader("missing colon".into()));
    };
    if colon == 0 {
        return Err(Error::BadHeader("empty header name".into()));
    }
    let name = HeaderName::from_bytes(&line[..colon]).map_err(|_| Error::BadHeader("invalid header name".into()))?;
    let value = trim_ows(&line[colon + 1..]);
    let value = HeaderValue::from_bytes(value).map_err(|_| Error::BadHeader("invalid header value".into()))?;
    Ok((name, value))
}

fn response_framing(
    version: Version,
    status: StatusCode,
    method: &Method,
    headers: &HeaderMap,
) -> Result<(BodyLength, bool), Error> {
    let mut keep_alive = connection_keep_alive(version, headers);
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || method == Method::HEAD
    {
        return Ok((BodyLength::None, keep_alive && status != StatusCode::SWITCHING_PROTOCOLS));
    }

    let transfer_encoding = transfer_encoding(headers);
    let content_length = content_length(headers)?;
    let body = match transfer_encoding {
        Some(true) => BodyLength::Chunked,
        Some(false) => {
            keep_alive = false;
            BodyLength::CloseDelimited
        }
        None => match content_length {
            Some(length) => BodyLength::Fixed(length),
            None => {
                keep_alive = false;
                BodyLength::CloseDelimited
            }
        },
    };
    Ok((body, keep_alive))
}

fn request_framing(version: Version, headers: &HeaderMap) -> Result<(BodyLength, bool), Error> {
    let mut keep_alive = connection_keep_alive(version, headers);
    let transfer_encoding = transfer_encoding(headers);
    let content_length = content_length(headers)?;
    let body = match transfer_encoding {
        Some(true) => BodyLength::Chunked,
        Some(false) => {
            return Err(Error::BadFraming("Transfer-Encoding does not end in chunked".into()));
        }
        None => match content_length {
            Some(length) => BodyLength::Fixed(length),
            None => BodyLength::None,
        },
    };
    if matches!(body, BodyLength::CloseDelimited) {
        keep_alive = false;
    }
    Ok((body, keep_alive))
}

fn connection_keep_alive(version: Version, headers: &HeaderMap) -> bool {
    let mut close = false;
    let mut keep_alive = false;
    for value in headers.get_all(crate::http_types::header::CONNECTION).iter() {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for token in value.split(',').map(str::trim) {
            if token.eq_ignore_ascii_case("close") {
                close = true;
            } else if token.eq_ignore_ascii_case("keep-alive") {
                keep_alive = true;
            }
        }
    }
    match version {
        Version::HTTP_10 => keep_alive && !close,
        Version::HTTP_11 => !close,
        _ => false,
    }
}

fn transfer_encoding(headers: &HeaderMap) -> Option<bool> {
    let mut saw = false;
    let mut last = None;
    for value in headers.get_all(crate::http_types::header::TRANSFER_ENCODING).iter() {
        saw = true;
        let Ok(value) = value.to_str() else {
            return Some(false);
        };
        for token in value.split(',').map(str::trim).filter(|token| !token.is_empty()) {
            last = Some(token);
        }
    }
    if !saw {
        return None;
    }
    Some(last.is_some_and(|token| token.eq_ignore_ascii_case("chunked")))
}

fn content_length(headers: &HeaderMap) -> Result<Option<u64>, Error> {
    let mut value = None;
    for header in headers.get_all(crate::http_types::header::CONTENT_LENGTH).iter() {
        let header = header
            .to_str()
            .map_err(|_| Error::BadFraming("invalid Content-Length encoding".into()))?;
        for part in header.split(',').map(str::trim) {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(Error::BadFraming("invalid Content-Length".into()));
            }
            let parsed = part
                .parse::<u64>()
                .map_err(|_| Error::BadFraming("invalid Content-Length".into()))?;
            match value {
                None => value = Some(parsed),
                Some(existing) if existing == parsed => {}
                Some(_) => return Err(Error::BadFraming("conflicting Content-Length values".into())),
            }
        }
    }
    Ok(value)
}

fn parse_version(version: &str) -> Result<Version, Error> {
    match version {
        "HTTP/1.0" => Ok(Version::HTTP_10),
        "HTTP/1.1" => Ok(Version::HTTP_11),
        other => Err(Error::BadStatusLine(format!(
            "unsupported HTTP version `{}`",
            crate::error::sanitize_reason(other)
        ))),
    }
}

fn find_line(buf: &[u8], start: usize, max_line: usize) -> Result<Option<(usize, usize, bool)>, Error> {
    let mut index = start;
    while index < buf.len() {
        if buf[index] == b'\n' {
            let line_end = if index > start && buf[index - 1] == b'\r' {
                index - 1
            } else {
                index
            };
            if line_end.saturating_sub(start) > max_line {
                return Err(Error::HeaderTooLarge {
                    limit: max_line,
                });
            }
            return Ok(Some((line_end, index + 1, index > start && buf[index - 1] == b'\r')));
        }
        if index.saturating_sub(start) >= max_line {
            return Err(Error::HeaderTooLarge {
                limit: max_line,
            });
        }
        index += 1;
    }
    Ok(None)
}

fn strip_cr(line: &[u8]) -> &[u8] {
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

fn is_token_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_response() {
        let (head, consumed) = parse_response_head(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: text/plain\r\n\r\nhello",
            &Method::GET,
            &Limits::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(head.status, StatusCode::OK);
        assert_eq!(head.body, BodyLength::Fixed(5));
        assert_eq!(head.headers.get("content-type").unwrap(), "text/plain");
        assert_eq!(
            consumed,
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: text/plain\r\n\r\n".len()
        );
    }

    #[test]
    fn head_has_no_body() {
        let (head, _) = parse_response_head(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
            &Method::HEAD,
            &Limits::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(head.body, BodyLength::None);
    }

    #[test]
    fn chunked_framing() {
        let (head, _) = parse_response_head(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
            &Method::GET,
            &Limits::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(head.body, BodyLength::Chunked);
        assert!(head.keep_alive);
    }

    #[test]
    fn close_delimited_is_not_reusable() {
        let (head, _) = parse_response_head(b"HTTP/1.1 200 OK\r\n\r\n", &Method::GET, &Limits::default())
            .unwrap()
            .unwrap();
        assert_eq!(head.body, BodyLength::CloseDelimited);
        assert!(!head.keep_alive);
    }

    #[test]
    fn rejects_folding() {
        assert!(matches!(
            parse_response_head(b"HTTP/1.1 200 OK\r\nX-A: one\r\n two\r\n\r\n", &Method::GET, &Limits::default()),
            Err(Error::BadHeader(_))
        ));
    }

    #[test]
    fn rejects_conflicting_content_length() {
        assert!(matches!(
            parse_response_head(
                b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
                &Method::GET,
                &Limits::default()
            ),
            Err(Error::BadFraming(_))
        ));
    }

    #[test]
    fn invalid_version_text_is_sanitized() {
        let error = parse_response_head("HTTP/\u{202e}9 200 OK\r\n\r\n".as_bytes(), &Method::GET, &Limits::default())
            .unwrap_err();
        let text = error.to_string();
        assert!(!text.contains('\u{202e}'));
        assert!(text.contains("\\u{202e}"));
    }

    #[test]
    fn rejects_oversized_header() {
        let limits = Limits {
            max_header_bytes: 32,
            ..Limits::default()
        };
        assert!(matches!(
            parse_response_head(
                b"HTTP/1.1 200 OK\r\nX-A: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n\r\n",
                &Method::GET,
                &limits
            ),
            Err(Error::HeaderTooLarge { .. })
        ));
    }

    #[test]
    fn parses_request_head() {
        let (head, _) = parse_request_head(
            b"POST /submit HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nhello",
            &Limits::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(head.method, Method::POST);
        assert_eq!(head.target.path(), "/submit");
        assert_eq!(head.body, BodyLength::Fixed(5));
    }

    #[test]
    fn incremental_parse_does_not_reparse_or_reallocate_complete_lines() {
        const HEADERS: usize = 100;
        let mut bytes = Vec::with_capacity(16 * 1024);
        bytes.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
        for index in 0..HEADERS {
            bytes.extend_from_slice(format!("x-header-{index}: value\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");

        let limits = Limits::default();
        let mut parser = HeadParser::new();
        let mut buf = Vec::with_capacity(bytes.len());
        let (consumed, counters) = alloc_counter::measure(|| {
            for byte in &bytes {
                buf.push(*byte);
                if let Some((_, _, consumed)) = parser.parse(&buf, &limits, true).unwrap() {
                    return consumed;
                }
            }
            panic!("head did not complete");
        });

        assert_eq!(consumed, bytes.len());
        // One start line plus one or two allocations per header. Crucially this
        // must not grow with the number of incremental reads.
        assert!(
            counters.calls < (HEADERS * 2 + 32) as u64,
            "incremental head parsing allocated {} times",
            counters.calls
        );
    }
}
