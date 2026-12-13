//! Protocol-robustness tests using a raw HTTP/2 connection.
//!
//! These intentionally drive the low-level codecs directly so a bug shared by
//! the test server and the client cannot cancel out.

#![cfg(feature = "http2")]

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use futures_util::StreamExt;
use http::{
    Method, Request,
    http2::{self, Frame, FrameDecoder, HpackEncoder, frame},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Notify,
};

fn response_block(fields: &[(&[u8], &[u8])], end_stream: bool, stream_id: u32) -> Vec<Bytes> {
    let block = HpackEncoder::new().encode(fields);
    frame::encode_header_block(stream_id, end_stream, &block, 16 * 1024)
        .into_iter()
        .map(|frame| frame.freeze())
        .collect()
}

fn raw_frame(frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Bytes {
    let mut out = bytes::BytesMut::with_capacity(9 + payload.len());
    let len = payload.len() as u32;
    out.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
    out.extend_from_slice(&[frame_type, flags]);
    out.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    out.extend_from_slice(payload);
    out.freeze()
}

async fn read_request_headers(io: &mut tokio::io::DuplexStream) -> u32 {
    let mut preface = [0u8; 24];
    io.read_exact(&mut preface).await.unwrap();
    io.write_all(&frame::encode_settings(&[(0x03, 10)])).await.unwrap();
    let mut decoder = FrameDecoder::new(16 * 1024);
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = io.read(&mut buf).await.unwrap();
        assert_ne!(n, 0);
        decoder.push(&buf[..n]);
        while let Some(frame) = decoder.next_frame().unwrap() {
            if let Frame::Headers {
                stream_id, ..
            } = frame
            {
                return stream_id;
            }
        }
    }
}

async fn send_request(sender: &http2::SendRequest, path: &str) -> http::http2::IncomingResponse {
    try_send_request(sender, path).await.unwrap()
}

async fn try_send_request(
    sender: &http2::SendRequest,
    path: &str,
) -> Result<http::http2::IncomingResponse, http2::Error> {
    let request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .body(Bytes::new())
        .unwrap();
    sender
        .send_request(request, "https", "example.com", Arc::new(Notify::new()))
        .await
}

#[tokio::test]
async fn content_length_mismatch_on_end_stream_headers_is_an_error() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        for frame in response_block(&[(b":status", b"200"), (b"content-length", b"100")], true, stream_id) {
            server.write_all(&frame).await.unwrap();
        }
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let response = send_request(&sender, "/").await;
    let mut body = response.into_body();
    let mut body_error = None;
    while let Some(chunk) = body.next().await {
        if let Err(err) = chunk {
            body_error = Some(err);
        }
    }
    assert!(body_error.is_some(), "a short body must not look like a successful EOF");
    server_task.abort();
}

#[tokio::test]
async fn valid_trailers_are_accepted() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        for frame in response_block(&[(b":status", b"200")], false, stream_id) {
            server.write_all(&frame).await.unwrap();
        }
        server
            .write_all(&frame::encode_data(stream_id, false, b"abc"))
            .await
            .unwrap();
        for frame in response_block(&[(b"x-checksum", b"123")], true, stream_id) {
            server.write_all(&frame).await.unwrap();
        }
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let response = send_request(&sender, "/").await;
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(bytes, b"abc");
    server_task.abort();
}

#[tokio::test]
async fn trailers_content_length_mismatch_is_an_error() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        for frame in response_block(&[(b":status", b"200"), (b"content-length", b"100")], false, stream_id) {
            server.write_all(&frame).await.unwrap();
        }
        server
            .write_all(&frame::encode_data(stream_id, false, b"abc"))
            .await
            .unwrap();
        for frame in response_block(&[(b"x-checksum", b"123")], true, stream_id) {
            server.write_all(&frame).await.unwrap();
        }
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let response = send_request(&sender, "/").await;
    let mut body = response.into_body();
    let mut body_error = None;
    while let Some(chunk) = body.next().await {
        if let Err(err) = chunk {
            body_error = Some(err);
        }
    }
    assert!(body_error.is_some(), "trailers must not bypass Content-Length");
    server_task.abort();
}

#[tokio::test]
async fn reset_stream_error_is_not_lost_when_the_body_channel_is_full() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        for frame in response_block(&[(b":status", b"200"), (b"content-length", b"100000")], false, stream_id) {
            server.write_all(&frame).await.unwrap();
        }
        for _ in 0..4 {
            server
                .write_all(&frame::encode_data(stream_id, false, &[b'x'; 8192]))
                .await
                .unwrap();
        }
        server
            .write_all(&frame::encode_rst_stream(stream_id, 0x02))
            .await
            .unwrap();
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let response = send_request(&sender, "/").await;
    let mut body = response.into_body();
    let mut body_error = None;
    let mut total = 0usize;
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(data) => total += data.len(),
            Err(err) => {
                body_error = Some(err);
                break;
            }
        }
    }
    assert!(body_error.is_some(), "RST_STREAM must fail the body after its buffered chunks");
    assert!(total < 100_000);
    server_task.abort();
}

#[tokio::test]
async fn early_response_releases_the_stream_for_the_next_request() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let (respond, respond_rx) = tokio::sync::oneshot::channel::<()>();
    let mut respond = Some(respond);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        server.write_all(&frame::encode_settings(&[(0x03, 1)])).await.unwrap();
        let mut decoder = FrameDecoder::new(16 * 1024);
        let mut buf = [0u8; 16 * 1024];
        let mut first = true;
        let mut first_headers = 0usize;
        loop {
            let n = server.read(&mut buf).await.unwrap();
            if n == 0 {
                return;
            }
            decoder.push(&buf[..n]);
            while let Some(frame) = decoder.next_frame().unwrap() {
                if let Frame::Headers {
                    stream_id, ..
                } = frame
                {
                    first_headers += 1;
                    if first {
                        // Respond before the request body has been sent.
                        for frame in response_block(&[(b":status", b"200")], true, stream_id) {
                            server.write_all(&frame).await.unwrap();
                        }
                        // Let the request body finish, then answer the next request.
                        server
                            .write_all(&frame::encode_window_update(0, 1_000_000))
                            .await
                            .unwrap();
                        server
                            .write_all(&frame::encode_window_update(stream_id, 1_000_000))
                            .await
                            .unwrap();
                        server.flush().await.unwrap();
                        if let Some(tx) = respond.take() {
                            let _ = tx.send(());
                        }
                        first = false;
                    } else {
                        for frame in response_block(&[(b":status", b"200")], true, stream_id) {
                            server.write_all(&frame).await.unwrap();
                        }
                        server.flush().await.unwrap();
                    }
                    assert!(first_headers <= 2);
                }
            }
        }
    });

    let sender = http2::handshake(client);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/upload")
        .body(Bytes::from(vec![b'x'; 128 * 1024]))
        .unwrap();
    let response = sender
        .send_request(request, "https", "example.com", Arc::new(Notify::new()))
        .await
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let _ = respond_rx.await;

    // The first stream's response and request sides are both complete. The
    // stream must not keep occupying the only concurrent-stream slot.
    let second = send_request(&sender, "/next").await;
    assert_eq!(second.status(), http::StatusCode::OK);
    server_task.abort();
}

#[tokio::test]
async fn abandoned_request_releases_its_stream_slot() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        server.write_all(&frame::encode_settings(&[(0x03, 1)])).await.unwrap();
        let mut decoder = FrameDecoder::new(16 * 1024);
        let mut buf = [0u8; 16 * 1024];
        let mut requests = 0usize;
        loop {
            let n = server.read(&mut buf).await.unwrap();
            if n == 0 {
                return;
            }
            decoder.push(&buf[..n]);
            while let Some(frame) = decoder.next_frame().unwrap() {
                if let Frame::Headers {
                    stream_id, ..
                } = frame
                {
                    requests += 1;
                    if requests == 2 {
                        for frame in response_block(&[(b":status", b"200")], true, stream_id) {
                            server.write_all(&frame).await.unwrap();
                        }
                        server.flush().await.unwrap();
                    }
                }
            }
        }
    });

    let sender = http2::handshake(client);
    let request = Request::builder()
        .method(Method::GET)
        .uri("/stall")
        .body(Bytes::new())
        .unwrap();
    // Drop the response future before headers arrive.
    let stalled = tokio::time::timeout(
        Duration::from_millis(50),
        sender.send_request(request, "https", "example.com", Arc::new(Notify::new())),
    )
    .await;
    assert!(stalled.is_err());

    // The sweep runs every 250 ms and must cancel the abandoned stream.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let second = tokio::time::timeout(Duration::from_secs(2), send_request(&sender, "/next"))
        .await
        .expect("abandoned stream still occupies the only slot");
    assert_eq!(second.status(), http::StatusCode::OK);
    server_task.abort();
}

#[tokio::test]
async fn interleaved_frame_during_header_block_is_a_connection_error() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        // HEADERS without END_HEADERS, then an unrelated PING, then CONTINUATION.
        server.write_all(&raw_frame(0x01, 0, stream_id, &[])).await.unwrap();
        server
            .write_all(&frame::encode_ping(false, *b"12345678"))
            .await
            .unwrap();
        server
            .write_all(&raw_frame(0x09, 0x04, stream_id, &[0x88]))
            .await
            .unwrap();
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let request = Request::builder()
        .method(Method::GET)
        .uri("/")
        .body(Bytes::new())
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        sender.send_request(request, "https", "example.com", Arc::new(Notify::new())),
    )
    .await
    .expect("request must not hang");
    assert!(result.is_err(), "the connection should have been closed");
    server_task.abort();
}

#[tokio::test]
async fn continuation_flood_closes_the_connection() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        server.write_all(&raw_frame(0x01, 0, stream_id, &[])).await.unwrap();
        for _ in 0..80 {
            server.write_all(&raw_frame(0x09, 0, stream_id, &[0x88])).await.unwrap();
        }
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let request = Request::builder()
        .method(Method::GET)
        .uri("/")
        .body(Bytes::new())
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        sender.send_request(request, "https", "example.com", Arc::new(Notify::new())),
    )
    .await
    .expect("request must not hang");
    assert!(result.is_err(), "a CONTINUATION flood must close the connection");
    server_task.abort();
}

#[tokio::test]
async fn response_101_is_rejected() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        for frame in response_block(&[(b":status", b"101")], true, stream_id) {
            server.write_all(&frame).await.unwrap();
        }
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let request = Request::builder()
        .method(Method::GET)
        .uri("/")
        .body(Bytes::new())
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        sender.send_request(request, "https", "example.com", Arc::new(Notify::new())),
    )
    .await
    .expect("request must not hang");
    assert!(result.is_err(), "101 must not be accepted over HTTP/2");
    server_task.abort();
}

#[tokio::test]
async fn head_response_exposes_no_content_length() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        for frame in response_block(&[(b":status", b"200"), (b"content-length", b"100")], true, stream_id) {
            server.write_all(&frame).await.unwrap();
        }
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let request = Request::builder()
        .method(Method::HEAD)
        .uri("/")
        .body(Bytes::new())
        .unwrap();
    let response = sender
        .send_request(request, "https", "example.com", Arc::new(Notify::new()))
        .await
        .unwrap();
    assert_eq!(response.body().content_length(), None);
    server_task.abort();
}

#[tokio::test]
async fn host_override_is_rejected_over_h2() {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let sender = http2::handshake(client);
    let request = Request::builder()
        .method(Method::GET)
        .uri("/")
        .header("host", "other.example")
        .body(Bytes::new())
        .unwrap();
    let result = sender
        .send_request(request, "https", "example.com", Arc::new(Notify::new()))
        .await;
    assert!(result.is_err(), "a differing Host must not be silently ignored");
    drop(server);
}

#[tokio::test]
async fn ping_flood_does_not_stall_the_driver() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        // Send an early response, then flood PINGs without reading the ACKs.
        for frame in response_block(&[(b":status", b"200")], true, stream_id) {
            if server.write_all(&frame).await.is_err() {
                return;
            }
        }
        for _ in 0..10_000 {
            if server
                .write_all(&frame::encode_ping(false, *b"12345678"))
                .await
                .is_err()
            {
                return;
            }
        }
        let _ = server.flush().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let response = send_request(&sender, "/").await;
    assert_eq!(response.status(), http::StatusCode::OK);
    // The ACK queue must not block the read loop indefinitely.
    let request = Request::builder()
        .method(Method::GET)
        .uri("/next")
        .body(Bytes::new())
        .unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        sender.send_request(request, "https", "example.com", Arc::new(Notify::new())),
    )
    .await
    .expect("PING flood stalled the driver");
    assert!(result.is_err(), "the connection should be closed after the ACK queue fills");
    server_task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_partial_frame_stall_closes_the_connection() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        server.write_all(&frame::encode_settings(&[(0x03, 10)])).await.unwrap();
        // A DATA frame declaring 100 bytes but only one payload byte.
        server.write_all(&[0, 0, 100, 0x00, 0, 0, 0, 0, 1, b'x']).await.unwrap();
        server.flush().await.unwrap();
        // Keep the transport open without sending the rest of the frame.
        std::future::pending::<()>().await;
    });

    let sender = http2::handshake(client);
    let request = Request::builder()
        .method(Method::GET)
        .uri("/stall")
        .body(Bytes::new())
        .unwrap();
    let mut request = Box::pin(sender.send_request(request, "https", "example.com", Arc::new(Notify::new())));
    // Let the driver consume the partial frame, then advance past the
    // frame-progress timeout.
    tokio::time::sleep(Duration::from_millis(10)).await;
    tokio::time::advance(Duration::from_secs(31)).await;
    let result = tokio::time::timeout(Duration::from_secs(2), &mut request).await;
    assert!(result.is_ok(), "a stalled partial frame must not hang");
    assert!(result.unwrap().is_err(), "the stalled connection must be closed");
    server_task.abort();
}

#[tokio::test]
async fn a_stalled_reader_does_not_block_another_stream() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        server.write_all(&frame::encode_settings(&[(0x03, 10)])).await.unwrap();
        let mut decoder = FrameDecoder::new(16 * 1024);
        let mut buf = [0u8; 16 * 1024];
        let mut streams = 0usize;
        let payload = vec![b'x'; 16 * 1024];
        loop {
            let n = server.read(&mut buf).await.unwrap();
            if n == 0 {
                return;
            }
            decoder.push(&buf[..n]);
            while let Some(frame) = decoder.next_frame().unwrap() {
                if let Frame::Headers {
                    stream_id, ..
                } = frame
                {
                    streams += 1;
                    if streams == 1 {
                        for frame in response_block(&[(b":status", b"200")], false, stream_id) {
                            server.write_all(&frame).await.unwrap();
                        }
                        // Enough queued data to exceed the transport buffers
                        // while the application leaves the body unread.
                        for _ in 0..24 {
                            server
                                .write_all(&frame::encode_data(stream_id, false, &payload))
                                .await
                                .unwrap();
                        }
                    } else {
                        for frame in response_block(&[(b":status", b"204")], true, stream_id) {
                            server.write_all(&frame).await.unwrap();
                        }
                        server.flush().await.unwrap();
                    }
                }
            }
        }
    });

    let sender = http2::handshake(client);
    let first = send_request(&sender, "/slow").await;
    // Deliberately do not read `first`; the driver must still service stream 3.
    let second = tokio::time::timeout(Duration::from_secs(2), send_request(&sender, "/fast"))
        .await
        .expect("second stream was blocked by an unread body");
    assert_eq!(second.status(), http::StatusCode::NO_CONTENT);
    drop(first);
    server_task.abort();
}

/// Builds a literal-with-incremental-indexing block for `name: value`.
fn dynamic_insert_block(name: &[u8], value: &[u8]) -> Vec<u8> {
    assert!(name.len() < 127 && value.len() < 127);
    let mut block = vec![0x88, 0x40, name.len() as u8];
    block.extend_from_slice(name);
    block.push(value.len() as u8);
    block.extend_from_slice(value);
    block
}

#[tokio::test]
async fn cancelled_stream_header_block_still_updates_hpack_state() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        server.write_all(&frame::encode_settings(&[(0x03, 10)])).await.unwrap();
        let mut decoder = FrameDecoder::new(16 * 1024);
        let mut buf = [0u8; 16 * 1024];
        let mut streams = Vec::new();
        while streams.len() < 2 {
            let n = server.read(&mut buf).await.unwrap();
            assert_ne!(n, 0);
            decoder.push(&buf[..n]);
            while let Some(frame) = decoder.next_frame().unwrap() {
                if let Frame::Headers {
                    stream_id, ..
                } = frame
                {
                    streams.push(stream_id);
                }
            }
        }
        // Give the client time to cancel and sweep the first stream, then send
        // a block that inserts into the dynamic table on that closed stream.
        tokio::time::sleep(Duration::from_millis(400)).await;
        server
            .write_all(&raw_frame(0x01, 0x04, streams[0], &dynamic_insert_block(b"x-dyn", b"v1")))
            .await
            .unwrap();
        // The second response references dynamic index 62, which only exists
        // if the cancelled stream's block was parsed for HPACK state.
        let mut second = vec![0x88, 0xBE];
        server
            .write_all(&raw_frame(0x01, 0x04, streams[1], &second))
            .await
            .unwrap();
        second.clear();
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let stalled = tokio::time::timeout(Duration::from_millis(50), send_request(&sender, "/stall")).await;
    assert!(stalled.is_err());
    tokio::time::sleep(Duration::from_millis(350)).await;
    let response = tokio::time::timeout(Duration::from_secs(2), send_request(&sender, "/next"))
        .await
        .expect("second request stalled");
    assert_eq!(response.status(), http::StatusCode::OK);
    assert_eq!(response.headers().get("x-dyn").unwrap(), "v1");
    server_task.abort();
}

#[tokio::test]
async fn invalid_hpack_index_closes_the_connection() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let stream_id = read_request_headers(&mut server).await;
        // Indexed field with index 127, which is outside both tables.
        server
            .write_all(&raw_frame(0x01, 0x04, stream_id, &[0xFF, 0x3F]))
            .await
            .unwrap();
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let sender = http2::handshake(client);
    let result = tokio::time::timeout(Duration::from_secs(1), try_send_request(&sender, "/")).await;
    assert!(matches!(result, Err(_) | Ok(Err(_))));
    server_task.abort();
}

#[tokio::test]
async fn oversized_header_list_closes_the_connection() {
    let (client, mut server) = tokio::io::duplex(256 * 1024);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        server.write_all(&frame::encode_settings(&[(0x03, 10)])).await.unwrap();
        let mut decoder = FrameDecoder::new(16 * 1024);
        let mut buf = [0u8; 16 * 1024];
        let stream_id = loop {
            let n = server.read(&mut buf).await.unwrap();
            assert_ne!(n, 0);
            decoder.push(&buf[..n]);
            if let Some(Frame::Headers {
                stream_id: id, ..
            }) = decoder.next_frame().unwrap()
            {
                break id;
            }
        };

        // Insert a ~4 KiB dynamic entry on the first response.
        let mut first = vec![0x88, 0x40, 0x05];
        first.extend_from_slice(b"x-big");
        // 4000 encoded as a 7-bit-prefix HPACK string length.
        first.extend_from_slice(&[0x7f, 0xa1, 0x1e]);
        first.extend(std::iter::repeat_n(b'x', 4000));
        server
            .write_all(&raw_frame(0x01, 0x05, stream_id, &first))
            .await
            .unwrap();
        server.flush().await.unwrap();

        let stream_id = loop {
            let n = server.read(&mut buf).await.unwrap();
            assert_ne!(n, 0);
            decoder.push(&buf[..n]);
            if let Some(Frame::Headers {
                stream_id: id, ..
            }) = decoder.next_frame().unwrap()
            {
                break id;
            }
        };

        // The second response references the entry 17 times. Each reference
        // expands to 5 + 4000 + 32 decoded bytes, exceeding the 64 KiB limit.
        let mut second = vec![0x88];
        second.extend(std::iter::repeat_n(0xBE, 17));
        server
            .write_all(&raw_frame(0x01, 0x05, stream_id, &second))
            .await
            .unwrap();
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let sender = http2::handshake(client);
    let first = send_request(&sender, "/large").await;
    assert_eq!(first.status(), http::StatusCode::OK);
    assert_eq!(first.headers().get("x-big").unwrap().len(), 4000);
    let _ = first.into_body();

    let result = tokio::time::timeout(Duration::from_secs(2), try_send_request(&sender, "/overflow")).await;
    assert!(
        matches!(result, Err(_) | Ok(Err(_))),
        "oversized header list must close the connection"
    );
    server_task.abort();
}

#[tokio::test]
async fn server_first_frame_must_be_settings() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        // PING instead of SETTINGS.
        server
            .write_all(&frame::encode_ping(false, *b"12345678"))
            .await
            .unwrap();
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let result = tokio::time::timeout(Duration::from_secs(1), try_send_request(&sender, "/")).await;
    assert!(matches!(result, Err(_) | Ok(Err(_))));
    server_task.abort();
}

#[tokio::test]
async fn settings_flood_closes_the_connection() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        let settings = frame::encode_settings(&[(0x03, 10)]);
        server.write_all(&settings).await.unwrap();
        for _ in 0..65 {
            if server.write_all(&settings).await.is_err() {
                return;
            }
        }
        let _ = server.flush().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let result = tokio::time::timeout(Duration::from_secs(2), try_send_request(&sender, "/")).await;
    assert!(
        matches!(result, Err(_) | Ok(Err(_))),
        "a SETTINGS flood must close the connection"
    );
    server_task.abort();
}

#[tokio::test]
async fn data_on_an_idle_stream_closes_the_connection() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let _stream_id = read_request_headers(&mut server).await;
        // Stream 5 was never opened by the client.
        server.write_all(&frame::encode_data(5, false, b"x")).await.unwrap();
        server.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });

    let sender = http2::handshake(client);
    let result = tokio::time::timeout(Duration::from_secs(1), try_send_request(&sender, "/")).await;
    assert!(matches!(result, Err(_) | Ok(Err(_))));
    server_task.abort();
}

#[tokio::test]
async fn malformed_response_sends_rst_stream() {
    let (client, mut server) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let mut preface = [0u8; 24];
        server.read_exact(&mut preface).await.unwrap();
        server.write_all(&frame::encode_settings(&[(0x03, 10)])).await.unwrap();
        let mut decoder = FrameDecoder::new(16 * 1024);
        let mut buf = [0u8; 16 * 1024];
        let stream_id = loop {
            let n = server.read(&mut buf).await.unwrap();
            assert_ne!(n, 0);
            decoder.push(&buf[..n]);
            if let Some(Frame::Headers {
                stream_id, ..
            }) = decoder.next_frame().unwrap()
            {
                break stream_id;
            }
        };
        // :status: 200 followed by the forbidden `connection: close`.
        let mut block = vec![0x88, 0x00, 0x0a];
        block.extend_from_slice(b"connection");
        block.push(0x05);
        block.extend_from_slice(b"close");
        server
            .write_all(&raw_frame(0x01, 0x04, stream_id, &block))
            .await
            .unwrap();
        server.flush().await.unwrap();

        loop {
            let n = server.read(&mut buf).await.unwrap();
            assert_ne!(n, 0);
            decoder.push(&buf[..n]);
            while let Some(frame) = decoder.next_frame().unwrap() {
                if let Frame::RstStream {
                    stream_id: reset_id, ..
                } = frame
                {
                    assert_eq!(reset_id, stream_id);
                    return;
                }
            }
        }
    });

    let sender = http2::handshake(client);
    let result = tokio::time::timeout(Duration::from_secs(2), try_send_request(&sender, "/")).await;
    assert!(matches!(result, Err(_) | Ok(Err(_))));
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("client did not send RST_STREAM")
        .expect("server task failed");
}
