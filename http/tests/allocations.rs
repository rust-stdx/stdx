//! Allocation and live-memory checks for complete request lifecycles.
//!
//! These tests use a current-thread runtime so the client, the test server, and
//! the allocator counters all run on the measured thread.

mod common;

use alloc_counter::counters;
use common::{handler_ok, http_server, request};
use http::{Client, Method};
#[tokio::test(flavor = "current_thread")]
async fn repeated_http1_requests_do_not_grow_live_memory() {
    let server = http_server(handler_ok(b"ok")).await;
    let client = Client::new()
        .max_connections_per_host(4)
        .max_idle_per_host(4)
        .build()
        .unwrap();

    for _ in 0..10 {
        let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
        let _ = response.bytes().await.unwrap();
    }

    let before = counters();
    for _ in 0..100 {
        let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
        let _ = response.bytes().await.unwrap();
    }
    let after = counters();

    let growth = after.live_bytes - before.live_bytes;
    assert!(growth < 4 * 1024 * 1024, "live allocation bytes grew by {growth}");
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_client_releases_connection_buffers() {
    let server = http_server(handler_ok(b"ok")).await;
    let baseline = counters().live_bytes;

    {
        let client = Client::new().build().unwrap();
        for _ in 0..20 {
            let response = client.send(request(Method::GET, server.http_url("/"))).await.unwrap();
            let _ = response.bytes().await.unwrap();
        }
    }

    // Yield so the runtime can drop the connection and driver tasks.
    tokio::task::yield_now().await;
    let after = counters().live_bytes;
    let growth = after - baseline;
    assert!(
        growth < 4 * 1024 * 1024,
        "live allocation bytes grew by {growth} after dropping the client"
    );
}

#[test]
fn hpack_error_paths_do_not_grow_live_memory() {
    let before = counters().live_bytes;
    let mut state = 0x1234_5678_9abc_def0u64;
    for _ in 0..4_000 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let len = (state as usize) & 0x7f;
        let mut block = vec![0u8; len];
        for byte in &mut block {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *byte = (state >> 32) as u8;
        }
        let mut decoder = http::http2::HpackDecoder::default();
        let _ = decoder.decode_response(&block);
        let _ = decoder.decode_trailers(&block);
        let _ = decoder.decode_request(&block);
        let _ = decoder.decode_discard(&block);
    }
    let after = counters().live_bytes;
    let growth = after.saturating_sub(before);
    assert!(growth < 256 * 1024, "HPACK error paths grew live memory by {growth}");
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
#[test]
fn qpack_error_paths_do_not_grow_live_memory() {
    let before = counters().live_bytes;
    let mut state = 0x2545_f491_4f6c_dd1du64;
    for _ in 0..4_000 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let len = (state as usize) & 0x7f;
        let mut block = vec![0u8; len];
        for byte in &mut block {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *byte = (state >> 32) as u8;
        }
        let mut decoder = http::http3::qpack::QpackDecoder::default();
        let _ = decoder.feed_encoder_stream(&block);
        let _ = decoder.decode_response(&block);
        let _ = decoder.decode_trailers(&block);
        let _ = decoder.decode_request(&block);
    }
    let after = counters().live_bytes;
    let growth = after.saturating_sub(before);
    assert!(growth < 256 * 1024, "QPACK error paths grew live memory by {growth}");
}

#[cfg(all(feature = "http2", not(target_arch = "wasm32")))]
#[tokio::test(flavor = "current_thread")]
async fn http2_protocol_error_releases_connection_memory() {
    use std::sync::Arc;

    use bytes::Bytes;
    use http::http2::{self, Frame, FrameDecoder};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };

    let baseline = counters().live_bytes;
    for _ in 0..20 {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let mut preface = [0u8; 24];
            if server.read_exact(&mut preface).await.is_err() {
                return;
            }
            let settings = http2::frame::encode_settings(&[(0x03, 10)]);
            if server.write_all(&settings).await.is_err() {
                return;
            }
            let mut decoder = FrameDecoder::new(16 * 1024);
            let mut buf = [0u8; 16 * 1024];
            let stream_id = loop {
                let Ok(n) = server.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                decoder.push(&buf[..n]);
                if let Some(Frame::Headers {
                    stream_id, ..
                }) = decoder.next_frame().unwrap()
                {
                    break stream_id;
                }
            };
            // Invalid indexed field: outside both tables.
            let mut frame = bytes::BytesMut::new();
            let payload = [0xff, 0x3f];
            let len = payload.len() as u32;
            frame.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8, 0x01, 0x04]);
            frame.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
            frame.extend_from_slice(&payload);
            let _ = server.write_all(&frame).await;
            let _ = server.flush().await;
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        });

        let sender = http2::handshake(client);
        let request = http::Request::builder()
            .method(Method::GET)
            .uri("/")
            .body(Bytes::new())
            .unwrap();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            sender.send_request(request, "https", "example.com", Arc::new(Notify::new())),
        )
        .await;
        drop(sender);
        server_task.abort();
        tokio::task::yield_now().await;
    }
    let growth = counters().live_bytes.saturating_sub(baseline);
    assert!(growth < 4 * 1024 * 1024, "HTTP/2 error paths grew live memory by {growth}");
}

#[test]
fn owned_http1_head_parsing_is_low_allocation() {
    use bytes::Bytes;
    use http::{
        Method,
        http1::{Limits, parse_request_head_bytes, parse_response_head_bytes},
    };

    let request = Bytes::from_static(
        b"POST /api/v1/things?x=1 HTTP/1.1\r\n\
          Host: example.com\r\n\
          User-Agent: audit/1.0\r\n\
          Accept: application/json\r\n\
          Content-Type: application/json\r\n\
          Content-Length: 42\r\n\
          X-Request-Id: 0123456789abcdef\r\n\
          \r\n",
    );
    let (_, counters) = alloc_counter::measure(|| {
        parse_request_head_bytes(request.clone(), &Limits::default()).unwrap();
    });
    assert!(
        counters.calls <= 8,
        "owned request head parsing allocated {} times",
        counters.calls
    );

    let response = Bytes::from_static(
        b"HTTP/1.1 200 OK\r\n\
          Date: Mon, 01 Jan 2026 00:00:00 GMT\r\n\
          Content-Type: application/json\r\n\
          Content-Length: 42\r\n\
          Server: audit\r\n\
          Cache-Control: no-cache\r\n\
          X-Request-Id: 0123456789abcdef\r\n\
          \r\n",
    );
    let (_, counters) = alloc_counter::measure(|| {
        parse_response_head_bytes(response.clone(), &Method::GET, &Limits::default()).unwrap();
    });
    assert!(
        counters.calls <= 8,
        "owned response head parsing allocated {} times",
        counters.calls
    );
}
