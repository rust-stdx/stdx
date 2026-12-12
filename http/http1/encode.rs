//! HTTP/1.1 request encoding.
//!
//! The encoder has two modes:
//!
//! * [`RequestFraming::Normalize`] owns the framing headers. It writes exactly
//!   one `Host`, sets `Content-Length` from the actual body, and strips
//!   `Transfer-Encoding` and `Expect`.
//! * [`RequestFraming::Verbatim`] writes every header and the body exactly as
//!   supplied. This is intended for server-correctness and smuggling tests;
//!   the high-level client must not reuse the connection after such a request.

#[cfg(test)]
use bytes::Bytes;
use bytes::BytesMut;

use super::Error;
use crate::http_types::{HeaderMap, Method, Version, header};

/// How request framing headers are handled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RequestFraming {
    /// The library owns `Host`, `Content-Length`, `Transfer-Encoding`, and
    /// `Expect`.
    #[default]
    Normalize,
    /// Write the caller's headers and body exactly as supplied.
    Verbatim,
}

/// Encodes a complete buffered HTTP/1.1 request into `out`.
///
/// `authority` is the request authority (`host` or `host:port`) used when
/// `Normalize` needs to add a `Host` header.
///
/// This copies a replayable body into `out` and returns an error for streaming
/// bodies. Connection drivers that already own the body should use
/// [`encode_request_head`] and write the body separately.
pub fn encode_request(
    request: &crate::Request,
    authority: &str,
    framing: RequestFraming,
    out: &mut BytesMut,
) -> Result<(), Error> {
    encode_request_head(request, authority, framing, out)?;
    let body = request
        .body()
        .as_bytes()
        .ok_or_else(|| Error::UnsupportedFraming("streaming request bodies must use the connection driver".into()))?;
    out.extend_from_slice(body);
    Ok(())
}

/// Encodes only the request line and headers, without the body.
///
/// The connection driver writes the body separately so large uploads are not
/// copied into the head buffer.
pub fn encode_request_head(
    request: &crate::Request,
    authority: &str,
    framing: RequestFraming,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let version = match request.version() {
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        other => {
            return Err(Error::UnsupportedFraming(format!(
                "cannot encode version {other:?} as HTTP/1.1"
            )));
        }
    };
    if framing == RequestFraming::Verbatim && request.body().len().is_none() {
        return Err(Error::UnsupportedFraming(
            "verbatim framing requires a known request body length".into(),
        ));
    }

    out.extend_from_slice(request.method().as_str().as_bytes());
    out.extend_from_slice(b" ");
    write_request_target(out, request, authority)?;
    out.extend_from_slice(b" ");
    out.extend_from_slice(version.as_bytes());
    out.extend_from_slice(b"\r\n");

    match framing {
        RequestFraming::Normalize => {
            encode_normalized_headers(request.headers(), authority, request.method(), request.body().len(), out)?
        }
        RequestFraming::Verbatim => {
            for (name, value) in request.headers() {
                write_header(out, name.as_str().as_bytes(), value.as_bytes());
            }
        }
    }
    out.extend_from_slice(b"\r\n");
    Ok(())
}

fn encode_normalized_headers(
    headers: &HeaderMap,
    authority: &str,
    method: &Method,
    body_len: Option<u64>,
    out: &mut BytesMut,
) -> Result<(), Error> {
    let mut host_values = headers.get_all(header::HOST).iter();
    let host = match host_values.next() {
        Some(value) => {
            if host_values.next().is_some() {
                return Err(Error::BadFraming("multiple Host headers".into()));
            }
            Some(value)
        }
        None => {
            if authority.is_empty() {
                return Err(Error::BadFraming("request has no authority".into()));
            }
            out.extend_from_slice(b"host: ");
            out.extend_from_slice(authority.as_bytes());
            out.extend_from_slice(b"\r\n");
            None
        }
    };
    if let Some(host) = host {
        write_header(out, b"host", host.as_bytes());
    }

    for (name, value) in headers {
        if matches!(name.as_str(), "host" | "content-length" | "transfer-encoding" | "expect") {
            continue;
        }
        write_header(out, name.as_str().as_bytes(), value.as_bytes());
    }

    match body_len {
        Some(body_len) if body_len > 0 || method_has_body_semantics(method) => {
            out.extend_from_slice(b"content-length: ");
            out.extend_from_slice(body_len.to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        Some(_) => {}
        None => {
            out.extend_from_slice(b"transfer-encoding: chunked\r\n");
        }
    }
    Ok(())
}

fn method_has_body_semantics(method: &Method) -> bool {
    method == Method::POST || method == Method::PUT || method == Method::PATCH || method == Method::QUERY
}

fn write_request_target(out: &mut BytesMut, request: &crate::Request, authority: &str) -> Result<(), Error> {
    if request.method() == Method::CONNECT {
        if let Some(authority) = request.uri().authority() {
            out.extend_from_slice(authority.as_bytes());
            return Ok(());
        }
        if !authority.is_empty() {
            out.extend_from_slice(authority.as_bytes());
            return Ok(());
        }
        return Err(Error::BadFraming("CONNECT request has no authority".into()));
    }
    if let Some(path) = request.uri().path_and_query() {
        out.extend_from_slice(path.as_bytes());
    } else {
        out.extend_from_slice(b"/");
    }
    Ok(())
}

/// Writes `{:x}\r\n` into `out` and returns the used length.
pub(crate) fn encode_chunk_size(mut len: usize, out: &mut [u8; 20]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut digits = [0u8; 16];
    let mut index = digits.len();
    loop {
        index -= 1;
        digits[index] = HEX[len & 0xf];
        len >>= 4;
        if len == 0 {
            break;
        }
    }
    let count = digits.len() - index;
    out[..count].copy_from_slice(&digits[index..]);
    out[count] = b'\r';
    out[count + 1] = b'\n';
    count + 2
}

fn write_header(out: &mut BytesMut, name: &[u8], value: &[u8]) {
    out.extend_from_slice(name);
    out.extend_from_slice(b": ");
    out.extend_from_slice(value);
    out.extend_from_slice(b"\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_types::Request;

    fn request(method: Method, body: &'static str) -> Request {
        Request::builder()
            .method(method)
            .uri("/path?q=1")
            .body(Bytes::from_static(body.as_bytes()))
            .unwrap()
    }

    #[test]
    fn normalizes_host_and_content_length() {
        let request = request(Method::POST, "hello");
        let mut out = BytesMut::new();
        encode_request(&request, "example.com", RequestFraming::Normalize, &mut out).unwrap();
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(text.starts_with("POST /path?q=1 HTTP/1.1\r\n"));
        assert!(text.contains("host: example.com\r\n"));
        assert!(text.contains("content-length: 5\r\n"));
        assert!(text.ends_with("\r\n\r\nhello"));
    }

    #[test]
    fn strips_transfer_encoding_and_expect() {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/")
            .header("transfer-encoding", "chunked")
            .header("expect", "100-continue")
            .header("content-length", "99")
            .body(Bytes::from_static(b"abc"))
            .unwrap();
        let mut out = BytesMut::new();
        encode_request(&request, "example.com", RequestFraming::Normalize, &mut out).unwrap();
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(!text.contains("transfer-encoding"));
        assert!(!text.contains("expect"));
        assert!(text.contains("content-length: 3\r\n"));
    }

    #[test]
    fn verbatim_preserves_malformed_framing() {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/")
            .header("content-length", "99")
            .header("transfer-encoding", "chunked")
            .body(Bytes::from_static(b"abc"))
            .unwrap();
        let mut out = BytesMut::new();
        encode_request(&request, "example.com", RequestFraming::Verbatim, &mut out).unwrap();
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(text.contains("content-length: 99\r\n"));
        assert!(text.contains("transfer-encoding: chunked\r\n"));
        assert!(text.ends_with("\r\n\r\nabc"));
        assert!(!text.contains("host:"));
    }

    #[test]
    fn rejects_multiple_host_headers() {
        let mut headers = HeaderMap::new();
        headers.append(header::HOST, "a.example".parse().unwrap());
        headers.append(header::HOST, "b.example".parse().unwrap());
        let request = Request::builder()
            .method(Method::GET)
            .uri("/")
            .body(Bytes::new())
            .unwrap();
        let mut request = request;
        *request.headers_mut() = headers;
        let mut out = BytesMut::new();
        assert!(matches!(
            encode_request(&request, "example.com", RequestFraming::Normalize, &mut out),
            Err(Error::BadFraming(_))
        ));
    }

    #[test]
    fn empty_post_gets_zero_content_length() {
        let request = request(Method::POST, "");
        let mut out = BytesMut::new();
        encode_request(&request, "example.com", RequestFraming::Normalize, &mut out).unwrap();
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(text.contains("content-length: 0\r\n"));
    }

    #[test]
    fn chunk_size_lines_are_strict_hex() {
        let mut buf = [0u8; 20];
        for (value, expected) in [(0usize, "0\r\n"), (5, "5\r\n"), (255, "ff\r\n"), (65536, "10000\r\n")] {
            let len = encode_chunk_size(value, &mut buf);
            assert_eq!(&buf[..len], expected.as_bytes());
        }
    }

    #[test]
    fn head_encoding_does_not_copy_a_large_body() {
        let body = Bytes::from(vec![b'x'; 4 * 1024 * 1024]);
        let request = Request::builder()
            .method(Method::POST)
            .uri("/upload")
            .body(body)
            .unwrap();
        let mut out = BytesMut::new();
        let ((), counters) = alloc_counter::measure(|| {
            encode_request_head(&request, "example.com", RequestFraming::Normalize, &mut out).unwrap();
        });
        assert!(
            counters.bytes < 16 * 1024,
            "encoding the head allocated {} bytes",
            counters.bytes
        );
        assert!(out.len() < 1024);
    }
}
