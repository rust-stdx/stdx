//! An independent HTTP/3 test server.
//!
//! The server runs on the in-tree `quic` transport and uses the public
//! `http::http3` codecs. It deliberately supports raw writes and malformed
//! frames so the client's robustness tests can exercise adversarial servers.

use std::{
    fmt,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use futures_util::future::BoxFuture;
use http::{
    Request, Response, Uri,
    http3::{
        frame::{self, FrameType},
        qpack::{QpackDecoder, QpackEncoder},
        settings::Settings,
    },
};
use quic::{
    Endpoint, EndpointConfig, RecvStream, SendStream, ServerConfig, SystemRandom, TransportConfig,
    protocol::token::TokenKey, rustls::ServerConfigImpl,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
    task::JoinHandle,
};

const MAX_FRAME: u64 = 1024 * 1024;

pub type H3Handler = Arc<dyn Fn(Request, H3RequestStream) -> BoxFuture<'static, ()> + Send + Sync + 'static>;

/// An error from one HTTP/3 request stream.
#[derive(Debug)]
pub struct H3StreamError(String);

impl fmt::Display for H3StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for H3StreamError {}

pub struct H3RequestStream {
    send: SendStream,
    recv: RecvStream,
    qpack: Option<Arc<std::sync::Mutex<ServerQpack>>>,
    qpack_tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
    protocol: Option<String>,
}

/// A tiny server-side QPACK encoder used by the dynamic-table tests.
pub struct ServerQpack {
    insert_count: u64,
}

impl ServerQpack {
    /// Encodes `:status` plus an `x-dyn: v1` field. The first response inserts
    /// the dynamic entry; later responses reference it by dynamic index.
    fn encode_response(&mut self) -> (Option<Bytes>, Vec<u8>) {
        let reference = self.insert_count > 0;
        let mut instruction = None;
        if !reference {
            let name = b"x-dyn";
            let value = b"v1";
            // Set the dynamic table capacity to 220, then insert x-dyn: v1.
            let mut insert = vec![0x3f, 0xbd, 0x01, 0x40 | name.len() as u8];
            insert.extend_from_slice(name);
            insert.push(value.len() as u8);
            insert.extend_from_slice(value);
            instruction = Some(Bytes::from(insert));
            self.insert_count = 1;
        }
        if reference {
            // RIC=1, Base=1, :status 200 (static index 25), x-dyn (relative
            // index 0 -> absolute index 0).
            (instruction, vec![0x02, 0x00, 0xD9, 0x80])
        } else {
            // The first response only advertises the insertion; it does not
            // reference the entry, so a reordered encoder stream cannot block
            // the field section.
            (instruction, vec![0x00, 0x00, 0xD9])
        }
    }
}

impl H3RequestStream {
    fn new(send: SendStream, recv: RecvStream) -> Self {
        H3RequestStream {
            send,
            recv,
            qpack: None,
            qpack_tx: None,
            protocol: None,
        }
    }

    fn with_qpack(
        mut self,
        qpack: Option<Arc<std::sync::Mutex<ServerQpack>>>,
        qpack_tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
    ) -> Self {
        self.qpack = qpack;
        self.qpack_tx = qpack_tx;
        self
    }

    /// Returns `true` when the request is an RFC 8441/9220 extended
    /// `CONNECT` with `:protocol: websocket`.
    pub fn is_extended_websocket(&self) -> bool {
        self.protocol.as_deref() == Some("websocket")
    }

    /// Splits the request stream into an AsyncRead/AsyncWrite object carrying
    /// the WebSocket frame stream inside HTTP/3 DATA frames.
    pub fn into_ws_io(self) -> Box<dyn super::websocket::ServerIo> {
        let H3RequestStream {
            mut send,
            mut recv,
            ..
        } = self;
        let (client_io, server_io) = tokio::io::duplex(8 * 1024);
        let (mut read_half, mut write_half) = tokio::io::split(server_io);
        tokio::spawn(async move {
            loop {
                let Ok(Some((frame_type, length))) = frame::read_frame_header(&mut recv, MAX_FRAME as usize).await
                else {
                    break;
                };
                let Ok(payload) = frame::read_payload(&mut recv, length, MAX_FRAME as usize).await else {
                    break;
                };
                if frame_type == FrameType::Data && !payload.is_empty() && write_half.write_all(&payload).await.is_err()
                {
                    break;
                }
            }
            let _ = write_half.shutdown().await;
        });
        tokio::spawn(async move {
            let mut buf = [0u8; 8 * 1024];
            loop {
                match read_half.read(&mut buf).await {
                    Ok(0) => {
                        let _ = send.finish();
                        break;
                    }
                    Ok(n) => {
                        let mut out = BytesMut::new();
                        frame::encode_frame(FrameType::Data, &buf[..n], &mut out);
                        if send.write_all(&out).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Box::new(client_io)
    }

    /// Sends an arbitrary byte sequence on the request stream.
    pub async fn send_raw(&mut self, bytes: &[u8]) -> Result<(), H3StreamError> {
        self.send
            .write_all(bytes)
            .await
            .map_err(|error| H3StreamError(error.to_string()))
    }

    /// Sends a response whose field section uses the QPACK dynamic table.
    pub async fn send_response_dynamic(&mut self) -> Result<(), H3StreamError> {
        let Some(qpack) = self.qpack.as_ref() else {
            return Err(H3StreamError("dynamic QPACK is not enabled".into()));
        };
        let (instruction, block) = {
            let mut encoder = qpack.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            encoder.encode_response()
        };
        if let Some(instruction) = instruction {
            let tx = self
                .qpack_tx
                .as_ref()
                .ok_or_else(|| H3StreamError("missing QPACK encoder writer".into()))?;
            tx.send(instruction)
                .await
                .map_err(|_| H3StreamError("QPACK encoder writer stopped".into()))?;
            // Give the client's encoder-stream task a chance to apply the
            // insertion before the field section references it.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut out = BytesMut::new();
        frame::encode_frame(FrameType::Headers, &block, &mut out);
        self.send
            .write_all(&out)
            .await
            .map_err(|error| H3StreamError(error.to_string()))
    }

    async fn read_request(&mut self) -> Result<Request, H3StreamError> {
        let mut block = BytesMut::new();
        loop {
            let Some((frame_type, length)) = frame::read_frame_header(&mut self.recv, MAX_FRAME as usize)
                .await
                .map_err(|error| H3StreamError(error.to_string()))?
            else {
                return Err(H3StreamError("request stream closed before HEADERS".into()));
            };
            let payload = frame::read_payload(&mut self.recv, length, MAX_FRAME as usize)
                .await
                .map_err(|error| H3StreamError(error.to_string()))?;
            if frame_type == FrameType::Headers {
                let frame =
                    frame::parse_frame(frame_type, payload).map_err(|error| H3StreamError(error.to_string()))?;
                let frame::Frame::Headers(fragment) = frame else {
                    return Err(H3StreamError("unexpected HEADERS frame".into()));
                };
                block.extend_from_slice(&fragment);
                break;
            }
        }

        let mut decoder = QpackDecoder::new(64 * 1024, 128);
        let head = decoder
            .decode_request(&block)
            .map_err(|error| H3StreamError(error.to_string()))?;
        self.protocol = head.protocol.clone();
        let uri = head.path.parse::<Uri>().unwrap_or_else(|_| Uri::from_static("/"));
        let mut request = Request::builder()
            .method(head.method)
            .uri(uri)
            .body(())
            .map_err(|error| H3StreamError(error.to_string()))?;
        *request.headers_mut() = head.headers;
        Ok(request)
    }

    /// Receives the next DATA chunk, or `None` at the end of the request.
    pub async fn recv_data(&mut self) -> Result<Option<Bytes>, H3StreamError> {
        loop {
            let Some((frame_type, length)) = frame::read_frame_header(&mut self.recv, MAX_FRAME as usize)
                .await
                .map_err(|error| H3StreamError(error.to_string()))?
            else {
                return Ok(None);
            };
            let payload = frame::read_payload(&mut self.recv, length, MAX_FRAME as usize)
                .await
                .map_err(|error| H3StreamError(error.to_string()))?;
            match frame_type {
                FrameType::Data => return Ok(Some(payload)),
                _ => continue,
            }
        }
    }

    /// Sends the response status and headers.
    pub async fn send_response(&mut self, response: Response) -> Result<(), H3StreamError> {
        let (parts, _) = response.into_parts();
        let mut fields: Vec<(Vec<u8>, Vec<u8>)> =
            vec![(b":status".to_vec(), parts.status.as_u16().to_string().into_bytes())];
        for (name, value) in &parts.headers {
            fields.push((name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()));
        }
        let refs: Vec<(&[u8], &[u8])> = fields
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice()))
            .collect();
        let block = QpackEncoder::new().encode(&refs);
        let mut out = BytesMut::new();
        frame::encode_frame(FrameType::Headers, &block, &mut out);
        self.send
            .write_all(&out)
            .await
            .map_err(|error| H3StreamError(error.to_string()))
    }

    /// Sends one DATA frame.
    pub async fn send_data(&mut self, data: Bytes) -> Result<(), H3StreamError> {
        let mut out = BytesMut::new();
        frame::encode_frame(FrameType::Data, &data, &mut out);
        self.send
            .write_all(&out)
            .await
            .map_err(|error| H3StreamError(error.to_string()))
    }

    /// Sends a trailer field section (no pseudo-headers).
    pub async fn send_trailers(&mut self, trailers: &http::HeaderMap) -> Result<(), H3StreamError> {
        let fields: Vec<(&[u8], &[u8])> = trailers
            .iter()
            .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
            .collect();
        let block = QpackEncoder::new().encode(&fields);
        let mut out = BytesMut::new();
        frame::encode_frame(FrameType::Headers, &block, &mut out);
        self.send
            .write_all(&out)
            .await
            .map_err(|error| H3StreamError(error.to_string()))
    }

    /// Finishes the response stream.
    pub fn reset(&mut self, code: u64) -> Result<(), H3StreamError> {
        self.send.reset(code).map_err(|error| H3StreamError(error.to_string()))
    }

    pub async fn finish(&mut self) -> Result<(), H3StreamError> {
        self.send.finish().map_err(|error| H3StreamError(error.to_string()))
    }
}

pub struct H3Server {
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl H3Server {
    pub fn url(&self, path: &str) -> String {
        format!("https://127.0.0.1:{}{path}", self.addr.port())
    }
}

impl Drop for H3Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn h3_server(handler: H3Handler) -> H3Server {
    h3_server_with(handler, false, false).await
}

/// Starts an HTTP/3 test server whose responses use the QPACK dynamic table.
pub async fn h3_server_dynamic(handler: H3Handler) -> H3Server {
    h3_server_full(handler, false, false, true, false, false).await
}

/// Starts an HTTP/3 test server that also opens an unknown unidirectional
/// stream (type 0x21).
pub async fn h3_server_unknown_uni(handler: H3Handler) -> H3Server {
    h3_server_full(handler, false, false, false, true, false).await
}

/// Starts an HTTP/3 test server that opens a second QPACK encoder stream.
pub async fn h3_server_duplicate_qpack(handler: H3Handler) -> H3Server {
    h3_server_full(handler, false, false, false, false, true).await
}

/// Starts an HTTP/3 test server.
pub async fn h3_server_with(handler: H3Handler, duplicate_control: bool, goaway: bool) -> H3Server {
    h3_server_full(handler, duplicate_control, goaway, false, false, false).await
}

async fn h3_server_full(
    handler: H3Handler,
    duplicate_control: bool,
    goaway: bool,
    dynamic: bool,
    unknown_uni: bool,
    duplicate_qpack: bool,
) -> H3Server {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = socket.local_addr().unwrap();
    let std_socket = socket.into_std().unwrap();
    std_socket.set_nonblocking(true).unwrap();

    let mut tls = super::server_config(&[b"h3"]);
    tls.max_early_data_size = 0;
    let crypto = Arc::new(ServerConfigImpl::new(Arc::new(tls)).unwrap());
    let mut rng = SystemRandom::new();
    let token = Arc::new(TokenKey::new(&mut rng).unwrap());
    let mut server_config = ServerConfig::new(crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    transport.max_concurrent_bidi_streams(quic::VarInt::from_u32(100));
    transport.max_concurrent_uni_streams(quic::VarInt::from_u32(8));
    server_config.transport_config(Arc::new(transport));

    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let endpoint = Endpoint::new(
        EndpointConfig::new(reset),
        Some(server_config),
        std_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let task = tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let Ok(connecting) = incoming.accept() else {
                continue;
            };
            let Ok(connection) = connecting.await else {
                continue;
            };
            let handler = handler.clone();
            tokio::spawn(async move {
                serve_connection(
                    connection,
                    handler,
                    duplicate_control,
                    goaway,
                    dynamic,
                    unknown_uni,
                    duplicate_qpack,
                )
                .await;
            });
        }
    });

    H3Server {
        addr,
        task,
    }
}

async fn serve_connection(
    connection: quic::Connection,
    handler: H3Handler,
    duplicate_control: bool,
    goaway: bool,
    dynamic: bool,
    unknown_uni: bool,
    duplicate_qpack: bool,
) {
    let mut control = match open_typed_uni(&connection, 0x00).await {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut qpack_tx = None;
    let mut _qpack_decoder = None;
    if !duplicate_control {
        match open_typed_uni(&connection, 0x02).await {
            Ok(mut encoder) => {
                let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(16);
                tokio::spawn(async move {
                    while let Some(instruction) = rx.recv().await {
                        if encoder.write_all(&instruction).await.is_err() {
                            break;
                        }
                    }
                });
                qpack_tx = Some(tx);
            }
            Err(_) => return,
        }
        match open_typed_uni(&connection, 0x03).await {
            Ok(stream) => _qpack_decoder = Some(stream),
            Err(_) => return,
        }
    }

    if duplicate_qpack && let Ok(mut second) = open_typed_uni(&connection, 0x02).await {
        let _ = second.write_all(&[0x20]).await;
        let _ = second.finish();
    }
    let qpack = dynamic.then(|| {
        Arc::new(std::sync::Mutex::new(ServerQpack {
            insert_count: 0,
        }))
    });

    let mut payload = BytesMut::new();
    let mut settings_pairs = Settings::local_pairs();
    // Advertise RFC 9220 extended CONNECT so a client may use it.
    settings_pairs.push((0x08, 1));
    for (id, value) in settings_pairs {
        frame::encode_varint(id, &mut payload);
        frame::encode_varint(value, &mut payload);
    }
    let mut settings = BytesMut::new();
    frame::encode_frame(FrameType::Settings, &payload, &mut settings);
    if control.write_all(&settings).await.is_err() {
        return;
    }

    if unknown_uni && let Ok(mut noise) = open_typed_uni(&connection, 0x21).await {
        let _ = noise.write_all(b"extension-noise").await;
        let _ = noise.finish();
    }

    if duplicate_control && let Ok(mut second) = open_typed_uni(&connection, 0x00).await {
        let _ = second.write_all(&settings).await;
        let _ = second.finish();
    }

    if goaway {
        let mut body = BytesMut::new();
        frame::encode_varint(0, &mut body);
        let mut goaway_frame = BytesMut::new();
        frame::encode_frame(FrameType::GoAway, &body, &mut goaway_frame);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = control.write_all(&goaway_frame).await;
    }

    let uni = connection.clone();
    tokio::spawn(async move {
        while let Ok(mut recv) = uni.accept_uni().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(Some(n)) = recv.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                }
            });
        }
    });

    while let Ok((send, recv)) = connection.accept_bi().await {
        let handler = handler.clone();
        let qpack = qpack.clone();
        let qpack_tx = qpack_tx.clone();
        tokio::spawn(async move {
            let mut stream = H3RequestStream::new(send, recv).with_qpack(qpack, qpack_tx);
            if let Ok(request) = stream.read_request().await {
                handler(request, stream).await;
            }
        });
    }
    let _ = control.finish();
}

async fn open_typed_uni(connection: &quic::Connection, stream_type: u64) -> Result<SendStream, ()> {
    let mut send = connection.open_uni().await.map_err(|_| ())?;
    let mut out = BytesMut::new();
    frame::encode_varint(stream_type, &mut out);
    send.write_all(&out).await.map_err(|_| ())?;
    Ok(send)
}

/// An independent server-side WebSocket echo handler over HTTP/3.
pub fn ws_echo_handler() -> H3Handler {
    Arc::new(|request, mut stream| {
        Box::pin(async move {
            if !stream.is_extended_websocket() {
                let response = http::Response::builder()
                    .status(http::StatusCode::BAD_REQUEST)
                    .body(())
                    .unwrap();
                let _ = stream.send_response(response).await;
                return;
            }
            let response = http::Response::builder().status(http::StatusCode::OK).body(()).unwrap();
            if stream.send_response(response).await.is_err() {
                return;
            }
            let io = stream.into_ws_io();
            let mut conn = super::websocket::WsServerConn::new(
                io,
                request.headers().clone(),
                request.uri().path().to_owned(),
                false,
                None,
            );
            let _ = conn.echo().await;
        })
    })
}

pub fn echo_handler() -> H3Handler {
    Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let mut out = Vec::new();
            while let Ok(Some(chunk)) = stream.recv_data().await {
                out.extend_from_slice(&chunk);
            }
            let response = http::Response::builder().status(http::StatusCode::OK).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(Bytes::from(out)).await;
            let _ = stream.finish().await;
        })
    })
}
