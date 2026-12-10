//! Conformance and allocation tests for the in-tree HTTP message types.

use std::time::Duration;

use alloc_counter::counters;
use bytes::Bytes;
use http::{
    Extensions, HeaderMap, HeaderName, HeaderValue, Method, Request, RequestBody, Response, StatusCode, Uri, Version,
    header,
    message::{RequestParts, ResponseParts},
};

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap()
}

#[test]
fn method_standard_extension_and_invalid() {
    for (bytes, method) in [
        (b"GET".as_slice(), Method::GET),
        (b"POST".as_slice(), Method::POST),
        (b"CONNECT".as_slice(), Method::CONNECT),
    ] {
        assert_eq!(Method::from_bytes(bytes).unwrap(), method);
        assert_eq!(method.as_str(), std::str::from_utf8(bytes).unwrap());
    }

    let extension = Method::from_bytes(b"X-Custom").unwrap();
    assert_eq!(extension.as_str(), "X-Custom");
    assert_ne!(extension, Method::GET);

    for invalid in [
        b"".as_slice(),
        b"GE T".as_slice(),
        b"bad\r\n".as_slice(),
        b"\xff".as_slice(),
    ] {
        assert!(Method::from_bytes(invalid).is_err());
    }
}

#[test]
fn status_code_categories_and_formatting() {
    assert!(StatusCode::CONTINUE.is_informational());
    assert!(StatusCode::OK.is_success());
    assert!(StatusCode::FOUND.is_redirection());
    assert!(StatusCode::BAD_REQUEST.is_client_error());
    assert!(StatusCode::INTERNAL_SERVER_ERROR.is_server_error());
    assert_eq!(StatusCode::from_u16(100).unwrap(), StatusCode::CONTINUE);
    assert_eq!(StatusCode::from_u16(999).unwrap().as_u16(), 999);
    assert!(StatusCode::from_u16(99).is_err());
    assert!(StatusCode::from_u16(1000).is_err());
    assert_eq!(StatusCode::OK.to_string(), "200 OK");
    assert_eq!(format!("{:?}", StatusCode::OK), "200");
    assert_eq!(StatusCode::from_u16(799).unwrap().to_string(), "799 <unknown status code>");
}

#[test]
fn version_formatting_and_ordering() {
    assert_eq!(format!("{:?}", Version::HTTP_11), "HTTP/1.1");
    assert_eq!(format!("{:?}", Version::HTTP_2), "HTTP/2.0");
    assert_eq!(format!("{:?}", Version::HTTP_3), "HTTP/3.0");
    assert!(Version::HTTP_10 < Version::HTTP_11);
}

#[test]
fn header_names_are_lowercase_and_validated() {
    assert_eq!(HeaderName::from_bytes(b"Content-Length").unwrap(), header::CONTENT_LENGTH);
    assert_eq!(HeaderName::from_bytes(b"x-custom").unwrap().as_str(), "x-custom");
    for invalid in [
        b"".as_slice(),
        b"bad name".as_slice(),
        b"bad:name".as_slice(),
        b"bad\r\n".as_slice(),
        b"bad\xff".as_slice(),
    ] {
        assert!(HeaderName::from_bytes(invalid).is_err(), "{invalid:?}");
    }
    assert_eq!(HeaderName::try_from(String::from("HOST")).unwrap(), header::HOST);
}

#[test]
fn header_values_follow_wire_rules() {
    assert!(HeaderValue::from_static("value\twith-tab").to_str().is_ok());
    assert!(HeaderValue::from_str("value\twith-tab").is_ok());
    for invalid in ["value\n", "value\r", "value\0", "value\u{7f}", "héllo"] {
        assert!(HeaderValue::from_str(invalid).is_err(), "{invalid:?}");
    }
    assert!(HeaderValue::from_bytes(&[0x80, 0xff]).is_ok());
    assert!(HeaderValue::from_bytes(&[0x7f]).is_err());
    assert!(HeaderValue::from_bytes(&[0x00]).is_err());
    assert!(HeaderValue::from_bytes(&[0x80]).unwrap().to_str().is_err());
    assert_eq!(HeaderValue::from_static("value"), "value");
    assert_eq!(HeaderValue::from_static("value"), String::from("value"));
}

#[test]
fn maybe_shared_header_value_is_zero_copy() {
    let bytes = Bytes::from_static(b"a-reused-buffer");
    let value = HeaderValue::from_maybe_shared(bytes.clone()).unwrap();
    assert_eq!(bytes.as_ptr(), value.as_bytes().as_ptr());
}

#[test]
fn header_map_operations() {
    let mut map = HeaderMap::new();
    assert!(map.is_empty());
    assert_eq!(map.insert(header::HOST, header_value("a.example")), None);
    assert_eq!(map.get("Host"), Some(&header_value("a.example")));
    assert!(map.contains_key(header::HOST));

    map.append(header::SET_COOKIE, header_value("a=1"));
    map.append(header::SET_COOKIE, header_value("b=2"));
    let values: Vec<_> = map
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.as_bytes())
        .collect();
    assert_eq!(values, vec![b"a=1".as_slice(), b"b=2".as_slice()]);

    assert_eq!(
        map.keys().map(HeaderName::as_str).collect::<Vec<_>>(),
        vec!["host", "set-cookie"]
    );
    assert_eq!(map.values().count(), 3);
    assert_eq!(map.iter().count(), 3);

    assert_eq!(map.remove(header::SET_COOKIE), Some(header_value("a=1")));
    assert!(!map.contains_key(header::SET_COOKIE));
    map.clear();
    assert!(map.is_empty());
}

#[test]
fn header_map_clone_is_independent() {
    let mut map = HeaderMap::new();
    map.append(header::HOST, header_value("a"));
    let mut clone = map.clone();
    clone.append(header::HOST, header_value("b"));
    assert_eq!(map.get_all(header::HOST).len(), 1);
    assert_eq!(clone.get_all(header::HOST).len(), 2);
}

#[test]
fn uri_forms_and_accessors() {
    let origin = Uri::try_from("/items?q=1").unwrap();
    assert_eq!(origin.path(), "/items");
    assert_eq!(origin.query(), Some("q=1"));
    assert_eq!(origin.path_and_query(), Some("/items?q=1"));
    assert_eq!(origin.scheme(), None);
    assert_eq!(origin.authority(), None);

    let absolute = Uri::try_from("https://user:pass@example.com:8443/a/b?x=1#frag").unwrap();
    assert_eq!(absolute.scheme(), Some("https"));
    assert_eq!(absolute.authority(), Some("user:pass@example.com:8443"));
    assert_eq!(absolute.path(), "/a/b");
    assert_eq!(absolute.query(), Some("x=1"));
    assert_eq!(absolute.path_and_query(), Some("/a/b?x=1"));

    let empty_path = Uri::try_from("https://example.com?q=1").unwrap();
    assert_eq!(empty_path.path(), "/");
    assert_eq!(empty_path.path_and_query(), Some("/?q=1"));

    let authority = Uri::try_from("example.com:443").unwrap();
    assert!(authority.is_authority_form());
    assert_eq!(authority.authority(), Some("example.com:443"));
    assert_eq!(authority.path(), "");
    assert_eq!(authority.path_and_query(), None);

    let asterisk = Uri::from_static("*");
    assert_eq!(asterisk.path(), "*");
    assert_eq!(asterisk.path_and_query(), Some("*"));
}

#[test]
fn uri_rejects_invalid_targets() {
    for invalid in [
        "",
        "has space",
        "/line\nfeed",
        "https://",
        "https://host:99999/",
        "/bad%2",
        "/bad%2g",
        "http://host:port/",
    ] {
        assert!(Uri::try_from(invalid).is_err(), "{invalid:?}");
    }
}

#[test]
fn uri_owns_a_single_buffer() {
    let owned = String::from("https://example.com/a?b=1");
    let before = counters();
    let uri = Uri::try_from(owned).unwrap();
    let after = counters();
    assert_eq!(after.calls - before.calls, 0, "owned URI input should not be copied");
    assert_eq!(uri.as_str(), "https://example.com/a?b=1");
}

#[test]
fn request_new_allocations() {
    let url = String::from("https://example.com/path?q=1");
    let before = counters();
    let request = Request::new(Method::GET, url).unwrap();
    let after = counters();
    assert_eq!(
        after.calls - before.calls,
        0,
        "owned URL should move into the URI and inline client options"
    );
    assert_eq!(request.url(), "https://example.com/path?q=1");
    assert_eq!(request.uri().path(), "/path");
    assert_eq!(request.uri().query(), Some("q=1"));

    let before = counters();
    let request = Request::new(Method::GET, "/path").unwrap();
    let after = counters();
    assert_eq!(
        after.calls - before.calls,
        1,
        "borrowed URL should require exactly one URI buffer"
    );
    assert_eq!(request.url(), "/path");
}

#[test]
fn request_new_rejects_invalid_urls() {
    assert!(Request::new(Method::GET, "not a url").is_err());
    assert!(Request::new(Method::GET, "").is_err());
}

#[test]
fn request_builder_and_parts_round_trip() {
    let request: Request = Request::builder()
        .method(Method::POST)
        .uri("/upload")
        .version(Version::HTTP_2)
        .header("content-type", "application/octet-stream")
        .header("x-test", "one")
        .header("x-test", "two")
        .body(Bytes::from_static(b"body"))
        .unwrap();
    assert_eq!(request.method(), Method::POST);
    assert_eq!(request.uri().path(), "/upload");
    assert_eq!(request.version(), Version::HTTP_2);
    assert_eq!(request.body().as_bytes().unwrap(), b"body");
    assert_eq!(request.headers().get_all("x-test").len(), 2);

    let (parts, body) = request.into_parts();
    assert_eq!(parts.method, Method::POST);
    assert_eq!(parts.uri.path(), "/upload");
    assert_eq!(body.as_bytes().unwrap(), b"body");
    let request = Request::from_parts(parts, body);
    assert_eq!(request.headers().get_all("x-test").len(), 2);

    let empty = Request::builder().body(Bytes::new()).unwrap();
    assert_eq!(empty.method(), Method::GET);
    assert_eq!(empty.uri().path(), "/");
    assert_eq!(empty.version(), Version::HTTP_11);
}

#[test]
fn request_builder_reports_invalid_input() {
    assert!(
        Request::builder()
            .method("bad method")
            .uri("/")
            .body(Bytes::new())
            .is_err()
    );
    assert!(
        Request::builder()
            .method(Method::GET)
            .uri("bad uri")
            .body(Bytes::new())
            .is_err()
    );
    assert!(
        Request::builder()
            .method(Method::GET)
            .uri("/")
            .header("bad name", "value")
            .body(Bytes::new())
            .is_err()
    );
    assert!(
        Request::builder()
            .method(Method::GET)
            .uri("/")
            .header("x-test", "bad\nvalue")
            .body(Bytes::new())
            .is_err()
    );
}

#[test]
fn response_builder_and_parts_round_trip() {
    let response: Response = Response::builder()
        .status(201)
        .version(Version::HTTP_2)
        .header("x-test", "one")
        .body(Bytes::from_static(b"body"))
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.body().as_bytes().unwrap(), b"body");

    let (parts, body) = response.into_parts();
    let response = Response::from_parts(parts, body);
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers().get("x-test"), Some(&header_value("one")));
}

#[test]
fn response_builder_rejects_invalid_status_and_headers() {
    assert!(Response::builder().status(99).body(()).is_err());
    assert!(Response::builder().status(1000).body(()).is_err());
    assert!(
        Response::builder()
            .status(200)
            .header("bad name", "x")
            .body(())
            .is_err()
    );
}

#[test]
fn extensions_are_typed_and_cloneable() {
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct First(u32);
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Second(&'static str);

    let mut extensions = Extensions::new();
    assert_eq!(extensions.insert(First(1)), None);
    assert_eq!(extensions.get::<First>(), Some(&First(1)));
    assert_eq!(extensions.insert(First(2)), Some(First(1)));
    extensions.get_mut::<First>().unwrap().0 = 3;
    assert_eq!(extensions.get::<First>(), Some(&First(3)));
    extensions.insert(Second("two"));

    let clone = extensions.clone();
    assert_eq!(clone.get::<First>(), Some(&First(3)));
    assert_eq!(clone.get::<Second>(), Some(&Second("two")));
    assert_eq!(extensions.remove::<First>(), Some(First(3)));
    assert!(extensions.get::<First>().is_none());
}

#[test]
fn message_types_are_send_and_sync() {
    fn assert_send<T: Send>() {}
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send::<Request>();
    assert_send::<Response>();
    assert_send_sync::<HeaderMap>();
    assert_send_sync::<HeaderName>();
    assert_send_sync::<HeaderValue>();
    assert_send_sync::<Uri>();
    assert_send_sync::<Extensions>();
    assert_send_sync::<RequestParts>();
    assert_send_sync::<ResponseParts>();
}

#[test]
fn request_debug_includes_the_body_length() {
    let request = Request::builder().body(Bytes::from_static(b"abc")).unwrap();
    let text = format!("{request:?}");
    assert!(text.contains("Request"));
    assert!(text.contains("body_len"));
}

#[test]
fn fluent_header_and_body_helpers() {
    let request = Request::new(Method::POST, "/upload")
        .unwrap()
        .header("x-one", "1")
        .with_headers([("x-two", "2"), ("x-three", "3")])
        .with_body("payload");
    assert_eq!(request.headers().get("x-one"), Some(&header_value("1")));
    assert_eq!(request.headers().get("x-two"), Some(&header_value("2")));
    assert_eq!(request.headers().get("x-three"), Some(&header_value("3")));
    assert_eq!(request.body().as_bytes().unwrap(), b"payload");
}

#[test]
fn uri_owned_inputs_match_borrowed_inputs() {
    let text = "https://example.com/a?b=1";
    let from_str = Uri::try_from(text).unwrap();
    let from_string = Uri::try_from(String::from(text)).unwrap();
    let from_bytes = Uri::try_from(Bytes::copy_from_slice(text.as_bytes())).unwrap();
    assert_eq!(from_str, from_string);
    assert_eq!(from_str, from_bytes);
    assert_eq!(from_str.as_str(), text);
}

#[test]
fn request_try_clone_only_works_for_replayable_bodies() {
    let request = Request::new(Method::POST, "/upload").unwrap().with_body("payload");
    let clone = request.try_clone().expect("byte bodies are replayable");
    assert_eq!(clone.body().as_bytes().unwrap(), b"payload");

    let request = Request::new(Method::POST, "/upload")
        .unwrap()
        .with_body(RequestBody::stream(
            futures_util::stream::empty::<Result<Bytes, std::io::Error>>(),
        ));
    assert!(request.try_clone().is_none());
    assert!(!request.body().is_replayable());
    assert_eq!(request.body().len(), None);
}

#[test]
fn timeout_overrides_remain_available() {
    let request = Request::new(Method::GET, "https://example.com/")
        .unwrap()
        .timeout(Duration::from_millis(10))
        .redirect_policy(http::RedirectPolicy::none());
    assert_eq!(request.url(), "https://example.com/");
}
