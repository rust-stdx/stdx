//! Raw HTTP/2 server robustness tests.
//!
//! These drive the h2c server directly so client-side symmetries cannot hide a
//! server bug.

#![cfg(all(feature = "server", feature = "http2", not(target_arch = "wasm32")))]

use std::{
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use http::{
    Request, Response,
    http2::{Frame, FrameDecoder, HpackEncoder, PREFACE, frame},
    server::{Http2Config, HttpServer, HttpServerConfig},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
    time::timeout,
};

struct Running {
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Running {
    fn stop(&self) {
        let _ = self.shutdown.send(true);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(handler: impl http::server::IntoHandler, config: Http2Config) -> (std::net::SocketAddr, Running) {
    let server = HttpServer::new(
        handler,
        HttpServerConfig {
            http1: None,
            http2: Some(config),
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
    (
        address,
        Running {
            shutdown,
            task,
        },
    )
}

async fn handshake(io: &mut TcpStream) {
    io.write_all(PREFACE).await.unwrap();
    io.write_all(&frame::encode_settings(&[(0x03, 100)])).await.unwrap();
    io.flush().await.unwrap();
    let mut buf = [0u8; 8192];
    let _ = timeout(Duration::from_millis(300), io.read(&mut buf)).await;
}

fn request_block() -> bytes::BytesMut {
    HpackEncoder::new().encode(&[
        (b":method", b"GET"),
        (b":scheme", b"https"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
    ])
}

fn raw_frame(frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Bytes {
    let mut out = bytes::BytesMut::with_capacity(9 + payload.len());
    let len = payload.len() as u32;
    out.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8, frame_type, flags]);
    out.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    out.extend_from_slice(payload);
    out.freeze()
}

async fn read_until_close(io: &mut TcpStream) -> (bool, Vec<u8>) {
    let mut buf = vec![0u8; 65536];
    let mut decoder = FrameDecoder::new(1 << 20);
    let mut goaway = false;
    let mut headers = false;
    for _ in 0..100 {
        let n = match timeout(Duration::from_millis(200), io.read(&mut buf)).await {
            Err(_) => break,
            Ok(Ok(0)) => {
                return (true, if headers { b"headers".to_vec() } else { Vec::new() });
            }
            Ok(Ok(n)) => n,
            Ok(Err(_)) => return (true, Vec::new()),
        };
        decoder.push(&buf[..n]);
        while let Ok(Some(frame)) = decoder.next_frame() {
            match frame {
                Frame::GoAway {
                    ..
                } => goaway = true,
                Frame::Headers {
                    ..
                } => headers = true,
                _ => {}
            }
        }
        if goaway {
            break;
        }
    }
    (goaway, if headers { b"headers".to_vec() } else { Vec::new() })
}

/// A client must be able to ignore a stream the server has already closed.
/// DATA for a closed stream still consumes connection-level flow control, and
/// the receiver must credit it back.
#[tokio::test]
async fn data_on_closed_stream_is_credited() {
    let (address, running) = serve(
        |_request: Request| async { Ok::<_, Response>(Response::from_text("ok")) },
        Http2Config {
            connection_window: 65_535,
            ..Default::default()
        },
    )
    .await;

    let mut io = TcpStream::connect(address).await.unwrap();
    handshake(&mut io).await;

    let block = request_block();
    for frame in frame::encode_header_block(1, true, &block, 16_384) {
        io.write_all(&frame).await.unwrap();
    }
    io.flush().await.unwrap();
    // Let the response complete and the stream be removed.
    let (closed, _) = read_until_close(&mut io).await;
    assert!(!closed, "server closed before the closed-stream test");

    for _ in 0..4 {
        io.write_all(&raw_frame(0x00, 0, 1, &[b'x'; 16 * 1024])).await.unwrap();
    }
    io.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let block = request_block();
    for frame in frame::encode_header_block(3, true, &block, 16_384) {
        io.write_all(&frame).await.unwrap();
    }
    io.flush().await.unwrap();
    let (closed, headers) = read_until_close(&mut io).await;
    assert!(!closed, "server killed the connection over DATA for a closed stream");
    assert_eq!(headers, b"headers", "second request was not served");
    running.stop();
}

/// Empty CONTINUATION frames add no block bytes, so only a frame-count cap can
/// stop a CONTINUATION flood (CVE-2024-27316 class).
#[tokio::test]
async fn empty_continuation_flood_is_closed() {
    let (address, running) = serve(
        |_request: Request| async { Ok::<_, Response>(Response::from_text("ok")) },
        Http2Config::default(),
    )
    .await;
    let mut io = TcpStream::connect(address).await.unwrap();
    handshake(&mut io).await;

    io.write_all(&raw_frame(0x01, 0x00, 1, &[])).await.unwrap();
    for _ in 0..1000 {
        if io.write_all(&raw_frame(0x09, 0x00, 1, &[])).await.is_err() {
            // The server already enforced the frame cap and closed the
            // connection, which is the behavior under test.
            break;
        }
    }
    let _ = io.flush().await;
    let (closed, headers) = read_until_close(&mut io).await;
    assert!(headers.is_empty(), "server completed a request after a CONTINUATION flood");
    assert!(closed, "server accepted 1000 empty CONTINUATION frames");
    running.stop();
}

/// WINDOW_UPDATE, SETTINGS ACK, and GOAWAY must count against the cheap-frame
/// budget like PING/PRIORITY/unknown frames.
#[tokio::test]
async fn cheap_frame_floods_are_bounded() {
    let (address, running) = serve(
        |_request: Request| async {
            // Keep one stream alive so GOAWAY does not end the loop by itself.
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok::<_, Response>(Response::from_text("late"))
        },
        Http2Config::default(),
    )
    .await;
    let mut io = TcpStream::connect(address).await.unwrap();
    handshake(&mut io).await;

    let block = request_block();
    for frame in frame::encode_header_block(1, false, &block, 16_384) {
        io.write_all(&frame).await.unwrap();
    }
    let ack = frame::encode_settings_ack();
    let goaway = frame::encode_goaway(1, 0, &[]);
    'flood: for _ in 0..5_001 {
        if io.write_all(&ack).await.is_err() || io.write_all(&goaway).await.is_err() {
            break 'flood;
        }
    }
    for _ in 0..5_001 {
        if io.write_all(&frame::encode_window_update(0, 1)).await.is_err() {
            break;
        }
    }
    let _ = io.flush().await;
    let (closed, _) = read_until_close(&mut io).await;
    assert!(closed, "cheap-frame flood was accepted");
    running.stop();
}

/// RFC 9113 §6.2: no frame other than CONTINUATION may be interleaved with a
/// header block.
#[tokio::test]
async fn interleaved_frame_with_header_block_is_closed() {
    for frame_type in [0x06u8, 0x00u8] {
        let (address, running) = serve(
            |_request: Request| async { Ok::<_, Response>(Response::from_text("ok")) },
            Http2Config::default(),
        )
        .await;
        let mut io = TcpStream::connect(address).await.unwrap();
        handshake(&mut io).await;
        io.write_all(&raw_frame(0x01, 0x00, 1, &[])).await.unwrap();
        if frame_type == 0x06 {
            io.write_all(&frame::encode_ping(false, *b"12345678")).await.unwrap();
        } else {
            io.write_all(&raw_frame(0x00, 0x00, 1, b"hello")).await.unwrap();
        }
        let block = request_block();
        io.write_all(&raw_frame(0x09, 0x04, 1, &block)).await.unwrap();
        io.flush().await.unwrap();
        let (closed, headers) = read_until_close(&mut io).await;
        assert!(headers.is_empty(), "server served a request with an interleaved frame");
        assert!(closed, "server accepted an interleaved frame");
        running.stop();
    }
}

/// Opaque/non-UTF8 Host values must not bypass the `:authority` check.
#[tokio::test]
async fn opaque_host_does_not_bypass_authority_check() {
    let called = Arc::new(AtomicBool::new(false));
    let handler_called = called.clone();
    let (address, running) = serve(
        move |_request: Request| {
            let handler_called = handler_called.clone();
            async move {
                handler_called.store(true, Ordering::Release);
                Ok::<_, Response>(Response::from_text("ok"))
            }
        },
        Http2Config::default(),
    )
    .await;
    let mut io = TcpStream::connect(address).await.unwrap();
    handshake(&mut io).await;
    let block = HpackEncoder::new().encode(&[
        (b":method", b"GET"),
        (b":scheme", b"https"),
        (b":authority", b"example.com"),
        (b":path", b"/"),
        (b"host", &[0x80, 0x81]),
    ]);
    for frame in frame::encode_header_block(1, true, &block, 16_384) {
        io.write_all(&frame).await.unwrap();
    }
    io.flush().await.unwrap();
    let _ = read_until_close(&mut io).await;
    assert!(!called.load(Ordering::Acquire), "server accepted an opaque Host header");
    running.stop();
}

/// A client that never reads must not make the server buffer an unbounded
/// streaming response.
#[tokio::test(flavor = "current_thread")]
async fn slow_reader_response_is_backpressured() {
    use futures_util::stream;

    let (address, running) = serve(
        move |_request: Request| async move {
            let chunks = stream::iter((0..1024).map(|_| Ok::<_, http::Error>(Bytes::from(vec![b'x'; 64 * 1024]))));
            Ok::<_, Response>(
                Response::builder()
                    .status(200)
                    .body(http::ResponseBody::from_stream(chunks))
                    .unwrap(),
            )
        },
        Http2Config::default(),
    )
    .await;
    let mut io = TcpStream::connect(address).await.unwrap();
    handshake(&mut io).await;
    let block = request_block();
    for frame in frame::encode_header_block(1, true, &block, 16_384) {
        io.write_all(&frame).await.unwrap();
    }
    io.flush().await.unwrap();

    // Read only the response head, then stop.
    let mut buf = vec![0u8; 65536];
    let mut decoder = FrameDecoder::new(1 << 20);
    let mut got_headers = false;
    for _ in 0..20 {
        let n = match timeout(Duration::from_millis(200), io.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) => break,
        };
        decoder.push(&buf[..n]);
        while let Ok(Some(frame)) = decoder.next_frame() {
            if matches!(
                frame,
                Frame::Headers {
                    stream_id: 1,
                    ..
                }
            ) {
                got_headers = true;
            }
        }
        if got_headers {
            break;
        }
    }
    assert!(got_headers, "response headers were not received");

    let before = alloc_counter::counters().live_bytes;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let growth = alloc_counter::counters().live_bytes - before;
    assert!(
        growth < 4 * 1024 * 1024,
        "server buffered {growth} bytes for a client that is not reading"
    );
    running.stop();
}

/// `:path` is path-and-query, never authority-form. `//foo/admin` must stay a
/// path even though the generic URI parser would treat it as an authority.
#[tokio::test]
async fn h2_double_slash_path_is_not_an_authority() {
    let (address, running) = serve(
        |request: Request| async move { Ok::<_, Response>(Response::from_text(request.uri().path().to_owned())) },
        Http2Config::default(),
    )
    .await;
    let mut io = TcpStream::connect(address).await.unwrap();
    handshake(&mut io).await;
    let block = HpackEncoder::new().encode(&[
        (b":method", b"GET"),
        (b":scheme", b"https"),
        (b":authority", b"foo"),
        (b":path", b"//foo/admin"),
    ]);
    for frame in frame::encode_header_block(1, true, &block, 16_384) {
        io.write_all(&frame).await.unwrap();
    }
    io.flush().await.unwrap();

    let mut buf = vec![0u8; 65536];
    let mut decoder = FrameDecoder::new(1 << 20);
    let mut body = Vec::new();
    for _ in 0..50 {
        let n = match timeout(Duration::from_millis(200), io.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) => break,
        };
        decoder.push(&buf[..n]);
        while let Ok(Some(frame)) = decoder.next_frame() {
            if let Frame::Data {
                data, ..
            } = frame
            {
                body.extend_from_slice(&data);
            }
        }
        if !body.is_empty() {
            break;
        }
    }
    assert_eq!(body, b"//foo/admin");
    running.stop();
}

#[tokio::test]
async fn h2_informational_final_response_becomes_500() {
    use http::http2::HpackDecoder;

    let (address, running) = serve(
        |_request: Request| async { Ok::<_, Response>(Response::builder().status(103).body(()).unwrap()) },
        Http2Config::default(),
    )
    .await;
    let mut io = TcpStream::connect(address).await.unwrap();
    handshake(&mut io).await;
    let block = request_block();
    for frame in frame::encode_header_block(1, true, &block, 16_384) {
        io.write_all(&frame).await.unwrap();
    }
    io.flush().await.unwrap();

    let mut buf = vec![0u8; 65536];
    let mut decoder = FrameDecoder::new(1 << 20);
    let mut hpack = HpackDecoder::default();
    let mut status = None;
    for _ in 0..50 {
        let n = match timeout(Duration::from_millis(200), io.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) => break,
        };
        decoder.push(&buf[..n]);
        while let Ok(Some(frame)) = decoder.next_frame() {
            if let Frame::Headers {
                fragment,
                end_headers,
                ..
            } = frame
                && end_headers
            {
                status = hpack.decode_response(&fragment).ok().map(|(status, _)| status);
            }
        }
        if status.is_some() {
            break;
        }
    }
    assert_eq!(status, Some(http::StatusCode::INTERNAL_SERVER_ERROR));
    running.stop();
}
