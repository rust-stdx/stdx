#![allow(dead_code)]

//! Shared test servers and helpers.
//!
//! The HTTP/1.1, HTTP/2, and HTTP/3 servers are built on the public http
//! codecs. Raw-byte tests (`capture_server`, `raw_once_server`) and the
//! independent WebSocket frame codec remain separate so symmetric client/server
//! bugs are less likely to cancel out.

#[cfg(not(target_arch = "wasm32"))]
pub mod h2;
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
pub mod http3;
pub mod websocket;

use std::{
    collections::HashMap,
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures_util::future::BoxFuture;
use http::{
    Client, DnsError, DnsResolver, HttpsRecord, Method, Request, Response, StatusCode, header,
    http1::{BodyLength, ChunkedDecoder, ChunkedOutput, HeadEndScanner, Limits, parse_request_head_bytes},
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
};
use tokio_rustls::TlsAcceptor;

pub type Handler = Arc<dyn Fn(Request) -> BoxFuture<'static, Result<Response, Infallible>> + Send + Sync>;

/// Builds a client request, panicking on an invalid test URL.
pub fn request(method: Method, url: impl AsRef<str>) -> Request {
    Request::new(method, url.as_ref()).expect("test request URL is valid")
}

pub struct TestServer {
    pub addr: SocketAddr,
    pub connections: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl TestServer {
    pub fn http_url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.addr.port())
    }

    pub fn https_url(&self, host: &str, path: &str) -> String {
        format!("https://{host}:{}{path}", self.addr.port())
    }

    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    pub fn open_connections(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn http_server(handler: Handler) -> TestServer {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let open = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    let open_counter = open.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            open_counter.fetch_add(1, Ordering::SeqCst);
            let handler = handler.clone();
            let open = open_counter.clone();
            tokio::spawn(async move {
                serve_http1(stream, handler).await;
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    TestServer {
        addr,
        connections,
        open,
        task,
    }
}

pub async fn https_server(handler: Handler, alpn: &[&[u8]]) -> TestServer {
    https_server_with(handler, alpn, None).await
}

pub async fn https_server_with(handler: Handler, alpn: &[&[u8]], max_concurrent_streams: Option<u32>) -> TestServer {
    let config = server_config(alpn);
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let open = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    let open_counter = open.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            open_counter.fetch_add(1, Ordering::SeqCst);
            let acceptor = acceptor.clone();
            let handler = handler.clone();
            let open = open_counter.clone();
            tokio::spawn(async move {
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
                    h2::serve(tls, handler, None, max_concurrent_streams).await;
                } else {
                    serve_http1(tls, handler).await;
                }
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    TestServer {
        addr,
        connections,
        open,
        task,
    }
}

async fn serve_http1<S>(mut io: S, handler: Handler)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut buf = BytesMut::with_capacity(8192);
    loop {
        let Some((request, keep_alive)) = read_http1_request(&mut io, &mut buf).await else {
            break;
        };
        let method = request.method().clone();
        let response = match handler(request).await {
            Ok(response) => response,
            Err(_) => Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Bytes::new())
                .unwrap(),
        };
        let keep_alive = write_http1_response(&mut io, &method, response, keep_alive).await;
        if !keep_alive {
            break;
        }
    }
}

pub(crate) async fn read_http1_request<S>(io: &mut S, buf: &mut BytesMut) -> Option<(Request, bool)>
where
    S: AsyncRead + Unpin,
{
    let limits = Limits::default();
    let mut scanner = HeadEndScanner::new();
    loop {
        match scanner.scan(buf, limits.max_header_bytes, limits.require_crlf) {
            Ok(Some(end)) => {
                let head = buf.split_to(end).freeze();
                let head = match parse_request_head_bytes(head, &limits) {
                    Ok((head, _)) => head,
                    Err(_) => return None,
                };
                let body = match head.body {
                    BodyLength::None => Bytes::new(),
                    BodyLength::Fixed(length) => {
                        while (buf.len() as u64) < length {
                            if fill(io, buf).await == 0 {
                                return None;
                            }
                        }
                        buf.split_to(length as usize).freeze()
                    }
                    BodyLength::Chunked => {
                        let mut decoder = ChunkedDecoder::new();
                        let mut body = BytesMut::new();
                        loop {
                            match decoder.decode(buf, &Limits::default().chunked()) {
                                Ok(Some(ChunkedOutput::Data(chunk))) => {
                                    if body.len() + chunk.len() > 16 * 1024 * 1024 {
                                        return None;
                                    }
                                    body.extend_from_slice(&chunk);
                                }
                                Ok(Some(ChunkedOutput::End(_))) => break,
                                Ok(None) => {
                                    if fill(io, buf).await == 0 {
                                        return None;
                                    }
                                }
                                Err(_) => return None,
                            }
                        }
                        body.freeze()
                    }
                    BodyLength::CloseDelimited => return None,
                };
                let mut request = Request::builder()
                    .method(head.method)
                    .uri(head.target)
                    .body(body)
                    .ok()?;
                *request.headers_mut() = head.headers;
                return Some((request, head.keep_alive));
            }
            Ok(None) => {
                if buf.len() > 64 * 1024 || fill(io, buf).await == 0 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

async fn fill<S>(io: &mut S, buf: &mut BytesMut) -> usize
where
    S: AsyncRead + Unpin,
{
    let mut chunk = [0u8; 8192];
    match io.read(&mut chunk).await {
        Ok(0) | Err(_) => 0,
        Ok(n) => {
            buf.extend_from_slice(&chunk[..n]);
            n
        }
    }
}

pub(crate) async fn write_http1_response<S>(io: &mut S, method: &Method, response: Response, keep_alive: bool) -> bool
where
    S: AsyncWrite + Unpin,
{
    let status = response.status();
    let body_allowed = *method != Method::HEAD
        && !status.is_informational()
        && status != StatusCode::NO_CONTENT
        && status != StatusCode::NOT_MODIFIED;
    let body = if body_allowed {
        response.body().as_bytes().unwrap_or_default()
    } else {
        &[]
    };
    let connection_close = response.headers().get(header::CONNECTION).is_some_and(|value| {
        value
            .to_str()
            .ok()
            .is_some_and(|value| value.split(',').any(|token| token.trim().eq_ignore_ascii_case("close")))
    });
    let has_framing = response.headers().contains_key(header::CONTENT_LENGTH)
        || response.headers().contains_key(header::TRANSFER_ENCODING);

    let mut out = BytesMut::with_capacity(128 + body.len());
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(status.as_u16().to_string().as_bytes());
    out.extend_from_slice(b" ");
    out.extend_from_slice(status.canonical_reason().unwrap_or("").as_bytes());
    out.extend_from_slice(b"\r\n");
    for (name, value) in response.headers() {
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !has_framing {
        if body_allowed {
            out.extend_from_slice(b"content-length: ");
            out.extend_from_slice(body.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
        } else if *method == Method::HEAD {
            out.extend_from_slice(b"content-length: 0\r\n");
        }
    }
    if !keep_alive && !connection_close {
        out.extend_from_slice(b"connection: close\r\n");
    }
    out.extend_from_slice(b"\r\n");
    if body_allowed {
        out.extend_from_slice(body);
    }
    let _ = io.write_all(&out).await;
    let _ = io.flush().await;
    keep_alive && !connection_close
}

pub fn server_config(alpn: &[&[u8]]) -> rustls::ServerConfig {
    let certs = vec![
        CertificateDer::from(include_bytes!("../assets/mldsa65-leaf-cert.der").to_vec()),
        CertificateDer::from(include_bytes!("../assets/mldsa65-ca-cert.der").to_vec()),
    ];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        include_bytes!("../assets/mldsa65-leaf-key.der").to_vec(),
    ));
    let provider = Arc::new(crypto_rustls::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    config
}

pub fn ca_certificate() -> CertificateDer<'static> {
    CertificateDer::from(include_bytes!("../assets/mldsa65-ca-cert.der").to_vec())
}

pub fn client_with_ca() -> http::ClientBuilder {
    Client::new().add_root_certificate(ca_certificate())
}

#[derive(Clone, Default)]
pub struct StaticDns {
    entries: Arc<HashMap<String, Vec<IpAddr>>>,
    https: Arc<HashMap<String, Vec<HttpsRecord>>>,
    delay: Option<Duration>,
}

impl StaticDns {
    pub fn new() -> Self {
        StaticDns::default()
    }

    pub fn with(mut self, host: impl Into<String>, addresses: Vec<IpAddr>) -> Self {
        Arc::make_mut(&mut self.entries).insert(host.into(), addresses);
        self
    }

    pub fn with_https(mut self, host: impl Into<String>, records: Vec<HttpsRecord>) -> Self {
        Arc::make_mut(&mut self.https).insert(host.into(), records);
        self
    }

    pub fn localhost() -> Self {
        StaticDns::new().with("localhost", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
    }

    pub fn delayed(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }
}

impl DnsResolver for StaticDns {
    fn lookup_ip<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<IpAddr>, DnsError>> {
        let addresses = self.entries.get(host).cloned();
        let delay = self.delay;
        Box::pin(async move {
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            match addresses {
                Some(addresses) if !addresses.is_empty() => Ok(addresses),
                _ => Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("no address for {host}"),
                )) as DnsError),
            }
        })
    }

    fn lookup_https<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<HttpsRecord>, DnsError>> {
        let records = self.https.get(host).cloned().unwrap_or_default();
        let delay = self.delay;
        Box::pin(async move {
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            Ok(records)
        })
    }
}

pub fn ok(body: impl Into<Bytes>) -> Response {
    Response::new(body.into())
}

pub fn status(code: StatusCode) -> Response {
    Response::builder().status(code).body(Bytes::new()).unwrap()
}

pub fn redirect(location: &str, code: StatusCode) -> Response {
    Response::builder()
        .status(code)
        .header(header::LOCATION, location)
        .body(Bytes::new())
        .unwrap()
}

pub fn handler_status(code: StatusCode) -> Handler {
    Arc::new(move |_request| Box::pin(async move { Ok(status(code)) }))
}

pub fn handler_ok(body: &'static [u8]) -> Handler {
    Arc::new(move |_request| Box::pin(async move { Ok(ok(body)) }))
}

pub fn sleep_handler(delay: Duration) -> Handler {
    Arc::new(move |_request| {
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Ok(ok("delayed"))
        })
    })
}

pub fn wait_handler(started: Arc<Notify>, release: Arc<Notify>) -> Handler {
    Arc::new(move |_request| {
        let started = started.clone();
        let release = release.clone();
        Box::pin(async move {
            started.notify_one();
            release.notified().await;
            Ok(ok("done"))
        })
    })
}

pub fn wait_first_handler(started: Arc<Notify>, release: Arc<Notify>) -> Handler {
    let count = Arc::new(AtomicUsize::new(0));
    Arc::new(move |_request| {
        let started = started.clone();
        let release = release.clone();
        let count = count.clone();
        Box::pin(async move {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                started.notify_one();
                release.notified().await;
            }
            Ok(ok("done"))
        })
    })
}

pub fn close_handler() -> Handler {
    Arc::new(|_request| {
        Box::pin(async move {
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONNECTION, "close")
                .body(Bytes::from_static(b"closed"))
                .unwrap())
        })
    })
}

pub fn header_echo_handler(name: &'static str) -> Handler {
    Arc::new(move |request| {
        Box::pin(async move {
            let value = request
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header("x-echo", value)
                .body(Bytes::new())
                .unwrap())
        })
    })
}

pub fn redirect_once_handler(location: impl Into<String>, code: StatusCode) -> Handler {
    let location = Arc::new(location.into());
    let count = Arc::new(AtomicUsize::new(0));
    Arc::new(move |request| {
        let location = location.clone();
        let count = count.clone();
        Box::pin(async move {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(redirect(&location, code))
            } else {
                let (parts, body) = request.into_parts();
                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header("x-method", parts.method.as_str())
                    .header("x-path", parts.uri.path())
                    .header(
                        "x-content-type",
                        parts
                            .headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default(),
                    )
                    .body(body.into_bytes().unwrap_or_default())
                    .unwrap())
            }
        })
    })
}

pub fn redirect_loop_handler(location: impl Into<String>, code: StatusCode) -> Handler {
    let location = Arc::new(location.into());
    Arc::new(move |_request| {
        let location = location.clone();
        Box::pin(async move { Ok(redirect(&location, code)) })
    })
}

pub fn echo_handler() -> Handler {
    Arc::new(|request| {
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let response = Response::builder()
                .status(StatusCode::OK)
                .header("x-method", parts.method.as_str())
                .header("x-path", parts.uri.path())
                .header("x-query", parts.uri.query().unwrap_or_default())
                .body(body.into_bytes().unwrap_or_default())
                .unwrap();
            Ok(response)
        })
    })
}

/// A raw HTTP/1.1 server that captures the bytes of one request and replies
/// with a fixed response. Useful for asserting exact request framing.
pub struct CaptureServer {
    pub addr: SocketAddr,
    captured: Arc<std::sync::Mutex<Vec<u8>>>,
    task: JoinHandle<()>,
}

impl Drop for CaptureServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl CaptureServer {
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.addr.port())
    }

    pub fn captured(&self) -> Vec<u8> {
        self.captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

pub async fn capture_server(response: &'static [u8]) -> CaptureServer {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured_task = captured.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let captured = captured_task.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match tokio::time::timeout(Duration::from_millis(100), stream.read(&mut chunk)).await {
                        Ok(Ok(0)) | Err(_) => break,
                        Ok(Ok(n)) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.len() > 64 * 1024 {
                                break;
                            }
                        }
                        Ok(Err(_)) => break,
                    }
                }
                *captured.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = buf;
                let _ = stream.write_all(response).await;
                let _ = stream.flush().await;
            });
        }
    });
    CaptureServer {
        addr,
        captured,
        task,
    }
}

pub struct RawServer {
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for RawServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RawServer {
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.addr.port())
    }
}

/// A raw HTTP/1.1 server that sends a chunked response with the given delays
/// between chunks.
pub async fn raw_chunked_server(chunks: Vec<(&'static [u8], Duration)>) -> RawServer {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let chunks = chunks.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer).await;
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .await
                    .unwrap();
                for (chunk, delay) in chunks {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    stream
                        .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                        .await
                        .unwrap();
                    stream.write_all(chunk).await.unwrap();
                    stream.write_all(b"\r\n").await.unwrap();
                }
                stream.write_all(b"0\r\n\r\n").await.unwrap();
                stream.flush().await.unwrap();
            });
        }
    });
    RawServer {
        addr,
        task,
    }
}

/// A TCP server that accepts connections and then does nothing, to exercise
/// TLS handshake timeouts.
pub async fn stall_server() -> RawServer {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                // Hold the connection until the client gives up, then observe
                // EOF so the task exits instead of keeping the test runtime
                // alive.
                let mut stream = stream;
                let mut buf = [0u8; 1024];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
        }
    });
    RawServer {
        addr,
        task,
    }
}

/// A raw HTTP/1.1 server that writes `response` and closes every connection.
pub async fn raw_once_server(response: &'static [u8]) -> RawServer {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer).await;
                stream.write_all(response).await.unwrap();
                stream.flush().await.unwrap();
            });
        }
    });
    RawServer {
        addr,
        task,
    }
}

/// A raw HTTP/2 over TLS server that captures the decoded request head and
/// replies with a fixed `200 OK` body.
///
/// It exists so framing tests can observe what the client put on the wire
/// without a reference server rejecting the deliberately invalid message.
pub struct H2CaptureServer {
    pub addr: SocketAddr,
    head: Arc<std::sync::Mutex<Option<http::http2::RequestHead>>>,
    task: JoinHandle<()>,
}

impl Drop for H2CaptureServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl H2CaptureServer {
    pub fn https_url(&self, host: &str, path: &str) -> String {
        format!("https://{host}:{}{path}", self.addr.port())
    }

    pub fn head(&self) -> Option<http::http2::RequestHead> {
        self.head
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

pub async fn h2_capture_server(body: &'static [u8]) -> H2CaptureServer {
    use http::http2::{Frame, FrameDecoder, frame};

    let config = server_config(&[b"h2"]);
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let head = Arc::new(std::sync::Mutex::new(None));
    let head_task = head.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            let head = head_task.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut preface = [0u8; 24];
                if tls.read_exact(&mut preface).await.is_err() {
                    return;
                }
                let _ = tls.write_all(&frame::encode_settings(&[])).await;
                let mut decoder = FrameDecoder::new(16 * 1024);
                let mut buffer = [0u8; 8192];
                let mut header_block = Vec::new();
                let mut stream_id = 0u32;
                let mut responded = false;
                while let Ok(read) = tls.read(&mut buffer).await {
                    if read == 0 {
                        break;
                    }
                    decoder.push(&buffer[..read]);
                    loop {
                        let Ok(Some(message)) = decoder.next_frame() else {
                            break;
                        };
                        match message {
                            Frame::Settings {
                                ack: false, ..
                            } => {
                                let _ = tls.write_all(&frame::encode_settings_ack()).await;
                            }
                            Frame::Ping {
                                ack: false,
                                data,
                            } => {
                                let _ = tls.write_all(&frame::encode_ping(true, data)).await;
                            }
                            Frame::Headers {
                                stream_id: id,
                                end_stream,
                                end_headers,
                                fragment,
                            } => {
                                stream_id = id;
                                header_block.extend_from_slice(&fragment);
                                if end_headers {
                                    decode_head(&header_block, &head);
                                    header_block.clear();
                                }
                                if end_stream && !responded {
                                    responded = true;
                                    respond_h2(&mut tls, stream_id, body).await;
                                }
                            }
                            Frame::Continuation {
                                end_headers,
                                fragment,
                                ..
                            } => {
                                header_block.extend_from_slice(&fragment);
                                if end_headers {
                                    decode_head(&header_block, &head);
                                    header_block.clear();
                                }
                            }
                            Frame::Data {
                                end_stream, ..
                            } => {
                                if end_stream && !responded {
                                    responded = true;
                                    respond_h2(&mut tls, stream_id, body).await;
                                }
                            }
                            Frame::GoAway {
                                ..
                            } => break,
                            _ => {}
                        }
                    }
                }
            });
        }
    });
    H2CaptureServer {
        addr,
        head,
        task,
    }
}

fn decode_head(block: &[u8], slot: &std::sync::Mutex<Option<http::http2::RequestHead>>) {
    let mut decoder = http::http2::HpackDecoder::default();
    if let Ok(head) = decoder.decode_request(block) {
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(head);
    }
}

async fn respond_h2(tls: &mut tokio_rustls::server::TlsStream<TcpStream>, stream_id: u32, body: &'static [u8]) {
    use http::http2::{HpackEncoder, frame};

    let mut encoder = HpackEncoder::new();
    let length = body.len().to_string();
    let block = encoder.encode(&[(b":status", b"200"), (b"content-length", length.as_bytes())]);
    for frame in frame::encode_header_block(stream_id, false, &block, 16 * 1024) {
        let _ = tls.write_all(&frame).await;
    }
    let _ = tls.write_all(&frame::encode_data(stream_id, true, body)).await;
    let _ = tls.flush().await;
}
