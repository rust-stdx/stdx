//! Unix domain socket transport tests.

#![cfg(unix)]

use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use http::{Client, Method, Request, StatusCode};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
};

/// Per-process counter so two tests can never generate the same socket path,
/// even when `SystemTime` has coarse resolution.
static SOCKET_COUNTER: AtomicU64 = AtomicU64::new(0);

struct SocketPath(PathBuf);

impl SocketPath {
    fn new() -> Self {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let serial = SOCKET_COUNTER.fetch_add(1, Ordering::Relaxed);
        SocketPath(std::env::temp_dir().join(format!("http-unix-{}-{unique}-{serial}.sock", std::process::id())))
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn serve_once(listener: UnixListener) {
    let Ok((mut stream, _)) = listener.accept().await else {
        return;
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let _ = stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nversion")
        .await;
    let _ = stream.shutdown().await;
}

#[tokio::test]
async fn sends_requests_over_a_unix_socket() {
    let path = SocketPath::new();
    let listener = UnixListener::bind(&path.0).unwrap();
    let server = tokio::spawn(serve_once(listener));

    let client = Client::new()
        .base_url("http://docker")
        .unix_socket(&path.0)
        .build()
        .unwrap();
    let response = client
        .send(Request::new(Method::GET, "/version").unwrap())
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(&response.bytes().await.unwrap()[..], b"version");
    server.await.unwrap();
}

#[test]
fn socket_paths_are_unique() {
    let paths: Vec<PathBuf> = (0..10_000).map(|_| SocketPath::new().0.clone()).collect();
    let mut unique = paths.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), paths.len(), "socket paths collided");
}

#[tokio::test]
async fn unix_socket_rejects_https_urls() {
    let path = SocketPath::new();
    let client = Client::new().unix_socket(&path.0).build().unwrap();
    let error = client
        .send(Request::new(Method::GET, "https://docker/version").unwrap())
        .await
        .unwrap_err();
    assert!(matches!(error, http::Error::UnsupportedScheme(_)));
}

#[tokio::test]
async fn missing_unix_socket_is_a_connect_error() {
    let path = SocketPath::new();
    let client = Client::new()
        .base_url("http://docker")
        .unix_socket(&path.0)
        .build()
        .unwrap();
    let error = client
        .send(Request::new(Method::GET, "/version").unwrap())
        .await
        .unwrap_err();
    assert!(matches!(error, http::Error::Connect(_)));
}
