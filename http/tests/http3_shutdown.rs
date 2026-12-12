//! HTTP/3 shutdown refuses new QUIC handshakes while connections drain.

#![allow(clippy::result_large_err)]
#![cfg(all(feature = "http3", feature = "server", not(target_arch = "wasm32")))]

mod common;

use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use common::{StaticDns, client_with_ca, request, server_config};
use http::{
    Http3, Method, Response,
    server::{Http3Server, Http3ServerConfig},
};
use tokio::sync::oneshot;

async fn handler(request: http::Request) -> Result<Response, Response> {
    if request.uri().path() == "/slow" {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(Response::from_text("ok"))
}

fn client() -> http::Client {
    client_with_ca()
        .dns_resolver(StaticDns::new().with("example.com", vec![Ipv4Addr::LOCALHOST.into()]))
        .http3(Http3::Required)
        .build()
        .expect("client")
}

#[tokio::test]
async fn new_quic_handshakes_are_refused_during_the_drain() {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    let port = socket.local_addr().expect("address").port();
    let (stop, stop_rx) = oneshot::channel();
    let server = tokio::spawn(
        Http3Server::new(
            handler,
            Http3ServerConfig {
                tls: Some(Arc::new(server_config(&[b"h3"]))),
                shutdown_timeout: Duration::from_secs(1),
                ..Default::default()
            },
        )
        .shutdown(async {
            let _ = stop_rx.await;
        })
        .serve(socket),
    );

    let url = format!("https://example.com:{port}/slow");
    let first = tokio::spawn(async move {
        let _ = client().send(request(Method::GET, url)).await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let _ = stop.send(());
    tokio::time::sleep(Duration::from_millis(100)).await;

    // A fresh client cannot open a new QUIC connection while the server drains.
    let url = format!("https://example.com:{port}/");
    let result = tokio::time::timeout(Duration::from_secs(2), client().send(request(Method::GET, url))).await;
    let refused = match &result {
        Err(_) => true,
        Ok(inner) => inner.is_err(),
    };
    assert!(refused, "{result:?}");

    let _ = first.await;
    let _ = server.await;
}
