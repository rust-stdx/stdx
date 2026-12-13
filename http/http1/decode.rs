//! Zero-copy HTTP/1.1 response and request head parsing.
//!
//! [`HeadEndScanner`] incrementally locates the end of a head without
//! rescanning previously received bytes, then
//! [`parse_request_head_bytes`]/[`parse_response_head_bytes`] parse it while
//! sharing slices of the input buffer. The parsers are strict: header folding
//! is rejected, header names and values are validated by the in-tree HTTP
//! header types, duplicate/conflicting `Content-Length` values are rejected,
//! and the header section is bounded.

use bytes::Bytes;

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
    ///
    /// Defaults to `false` for interoperability with clients that emit bare
    /// LF. Servers should set this to `true`; the built-in server does.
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
            require_crlf: self.require_crlf,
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

/// Builds a response head from an already-parsed start line and header map.
pub(crate) fn response_head(start_line: &str, headers: HeaderMap, method: &Method) -> Result<ResponseHead, Error> {
    let mut parts = start_line.splitn(3, ' ');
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

/// Returns the number of bytes in the next complete head, including the
/// terminating empty line.
///
/// `Ok(None)` means more input is needed. `require_crlf` selects strict CRLF
/// termination; otherwise an empty line terminated by bare LF is accepted.
/// The limit applies to the head, not to any following body bytes.
pub fn find_head_end(buf: &[u8], max: usize, require_crlf: bool) -> Result<Option<usize>, Error> {
    if require_crlf {
        return HeadEndScanner::new().scan(buf, max, true);
    }
    let mut pos = 0usize;
    while let Some(relative) = memchr::memchr(b'\n', &buf[pos..]) {
        let newline = pos + relative;
        let had_cr = newline > pos && buf[newline - 1] == b'\r';
        let line_end = if had_cr { newline - 1 } else { newline };
        if line_end == pos {
            let end = newline + 1;
            if end > max {
                return Err(Error::HeaderTooLarge {
                    limit: max,
                });
            }
            return Ok(Some(end));
        }
        pos = newline + 1;
    }
    if buf.len() > max {
        return Err(Error::HeaderTooLarge {
            limit: max,
        });
    }
    Ok(None)
}

/// Incrementally locates the end of the next message head.
///
/// Reusing one scanner across reads only examines newly appended bytes, so a
/// peer that drips a large head one byte at a time stays linear instead of
/// forcing a full rescan per read.
///
/// The scanner supports strict CRLF termination. For bare-LF input, use
/// [`find_head_end`].
#[derive(Debug, Default)]
pub struct HeadEndScanner {
    scanned: usize,
}

impl HeadEndScanner {
    /// Creates a scanner positioned at the start of a new head.
    pub fn new() -> Self {
        HeadEndScanner {
            scanned: 0,
        }
    }

    /// Resets the scanner after the head bytes have been consumed.
    pub fn reset(&mut self) {
        self.scanned = 0;
    }

    /// Scans the buffer for a complete strict-CRLF head.
    ///
    /// Returns the head length including the terminating empty line, or
    /// `Ok(None)` when more bytes are needed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BadHeader`] for a bare LF and [`Error::HeaderTooLarge`]
    /// when the head exceeds `max`.
    pub fn scan(&mut self, buf: &[u8], max: usize, require_crlf: bool) -> Result<Option<usize>, Error> {
        if !require_crlf {
            return find_head_end(buf, max, false);
        }
        if buf.len() < self.scanned {
            self.scanned = 0;
        }
        let from = self.scanned.saturating_sub(3);
        let found = memchr::memmem::find(&buf[from..], b"\r\n\r\n").map(|offset| from + offset + 4);
        let check_end = found.unwrap_or(buf.len());
        // Reject a bare LF as soon as it appears instead of waiting for the
        // header timeout, matching the line parser's strictness. Only bytes
        // appended since the previous call need checking.
        let mut pos = self.scanned.min(check_end);
        while let Some(relative) = memchr::memchr(b'\n', &buf[pos..check_end]) {
            let newline = pos + relative;
            if newline == 0 || buf[newline - 1] != b'\r' {
                return Err(Error::BadHeader("bare LF is not accepted".into()));
            }
            pos = newline + 1;
        }
        self.scanned = buf.len();
        if let Some(end) = found {
            if end > max {
                return Err(Error::HeaderTooLarge {
                    limit: max,
                });
            }
            return Ok(Some(end));
        }
        if buf.len() > max {
            return Err(Error::HeaderTooLarge {
                limit: max,
            });
        }
        Ok(None)
    }
}

/// Parses a complete request head from an owned buffer.
///
/// The buffer must contain the whole head, including the terminating empty
/// line; bytes after it are left untouched and the returned `usize` is the
/// head length. Name, value, and target slices share `head` instead of being
/// copied.
///
/// # Errors
///
/// Returns the same framing/parsing errors as
/// [`parse_response_head_bytes`]. The input is assumed to have been delimited
/// by [`find_head_end`] or [`HeadEndScanner`].
pub fn parse_request_head_bytes(head: Bytes, limits: &Limits) -> Result<(RequestHead, usize), Error> {
    let bytes = &head[..];
    let mut pos = 0usize;
    let mut method = Method::GET;
    let mut target = Uri::default();
    let mut version = Version::HTTP_11;
    let mut have_start = false;
    let mut headers = HeaderMap::with_capacity(16);
    let mut header_count = 0usize;

    loop {
        let Some(relative) = memchr::memchr(b'\n', &bytes[pos..]) else {
            return Err(Error::Incomplete);
        };
        let newline = pos + relative;
        let had_cr = newline > pos && bytes[newline - 1] == b'\r';
        if limits.require_crlf && !had_cr {
            return Err(Error::BadHeader("bare LF is not accepted".into()));
        }
        let line_end = if had_cr { newline - 1 } else { newline };
        let line = &bytes[pos..line_end];
        if line.is_empty() {
            if !have_start {
                return Err(Error::BadStatusLine("missing start line".into()));
            }
            let consumed = newline + 1;
            if consumed > limits.max_header_bytes {
                return Err(Error::HeaderTooLarge {
                    limit: limits.max_header_bytes,
                });
            }
            let (body, keep_alive) = request_framing(version, &headers)?;
            return Ok((
                RequestHead {
                    method,
                    target,
                    version,
                    headers,
                    body,
                    keep_alive,
                },
                consumed,
            ));
        }
        if line_end - pos > limits.max_header_line {
            return Err(Error::HeaderTooLarge {
                limit: limits.max_header_line,
            });
        }
        if !have_start {
            if line.len() > limits.max_start_line {
                return Err(Error::HeaderTooLarge {
                    limit: limits.max_start_line,
                });
            }
            if line
                .iter()
                .any(|byte| (*byte < 0x20 && *byte != b'\t') || *byte == 0x7f)
            {
                return Err(Error::BadStatusLine("control character in request line".into()));
            }
            let text =
                std::str::from_utf8(line).map_err(|_| Error::BadStatusLine("request line is not UTF-8".into()))?;
            let method_end = text
                .find(' ')
                .ok_or_else(|| Error::BadStatusLine("missing request target".into()))?;
            if method_end == 0 || !text[..method_end].bytes().all(is_token_byte) {
                return Err(Error::BadStatusLine("invalid method".into()));
            }
            let method_bytes = &bytes[pos..pos + method_end];
            method = Method::from_bytes(method_bytes).map_err(|_| Error::BadStatusLine("invalid method".into()))?;
            let target_start = method_end + 1;
            let after_target = &text[target_start..];
            let target_end = after_target
                .find(' ')
                .map(|offset| target_start + offset)
                .unwrap_or(text.len());
            let version_text = text
                .get(target_end + 1..)
                .ok_or_else(|| Error::BadStatusLine("missing version".into()))?;
            version = parse_version(version_text)?;
            let target_bytes = head.slice(pos + target_start..pos + target_end);
            target = parse_request_target_owned(&method, target_bytes)?;
            have_start = true;
        } else {
            if header_count >= limits.max_headers {
                return Err(Error::TooManyHeaders {
                    limit: limits.max_headers,
                });
            }
            let (name, value) = parse_header_line_bytes(&head, pos, line_end)?;
            headers.try_append(name, value).map_err(|_| Error::TooManyHeaders {
                limit: limits.max_headers,
            })?;
            header_count += 1;
        }
        pos = newline + 1;
        if pos > limits.max_header_bytes {
            return Err(Error::HeaderTooLarge {
                limit: limits.max_header_bytes,
            });
        }
    }
}

/// Parses a complete response head from an owned buffer.
pub fn parse_response_head_bytes(
    head: Bytes,
    method: &Method,
    limits: &Limits,
) -> Result<(ResponseHead, usize), Error> {
    let bytes = &head[..];
    let mut pos = 0usize;
    let mut have_start = false;
    let mut start_line = "";
    let mut headers = HeaderMap::with_capacity(16);
    let mut header_count = 0usize;
    loop {
        let Some(relative) = memchr::memchr(b'\n', &bytes[pos..]) else {
            return Err(Error::Incomplete);
        };
        let newline = pos + relative;
        let had_cr = newline > pos && bytes[newline - 1] == b'\r';
        if limits.require_crlf && !had_cr {
            return Err(Error::BadHeader("bare LF is not accepted".into()));
        }
        let line_end = if had_cr { newline - 1 } else { newline };
        let line = &bytes[pos..line_end];
        if line.is_empty() {
            if !have_start {
                return Err(Error::BadStatusLine("missing status line".into()));
            }
            let consumed = newline + 1;
            if consumed > limits.max_header_bytes {
                return Err(Error::HeaderTooLarge {
                    limit: limits.max_header_bytes,
                });
            }
            let head = response_head(start_line, headers, method)?;
            return Ok((head, consumed));
        }
        if line_end - pos > limits.max_header_line {
            return Err(Error::HeaderTooLarge {
                limit: limits.max_header_line,
            });
        }
        if !have_start {
            if line.len() > limits.max_start_line {
                return Err(Error::HeaderTooLarge {
                    limit: limits.max_start_line,
                });
            }
            if line
                .iter()
                .any(|byte| (*byte < 0x20 && *byte != b'\t') || *byte == 0x7f)
            {
                return Err(Error::BadStatusLine("control character in status line".into()));
            }
            start_line =
                std::str::from_utf8(line).map_err(|_| Error::BadStatusLine("status line is not UTF-8".into()))?;
            have_start = true;
        } else {
            if header_count >= limits.max_headers {
                return Err(Error::TooManyHeaders {
                    limit: limits.max_headers,
                });
            }
            let (name, value) = parse_header_line_bytes(&head, pos, line_end)?;
            headers.try_append(name, value).map_err(|_| Error::TooManyHeaders {
                limit: limits.max_headers,
            })?;
            header_count += 1;
        }
        pos = newline + 1;
        if pos > limits.max_header_bytes {
            return Err(Error::HeaderTooLarge {
                limit: limits.max_header_bytes,
            });
        }
    }
}

fn parse_request_target_owned(method: &Method, target: Bytes) -> Result<Uri, Error> {
    let text = std::str::from_utf8(&target).map_err(|_| Error::BadStatusLine("invalid request target".into()))?;
    if text.contains('#') {
        return Err(Error::BadStatusLine("request target contains a fragment".into()));
    }
    if method == Method::CONNECT {
        let uri = Uri::try_from(target).map_err(|_| Error::BadStatusLine("invalid request target".into()))?;
        if !uri.is_authority_form() || uri.authority().is_some_and(|authority| authority.contains('@')) {
            return Err(Error::BadStatusLine("CONNECT requires an authority-form target".into()));
        }
        return Ok(uri);
    }
    if text == "*" {
        return crate::http_types::uri::parse_path_and_query_bytes(target, method == Method::OPTIONS)
            .map_err(|_| Error::BadStatusLine("invalid request target".into()));
    }
    if text.starts_with('/') {
        return crate::http_types::uri::parse_path_and_query_bytes(target, false)
            .map_err(|_| Error::BadStatusLine("invalid request target".into()));
    }
    let uri = Uri::try_from(target).map_err(|_| Error::BadStatusLine("invalid request target".into()))?;
    if uri.scheme().is_none() || uri.authority().is_none() {
        return Err(Error::BadStatusLine("invalid absolute-form request target".into()));
    }
    if uri.authority().is_some_and(|authority| authority.contains('@')) {
        return Err(Error::BadStatusLine("request targets must not contain userinfo".into()));
    }
    Ok(uri)
}

fn parse_header_line_bytes(head: &Bytes, start: usize, end: usize) -> Result<(HeaderName, HeaderValue), Error> {
    let line = &head[start..end];
    if line.first().is_some_and(|byte| *byte == b' ' || *byte == b'\t') {
        return Err(Error::BadHeader("header folding is not accepted".into()));
    }
    let Some(colon) = line.iter().position(|byte| *byte == b':') else {
        return Err(Error::BadHeader("missing colon".into()));
    };
    if colon == 0 {
        return Err(Error::BadHeader("empty header name".into()));
    }
    let name = HeaderName::from_maybe_shared(head.slice(start..start + colon))
        .map_err(|_| Error::BadHeader("invalid header name".into()))?;
    let mut value_start = start + colon + 1;
    let mut value_end = end;
    while value_start < value_end && matches!(head[value_start], b' ' | b'\t') {
        value_start += 1;
    }
    while value_end > value_start && matches!(head[value_end - 1], b' ' | b'\t') {
        value_end -= 1;
    }
    let value = HeaderValue::from_maybe_shared(head.slice(value_start..value_end))
        .map_err(|_| Error::BadHeader("invalid header value".into()))?;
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

    fn request(data: &[u8], limits: &Limits) -> Result<RequestHead, Error> {
        parse_request_head_bytes(Bytes::copy_from_slice(data), limits).map(|(head, _)| head)
    }

    fn response(data: &[u8], method: &Method, limits: &Limits) -> Result<ResponseHead, Error> {
        parse_response_head_bytes(Bytes::copy_from_slice(data), method, limits).map(|(head, _)| head)
    }

    #[test]
    fn parses_simple_response() {
        let (head, consumed) = parse_response_head_bytes(
            Bytes::from_static(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: text/plain\r\n\r\nhello"),
            &Method::GET,
            &Limits::default(),
        )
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
        let head = response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
            &Method::HEAD,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(head.body, BodyLength::None);
    }

    #[test]
    fn chunked_framing() {
        let head = response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
            &Method::GET,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(head.body, BodyLength::Chunked);
        assert!(head.keep_alive);
    }

    #[test]
    fn close_delimited_is_not_reusable() {
        let head = response(b"HTTP/1.1 200 OK\r\n\r\n", &Method::GET, &Limits::default()).unwrap();
        assert_eq!(head.body, BodyLength::CloseDelimited);
        assert!(!head.keep_alive);
    }

    #[test]
    fn rejects_folding() {
        assert!(matches!(
            response(b"HTTP/1.1 200 OK\r\nX-A: one\r\n two\r\n\r\n", &Method::GET, &Limits::default()),
            Err(Error::BadHeader(_))
        ));
    }

    #[test]
    fn rejects_conflicting_content_length() {
        assert!(matches!(
            response(
                b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
                &Method::GET,
                &Limits::default()
            ),
            Err(Error::BadFraming(_))
        ));
    }

    #[test]
    fn invalid_version_text_is_sanitized() {
        let error = response("HTTP/\u{202e}9 200 OK\r\n\r\n".as_bytes(), &Method::GET, &Limits::default()).unwrap_err();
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
            response(
                b"HTTP/1.1 200 OK\r\nX-A: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n\r\n",
                &Method::GET,
                &limits
            ),
            Err(Error::HeaderTooLarge { .. })
        ));
    }

    #[test]
    fn parses_request_head() {
        let head = request(
            b"POST /submit HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nhello",
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(head.method, Method::POST);
        assert_eq!(head.target.path(), "/submit");
        assert_eq!(head.body, BodyLength::Fixed(5));
    }

    #[test]
    fn accepts_valid_request_heads() {
        let cases: &[&[u8]] = &[
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
            b"POST /a?b=1 HTTP/1.0\r\nHost: example.com\r\nContent-Length: 5\r\n\r\nhello",
            b"OPTIONS * HTTP/1.1\r\nHost: example.com\r\n\r\n",
            b"GET http://example.com/a HTTP/1.1\r\nHost: example.com\r\n\r\n",
            b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n",
            b"GET //foo/admin HTTP/1.1\r\nHost: foo\r\nX-Empty:\r\n\r\n",
        ];
        for case in cases {
            request(case, &Limits::default()).unwrap_or_else(|error| panic!("{case:?}: {error}"));
        }
    }

    #[test]
    fn owned_request_parser_rejects_malformed_heads() {
        let cases: &[&[u8]] = &[
            b"GET  / HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET /  HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET /a#b HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET foo HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET * HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET / HTTP/1.1\r\nBad Header: x\r\n\r\n",
            b"GET / HTTP/1.1\r\nFolded: a\r\n b\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: x\r\n",
        ];
        for case in cases {
            assert!(request(case, &Limits::default()).is_err(), "accepted {case:?}");
        }
    }

    #[test]
    fn accepts_valid_response_heads() {
        let cases: &[&[u8]] = &[
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.0 404 Not Found\r\nSet-Cookie: a=b\r\nSet-Cookie: c=d\r\n\r\n",
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n",
        ];
        for case in cases {
            response(case, &Method::GET, &Limits::default()).unwrap_or_else(|error| panic!("{case:?}: {error}"));
        }
    }

    #[test]
    fn owned_head_parser_preserves_field_value_bytes() {
        let head = Bytes::from_static(
            b"GET / HTTP/1.1\r\nX-Mixed:  a\tb \r\nX-Empty:\r\nX-Upper: Value\r\nX-Obs: \xff\r\n\r\n",
        );
        let (parsed, _) = parse_request_head_bytes(head, &Limits::default()).unwrap();
        assert_eq!(parsed.headers.get("x-mixed").unwrap().as_bytes(), b"a\tb");
        assert_eq!(parsed.headers.get("x-empty").unwrap().as_bytes(), b"");
        assert_eq!(parsed.headers.get("x-upper").unwrap().as_bytes(), b"Value");
        assert_eq!(parsed.headers.get("x-obs").unwrap().as_bytes(), b"\xff");
    }

    #[test]
    fn owned_request_parser_rejects_userinfo() {
        for case in [
            &b"GET http://user@example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n"[..],
            &b"CONNECT user@example.com:443 HTTP/1.1\r\nHost: example.com\r\n\r\n"[..],
        ] {
            assert!(request(case, &Limits::default()).is_err(), "accepted {case:?}");
        }
    }

    #[test]
    fn owned_head_parser_stops_at_the_head_terminator() {
        let bytes = Bytes::from_static(b"GET / HTTP/1.1\r\nHost: x\r\n\r\nBODY");
        let (head, consumed) = parse_request_head_bytes(bytes.clone(), &Limits::default()).unwrap();
        assert_eq!(consumed, bytes.len() - 4);
        assert_eq!(head.headers.get("host").unwrap(), "x");
        assert_eq!(&bytes[consumed..], b"BODY");
    }

    #[test]
    fn find_head_end_handles_crlf_and_bare_lf() {
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n\r\nrest", 1024, true).unwrap(), Some(18));
        assert_eq!(find_head_end(b"GET / HTTP/1.1\n\nrest", 1024, false).unwrap(), Some(16));
        assert!(find_head_end(b"GET / HTTP/1.1\n\nrest", 16, true).is_err());
        assert_eq!(find_head_end(b"GET / HTTP/1.1\r\n", 1024, true).unwrap(), None);
    }

    #[test]
    fn head_end_scanner_matches_the_one_shot_search() {
        let head = b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Test: yes\r\n\r\nBODY";
        let expected = find_head_end(head, 4096, true).unwrap();
        assert_eq!(expected, Some(head.len() - 4));

        // Feeding one byte at a time must find the same boundary.
        let mut scanner = HeadEndScanner::new();
        let mut found = None;
        for end in 1..=head.len() {
            if let Some(length) = scanner.scan(&head[..end], 4096, true).unwrap() {
                found = Some((length, end));
                break;
            }
        }
        assert_eq!(found, Some((head.len() - 4, head.len() - 4)));

        // Chunked feeding with a boundary-splitting terminator.
        let mut scanner = HeadEndScanner::new();
        assert_eq!(scanner.scan(b"GET / HTTP/1.1\r\nHost: x\r", 4096, true).unwrap(), None);
        assert_eq!(
            scanner
                .scan(b"GET / HTTP/1.1\r\nHost: x\r\n\r\nrest", 4096, true)
                .unwrap(),
            Some(27)
        );
    }

    #[test]
    fn head_end_scanner_rejects_bare_lf_across_chunks() {
        let mut scanner = HeadEndScanner::new();
        assert_eq!(scanner.scan(b"GET / HTTP/1.1\r", 4096, true).unwrap(), None);
        assert!(matches!(
            scanner.scan(b"GET / HTTP/1.1\r\nHost: x\n", 4096, true),
            Err(Error::BadHeader(_))
        ));
    }

    #[test]
    fn head_end_scanner_tolerates_a_shrunk_buffer() {
        let mut scanner = HeadEndScanner::new();
        assert_eq!(
            scanner.scan(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n", 4096, true).unwrap(),
            Some(27)
        );
        scanner.reset();
        assert_eq!(scanner.scan(b"GET /", 4096, true).unwrap(), None);
    }

    #[test]
    fn head_end_scanner_enforces_the_limit() {
        let mut scanner = HeadEndScanner::new();
        assert!(matches!(
            scanner.scan(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n", 16, true),
            Err(Error::HeaderTooLarge {
                limit: 16
            })
        ));
        let mut scanner = HeadEndScanner::new();
        assert!(matches!(
            scanner.scan(b"GET / HTTP/1.1\r\nHost: example.com", 16, true),
            Err(Error::HeaderTooLarge {
                limit: 16
            })
        ));
    }

    #[test]
    fn incremental_scanner_is_allocation_free() {
        const HEADERS: usize = 100;
        let mut bytes = Vec::with_capacity(16 * 1024);
        bytes.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
        for index in 0..HEADERS {
            bytes.extend_from_slice(format!("x-header-{index}: value\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");

        // Scanning a head one byte at a time must not allocate.
        let (consumed, counters) = alloc_counter::measure(|| {
            let mut scanner = HeadEndScanner::new();
            let mut found = None;
            for end in 1..=bytes.len() {
                if let Some(length) = scanner.scan(&bytes[..end], bytes.len(), true).unwrap() {
                    found = Some(length);
                    break;
                }
            }
            found.expect("head did not complete")
        });
        assert_eq!(consumed, bytes.len());
        assert_eq!(counters.calls, 0, "incremental scanning allocated {} times", counters.calls);

        // Parsing the complete head builds the header map once.
        let (parsed, counters) =
            alloc_counter::measure(|| parse_response_head_bytes(Bytes::from(bytes), &Method::GET, &Limits::default()));
        assert!(parsed.is_ok());
        assert!(
            counters.calls < (HEADERS * 2 + 32) as u64,
            "head parsing allocated {} times",
            counters.calls
        );
    }
}
