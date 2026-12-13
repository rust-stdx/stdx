#![cfg(all(feature = "http3", not(target_arch = "wasm32")))]

mod common;

use std::net::{IpAddr, Ipv4Addr};

use common::{
    StaticDns, client_with_ca,
    http3::{
        H3Handler, echo_handler, h3_server, h3_server_duplicate_qpack, h3_server_dynamic, h3_server_unknown_uni,
        h3_server_with,
    },
    request,
};
use http::{FramingPolicy, Http3, Method, StatusCode, Version};

fn example_dns() -> StaticDns {
    StaticDns::new().with("example.com", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
}

#[tokio::test]
async fn http3_required_echoes_a_body() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(
            request(Method::POST, format!("https://example.com:{}/echo", server.addr.port()))
                .with_body("hello over h3"),
        )
        .await
        .unwrap();

    assert_eq!(response.version(), Version::HTTP_3);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello over h3");
}

#[tokio::test]
async fn http3_required_empty_body() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(request(
            Method::GET,
            format!("https://example.com:{}/empty", server.addr.port()),
        ))
        .await
        .unwrap();
    assert_eq!(response.version(), Version::HTTP_3);
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn http3_disabled_never_uses_quic() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Disabled)
        .build()
        .unwrap();

    // The H3 test server only listens on UDP, so a TCP request must fail.
    let error = client
        .send(request(Method::GET, format!("https://example.com:{}/", server.addr.port())))
        .await
        .unwrap_err();
    assert!(matches!(error, http::Error::Connect(_) | http::Error::Io(_)));
}

#[tokio::test]
async fn http3_per_request_override() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Disabled)
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{}/", server.addr.port())).http3(Http3::Required))
        .await
        .unwrap();
    assert_eq!(response.version(), Version::HTTP_3);
}

#[tokio::test]
async fn https_rr_discovery_uses_http3() {
    let server = h3_server(echo_handler()).await;
    let record = http::HttpsRecord {
        priority: 1,
        target: None,
        port: Some(server.addr.port()),
        alpn: vec!["h3".to_owned()],
        no_default_alpn: false,
        ipv4_hint: Vec::new(),
        ipv6_hint: Vec::new(),
    };
    let dns = example_dns().with_https("example.com", vec![record]);
    let client = client_with_ca()
        .dns_resolver(dns)
        .http3(Http3::Auto)
        .http3_discovery(true)
        .http3_optimistic(false)
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, "https://example.com/rr"))
        .await
        .unwrap();
    assert_eq!(response.version(), Version::HTTP_3);
}

#[tokio::test]
async fn alt_svc_upgrades_the_next_request() {
    use bytes::Bytes;
    use common::{Handler, https_server};
    use http::Response;

    let h3 = h3_server(echo_handler()).await;
    let udp_port = h3.addr.port();
    let handler: Handler = std::sync::Arc::new(move |_request| {
        let alt = format!("h3=\":{udp_port}\"");
        Box::pin(async move {
            Ok(Response::builder()
                .status(200)
                .header("alt-svc", alt)
                .body(Bytes::from_static(b"tcp"))
                .unwrap())
        })
    });
    let tcp = https_server(handler, &[b"h2", b"http/1.1"]).await;

    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Auto)
        .http3_discovery(true)
        .http3_optimistic(false)
        .build()
        .unwrap();
    let url = format!("https://example.com:{}/", tcp.addr.port());

    let first = client.send(request(Method::GET, url.clone())).await.unwrap();
    assert_ne!(first.version(), Version::HTTP_3);
    assert_eq!(&first.bytes().await.unwrap()[..], b"tcp");

    let second = client.send(request(Method::GET, url)).await.unwrap();
    assert_eq!(second.version(), Version::HTTP_3);
}

#[tokio::test]
async fn optimistic_http3_without_discovery() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Auto)
        .http3_discovery(false)
        .http3_optimistic(true)
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{}/", server.addr.port())))
        .await
        .unwrap();
    assert_eq!(response.version(), Version::HTTP_3);
}

#[tokio::test]
async fn losing_http3_race_cancels_the_quic_handshake() {
    use std::{sync::Arc, time::Duration};

    use bytes::Bytes;
    use common::{Handler, https_server};
    use http::Response;
    use tokio::net::UdpSocket;

    let handler: Handler = Arc::new(|_request| Box::pin(async move { Ok(Response::new(Bytes::from_static(b"tcp"))) }));
    let tcp = https_server(handler, &[b"h2", b"http/1.1"]).await;

    // The UDP side of the same address never answers. The client still starts
    // an optimistic HTTP/3 handshake, then must cancel it when TCP wins.
    let blackhole = UdpSocket::bind(("127.0.0.1", tcp.addr.port())).await.unwrap();

    // Advertising HTTP/3 gives QUIC a head start, so its Initial is on the
    // wire before the delayed TCP attempt connects.
    let record = http::HttpsRecord {
        priority: 1,
        target: None,
        port: None,
        alpn: vec!["h3".to_owned()],
        no_default_alpn: false,
        ipv4_hint: Vec::new(),
        ipv6_hint: Vec::new(),
    };
    let dns = example_dns().with_https("example.com", vec![record]);
    let client = client_with_ca()
        .dns_resolver(dns)
        .http3(Http3::Auto)
        .http3_discovery(true)
        .http3_optimistic(false)
        .http3_race_delay(Duration::from_millis(200))
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{}/", tcp.addr.port())))
        .await
        .unwrap();
    assert_ne!(response.version(), Version::HTTP_3);
    assert_eq!(&response.bytes().await.unwrap()[..], b"tcp");

    let mut buf = [0u8; 2048];
    // Drain everything the abandoned handshake already sent: the Initial and,
    // once cancellation works, the CONNECTION_CLOSE.
    let mut seen = 0usize;
    while tokio::time::timeout(Duration::from_millis(100), blackhole.recv_from(&mut buf))
        .await
        .is_ok()
    {
        seen += 1;
    }
    assert!(seen > 0, "HTTP/3 attempt did not reach the UDP port");

    // Without explicit cancellation the QUIC actor retransmits its Initial on
    // the PTO (about one second). The losing connection must be closed.
    let retransmit = tokio::time::timeout(Duration::from_millis(1500), blackhole.recv_from(&mut buf)).await;
    assert!(
        retransmit.is_err(),
        "abandoned HTTP/3 connection kept transmitting after losing the race"
    );
}

#[tokio::test]
async fn required_http3_fails_without_a_server() {
    let dns = example_dns();
    let client = client_with_ca()
        .dns_resolver(dns)
        .http3(Http3::Required)
        .connect_timeout(std::time::Duration::from_millis(200))
        .build()
        .unwrap();

    let error = client
        .send(request(Method::GET, "https://example.com:9/"))
        .await
        .unwrap_err();
    assert!(matches!(error, http::Error::Http3(_) | http::Error::Timeout { .. }));
}

#[tokio::test]
async fn response_content_length_mismatch_is_rejected() {
    use std::sync::Arc;

    use bytes::Bytes;
    use common::http3::H3Handler;

    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let response = http::Response::builder()
                .status(200)
                .header("content-length", "5")
                .body(())
                .unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(Bytes::from_static(b"abc")).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{}/", server.addr.port())))
        .await
        .unwrap();
    let error = response.bytes().await.unwrap_err();
    assert!(matches!(error, http::Error::Http3(_)));
}

#[tokio::test]
async fn forbidden_response_header_is_rejected() {
    use std::sync::Arc;

    use common::http3::H3Handler;

    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let response = http::Response::builder()
                .status(200)
                .header("connection", "close")
                .body(())
                .unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let error = client
        .send(request(Method::GET, format!("https://example.com:{}/", server.addr.port())))
        .await
        .unwrap_err();
    assert!(matches!(error, http::Error::Http3(_)));
}

#[tokio::test]
async fn http3_trailers_are_accepted() {
    use std::sync::Arc;

    use common::http3::H3Handler;

    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let response = http::Response::builder().status(200).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(bytes::Bytes::from_static(b"abc")).await;
            let mut trailers = http::HeaderMap::new();
            trailers.insert("x-checksum", http::HeaderValue::from_static("123"));
            let _ = stream.send_trailers(&trailers).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{}/", server.addr.port())))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"abc");
}

#[tokio::test]
async fn http3_multiple_trailers_are_rejected() {
    use std::sync::Arc;

    use common::http3::H3Handler;

    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let response = http::Response::builder().status(200).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let mut trailers = http::HeaderMap::new();
            trailers.insert("x-one", http::HeaderValue::from_static("1"));
            let _ = stream.send_trailers(&trailers).await;
            let _ = stream.send_trailers(&trailers).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{}/", server.addr.port())))
        .await
        .unwrap();
    assert!(response.bytes().await.is_err());
}

#[tokio::test]
async fn http3_rejects_101() {
    use std::sync::Arc;

    use common::http3::H3Handler;

    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let response = http::Response::builder()
                .status(http::StatusCode::SWITCHING_PROTOCOLS)
                .body(())
                .unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let error = client
        .send(request(Method::GET, format!("https://example.com:{}/", server.addr.port())))
        .await
        .unwrap_err();
    assert!(matches!(error, http::Error::Http3(_)));
}

#[tokio::test]
async fn http3_headers_timeout() {
    use std::{sync::Arc, time::Duration};

    use common::http3::H3Handler;

    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let response = http::Response::builder().status(200).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let error = client
        .send(
            request(Method::GET, format!("https://example.com:{}/", server.addr.port()))
                .headers_timeout(Duration::from_millis(50)),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        http::Error::Timeout {
            phase: http::TimeoutPhase::Headers
        }
    ));
}

#[tokio::test]
async fn http3_read_timeout() {
    use std::{sync::Arc, time::Duration};

    use common::http3::H3Handler;

    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let response = http::Response::builder()
                .status(200)
                .header("content-length", "5")
                .body(())
                .unwrap();
            let _ = stream.send_response(response).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = stream.send_data(bytes::Bytes::from_static(b"hello")).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(
            request(Method::GET, format!("https://example.com:{}/", server.addr.port()))
                .read_timeout(Duration::from_millis(50)),
        )
        .await
        .unwrap();
    let error = response.bytes().await.unwrap_err();
    assert!(matches!(
        error,
        http::Error::Timeout {
            phase: http::TimeoutPhase::Read
        }
    ));
}

#[tokio::test]
async fn large_http3_body_round_trips() {
    use bytes::Bytes;

    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let data = Bytes::from(vec![0x5au8; 1024 * 1024]);

    let response = client
        .send(
            request(Method::POST, format!("https://example.com:{}/large", server.addr.port())).with_body(data.clone()),
        )
        .await
        .unwrap();
    assert_eq!(response.bytes().await.unwrap(), data);
}

#[tokio::test]
async fn alt_used_header_is_sent_on_alt_svc_connections() {
    use std::sync::Arc;

    use bytes::Bytes;
    use common::{Handler, http3::H3Handler, https_server};
    use http::Response;

    let handler: H3Handler = Arc::new(|request, mut stream| {
        Box::pin(async move {
            let value = request
                .headers()
                .get("alt-used")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("<missing>")
                .to_owned();
            let response = http::Response::builder().status(200).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(Bytes::from(value)).await;
            let _ = stream.finish().await;
        })
    });
    let h3 = h3_server(handler).await;
    let udp_port = h3.addr.port();

    let tcp_handler: Handler = Arc::new(move |_request| {
        let alt = format!("h3=\":{udp_port}\"");
        Box::pin(async move {
            Ok(Response::builder()
                .status(200)
                .header("alt-svc", alt)
                .body(Bytes::from_static(b"tcp"))
                .unwrap())
        })
    });
    let tcp = https_server(tcp_handler, &[b"h2", b"http/1.1"]).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Auto)
        .http3_optimistic(false)
        .build()
        .unwrap();
    let url = format!("https://example.com:{}/", tcp.addr.port());

    let _ = client.send(request(Method::GET, url.clone())).await.unwrap();
    let response = client.send(request(Method::GET, url)).await.unwrap();
    assert_eq!(response.version(), Version::HTTP_3);
    assert_eq!(
        &response.bytes().await.unwrap()[..],
        format!("example.com:{udp_port}").as_bytes()
    );
}

#[tokio::test]
async fn advertised_http3_falls_back_to_tcp() {
    use std::{net::UdpSocket, sync::Arc, time::Duration};

    use bytes::Bytes;
    use common::{Handler, https_server};
    use http::Response;

    let dead = UdpSocket::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);

    let handler: Handler = Arc::new(move |_request| {
        let alt = format!("h3=\":{dead_port}\"");
        Box::pin(async move {
            Ok(Response::builder()
                .status(200)
                .header("alt-svc", alt)
                .body(Bytes::from_static(b"tcp"))
                .unwrap())
        })
    });
    let tcp = https_server(handler, &[b"h2", b"http/1.1"]).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Auto)
        .http3_optimistic(false)
        .connect_timeout(Duration::from_millis(200))
        .build()
        .unwrap();
    let url = format!("https://example.com:{}/", tcp.addr.port());

    let first = client.send(request(Method::GET, url.clone())).await.unwrap();
    assert_ne!(first.version(), Version::HTTP_3);
    let _ = first.bytes().await.unwrap();

    let second = client
        .send(request(Method::GET, url).timeout(Duration::from_secs(2)))
        .await
        .unwrap();
    assert_ne!(second.version(), Version::HTTP_3);
    assert_eq!(&second.bytes().await.unwrap()[..], b"tcp");
}

#[tokio::test]
async fn required_http3_rejects_plaintext() {
    let client = client_with_ca().http3(Http3::Required).build().unwrap();
    let error = client
        .send(request(Method::GET, "http://example.com/"))
        .await
        .unwrap_err();
    assert!(matches!(error, http::Error::Http3(http::Http3Error::RequiresTls)));
}

#[tokio::test]
async fn verbatim_http3_preserves_content_length() {
    use std::sync::Arc;

    use bytes::Bytes;
    use common::http3::H3Handler;

    let handler: H3Handler = Arc::new(|request, mut stream| {
        Box::pin(async move {
            let value = request
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("<missing>")
                .to_owned();
            let _ = stream.recv_data().await;
            let response = http::Response::builder().status(200).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(Bytes::from(value)).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(
            request(Method::POST, format!("https://example.com:{}/verbatim", server.addr.port()))
                .header("content-length", "99")
                .with_body("abc")
                .framing_policy(FramingPolicy::Verbatim),
        )
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"99");
}

#[tokio::test]
async fn duplicate_control_stream_closes_the_connection() {
    let handler: H3Handler = std::sync::Arc::new(|_request, mut stream| {
        Box::pin(async move {
            // Give the client time to observe the duplicate control stream.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let response = http::Response::builder().status(200).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server_with(handler, true, false).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let error = client
        .send(request(
            Method::GET,
            format!("https://example.com:{}/duplicate", server.addr.port()),
        ))
        .await
        .expect_err("a second server control stream must be a connection error");
    assert!(
        !matches!(error, http::Error::Timeout { .. }),
        "the duplicate control stream must close the connection instead of timing out: {error:?}"
    );
}

#[tokio::test]
async fn goaway_stops_reusing_the_connection() {
    let server = h3_server_with(echo_handler(), false, true).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let first = client
        .send(request(
            Method::GET,
            format!("https://example.com:{}/first", server.addr.port()),
        ))
        .await
        .expect("the first request races the GOAWAY");
    assert_eq!(first.status(), StatusCode::OK);
    let _ = first.bytes().await;

    // Let the control stream deliver GOAWAY before the next request.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // The client must open a fresh connection instead of reusing the one the
    // server just retired, so the request still succeeds.
    // POST is not retried automatically, so this only succeeds if the client
    // discards the retired connection before sending.
    let second = client
        .send(request(Method::POST, format!("https://example.com:{}/second", server.addr.port())).with_body("second"))
        .await
        .expect("a GOAWAY must not permanently break the origin");
    assert_eq!(second.status(), StatusCode::OK);
}

#[tokio::test]
async fn http3_dynamic_qpack_across_requests() {
    let handler: H3Handler = std::sync::Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let _ = stream.send_response_dynamic().await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server_dynamic(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let url = format!("https://example.com:{}/dynamic", server.addr.port());

    for index in 0..3 {
        let response = client.send(request(Method::GET, url.clone())).await.unwrap();
        assert_eq!(response.version(), Version::HTTP_3);
        assert_eq!(response.status(), StatusCode::OK);
        if index == 0 {
            // The first response advertises the insertion without referencing
            // it, so the encoder stream and the request stream cannot race.
            assert!(response.headers().get("x-dyn").is_none());
        } else {
            assert_eq!(response.headers().get("x-dyn").unwrap(), "v1");
        }
        assert!(response.bytes().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn http3_duplicate_qpack_encoder_stream_closes_the_connection() {
    let handler: H3Handler = std::sync::Arc::new(|_request, mut stream| {
        Box::pin(async move {
            // Give the client's unidirectional-stream driver time to see the
            // duplicate encoder stream before the response completes.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let response = http::Response::builder().status(StatusCode::OK).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server_duplicate_qpack(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.send(request(
            Method::GET,
            format!("https://example.com:{}/duplicate-qpack", server.addr.port()),
        )),
    )
    .await
    .expect("duplicate QPACK stream should close promptly");
    assert!(result.is_err());
}

#[tokio::test]
async fn http3_qpack_dynamic_table_can_be_disabled() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .http3_qpack_max_table_capacity(0)
        .build()
        .unwrap();
    let response = client
        .send(
            request(Method::POST, format!("https://example.com:{}/stateless", server.addr.port()))
                .with_body("still works"),
        )
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"still works");
}

#[tokio::test]
async fn http3_qpack_blocked_section_with_zero_blocked_streams_is_an_error() {
    use bytes::BytesMut;
    use http::http3::frame::{FrameType, encode_frame};

    let handler: H3Handler = std::sync::Arc::new(|_request, mut stream| {
        Box::pin(async move {
            // RIC=1 with no matching insertion: the client advertises
            // BLOCKED_STREAMS=0, so this is a connection error.
            let block = [0x02, 0x00, 0xD9];
            let mut out = BytesMut::new();
            encode_frame(FrameType::Headers, &block, &mut out);
            let _ = stream.send_raw(&out).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.send(request(
            Method::GET,
            format!("https://example.com:{}/blocked-qpack", server.addr.port()),
        )),
    )
    .await
    .expect("blocked QPACK section should fail promptly");
    assert!(result.is_err());
}

#[tokio::test]
async fn http3_data_after_trailers_is_a_connection_error() {
    let handler: H3Handler = std::sync::Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let response = http::Response::builder().status(StatusCode::OK).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(bytes::Bytes::from_static(b"body")).await;
            let mut trailers = http::HeaderMap::new();
            trailers.insert("x-checksum", "1".parse().unwrap());
            let _ = stream.send_trailers(&trailers).await;
            let _ = stream.send_data(bytes::Bytes::from_static(b"late")).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(request(
            Method::GET,
            format!("https://example.com:{}/late-data", server.addr.port()),
        ))
        .await
        .unwrap();
    let error = response.bytes().await.unwrap_err();
    assert!(matches!(error, http::Error::Http3(_)));
}

#[tokio::test]
async fn http3_unknown_unidirectional_stream_is_ignored() {
    let server = h3_server_unknown_uni(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.send(request(
            Method::GET,
            format!("https://example.com:{}/after-noise", server.addr.port()),
        )),
    )
    .await
    .expect("an unknown unidirectional stream must not close the connection")
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn http3_unknown_frame_split_across_writes_is_skipped() {
    use bytes::BytesMut;
    use http::http3::frame::{FrameType, encode_frame};

    let handler: H3Handler = std::sync::Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let mut encoded = BytesMut::new();
            encode_frame(FrameType::Unknown(0x21), b"abcdefgh", &mut encoded);
            let split = 5;
            let _ = stream.send_raw(&encoded[..split]).await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let _ = stream.send_raw(&encoded[split..]).await;
            let response = http::Response::builder().status(StatusCode::OK).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(request(
            Method::GET,
            format!("https://example.com:{}/unknown-frame", server.addr.port()),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn http3_streaming_request_body() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let body = http::RequestBody::stream(futures_util::stream::iter([
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"hello ")),
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"h3")),
    ]));

    let response = client
        .send(request(Method::POST, format!("https://example.com:{}/stream", server.addr.port())).with_body(body))
        .await
        .unwrap();

    assert_eq!(response.version(), Version::HTTP_3);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello h3");
}

#[tokio::test]
async fn http3_streaming_request_body_length_mismatch_is_rejected() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let body = http::RequestBody::stream(futures_util::stream::iter([Ok::<_, std::io::Error>(
        bytes::Bytes::from_static(b"short"),
    )]))
    .with_length(10);

    let error = client
        .send(request(Method::POST, format!("https://example.com:{}/stream", server.addr.port())).with_body(body))
        .await
        .unwrap_err();
    assert!(matches!(error, http::Error::Http3(http::Http3Error::InvalidResponse(_))));
}

#[tokio::test]
async fn qpack_static_accordion_is_rejected_without_unbounded_growth() {
    use std::sync::Arc;

    use bytes::BytesMut;
    use http::http3::frame::{self, FrameType};

    // A one-byte static-table reference expands to the full
    // `strict-transport-security` field (name + value + 32 bytes). The client
    // advertises a finite decoded field-section limit and a finite field count.
    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let mut block = vec![0x00, 0x00];
            block.extend(std::iter::repeat_n(0xFAu8, 200));
            let mut out = BytesMut::new();
            frame::encode_frame(FrameType::Headers, &block, &mut out);
            let _ = stream.send_raw(&out).await;
            let _ = stream.finish().await;
        })
    });

    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let error = client
        .send(request(
            Method::GET,
            format!("https://example.com:{}/accordion", server.addr.port()),
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(error, http::Error::Http3(http::Http3Error::InvalidResponse(_))),
        "unexpected error: {error:?}"
    );
}

#[tokio::test]
async fn stream_credit_is_replenished_for_many_requests() {
    let server = h3_server(echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    for index in 0..130 {
        let response = client
            .send(request(
                Method::GET,
                format!("https://example.com:{}/many/{index}", server.addr.port()),
            ))
            .await
            .expect("request should stay within stream credit");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.bytes().await.unwrap();
    }
}

#[tokio::test]
async fn qpack_trailer_accordion_is_rejected_without_unbounded_growth() {
    use std::sync::Arc;

    use bytes::BytesMut;
    use http::{
        Response,
        http3::frame::{self, FrameType},
    };

    // The same static-table expansion as the header accordion test, but in a
    // trailer field section after a normal response.
    let handler: H3Handler = Arc::new(|_request, mut stream| {
        Box::pin(async move {
            if stream.send_response(Response::from_text("body")).await.is_err() {
                return;
            }
            if stream.send_data(bytes::Bytes::from_static(b"body")).await.is_err() {
                return;
            }
            let mut block = vec![0x00, 0x00];
            block.extend(std::iter::repeat_n(0xFAu8, 200));
            let mut out = BytesMut::new();
            frame::encode_frame(FrameType::Headers, &block, &mut out);
            let _ = stream.send_raw(&out).await;
            let _ = stream.finish().await;
        })
    });

    let server = h3_server(handler).await;
    let client = client_with_ca()
        .dns_resolver(example_dns())
        .http3(Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(request(
            Method::GET,
            format!("https://example.com:{}/trailer-accordion", server.addr.port()),
        ))
        .await
        .unwrap();
    let error = response.bytes().await.unwrap_err();
    assert!(
        matches!(error, http::Error::Http3(http::Http3Error::InvalidResponse(_))),
        "unexpected error: {error:?}"
    );
}
