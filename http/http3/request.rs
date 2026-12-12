//! HTTP/3 request header construction and response validation.

use url::Url;

use super::Http3Error;
use crate::http_types::{
    HeaderMap, HeaderName, HeaderValue,
    header::{CONTENT_LENGTH, HOST},
};

/// The maximum number of response headers accepted over HTTP/3.
const MAX_RESPONSE_HEADERS: usize = 1024;

const FORBIDDEN: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "te",
];

/// Request fields that must be removed. `TE: trailers` is allowed by RFC 9114.
const FORBIDDEN_REQUEST: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
];

/// Returns `true` when the request supplies a `Host` header that differs from
/// the URL authority.
///
/// HTTP/3 derives `:authority` from the URI. Silently ignoring a `Host`
/// override would change request routing, so such requests stay on TCP.
pub(crate) fn host_override_conflicts(url: &Url, headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(HOST).iter();
    let Some(value) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return true;
    }
    let Ok(value) = value.to_str() else {
        return true;
    };
    let authority = crate::connector::authority_of(url);
    !value.eq_ignore_ascii_case(&authority)
}

/// Produces the HTTP/3 request headers.
///
/// Connection-specific fields are removed, `Host` is dropped (HTTP/3 derives
/// `:authority` from the URI), and `Content-Length` is replaced with the actual
/// body length to prevent a mismatch from desynchronizing an intermediary.
pub(crate) fn prepare_headers(mut headers: HeaderMap, body_len: Option<u64>) -> Result<HeaderMap, Http3Error> {
    for name in FORBIDDEN_REQUEST {
        headers.remove(*name);
    }
    headers.remove(HOST);
    headers.remove(CONTENT_LENGTH);
    // HTTP/3 has no 100-continue interlock in this client; the body is sent
    // immediately after HEADERS.
    headers.remove("expect");
    if let Some(body_len) = body_len
        && body_len > 0
    {
        headers
            .try_insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&body_len.to_string()).expect("body length is a valid header value"),
            )
            .map_err(|_| Http3Error::InvalidResponse("too many request headers".into()))?;
    }
    Ok(headers)
}

/// Validates a decoded HTTP/3 response header section.
///
/// Returns the declared `Content-Length`, if the response carries one.
pub(crate) fn validate_response(
    response: &crate::http_types::response::Parts,
    max_section_size: usize,
) -> Result<Option<u64>, Http3Error> {
    let headers = &response.headers;
    if headers.len() > MAX_RESPONSE_HEADERS {
        return Err(Http3Error::HeaderTooLarge {
            size: headers.len(),
            max: MAX_RESPONSE_HEADERS,
        });
    }

    let mut decoded_size = 0usize;
    for (name, value) in headers {
        decoded_size = decoded_size
            .saturating_add(name.as_str().len())
            .saturating_add(value.as_bytes().len())
            .saturating_add(32);
        if decoded_size > max_section_size {
            return Err(Http3Error::HeaderTooLarge {
                size: decoded_size,
                max: max_section_size,
            });
        }
        if FORBIDDEN
            .iter()
            .any(|forbidden| name.as_str().eq_ignore_ascii_case(forbidden))
        {
            return Err(Http3Error::InvalidResponse(format!(
                "the response contains the connection-specific `{name}` header"
            )));
        }
    }

    let mut content_length = None;
    for value in headers.get_all(CONTENT_LENGTH).iter() {
        let value = value
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| Http3Error::InvalidResponse("invalid Content-Length".into()))?;
        match content_length {
            Some(existing) if existing != value => {
                return Err(Http3Error::InvalidResponse("conflicting Content-Length headers".into()));
            }
            _ => content_length = Some(value),
        }
    }

    Ok(content_length)
}

/// Returns `true` when a response is defined as never having content, even if a
/// `Content-Length` field is present.
pub(crate) fn response_has_no_body(method: &crate::http_types::Method, status: crate::http_types::StatusCode) -> bool {
    method == crate::http_types::Method::HEAD
        || status.is_informational()
        || status == crate::http_types::StatusCode::NO_CONTENT
        || status == crate::http_types::StatusCode::NOT_MODIFIED
}

/// Adds the `Alt-Used` header for an Alt-Svc connection.
pub(crate) fn set_alt_used(headers: &mut HeaderMap, value: &str) {
    let Ok(value) = HeaderValue::from_str(value) else {
        return;
    };
    let _ = headers.try_insert(HeaderName::from_static("alt-used"), value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_types::{HeaderValue, Method, StatusCode};

    #[test]
    fn drops_connection_specific_headers_and_sets_length() {
        let mut headers = HeaderMap::new();
        headers.insert("connection", HeaderValue::from_static("close"));
        headers.insert("transfer-encoding", HeaderValue::from_static("chunked"));
        headers.insert("host", HeaderValue::from_static("other.example"));
        headers.insert("content-length", HeaderValue::from_static("999"));
        headers.insert("x-test", HeaderValue::from_static("ok"));

        let out = prepare_headers(headers, Some(5)).unwrap();
        assert!(!out.contains_key("connection"));
        assert!(!out.contains_key("transfer-encoding"));
        assert!(!out.contains_key("host"));
        assert_eq!(out.get("content-length").unwrap(), "5");
        assert_eq!(out.get("x-test").unwrap(), "ok");
    }

    #[test]
    fn rejects_plus_content_length() {
        let response = crate::http_types::Response::builder()
            .status(StatusCode::OK)
            .header("content-length", "+5")
            .body(())
            .unwrap();
        assert!(validate_response(&response.into_parts().0, 64 * 1024).is_err());
    }

    #[test]
    fn rejects_conflicting_content_lengths() {
        let mut headers = HeaderMap::new();
        headers.append("content-length", HeaderValue::from_static("1"));
        headers.append("content-length", HeaderValue::from_static("2"));
        let response = crate::http_types::Response::builder()
            .status(StatusCode::OK)
            .body(())
            .unwrap();
        let mut response = response;
        *response.headers_mut() = headers;
        assert!(validate_response(&response.into_parts().0, 64 * 1024).is_err());
    }

    #[test]
    fn rejects_connection_header() {
        let response = crate::http_types::Response::builder()
            .status(StatusCode::OK)
            .header("connection", "close")
            .body(())
            .unwrap();
        assert!(validate_response(&response.into_parts().0, 64 * 1024).is_err());
    }

    #[test]
    fn detects_host_override() {
        let url = Url::parse("https://example.com/path").unwrap();
        let mut headers = HeaderMap::new();
        assert!(!host_override_conflicts(&url, &headers));
        headers.insert("host", HeaderValue::from_static("other.example"));
        assert!(host_override_conflicts(&url, &headers));
        headers.insert("host", HeaderValue::from_static("example.com"));
        assert!(!host_override_conflicts(&url, &headers));
    }

    #[test]
    fn detects_ipv6_host_override_without_double_brackets() {
        let url = Url::parse("https://[2001:db8::1]:8443/").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("[2001:db8::1]:8443"));
        assert!(!host_override_conflicts(&url, &headers));
        headers.insert("host", HeaderValue::from_static("other.example"));
        assert!(host_override_conflicts(&url, &headers));
    }

    #[test]
    fn no_body_statuses() {
        assert!(response_has_no_body(&Method::HEAD, StatusCode::OK));
        assert!(response_has_no_body(&Method::GET, StatusCode::NO_CONTENT));
        assert!(response_has_no_body(&Method::GET, StatusCode::NOT_MODIFIED));
        assert!(!response_has_no_body(&Method::GET, StatusCode::OK));
    }
}
