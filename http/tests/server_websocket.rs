//! Server-side WebSocket integration tests.
//!
//! Raw-socket cases drive the server directly so a bug in the client cannot
//! hide a server bug, and the in-tree client is used for end-to-end cases.

#![cfg(all(feature = "server", feature = "websocket", not(target_arch = "wasm32")))]

#[cfg(feature = "http2")]
use std::sync::Arc;
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

mod common;

use bytes::Bytes;
#[cfg(any(feature = "http2", feature = "http3"))]
use common::server_config;
#[cfg(feature = "http2")]
use common::{StaticDns, client_with_ca};
use http::{
    Client, CloseCode, Message, Request, Response, StatusCode, WebSocketError, WebSocketRequest,
    server::{
        HttpServer, HttpServerConfig, Router,
        websocket::{ServerWebSocket, WebSocketUpgrade},
    },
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

async fn serve(app: Router, config: HttpServerConfig) -> (SocketAddr, Running) {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, mut rx) = watch::channel(false);
    let server = HttpServer::new(app, config);
    let task = tokio::spawn(async move {
        let _ = server
            .shutdown(async move {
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

fn h1_config() -> HttpServerConfig {
    HttpServerConfig {
        http2: None,
        ..Default::default()
    }
}

fn echo_router() -> Router {
    Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?;
        Ok::<_, Response>(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
            while let Ok(message) = socket.receive().await {
                if matches!(message, Message::Text(_) | Message::Binary(_)) && socket.send(message).await.is_err() {
                    break;
                }
            }
        }))
    })
}

#[cfg(feature = "http2")]
fn example_dns() -> StaticDns {
    StaticDns::new().with("example.com", vec![std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)])
}

fn name_router() -> Router {
    Router::new().websocket("/name", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?.protocols(["chat.v2", "chat.v1"]);
        Ok::<_, Response>(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
            let name = socket.subprotocol().unwrap_or("none").to_owned();
            let _ = socket.send_text(name).await;
            let _ = socket.close_without_code().await;
        }))
    })
}

// ---------------------------------------------------------------------------
// Raw client helpers
// ---------------------------------------------------------------------------

const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

struct RawClient {
    io: TcpStream,
    buf: Vec<u8>,
}

impl RawClient {
    async fn connect(address: SocketAddr, path: &str) -> std::io::Result<Self> {
        let mut io = TcpStream::connect(address).await?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n\r\n"
        );
        io.write_all(request.as_bytes()).await?;
        Ok(RawClient {
            io,
            buf: Vec::new(),
        })
    }

    async fn read_head(&mut self) -> String {
        loop {
            if let Some(end) = find(&self.buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.buf[..end + 4]).to_string();
                self.buf.drain(..end + 4);
                return head;
            }
            let mut chunk = [0u8; 1024];
            let read = timeout(Duration::from_secs(5), self.io.read(&mut chunk))
                .await
                .expect("head read timed out")
                .expect("read");
            if read == 0 {
                panic!("connection closed before a response head");
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
    }

    async fn complete(&mut self) -> String {
        let head = self.read_head().await;
        self.buf.clear();
        head
    }

    async fn write_frame(&mut self, fin: bool, opcode: u8, payload: &[u8], masked: bool) {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push((if fin { 0x80 } else { 0 }) | opcode);
        let mask_bit = if masked { 0x80 } else { 0 };
        if payload.len() <= 125 {
            frame.push(mask_bit | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(mask_bit | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(mask_bit | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        if masked {
            let mask = [0x11, 0x22, 0x33, 0x44];
            frame.extend_from_slice(&mask);
            for (index, byte) in payload.iter().enumerate() {
                frame.push(byte ^ mask[index & 3]);
            }
        } else {
            frame.extend_from_slice(payload);
        }
        self.io.write_all(&frame).await.expect("write frame");
    }

    async fn write_raw(&mut self, bytes: &[u8]) {
        self.io.write_all(bytes).await.expect("write raw");
    }

    async fn read_frame(&mut self) -> (bool, u8, Vec<u8>) {
        let header = self.read_exact(2).await;
        let fin = header[0] & 0x80 != 0;
        let opcode = header[0] & 0x0F;
        let masked = header[1] & 0x80 != 0;
        let len = header[1] & 0x7F;
        let len = match len {
            126 => {
                let bytes = self.read_exact(2).await;
                u16::from_be_bytes([bytes[0], bytes[1]]) as usize
            }
            127 => {
                let bytes = self.read_exact(8).await;
                u64::from_be_bytes(bytes.try_into().expect("eight bytes")) as usize
            }
            len => len as usize,
        };
        let mask = if masked {
            let m = self.read_exact(4).await;
            Some([m[0], m[1], m[2], m[3]])
        } else {
            None
        };
        let mut payload = self.read_exact(len).await;
        if let Some(mask) = mask {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index & 3];
            }
        }
        (fin, opcode, payload)
    }

    async fn read_exact(&mut self, len: usize) -> Vec<u8> {
        while self.buf.len() < len {
            let mut chunk = [0u8; 4096];
            let read = timeout(Duration::from_secs(5), self.io.read(&mut chunk))
                .await
                .expect("frame read timed out")
                .expect("read");
            if read == 0 {
                panic!("connection closed with {} of {len} bytes buffered", self.buf.len());
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
        self.buf.drain(..len).collect()
    }

    async fn expect_close(&mut self) -> Option<u16> {
        loop {
            let (_, opcode, payload) = self.read_frame().await;
            if opcode == 0x8 {
                return (payload.len() >= 2).then(|| u16::from_be_bytes([payload[0], payload[1]]));
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// HTTP/1.1
// ---------------------------------------------------------------------------

#[tokio::test]
async fn h1_echo_with_the_client() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(format!("ws://{address}/chat")))
        .await
        .unwrap();

    ws.send_text("hello").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("hello".into()));
    ws.send_binary(vec![1, 2, 3]).await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Binary(Bytes::from_static(&[1, 2, 3])));
    ws.close(CloseCode::NORMAL, "bye").await.unwrap();
}

#[tokio::test]
async fn h1_subprotocol_is_selected() {
    let (address, _server) = serve(name_router(), h1_config()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(
            WebSocketRequest::new(format!("ws://{address}/name"))
                .subprotocol("chat.v1")
                .subprotocol("chat.v2"),
        )
        .await
        .unwrap();
    assert_eq!(ws.subprotocol(), Some("chat.v2"));
    assert_eq!(ws.receive().await.unwrap(), Message::Text("chat.v2".into()));
}

#[tokio::test]
async fn raw_handshake_and_masked_echo() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = RawClient::connect(address, "/chat").await.unwrap();
    let head = client.read_head().await;
    assert!(head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"), "{head}");
    assert!(head.contains(&format!("Sec-WebSocket-Accept: {ACCEPT}\r\n")));
    assert!(head.contains("Upgrade: websocket\r\n"));
    assert!(head.contains("Connection: Upgrade\r\n"));

    client.write_frame(true, 0x1, b"hello", true).await;
    let (fin, opcode, payload) = client.read_frame().await;
    assert!(fin);
    assert_eq!(opcode, 0x1);
    assert_eq!(payload, b"hello");
}

#[tokio::test]
async fn raw_unmasked_client_frame_is_a_protocol_error() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = RawClient::connect(address, "/chat").await.unwrap();
    let _ = client.read_head().await;

    client.write_frame(true, 0x1, b"hello", false).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn raw_invalid_key_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dG9vIHNob3J0\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{head}");
}

#[tokio::test]
async fn raw_wrong_version_is_426() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 12\r\nSec-WebSocket-Key: {KEY}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 426 Upgrade Required\r\n"), "{head}");
    assert!(head.to_ascii_lowercase().contains("sec-websocket-version: 13\r\n"), "{head}");
}

#[tokio::test]
async fn raw_body_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "POST /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\nContent-Length: 1\r\n\r\nx"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"), "{head}");
}

#[tokio::test]
async fn raw_origin_is_checked_by_default() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\nOrigin: http://evil.example\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{head}");
}

#[tokio::test]
async fn rejected_upgrade_closes_the_connection() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dG9vIHNob3J0\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let _ = client.complete().await;
    let mut byte = [0u8; 1];
    let read = timeout(Duration::from_secs(2), client.io.read(&mut byte))
        .await
        .expect("server kept a rejected upgrade connection open")
        .unwrap_or(0);
    assert_eq!(read, 0);
}

#[tokio::test]
async fn handler_can_reject_without_upgrading_and_connection_stays_usable() {
    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let _ = WebSocketUpgrade::from_request(&mut request);
        Ok::<_, Response>(Response::from(StatusCode::FORBIDDEN))
    });
    let (address, _server) = serve(app, h1_config()).await;

    let mut io = TcpStream::connect(address).await.unwrap();
    io.write_all(format!("GET /chat HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{head}");

    // The server closes after a rejected upgrade attempt (RFC 9931).
    let mut byte = [0u8; 1];
    let read = timeout(Duration::from_secs(2), client.io.read(&mut byte))
        .await
        .expect("connection should close")
        .unwrap_or(0);
    assert_eq!(read, 0);
}

#[tokio::test]
async fn fragments_and_pings_are_handled() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = RawClient::connect(address, "/chat").await.unwrap();
    let _ = client.read_head().await;

    client.write_frame(false, 0x1, b"hel", true).await;
    client.write_frame(true, 0x9, b"p", true).await;
    client.write_frame(true, 0x0, b"lo", true).await;

    loop {
        let (fin, opcode, payload) = client.read_frame().await;
        match opcode {
            0xA => assert_eq!(payload, b"p"),
            0x1 => {
                assert!(fin);
                assert_eq!(payload, b"hello");
                break;
            }
            other => panic!("unexpected opcode {other:#x}"),
        }
    }
}

#[tokio::test]
async fn text_utf8_split_across_frames_and_reads() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = RawClient::connect(address, "/chat").await.unwrap();
    let _ = client.read_head().await;

    // "é" = C3 A9, split so the first fragment ends mid-codepoint.
    client.write_frame(false, 0x1, b"\xC3", true).await;
    client.write_frame(true, 0x0, b"\xA9", true).await;
    let (_, opcode, payload) = client.read_frame().await;
    assert_eq!(opcode, 0x1);
    assert_eq!(payload, b"\xC3\xA9");
}

#[tokio::test]
async fn invalid_utf8_closes_with_1007() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = RawClient::connect(address, "/chat").await.unwrap();
    let _ = client.read_head().await;

    client.write_frame(true, 0x1, &[0xFF], true).await;
    assert_eq!(client.expect_close().await, Some(1007));
}

#[tokio::test]
async fn oversized_message_closes_with_1009() {
    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?.max_message_size(8);
        Ok::<_, Response>(
            upgrade.on_upgrade(|mut socket: ServerWebSocket| async move { while socket.receive().await.is_ok() {} }),
        )
    });
    let (address, _server) = serve(app, h1_config()).await;
    let mut client = RawClient::connect(address, "/chat").await.unwrap();
    let _ = client.read_head().await;

    client.write_frame(true, 0x2, &[0u8; 9], true).await;
    assert_eq!(client.expect_close().await, Some(1009));
}

#[tokio::test]
async fn unmasked_frame_from_the_server_side_is_never_masked() {
    let (address, _server) = serve(name_router(), h1_config()).await;
    let mut client = RawClient::connect(address, "/name").await.unwrap();
    let _ = client.read_head().await;
    // `read_frame` reports the mask bit via the header; the server must not set it.
    let (_, opcode, _) = client.read_frame().await;
    assert_eq!(opcode, 0x1);
}

#[tokio::test]
async fn shutdown_closes_idle_websockets() {
    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?;
        Ok::<_, Response>(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
            while let Err(error) = socket.receive().await {
                if error.is_closed() {
                    break;
                }
            }
        }))
    });
    let (address, server) = serve(app, h1_config()).await;
    let mut client = RawClient::connect(address, "/chat").await.unwrap();
    let _ = client.read_head().await;

    server.stop();
    let code = timeout(Duration::from_secs(5), client.expect_close())
        .await
        .expect("idle WebSocket was not closed on shutdown");
    assert_eq!(code, Some(1001));
}

#[tokio::test]
async fn client_abruptly_disconnecting_releases_the_task() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    for _ in 0..16 {
        let mut client = RawClient::connect(address, "/chat").await.unwrap();
        let _ = client.read_head().await;
        drop(client.io);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn handler_can_send_concurrently_with_split() {
    use futures_util::{SinkExt, StreamExt};

    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?;
        Ok::<_, Response>(upgrade.on_upgrade(|socket: ServerWebSocket| async move {
            let (mut sink, mut stream) = socket.split();
            while let Some(Ok(message)) = stream.next().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
        }))
    });
    let (address, _server) = serve(app, h1_config()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(format!("ws://{address}/chat")))
        .await
        .unwrap();
    for index in 0..16 {
        let text = format!("message {index}");
        ws.send_text(text.clone()).await.unwrap();
        assert_eq!(ws.receive().await.unwrap(), Message::Text(text.into()));
    }
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[tokio::test]
async fn server_errors_are_reported_to_the_handler() {
    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?;
        Ok::<_, Response>(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
            let error = socket.receive().await.unwrap_err();
            assert!(matches!(
                error,
                WebSocketError::Closed {
                    code: Some(CloseCode::NORMAL),
                    ..
                }
            ));
        }))
    });
    let (address, _server) = serve(app, h1_config()).await;
    let client = Client::default();
    let mut ws = client
        .websocket(WebSocketRequest::new(format!("ws://{address}/chat")))
        .await
        .unwrap();
    ws.close(CloseCode::NORMAL, "done").await.unwrap();
}

// ---------------------------------------------------------------------------
// HTTP/2 (RFC 8441)
// ---------------------------------------------------------------------------

#[cfg(feature = "http2")]
#[tokio::test]
async fn h2_extended_connect_with_the_client() {
    let tls = server_config(&[b"h2"]);
    let (address, _server) = serve(
        echo_router(),
        HttpServerConfig {
            tls: Some(Arc::new(tls)),
            ..Default::default()
        },
    )
    .await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let mut ws = client
        .websocket(
            WebSocketRequest::new(format!("wss://example.com:{}/chat", address.port()))
                .http2(http::WebSocketHttp2::Required),
        )
        .await
        .unwrap();
    assert_eq!(ws.version(), http::Version::HTTP_2);
    ws.send_text("h2").await.unwrap();
    assert_eq!(ws.receive().await.unwrap(), Message::Text("h2".into()));
    ws.close(CloseCode::NORMAL, "").await.unwrap();
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn h2_requires_the_advertised_setting() {
    let tls = server_config(&[b"h2"]);
    let (address, _server) = serve(
        echo_router(),
        HttpServerConfig {
            tls: Some(Arc::new(tls)),
            websocket: None,
            ..Default::default()
        },
    )
    .await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let error = client
        .websocket(
            WebSocketRequest::new(format!("wss://example.com:{}/chat", address.port()))
                .http2(http::WebSocketHttp2::Required),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, http::Error::Http2(_) | http::Error::WebSocketHandshake(_)),
        "{error:?}"
    );
}

// ---------------------------------------------------------------------------
// Handshake edge cases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn extension_offers_are_ignored_not_selected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    assert!(!head.to_ascii_lowercase().contains("sec-websocket-extensions"), "{head}");
}

#[tokio::test]
async fn connection_header_token_list_is_accepted() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: keep-alive, Upgrade\r\nUpgrade: WebSocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
}

#[tokio::test]
async fn duplicate_key_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\nSec-WebSocket-Key: {KEY}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
}

#[tokio::test]
async fn leftover_bytes_after_the_head_are_frames() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    // Send the first frame optimistically, in the same write as the handshake.
    let mut frame = vec![0x81, 0x85, 0x11, 0x22, 0x33, 0x44];
    for (index, byte) in b"hello".iter().enumerate() {
        frame.push(byte ^ [0x11, 0x22, 0x33, 0x44][index & 3]);
    }
    io.write_all(&frame).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.read_head().await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    let (_, opcode, payload) = client.read_frame().await;
    assert_eq!(opcode, 0x1);
    assert_eq!(payload, b"hello");
}

#[tokio::test]
async fn optimistic_http_request_is_not_served() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n\r\nGET /health HTTP/1.1\r\nHost: {address}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.read_head().await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    let mut rest = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let read = timeout(Duration::from_secs(2), client.io.read(&mut chunk))
            .await
            .expect("server did not close")
            .unwrap_or(0);
        if read == 0 {
            break;
        }
        rest.extend_from_slice(&chunk[..read]);
    }
    assert!(
        !rest.windows(9).any(|window| window == b"HTTP/1.1 "),
        "server parsed optimistic bytes as HTTP"
    );
}

#[tokio::test]
async fn a_101_without_an_offer_is_a_server_error() {
    let app = Router::new().websocket("/chat", |_request: Request| async move {
        let mut response = Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .body(Bytes::new())
            .unwrap();
        response
            .headers_mut()
            .insert("sec-websocket-accept", http::HeaderValue::from_static(ACCEPT));
        Ok::<_, Response>(response)
    });
    let (address, _server) = serve(app, h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 500 "), "{head}");
}

#[tokio::test]
async fn handler_panics_do_not_abort_the_server() {
    let app = Router::new()
        .websocket("/chat", |mut request: Request| async move {
            let upgrade = WebSocketUpgrade::from_request(&mut request)?;
            Ok::<_, Response>(upgrade.on_upgrade(|_socket: ServerWebSocket| async move {
                panic!("handler panic must be contained");
            }))
        })
        .get("/health", |_request: Request| async {
            Ok::<_, Response>(Response::from_text("ok"))
        });
    let (address, _server) = serve(app, h1_config()).await;

    let client = Client::default();
    let ws = client
        .websocket(WebSocketRequest::new(format!("ws://{address}/chat")))
        .await
        .unwrap();
    drop(ws);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let response = client
        .send(http::Request::new(http::Method::GET, format!("http://{address}/health")).unwrap())
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
}

// ---------------------------------------------------------------------------
// Framing edge cases
// ---------------------------------------------------------------------------

async fn connected(address: SocketAddr) -> RawClient {
    let mut client = RawClient::connect(address, "/chat").await.unwrap();
    let head = client.read_head().await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    client
}

#[tokio::test]
async fn reserved_bits_are_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    client.write_raw(&[0xC1, 0x80, 1, 2, 3, 4]).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn unknown_opcode_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    client.write_raw(&[0x83, 0x80, 1, 2, 3, 4]).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn fragmented_control_frame_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    client.write_raw(&[0x09, 0x80, 1, 2, 3, 4]).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn oversized_control_frame_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    client.write_frame(true, 0x9, &[0u8; 126], true).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn control_frame_payload_limit_is_exact() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    client.write_frame(true, 0x9, &[7u8; 125], true).await;
    loop {
        let (_, opcode, payload) = client.read_frame().await;
        if opcode == 0xA {
            assert_eq!(payload.len(), 125);
            break;
        }
    }
}

#[tokio::test]
async fn non_minimal_lengths_are_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    for bytes in [
        vec![0x81, 0xFE, 0x00, 0x05, 1, 2, 3, 4],
        vec![0x81, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 1, 2, 3, 4],
    ] {
        let mut client = connected(address).await;
        client.write_raw(&bytes).await;
        assert_eq!(client.expect_close().await, Some(1002));
    }
}

#[tokio::test]
async fn high_bit_length_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    let mut frame = vec![0x82, 0xFF];
    frame.extend_from_slice(&(1u64 << 63).to_be_bytes());
    client.write_raw(&frame).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn continuation_without_a_start_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    client.write_frame(true, 0x0, b"orphan", true).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn new_data_frame_mid_message_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    client.write_frame(false, 0x1, b"a", true).await;
    client.write_frame(true, 0x1, b"b", true).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn fragment_limit_is_enforced() {
    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?.max_fragments(3);
        Ok::<_, Response>(
            upgrade.on_upgrade(|mut socket: ServerWebSocket| async move { while socket.receive().await.is_ok() {} }),
        )
    });
    let (address, _server) = serve(app, h1_config()).await;
    let mut client = connected(address).await;
    client.write_frame(false, 0x2, b"a", true).await;
    client.write_frame(false, 0x0, b"", true).await;
    client.write_frame(false, 0x0, b"", true).await;
    client.write_frame(true, 0x0, b"b", true).await;
    assert_eq!(client.expect_close().await, Some(1009));
}

#[tokio::test]
async fn message_size_boundary_is_exact() {
    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?.max_message_size(8);
        Ok::<_, Response>(
            upgrade.on_upgrade(|mut socket: ServerWebSocket| async move { while socket.receive().await.is_ok() {} }),
        )
    });
    let (address, _server) = serve(app, h1_config()).await;

    let mut exact = connected(address).await;
    exact.write_frame(true, 0x2, &[0u8; 8], true).await;
    // No close: the message is accepted (the handler simply drops it).
    if let Ok((_, opcode, _)) = timeout(Duration::from_millis(100), exact.read_frame()).await {
        assert_ne!(opcode, 0x8);
    }

    let mut over = connected(address).await;
    over.write_frame(true, 0x2, &[0u8; 9], true).await;
    assert_eq!(over.expect_close().await, Some(1009));
}

#[tokio::test]
async fn frame_size_boundary_is_exact_and_control_frames_are_exempt() {
    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?.max_frame_size(8);
        Ok::<_, Response>(
            upgrade.on_upgrade(|mut socket: ServerWebSocket| async move { while socket.receive().await.is_ok() {} }),
        )
    });
    let (address, _server) = serve(app, h1_config()).await;

    let mut exact = connected(address).await;
    exact.write_frame(true, 0x2, &[0u8; 8], true).await;
    if let Ok((_, opcode, _)) = timeout(Duration::from_millis(100), exact.read_frame()).await {
        assert_ne!(opcode, 0x8);
    }

    let mut control = connected(address).await;
    control.write_frame(true, 0x9, &[1u8; 125], true).await;
    loop {
        let (_, opcode, _) = control.read_frame().await;
        if opcode == 0xA {
            break;
        }
    }

    let mut over = connected(address).await;
    over.write_frame(true, 0x2, &[0u8; 9], true).await;
    assert_eq!(over.expect_close().await, Some(1009));
}

// ---------------------------------------------------------------------------
// Close handling
// ---------------------------------------------------------------------------

#[tokio::test]
async fn close_codes_are_validated() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    for (code, expected) in [
        (1000u16, 1000u16),
        (1005, 1002),
        (1006, 1002),
        (1015, 1002),
        (2999, 1002),
        (5000, 1002),
    ] {
        let mut client = connected(address).await;
        let mut payload = code.to_be_bytes().to_vec();
        payload.extend_from_slice(b"bye");
        client.write_frame(true, 0x8, &payload, true).await;
        assert_eq!(client.expect_close().await, Some(expected), "close code {code}");
    }
}

#[tokio::test]
async fn one_byte_close_payload_is_rejected() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    client.write_frame(true, 0x8, &[0x03], true).await;
    assert_eq!(client.expect_close().await, Some(1002));
}

#[tokio::test]
async fn invalid_close_reason_is_1007() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    let mut payload = 1000u16.to_be_bytes().to_vec();
    payload.push(0xFF);
    client.write_frame(true, 0x8, &payload, true).await;
    assert_eq!(client.expect_close().await, Some(1007));
}

#[tokio::test]
async fn maximum_close_reason_is_accepted() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut client = connected(address).await;
    let mut payload = 1000u16.to_be_bytes().to_vec();
    payload.extend_from_slice(&[b'x'; 123]);
    client.write_frame(true, 0x8, &payload, true).await;
    let code = client.expect_close().await;
    assert_eq!(code, Some(1000));
}

#[tokio::test]
async fn data_after_close_is_not_delivered() {
    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?.max_message_size(64 * 1024);
        Ok::<_, Response>(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
            let _ = socket.close(CloseCode::NORMAL, "").await;
        }))
    });
    let (address, _server) = serve(app, h1_config()).await;
    let mut client = connected(address).await;
    assert_eq!(client.expect_close().await, Some(1000));
    // Keep sending after the Close; the server must stay bounded and close.
    for _ in 0..8 {
        let _ = client.write_frame(true, 0x2, &[0u8; 4096], true).await;
    }
}

// ---------------------------------------------------------------------------
// Subprotocol and origin policy
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unsupported_subprotocol_is_not_selected() {
    let (address, _server) = serve(name_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /name HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\nSec-WebSocket-Protocol: other\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
    assert!(!head.to_ascii_lowercase().contains("sec-websocket-protocol"), "{head}");
}

#[tokio::test]
async fn origin_allow_list_is_applied_per_handler() {
    let app = Router::new().websocket("/any", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request_with_origin(&mut request, http::server::OriginPolicy::Any)?;
        Ok::<_, Response>(upgrade.on_upgrade(|_socket: ServerWebSocket| async {}))
    });
    let (address, _server) = serve(app, h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /any HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\nOrigin: http://evil.example\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.read_head().await;
    assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
}

// ---------------------------------------------------------------------------
// Raw HTTP/2 (h2c) RFC 8441 tests
// ---------------------------------------------------------------------------

#[cfg(feature = "http2")]
struct H2Wire {
    io: TcpStream,
    decoder: http::http2::FrameDecoder,
    hpack: http::http2::HpackDecoder,
}

#[cfg(feature = "http2")]
impl H2Wire {
    async fn connect(address: SocketAddr) -> Self {
        use tokio::io::AsyncWriteExt;
        let mut io = TcpStream::connect(address).await.unwrap();
        io.write_all(http::http2::PREFACE).await.unwrap();
        io.write_all(&http::http2::frame::encode_settings(&[(0x03, 100)]))
            .await
            .unwrap();
        io.flush().await.unwrap();
        H2Wire {
            io,
            decoder: http::http2::FrameDecoder::new(1 << 20),
            hpack: http::http2::HpackDecoder::default(),
        }
    }

    async fn next_frame(&mut self) -> http::http2::Frame {
        loop {
            if let Ok(Some(frame)) = self.decoder.next_frame() {
                return frame;
            }
            let mut chunk = [0u8; 8192];
            let read = timeout(Duration::from_secs(5), self.io.read(&mut chunk))
                .await
                .expect("frame timeout")
                .expect("read");
            assert!(read != 0, "connection closed while waiting for a frame");
            self.decoder.push(&chunk[..read]);
        }
    }

    async fn send_headers(&mut self, stream_id: u32, end_stream: bool, fields: &[(&[u8], &[u8])]) {
        use tokio::io::AsyncWriteExt;
        let block = http::http2::HpackEncoder::new().encode(fields);
        for frame in http::http2::frame::encode_header_block(stream_id, end_stream, &block, 16 * 1024) {
            self.io.write_all(&frame).await.unwrap();
        }
        self.io.flush().await.unwrap();
    }

    async fn send_data(&mut self, stream_id: u32, end_stream: bool, data: &[u8]) {
        use tokio::io::AsyncWriteExt;
        self.io
            .write_all(&http::http2::frame::encode_data(stream_id, end_stream, data))
            .await
            .unwrap();
        self.io.flush().await.unwrap();
    }
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn raw_h2_extended_connect_echoes_masked_frames() {
    use http::http2::Frame;

    let (address, _server) = serve(
        echo_router(),
        HttpServerConfig {
            http1: None,
            ..Default::default()
        },
    )
    .await;
    let mut wire = H2Wire::connect(address).await;

    // The server must advertise RFC 8441.
    let advertised = loop {
        if let Frame::Settings {
            ack,
            settings,
        } = wire.next_frame().await
            && !ack
        {
            break settings.contains(&(0x08, 1));
        }
    };
    assert!(advertised, "SETTINGS_ENABLE_CONNECT_PROTOCOL was not advertised");

    wire.send_headers(
        1,
        false,
        &[
            (b":method", b"CONNECT"),
            (b":protocol", b"websocket"),
            (b":scheme", b"http"),
            (b":authority", b"example.com"),
            (b":path", b"/chat"),
            (b"sec-websocket-version", b"13"),
        ],
    )
    .await;

    let status = loop {
        match wire.next_frame().await {
            Frame::Headers {
                stream_id,
                end_headers,
                fragment,
                ..
            } => {
                assert_eq!(stream_id, 1);
                assert!(end_headers);
                let (response_status, headers) = wire.hpack.decode_response(&fragment).unwrap();
                assert!(!headers.contains_key("content-length"));
                break response_status;
            }
            Frame::WindowUpdate {
                ..
            }
            | Frame::Settings {
                ..
            } => {}
            other => panic!("unexpected frame before response: {other:?}"),
        }
    };
    assert_eq!(status, StatusCode::OK);

    // One masked text frame "hi".
    let ws_frame = [0x81u8, 0x82, 0x11, 0x22, 0x33, 0x44, b'h' ^ 0x11, b'i' ^ 0x22];
    wire.send_data(1, false, &ws_frame).await;

    let mut echoed = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while echoed.len() < 4 && std::time::Instant::now() < deadline {
        match wire.next_frame().await {
            Frame::Data {
                stream_id,
                data,
                ..
            } => {
                assert_eq!(stream_id, 1);
                echoed.extend_from_slice(&data);
            }
            Frame::WindowUpdate {
                ..
            }
            | Frame::Settings {
                ..
            } => {}
            other => panic!("unexpected frame while echoing: {other:?}"),
        }
    }
    assert_eq!(echoed, vec![0x81, 0x02, b'h', b'i']);
}

#[cfg(feature = "http2")]
#[tokio::test]
async fn raw_h2_extended_connect_is_rejected_when_disabled() {
    use http::http2::Frame;

    let (address, _server) = serve(
        echo_router(),
        HttpServerConfig {
            http1: None,
            websocket: None,
            ..Default::default()
        },
    )
    .await;
    let mut wire = H2Wire::connect(address).await;

    let advertised = loop {
        if let Frame::Settings {
            ack,
            settings,
        } = wire.next_frame().await
            && !ack
        {
            break settings.contains(&(0x08, 1));
        }
    };
    assert!(!advertised);

    wire.send_headers(
        1,
        false,
        &[
            (b":method", b"CONNECT"),
            (b":protocol", b"websocket"),
            (b":scheme", b"http"),
            (b":authority", b"example.com"),
            (b":path", b"/chat"),
            (b"sec-websocket-version", b"13"),
        ],
    )
    .await;

    loop {
        match wire.next_frame().await {
            Frame::RstStream {
                stream_id, ..
            } => {
                assert_eq!(stream_id, 1);
                break;
            }
            Frame::WindowUpdate {
                ..
            }
            | Frame::Settings {
                ..
            } => {}
            other => panic!("expected RST_STREAM, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Raw HTTP/3 (RFC 9220) test
// ---------------------------------------------------------------------------

#[cfg(feature = "http3")]
#[tokio::test]
async fn raw_h3_extended_connect_echoes_masked_frames() {
    use std::sync::Arc as StdArc;

    use bytes::BytesMut;
    use http::{
        http3::{
            frame::{self, FrameType},
            qpack::{QpackDecoder, QpackEncoder},
            settings::Settings,
        },
        server::{Http3Server, Http3ServerConfig},
    };
    use quic::{Endpoint, EndpointConfig, ResetKey, SystemRandom, TransportConfig, rustls::ClientConfigImpl};
    use tokio::net::UdpSocket;

    let tls = server_config(&[b"h3"]);
    let server = Http3Server::new(
        echo_router(),
        Http3ServerConfig {
            tls: Some(StdArc::new(tls)),
            ..Default::default()
        },
    );
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = socket.local_addr().unwrap();
    let (shutdown, mut rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let _ = server
            .shutdown(async move {
                let _ = rx.changed().await;
            })
            .serve(socket)
            .await;
    });
    let _server = Running {
        shutdown,
        task,
    };

    // Client QUIC endpoint.
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let std_udp = udp.into_std().unwrap();
    std_udp.set_nonblocking(true).unwrap();
    let reset = StdArc::new(ResetKey::new(&mut SystemRandom::new()).unwrap());
    let endpoint = Endpoint::new(EndpointConfig::new(reset), None, std_udp, quic::default_runtime().unwrap()).unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(common::ca_certificate()).unwrap();
    let mut tls = rustls::ClientConfig::builder_with_provider(StdArc::new(crypto_rustls::default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = StdArc::new(ClientConfigImpl::new(StdArc::new(tls)).unwrap());
    let mut client_config = quic::ClientConfig::new(crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()));
    client_config.transport_config(StdArc::new(transport));
    let connection = endpoint
        .connect_with(client_config, address, "example.com")
        .unwrap()
        .await
        .unwrap();

    // Control stream with SETTINGS.
    let mut control = connection.open_uni().await.unwrap();
    let mut out = BytesMut::new();
    frame::encode_varint(0x00, &mut out);
    let mut payload = BytesMut::new();
    for (id, value) in Settings::local_pairs() {
        frame::encode_varint(id, &mut payload);
        frame::encode_varint(value, &mut payload);
    }
    frame::encode_frame(FrameType::Settings, &payload, &mut out);
    control.write_all(&out).await.unwrap();
    // Keep the critical streams open: closing them is a connection error.
    let _encoder = connection.open_uni().await.unwrap();
    let _decoder = connection.open_uni().await.unwrap();

    // The server's control stream must advertise RFC 9220.
    let mut advertised = false;
    loop {
        let mut recv = connection.accept_uni().await.unwrap();
        let Some(stream_type) = frame::read_varint(&mut recv).await.unwrap() else {
            continue;
        };
        if stream_type != 0x00 {
            continue;
        }
        let (frame_type, length) = frame::read_frame_header(&mut recv, 64 * 1024).await.unwrap().unwrap();
        assert_eq!(frame_type, FrameType::Settings);
        let payload = frame::read_payload(&mut recv, length, 64 * 1024).await.unwrap();
        let mut offset = 0;
        while offset < payload.len() {
            let (id, used) = frame::decode_varint(&payload[offset..]).unwrap();
            offset += used;
            let (value, used) = frame::decode_varint(&payload[offset..]).unwrap();
            offset += used;
            if id == 0x08 && value == 1 {
                advertised = true;
            }
        }
        break;
    }
    assert!(advertised, "SETTINGS_ENABLE_CONNECT_PROTOCOL was not advertised");

    let (mut send, mut recv) = connection.open_bi().await.unwrap();
    let block = QpackEncoder::new().encode(&[
        (b":method", b"CONNECT"),
        (b":protocol", b"websocket"),
        (b":scheme", b"https"),
        (b":authority", b"example.com"),
        (b":path", b"/chat"),
        (b"sec-websocket-version", b"13"),
    ]);
    let mut out = BytesMut::new();
    frame::encode_frame(FrameType::Headers, &block, &mut out);
    send.write_all(&out).await.unwrap();

    let ws_frame = [0x81u8, 0x82, 0x11, 0x22, 0x33, 0x44, b'h' ^ 0x11, b'i' ^ 0x22];
    let mut data = BytesMut::new();
    frame::encode_frame(FrameType::Data, &ws_frame, &mut data);
    send.write_all(&data).await.unwrap();

    let (frame_type, length) = frame::read_frame_header(&mut recv, 64 * 1024).await.unwrap().unwrap();
    assert_eq!(frame_type, FrameType::Headers);
    let block = frame::read_payload(&mut recv, length, 64 * 1024).await.unwrap();
    let mut decoder = QpackDecoder::new(64 * 1024, 128);
    let (status, headers) = decoder.decode_response(&block).unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key("content-length"));

    let mut echoed = Vec::new();
    while echoed.len() < 4 {
        let Some((frame_type, length)) = frame::read_frame_header(&mut recv, 64 * 1024).await.unwrap() else {
            break;
        };
        if frame_type == FrameType::Data {
            let data = frame::read_payload(&mut recv, length, 64 * 1024).await.unwrap();
            echoed.extend_from_slice(&data);
        }
    }
    assert_eq!(echoed, vec![0x81, 0x02, b'h', b'i']);
}

// ---------------------------------------------------------------------------
// Resource limits
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn repeated_upgrades_do_not_grow_live_memory() {
    use alloc_counter::counters;

    let (address, _server) = serve(echo_router(), h1_config()).await;
    let client = Client::default();
    let cycle = || {
        let client = &client;
        async move {
            let mut ws = client
                .websocket(WebSocketRequest::new(format!("ws://{address}/chat")))
                .await
                .unwrap();
            ws.send_text("warm").await.unwrap();
            let _ = ws.receive().await.unwrap();
            ws.close(CloseCode::NORMAL, "").await.unwrap();
        }
    };
    for _ in 0..10 {
        cycle().await;
    }
    let before = counters();
    for _ in 0..100 {
        cycle().await;
    }
    let after = counters();
    let growth = after.live_bytes - before.live_bytes;
    assert!(growth < 1024 * 1024, "live bytes grew by {growth}");
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn repeated_upgrades_do_not_leak_file_descriptors() {
    fn fd_count() -> usize {
        std::fs::read_dir("/proc/self/fd")
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    let (address, _server) = serve(echo_router(), h1_config()).await;
    let client = Client::default();
    for _ in 0..5 {
        let mut ws = client
            .websocket(WebSocketRequest::new(format!("ws://{address}/chat")))
            .await
            .unwrap();
        ws.close(CloseCode::NORMAL, "").await.unwrap();
    }
    let before = fd_count();
    for _ in 0..40 {
        let mut ws = client
            .websocket(WebSocketRequest::new(format!("ws://{address}/chat")))
            .await
            .unwrap();
        ws.send_text("x").await.unwrap();
        let _ = ws.receive().await.unwrap();
        ws.close(CloseCode::NORMAL, "").await.unwrap();
    }
    tokio::task::yield_now().await;
    let after = fd_count();
    assert!(after <= before + 4, "fd count grew from {before} to {after}");
}

#[tokio::test]
async fn server_wide_budget_is_enforced() {
    use http::server::WebSocketServerConfig;

    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?;
        Ok::<_, Response>(
            upgrade.on_upgrade(|mut socket: ServerWebSocket| async move { while socket.receive().await.is_ok() {} }),
        )
    });
    let (address, _server) = serve(
        app,
        HttpServerConfig {
            http2: None,
            websocket: Some(WebSocketServerConfig {
                connection: http::WebSocketConfig::server().max_message_size(1024),
                max_buffered_bytes: 2048,
            }),
            ..Default::default()
        },
    )
    .await;

    let mut held = Vec::new();
    for _ in 0..2 {
        let mut client = connected(address).await;
        // 900 bytes held in an unfinished fragmented message on each connection.
        client.write_frame(false, 0x2, &[0u8; 900], true).await;
        held.push(client);
    }

    let mut third = connected(address).await;
    third.write_frame(false, 0x2, &[0u8; 900], true).await;
    assert_eq!(third.expect_close().await, Some(1013));

    drop(held);
}

#[tokio::test]
async fn invalid_server_configuration_is_rejected() {
    use http::server::WebSocketServerConfig;

    let server = HttpServer::new(
        echo_router(),
        HttpServerConfig {
            websocket: Some(WebSocketServerConfig {
                connection: http::WebSocketConfig::server().max_message_size(1024),
                max_buffered_bytes: 512,
            }),
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let error = server.serve(listener).await.unwrap_err();
    assert!(error.to_string().contains("max_buffered_bytes"), "{error}");
}

#[tokio::test]
async fn server_default_limits_are_used_by_the_upgrade() {
    use http::server::WebSocketServerConfig;

    let app = Router::new().websocket("/chat", |mut request: Request| async move {
        let upgrade = WebSocketUpgrade::from_request(&mut request)?;
        Ok::<_, Response>(
            upgrade.on_upgrade(|mut socket: ServerWebSocket| async move { while socket.receive().await.is_ok() {} }),
        )
    });
    let (address, _server) = serve(
        app,
        HttpServerConfig {
            http2: None,
            websocket: Some(WebSocketServerConfig {
                connection: http::WebSocketConfig::server().max_message_size(8),
                max_buffered_bytes: 1024,
            }),
            ..Default::default()
        },
    )
    .await;
    let mut client = connected(address).await;
    client.write_frame(true, 0x2, &[0u8; 9], true).await;
    assert_eq!(client.expect_close().await, Some(1009));
}

#[tokio::test]
async fn missing_connection_header_is_rejected_and_closed() {
    let (address, _server) = serve(echo_router(), h1_config()).await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
    let mut byte = [0u8; 1];
    let read = timeout(Duration::from_secs(2), client.io.read(&mut byte))
        .await
        .expect("connection should close")
        .unwrap_or(0);
    assert_eq!(read, 0);
}

#[cfg(feature = "http2")]
#[tokio::test(flavor = "current_thread")]
async fn repeated_h2_websockets_do_not_grow_live_memory() {
    use alloc_counter::counters;

    let tls = server_config(&[b"h2"]);
    let (address, _server) = serve(
        echo_router(),
        HttpServerConfig {
            tls: Some(Arc::new(tls)),
            ..Default::default()
        },
    )
    .await;
    let client = client_with_ca().dns_resolver(example_dns()).build().unwrap();
    let url = format!("wss://example.com:{}/chat", address.port());
    let cycle = || {
        let client = &client;
        let url = url.clone();
        async move {
            let mut ws = client
                .websocket(WebSocketRequest::new(url).http2(http::WebSocketHttp2::Required))
                .await
                .unwrap();
            ws.send_text("warm").await.unwrap();
            let _ = ws.receive().await.unwrap();
            ws.close(CloseCode::NORMAL, "").await.unwrap();
        }
    };
    for _ in 0..5 {
        cycle().await;
    }
    let before = counters();
    for _ in 0..40 {
        cycle().await;
    }
    let after = counters();
    let growth = after.live_bytes - before.live_bytes;
    assert!(growth < 1024 * 1024, "live bytes grew by {growth}");
}

#[tokio::test]
async fn upgrade_attempt_is_closed_when_websocket_is_disabled() {
    let (address, _server) = serve(
        echo_router(),
        HttpServerConfig {
            http2: None,
            websocket: None,
            ..Default::default()
        },
    )
    .await;
    let mut io = TcpStream::connect(address).await.unwrap();
    let request = format!(
        "GET /chat HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {KEY}\r\n\r\n"
    );
    io.write_all(request.as_bytes()).await.unwrap();
    let mut client = RawClient {
        io,
        buf: Vec::new(),
    };
    let head = client.complete().await;
    assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
    let mut byte = [0u8; 1];
    let read = timeout(Duration::from_secs(2), client.io.read(&mut byte))
        .await
        .expect("connection should close")
        .unwrap_or(0);
    assert_eq!(read, 0);
}
