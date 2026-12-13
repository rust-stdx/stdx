//! A small independent WebSocket test server.
//!
//! This deliberately does not reuse the client's frame codec, so a bug in the
//! client cannot be hidden by the same bug on the server side.

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::Alphabet;
use bytes::{Bytes, BytesMut};
use crypto::{Hasher, sha1::Sha1};
use futures_util::future::BoxFuture;
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;

use super::h2;

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// How the server computes `Sec-WebSocket-Accept`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AcceptMode {
    #[default]
    Correct,
    Wrong,
    Prefix,
    Missing,
    Multiple,
}

/// How the server selects a subprotocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubprotocolMode {
    /// Echo the first requested subprotocol, or none if none was requested.
    #[default]
    Echo,
    /// Never send a subprotocol.
    None,
    /// Always send a subprotocol that the client did not request.
    Wrong,
    /// Send more than one subprotocol.
    Multiple,
}

/// Server-side handshake behavior.
#[derive(Clone)]
pub struct WsConfig {
    pub status: Option<StatusCode>,
    pub body: Bytes,
    pub accept: AcceptMode,
    pub include_upgrade: bool,
    pub include_connection: bool,
    pub extension: Option<String>,
    pub subprotocol: SubprotocolMode,
    pub immediate_frames: Option<Bytes>,
    pub enable_connect_protocol: bool,
    pub handshake_delay: Option<Duration>,
    /// The `SETTINGS_INITIAL_WINDOW_SIZE` advertised to the client.
    pub initial_window: u32,
}

impl Default for WsConfig {
    fn default() -> Self {
        WsConfig {
            status: None,
            body: Bytes::new(),
            accept: AcceptMode::Correct,
            include_upgrade: true,
            include_connection: true,
            extension: None,
            subprotocol: SubprotocolMode::Echo,
            immediate_frames: None,
            enable_connect_protocol: true,
            handshake_delay: None,
            initial_window: 65_535,
        }
    }
}

pub type WsHandler = Arc<dyn Fn(WsServerConn) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct WsServer {
    pub addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl WsServer {
    pub fn ws_url(&self, path: &str) -> String {
        format!("ws://127.0.0.1:{}{path}", self.addr.port())
    }

    pub fn wss_url(&self, host: &str, path: &str) -> String {
        format!("wss://{host}:{}{path}", self.addr.port())
    }

    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    pub fn open_connections(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

impl Drop for WsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn ws_server(handler: WsHandler) -> WsServer {
    ws_server_with(WsConfig::default(), handler).await
}

pub async fn ws_server_with(config: WsConfig, handler: WsHandler) -> WsServer {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let open = Arc::new(AtomicUsize::new(0));
    let task = tokio::spawn(accept_loop(listener, None, config, handler, connections.clone(), open.clone()));
    WsServer {
        addr,
        connections,
        open,
        task,
    }
}

pub async fn wss_server(config: WsConfig, handler: WsHandler, alpn: &[&[u8]]) -> WsServer {
    let tls = super::server_config(alpn);
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let open = Arc::new(AtomicUsize::new(0));
    let task = tokio::spawn(accept_loop(
        listener,
        Some(acceptor),
        config,
        handler,
        connections.clone(),
        open.clone(),
    ));
    WsServer {
        addr,
        connections,
        open,
        task,
    }
}

async fn accept_loop(
    listener: TcpListener,
    acceptor: Option<TlsAcceptor>,
    config: WsConfig,
    handler: WsHandler,
    connections: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            break;
        };
        connections.fetch_add(1, Ordering::SeqCst);
        open.fetch_add(1, Ordering::SeqCst);

        let config = config.clone();
        let handler = handler.clone();
        let open = open.clone();
        let acceptor = acceptor.clone();

        tokio::spawn(async move {
            match acceptor {
                Some(acceptor) => {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        open.fetch_sub(1, Ordering::SeqCst);
                        return;
                    };
                    let h2 = tls
                        .get_ref()
                        .1
                        .alpn_protocol()
                        .is_some_and(|protocol| protocol == b"h2");
                    if h2 {
                        serve_h2(tls, config, handler).await;
                    } else {
                        serve_h1(tls, config, handler).await;
                    }
                }
                None => serve_h1(stream, config, handler).await,
            }
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

async fn serve_h1<S>(mut io: S, config: WsConfig, handler: WsHandler)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut buf = BytesMut::new();
    let Some((request, _)) = super::read_http1_request(&mut io, &mut buf).await else {
        return;
    };
    let path = request.uri().path().to_string();
    let headers = request.headers().clone();
    let subprotocol = selected_subprotocol(&config, &headers);
    let immediate = config.immediate_frames.clone();
    if let Some(delay) = config.handshake_delay {
        tokio::time::sleep(delay).await;
    }
    let response = h1_response(&request, &config);
    let status = response.status();
    let _ = super::write_http1_response(&mut io, &Method::GET, response, true).await;
    if status != StatusCode::SWITCHING_PROTOCOLS {
        return;
    }
    let mut conn = WsServerConn::new(Box::new(io), headers, path, false, subprotocol);
    if let Some(frames) = immediate {
        let _ = conn.write_raw(&frames).await;
    }
    handler(conn).await;
}

async fn serve_h2<S>(io: S, config: WsConfig, handler: WsHandler)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let connect: h2::ConnectHandler = {
        let config = config.clone();
        let handler = handler.clone();
        Arc::new(move |request: Request| {
            let path = request.uri().path().to_string();
            let headers = request.headers().clone();
            let subprotocol = selected_subprotocol(&config, &headers);
            let enabled = config.enable_connect_protocol;
            let response = if enabled {
                h2_response(&request, &config)
            } else {
                Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(Bytes::new())
                    .unwrap()
            };
            let immediate = config.immediate_frames.clone();
            let handler = handler.clone();
            let callback: h2::ConnectCallback = Box::new(move |io| {
                Box::pin(async move {
                    if !enabled {
                        return;
                    }
                    let mut conn = WsServerConn::new(Box::new(io), headers, path, true, subprotocol);
                    if let Some(frames) = immediate {
                        let _ = conn.write_raw(&frames).await;
                    }
                    handler(conn).await;
                })
            });
            (response, callback)
        })
    };
    let dummy: super::Handler = Arc::new(|_request| {
        Box::pin(async {
            Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Bytes::new())
                .unwrap())
        })
    });
    h2::serve_with_connect_protocol(
        io,
        dummy,
        Some(connect),
        None,
        config.enable_connect_protocol,
        config.initial_window,
    )
    .await;
}

fn h1_response(request: &Request, config: &WsConfig) -> Response {
    if let Some(status) = config.status {
        return Response::builder().status(status).body(config.body.clone()).unwrap();
    }

    let key = request
        .headers()
        .get("sec-websocket-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    let mut response = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    if config.include_upgrade {
        response = response.header(header::UPGRADE, "websocket");
    }
    if config.include_connection {
        response = response.header(header::CONNECTION, "Upgrade");
    }

    match config.accept {
        AcceptMode::Correct => {
            response = response.header("sec-websocket-accept", compute_accept(key));
        }
        AcceptMode::Wrong => {
            response = response.header("sec-websocket-accept", "not-the-right-value");
        }
        AcceptMode::Prefix => {
            let accept = compute_accept(key);
            response = response.header("sec-websocket-accept", &accept[..10]);
        }
        AcceptMode::Missing => {}
        AcceptMode::Multiple => {
            response = response
                .header("sec-websocket-accept", compute_accept(key))
                .header("sec-websocket-accept", compute_accept(key));
        }
    }

    if let Some(extension) = &config.extension {
        response = response.header("sec-websocket-extensions", extension);
    }

    let headers = request.headers();
    match config.subprotocol {
        SubprotocolMode::Echo => {
            if let Some(subprotocol) = selected_subprotocol(config, headers) {
                response = response.header("sec-websocket-protocol", subprotocol);
            }
        }
        SubprotocolMode::None => {}
        SubprotocolMode::Wrong => {
            response = response.header("sec-websocket-protocol", "wrong");
        }
        SubprotocolMode::Multiple => {
            response = response.header("sec-websocket-protocol", "chat, other");
        }
    }

    response.body(Bytes::new()).unwrap()
}

fn h2_response(request: &Request, config: &WsConfig) -> Response {
    if let Some(status) = config.status {
        return Response::builder().status(status).body(config.body.clone()).unwrap();
    }

    let mut response = Response::builder().status(StatusCode::OK);

    if let Some(extension) = &config.extension {
        response = response.header("sec-websocket-extensions", extension);
    }

    let headers = request.headers();
    match config.subprotocol {
        SubprotocolMode::Echo => {
            if let Some(subprotocol) = selected_subprotocol(config, headers) {
                response = response.header("sec-websocket-protocol", subprotocol);
            }
        }
        SubprotocolMode::None => {}
        SubprotocolMode::Wrong => {
            response = response.header("sec-websocket-protocol", "wrong");
        }
        SubprotocolMode::Multiple => {
            response = response.header("sec-websocket-protocol", "chat, other");
        }
    }

    response.body(Bytes::new()).unwrap()
}

fn selected_subprotocol(config: &WsConfig, headers: &HeaderMap) -> Option<String> {
    if config.subprotocol != SubprotocolMode::Echo {
        return None;
    }
    headers
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').map(str::trim).find(|token| !token.is_empty()))
        .map(str::to_owned)
}

fn compute_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID);
    base64::encode(hasher.sum().as_ref(), Alphabet::Standard)
}

/// A server-side frame.
#[derive(Clone, Debug)]
pub struct ServerFrame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Bytes,
    pub mask: Option<[u8; 4]>,
}

impl ServerFrame {
    pub fn is_text(&self) -> bool {
        self.opcode == 0x1
    }

    pub fn is_binary(&self) -> bool {
        self.opcode == 0x2
    }

    pub fn is_close(&self) -> bool {
        self.opcode == 0x8
    }

    pub fn is_ping(&self) -> bool {
        self.opcode == 0x9
    }

    pub fn is_pong(&self) -> bool {
        self.opcode == 0xA
    }
}

/// A server-side WebSocket connection.
pub trait ServerIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> ServerIo for T {}

pub struct WsServerConn {
    io: Box<dyn ServerIo>,
    headers: HeaderMap,
    path: String,
    is_h2: bool,
    subprotocol: Option<String>,
}

impl WsServerConn {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        io: Box<dyn ServerIo>,
        headers: HeaderMap,
        path: String,
        is_h2: bool,
        subprotocol: Option<String>,
    ) -> Self {
        WsServerConn {
            io,
            headers,
            path,
            is_h2,
            subprotocol,
        }
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn is_h2(&self) -> bool {
        self.is_h2
    }

    pub fn subprotocol(&self) -> Option<&str> {
        self.subprotocol.as_deref()
    }

    pub async fn read_frame(&mut self) -> std::io::Result<ServerFrame> {
        let mut header = [0u8; 2];
        self.io.read_exact(&mut header).await?;

        let fin = header[0] & 0x80 != 0;
        let opcode = header[0] & 0x0F;
        let masked = header[1] & 0x80 != 0;
        let len7 = (header[1] & 0x7F) as usize;

        let len = match len7 {
            126 => {
                let mut bytes = [0u8; 2];
                self.io.read_exact(&mut bytes).await?;
                u16::from_be_bytes(bytes) as usize
            }
            127 => {
                let mut bytes = [0u8; 8];
                self.io.read_exact(&mut bytes).await?;
                u64::from_be_bytes(bytes) as usize
            }
            len => len,
        };

        let mask = if masked {
            let mut mask = [0u8; 4];
            self.io.read_exact(&mut mask).await?;
            Some(mask)
        } else {
            None
        };

        let mut payload = vec![0u8; len];
        self.io.read_exact(&mut payload).await?;
        if let Some(mask) = mask {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index & 3];
            }
        }

        Ok(ServerFrame {
            fin,
            opcode,
            payload: Bytes::from(payload),
            mask,
        })
    }

    pub async fn read_message(&mut self) -> std::io::Result<(u8, Bytes)> {
        let mut opcode = 0u8;
        let mut out = Vec::new();
        loop {
            let frame = self.read_frame().await?;
            if frame.opcode == 0x8 {
                return Ok((0x8, frame.payload));
            }
            if frame.opcode == 0x9 {
                self.write_frame(true, 0xA, &frame.payload).await?;
                continue;
            }
            if frame.opcode == 0xA {
                continue;
            }
            if frame.opcode != 0x0 {
                opcode = frame.opcode;
            }
            out.extend_from_slice(&frame.payload);
            if frame.fin {
                return Ok((opcode, Bytes::from(out)));
            }
        }
    }

    pub async fn write_frame(&mut self, fin: bool, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
        let mut header = Vec::with_capacity(10);
        header.push(if fin { 0x80 } else { 0x00 } | opcode);
        if payload.len() <= 125 {
            header.push(payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            header.push(126);
            header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            header.push(127);
            header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }

        self.io.write_all(&header).await?;
        self.io.write_all(payload).await?;
        self.io.flush().await
    }

    pub async fn write_raw(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.io.write_all(bytes).await?;
        self.io.flush().await
    }

    pub async fn write_text(&mut self, text: &str) -> std::io::Result<()> {
        self.write_frame(true, 0x1, text.as_bytes()).await
    }

    pub async fn write_binary(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.write_frame(true, 0x2, data).await
    }

    pub async fn write_ping(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.write_frame(true, 0x9, data).await
    }

    pub async fn write_pong(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.write_frame(true, 0xA, data).await
    }

    pub async fn write_close(&mut self, code: u16, reason: &str) -> std::io::Result<()> {
        let mut payload = Vec::with_capacity(2 + reason.len());
        payload.extend_from_slice(&code.to_be_bytes());
        payload.extend_from_slice(reason.as_bytes());
        self.write_frame(true, 0x8, &payload).await
    }

    pub async fn echo(&mut self) -> std::io::Result<()> {
        loop {
            let (opcode, payload) = self.read_message().await?;
            match opcode {
                0x1 | 0x2 => self.write_frame(true, opcode, &payload).await?,
                0x8 => {
                    let _ = self.write_frame(true, 0x8, &payload).await;
                    return Ok(());
                }
                _ => {}
            }
        }
    }
}

/// A handler that echoes data messages and answers close frames.
pub fn echo_handler() -> WsHandler {
    Arc::new(|mut conn| {
        Box::pin(async move {
            let _ = conn.echo().await;
        })
    })
}

/// A handler that sends a fragmented text message and then echoes.
pub fn fragmented_handler() -> WsHandler {
    Arc::new(|mut conn| {
        Box::pin(async move {
            let _ = conn.write_frame(false, 0x1, b"hel").await;
            let _ = conn.write_ping(b"mid").await;
            let _ = conn.write_frame(false, 0x0, b"lo ").await;
            let _ = conn.write_frame(true, 0x0, b"world").await;
            let _ = conn.echo().await;
        })
    })
}

/// A handler that sends a close frame immediately.
pub fn close_handler(code: u16, reason: &'static str) -> WsHandler {
    Arc::new(move |mut conn| {
        Box::pin(async move {
            let _ = conn.write_close(code, reason).await;
            let _ = conn.read_frame().await;
        })
    })
}

/// A handler that sends raw bytes after the handshake and then waits.
pub fn raw_handler(bytes: &'static [u8]) -> WsHandler {
    Arc::new(move |mut conn| {
        Box::pin(async move {
            let _ = conn.write_raw(bytes).await;
            let _ = tokio::time::sleep(Duration::from_secs(5)).await;
        })
    })
}

/// A handler that echoes the Authorization and Origin headers.
pub fn header_echo_handler() -> WsHandler {
    Arc::new(|mut conn| {
        Box::pin(async move {
            let authorization = conn
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let origin = conn
                .headers()
                .get("origin")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let _ = conn.write_text(&format!("{authorization}|{origin}")).await;
            let _ = conn.read_frame().await;
        })
    })
}

/// A handler that reads one message and records the client's mask keys.
pub fn mask_capture_handler() -> (WsHandler, Arc<std::sync::Mutex<Vec<[u8; 4]>>>) {
    let masks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = masks.clone();
    let handler: WsHandler = Arc::new(move |mut conn| {
        let captured = captured.clone();
        Box::pin(async move {
            for _ in 0..2 {
                let frame = match conn.read_frame().await {
                    Ok(frame) => frame,
                    Err(_) => return,
                };
                if let Some(mask) = frame.mask {
                    captured.lock().unwrap().push(mask);
                }
            }
            let _ = conn.write_text("ok").await;
            let _ = conn.read_frame().await;
        })
    });
    (handler, masks)
}
