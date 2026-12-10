mod common;

#[cfg(feature = "http2")]
use std::time::Duration;

use common::*;
use http::{Client, Method, StatusCode, Version};

fn example_dns() -> StaticDns {
    StaticDns::new().with("example.com", vec![std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)])
}

#[tokio::test]
async fn http1_over_tls() {
    let server = https_server(handler_ok(b"secure"), &[b"http/1.1"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();

    let response = client
        .send(request(Method::GET, server.https_url("example.com", "/secure")))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), Version::HTTP_11);
    assert_eq!(&response.bytes().await.unwrap()[..], b"secure");
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_over_tls() {
    let server = https_server(handler_ok(b"h2"), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();

    let response = client
        .send(request(Method::GET, server.https_url("example.com", "/h2")))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(&response.bytes().await.unwrap()[..], b"h2");
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_multiplexes_concurrent_requests_on_one_connection() {
    let server = https_server(sleep_handler(Duration::from_millis(50)), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let client = client.clone();
        let url = server.https_url("example.com", "/");
        tasks.push(tokio::spawn(async move {
            let response = client.send(request(Method::GET, url)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let _ = response.bytes().await.unwrap();
        }));
    }

    for task in tasks {
        task.await.unwrap();
    }

    assert_eq!(server.connection_count(), 1);
}

#[tokio::test]
async fn untrusted_certificate_is_rejected() {
    let server = https_server(handler_ok(b"secure"), &[b"http/1.1"]).await;
    let client = Client::new().dns_resolver(example_dns()).build().unwrap();

    let result = client
        .send(request(Method::GET, server.https_url("example.com", "/secure")))
        .await;

    assert!(result.is_err());
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_respects_the_server_stream_limit() {
    let server = https_server_with(sleep_handler(Duration::from_millis(50)), &[b"h2"], Some(1)).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let client = client.clone();
        let url = server.https_url("example.com", "/");
        tasks.push(tokio::spawn(async move {
            let response = client.send(request(Method::GET, url)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let _ = response.bytes().await.unwrap();
        }));
    }

    for task in tasks {
        task.await.unwrap();
    }

    assert_eq!(server.connection_count(), 1);
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_zero_concurrent_streams_times_out_without_hanging() {
    // A legal but hostile SETTINGS frame: no new streams may be opened.
    let server = https_server_with(handler_ok(b"never"), &[b"h2"], Some(0)).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .write_timeout(Duration::from_millis(150))
        .acquire_timeout(Duration::from_millis(150))
        .build()
        .unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(2),
        client.send(request(Method::GET, server.https_url("example.com", "/"))),
    )
    .await
    .expect("request must be bounded by the write timeout");
    assert!(
        matches!(
            result,
            Err(http::Error::Timeout {
                phase: http::TimeoutPhase::Acquire | http::TimeoutPhase::Write
            })
        ),
        "unexpected result: {result:?}"
    );
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_post_body_is_sent() {
    let server = https_server(echo_handler(), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();

    let response = client
        .send(request(Method::POST, server.https_url("example.com", "/upload")).with_body("h2 payload"))
        .await
        .unwrap();

    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.headers().get("x-method").unwrap(), "POST");
    assert_eq!(&response.bytes().await.unwrap()[..], b"h2 payload");
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn dropping_the_client_closes_an_idle_h2_connection() {
    let server = https_server(handler_ok(b"h2"), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();

    let response = client
        .send(request(Method::GET, server.https_url("example.com", "/")))
        .await
        .unwrap();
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

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_dropping_a_body_releases_the_stream_slot() {
    let body = vec![b'x'; 1024 * 1024];
    let server = https_server(
        std::sync::Arc::new(move |_request| {
            let body = body.clone();
            Box::pin(async move { Ok(ok(body)) })
        }),
        &[b"h2"],
    )
    .await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();

    let response = client
        .send(request(Method::GET, server.https_url("example.com", "/")))
        .await
        .unwrap();
    drop(response);

    let response = client
        .send(request(Method::GET, server.https_url("example.com", "/")))
        .await
        .unwrap();
    let _ = response.bytes().await.unwrap();

    assert_eq!(server.connection_count(), 1);
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn verbatim_http2_preserves_content_length() {
    let server = h2_capture_server(b"ok").await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();

    let response = client
        .send(
            request(Method::POST, server.https_url("example.com", "/verbatim"))
                .header("content-length", "424242")
                .with_body("abc")
                .framing_policy(http::FramingPolicy::Verbatim),
        )
        .await
        .unwrap();

    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(&response.bytes().await.unwrap()[..], b"ok");

    let head = server.head().expect("server captured a request");
    assert_eq!(head.method, Method::POST);
    assert_eq!(head.path, "/verbatim");
    assert_eq!(head.headers.get("content-length").unwrap(), "424242");
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_streaming_request_body() {
    let server = https_server(echo_handler(), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let body = http::RequestBody::stream(futures_util::stream::iter([
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"hello ")),
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"h2")),
    ]));

    let response = client
        .send(request(Method::POST, server.https_url("example.com", "/stream")).with_body(body))
        .await
        .unwrap();

    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello h2");
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_streaming_request_body_respects_flow_control() {
    let server = https_server(echo_handler(), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let chunk = vec![b'x'; 16 * 1024];
    let chunks: Vec<Result<bytes::Bytes, std::io::Error>> =
        (0..16).map(|_| Ok(bytes::Bytes::from(chunk.clone()))).collect();
    let total: usize = 16 * 16 * 1024;

    let response = client
        .send(
            request(Method::POST, server.https_url("example.com", "/stream"))
                .with_body(http::RequestBody::stream(futures_util::stream::iter(chunks))),
        )
        .await
        .unwrap();

    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.bytes().await.unwrap().len(), total);
}
