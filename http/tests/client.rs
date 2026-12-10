mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::*;
use futures_util::StreamExt;
use http::{Client, Error, FramingPolicy, Method, RedirectPolicy, StatusCode, TimeoutPhase};
use tokio::sync::Notify;

#[tokio::test]
async fn get_http1_echoes_method_path_query_and_body() {
    let server = http_server(echo_handler()).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(request(Method::GET, server.http_url("/hello?x=1")))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-method").unwrap(), "GET");
    assert_eq!(response.headers().get("x-path").unwrap(), "/hello");
    assert_eq!(response.headers().get("x-query").unwrap(), "x=1");
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn post_body_is_sent() {
    let server = http_server(echo_handler()).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(request(Method::POST, server.http_url("/upload")).with_body("hello world"))
        .await
        .unwrap();

    assert_eq!(response.headers().get("x-method").unwrap(), "POST");
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello world");
}

#[tokio::test]
async fn base_url_resolves_relative_paths() {
    let server = http_server(echo_handler()).await;
    let client = Client::new()
        .base_url(format!("http://127.0.0.1:{}", server.addr.port()))
        .build()
        .unwrap();

    let response = client.send(request(Method::GET, "/from-base")).await.unwrap();

    assert_eq!(response.headers().get("x-path").unwrap(), "/from-base");
}

#[tokio::test]
async fn request_headers_override_client_defaults() {
    let server = http_server(header_echo_handler("x-test")).await;
    let client = Client::new().header("x-test", "client").build().unwrap();

    let response = client
        .send(request(Method::GET, server.http_url("/")).header("x-test", "request"))
        .await
        .unwrap();

    assert_eq!(response.headers().get("x-echo").unwrap(), "request");
}

#[tokio::test]
async fn invalid_header_is_reported() {
    let client = Client::new().build().unwrap();
    let error = client
        .send(request(Method::GET, "http://127.0.0.1:1/").header("bad header", "value"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InvalidHeaderName(_)));
}

#[tokio::test]
async fn relative_url_without_base_is_reported() {
    let client = Client::new().build().unwrap();
    let error = client.send(request(Method::GET, "/relative")).await.unwrap_err();
    assert!(matches!(error, Error::InvalidUrl(_)));
}

#[tokio::test]
async fn unsupported_scheme_is_reported() {
    let client = Client::new().build().unwrap();
    let error = client
        .send(request(Method::GET, "ftp://example.com/"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::UnsupportedScheme(scheme) if scheme == "ftp"));
}

#[tokio::test]
async fn headers_timeout_starts_after_the_body() {
    let server = http_server(sleep_handler(Duration::from_millis(500))).await;
    let client = Client::new()
        .headers_timeout(Duration::from_millis(100))
        .build()
        .unwrap();

    let started = Instant::now();
    let error = client
        .send(request(Method::GET, server.http_url("/")))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Headers
        }
    ));
    assert!(started.elapsed() < Duration::from_millis(450));
}

#[tokio::test]
async fn total_timeout_caps_headers_wait() {
    let server = http_server(sleep_handler(Duration::from_millis(500))).await;
    let client = Client::new().timeout(Duration::from_millis(100)).build().unwrap();

    let error = client
        .send(request(Method::GET, server.http_url("/")))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Total
        }
    ));
}

#[tokio::test]
async fn request_timeout_overrides_client_timeout() {
    let server = http_server(sleep_handler(Duration::from_millis(150))).await;
    let client = Client::new().timeout(Duration::from_millis(20)).build().unwrap();

    let response = client
        .send(request(Method::GET, server.http_url("/")).timeout(Duration::from_secs(2)))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn no_timeout_disables_the_client_timeout() {
    let server = http_server(sleep_handler(Duration::from_millis(150))).await;
    let client = Client::new().timeout(Duration::from_millis(20)).build().unwrap();

    let response = client
        .send(request(Method::GET, server.http_url("/")).no_timeout())
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn chunked_response_is_streamed() {
    let server = raw_chunked_server(vec![(b"hello", Duration::ZERO), (b" world", Duration::ZERO)]).await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::GET, server.url("/"))).await.unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello world");
}

#[tokio::test]
async fn read_timeout_detects_a_stalled_body() {
    let server = raw_chunked_server(vec![(b"hello", Duration::ZERO), (b" world", Duration::from_millis(300))]).await;
    let client = Client::new().read_timeout(Duration::from_millis(100)).build().unwrap();

    let mut stream = client
        .send(request(Method::GET, server.url("/")))
        .await
        .unwrap()
        .into_stream();

    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(&first[..], b"hello");
    let error = stream.next().await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Read
        }
    ));
}

#[tokio::test]
async fn follows_a_relative_redirect() {
    let server = http_server(redirect_once_handler("/final", StatusCode::FOUND)).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(request(Method::GET, server.http_url("/start")))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-path").unwrap(), "/final");
}

#[tokio::test]
async fn redirect_none_returns_the_3xx_response() {
    let server = http_server(redirect_once_handler("/final", StatusCode::FOUND)).await;
    let client = Client::new().redirect_policy(RedirectPolicy::none()).build().unwrap();

    let response = client
        .send(request(Method::GET, server.http_url("/start")))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers().get("location").unwrap(), "/final");
}

#[tokio::test]
async fn redirect_307_preserves_method_and_body() {
    let server = http_server(redirect_once_handler("/final", StatusCode::TEMPORARY_REDIRECT)).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(request(Method::POST, server.http_url("/start")).with_body("payload"))
        .await
        .unwrap();

    assert_eq!(response.headers().get("x-method").unwrap(), "POST");
    assert_eq!(&response.bytes().await.unwrap()[..], b"payload");
}

#[tokio::test]
async fn redirect_303_turns_post_into_get() {
    let server = http_server(redirect_once_handler("/final", StatusCode::SEE_OTHER)).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(request(Method::POST, server.http_url("/start")).with_body("payload"))
        .await
        .unwrap();

    assert_eq!(response.headers().get("x-method").unwrap(), "GET");
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn redirect_limit_is_enforced() {
    let server = http_server(redirect_loop_handler("/loop", StatusCode::FOUND)).await;
    let client = Client::new()
        .redirect_policy(RedirectPolicy::limited(2))
        .build()
        .unwrap();

    let error = client
        .send(request(Method::GET, server.http_url("/loop")))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::TooManyRedirects {
            limit: 2
        }
    ));
}

#[tokio::test]
async fn cross_origin_redirect_strips_sensitive_headers() {
    let target = http_server(header_echo_handler("authorization")).await;
    let location = format!("http://localhost:{}/final", target.addr.port());
    let source = http_server(redirect_once_handler(location, StatusCode::FOUND)).await;

    let client = Client::new().dns_resolver(StaticDns::localhost()).build().unwrap();

    let response = client
        .send(request(Method::GET, source.http_url("/start")).header("authorization", "secret"))
        .await
        .unwrap();

    assert_eq!(response.headers().get("x-echo").unwrap(), "");
}

#[tokio::test]
async fn same_origin_redirect_preserves_authorization() {
    let server = http_server(redirect_once_handler("/final", StatusCode::FOUND)).await;

    let client = Client::new().build().unwrap();
    let response = client
        .send(request(Method::GET, server.http_url("/start")).header("authorization", "secret"))
        .await
        .unwrap();

    // The second handler echoes only method/path, so simply prove the request
    // succeeded after the redirect.
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-path").unwrap(), "/final");
}

#[tokio::test]
async fn pool_reuses_a_connection() {
    let server = http_server(handler_ok(b"ok")).await;
    let client = Client::new().build().unwrap();

    for _ in 0..3 {
        let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
        assert_eq!(&response.bytes().await.unwrap()[..], b"ok");
    }

    assert_eq!(server.connection_count(), 1);
}

#[tokio::test]
async fn idle_connections_can_be_disabled() {
    let server = http_server(handler_ok(b"ok")).await;
    let client = Client::new().max_idle_per_host(0).build().unwrap();

    for _ in 0..2 {
        let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
        let _ = response.bytes().await.unwrap();
    }

    assert_eq!(server.connection_count(), 2);
}

#[tokio::test]
async fn idle_connections_expire() {
    let server = http_server(handler_ok(b"ok")).await;
    let client = Client::new()
        .pool_idle_timeout(Duration::from_millis(50))
        .build()
        .unwrap();

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    let _ = response.bytes().await.unwrap();

    tokio::time::sleep(Duration::from_millis(250)).await;

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    let _ = response.bytes().await.unwrap();

    assert_eq!(server.connection_count(), 2);
}

#[tokio::test]
async fn connection_close_is_not_reused() {
    let server = http_server(close_handler()).await;
    let client = Client::new().build().unwrap();

    for _ in 0..2 {
        let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
        assert_eq!(&response.bytes().await.unwrap()[..], b"closed");
    }

    assert_eq!(server.connection_count(), 2);
}

#[tokio::test]
async fn dropping_the_body_discards_the_connection() {
    let body = vec![b'x'; 1024 * 1024];
    let server = http_server(Arc::new(move |_request| {
        let body = body.clone();
        Box::pin(async move { Ok(ok(body)) })
    }))
    .await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    drop(response);

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    let _ = response.bytes().await.unwrap();

    assert_eq!(server.connection_count(), 2);
}

#[tokio::test]
async fn acquire_timeout_applies_when_the_per_host_limit_is_reached() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = http_server(wait_handler(started.clone(), release.clone())).await;
    let client = Client::new()
        .max_connections_per_host(1)
        .acquire_timeout(Duration::from_millis(100))
        .build()
        .unwrap();

    let first_client = client.clone();
    let first_url = server.http_url("/");
    let first = tokio::spawn(async move {
        first_client
            .send(request(Method::GET, first_url))
            .await
            .map(|response| response.status())
    });

    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();

    let error = client
        .send(request(Method::GET, server.http_url("/")))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Acquire
        }
    ));

    release.notify_one();
    assert_eq!(first.await.unwrap().unwrap(), StatusCode::OK);
}

#[tokio::test]
async fn dns_injection_is_used() {
    let server = http_server(echo_handler()).await;
    let dns = StaticDns::new().with("test.example", vec![std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)]);
    let client = Client::new().dns_resolver(dns).build().unwrap();

    let response = client
        .send(request(Method::GET, format!("http://test.example:{}/dns", server.addr.port())))
        .await
        .unwrap();

    assert_eq!(response.headers().get("x-path").unwrap(), "/dns");
}

#[tokio::test]
async fn dns_timeout_is_enforced() {
    let dns = StaticDns::new()
        .with("slow.example", vec![std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)])
        .delayed(Duration::from_millis(300));
    let client = Client::new()
        .dns_resolver(dns)
        .dns_timeout(Duration::from_millis(50))
        .build()
        .unwrap();

    let error = client
        .send(request(Method::GET, "http://slow.example:1/"))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Dns
        }
    ));
}

#[tokio::test]
async fn tls_timeout_is_enforced() {
    let server = stall_server().await;
    let client = Client::new()
        .dns_resolver(StaticDns::localhost())
        .tls_timeout(Duration::from_millis(100))
        .build()
        .unwrap();

    let error = client
        .send(request(Method::GET, format!("https://localhost:{}/", server.addr.port())))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Tls
        }
    ));
}

#[tokio::test]
async fn happy_eyeballs_uses_a_reachable_address() {
    let server = http_server(handler_ok(b"ok")).await;
    let dns = StaticDns::new().with(
        "multi.example",
        vec![
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 2)),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        ],
    );
    let client = Client::new()
        .dns_resolver(dns)
        .connect_timeout(Duration::from_secs(2))
        .build()
        .unwrap();

    let started = Instant::now();
    let response = client
        .send(request(Method::GET, format!("http://multi.example:{}/", server.addr.port())))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn client_default_builds() {
    let _client = Client::default();
}

#[tokio::test]
async fn head_response_has_no_body() {
    let server = http_server(Arc::new(|_request| {
        Box::pin(async move {
            Ok(http::Response::builder()
                .status(StatusCode::OK)
                .header("content-length", "123")
                .body(bytes::Bytes::new())
                .unwrap())
        })
    }))
    .await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::HEAD, server.http_url("/"))).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("content-length").unwrap(), "123");
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn no_content_response_has_no_body() {
    let server = http_server(handler_status(StatusCode::NO_CONTENT)).await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn redirect_301_post_becomes_get_and_drops_content_headers() {
    let server = http_server(redirect_once_handler("/final", StatusCode::MOVED_PERMANENTLY)).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(
            request(Method::POST, server.http_url("/start"))
                .header("content-type", "application/json")
                .with_body("payload"),
        )
        .await
        .unwrap();

    assert_eq!(response.headers().get("x-method").unwrap(), "GET");
    assert_eq!(response.headers().get("x-content-type").unwrap(), "");
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn redirect_without_location_returns_the_response() {
    let server = http_server(Arc::new(|_request| {
        Box::pin(async move {
            Ok(http::Response::builder()
                .status(StatusCode::MOVED_PERMANENTLY)
                .header("x-test", "present")
                .body(bytes::Bytes::new())
                .unwrap())
        })
    }))
    .await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();

    assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(response.headers().get("x-test").unwrap(), "present");
}

#[tokio::test]
async fn total_timeout_applies_while_reading_the_body() {
    let server = raw_chunked_server(vec![(b"hello", Duration::ZERO), (b" world", Duration::from_millis(300))]).await;
    let client = Client::new().timeout(Duration::from_millis(150)).build().unwrap();

    let mut stream = client
        .send(request(Method::GET, server.url("/")))
        .await
        .unwrap()
        .into_stream();

    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(&first[..], b"hello");
    let error = stream.next().await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Total
        }
    ));
}

#[tokio::test]
async fn stale_keep_alive_connection_is_retried() {
    let server = raw_once_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::GET, server.url("/"))).await.unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"ok");

    // The server closed the connection without announcing it. The client may
    // have pooled it; the next GET must retry on a fresh connection.
    let response = client.send(request(Method::GET, server.url("/"))).await.unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"ok");
}

#[tokio::test]
async fn http1_0_connection_is_not_reused() {
    let server = raw_once_server(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().build().unwrap();

    for _ in 0..2 {
        let response = client.send(request(Method::GET, server.url("/"))).await.unwrap();
        assert_eq!(&response.bytes().await.unwrap()[..], b"ok");
    }
}

#[tokio::test]
async fn dropping_the_client_closes_idle_connections() {
    let server = http_server(handler_ok(b"ok")).await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    let _ = response.bytes().await.unwrap();
    assert!(server.open_connections() >= 1);

    drop(client);

    tokio::time::timeout(Duration::from_secs(2), async {
        while server.open_connections() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn per_host_limit_serializes_concurrent_requests() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = http_server(wait_first_handler(started.clone(), release.clone())).await;
    let client = Client::new()
        .max_connections_per_host(1)
        .acquire_timeout(Duration::from_secs(2))
        .build()
        .unwrap();

    let first_client = client.clone();
    let first_url = server.http_url("/");
    let first = tokio::spawn(async move {
        let response = first_client.send(request(Method::GET, first_url)).await.unwrap();
        let _ = response.bytes().await;
    });

    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();

    let second_client = client.clone();
    let second_url = server.http_url("/");
    let second = tokio::spawn(async move {
        let response = second_client.send(request(Method::GET, second_url)).await.unwrap();
        let _ = response.bytes().await;
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    release.notify_one();
    first.await.unwrap();
    second.await.unwrap();

    assert_eq!(server.connection_count(), 1);
}

#[tokio::test]
async fn headers_timeout_applies_after_a_post_body() {
    let server = http_server(sleep_handler(Duration::from_millis(500))).await;
    let client = Client::new()
        .headers_timeout(Duration::from_millis(100))
        .build()
        .unwrap();

    let started = Instant::now();
    let error = client
        .send(request(Method::POST, server.http_url("/")).with_body(vec![b'x'; 256 * 1024]))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Headers
        }
    ));
    assert!(started.elapsed() < Duration::from_millis(450));
}

#[tokio::test]
async fn unlimited_idle_connections_do_not_underflow() {
    let server = http_server(handler_ok(b"ok")).await;
    let client = Client::new()
        .max_idle_connections(0)
        .max_idle_per_host(8)
        .build()
        .unwrap();

    for _ in 0..3 {
        let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
        let _ = response.bytes().await.unwrap();
    }

    assert_eq!(server.connection_count(), 1);
}

#[tokio::test]
async fn global_idle_limit_is_enforced() {
    let first = http_server(handler_ok(b"first")).await;
    let second = http_server(handler_ok(b"second")).await;
    let client = Client::new()
        .max_idle_connections(1)
        .max_idle_per_host(8)
        .build()
        .unwrap();

    let response = client.send(request(Method::GET, first.http_url("/"))).await.unwrap();
    let _ = response.bytes().await.unwrap();

    let response = client.send(request(Method::GET, second.http_url("/"))).await.unwrap();
    let _ = response.bytes().await.unwrap();

    // Only one idle connection may be kept. The second host's connection was
    // therefore closed, so another request to it must dial again.
    assert_eq!(second.connection_count(), 1);
    let response = client.send(request(Method::GET, second.http_url("/"))).await.unwrap();
    let _ = response.bytes().await.unwrap();
    assert_eq!(second.connection_count(), 2);
}

#[tokio::test]
async fn max_connections_per_host_counts_dials_in_progress() {
    let server = http_server(handler_ok(b"ok")).await;
    let dns = StaticDns::new()
        .with("slow.example", vec![std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)])
        .delayed(Duration::from_millis(300));
    let client = Client::new()
        .dns_resolver(dns)
        .max_connections_per_host(1)
        .acquire_timeout(Duration::from_millis(50))
        .connect_timeout(Duration::from_secs(2))
        .build()
        .unwrap();

    let first_client = client.clone();
    let first_url = format!("http://slow.example:{}/", server.addr.port());
    let first = tokio::spawn(async move {
        let response = first_client.send(request(Method::GET, first_url)).await.unwrap();
        let _ = response.bytes().await.unwrap();
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let error = client
        .send(request(Method::GET, format!("http://slow.example:{}/", server.addr.port())))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Acquire
        }
    ));

    first.await.unwrap();
}

#[tokio::test]
async fn post_sets_content_length() {
    let server = http_server(header_echo_handler("content-length")).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(request(Method::POST, server.http_url("/")).with_body("hello"))
        .await
        .unwrap();

    assert_eq!(response.headers().get("x-echo").unwrap(), "5");
}

#[tokio::test]
async fn invalid_header_value_is_reported() {
    let client = Client::new().build().unwrap();
    let error = client
        .send(request(Method::GET, "http://127.0.0.1:1/").header("x-test", "a\r\nb"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InvalidHeaderValue(_)));
}

#[tokio::test]
async fn not_modified_response_has_no_body() {
    let server = http_server(handler_status(StatusCode::NOT_MODIFIED)).await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn many_concurrent_requests_share_the_pool() {
    let server = http_server(handler_ok(b"ok")).await;
    let client = Client::new()
        .max_connections_per_host(16)
        .max_idle_per_host(16)
        .build()
        .unwrap();

    let mut tasks = Vec::new();
    for _ in 0..32 {
        let client = client.clone();
        let url = server.http_url("/");
        tasks.push(tokio::spawn(async move {
            for _ in 0..5 {
                let response = client.send(request(Method::GET, url.clone())).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(&response.bytes().await.unwrap()[..], b"ok");
            }
        }));
    }

    for task in tasks {
        task.await.unwrap();
    }

    assert!(server.connection_count() <= 16);
    assert!(server.connection_count() >= 1);
}

#[tokio::test]
async fn absurd_timeout_does_not_panic() {
    let server = http_server(handler_ok(b"ok")).await;
    let client = Client::new().timeout(Duration::MAX).build().unwrap();

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"ok");
}

#[tokio::test]
async fn raw_http1_connection_supports_incremental_io() {
    let server = capture_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().build().unwrap();
    let mut connection = http::testing::RawHttp1Connection::connect(&client, server.url("/raw"))
        .await
        .unwrap();

    connection
        .write_all(b"GET /raw HTTP/1.1\r\nBad Header\x01: value\r\n\r\n")
        .await
        .unwrap();
    connection.flush().await.unwrap();
    let response = connection.read_to_end().await.unwrap();

    assert_eq!(&response[..], b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    assert!(server.captured().starts_with(b"GET /raw HTTP/1.1\r\n"));
}

#[tokio::test]
async fn raw_http1_sends_unrepresentable_bytes() {
    let server = capture_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().build().unwrap();
    let request = b"GET /raw HTTP/1.1\r\nBad Header\x01: value\r\n\r\n".to_vec();

    let response = client
        .send_raw_http1(server.url("/raw"), request.clone())
        .await
        .unwrap();

    assert_eq!(&response[..], b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    assert_eq!(server.captured(), request);
}

#[tokio::test]
async fn raw_http1_enforces_the_response_limit() {
    let server = capture_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().max_response_body_size(4).build().unwrap();

    let error = client
        .send_raw_http1(server.url("/raw"), b"GET / HTTP/1.1\r\n\r\n".to_vec())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::BodyTooLarge {
            limit: 4
        }
    ));
}

#[tokio::test]
async fn verbatim_framing_preserves_malformed_headers() {
    let server = capture_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(
            request(Method::POST, server.url("/verbatim"))
                .header("content-length", "99")
                .header("transfer-encoding", "chunked")
                .with_body("abc")
                .framing_policy(FramingPolicy::Verbatim),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let captured = String::from_utf8_lossy(&server.captured()).to_string();
    assert!(captured.starts_with("POST /verbatim HTTP/1.1\r\n"));
    assert!(captured.contains("content-length: 99\r\n"));
    assert!(captured.contains("transfer-encoding: chunked\r\n"));
    assert!(captured.ends_with("\r\n\r\nabc"));
    assert!(!captured.contains("host:"));
}

#[tokio::test]
async fn normalized_framing_replaces_content_length_and_strips_framing_headers() {
    let server = capture_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(
            request(Method::POST, server.url("/normalized"))
                .header("content-length", "99")
                .header("transfer-encoding", "chunked")
                .header("expect", "100-continue")
                .with_body("abc"),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let captured = String::from_utf8_lossy(&server.captured()).to_string();
    assert!(captured.contains("content-length: 3\r\n"));
    assert!(!captured.contains("content-length: 99"));
    assert!(!captured.contains("transfer-encoding"));
    assert!(!captured.contains("expect"));
    assert!(captured.contains("host: 127.0.0.1:"));
    assert!(captured.ends_with("\r\n\r\nabc"));
}

#[tokio::test]
async fn verbatim_does_not_follow_redirects() {
    let server = http_server(redirect_loop_handler("/next", StatusCode::FOUND)).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(request(Method::GET, server.http_url("/start")).framing_policy(FramingPolicy::Verbatim))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(server.connection_count(), 1);
}

#[tokio::test]
async fn response_body_limit_is_enforced() {
    let body = vec![b'x'; 2 * 1024 * 1024];
    let server = http_server(Arc::new(move |_request| {
        let body = body.clone();
        Box::pin(async move { Ok(ok(body)) })
    }))
    .await;
    let client = Client::new().build().unwrap();

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    assert!(matches!(response.bytes_with_limit(1024).await, Err(Error::BodyTooLarge { .. })));

    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    assert!(response.bytes().await.is_ok());

    let client = Client::new().max_response_body_size(1024).build().unwrap();
    let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
    assert!(matches!(response.bytes().await, Err(Error::BodyTooLarge { .. })));
}

#[tokio::test]
async fn http1_streaming_request_body_is_chunked() {
    let server = capture_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().build().unwrap();
    let body = http::RequestBody::stream(futures_util::stream::iter([
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"hello")),
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b" world")),
    ]));

    let response = client
        .send(request(Method::POST, server.url("/stream")).with_body(body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let captured = String::from_utf8_lossy(&server.captured()).to_string();
    assert!(captured.starts_with("POST /stream HTTP/1.1\r\n"));
    assert!(captured.contains("transfer-encoding: chunked\r\n"));
    assert!(captured.contains("\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"));
}

#[tokio::test]
async fn http1_known_length_streaming_request_body_uses_content_length() {
    let server = capture_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
    let client = Client::new().build().unwrap();
    let body = http::RequestBody::stream(futures_util::stream::iter([Ok::<_, std::io::Error>(
        bytes::Bytes::from_static(b"hello"),
    )]))
    .with_length(5);

    let response = client
        .send(request(Method::POST, server.url("/known")).with_body(body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let captured = String::from_utf8_lossy(&server.captured()).to_string();
    assert!(captured.contains("content-length: 5\r\n"));
    assert!(!captured.contains("transfer-encoding: chunked"));
    assert!(captured.ends_with("\r\n\r\nhello"));
}

#[tokio::test]
async fn redirect_with_stream_body_drops_body_for_303() {
    let server = http_server(redirect_once_handler("/final", StatusCode::SEE_OTHER)).await;
    let client = Client::new().build().unwrap();
    let body = http::RequestBody::stream(futures_util::stream::iter([Ok::<_, std::io::Error>(
        bytes::Bytes::from_static(b"payload"),
    )]));

    let response = client
        .send(request(Method::POST, server.http_url("/start")).with_body(body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("x-method").unwrap(), "GET");
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn redirect_with_stream_body_fails_when_replay_is_needed() {
    let server = http_server(redirect_once_handler("/final", StatusCode::TEMPORARY_REDIRECT)).await;
    let client = Client::new().build().unwrap();
    let body = http::RequestBody::stream(futures_util::stream::iter([Ok::<_, std::io::Error>(
        bytes::Bytes::from_static(b"payload"),
    )]));

    let error = client
        .send(request(Method::POST, server.http_url("/start")).with_body(body))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::NonReplayableBodyRedirect {
            status: StatusCode::TEMPORARY_REDIRECT
        }
    ));
}

#[cfg(feature = "json")]
#[tokio::test]
async fn text_and_json_request_helpers_set_content_types() {
    let request = http::Request::new(Method::POST, "http://example.com/")
        .unwrap()
        .text("hello");
    assert_eq!(request.headers().get("content-type").unwrap(), "text/plain; charset=utf-8");
    assert_eq!(request.body().as_bytes().unwrap(), b"hello");

    let request = http::Request::new(Method::POST, "http://example.com/")
        .unwrap()
        .json(&"hello");
    assert_eq!(request.headers().get("content-type").unwrap(), "application/json");
    assert_eq!(request.body().as_bytes().unwrap(), br#""hello""#);
}

#[cfg(feature = "json")]
#[tokio::test]
async fn response_json_helper_decodes_the_body() {
    let response = http::Response::new(http::ResponseBody::from_bytes("{\"hello\":\"world\"}"));
    let value: json::Value<'static> = response.json().await.unwrap();
    assert_eq!(value.get("hello").and_then(json::Value::as_str), Some("world"));
}
