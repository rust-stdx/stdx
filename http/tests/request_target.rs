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

async fn serve_path_echo() -> (std::net::SocketAddr, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let app = Router::new().fallback(|request: Request| async move {
        Ok::<_, Response>(Response::from_text(request.uri().path().to_owned()))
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

async fn request(address: std::net::SocketAddr, target: &str, host: &str) -> String {
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    io.write_all(request.as_bytes()).await.unwrap();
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

fn body(response: &str) -> &str {
    response.split("\r\n\r\n").nth(1).unwrap_or("")
}

#[tokio::test]
async fn origin_form_is_strict() {
    let (address, shutdown, task) = serve_path_echo().await;
    for target in ["foo", "*", "/a#b", "example.com:443"] {
        let response = request(address, target, "example.com").await;
        assert!(
            status(&response).contains("400"),
            "target {target:?} must be rejected, got {:?}",
            status(&response)
        );
    }
    shutdown.send(true).unwrap();
    let _ = task.await;
}

#[tokio::test]
async fn double_slash_paths_are_paths_not_authorities() {
    let (address, shutdown, task) = serve_path_echo().await;
    for (target, expected) in [
        ("//foo", "//foo"),
        ("//foo/admin", "//foo/admin"),
        ("/a//b", "/a//b"),
        ("//", "//"),
        ("///", "///"),
    ] {
        let response = request(address, target, "foo").await;
        assert!(status(&response).contains("200"), "target {target:?}: {:?}", status(&response));
        assert_eq!(body(&response).trim(), expected, "target {target:?}");
    }
    shutdown.send(true).unwrap();
    let _ = task.await;
}

#[tokio::test]
async fn absolute_form_and_options_asterisk_still_work() {
    let (address, shutdown, task) = serve_path_echo().await;
    let response = request(address, "http://foo/admin", "foo").await;
    assert!(status(&response).contains("200"), "{:?}", status(&response));
    assert_eq!(body(&response).trim(), "/admin");

    let mut io = TcpStream::connect(address).await.unwrap();
    io.write_all(b"OPTIONS * HTTP/1.1\r\nHost: example.com\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 4096];
    let n = timeout(Duration::from_millis(500), io.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(status(&response).contains("200"), "{:?}", status(&response));
    assert_eq!(body(&response).trim(), "*");
    shutdown.send(true).unwrap();
    let _ = task.await;
}
