//! Client-side WebSockets over HTTP/3 (RFC 9220).

#![cfg(all(
    feature = "server",
    feature = "websocket",
    feature = "http3",
    not(target_arch = "wasm32")
))]

mod common;

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};

use bytes::Bytes;
use common::{StaticDns, client_with_ca, server_config};
#[cfg(feature = "http2")]
use http::WebSocketHttp2;
use http::{
    CloseCode, Error, HeaderValue, Http3, HttpsRecord, Message, Method, Request, Response, StatusCode, Version,
    WebSocketError, WebSocketRequest, WebSocketTimeoutPhase,
    server::{
        Http3Server, Http3ServerConfig, HttpServer, HttpServerConfig, Router, WebSocketServerConfig,
        websocket::{ServerWebSocket, WebSocketUpgrade},
    },
};
use tokio::{
    net::TcpListener,
    sync::watch,
    time::{Duration, timeout},
};

struct Running {
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    fn stop(&self) {
        let _ = self.shutdown.send(true);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn echo_router() -> Router {
    Router::new()
        .websocket("/chat", |mut request: Request| async move {
            let upgrade = WebSocketUpgrade::from_request(&mut request)?;
            Ok::<_, Response>(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
                while let Ok(message) = socket.receive().await {
                    if matches!(message, Message::Text(_) | Message::Binary(_)) && socket.send(message).await.is_err() {
                        break;
                    }
                }
            }))
        })
        .get("/health", |_request: Request| async {
            Ok::<_, Response>(Response::from_text("ok"))
        })
}

fn dns() -> StaticDns {
    StaticDns::new().with("example.com", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
}

fn h3_handler<F>(handler: F) -> common::http3::H3Handler
where
    F: Fn(Request, common::http3::H3RequestStream) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync
        + 'static,
{
    Arc::new(handler)
}

fn ws_fin_handler() -> common::http3::H3Handler {
    h3_handler(|_request, mut stream| {
        Box::pin(async move {
            if !stream.is_extended_websocket() {
                return;
            }
            let response = Response::builder().status(StatusCode::OK).body(()).unwrap();
            if stream.send_response(response).await.is_ok() {
                let _ = stream.finish().await;
            }
        })
    })
}

fn ws_reset_handler() -> common::http3::H3Handler {
    h3_handler(|_request, mut stream| {
        Box::pin(async move {
            if !stream.is_extended_websocket() {
                return;
            }
            let response = Response::builder().status(StatusCode::OK).body(()).unwrap();
            if stream.send_response(response).await.is_ok() {
                // Let the client finish the handshake before resetting the
                // stream; an immediate reset can discard the 200 HEADERS.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = stream.reset(http::http3::H3_REQUEST_CANCELLED);
            }
        })
    })
}

fn ws_stall_handler() -> common::http3::H3Handler {
    h3_handler(|_request, mut stream| {
        Box::pin(async move {
            if !stream.is_extended_websocket() {
                return;
            }
            let response = Response::builder().status(StatusCode::OK).body(()).unwrap();
            let _ = stream.send_response(response).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        })
    })
}

fn ws_forbidden_header_handler() -> common::http3::H3Handler {
    h3_handler(|_request, mut stream| {
        Box::pin(async move {
            if !stream.is_extended_websocket() {
                return;
            }
            let response = Response::builder()
                .status(StatusCode::OK)
                .header("connection", "keep-alive")
                .body(())
                .unwrap();
            let _ = stream.send_response(response).await;
        })
    })
}

fn ws_url(port: u16) -> String {
    format!("wss://example.com:{port}/chat")
}

async fn serve_h3_only(router: Router, websocket: Option<WebSocketServerConfig>) -> (SocketAddr, Running) {
    let tls = server_config(&[b"h3"]);
    serve_h3_config(
        router,
        Http3ServerConfig {
            tls: Some(Arc::new(tls)),
            websocket,
            ..Default::default()
        },
    )
    .await
}

async fn serve_h3_config(router: Router, config: Http3ServerConfig) -> (SocketAddr, Running) {
    let server = Http3Server::new(router, config);
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = socket.local_addr().unwrap().port();
    let (shutdown, mut rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let _ = server
            .shutdown(async move {
                let _ = rx.changed().await;
            })
            .serve(socket)
            .await;
    });
    (
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        Running {
            shutdown,
            task,
        },
    )
}

async fn serve_h3_ws(router: Router) -> (SocketAddr, Running) {
    serve_h3_only(router, Some(WebSocketServerConfig::default())).await
}

async fn serve_dual(router: Router) -> (SocketAddr, Running, Running) {
    serve_dual_with(router.clone(), router).await
}

async fn serve_dual_with(http_router: Router, h3_router: Router) -> (SocketAddr, Running, Running) {
    serve_dual_full(http_router, h3_router, false).await
}

async fn serve_dual_advertised(router: Router) -> (SocketAddr, Running, Running) {
    serve_dual_full(router.clone(), router, true).await
}

async fn serve_dual_full(http_router: Router, h3_router: Router, advertise_h3: bool) -> (SocketAddr, Running, Running) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).unwrap();

    let http = HttpServer::new(
        http_router,
        HttpServerConfig {
            tls: Some(Arc::new(server_config(&[b"h2", b"http/1.1"]))),
            alt_svc: advertise_h3.then(|| HeaderValue::from_str(&format!("h3=\":{port}\"")).unwrap()),
            ..Default::default()
        },
    );
    let h3 = Http3Server::new(
        h3_router,
        Http3ServerConfig {
            tls: Some(Arc::new(server_config(&[b"h3"]))),
            ..Default::default()
        },
    );

    let (http_shutdown, mut http_rx) = watch::channel(false);
    let http_task = tokio::spawn(async move {
        let _ = http
            .shutdown(async move {
                let _ = http_rx.changed().await;
            })
            .serve(listener)
            .await;
    });
    let (h3_shutdown, mut h3_rx) = watch::channel(false);
    let h3_task = tokio::spawn(async move {
        let _ = h3
            .shutdown(async move {
                let _ = h3_rx.changed().await;
            })
            .serve(udp)
            .await;
    });

    (
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        Running {
            shutdown: http_shutdown,
            task: http_task,
        },
        Running {
            shutdown: h3_shutdown,
            task: h3_task,
        },
    )
}

#[tokio::test]
async fn required_h3_echoes() {
    let (address, _server) = serve_h3_ws(echo_router()).await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();

    let mut ws = client
        .websocket(
            WebSocketRequest::new(ws_url(address.port()))
                .http3(Http3::Required)
                .max_message_size(1024 * 1024),
        )
        .await
        .unwrap();
    assert_eq!(ws.version(), Version::HTTP_3);

    ws.send_text("h3").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("h3".into()));
    ws.send_binary(vec![1u8, 2, 3]).await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Binary(vec![1u8, 2, 3].into()));
    ws.close(CloseCode::NORMAL, "bye").await.unwrap();
}

#[tokio::test]
async fn required_h3_subprotocol_is_negotiated() {
    let router = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?.protocols(["chat.v2", "chat.v1"]);
        Ok::<_, Response>(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
            let name = socket.subprotocol().unwrap_or("none").to_owned();
            let _ = socket.send_text(name).await;
            let _ = socket.close_without_code().await;
        }))
    });
    let (address, _server) = serve_h3_ws(router).await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();

    let mut ws = client
        .websocket(
            WebSocketRequest::new(ws_url(address.port()))
                .http3(Http3::Required)
                .subprotocol("chat.v1")
                .subprotocol("chat.v2"),
        )
        .await
        .unwrap();
    assert_eq!(ws.subprotocol(), Some("chat.v2"));
    assert_eq!(ws.receive().await.unwrap(), Message::Text("chat.v2".into()));
}

#[tokio::test]
async fn required_h3_uses_the_server_default_limits() {
    let (address, _server) = serve_h3_only(
        echo_router(),
        Some(WebSocketServerConfig {
            connection: http::WebSocketConfig::server().max_message_size(8),
            max_buffered_bytes: 1024,
        }),
    )
    .await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(ws_url(address.port())).http3(Http3::Required))
        .await
        .unwrap();
    ws.send_binary(vec![0u8; 9]).await.unwrap();
    let error = timeout(Duration::from_secs(5), ws.receive())
        .await
        .expect("close timeout")
        .unwrap_err();
    assert!(error.is_closed(), "{error:?}");
}

#[tokio::test]
async fn auto_uses_an_existing_h3_connection() {
    let (address, _server) = serve_h3_ws(echo_router()).await;
    let client = client_with_ca().http3(Http3::Auto).dns_resolver(dns()).build().unwrap();

    // Establish a pooled HTTP/3 connection first.
    let response = client
        .send(
            Request::new(Method::GET, format!("https://example.com:{}/health", address.port()))
                .unwrap()
                .http3(Http3::Required),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();

    // With a live connection, Auto must pick HTTP/3 without any advertisement.
    let mut ws = client
        .websocket(WebSocketRequest::new(ws_url(address.port())))
        .await
        .unwrap();
    assert_eq!(ws.version(), Version::HTTP_3);
    ws.send_text("auto").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("auto".into()));
}

#[tokio::test]
async fn auto_without_a_hint_does_not_use_h3() {
    // Reserve a port that has no TCP listener; only UDP/QUIC is served.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let server = Http3Server::new(
        echo_router(),
        Http3ServerConfig {
            tls: Some(Arc::new(server_config(&[b"h3"]))),
            ..Default::default()
        },
    );
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    let (shutdown, mut rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let _ = server
            .shutdown(async move {
                let _ = rx.changed().await;
            })
            .serve(socket)
            .await;
    });
    let _server = Running {
        shutdown,
        task,
    };

    let client = client_with_ca().http3(Http3::Auto).dns_resolver(dns()).build().unwrap();
    let error = client.websocket(WebSocketRequest::new(ws_url(port))).await.unwrap_err();
    assert!(matches!(error, Error::Connect(_) | Error::Io(_) | Error::Dns(_)), "{error:?}");
}

#[tokio::test]
async fn required_h3_fails_when_the_setting_is_absent() {
    // No WebSocket support: the setting is not advertised.
    let (plain, _plain_server) = serve_h3_only(echo_router(), None).await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();
    let error = client
        .websocket(WebSocketRequest::new(ws_url(plain.port())).http3(Http3::Required))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            Error::Http3(http::Http3Error::ExtendedConnectNotSupported)
                | Error::Http3(http::Http3Error::InvalidResponse(_))
        ),
        "{error:?}"
    );
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http3_disabled_keeps_the_socket_on_tcp() {
    let (address, _http, _h3) = serve_dual(echo_router()).await;
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();
    let mut ws = client
        .websocket(
            WebSocketRequest::new(ws_url(address.port()))
                .http3(Http3::Disabled)
                .http2(WebSocketHttp2::Auto),
        )
        .await
        .unwrap();
    assert_ne!(ws.version(), Version::HTTP_3);
    ws.send_text("tcp").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("tcp".into()));
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn required_http2_skips_http3() {
    let (address, _http, _h3) = serve_dual(echo_router()).await;
    let client = client_with_ca().http3(Http3::Auto).dns_resolver(dns()).build().unwrap();

    // Make an h3 connection eligible so the only reason not to use it is the
    // explicit `http2(Required)`.
    let response = client
        .send(
            Request::new(Method::GET, format!("https://example.com:{}/health", address.port()))
                .unwrap()
                .http3(Http3::Required),
        )
        .await
        .unwrap();
    let _ = response.bytes().await.unwrap();

    let mut ws = client
        .websocket(WebSocketRequest::new(ws_url(address.port())).http2(WebSocketHttp2::Required))
        .await
        .unwrap();
    assert_eq!(ws.version(), Version::HTTP_2);
    ws.send_text("h2").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("h2".into()));
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn requiring_both_versions_is_a_configuration_error() {
    let (address, _server) = serve_h3_ws(echo_router()).await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();
    let error = client
        .websocket(
            WebSocketRequest::new(ws_url(address.port()))
                .http3(Http3::Required)
                .http2(WebSocketHttp2::Required),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cannot require both"), "{error}");
}

#[tokio::test]
async fn ws_scheme_cannot_require_http3() {
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();
    let error = client
        .websocket(WebSocketRequest::new("ws://example.com/chat").http3(Http3::Required))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("require a wss://"), "{error}");
}

#[tokio::test]
async fn repeated_h3_websockets_do_not_grow_live_memory() {
    use alloc_counter::counters;

    let (address, _server) = serve_h3_ws(echo_router()).await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();
    let url = ws_url(address.port());
    let cycle = || {
        let client = &client;
        let url = url.clone();
        async move {
            let mut ws = client
                .websocket(WebSocketRequest::new(url).http3(Http3::Required))
                .await
                .unwrap();
            ws.send_text("x").await.unwrap();
            let _ = ws.receive().await.unwrap();
            ws.close(CloseCode::NORMAL, "").await.unwrap();
        }
    };
    for _ in 0..5 {
        cycle().await;
    }
    let before = counters();
    for _ in 0..40 {
        cycle().await;
    }
    let after = counters();
    let growth = after.live_bytes - before.live_bytes;
    assert!(growth < 1024 * 1024, "live bytes grew by {growth}");
}

#[tokio::test]
async fn concurrent_h3_websockets_multiplex_on_one_connection() {
    let (address, _server) = serve_h3_ws(echo_router()).await;
    let client = Arc::new(
        client_with_ca()
            .http3(Http3::Required)
            .dns_resolver(dns())
            .build()
            .unwrap(),
    );
    let mut tasks = Vec::new();
    for index in 0..8 {
        let client = client.clone();
        let url = ws_url(address.port());
        tasks.push(tokio::spawn(async move {
            let mut ws = client
                .websocket(WebSocketRequest::new(url).http3(Http3::Required))
                .await
                .unwrap();
            let text = format!("stream {index}");
            ws.send_text(text.clone()).await.unwrap();
            assert_eq!(ws.receive().await.unwrap(), Message::Text(text.into()));
            ws.close(CloseCode::NORMAL, "").await.unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test]
async fn server_shutdown_closes_h3_websockets() {
    let (address, server) = serve_h3_ws(echo_router()).await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(ws_url(address.port())).http3(Http3::Required))
        .await
        .unwrap();
    server.stop();
    let error = timeout(Duration::from_secs(5), ws.receive())
        .await
        .expect("shutdown timeout")
        .unwrap_err();
    assert!(error.is_closed(), "{error:?}");
}

#[tokio::test]
async fn auto_falls_back_to_tcp_when_h3_answers_501() {
    let (address, _http, _h3) = serve_dual_with(
        echo_router(),
        Router::new()
            .get("/health", |_request: Request| async {
                Ok::<_, Response>(Response::from_text("ok"))
            })
            .any("/chat", |_request: Request| async {
                Ok::<_, Response>(Response::from(StatusCode::NOT_IMPLEMENTED))
            }),
    )
    .await;
    let client = client_with_ca().http3(Http3::Auto).dns_resolver(dns()).build().unwrap();

    // Make h3 eligible via a pooled connection.
    let response = client
        .send(
            Request::new(Method::GET, format!("https://example.com:{}/health", address.port()))
                .unwrap()
                .http3(Http3::Required),
        )
        .await
        .unwrap();
    let _ = response.bytes().await.unwrap();

    let mut ws = client
        .websocket(WebSocketRequest::new(ws_url(address.port())))
        .await
        .unwrap();
    assert_eq!(ws.version(), Version::HTTP_2);
    ws.send_text("fallback").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("fallback".into()));
}

#[tokio::test]
async fn auto_does_not_fall_back_on_an_authorization_failure() {
    let (address, _http, _h3) = serve_dual_with(
        echo_router(),
        Router::new()
            .get("/health", |_request: Request| async {
                Ok::<_, Response>(Response::from_text("ok"))
            })
            .any("/chat", |_request: Request| async {
                Ok::<_, Response>(Response::from(StatusCode::FORBIDDEN))
            }),
    )
    .await;
    let client = client_with_ca().http3(Http3::Auto).dns_resolver(dns()).build().unwrap();
    let response = client
        .send(
            Request::new(Method::GET, format!("https://example.com:{}/health", address.port()))
                .unwrap()
                .http3(Http3::Required),
        )
        .await
        .unwrap();
    let _ = response.bytes().await.unwrap();

    let error = client
        .websocket(WebSocketRequest::new(ws_url(address.port())))
        .await
        .unwrap_err();
    match error {
        Error::WebSocketHandshake(handshake) => {
            assert_eq!(handshake.status(), Some(StatusCode::FORBIDDEN));
        }
        other => panic!("expected a handshake error, got {other:?}"),
    }

    // The failed upgrade must have released its stream slot: the connection is
    // still usable for an ordinary HTTP/3 request.
    let response = client
        .send(
            Request::new(Method::GET, format!("https://example.com:{}/health", address.port()))
                .unwrap()
                .http3(Http3::Required),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();
}

#[tokio::test]
async fn global_h3_required_forces_h3_for_auto_sockets() {
    let (address, _server) = serve_h3_ws(echo_router()).await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(ws_url(address.port())))
        .await
        .unwrap();
    assert_eq!(ws.version(), Version::HTTP_3);
    ws.send_text("forced").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("forced".into()));
}

#[tokio::test]
async fn global_h3_disabled_rejects_a_required_socket() {
    let (address, _server) = serve_h3_ws(echo_router()).await;
    let client = client_with_ca()
        .http3(Http3::Disabled)
        .dns_resolver(dns())
        .build()
        .unwrap();
    let error = client
        .websocket(WebSocketRequest::new(ws_url(address.port())).http3(Http3::Required))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Http3(http::Http3Error::Unsupported)), "{error:?}");
}

#[tokio::test]
async fn auto_uses_h3_when_the_origin_advertises_it() {
    let (address, _http, _h3) = serve_dual_advertised(echo_router()).await;
    let client = client_with_ca().http3(Http3::Auto).dns_resolver(dns()).build().unwrap();

    // Learn Alt-Svc from a TCP response without using HTTP/3 for that request.
    let response = client
        .send(
            Request::new(Method::GET, format!("https://example.com:{}/health", address.port()))
                .unwrap()
                .http3(Http3::Disabled),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.bytes().await.unwrap();

    let mut ws = client
        .websocket(WebSocketRequest::new(ws_url(address.port())))
        .await
        .unwrap();
    assert_eq!(ws.version(), Version::HTTP_3);
    ws.send_text("advertised").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("advertised".into()));
}

#[tokio::test]
async fn independent_h3_server_echoes() {
    let server = common::http3::h3_server(common::http3::ws_echo_handler()).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(format!("wss://example.com:{}/ws", server.addr.port())).http3(Http3::Required))
        .await
        .unwrap();
    assert_eq!(ws.version(), Version::HTTP_3);

    ws.send_text("independent").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("independent".into()));
    ws.send_binary(vec![9u8, 8, 7]).await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Binary(vec![9u8, 8, 7].into()));
    ws.ping("p").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Pong(Bytes::from_static(b"p")));
    ws.close(CloseCode::NORMAL, "done").await.unwrap();
}

#[tokio::test]
async fn h3_fin_without_close_is_an_abnormal_closure() {
    let server = common::http3::h3_server(ws_fin_handler()).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(format!("wss://example.com:{}/ws", server.addr.port())).http3(Http3::Required))
        .await
        .unwrap();
    let error = timeout(Duration::from_secs(5), ws.receive())
        .await
        .expect("read timeout")
        .unwrap_err();
    assert!(matches!(error, WebSocketError::AbnormalClosure), "{error:?}");
}

#[tokio::test]
async fn h3_stream_reset_is_an_io_error() {
    let server = common::http3::h3_server(ws_reset_handler()).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(format!("wss://example.com:{}/ws", server.addr.port())).http3(Http3::Required))
        .await
        .unwrap();
    let error = timeout(Duration::from_secs(5), ws.receive())
        .await
        .expect("read timeout")
        .unwrap_err();
    assert!(
        matches!(error, WebSocketError::Io(_) | WebSocketError::AbnormalClosure),
        "{error:?}"
    );
}

#[tokio::test]
async fn h3_idle_read_timeout_is_reported() {
    let server = common::http3::h3_server(ws_stall_handler()).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let mut ws = client
        .websocket(
            WebSocketRequest::new(format!("wss://example.com:{}/ws", server.addr.port()))
                .http3(Http3::Required)
                .read_timeout(Duration::from_millis(100)),
        )
        .await
        .unwrap();
    let error = timeout(Duration::from_secs(5), ws.receive())
        .await
        .expect("timeout")
        .unwrap_err();
    assert!(
        matches!(
            error,
            WebSocketError::Timeout {
                phase: WebSocketTimeoutPhase::Read
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn auto_uses_h3_from_an_https_record() {
    let server = common::http3::h3_server(common::http3::ws_echo_handler()).await;
    let resolver = StaticDns::new()
        .with("example.com", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
        .with_https(
            "example.com",
            vec![HttpsRecord {
                priority: 1,
                target: None,
                port: None,
                alpn: vec!["h3".into()],
                no_default_alpn: false,
                ipv4_hint: Vec::new(),
                ipv6_hint: Vec::new(),
            }],
        );
    let client = client_with_ca()
        .dns_resolver(resolver)
        .http3(Http3::Auto)
        .build()
        .unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(format!("wss://example.com:{}/ws", server.addr.port())))
        .await
        .unwrap();
    assert_eq!(ws.version(), Version::HTTP_3);
    ws.send_text("rr").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("rr".into()));
}

#[tokio::test]
async fn h3_tunnel_is_not_limited_by_max_body_bytes() {
    let tls = server_config(&[b"h3"]);
    let (address, _server) = serve_h3_config(
        echo_router(),
        Http3ServerConfig {
            tls: Some(Arc::new(tls)),
            max_body_bytes: 16,
            ..Default::default()
        },
    )
    .await;
    let client = client_with_ca()
        .http3(Http3::Required)
        .dns_resolver(dns())
        .build()
        .unwrap();
    let mut ws = client
        .websocket(WebSocketRequest::new(ws_url(address.port())).http3(Http3::Required))
        .await
        .unwrap();
    let text = "x".repeat(4096);
    ws.send_text(text.clone()).await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text(text.into()));
}

#[tokio::test]
async fn h3_rejects_connection_specific_response_headers() {
    let server = common::http3::h3_server(ws_forbidden_header_handler()).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(Http3::Required)
        .build()
        .unwrap();
    let error = client
        .websocket(WebSocketRequest::new(format!("wss://example.com:{}/ws", server.addr.port())).http3(Http3::Required))
        .await
        .unwrap_err();
    match error {
        // QPACK already rejects connection-specific fields; the explicit check
        // in the WebSocket response validation is defense in depth.
        Error::Http3(http::Http3Error::InvalidResponse(_)) | Error::WebSocketHandshake(_) => {}
        other => panic!("expected an invalid-response error, got {other:?}"),
    }
}
