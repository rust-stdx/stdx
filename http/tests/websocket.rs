#![cfg(feature = "websocket")]

mod common;

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use common::{
    StaticDns, client_with_ca,
    websocket::{
        AcceptMode, SubprotocolMode, WsConfig, WsHandler, close_handler, echo_handler, fragmented_handler,
        header_echo_handler, mask_capture_handler, raw_handler, ws_server, ws_server_with, wss_server,
    },
};
use futures_util::{SinkExt, StreamExt};
use http::{
    Client, CloseCode, Error, Message, StatusCode, TimeoutPhase, WebSocketConfig, WebSocketError, WebSocketRequest,
    WebSocketTimeoutPhase,
};
#[cfg(feature = "http2")]
use http::{Version, WebSocketHttp2};

fn example_dns() -> StaticDns {
    StaticDns::new().with("example.com", vec![std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)])
}

#[tokio::test]
async fn text_echo() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/chat")))
        .await
        .unwrap();

    ws.send_text("hello").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("hello".into()));

    ws.close(CloseCode::NORMAL, "bye").await.unwrap();
}

#[tokio::test]
async fn binary_echo() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/chat")))
        .await
        .unwrap();

    ws.send_binary(vec![1u8, 2, 3]).await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Binary(vec![1u8, 2, 3].into()));

    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn fragmented_message_is_reassembled() {
    let server = ws_server(fragmented_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    assert_eq!(ws.receive().await.unwrap(), Message::ping("mid"));
    assert_eq!(ws.receive().await.unwrap(), Message::Text("hello world".into()));

    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn server_close_is_reported() {
    let server = ws_server(close_handler(1000, "done")).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    let error = ws.receive().await.unwrap_err();
    match error {
        WebSocketError::Closed {
            code,
            reason,
        } => {
            assert_eq!(code, Some(CloseCode::NORMAL));
            assert_eq!(reason, "done");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(ws.close_code(), Some(CloseCode::NORMAL));
    assert_eq!(ws.close_reason(), Some("done"));
}

#[tokio::test]
async fn handshake_rejects_wrong_accept() {
    let config = WsConfig {
        accept: AcceptMode::Wrong,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn handshake_rejects_missing_upgrade() {
    let config = WsConfig {
        include_upgrade: false,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn handshake_rejects_unrequested_extension() {
    let config = WsConfig {
        extension: Some("permessage-deflate".into()),
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn subprotocol_is_negotiated() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).subprotocol("chat.v1"))
        .await
        .unwrap();
    assert_eq!(ws.subprotocol(), Some("chat.v1"));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn missing_subprotocol_is_rejected() {
    let config = WsConfig {
        subprotocol: SubprotocolMode::None,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).subprotocol("chat.v1"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn frames_sent_immediately_after_handshake_are_read() {
    let config = WsConfig {
        immediate_frames: Some(raw_text_frame("early").into()),
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("early".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn client_frames_use_distinct_masks() {
    let (handler, masks) = mask_capture_handler();
    let server = ws_server(handler).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    ws.send_text("one").await.unwrap();
    ws.send_text("two").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("ok".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();

    let masks = masks.lock().unwrap();
    assert_eq!(masks.len(), 2);
    assert_ne!(masks[0], masks[1], "mask keys must not be reused");
}

#[tokio::test]
async fn invalid_close_code_is_a_protocol_error() {
    let server = ws_server(raw_handler(&[0x88, 0x02, 0x03, 0xED])).await; // 1005
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();
    let error = ws.receive().await.unwrap_err();
    assert!(matches!(error, WebSocketError::Protocol(_)));
}

#[tokio::test]
async fn masked_server_frame_is_a_protocol_error() {
    // A masked text frame "x" with mask [1, 2, 3, 4].
    let server = ws_server(raw_handler(&[0x81, 0x81, 1, 2, 3, 4, b'x' ^ 1])).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();
    let error = ws.receive().await.unwrap_err();
    assert!(matches!(error, WebSocketError::Protocol(_)));
}

fn raw_text_frame(text: &str) -> Vec<u8> {
    let mut frame = vec![0x81, text.len() as u8];
    frame.extend_from_slice(text.as_bytes());
    frame
}

#[tokio::test]
async fn empty_text_message_is_sent_and_received() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    ws.send_text("").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::text(String::new()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn large_binary_message_is_fragmented_on_send() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    let data = vec![7u8; 1024 * 1024];
    ws.send_binary(data.clone()).await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Binary(data.into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn ping_gets_pong() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    ws.ping("hi").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Pong(Bytes::from_static(b"hi")));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn auto_pong_replies_to_server_ping() {
    let handler: WsHandler = Arc::new(|mut conn| {
        Box::pin(async move {
            let _ = conn.write_ping(b"check").await;
            let frame = conn.read_frame().await.unwrap();
            let ok = frame.is_pong() && frame.payload == Bytes::from_static(b"check");
            let _ = conn.write_text(if ok { "ok" } else { "bad" }).await;
            let _ = conn.read_frame().await;
        })
    });
    let server = ws_server(handler).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    assert_eq!(ws.receive().await.unwrap(), Message::ping("check"));
    assert_eq!(ws.receive().await.unwrap(), Message::Text("ok".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn split_sink_and_stream_work() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    let (mut sink, mut stream) = ws.split();
    sink.send(Message::text("hello")).await.unwrap();
    assert_eq!(stream.next().await.unwrap().unwrap(), Message::Text("hello".into()));
    sink.close().await.unwrap();
}

#[tokio::test]
async fn close_without_code_completes() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();
    ws.close_without_code().await.unwrap();
    assert!(ws.is_closed());
}

#[tokio::test]
async fn close_timeout_cleans_up_and_returns_ok() {
    let handler: WsHandler = Arc::new(|mut conn| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = conn.read_frame().await;
        })
    });
    let server = ws_server(handler).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).close_timeout(Duration::from_millis(50)))
        .await
        .unwrap();

    let started = Instant::now();
    ws.close(CloseCode::NORMAL, "bye").await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(ws.is_closed());
}

#[tokio::test]
async fn wss_echo() {
    let server = wss_server(WsConfig::default(), echo_handler(), &[b"http/1.1"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.wss_url("example.com", "/")))
        .await
        .unwrap();

    ws.send_text("secure").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("secure".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn untrusted_certificate_is_rejected() {
    let server = wss_server(WsConfig::default(), echo_handler(), &[b"http/1.1"]).await;
    let client = Client::new().dns_resolver(example_dns()).build().unwrap();
    let error = client
        .websocket(WebSocketRequest::new(server.wss_url("example.com", "/")))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Tls(_) | Error::Connect(_) | Error::Io(_)));
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_extended_connect() {
    let server = wss_server(WsConfig::default(), echo_handler(), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.wss_url("example.com", "/")).http2(WebSocketHttp2::Required))
        .await
        .unwrap();

    assert_eq!(ws.version(), Version::HTTP_2);
    ws.send_text("h2").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("h2".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_auto_falls_back_to_http1() {
    let config = WsConfig {
        enable_connect_protocol: false,
        ..WsConfig::default()
    };
    let server = wss_server(config, echo_handler(), &[b"h2", b"http/1.1"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let mut ws = client
        .websocket(
            WebSocketRequest::new(server.wss_url("example.com", "/"))
                .http2(WebSocketHttp2::Auto)
                .timeout(Duration::from_secs(2)),
        )
        .await
        .unwrap();

    assert_eq!(ws.version(), Version::HTTP_11);
    ws.send_text("fallback").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("fallback".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_required_fails_when_connect_protocol_is_not_enabled() {
    let config = WsConfig {
        enable_connect_protocol: false,
        ..WsConfig::default()
    };
    let server = wss_server(config, echo_handler(), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let error = client
        .websocket(
            WebSocketRequest::new(server.wss_url("example.com", "/"))
                .http2(WebSocketHttp2::Required)
                .timeout(Duration::from_secs(2)),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Http2(_)),
        "a server without SETTINGS_ENABLE_CONNECT_PROTOCOL must not be used for extended CONNECT: {error:?}"
    );
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_required_fails_without_h2() {
    let server = wss_server(WsConfig::default(), echo_handler(), &[b"http/1.1"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let error = client
        .websocket(WebSocketRequest::new(server.wss_url("example.com", "/")).http2(WebSocketHttp2::Required))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Connect(_) | Error::Tls(_) | Error::Io(_)));
}

#[tokio::test]
async fn handshake_error_exposes_status_and_body() {
    let config = WsConfig {
        status: Some(StatusCode::UNAUTHORIZED),
        body: Bytes::from_static(b"nope"),
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();

    match error {
        Error::WebSocketHandshake(error) => {
            assert_eq!(error.status(), Some(StatusCode::UNAUTHORIZED));
            assert_eq!(error.body(), b"nope");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn request_headers_and_origin_are_sent() {
    let server = ws_server(header_echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(
            WebSocketRequest::new(server.ws_url("/"))
                .header("authorization", "Bearer token")
                .origin("https://example.com"),
        )
        .await
        .unwrap();

    assert_eq!(
        ws.receive().await.unwrap(),
        Message::Text("Bearer token|https://example.com".into())
    );
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn reserved_header_is_rejected() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).header("sec-websocket-key", "x"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketUrl(_)));
}

#[tokio::test]
async fn invalid_urls_are_rejected() {
    let client = Client::default();

    assert!(matches!(
        client
            .websocket(WebSocketRequest::new("ws://example.com/#frag"))
            .await
            .unwrap_err(),
        Error::WebSocketUrl(_)
    ));
    assert!(matches!(
        client
            .websocket(WebSocketRequest::new("ws://user:pass@example.com/"))
            .await
            .unwrap_err(),
        Error::WebSocketUrl(_)
    ));
    assert!(matches!(
        client.websocket(WebSocketRequest::new("/relative")).await.unwrap_err(),
        Error::InvalidUrl(_)
    ));
}

#[tokio::test]
async fn relative_url_uses_base_url() {
    let server = ws_server(echo_handler()).await;
    let client = Client::new().base_url(server.ws_url("/base")).build().unwrap();
    let mut ws = client.websocket(WebSocketRequest::new("/chat")).await.unwrap();

    ws.send_text("hi").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("hi".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn http_url_is_mapped_to_ws() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let url = server.ws_url("/").replace("ws://", "http://");
    let mut ws = client.websocket(WebSocketRequest::new(url)).await.unwrap();

    ws.send_text("mapped").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("mapped".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn handshake_headers_timeout_is_reported() {
    let config = WsConfig {
        handshake_delay: Some(Duration::from_millis(500)),
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).headers_timeout(Duration::from_millis(50)))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Headers
        }
    ));
}

#[tokio::test]
async fn read_timeout_is_reported() {
    let server = ws_server(raw_handler(&[])).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).read_timeout(Duration::from_millis(50)))
        .await
        .unwrap();

    let error = ws.receive().await.unwrap_err();
    assert!(matches!(
        error,
        WebSocketError::Timeout {
            phase: WebSocketTimeoutPhase::Read
        }
    ));
}

#[tokio::test]
async fn per_host_limit_counts_websockets_and_drop_releases_it() {
    let server = ws_server(echo_handler()).await;
    let client = Client::new()
        .max_connections_per_host(1)
        .acquire_timeout(Duration::from_millis(50))
        .build()
        .unwrap();

    let first = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Timeout {
            phase: TimeoutPhase::Acquire
        }
    ));

    drop(first);
    let second = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();
    drop(second);
}

#[tokio::test]
async fn dropping_a_websocket_closes_the_server_connection() {
    let closed = Arc::new(tokio::sync::Notify::new());
    let handler_closed = closed.clone();
    let handler: WsHandler = Arc::new(move |mut conn| {
        let closed = handler_closed.clone();
        Box::pin(async move {
            let _ = conn.read_frame().await;
            closed.notify_one();
        })
    });
    let server = ws_server(handler).await;
    let client = Client::default();
    let ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    drop(ws);

    tokio::time::timeout(Duration::from_secs(2), closed.notified())
        .await
        .unwrap();
}

async fn expect_protocol_error(frame: &'static [u8]) -> WebSocketError {
    let server = ws_server(raw_handler(frame)).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), ws.receive())
        .await
        .unwrap()
        .unwrap_err()
}

#[tokio::test]
async fn rsv_bits_are_a_protocol_error() {
    assert!(matches!(
        expect_protocol_error(&[0xC1, 0x01, b'x']).await,
        WebSocketError::Protocol(_)
    ));
}

#[tokio::test]
async fn unknown_opcode_is_a_protocol_error() {
    assert!(matches!(
        expect_protocol_error(&[0x83, 0x00]).await,
        WebSocketError::Protocol(_)
    ));
}

#[tokio::test]
async fn continuation_without_start_is_a_protocol_error() {
    assert!(matches!(
        expect_protocol_error(&[0x80, 0x01, b'x']).await,
        WebSocketError::Protocol(_)
    ));
}

#[tokio::test]
async fn fragmented_control_frame_is_a_protocol_error() {
    assert!(matches!(
        expect_protocol_error(&[0x09, 0x00]).await,
        WebSocketError::Protocol(_)
    ));
}

#[tokio::test]
async fn oversized_control_frame_is_a_protocol_error() {
    assert!(matches!(
        expect_protocol_error(&[0x89, 0x7E, 0x00, 0x7E]).await,
        WebSocketError::Protocol(_)
    ));
}

#[tokio::test]
async fn invalid_utf8_text_is_a_protocol_error() {
    assert!(matches!(
        expect_protocol_error(&[0x81, 0x01, 0xFF]).await,
        WebSocketError::InvalidUtf8
    ));
}

#[tokio::test]
async fn invalid_close_reason_is_invalid_utf8() {
    assert!(matches!(
        expect_protocol_error(&[0x88, 0x03, 0x03, 0xE8, 0xFF]).await,
        WebSocketError::InvalidUtf8
    ));
}

#[tokio::test]
async fn one_byte_close_payload_is_a_protocol_error() {
    assert!(matches!(
        expect_protocol_error(&[0x88, 0x01, 0x03]).await,
        WebSocketError::Protocol(_)
    ));
}

#[tokio::test]
async fn new_data_frame_mid_message_is_a_protocol_error() {
    assert!(matches!(
        expect_protocol_error(&[0x01, 0x01, b'a', 0x81, 0x01, b'b']).await,
        WebSocketError::Protocol(_)
    ));
}

#[tokio::test]
async fn oversized_frame_is_rejected() {
    const FRAME: [u8; 18] = [0x82, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let server = ws_server(raw_handler(&FRAME)).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).config(WebSocketConfig::default().max_frame_size(8)))
        .await
        .unwrap();

    let error = ws.receive().await.unwrap_err();
    assert!(matches!(error, WebSocketError::FrameTooBig { .. }));
}

#[tokio::test]
async fn oversized_message_is_rejected() {
    const FRAME: [u8; 18] = [0x82, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let server = ws_server(raw_handler(&FRAME)).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).config(WebSocketConfig::default().max_message_size(8)))
        .await
        .unwrap();

    let error = ws.receive().await.unwrap_err();
    assert!(matches!(error, WebSocketError::MessageTooBig { .. }));
}

#[tokio::test]
async fn too_many_fragments_are_rejected() {
    const FRAMES: [u8; 9] = [0x01, 0x01, b'a', 0x00, 0x01, b'b', 0x80, 0x01, b'c'];
    let server = ws_server(raw_handler(&FRAMES)).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).config(WebSocketConfig::default().max_fragments(2)))
        .await
        .unwrap();

    let error = ws.receive().await.unwrap_err();
    assert!(matches!(error, WebSocketError::Protocol(_)));
}

#[tokio::test]
async fn handshake_rejects_missing_accept() {
    let config = WsConfig {
        accept: AcceptMode::Missing,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn handshake_rejects_multiple_accepts() {
    let config = WsConfig {
        accept: AcceptMode::Multiple,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn handshake_rejects_prefix_accept() {
    let config = WsConfig {
        accept: AcceptMode::Prefix,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn handshake_rejects_missing_connection() {
    let config = WsConfig {
        include_connection: false,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn handshake_rejects_unrequested_subprotocol() {
    let config = WsConfig {
        subprotocol: SubprotocolMode::Wrong,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).subprotocol("chat.v1"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn handshake_rejects_multiple_subprotocols() {
    let config = WsConfig {
        subprotocol: SubprotocolMode::Multiple,
        ..WsConfig::default()
    };
    let server = ws_server_with(config, echo_handler()).await;
    let client = Client::default();
    let error = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).subprotocol("chat"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn abnormal_closure_is_reported() {
    let handler: WsHandler = Arc::new(|_conn| Box::pin(async {}));
    let server = ws_server(handler).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    let error = tokio::time::timeout(Duration::from_secs(2), ws.receive())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, WebSocketError::AbnormalClosure));
}

#[tokio::test]
async fn operations_after_close_report_already_closed() {
    let server = ws_server(echo_handler()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    ws.close(CloseCode::NORMAL, "").await.unwrap();
    assert!(ws.is_closed());
    assert!(matches!(ws.receive().await.unwrap_err(), WebSocketError::AlreadyClosed));
    assert!(matches!(ws.send_text("x").await.unwrap_err(), WebSocketError::AlreadyClosed));
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_rejects_unrequested_extension() {
    let config = WsConfig {
        extension: Some("permessage-deflate".into()),
        ..WsConfig::default()
    };
    let server = wss_server(config, echo_handler(), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let error = client
        .websocket(WebSocketRequest::new(server.wss_url("example.com", "/")).http2(WebSocketHttp2::Required))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::WebSocketHandshake(_)));
}

#[tokio::test]
async fn write_timeout_is_reported() {
    let handler: WsHandler = Arc::new(|mut conn| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = conn.read_frame().await;
        })
    });
    let server = ws_server(handler).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).write_timeout(Duration::from_millis(100)))
        .await
        .unwrap();

    let error = tokio::time::timeout(Duration::from_secs(5), ws.send_binary(vec![0u8; 16 * 1024 * 1024]))
        .await
        .unwrap()
        .unwrap_err();

    assert!(matches!(
        error,
        WebSocketError::Timeout {
            phase: WebSocketTimeoutPhase::Write
        }
    ));
}

#[tokio::test]
async fn every_fragment_uses_a_fresh_mask() {
    let masks = Arc::new(Mutex::new(Vec::new()));
    let handler_masks = masks.clone();
    let handler: WsHandler = Arc::new(move |mut conn| {
        let masks = handler_masks.clone();
        Box::pin(async move {
            loop {
                let frame = conn.read_frame().await.unwrap();
                if matches!(frame.opcode, 0x0..=0x2) {
                    if let Some(mask) = frame.mask {
                        masks.lock().unwrap().push(mask);
                    }
                    if frame.fin {
                        break;
                    }
                }
            }
            let _ = conn.write_text("ok").await;
            let _ = conn.read_frame().await;
        })
    });
    let server = ws_server(handler).await;
    let client = Client::default();
    let mut ws = client
        .websocket(
            WebSocketRequest::new(server.ws_url("/")).config(WebSocketConfig::default().write_frame_size(64 * 1024)),
        )
        .await
        .unwrap();

    ws.send_binary(vec![0u8; 3 * 64 * 1024]).await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("ok".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();

    let masks = masks.lock().unwrap();
    assert_eq!(masks.len(), 3);
    let unique: HashSet<_> = masks.iter().copied().collect();
    assert_eq!(unique.len(), masks.len(), "mask keys must not be reused");
}

#[tokio::test]
async fn read_timeout_fires_on_a_partial_frame() {
    let server = ws_server(raw_handler(&[0x81])).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")).read_timeout(Duration::from_millis(50)))
        .await
        .unwrap();

    let error = tokio::time::timeout(Duration::from_secs(2), ws.receive())
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        error,
        WebSocketError::Timeout {
            phase: WebSocketTimeoutPhase::Read
        }
    ));
}

#[tokio::test]
async fn invalid_utf8_text_sends_close_1007() {
    let captured = Arc::new(Mutex::new(None));
    let notify = Arc::new(tokio::sync::Notify::new());
    let handler_captured = captured.clone();
    let handler_notify = notify.clone();
    let handler: WsHandler = Arc::new(move |mut conn| {
        let captured = handler_captured.clone();
        let notify = handler_notify.clone();
        Box::pin(async move {
            let _ = conn.write_raw(&[0x81, 0x01, 0xFF]).await;
            let frame = conn.read_frame().await.unwrap();
            if frame.opcode == 0x8 && frame.payload.len() >= 2 {
                let code = u16::from_be_bytes([frame.payload[0], frame.payload[1]]);
                *captured.lock().unwrap() = Some(code);
                notify.notify_one();
            }
        })
    });
    let server = ws_server(handler).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();

    assert!(matches!(ws.receive().await.unwrap_err(), WebSocketError::InvalidUtf8));
    tokio::time::timeout(Duration::from_secs(2), notify.notified())
        .await
        .unwrap();
    assert_eq!(*captured.lock().unwrap(), Some(1007));
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_send_queue_overflow_fails_the_stream() {
    // The server grants no stream window, so DATA backs up in the client's
    // per-stream queue until the 1 MiB limit fails the stream explicitly.
    let config = WsConfig {
        initial_window: 0,
        ..WsConfig::default()
    };
    let server = wss_server(config, echo_handler(), &[b"h2"]).await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.wss_url("example.com", "/")).http2(WebSocketHttp2::Required))
        .await
        .unwrap();

    let payload = "x".repeat(64 * 1024);
    let (error, sends) = tokio::time::timeout(Duration::from_secs(5), async {
        for i in 0..32 {
            if let Err(error) = ws.send_text(payload.clone()).await {
                return (Some(error), i + 1);
            }
        }
        (None, 32)
    })
    .await
    .expect("sending must not hang");
    assert!(error.is_some(), "exceeding the 1 MiB queue must fail the stream");
    assert!(
        sends < 32,
        "the stream must fail before all 2 MiB is accepted (failed after {sends} sends)"
    );
}

#[tokio::test]
async fn fed_message_is_sent_before_close() {
    let opcodes = Arc::new(Mutex::new(Vec::new()));
    let recorded = opcodes.clone();
    let handler: WsHandler = Arc::new(move |mut conn| {
        let recorded = recorded.clone();
        Box::pin(async move {
            loop {
                let Ok(frame) = conn.read_frame().await else {
                    break;
                };
                recorded.lock().unwrap().push(frame.opcode);
                if frame.is_close() {
                    break;
                }
            }
        })
    });
    let server = ws_server(handler).await;
    let client = Client::new().build().unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(server.ws_url("/")))
        .await
        .unwrap();
    ws.feed(Message::text("final")).await.unwrap();
    let _ = ws.close(CloseCode::NORMAL, "bye").await;
    drop(ws);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let opcodes = opcodes.lock().unwrap().clone();
    let close = opcodes.iter().position(|opcode| *opcode == 0x8);
    let data = opcodes.iter().rposition(|opcode| matches!(*opcode, 0x0..=0x2));
    assert!(
        matches!((close, data), (Some(close), Some(data)) if data < close),
        "DATA must not follow Close: {opcodes:?}"
    );
}

#[tokio::test]
async fn invalid_ws_url_does_not_panic() {
    use std::panic::AssertUnwindSafe;

    use futures_util::FutureExt;

    let client = Client::new().build().unwrap();
    let result = AssertUnwindSafe(client.websocket(WebSocketRequest::new("ws://example.com/foo%")))
        .catch_unwind()
        .await;
    assert!(result.is_ok(), "Client::websocket panicked on an invalid percent escape");
    assert!(result.unwrap().is_err(), "an invalid percent escape must be an error");
}

#[test]
fn reserved_close_codes_cannot_be_sent() {
    for code in [1004, 1005, 1006, 1015, 1016, 2999, 5000] {
        assert!(!CloseCode::is_valid_send(code), "{code} must not be sendable");
    }
}
