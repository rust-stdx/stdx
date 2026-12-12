//! Request-level coverage for the HTTP/3 response header budget.

#![cfg(all(feature = "http3", not(target_arch = "wasm32")))]

mod common;

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::Duration,
};

use bytes::BytesMut;
use common::{
    StaticDns, client_with_ca,
    http3::{H3Handler, h3_server},
    request,
};
use http::{
    Http3, Method, StatusCode,
    http3::frame::{self, FrameType},
};
use tokio::sync::mpsc;

fn example_dns() -> StaticDns {
    StaticDns::new().with("example.com", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
}

/// The client's budget is 4 MiB, so two 2 MiB HEADERS reservations exhaust it.
const STALLED_HEADERS: u64 = 2 * 1024 * 1024;

#[tokio::test]
async fn header_budget_backpressures_new_responses_until_reservations_are_released() {
    let (signals, mut started) = mpsc::channel::<()>(8);
    let handler: H3Handler = Arc::new(move |request, mut stream| {
        let signals = signals.clone();
        Box::pin(async move {
            if request.uri().path() == "/stall" {
                // Declare a large HEADERS frame, send one byte of its payload,
                // then stall. The client reserves the full frame length while
                // waiting for the rest.
                let mut out = BytesMut::new();
                frame::encode_varint(FrameType::Headers.as_u64(), &mut out);
                frame::encode_varint(STALLED_HEADERS, &mut out);
                if stream.send_raw(&out).await.is_err() {
                    return;
                }
                if stream.send_raw(&[0]).await.is_err() {
                    return;
                }
                let _ = signals.send(()).await;
                tokio::time::sleep(Duration::from_secs(30)).await;
                return;
            }

            let response = http::Response::builder().status(200).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.finish().await;
        })
    });
    let server = h3_server(handler).await;
    let port = server.addr.port();
    let client = Arc::new(
        client_with_ca()
            .dns_resolver(example_dns())
            .http3(Http3::Required)
            .http3_max_field_section_size(512 * 1024)
            .http3_max_concurrent_streams(8)
            .build()
            .unwrap(),
    );

    let stall_url = format!("https://example.com:{port}/stall");
    let first = tokio::spawn({
        let client = client.clone();
        let url = stall_url.clone();
        async move { client.send(request(Method::GET, url)).await }
    });
    let second = tokio::spawn({
        let client = client.clone();
        let url = stall_url.clone();
        async move { client.send(request(Method::GET, url)).await }
    });

    // Both handlers must have sent their frame header and one payload byte.
    tokio::time::timeout(Duration::from_secs(3), started.recv())
        .await
        .expect("first stalled response did not start")
        .expect("signal channel closed");
    tokio::time::timeout(Duration::from_secs(3), started.recv())
        .await
        .expect("second stalled response did not start")
        .expect("signal channel closed");
    // Give the client time to read the frame headers and take both permits.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let waiting = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .send(request(Method::GET, format!("https://example.com:{port}/small")))
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !waiting.is_finished(),
        "a response must wait when the header budget is exhausted"
    );

    // Dropping the stalled requests releases their permits and wakes the
    // waiting response.
    first.abort();
    second.abort();
    let _ = first.await;
    let _ = second.await;
    let response = tokio::time::timeout(Duration::from_secs(3), waiting)
        .await
        .expect("a released budget must wake the waiting response")
        .expect("waiting task panicked")
        .expect("the small response failed");
    assert_eq!(response.status(), StatusCode::OK);
}
