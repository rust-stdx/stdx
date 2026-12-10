//! An independent HTTP/3 test server.
//!
//! This intentionally implements the server-side QUIC crypto adapter locally
//! instead of enabling quinn's `rustls-ring` feature, so the test build keeps
//! the same no-C/no-ring property as the library. The HTTP/3 layer uses the
//! public `http::http3` codecs.

use std::{
    fmt,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use ::crypto::{
    Aead, Hasher,
    aes::{Aes128Gcm, Aes256Gcm},
    sha2::Sha256,
};
use bytes::{Bytes, BytesMut};
use futures_util::future::BoxFuture;
use http::{
    Request, Response, StatusCode, Uri,
    http3::{
        frame::{self, FrameType},
        qpack::{QpackDecoder, QpackEncoder},
        settings::Settings,
    },
};
use quinn::{
    Connection as QuinnConnection, ConnectionId, Endpoint, EndpointConfig, RecvStream, SendStream, ServerConfig, Side,
    TransportConfig,
    crypto::{
        self, AeadKey, CryptoError, ExportKeyingMaterialError, HandshakeTokenKey, HeaderKey, HmacKey, KeyPair, Keys,
        ServerConfig as CryptoServerConfig, Session, UnsupportedVersion,
    },
};
use quinn_proto::{TransportError, TransportErrorCode, transport_parameters::TransportParameters};
use rustls::quic::{Connection, HeaderProtectionKey, KeyChange, PacketKey, Secrets, Suite, Version};
use tokio::{net::UdpSocket, task::JoinHandle};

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
///
/// When `duplicate_control` is set, the server opens a second control stream
/// after the first SETTINGS frame. When `goaway` is set, it sends a GOAWAY
/// frame on the control stream shortly after SETTINGS.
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

    let runtime = quinn::default_runtime().unwrap();
    let server_config = server_config();
    let endpoint = Endpoint::new(
        EndpointConfig::new(Arc::new(TestResetKey::new())),
        Some(server_config),
        std_socket,
        runtime,
    )
    .unwrap();

    let task = tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let Ok(connection) = incoming.await else {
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
    connection: QuinnConnection,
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
    // The client advertises room for three server-initiated unidirectional
    // streams. When the test wants a duplicate control stream, reserve that
    // slot instead of opening the (unused) QPACK streams.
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
    for (id, value) in Settings::local_pairs() {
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
        // Announce that the server will not accept new streams.
        let mut body = BytesMut::new();
        frame::encode_varint(0, &mut body);
        let mut goaway_frame = BytesMut::new();
        frame::encode_frame(FrameType::GoAway, &body, &mut goaway_frame);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = control.write_all(&goaway_frame).await;
    }

    // Drain peer unidirectional streams. The client's SETTINGS are small and
    // this server does not need them for the tests.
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

async fn open_typed_uni(connection: &QuinnConnection, stream_type: u64) -> Result<SendStream, ()> {
    let mut send = connection.open_uni().await.map_err(|_| ())?;
    let mut out = BytesMut::new();
    frame::encode_varint(stream_type, &mut out);
    send.write_all(&out).await.map_err(|_| ())?;
    Ok(send)
}

pub fn echo_handler() -> H3Handler {
    Arc::new(|_request, mut stream| {
        Box::pin(async move {
            let mut out = Vec::new();
            while let Ok(Some(chunk)) = stream.recv_data().await {
                out.extend_from_slice(&chunk);
            }
            let response = http::Response::builder().status(StatusCode::OK).body(()).unwrap();
            let _ = stream.send_response(response).await;
            let _ = stream.send_data(Bytes::from(out)).await;
            let _ = stream.finish().await;
        })
    })
}

#[derive(Clone)]
struct TestServerConfig {
    inner: Arc<rustls::ServerConfig>,
}

impl TestServerConfig {
    fn new() -> Self {
        let mut config = super::server_config(&[b"h3"]);
        config.max_early_data_size = 0;
        TestServerConfig {
            inner: Arc::new(config),
        }
    }
}

impl CryptoServerConfig for TestServerConfig {
    fn initial_keys(&self, version: u32, dst_cid: &ConnectionId) -> Result<Keys, UnsupportedVersion> {
        let version = interpret_version(version)?;
        let suite = self.inner.quic_initial_suite().map_err(|_| UnsupportedVersion)?;
        Ok(initial_keys(version, *dst_cid, Side::Server, &suite))
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
        let version = interpret_version(version).unwrap();
        let (nonce, key) = match version {
            Version::V1 => (RETRY_NONCE_V1, RETRY_KEY_V1),
            Version::V1Draft => (RETRY_NONCE_DRAFT, RETRY_KEY_DRAFT),
            _ => unreachable!(),
        };
        let mut pseudo = Vec::with_capacity(packet.len() + orig_dst_cid.len() + 1);
        pseudo.push(orig_dst_cid.len() as u8);
        pseudo.extend_from_slice(orig_dst_cid);
        pseudo.extend_from_slice(packet);
        let cipher = Aes128Gcm::new(&key);
        let tag = cipher.encrypt_in_place(&mut [], &nonce, &pseudo).unwrap();
        let mut out = [0u8; 16];
        out.copy_from_slice(tag.as_ref());
        out
    }

    fn start_session(self: Arc<Self>, version: u32, params: &TransportParameters) -> Box<dyn Session> {
        let version = interpret_version(version).unwrap();
        let mut bytes = Vec::new();
        params.write(&mut bytes);
        let suite = self
            .inner
            .quic_initial_suite()
            .expect("QUIC-capable test server configuration");
        Box::new(TestSession {
            version,
            got_handshake_data: false,
            next_secrets: None,
            inner: Connection::Server(rustls::quic::ServerConnection::new(self.inner.clone(), version, bytes).unwrap()),
            suite,
        })
    }
}

struct TestSession {
    version: Version,
    got_handshake_data: bool,
    next_secrets: Option<Secrets>,
    inner: Connection,
    suite: Suite,
}

impl Session for TestSession {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        initial_keys(self.version, *dst_cid, side, &self.suite)
    }

    fn handshake_data(&self) -> Option<Box<dyn std::any::Any>> {
        if !self.got_handshake_data {
            return None;
        }
        Some(Box::new(TestHandshakeData {
            protocol: self.inner.alpn_protocol().map(|protocol| protocol.into()),
        }))
    }

    fn peer_identity(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn crypto::PacketKey>)> {
        None
    }

    fn early_data_accepted(&self) -> Option<bool> {
        None
    }

    fn is_handshaking(&self) -> bool {
        self.inner.is_handshaking()
    }

    #[allow(deprecated)] // quinn's Session API does not expose the packet number space
    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        self.inner.read_hs(buf).map_err(|error| TransportError {
            code: TransportErrorCode::PROTOCOL_VIOLATION,
            frame: None,
            reason: error.to_string(),
        })?;
        if !self.got_handshake_data && (self.inner.alpn_protocol().is_some() || !self.is_handshaking()) {
            self.got_handshake_data = true;
            return Ok(true);
        }
        Ok(false)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        match self.inner.quic_transport_parameters() {
            None => Ok(None),
            Some(buf) => TransportParameters::read(Side::Server, &mut std::io::Cursor::new(buf))
                .map(Some)
                .map_err(Into::into),
        }
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        let keys = match self.inner.write_hs(buf)? {
            KeyChange::Handshake {
                keys,
            } => keys,
            KeyChange::OneRtt {
                keys,
                next,
            } => {
                self.next_secrets = Some(next);
                keys
            }
        };
        Some(Keys {
            header: KeyPair {
                local: Box::new(HeaderKeyBox(keys.local.header)),
                remote: Box::new(HeaderKeyBox(keys.remote.header)),
            },
            packet: KeyPair {
                local: Box::new(PacketKeyBox(keys.local.packet)),
                remote: Box::new(PacketKeyBox(keys.remote.packet)),
            },
        })
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn crypto::PacketKey>>> {
        let secrets = self.next_secrets.as_mut()?;
        let keys = secrets.next_packet_keys();
        Some(KeyPair {
            local: Box::new(PacketKeyBox(keys.local)),
            remote: Box::new(PacketKeyBox(keys.remote)),
        })
    }

    fn is_valid_retry(&self, _orig_dst_cid: &ConnectionId, _header: &[u8], _payload: &[u8]) -> bool {
        false
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.inner
            .export_keying_material(output, label, Some(context))
            .map(|_| ())
            .map_err(|_| ExportKeyingMaterialError)
    }
}

struct TestHandshakeData {
    protocol: Option<Vec<u8>>,
}

impl std::fmt::Debug for TestHandshakeData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestHandshakeData")
            .field("protocol", &self.protocol)
            .finish()
    }
}

struct HeaderKeyBox(Box<dyn HeaderProtectionKey>);
impl HeaderKey for HeaderKeyBox {
    fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = Ord::min(pn_offset + 3, rest.len());
        self.0
            .decrypt_in_place(&sample[..self.0.sample_len()], &mut first[0], &mut rest[pn_offset - 1..pn_end])
            .unwrap();
    }
    fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = Ord::min(pn_offset + 3, rest.len());
        self.0
            .encrypt_in_place(&sample[..self.0.sample_len()], &mut first[0], &mut rest[pn_offset - 1..pn_end])
            .unwrap();
    }
    fn sample_size(&self) -> usize {
        self.0.sample_len()
    }
}

struct PacketKeyBox(Box<dyn PacketKey>);
impl crypto::PacketKey for PacketKeyBox {
    fn encrypt(&self, packet: u64, buf: &mut [u8], header_len: usize) {
        let (header, payload_tag) = buf.split_at_mut(header_len);
        let (payload, tag_storage) = payload_tag.split_at_mut(payload_tag.len() - self.0.tag_len());
        let tag = self.0.encrypt_in_place(packet, &*header, payload).unwrap();
        tag_storage.copy_from_slice(tag.as_ref());
    }
    fn decrypt(&self, packet: u64, header: &[u8], payload: &mut bytes::BytesMut) -> Result<(), CryptoError> {
        let plain = self
            .0
            .decrypt_in_place(packet, header, payload.as_mut())
            .map_err(|_| CryptoError)?;
        let len = plain.len();
        payload.truncate(len);
        Ok(())
    }
    fn tag_len(&self) -> usize {
        self.0.tag_len()
    }
    fn confidentiality_limit(&self) -> u64 {
        self.0.confidentiality_limit()
    }
    fn integrity_limit(&self) -> u64 {
        self.0.integrity_limit()
    }
}

struct TestResetKey {
    key: [u8; 32],
}
impl TestResetKey {
    fn new() -> Self {
        let mut key = [0u8; 32];
        random_bytes(&mut key);
        TestResetKey {
            key,
        }
    }
}
impl HmacKey for TestResetKey {
    fn sign(&self, data: &[u8], out: &mut [u8]) {
        let tag = ::crypto::hmac::Hmac::<Sha256>::mac(&self.key, data);
        out[..tag.as_ref().len()].copy_from_slice(tag.as_ref());
    }
    fn signature_len(&self) -> usize {
        32
    }
    fn verify(&self, data: &[u8], signature: &[u8]) -> Result<(), CryptoError> {
        let tag = ::crypto::hmac::Hmac::<Sha256>::mac(&self.key, data);
        if constant_time_eq::constant_time_eq(tag.as_ref(), signature) {
            Ok(())
        } else {
            Err(CryptoError)
        }
    }
}

struct TestTokenKey;
impl HandshakeTokenKey for TestTokenKey {
    fn aead_from_hkdf(&self, random_bytes: &[u8]) -> Box<dyn AeadKey> {
        let hash = Sha256::hash(random_bytes);
        let mut key = [0u8; 32];
        key.copy_from_slice(hash.as_ref());
        Box::new(TestAead {
            key,
        })
    }
}

struct TestAead {
    key: [u8; 32],
}
impl AeadKey for TestAead {
    fn seal(&self, data: &mut Vec<u8>, additional_data: &[u8]) -> Result<(), CryptoError> {
        let cipher = Aes256Gcm::new(&self.key);
        let tag = cipher
            .encrypt_in_place(data, &[0u8; 12], additional_data)
            .map_err(|_| CryptoError)?;
        data.extend_from_slice(tag.as_ref());
        Ok(())
    }
    fn open<'a>(&self, data: &'a mut [u8], additional_data: &[u8]) -> Result<&'a mut [u8], CryptoError> {
        if data.len() < 16 {
            return Err(CryptoError);
        }
        let (ciphertext, tag) = data.split_at_mut(data.len() - 16);
        let cipher = Aes256Gcm::new(&self.key);
        cipher
            .decrypt_in_place(ciphertext, &[0u8; 12], additional_data, tag)
            .map_err(|_| CryptoError)?;
        Ok(ciphertext)
    }
}

fn server_config() -> ServerConfig {
    let crypto = Arc::new(TestServerConfig::new());
    let mut config = ServerConfig::new(crypto, Arc::new(TestTokenKey));
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    config.transport_config(Arc::new(transport));
    config
}

fn initial_keys(version: Version, dst_cid: ConnectionId, side: Side, suite: &Suite) -> Keys {
    let side = match side {
        Side::Client => rustls::Side::Client,
        Side::Server => rustls::Side::Server,
    };
    let keys = suite.keys(&dst_cid, side, version);
    Keys {
        header: KeyPair {
            local: Box::new(HeaderKeyBox(keys.local.header)),
            remote: Box::new(HeaderKeyBox(keys.remote.header)),
        },
        packet: KeyPair {
            local: Box::new(PacketKeyBox(keys.local.packet)),
            remote: Box::new(PacketKeyBox(keys.remote.packet)),
        },
    }
}

fn interpret_version(version: u32) -> Result<Version, UnsupportedVersion> {
    match version {
        0xff00_001d..=0xff00_0020 => Ok(Version::V1Draft),
        0x0000_0001 | 0xff00_0021..=0xff00_0022 => Ok(Version::V1),
        _ => Err(UnsupportedVersion),
    }
}

const RETRY_KEY_DRAFT: [u8; 16] = [
    0xcc, 0xce, 0x18, 0x7e, 0xd0, 0x9a, 0x09, 0xd0, 0x57, 0x28, 0x15, 0x5a, 0x6c, 0xb9, 0x6b, 0xe1,
];
const RETRY_NONCE_DRAFT: [u8; 12] = [0xe5, 0x49, 0x30, 0xf9, 0x7f, 0x21, 0x36, 0xf0, 0x53, 0x0a, 0x8c, 0x1c];
const RETRY_KEY_V1: [u8; 16] = [
    0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e,
];
const RETRY_NONCE_V1: [u8; 12] = [0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb];

fn random_bytes(out: &mut [u8]) {
    // `random` is a dependency of the library; this is test code only.
    use random::Rng;
    random::thread_rng().fill_bytes(out);
}
