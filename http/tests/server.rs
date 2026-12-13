#![cfg(all(feature = "server", not(target_arch = "wasm32")))]
#![allow(clippy::result_large_err)]

mod common;

#[cfg(any(feature = "http2", feature = "http3"))]
use std::net::IpAddr;
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

#[cfg(any(feature = "http2", feature = "http3"))]
use common::{StaticDns, client_with_ca, server_config};
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
use http::HeaderValue;
#[cfg(feature = "http2")]
use http::server::Http2Config;
#[cfg(feature = "http3")]
use http::server::{Http3Config, Http3Server, Http3ServerConfig};
use http::{
    Client, Method, Request, Response, StatusCode,
    server::{Http1Config, HttpServer, HttpServerConfig, Next, Router},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
    task::JoinHandle,
    time::timeout,
};

fn addr() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

#[cfg(any(feature = "http2", feature = "http3"))]
fn dns() -> StaticDns {
    StaticDns::new().with("example.com", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
}

async fn echo_handler(req: Request) -> Result<Response, Response> {
    let body = req.bytes().await?;
    Ok(Response::new(body))
}

struct Running {
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<Result<(), http::server::Error>>,
}

impl Running {
    fn signal(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    async fn wait(self) {
        self.task.await.expect("server task panicked").expect("server failed");
    }

    async fn shutdown(self) {
        self.signal();
        self.wait().await;
    }
}

async fn wait_shutdown(mut rx: watch::Receiver<bool>) {
    let _ = rx.changed().await;
}

fn run_http<L>(server: HttpServer, listener: L) -> Running
where
    L: http::server::IntoHttpListener + Send + 'static,
{
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(server.shutdown(wait_shutdown(rx)).serve(listener));
    Running {
        shutdown_tx: shutdown,
        task,
    }
}

async fn serve(handler: impl http::server::IntoHandler) -> (SocketAddr, Running) {
    let server = HttpServer::new(
        handler,
        HttpServerConfig {
            http2: None,
            ..Default::default()
        },
    );
    serve_with(server).await
}

async fn serve_with(server: HttpServer) -> (SocketAddr, Running) {
    let listener = tokio::net::TcpListener::bind(addr()).await.unwrap();
    let address = listener.local_addr().unwrap();
    (address, run_http(server, listener))
}

#[cfg(feature = "http3")]
fn run_http3(server: Http3Server, socket: std::net::UdpSocket) -> Running {
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(server.shutdown(wait_shutdown(rx)).serve(socket));
    Running {
        shutdown_tx: shutdown,
        task,
    }
}

#[cfg(feature = "http3")]
async fn serve_h3(server: Http3Server) -> (SocketAddr, Running) {
    let socket = std::net::UdpSocket::bind(addr()).unwrap();
    let address = socket.local_addr().unwrap();
    (address, run_http3(server, socket))
}

#[tokio::test]
async fn http1_router_params_and_echo() {
    let app = Router::new()
        .get("/hello/{name}", |req: Request| async move {
            let name = req.param("name").unwrap_or("world").to_owned();
            Ok::<_, Response>(Response::from_text(format!("hello {name}")))
        })
        .post("/echo", echo_handler);
    let (address, handle) = serve(app).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(common::request(Method::GET, format!("http://{address}/hello/alice")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello alice");

    let response = client
        .send(common::request(Method::POST, format!("http://{address}/echo")).with_body("payload"))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"payload");

    handle.shutdown().await;
}

#[tokio::test]
async fn http1_not_found_and_method_not_allowed() {
    let app = Router::new().get("/only-get", |_| async { Ok::<_, Response>(Response::from_text("ok")) });
    let (address, handle) = serve(app).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(common::request(Method::GET, format!("http://{address}/missing")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = client
        .send(common::request(Method::POST, format!("http://{address}/only-get")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get("allow").unwrap(), "GET");

    handle.shutdown().await;
}

#[tokio::test]
async fn http1_head_has_no_body() {
    let app = Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("hello")) });
    let (address, handle) = serve(app).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(common::request(Method::HEAD, format!("http://{address}/")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.bytes().await.unwrap().is_empty());

    handle.shutdown().await;
}

#[tokio::test]
async fn http1_chunked_request_body() {
    let (address, handle) = serve(Router::new().post("/echo", echo_handler)).await;
    let client = Client::new().build().unwrap();

    let body = http::RequestBody::stream(futures_util::stream::iter([
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"hello ")),
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"world")),
    ]));
    let response = client
        .send(common::request(Method::POST, format!("http://{address}/echo")).with_body(body))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello world");

    handle.shutdown().await;
}

#[tokio::test]
async fn http1_query_method() {
    let app = Router::new().query("/search", |req: Request| async move {
        let body = req.bytes().await?;
        Ok::<_, Response>(Response::new(body))
    });
    let (address, handle) = serve(app).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(
            common::request(Method::QUERY, format!("http://{address}/search"))
                .header("content-type", "text/plain")
                .with_body("query"),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&response.bytes().await.unwrap()[..], b"query");

    handle.shutdown().await;
}

async fn require_auth(req: Request, next: Next) -> Result<Response, Response> {
    if req.headers().get("x-auth").is_none() {
        return Err(Response::from(StatusCode::UNAUTHORIZED));
    }
    next.run(req).await
}

#[tokio::test]
async fn middleware_can_reject_and_continue() {
    let app = Router::new()
        .get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) })
        .middleware(require_auth);
    let (address, handle) = serve(app).await;
    let client = Client::new().build().unwrap();

    let response = client
        .send(common::request(Method::GET, format!("http://{address}/")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = client
        .send(common::request(Method::GET, format!("http://{address}/")).header("x-auth", "yes"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    handle.shutdown().await;
}

#[tokio::test]
async fn server_shutdown_unblocks_keep_alive() {
    let (address, handle) =
        serve(Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) })).await;
    let client = Client::new().build().unwrap();
    let _ = client
        .send(common::request(Method::GET, format!("http://{address}/")))
        .await
        .unwrap();
    timeout(Duration::from_secs(2), handle.shutdown())
        .await
        .expect("shutdown should not wait for the keep-alive timeout");
}

#[tokio::test]
async fn graceful_shutdown_completes_in_flight_request() {
    let started = Arc::new(tokio::sync::Notify::new());
    let app = Router::new().get("/slow", {
        let started = started.clone();
        move |_request: Request| {
            let started = started.clone();
            async move {
                started.notify_one();
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok::<_, Response>(Response::from_text("done"))
            }
        }
    });
    let (address, running) = serve(app).await;
    let client = Client::new().build().unwrap();
    let request = tokio::spawn(async move {
        client
            .send(common::request(Method::GET, format!("http://{address}/slow")))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("handler did not start");
    running.signal();
    let body = timeout(Duration::from_secs(2), request)
        .await
        .expect("in-flight request should finish")
        .unwrap();
    assert_eq!(&body[..], b"done");
    running.wait().await;
}

#[tokio::test]
async fn shutdown_timeout_aborts_stuck_connection() {
    let started = Arc::new(tokio::sync::Notify::new());
    let app = Router::new().get("/stuck", {
        let started = started.clone();
        move |_request: Request| {
            let started = started.clone();
            async move {
                started.notify_one();
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok::<_, Response>(Response::from_text("late"))
            }
        }
    });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            shutdown_timeout: Duration::from_millis(100),
            http2: None,
            ..Default::default()
        },
    );
    let (address, running) = serve_with(server).await;
    let client = Client::new().build().unwrap();
    let request = tokio::spawn(async move {
        client
            .send(common::request(Method::GET, format!("http://{address}/stuck")))
            .await
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("handler did not start");
    running.signal();
    timeout(Duration::from_secs(2), running.wait())
        .await
        .expect("server should abort stuck connections");
    request.abort();
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_echo_over_tls() {
    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        Router::new().post("/echo", echo_handler),
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let port = address.port();
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();

    let response = client
        .send(common::request(Method::POST, format!("https://example.com:{port}/echo")).with_body("h2 payload"))
        .await
        .unwrap();
    assert_eq!(response.version(), http::Version::HTTP_2);
    assert_eq!(&response.bytes().await.unwrap()[..], b"h2 payload");

    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_echo_over_quic() {
    let tls = Arc::new(server_config(&[b"h3"]));
    let (address, handle) = serve_h3(Http3Server::new(
        Router::new().post("/echo", echo_handler),
        Http3ServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    ))
    .await;
    let port = address.port();
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(common::request(Method::POST, format!("https://example.com:{port}/echo")).with_body("h3 payload"))
        .await
        .unwrap();
    assert_eq!(response.version(), http::Version::HTTP_3);
    assert_eq!(&response.bytes().await.unwrap()[..], b"h3 payload");

    handle.shutdown().await;
}

async fn raw_request(address: SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut response = Vec::new();
    let _ = timeout(Duration::from_secs(2), stream.read_to_end(&mut response)).await;
    String::from_utf8_lossy(&response).into_owned()
}

async fn raw_server(config: Http1Config) -> (SocketAddr, Running) {
    raw_server_with(HttpServerConfig {
        http1: Some(config),
        http2: None,
        ..Default::default()
    })
    .await
}

async fn raw_server_with(config: HttpServerConfig) -> (SocketAddr, Running) {
    let server = HttpServer::new(Router::new().get("/", echo_handler).post("/", echo_handler), config);
    serve_with(server).await
}

#[tokio::test]
async fn http1_rejects_transfer_encoding_with_content_length() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let response = raw_request(
        address,
        b"POST / HTTP/1.1\r\nHost: example\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_rejects_duplicate_content_length() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let response = raw_request(
        address,
        b"POST / HTTP/1.1\r\nHost: example\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\na",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_rejects_get_body() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let response = raw_request(address, b"GET / HTTP/1.1\r\nHost: example\r\nContent-Length: 1\r\n\r\na").await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_requires_host() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let response = raw_request(address, b"GET / HTTP/1.1\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_rejects_oversized_headers() {
    let (address, handle) = raw_server(Http1Config {
        max_header_bytes: 256,
        ..Default::default()
    })
    .await;
    let mut request = b"GET / HTTP/1.1\r\nHost: example\r\n".to_vec();
    for _ in 0..100 {
        request.extend_from_slice(b"x-test: 0123456789\r\n");
    }
    request.extend_from_slice(b"\r\n");
    let response = raw_request(address, &request).await;
    assert!(response.starts_with("HTTP/1.1 431"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_rejects_oversized_body() {
    let (address, handle) = raw_server_with(HttpServerConfig {
        max_body_bytes: 4,
        http1: Some(Http1Config::default()),
        http2: None,
        ..Default::default()
    })
    .await;
    let response = raw_request(address, b"POST / HTTP/1.1\r\nHost: example\r\nContent-Length: 5\r\n\r\nhello").await;
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_query_requires_content_type() {
    let app = Router::new().query("/search", |_| async { Ok::<_, Response>(Response::from_text("ok")) });
    let (address, handle) = serve(app).await;
    let response = raw_request(
        address,
        b"QUERY /search HTTP/1.1\r\nHost: example\r\nContent-Length: 1\r\n\r\nq",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_header_timeout_closes_slow_client() {
    let (address, handle) = raw_server_with(HttpServerConfig {
        header_read_timeout: Duration::from_millis(100),
        idle_timeout: Duration::from_millis(100),
        http1: Some(Http1Config::default()),
        http2: None,
        ..Default::default()
    })
    .await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\nHost: example\r\n").await.unwrap();
    let mut response = Vec::new();
    let _ = timeout(Duration::from_secs(2), stream.read_to_end(&mut response)).await;
    assert!(response.is_empty() || String::from_utf8_lossy(&response).starts_with("HTTP/1.1 408"));
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_absolute_form_host_mismatch_is_rejected() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let response = raw_request(address, b"GET http://other.example/ HTTP/1.1\r\nHost: example\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_rejects_oversized_body() {
    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        Router::new().post("/echo", echo_handler),
        HttpServerConfig {
            max_body_bytes: 4,
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let port = address.port();
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();

    let response = client
        .send(common::request(Method::POST, format!("https://example.com:{port}/echo")).with_body("hello"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_router_params() {
    let tls = Arc::new(server_config(&[b"h2"]));
    let app = Router::new().get("/hello/{name}", |req: Request| async move {
        let name = req.param("name").unwrap_or("world").to_owned();
        Ok::<_, Response>(Response::from_text(format!("hello {name}")))
    });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let port = address.port();
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();
    let response = client
        .send(common::request(Method::GET, format!("https://example.com:{port}/hello/bob")))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello bob");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_query_and_oversized_body() {
    let tls = Arc::new(server_config(&[b"h3"]));
    let app = Router::new().query("/search", echo_handler).post("/echo", echo_handler);
    let server = Http3Server::new(
        app,
        Http3ServerConfig {
            max_body_bytes: 4,
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let port = address.port();
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(common::request(Method::POST, format!("https://example.com:{port}/echo")).with_body("hello"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let response = client
        .send(
            common::request(Method::QUERY, format!("https://example.com:{port}/search"))
                .header("content-type", "text/plain")
                .with_body("q"),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&response.bytes().await.unwrap()[..], b"q");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn two_servers_can_run_independently() {
    let quic_tls = Arc::new(server_config(&[b"h3"]));
    let tcp_tls = Arc::new(server_config(&[b"h3", b"h2", b"http/1.1"]));
    let app = Router::new().post("/echo", echo_handler);
    let (h3_address, h3_handle) = serve_h3(Http3Server::new(
        app.clone(),
        Http3ServerConfig {
            tls: Some(quic_tls),
            ..Default::default()
        },
    ))
    .await;
    let h3_port = h3_address.port();
    let alt_svc = HeaderValue::from_str(&format!("h3=\":{h3_port}\"; ma=86400")).unwrap();
    let http = HttpServer::new(
        app,
        HttpServerConfig {
            tls: Some(tcp_tls),
            alt_svc: Some(alt_svc),
            ..Default::default()
        },
    );
    let (_http_address, http_handle) = serve_with(http).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();
    let response = client
        .send(common::request(Method::POST, format!("https://example.com:{h3_port}/echo")).with_body("both"))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"both");
    http_handle.shutdown().await;
    h3_handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn tcp_responses_advertise_alt_svc() {
    let quic_tls = Arc::new(server_config(&[b"h3"]));
    let tcp_tls = Arc::new(server_config(&[b"h3", b"h2", b"http/1.1"]));
    let app = Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) });
    let (h3_address, h3_handle) = serve_h3(Http3Server::new(
        app.clone(),
        Http3ServerConfig {
            tls: Some(quic_tls),
            ..Default::default()
        },
    ))
    .await;
    let udp_port = h3_address.port();
    let alt_svc = HeaderValue::from_str(&format!("h3=\":{udp_port}\"; ma=86400")).unwrap();
    let http = HttpServer::new(
        app,
        HttpServerConfig {
            tls: Some(tcp_tls),
            alt_svc: Some(alt_svc),
            ..Default::default()
        },
    );
    let (address, http_handle) = serve_with(http).await;
    let port = address.port();
    let client = client_with_ca()
        .dns_resolver(dns())
        .http2(false)
        .http3(http::Http3::Disabled)
        .build()
        .unwrap();
    let response = client
        .send(common::request(Method::GET, format!("https://example.com:{port}/")))
        .await
        .unwrap();
    assert_eq!(response.version(), http::Version::HTTP_11);
    let alt_svc = response.headers().get("alt-svc").unwrap().to_str().unwrap();
    assert!(alt_svc.contains(&format!("h3=\":{udp_port}\"")), "{alt_svc}");
    http_handle.shutdown().await;
    h3_handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_zero_max_requests_means_unlimited() {
    let tls = Arc::new(server_config(&[b"h3"]));
    let peers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = peers.clone();
    let app = Router::new().get("/", move |request: Request| {
        let seen = seen.clone();
        async move {
            if let Some(peer) = request.server().and_then(|server| server.peer().as_socket_addr()) {
                seen.lock().unwrap().push(peer);
            }
            Ok::<_, Response>(Response::from_text("ok"))
        }
    });
    let server = Http3Server::new(
        app,
        Http3ServerConfig {
            tls: Some(tls),
            http3: Http3Config {
                max_requests_per_connection: 0,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let port = address.port();
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();

    for _ in 0..3 {
        let response = client
            .send(common::request(Method::GET, format!("https://example.com:{port}/")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let peers = peers.lock().unwrap().clone();
    assert_eq!(peers.len(), 3);
    assert!(
        peers.windows(2).all(|pair| pair[0] == pair[1]),
        "0 must keep one connection open, saw peers {peers:?}"
    );
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_handler_informational_response_becomes_500() {
    let tls = Arc::new(server_config(&[b"h3"]));
    let app = Router::new().get("/", |_| async {
        Ok::<_, Response>(Response::builder().status(StatusCode::EARLY_HINTS).body(()).unwrap())
    });
    let server = Http3Server::new(
        app,
        Http3ServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let port = address.port();
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();

    let response = client
        .send(common::request(Method::GET, format!("https://example.com:{port}/")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(response.bytes().await.unwrap().is_empty());
    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_listener_serves_http1() {
    let path = std::env::temp_dir().join(format!(
        "http-server-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let handle = run_http(
        HttpServer::new(
            Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("hello")) }),
            HttpServerConfig {
                http2: None,
                ..Default::default()
            },
        ),
        listener,
    );
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    let response = String::from_utf8_lossy(&response);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("hello"), "{response}");
    handle.shutdown().await;
    let _ = std::fs::remove_file(path);
}

#[cfg(feature = "http2")]
async fn h2_tls_connect(address: SocketAddr) -> tokio_rustls::client::TlsStream<TcpStream> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(common::ca_certificate()).unwrap();
    let provider = Arc::new(crypto_rustls::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let tcp = TcpStream::connect(address).await.unwrap();
    connector
        .connect(rustls::pki_types::ServerName::try_from("example.com").unwrap(), tcp)
        .await
        .unwrap()
}

/// Reads frames until a response header block is decoded, returning its status.
///
/// A single read is not enough: the server sends its `SETTINGS` and connection
/// window update before the response, and TLS delivers records with no
/// guarantee that they coalesce. Returns [`None`] on EOF or timeout.
#[cfg(feature = "http2")]
async fn h2_response_status<S>(stream: &mut S) -> Option<StatusCode>
where
    S: AsyncRead + Unpin,
{
    use http::http2::{Frame, FrameDecoder, hpack::HpackDecoder};

    let mut decoder = FrameDecoder::new(1024 * 1024);
    let mut hpack = HpackDecoder::new(64 * 1024, 128);
    let mut buffer = [0u8; 4096];
    let mut block = Vec::new();
    timeout(Duration::from_secs(2), async {
        loop {
            let read = stream.read(&mut buffer).await.ok()?;
            if read == 0 {
                return None;
            }
            decoder.push(&buffer[..read]);
            while let Ok(Some(frame)) = decoder.next_frame() {
                let (fragment, end_headers) = match frame {
                    Frame::Headers {
                        fragment,
                        end_headers,
                        ..
                    }
                    | Frame::Continuation {
                        fragment,
                        end_headers,
                        ..
                    } => (fragment, end_headers),
                    _ => continue,
                };
                block.extend_from_slice(&fragment);
                if !end_headers {
                    continue;
                }
                if let Ok((status, _)) = hpack.decode_response(&block) {
                    return Some(status);
                }
                block.clear();
            }
        }
    })
    .await
    .ok()
    .flatten()
}

#[cfg(feature = "http2")]
fn continuation_frame(stream_id: u32, end_headers: bool, payload: &[u8]) -> Vec<u8> {
    let length = payload.len();
    let mut out = Vec::with_capacity(9 + length);
    out.push((length >> 16) as u8);
    out.push((length >> 8) as u8);
    out.push(length as u8);
    out.push(0x09);
    out.push(if end_headers { 0x04 } else { 0x00 });
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_continuation_flood_is_closed() {
    use http::http2::{PREFACE, frame, hpack::HpackEncoder};

    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) }),
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let mut stream = h2_tls_connect(address).await;
    stream.write_all(PREFACE).await.unwrap();
    stream.write_all(&frame::encode_settings(&[])).await.unwrap();

    let mut encoder = HpackEncoder::new();
    let block = encoder.encode(&[
        (b":method", b"GET"),
        (b":scheme", b"https"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
    ]);
    let mut headers = frame::encode_header_block(1, true, &block, 16 * 1024).pop().unwrap();
    headers[4] &= !0x04; // clear END_HEADERS
    stream.write_all(&headers).await.unwrap();
    for _ in 0..200 {
        stream
            .write_all(&continuation_frame(1, false, &[b'a'; 1024]))
            .await
            .unwrap();
    }
    let mut response = Vec::new();
    let read = timeout(Duration::from_secs(2), stream.read_to_end(&mut response)).await;
    assert!(read.is_ok(), "connection remained open");
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_reset_flood_is_closed() {
    use http::http2::{PREFACE, frame, hpack::HpackEncoder};

    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) }),
        HttpServerConfig {
            http2: Some(Http2Config {
                max_reset_streams: 3,
                ..Default::default()
            }),
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let mut stream = h2_tls_connect(address).await;
    stream.write_all(PREFACE).await.unwrap();
    stream.write_all(&frame::encode_settings(&[])).await.unwrap();
    let mut encoder = HpackEncoder::new();
    let block = encoder.encode(&[
        (b":method", b"GET"),
        (b":scheme", b"https"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
    ]);
    for index in 0..20u32 {
        let stream_id = 1 + index * 2;
        for headers in frame::encode_header_block(stream_id, true, &block, 16 * 1024) {
            stream.write_all(&headers).await.unwrap();
        }
        stream
            .write_all(&frame::encode_rst_stream(stream_id, 0x08))
            .await
            .unwrap();
    }
    let mut response = Vec::new();
    let read = timeout(Duration::from_secs(2), stream.read_to_end(&mut response)).await;
    assert!(read.is_ok(), "connection remained open");
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_rejects_authority_host_mismatch() {
    use http::http2::{PREFACE, frame, hpack::HpackEncoder};

    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) }),
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let mut stream = h2_tls_connect(address).await;
    stream.write_all(PREFACE).await.unwrap();
    stream.write_all(&frame::encode_settings(&[])).await.unwrap();

    let mut encoder = HpackEncoder::new();
    let block = encoder.encode(&[
        (b":method", b"GET"),
        (b":scheme", b"https"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
        (b"host", b"other.example"),
    ]);
    for headers in frame::encode_header_block(1, true, &block, 16 * 1024) {
        stream.write_all(&headers).await.unwrap();
    }

    assert_eq!(h2_response_status(&mut stream).await, Some(StatusCode::BAD_REQUEST));
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_body_timeout_closes_slow_upload() {
    let (address, handle) = raw_server(Http1Config {
        body_read_timeout: Duration::from_millis(100),
        ..Default::default()
    })
    .await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: example\r\nContent-Length: 10\r\n\r\na")
        .await
        .unwrap();
    let mut response = Vec::new();
    let _ = timeout(Duration::from_secs(2), stream.read_to_end(&mut response)).await;
    assert!(response.is_empty() || String::from_utf8_lossy(&response).starts_with("HTTP/1.1 408"));
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_two_requests_on_one_connection() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            b"POST / HTTP/1.1\r\nHost: example\r\nContent-Length: 1\r\n\r\na\
              POST / HTTP/1.1\r\nHost: example\r\nContent-Length: 1\r\nConnection: close\r\n\r\nb",
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    let response = String::from_utf8_lossy(&response);
    assert_eq!(response.matches("HTTP/1.1 200").count(), 2, "{response}");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_exposes_tls_info() {
    let app = Router::new().get("/", |request: Request| async move {
        let info = request.tls_info().expect("HTTP/3 connections carry TLS info");
        let alpn = String::from_utf8_lossy(info.alpn.as_deref().unwrap_or_default()).into_owned();
        let name = info.server_name.as_deref().unwrap_or_default();
        Ok::<_, Response>(Response::from_text(format!("{alpn}:{name}")))
    });
    let tls = Arc::new(server_config(&[b"h3"]));
    let server = Http3Server::new(
        app,
        Http3ServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();
    let response = client
        .send(common::request(Method::GET, format!("https://example.com:{}/", address.port())))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"h3:example.com");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_rejects_0rtt_configuration() {
    let mut config = server_config(&[b"h3"]);
    config.max_early_data_size = 1;
    let result = Http3Server::new(
        Router::new(),
        Http3ServerConfig {
            tls: Some(Arc::new(config)),
            ..Default::default()
        },
    )
    .serve(addr())
    .await;
    assert!(result.is_err());
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_empty_data_flood_is_closed() {
    use http::http2::{PREFACE, frame, hpack::HpackEncoder};

    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) }),
        HttpServerConfig {
            http2: Some(Http2Config {
                max_empty_data_frames: 3,
                ..Default::default()
            }),
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let mut stream = h2_tls_connect(address).await;
    stream.write_all(PREFACE).await.unwrap();
    stream.write_all(&frame::encode_settings(&[])).await.unwrap();
    let mut encoder = HpackEncoder::new();
    let block = encoder.encode(&[
        (b":method", b"POST"),
        (b":scheme", b"https"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
        (b"content-length", b"0"),
    ]);
    for headers in frame::encode_header_block(1, false, &block, 16 * 1024) {
        stream.write_all(&headers).await.unwrap();
    }
    for _ in 0..20 {
        stream.write_all(&frame::encode_data(1, false, b"")).await.unwrap();
    }
    let mut response = Vec::new();
    let read = timeout(Duration::from_secs(2), stream.read_to_end(&mut response)).await;
    assert!(read.is_ok(), "connection remained open");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_expect_100_continue() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: example\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\n")
        .await
        .unwrap();
    let mut interim = [0u8; 64];
    let read = timeout(Duration::from_secs(2), stream.read(&mut interim))
        .await
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&interim[..read]).starts_with("HTTP/1.1 100"));
    stream.write_all(b"body").await.unwrap();
    let mut response = Vec::new();
    let _ = timeout(Duration::from_secs(2), stream.read_to_end(&mut response)).await;
    let response = String::from_utf8_lossy(&response);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("body"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_streaming_response_is_chunked() {
    let app = Router::new().get("/stream", |_| async {
        let body = http::ResponseBody::from_stream(futures_util::stream::iter([
            Ok::<_, http::Error>(bytes::Bytes::from_static(b"hello ")),
            Ok::<_, http::Error>(bytes::Bytes::from_static(b"stream")),
        ]));
        Ok::<_, Response>(Response::new(body))
    });
    let (address, handle) = serve(app).await;
    let client = Client::new().build().unwrap();
    let response = client
        .send(common::request(Method::GET, format!("http://{address}/stream")))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello stream");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_http10_without_host_is_supported() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let response = raw_request(address, b"GET / HTTP/1.0\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.0 200"), "{response}");
    assert!(response.contains("connection: close"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn http1_rejects_combined_content_length_values() {
    let (address, handle) = raw_server(Http1Config::default()).await;
    let response = raw_request(address, b"POST / HTTP/1.1\r\nHost: example\r\nContent-Length: 1, 1\r\n\r\na").await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_streaming_handler_response() {
    let tls = Arc::new(server_config(&[b"h2"]));
    let app = Router::new().get("/stream", |_| async {
        let body = http::ResponseBody::from_stream(futures_util::stream::iter([
            Ok::<_, http::Error>(bytes::Bytes::from_static(b"hello ")),
            Ok::<_, http::Error>(bytes::Bytes::from_static(b"h2")),
        ]));
        Ok::<_, Response>(Response::new(body))
    });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let port = address.port();
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();
    let response = client
        .send(common::request(Method::GET, format!("https://example.com:{port}/stream")))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"hello h2");
    handle.shutdown().await;
}

#[tokio::test]
async fn serve_accepts_socket_addr_string() {
    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) }),
        HttpServerConfig {
            http2: None,
            ..Default::default()
        },
    )
    .shutdown(tokio::time::sleep(Duration::from_millis(10)));
    let result = timeout(Duration::from_secs(2), server.serve("127.0.0.1:0"))
        .await
        .expect("server should stop");
    assert!(result.is_ok());
}

#[tokio::test]
async fn serve_string_is_parse_only() {
    let result = HttpServer::new(Router::new(), HttpServerConfig::default())
        .serve("localhost:0")
        .await;
    assert!(result.is_err());
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_prior_knowledge_h2c() {
    use http::http2::{PREFACE, frame, hpack::HpackEncoder};

    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("h2c")) }),
        HttpServerConfig {
            http1: None,
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(PREFACE).await.unwrap();
    stream.write_all(&frame::encode_settings(&[])).await.unwrap();
    let mut encoder = HpackEncoder::new();
    let block = encoder.encode(&[
        (b":method", b"GET"),
        (b":scheme", b"http"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
    ]);
    for headers in frame::encode_header_block(1, true, &block, 16 * 1024) {
        stream.write_all(&headers).await.unwrap();
    }
    assert_eq!(h2_response_status(&mut stream).await, Some(StatusCode::OK));
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn h2c_server_still_serves_http1() {
    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("h1")) }),
        HttpServerConfig::default(),
    );
    let (address, handle) = serve_with(server).await;
    let client = Client::new().build().unwrap();
    let response = client
        .send(common::request(Method::GET, format!("http://{address}/")))
        .await
        .unwrap();
    assert_eq!(response.version(), http::Version::HTTP_11);
    assert_eq!(&response.bytes().await.unwrap()[..], b"h1");
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn default_config_serves_h2c() {
    use http::http2::{PREFACE, frame, hpack::HpackEncoder};

    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("default h2c")) }),
        HttpServerConfig::default(),
    );
    let (address, handle) = serve_with(server).await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(PREFACE).await.unwrap();
    stream.write_all(&frame::encode_settings(&[])).await.unwrap();
    let mut encoder = HpackEncoder::new();
    let block = encoder.encode(&[
        (b":method", b"GET"),
        (b":scheme", b"http"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
    ]);
    for headers in frame::encode_header_block(1, true, &block, 16 * 1024) {
        stream.write_all(&headers).await.unwrap();
    }
    assert_eq!(h2_response_status(&mut stream).await, Some(StatusCode::OK));
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_requires_h3_alpn() {
    let tls = Arc::new(server_config(&[b"h2"]));
    let result = Http3Server::new(
        Router::new(),
        Http3ServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    )
    .serve(addr())
    .await;
    assert!(result.is_err());
}

fn gated_body(first_seen: Arc<tokio::sync::Notify>) -> http::RequestBody {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
    tokio::spawn(async move {
        let _ = tx.send(Ok(bytes::Bytes::from_static(b"first"))).await;
        first_seen.notified().await;
        let _ = tx.send(Ok(bytes::Bytes::from_static(b"second"))).await;
    });
    http::RequestBody::stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }))
}

fn streaming_app(first_seen: Arc<tokio::sync::Notify>) -> Router {
    Router::new().post("/upload", move |request: Request| {
        let first_seen = first_seen.clone();
        async move {
            use futures_util::StreamExt;
            let mut body = request.into_body();
            let first = body
                .next()
                .await
                .expect("first chunk")
                .map_err(|_| Response::from(StatusCode::BAD_REQUEST))?;
            assert_eq!(&first[..], b"first");
            first_seen.notify_one();
            let mut rest = Vec::new();
            while let Some(chunk) = body.next().await {
                rest.extend_from_slice(&chunk.map_err(|_| Response::from(StatusCode::BAD_REQUEST))?);
            }
            Ok::<_, Response>(Response::new(bytes::Bytes::from(rest)))
        }
    })
}

#[tokio::test]
async fn http1_streams_request_body() {
    let first_seen = Arc::new(tokio::sync::Notify::new());
    let (address, handle) = serve(streaming_app(first_seen.clone())).await;
    let client = Client::new().build().unwrap();
    let request = common::request(Method::POST, format!("http://{address}/upload")).with_body(gated_body(first_seen));
    let response = timeout(Duration::from_secs(2), client.send(request))
        .await
        .expect("handler should see the first chunk before the body is complete")
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"second");
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_streams_request_body() {
    let first_seen = Arc::new(tokio::sync::Notify::new());
    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        streaming_app(first_seen.clone()),
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();
    let request = common::request(Method::POST, format!("https://example.com:{}/upload", address.port()))
        .with_body(gated_body(first_seen));
    let response = timeout(Duration::from_secs(2), client.send(request))
        .await
        .expect("handler should see the first chunk before the body is complete")
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"second");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_streams_request_body() {
    let first_seen = Arc::new(tokio::sync::Notify::new());
    let tls = Arc::new(server_config(&[b"h3"]));
    let server = Http3Server::new(
        streaming_app(first_seen.clone()),
        Http3ServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();
    let request = common::request(Method::POST, format!("https://example.com:{}/upload", address.port()))
        .with_body(gated_body(first_seen));
    let response = timeout(Duration::from_secs(2), client.send(request))
        .await
        .expect("handler should see the first chunk before the body is complete")
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"second");
    handle.shutdown().await;
}

#[tokio::test]
async fn zero_body_and_response_limits_are_unlimited() {
    let payload = vec![b'x'; 2 * 1024 * 1024];
    let expected = payload.len();
    let app = Router::new().post("/echo", |request: Request| async move {
        let body = request.bytes().await?;
        Ok::<_, Response>(Response::new(body))
    });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            max_body_bytes: 0,
            max_response_body_bytes: 0,
            http2: None,
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let client = Client::new().build().unwrap();
    let response = client
        .send(common::request(Method::POST, format!("http://{address}/echo")).with_body(payload))
        .await
        .unwrap();
    assert_eq!(response.bytes().await.unwrap().len(), expected);
    handle.shutdown().await;
}

#[tokio::test]
async fn zero_connection_limits_are_unlimited() {
    let app = Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            max_connections: 0,
            max_connections_per_ip: 0,
            http2: None,
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let client = Client::new().build().unwrap();
    for _ in 0..4 {
        let response = client
            .send(common::request(Method::GET, format!("http://{address}/")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_handler_can_ignore_request_body() {
    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        Router::new().post("/ignore", |_| async { Ok::<_, Response>(Response::from_text("ok")) }),
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();
    let response = client
        .send(
            common::request(Method::POST, format!("https://example.com:{}/ignore", address.port()))
                .with_body(vec![b'x'; 256 * 1024]),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&response.bytes().await.unwrap()[..], b"ok");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_handler_can_ignore_request_body() {
    let tls = Arc::new(server_config(&[b"h3"]));
    let server = Http3Server::new(
        Router::new().post("/ignore", |_| async { Ok::<_, Response>(Response::from_text("ok")) }),
        Http3ServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();
    let response = client
        .send(
            common::request(Method::POST, format!("https://example.com:{}/ignore", address.port()))
                .with_body(vec![b'x'; 256 * 1024]),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&response.bytes().await.unwrap()[..], b"ok");
    handle.shutdown().await;
}

fn gated_response(release: Arc<tokio::sync::Notify>) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, http::Error>>(1);
    tokio::spawn(async move {
        let _ = tx.send(Ok(bytes::Bytes::from_static(b"first"))).await;
        release.notified().await;
        let _ = tx.send(Ok(bytes::Bytes::from_static(b"second"))).await;
    });
    Response::new(http::ResponseBody::from_stream(futures_util::stream::unfold(
        rx,
        |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
    )))
}

async fn read_gated_response(response: http::Response, release: Arc<tokio::sync::Notify>) {
    use futures_util::StreamExt;
    let mut body = response.into_body();
    let first = timeout(Duration::from_secs(2), body.next())
        .await
        .expect("first response chunk should arrive before the stream completes")
        .expect("first chunk")
        .unwrap();
    assert_eq!(&first[..], b"first");
    release.notify_one();
    let mut rest = Vec::new();
    while let Some(chunk) = body.next().await {
        rest.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(&rest[..], b"second");
}

#[tokio::test]
async fn http1_streams_response_body() {
    let release = Arc::new(tokio::sync::Notify::new());
    let app = Router::new().get("/stream", {
        let release = release.clone();
        move |_| {
            let response = gated_response(release.clone());
            async move { Ok::<_, Response>(response) }
        }
    });
    let (address, handle) = serve(app).await;
    let client = Client::new().build().unwrap();
    let response = timeout(
        Duration::from_secs(2),
        client.send(common::request(Method::GET, format!("http://{address}/stream"))),
    )
    .await
    .expect("response headers should arrive before the body completes")
    .unwrap();
    read_gated_response(response, release).await;
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_streams_response_body() {
    let release = Arc::new(tokio::sync::Notify::new());
    let app = Router::new().get("/stream", {
        let release = release.clone();
        move |_| {
            let response = gated_response(release.clone());
            async move { Ok::<_, Response>(response) }
        }
    });
    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();
    let response = timeout(
        Duration::from_secs(2),
        client.send(common::request(
            Method::GET,
            format!("https://example.com:{}/stream", address.port()),
        )),
    )
    .await
    .expect("response headers should arrive before the body completes")
    .unwrap();
    read_gated_response(response, release).await;
    handle.shutdown().await;
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn http2_slow_consumer_receives_a_body_larger_than_the_window() {
    use futures_util::StreamExt;

    // Larger than the client's 8 MiB connection receive window, so the
    // response can only finish if consumption returns both stream and
    // connection flow-control credit.
    const SIZE: usize = 12 * 1024 * 1024;
    let app = Router::new().get("/large", |_| async { Ok::<_, Response>(Response::new(vec![0x5au8; SIZE])) });
    let tls = Arc::new(server_config(&[b"h2"]));
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let client = client_with_ca().dns_resolver(dns()).build().unwrap();
    let response = timeout(
        Duration::from_secs(5),
        client.send(common::request(
            Method::GET,
            format!("https://example.com:{}/large", address.port()),
        )),
    )
    .await
    .expect("response headers did not arrive")
    .unwrap();
    assert_eq!(response.version(), http::Version::HTTP_2);

    let mut body = response.into_body();
    let mut total = 0usize;
    loop {
        let next = timeout(Duration::from_secs(5), body.next())
            .await
            .expect("slow consumer stalled waiting for flow-control credit");
        let Some(chunk) = next else {
            break;
        };
        total += chunk.unwrap().len();
        // Consume slowly so credit is returned in many small increments.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(total, SIZE);
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_streams_response_body() {
    let release = Arc::new(tokio::sync::Notify::new());
    let app = Router::new().get("/stream", {
        let release = release.clone();
        move |_| {
            let response = gated_response(release.clone());
            async move { Ok::<_, Response>(response) }
        }
    });
    let tls = Arc::new(server_config(&[b"h3"]));
    let server = Http3Server::new(
        app,
        Http3ServerConfig {
            tls: Some(tls),
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();
    let response = timeout(
        Duration::from_secs(2),
        client.send(common::request(
            Method::GET,
            format!("https://example.com:{}/stream", address.port()),
        )),
    )
    .await
    .expect("response headers should arrive before the body completes")
    .unwrap();
    read_gated_response(response, release).await;
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_request_timeout_resets_only_one_stream() {
    use std::sync::Arc as StdArc;

    let app = Router::new()
        .get("/slow", |_| async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok::<_, Response>(Response::from_text("slow"))
        })
        .get("/fast", |_| async { Ok::<_, Response>(Response::from_text("fast")) });
    let tls = StdArc::new(server_config(&[b"h3"]));
    let server = Http3Server::new(
        app,
        Http3ServerConfig {
            tls: Some(tls),
            request_timeout: Duration::from_millis(200),
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let client = StdArc::new(
        client_with_ca()
            .dns_resolver(dns())
            .http3(http::Http3::Required)
            .headers_timeout(Duration::from_secs(2))
            .build()
            .unwrap(),
    );
    let slow = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .send(common::request(
                    Method::GET,
                    format!("https://example.com:{}/slow", address.port()),
                ))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let fast = timeout(
        Duration::from_secs(1),
        client.send(common::request(
            Method::GET,
            format!("https://example.com:{}/fast", address.port()),
        )),
    )
    .await
    .expect("a concurrent stream must not be aborted by another stream timeout")
    .unwrap();
    assert_eq!(&fast.bytes().await.unwrap()[..], b"fast");
    let _ = slow.await.expect("slow task should not panic");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let again = timeout(
        Duration::from_secs(1),
        client.send(common::request(
            Method::GET,
            format!("https://example.com:{}/fast", address.port()),
        )),
    )
    .await
    .expect("the connection must remain usable after a stream timeout")
    .unwrap();
    assert_eq!(&again.bytes().await.unwrap()[..], b"fast");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_write_timeout_releases_a_stalled_response() {
    let app = Router::new()
        .get("/huge", |_| async {
            Ok::<_, Response>(Response::new(vec![0x5au8; 32 * 1024 * 1024]))
        })
        .get("/fast", |_| async { Ok::<_, Response>(Response::from_text("fast")) });
    let tls = Arc::new(server_config(&[b"h3"]));
    let server = Http3Server::new(
        app,
        Http3ServerConfig {
            tls: Some(tls),
            request_timeout: Duration::from_millis(200),
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let port = address.port();
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();

    // Read only the head, so the server stalls in `write_all` once the QUIC
    // flow-control window fills. The request timeout must drop that stream
    // without poisoning the connection for later requests.
    let stalled = client
        .send(common::request(Method::GET, format!("https://example.com:{port}/huge")))
        .await
        .unwrap();
    assert_eq!(stalled.status(), StatusCode::OK);
    // Keep the response (and therefore the QUIC stream) alive without reading
    // its body so the server blocks on flow control until the request timeout.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let fast = timeout(
        Duration::from_secs(2),
        client.send(common::request(Method::GET, format!("https://example.com:{port}/fast"))),
    )
    .await
    .expect("a stalled write must not wedge the connection")
    .unwrap();
    assert_eq!(&fast.bytes().await.unwrap()[..], b"fast");
    drop(stalled);
    handle.shutdown().await;
}

#[tokio::test]
async fn default_headers_apply_to_protocol_errors() {
    let mut headers = http::HeaderMap::new();
    headers.insert("x-default", http::HeaderValue::from_static("yes"));
    let server = HttpServer::new(
        Router::new().get("/", |_| async { Ok::<_, Response>(Response::from_text("ok")) }),
        HttpServerConfig {
            default_headers: headers,
            http2: None,
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let response = raw_request(address, b"GET / HTTP/1.1\r\n\r\n").await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(response.to_ascii_lowercase().contains("x-default: yes"), "{response}");
    handle.shutdown().await;
}

#[tokio::test]
async fn handler_can_read_request_limits() {
    let app = Router::new().get("/", |request: Request| async move {
        let limit = request.server().expect("server request").limits().max_body_bytes;
        Ok::<_, Response>(Response::from_text(limit.to_string()))
    });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            max_body_bytes: 1234,
            http2: None,
            ..Default::default()
        },
    );
    let (address, handle) = serve_with(server).await;
    let client = Client::new().build().unwrap();
    let response = client
        .send(common::request(Method::GET, format!("http://{address}/")))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"1234");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_quic_retry_without_migration() {
    let tls = Arc::new(server_config(&[b"h3"]));
    let server = Http3Server::new(
        Router::new().post("/echo", echo_handler),
        Http3ServerConfig {
            tls: Some(tls),
            quic_retry: true,
            quic_migration: false,
            ..Default::default()
        },
    );
    let (address, handle) = serve_h3(server).await;
    let client = client_with_ca()
        .dns_resolver(dns())
        .http3(http::Http3::Required)
        .build()
        .unwrap();
    let response = client
        .send(common::request(Method::POST, format!("https://example.com:{}/echo", address.port())).with_body("retry"))
        .await
        .unwrap();
    assert_eq!(&response.bytes().await.unwrap()[..], b"retry");
    handle.shutdown().await;
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[tokio::test]
async fn http3_rapid_reset_is_bounded() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bytes::BytesMut;
    use http::http3::{
        H3_REQUEST_CANCELLED,
        frame::{self, FrameType},
        qpack::{QpackDecoder, QpackEncoder},
        settings::Settings,
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = calls.clone();
    let handler = move |_request: Request| {
        let calls = handler_calls.clone();
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, Response>(Response::from_text("ok"))
        }
    };
    let (address, handle) = serve_h3(Http3Server::new(
        handler,
        Http3ServerConfig {
            tls: Some(Arc::new(server_config(&[b"h3"]))),
            http3: Http3Config {
                request_dispatch_burst: 4,
                request_dispatch_rate: 4,
                max_requests_per_connection: 0,
                ..Default::default()
            },
            ..Default::default()
        },
    ))
    .await;

    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut rng = quic::SystemRandom::new();
    let reset_key = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let endpoint = quic::Endpoint::new(
        quic::EndpointConfig::new(reset_key),
        None,
        socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let provider = Arc::new(crypto_rustls::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(common::ca_certificate()).unwrap();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    tls.enable_early_data = false;
    let crypto = Arc::new(quic::rustls::ClientConfigImpl::new(Arc::new(tls)).unwrap());
    let mut config = quic::ClientConfig::new(crypto);
    let mut transport = quic::TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(10)).unwrap()));
    transport.max_concurrent_bidi_streams(quic::VarInt::from_u32(100));
    config.transport_config(Arc::new(transport));
    let connection = timeout(
        Duration::from_secs(5),
        endpoint.connect_with(config, address, "example.com").unwrap(),
    )
    .await
    .expect("handshake timed out")
    .expect("handshake failed");

    // Minimal HTTP/3 client setup: control stream with SETTINGS plus the two
    // QPACK unidirectional streams.
    let mut control = connection.open_uni().await.unwrap();
    let mut setup = BytesMut::new();
    frame::encode_varint(0x00, &mut setup);
    let mut settings = BytesMut::new();
    for (id, value) in Settings::local_pairs_with_qpack(32 * 1024, 0) {
        frame::encode_varint(id, &mut settings);
        frame::encode_varint(value, &mut settings);
    }
    frame::encode_frame(FrameType::Settings, &settings, &mut setup);
    control.write_all(&setup).await.unwrap();
    let mut encoder = connection.open_uni().await.unwrap();
    encoder.write_all(&[0x02]).await.unwrap();
    let mut decoder = connection.open_uni().await.unwrap();
    decoder.write_all(&[0x03]).await.unwrap();

    let block = QpackEncoder::new().encode(&[
        (b":method", b"GET"),
        (b":scheme", b"https"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
    ]);
    let mut head = BytesMut::new();
    frame::encode_frame(FrameType::Headers, &block, &mut head);
    let head = head.freeze();

    const STREAMS: usize = 100;

    // 1. Reset before any request headers. The server must not invoke a
    // handler, and RESET_STREAM must actually reach it.
    for _ in 0..STREAMS {
        let (mut send, _recv) = timeout(Duration::from_secs(5), connection.open_bi())
            .await
            .expect("stream credit stalled")
            .unwrap();
        send.reset(H3_REQUEST_CANCELLED).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(calls.load(Ordering::Acquire), 0, "handlers ran for reset-only streams");

    // 2. Complete headers followed by STOP_SENDING. The server should skip the
    // handler because the peer is no longer interested in the response.
    for _ in 0..STREAMS {
        let (mut send, mut recv) = timeout(Duration::from_secs(5), connection.open_bi())
            .await
            .expect("stream credit stalled")
            .unwrap();
        recv.stop(H3_REQUEST_CANCELLED).unwrap();
        send.write_all(&head).await.unwrap();
        send.finish().unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(calls.load(Ordering::Acquire), 0, "handlers ran for STOP_SENDING streams");

    // 3. The actual rapid-reset pattern: complete headers, then RESET_STREAM.
    // Some handlers may race the reset, but the per-connection budget must
    // bound how many start.
    for _ in 0..STREAMS {
        let (mut send, _recv) = timeout(Duration::from_secs(5), connection.open_bi())
            .await
            .expect("stream credit stalled")
            .unwrap();
        send.write_all(&head).await.unwrap();
        // Give the server a chance to dispatch before the reset, otherwise
        // this phase would only exercise the pre-dispatch skip.
        tokio::time::sleep(Duration::from_millis(2)).await;
        let _ = send.reset(H3_REQUEST_CANCELLED);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let dispatched = calls.load(Ordering::Acquire);
    assert!(
        dispatched <= 32,
        "rapid reset started {dispatched} handlers for {STREAMS} streams"
    );

    // The connection must remain usable after the churn.
    let (mut send, mut recv) = timeout(Duration::from_secs(5), connection.open_bi())
        .await
        .expect("connection unusable after rapid reset")
        .unwrap();
    send.write_all(&head).await.unwrap();
    send.finish().unwrap();
    let (frame_type, length) = timeout(Duration::from_secs(5), frame::read_frame_header(&mut recv, 64 * 1024))
        .await
        .expect("normal request timed out")
        .unwrap()
        .expect("missing response headers");
    assert_eq!(frame_type, FrameType::Headers);
    let payload = frame::read_payload(&mut recv, length, 64 * 1024).await.unwrap();
    let (status, _) = QpackDecoder::with_table_capacity(32 * 1024, 100, 0)
        .decode_response(&payload)
        .unwrap();
    assert_eq!(status, StatusCode::OK);

    connection.close(0, b"done");
    let _ = timeout(Duration::from_secs(5), handle.shutdown()).await;
}
