#![cfg(all(feature = "server", not(target_arch = "wasm32")))]

use std::{net::Ipv4Addr, time::Duration};

use http::{
    Request, Response,
    server::{HttpServer, HttpServerConfig, Router},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
    time::timeout,
};

async fn serve() -> (std::net::SocketAddr, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let app = Router::new().post("/", |request: Request| async move {
        let body = request.bytes().await.map_err(Response::from)?;
        Ok::<_, Response>(Response::new(body))
    });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            http2: None,
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let _ = server
            .shutdown(async move {
                let mut rx = rx;
                let _ = rx.changed().await;
            })
            .serve(listener)
            .await;
    });
    (address, shutdown, task)
}

async fn raw(address: std::net::SocketAddr, request: &[u8]) -> String {
    let mut io = TcpStream::connect(address).await.unwrap();
    io.write_all(request).await.unwrap();
    io.flush().await.unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match timeout(Duration::from_millis(300), io.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => out.extend_from_slice(&buf[..n]),
            Ok(Err(_)) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn status(response: &str) -> &str {
    response.lines().next().unwrap_or("")
}

#[tokio::test]
async fn chunked_requires_crlf_and_strict_sizes() {
    let (address, shutdown, task) = serve().await;
    for request in [
        b"POST / HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n5\nhello\n0\n\n".as_slice(),
        b"POST / HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n5 \r\nhello\r\n0\r\n\r\n"
            .as_slice(),
        b"POST / HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: chunked\r\n\r\n 5\r\nhello\r\n0\r\n\r\n"
            .as_slice(),
    ] {
        let response = raw(address, request).await;
        assert!(
            status(&response).contains("400"),
            "accepted {:?}: {response}",
            status(&response)
        );
    }
    shutdown.send(true).unwrap();
    let _ = task.await;
}

#[tokio::test]
async fn malformed_host_is_rejected() {
    let (address, shutdown, task) = serve().await;
    for host in ["a b", "evil.com/path", "user@evil.com", "[::1", "example.com:99999"] {
        let request = format!("POST / HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\n\r\n");
        let response = raw(address, request.as_bytes()).await;
        assert!(status(&response).contains("400"), "accepted Host {host:?}: {response}");
    }
    shutdown.send(true).unwrap();
    let _ = task.await;
}

#[tokio::test]
async fn informational_final_response_becomes_500() {
    let app = Router::new()
        .fallback(|_request: Request| async { Ok::<_, Response>(Response::builder().status(103).body(()).unwrap()) });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            http1: Some(http::server::Http1Config::default()),
            http2: None,
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(server.serve(listener));
    let response = raw(address, b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n").await;
    assert!(status(&response).contains("500"), "{response}");
    task.abort();
}

#[tokio::test]
async fn zero_max_requests_is_unlimited() {
    let app = Router::new().fallback(|_request: Request| async { Ok::<_, Response>(Response::from_text("ok")) });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            http1: Some(http::server::Http1Config {
                max_requests_per_connection: 0,
                ..Default::default()
            }),
            http2: None,
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(server.serve(listener));
    let mut io = TcpStream::connect(address).await.unwrap();
    for _ in 0..3 {
        io.write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n")
            .await
            .unwrap();
        io.flush().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = timeout(Duration::from_millis(500), io.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let response = String::from_utf8_lossy(&buf[..n]);
        assert!(status(&response).contains("200"), "{response}");
    }
    task.abort();
}
