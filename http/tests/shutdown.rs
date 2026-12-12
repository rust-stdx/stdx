//! Shutdown closes listeners before draining.

#![allow(clippy::result_large_err)]
#![cfg(all(feature = "server", not(target_arch = "wasm32")))]

use std::time::Duration;

use http::{
    Request, Response,
    server::{HttpServer, HttpServerConfig},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

async fn handler(request: Request) -> Result<Response, Response> {
    if request.uri().path() == "/slow" {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(Response::from_text("ok"))
}

#[tokio::test]
async fn the_listener_is_closed_before_the_drain() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let (stop, stop_rx) = oneshot::channel();
    let server = tokio::spawn(
        HttpServer::new(
            handler,
            HttpServerConfig {
                shutdown_timeout: Duration::from_secs(5),
                ..Default::default()
            },
        )
        .shutdown(async {
            let _ = stop_rx.await;
        })
        .serve(listener),
    );

    // Keep one request in flight so shutdown has to drain.
    let slow = tokio::spawn(async move {
        let mut stream = TcpStream::connect(address).await.expect("connect");
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n")
            .await
            .expect("write");
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response).await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let _ = stop.send(());
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The listening socket must be gone while the slow request drains.
    assert!(
        TcpStream::connect(address).await.is_err(),
        "a draining server must not keep accepting connections"
    );

    let _ = slow.await;
    let _ = server.await;
}
