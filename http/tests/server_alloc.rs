//! Router and handler clones must be cheap enough to share between servers.

#![cfg(all(feature = "server", not(target_arch = "wasm32")))]

use std::sync::Arc;

use alloc_counter::{counters, measure};
use http::{
    Request, Response,
    server::{HttpServer, HttpServerConfig, IntoHandler, Router},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Notify,
};

#[test]
fn router_clone_does_not_allocate() {
    let router = Router::new().get("/", |_request: Request| async { Ok::<_, Response>(Response::from_text("ok")) });

    let (_, counters) = measure(|| router.clone());
    assert_eq!(counters.calls, 0, "Router::clone must only bump an Arc");
}

#[test]
fn handler_clone_does_not_allocate() {
    let router = Router::new().get("/", |_request: Request| async { Ok::<_, Response>(Response::from_text("ok")) });
    let handler = router.into_handler();

    let (_, counters) = measure(|| handler.clone());
    assert_eq!(counters.calls, 0, "BoxedHandler::clone must only bump an Arc");
}

#[tokio::test(flavor = "current_thread")]
async fn streaming_body_stays_bounded_before_completion() {
    use futures_util::StreamExt;

    let first_seen = Arc::new(Notify::new());
    let app = Router::new().post("/", {
        let first_seen = first_seen.clone();
        move |request: Request| {
            let first_seen = first_seen.clone();
            async move {
                let mut body = request.into_body();
                let first = body
                    .next()
                    .await
                    .expect("first chunk")
                    .map_err(|_| Response::from(http::StatusCode::BAD_REQUEST))?;
                assert!(!first.is_empty());
                first_seen.notify_one();
                let mut total = first.len();
                while let Some(chunk) = body.next().await {
                    total += chunk.map_err(|_| Response::from(http::StatusCode::BAD_REQUEST))?.len();
                }
                Ok::<_, Response>(Response::from_text(total.to_string()))
            }
        }
    });
    let server = HttpServer::new(
        app,
        HttpServerConfig {
            max_body_bytes: 64 * 1024 * 1024,
            http2: None,
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(server.serve(listener));

    let baseline = counters().live_bytes;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let chunk = vec![b'x'; 16 * 1024];
    stream
        .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
        .await
        .unwrap();
    stream.write_all(&chunk).await.unwrap();
    stream.write_all(b"\r\n").await.unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(2), first_seen.notified())
        .await
        .expect("handler should receive the first chunk immediately");
    let live = counters().live_bytes - baseline;
    assert!(
        live < 1024 * 1024,
        "streaming request should not buffer the rest of the body: live {live} bytes"
    );

    for index in 0..64 {
        stream
            .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
            .await
            .unwrap();
        stream.write_all(&chunk).await.unwrap();
        stream.write_all(b"\r\n").await.unwrap();
        if index % 16 == 0 {
            tokio::task::yield_now().await;
        }
    }
    stream.write_all(b"0\r\n\r\n").await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let response = String::from_utf8_lossy(&response);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with(&(65 * 16 * 1024).to_string()), "{response}");
    task.abort();
}
