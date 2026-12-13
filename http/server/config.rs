//! Server configuration and the HTTP/TCP and HTTP/3/QUIC server types.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::IpAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Bytes, BytesMut};
use rustls::server::{Acceptor, ClientHello};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    sync::{Notify, Semaphore, watch},
    task::JoinSet,
    time::{Instant, timeout_at},
};
use tokio_rustls::LazyConfigAcceptor;

#[cfg(feature = "http3")]
use super::http3;
#[cfg(feature = "websocket")]
use super::websocket::{WebSocketServerConfig, WebSocketSupport};
use super::{
    error::Error,
    handler::{BoxFuture, BoxedHandler, IntoHandler},
    http1, http2,
    listener::{HttpListener, IntoHttpListener},
};
use crate::{
    http_types::{HeaderMap, HeaderValue},
    http2::PREFACE,
    request_context::{ConnectionContext, PeerAddr, RequestLimits, TlsInfo},
    server::listener::ConnectionMeta,
};

/// HTTP/1.1 server settings.
///
/// The limits shared with HTTP/2 live on [`HttpServerConfig`].
#[derive(Clone, Copy, Debug)]
pub struct Http1Config {
    /// Maximum request head size, including the request line.
    pub max_header_bytes: usize,
    /// Maximum request-line size.
    pub max_start_line: usize,
    /// Maximum single header-line size.
    pub max_header_line: usize,
    /// Body read timeout.
    pub body_read_timeout: Duration,
    /// Response write timeout.
    pub write_timeout: Duration,
    /// Maximum requests per connection. `0` disables the limit.
    pub max_requests_per_connection: usize,
}

impl Default for Http1Config {
    fn default() -> Self {
        Http1Config {
            max_header_bytes: 32 * 1024,
            max_start_line: 8 * 1024,
            max_header_line: 8 * 1024,
            body_read_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            max_requests_per_connection: 1000,
        }
    }
}

/// HTTP/2 server settings.
///
/// The limits shared with HTTP/1.1 live on [`HttpServerConfig`]. HTTP/2 is
/// negotiated with TLS ALPN when the server has TLS, and with prior knowledge
/// (h2c) on plaintext connections. `Upgrade: h2c` is never used.
#[derive(Clone, Copy, Debug)]
pub struct Http2Config {
    /// Maximum decoded header-list size.
    pub max_header_list_size: usize,
    /// Maximum encoded header block size, including CONTINUATION frames.
    pub max_header_block: usize,
    /// Maximum inbound frame size.
    pub max_frame_size: u32,
    /// Maximum concurrent streams advertised.
    pub max_concurrent_streams: u32,
    /// Maximum total streams per connection.
    pub max_streams_per_connection: u32,
    /// Maximum reset streams per connection.
    ///
    /// Counts RST_STREAM frames received from the peer and resets the server
    /// sends because a request timed out, the application cancelled it, or the
    /// response body could not be delivered. Exceeding it closes the
    /// connection.
    pub max_reset_streams: u32,
    /// Maximum empty DATA frames per connection.
    pub max_empty_data_frames: u32,
    /// Maximum CONTINUATION frames accepted for one header block.
    ///
    /// Empty CONTINUATION frames are cheap on the wire and add nothing to the
    /// header-block size, so the frame count is bounded separately from
    /// [`max_header_block`](Self::max_header_block).
    pub max_continuation_frames: u32,
    /// Maximum cheap frames accepted without a DATA/HEADERS progress frame.
    ///
    /// This bounds PING, SETTINGS (including ACK), WINDOW_UPDATE, PRIORITY,
    /// RST_STREAM, GOAWAY, unknown frames, empty DATA/HEADERS, and CONTINUATION
    /// floods. The counter is reset by a non-empty DATA or a complete HEADERS
    /// block.
    pub max_cheap_frames: u32,
    /// Maximum request-body bytes buffered across all streams on a connection.
    ///
    /// Per-stream buffering is already bounded by [`stream_window`](Self::stream_window).
    /// This caps the total when many streams are open and handlers are slow.
    pub max_buffered_request_bytes: usize,
    /// Maximum response-body bytes buffered for one stream.
    ///
    /// Once this much data is queued for a peer that is not reading, the
    /// handler is backpressured instead of the connection buffering without
    /// bound.
    pub max_buffered_response_bytes: usize,
    /// Maximum response-body bytes buffered across all streams on a connection.
    pub max_buffered_response_total_bytes: usize,
    /// Receive window per stream.
    pub stream_window: u32,
    /// Receive window per connection.
    pub connection_window: u32,
}

impl Default for Http2Config {
    fn default() -> Self {
        Http2Config {
            max_header_list_size: 64 * 1024,
            max_header_block: 64 * 1024,
            max_frame_size: 16 * 1024,
            max_concurrent_streams: 100,
            max_streams_per_connection: 1000,
            max_reset_streams: 1000,
            max_empty_data_frames: 100,
            max_continuation_frames: 64,
            max_cheap_frames: 10_000,
            max_buffered_request_bytes: 8 * 1024 * 1024,
            max_buffered_response_bytes: 256 * 1024,
            max_buffered_response_total_bytes: 8 * 1024 * 1024,
            stream_window: 1024 * 1024,
            connection_window: 16 * 1024 * 1024,
        }
    }
}

/// HTTP/3 server settings.
///
/// The limits shared with the connection and request settings live on
/// [`Http3ServerConfig`].
#[derive(Clone, Copy, Debug)]
pub struct Http3Config {
    /// Maximum decoded field-section size.
    pub max_field_section_size: usize,
    /// Maximum encoded HEADERS block size.
    pub max_header_block: usize,
    /// Maximum concurrent bidirectional streams.
    pub max_concurrent_bidi_streams: u32,
    /// Maximum concurrent unidirectional streams.
    pub max_concurrent_uni_streams: u32,
    /// Maximum total requests per connection. `0` disables the limit.
    pub max_requests_per_connection: u32,
    /// Maximum request handlers that may start in a burst. `0` disables
    /// handler dispatch rate limiting.
    pub request_dispatch_burst: u32,
    /// Sustained request handler dispatches per second. `0` disables handler
    /// dispatch rate limiting.
    pub request_dispatch_rate: u32,
}

impl Default for Http3Config {
    fn default() -> Self {
        Http3Config {
            max_field_section_size: 32 * 1024,
            max_header_block: 64 * 1024,
            max_concurrent_bidi_streams: 100,
            max_concurrent_uni_streams: 8,
            max_requests_per_connection: 1000,
            request_dispatch_burst: 1024,
            request_dispatch_rate: 1024,
        }
    }
}

/// Supplies the TLS configuration for one incoming connection.
///
/// The provider runs after the connection is accepted and inside
/// [`HttpServerConfig::handshake_timeout`], so it may await database or key
/// store work (for example an ACME `tls-alpn-01` challenge lookup).
///
/// Returning `None` uses [`HttpServerConfig::tls`].
pub trait TlsConfigProvider: Send + Sync + 'static {
    /// Chooses the TLS configuration for `hello` on `meta`.
    fn get_tls_config<'a>(
        &'a self,
        meta: &'a ConnectionMeta,
        hello: ClientHello<'a>,
    ) -> BoxFuture<'a, Option<Arc<rustls::ServerConfig>>>;
}

/// Configuration for [`HttpServer`].
///
/// The default enables HTTP/1.1 and HTTP/2, and no TLS. Plaintext connections
/// use HTTP/1.1 or prior-knowledge h2c, and TLS connections negotiate HTTP/2
/// and HTTP/1.1 with ALPN. Set `http2` to `None` for an HTTP/1.1-only server
/// and `http1` to `None` for an h2c-only server.
#[derive(Clone)]
pub struct HttpServerConfig {
    /// Maximum concurrent connections. `0` disables the limit.
    pub max_connections: usize,
    /// Maximum concurrent connections per IP address. `0` disables the limit.
    pub max_connections_per_ip: usize,
    /// TLS handshake timeout.
    pub handshake_timeout: Duration,
    /// Graceful shutdown timeout.
    pub shutdown_timeout: Duration,

    /// Maximum number of request header fields.
    pub max_header_fields: usize,
    /// Header read timeout.
    pub header_read_timeout: Duration,
    /// Idle timeout for keep-alive connections.
    pub idle_timeout: Duration,
    /// Total request timeout.
    pub request_timeout: Duration,
    /// Maximum request body size. `0` disables the limit.
    pub max_body_bytes: usize,
    /// Maximum response body size. `0` disables the limit.
    pub max_response_body_bytes: usize,

    /// HTTP/1.1 settings. `None` disables HTTP/1.1.
    pub http1: Option<Http1Config>,
    /// HTTP/2 settings. `None` disables HTTP/2.
    pub http2: Option<Http2Config>,

    /// TLS configuration.
    ///
    /// HTTP/2 requires the `h2` ALPN when TLS is set; HTTP/1.1 requires the
    /// `http/1.1` ALPN when it is the only enabled protocol.
    pub tls: Option<Arc<rustls::ServerConfig>>,
    /// Optional per-connection TLS configuration override.
    ///
    /// Requires `tls`, which is used when the provider returns `None`.
    pub tls_provider: Option<Arc<dyn TlsConfigProvider>>,
    /// `Alt-Svc` value added to TLS responses.
    ///
    /// This is an explicit header value. Applications that need to compute it
    /// per request can add it with middleware instead.
    pub alt_svc: Option<HeaderValue>,
    /// Headers added to every response, including protocol-generated errors.
    ///
    /// A header already present in the response is left unchanged.
    pub default_headers: HeaderMap,

    /// WebSocket upgrade settings.
    ///
    /// `Some` enables `Upgrade: websocket` on HTTP/1.1 and extended `CONNECT`
    /// (RFC 8441 / RFC 9220) automatically on HTTP/2 and HTTP/3. `None`
    /// disables WebSocket upgrades on every HTTP version and stops advertising
    /// `SETTINGS_ENABLE_CONNECT_PROTOCOL`.
    ///
    /// The default is `Some` with a 16 MiB message and frame limit per
    /// connection and a 64 MiB server-wide reassembly budget. Route handlers
    /// may lower the per-connection limits through
    /// [`WebSocketUpgrade`](crate::server::websocket::WebSocketUpgrade).
    #[cfg(feature = "websocket")]
    pub websocket: Option<WebSocketServerConfig>,
}

impl Default for HttpServerConfig {
    fn default() -> Self {
        HttpServerConfig {
            max_connections: 32_000,
            max_connections_per_ip: 0,
            handshake_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(30),
            max_header_fields: 128,
            header_read_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(60),
            request_timeout: Duration::from_secs(60),
            max_body_bytes: 256 * 1024 * 1024,
            max_response_body_bytes: 0,
            http1: Some(Http1Config::default()),
            http2: Some(Http2Config::default()),
            tls: None,
            tls_provider: None,
            alt_svc: None,
            default_headers: HeaderMap::new(),
            #[cfg(feature = "websocket")]
            websocket: Some(WebSocketServerConfig::default()),
        }
    }
}

impl HttpServerConfig {
    pub(crate) fn common(&self) -> HttpCommon {
        HttpCommon {
            max_header_fields: self.max_header_fields,
            header_read_timeout: self.header_read_timeout,
            idle_timeout: self.idle_timeout,
            request_timeout: self.request_timeout,
            max_body_bytes: self.max_body_bytes,
            max_response_body_bytes: self.max_response_body_bytes,
        }
    }

    pub(crate) fn server_limits(&self) -> ServerLimits {
        ServerLimits {
            max_connections: self.max_connections,
            max_connections_per_ip: self.max_connections_per_ip,
            handshake_timeout: self.handshake_timeout,
            shutdown_timeout: self.shutdown_timeout,
        }
    }

    #[cfg(feature = "websocket")]
    pub(crate) fn websocket_support(&self) -> Option<Arc<WebSocketSupport>> {
        self.websocket
            .as_ref()
            .map(|config| Arc::new(WebSocketSupport::new(*config)))
    }
}

/// Configuration for [`Http3Server`].
///
/// HTTP/3 always requires TLS 1.3 with the `h3` ALPN. TLS is user-provided and
/// 0-RTT must be disabled.
#[cfg(feature = "http3")]
#[derive(Clone)]
pub struct Http3ServerConfig {
    /// Maximum concurrent connections. `0` disables the limit.
    pub max_connections: usize,
    /// Maximum concurrent connections per IP address. `0` disables the limit.
    pub max_connections_per_ip: usize,
    /// QUIC handshake timeout.
    pub handshake_timeout: Duration,
    /// Graceful shutdown timeout.
    pub shutdown_timeout: Duration,

    /// Maximum number of request header fields.
    pub max_header_fields: usize,
    /// QUIC idle timeout.
    pub idle_timeout: Duration,
    /// Total request timeout.
    pub request_timeout: Duration,
    /// Maximum request body size. `0` disables the limit.
    pub max_body_bytes: usize,
    /// Maximum response body size. `0` disables the limit.
    pub max_response_body_bytes: usize,

    /// HTTP/3 settings.
    pub http3: Http3Config,

    /// WebSocket upgrade settings.
    ///
    /// `Some` advertises RFC 9220 extended `CONNECT` support and enables
    /// WebSocket upgrades on every request stream. `None` disables them.
    #[cfg(feature = "websocket")]
    pub websocket: Option<WebSocketServerConfig>,

    /// Send a QUIC Retry packet to unvalidated peer addresses.
    ///
    /// Off by default: Retry adds a round trip. The transport still performs
    /// NEW_TOKEN validation and anti-amplification limiting without it.
    pub quic_retry: bool,
    /// Allow clients to migrate a QUIC connection to a new address.
    ///
    /// On by default for NAT rebinding. Disable when per-IP or per-device
    /// budgets must not follow a migrated connection. This only applies when
    /// the server creates the endpoint; a caller-provided
    /// [`quic::Endpoint`] already owns its transport configuration.
    pub quic_migration: bool,

    /// TLS configuration.
    ///
    /// TLS 1.3 and the `h3` ALPN are required. 0-RTT must be disabled.
    pub tls: Option<Arc<rustls::ServerConfig>>,
    /// Headers added to every response, including protocol-generated errors.
    ///
    /// A header already present in the response is left unchanged.
    pub default_headers: HeaderMap,
}

#[cfg(feature = "http3")]
impl Default for Http3ServerConfig {
    fn default() -> Self {
        Http3ServerConfig {
            max_connections: 32_000,
            max_connections_per_ip: 0,
            handshake_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(30),
            max_header_fields: 100,
            #[cfg(feature = "websocket")]
            websocket: Some(WebSocketServerConfig::default()),
            idle_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(60),
            max_body_bytes: 256 * 1024 * 1024,
            max_response_body_bytes: 0,
            http3: Http3Config::default(),
            quic_retry: false,
            quic_migration: true,
            tls: None,
            default_headers: HeaderMap::new(),
        }
    }
}

#[cfg(feature = "http3")]
impl Http3ServerConfig {
    #[cfg(feature = "websocket")]
    pub(crate) fn websocket_support(&self) -> Option<Arc<WebSocketSupport>> {
        self.websocket
            .as_ref()
            .map(|config| Arc::new(WebSocketSupport::new(*config)))
    }

    pub(crate) fn common(&self) -> HttpCommon {
        HttpCommon {
            max_header_fields: self.max_header_fields,
            header_read_timeout: self.request_timeout,
            idle_timeout: self.idle_timeout,
            request_timeout: self.request_timeout,
            max_body_bytes: self.max_body_bytes,
            max_response_body_bytes: self.max_response_body_bytes,
        }
    }

    pub(crate) fn server_limits(&self) -> ServerLimits {
        ServerLimits {
            max_connections: self.max_connections,
            max_connections_per_ip: self.max_connections_per_ip,
            handshake_timeout: self.handshake_timeout,
            shutdown_timeout: self.shutdown_timeout,
        }
    }
}

/// Request and header settings shared by the enabled protocol drivers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HttpCommon {
    pub(crate) max_header_fields: usize,
    pub(crate) header_read_timeout: Duration,
    pub(crate) idle_timeout: Duration,
    pub(crate) request_timeout: Duration,
    pub(crate) max_body_bytes: usize,
    pub(crate) max_response_body_bytes: usize,
}

/// Connection management shared by the HTTP and HTTP/3 servers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ServerLimits {
    pub(crate) max_connections: usize,
    pub(crate) max_connections_per_ip: usize,
    pub(crate) handshake_timeout: Duration,
    pub(crate) shutdown_timeout: Duration,
}

/// An HTTP/1.1 and HTTP/2 server over TCP or Unix sockets.
pub struct HttpServer {
    handler: BoxedHandler,
    config: HttpServerConfig,
    shutdown: Option<BoxFuture<'static, ()>>,
}

impl HttpServer {
    /// Creates a server from a handler and configuration.
    pub fn new<H: IntoHandler>(handler: H, config: HttpServerConfig) -> Self {
        HttpServer {
            handler: handler.into_handler(),
            config,
            shutdown: None,
        }
    }

    /// Sets a future that triggers graceful shutdown.
    ///
    /// When the future resolves, the server stops accepting connections, asks
    /// active connections to drain, waits up to
    /// [`HttpServerConfig::shutdown_timeout`], and then aborts any remaining
    /// connections.
    ///
    /// When no shutdown future is set, the server runs until the [`serve`]
    /// future is dropped or the task is aborted.
    ///
    /// [`serve`]: HttpServer::serve
    pub fn shutdown<F>(mut self, future: F) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.shutdown = Some(Box::pin(future));
        self
    }

    fn validate(&self) -> Result<(), Error> {
        if self.config.http1.is_none() && self.config.http2.is_none() {
            return Err(Error::Listener("no HTTP protocol enabled".into()));
        }
        #[cfg(feature = "websocket")]
        if let Some(websocket) = &self.config.websocket {
            websocket.validate().map_err(Error::Listener)?;
        }
        if self.config.tls_provider.is_some() && self.config.tls.is_none() {
            return Err(Error::Listener("tls_provider requires tls".into()));
        }
        if self.config.http2.is_some()
            && let Some(tls) = &self.config.tls
            && !tls.alpn_protocols.iter().any(|value| value.as_slice() == b"h2")
        {
            return Err(Error::Listener("HTTP/2 is enabled but the TLS config has no h2 ALPN".into()));
        }
        if let Some(tls) = &self.config.tls
            && self.config.http1.is_some()
            && self.config.http2.is_none()
            && !tls.alpn_protocols.is_empty()
            && !tls.alpn_protocols.iter().any(|value| value.as_slice() == b"http/1.1")
        {
            return Err(Error::Listener(
                "HTTP/1.1 is enabled but the TLS config has no http/1.1 ALPN".into(),
            ));
        }
        if let Some(http2) = self.config.http2 {
            if !(16_384..=16_777_215).contains(&http2.max_frame_size) {
                return Err(Error::Listener(
                    "HTTP/2 max_frame_size must be between 16384 and 16777215".into(),
                ));
            }
            if http2.stream_window > 0x7FFF_FFFF {
                return Err(Error::Listener("HTTP/2 stream_window must not exceed 2147483647".into()));
            }
            if !(65_535..=0x7FFF_FFFF + 65_535).contains(&http2.connection_window) {
                return Err(Error::Listener(
                    "HTTP/2 connection_window must be between 65535 and 2147549182".into(),
                ));
            }
            if http2.max_header_list_size == 0 || http2.max_header_block == 0 {
                return Err(Error::Listener("HTTP/2 header limits must be non-zero".into()));
            }
        }
        Ok(())
    }

    /// Binds a listener and runs the server until shutdown.
    ///
    /// The future completes after active connections drain, or after
    /// [`HttpServerConfig::shutdown_timeout`] when the shutdown future
    /// resolves. Passing a pre-bound listener makes the bound address
    /// available through the listener's `local_addr`, which is how port `0`
    /// and `Alt-Svc` wiring are handled.
    ///
    /// # Errors
    ///
    /// Returns an error when no protocol is enabled, when ALPN does not match
    /// the enabled protocols, or when the listener cannot be bound.
    pub async fn serve<L: IntoHttpListener>(self, listener: L) -> Result<(), Error> {
        self.validate()?;
        let listener = listener.into_http_listener().await?;
        let state = ServerState::new(self.handler, self.config.server_limits());
        let inner = Arc::new(HttpServerInner {
            #[cfg(feature = "websocket")]
            websocket: self.config.websocket_support(),
            config: self.config,
        });
        run_http(listener, state, inner, self.shutdown).await
    }
}

/// An HTTP/3 server over QUIC.
#[cfg(feature = "http3")]
pub struct Http3Server {
    handler: BoxedHandler,
    config: Http3ServerConfig,
    shutdown: Option<BoxFuture<'static, ()>>,
}

#[cfg(feature = "http3")]
impl Http3Server {
    /// Creates an HTTP/3 server from a handler and configuration.
    pub fn new<H: IntoHandler>(handler: H, config: Http3ServerConfig) -> Self {
        Http3Server {
            handler: handler.into_handler(),
            config,
            shutdown: None,
        }
    }

    /// Sets a future that triggers graceful shutdown.
    ///
    /// When the future resolves, the server stops accepting connections, asks
    /// active connections to drain, waits up to
    /// [`Http3ServerConfig::shutdown_timeout`], and then aborts any remaining
    /// connections.
    ///
    /// When no shutdown future is set, the server runs until the [`serve`]
    /// future is dropped or the task is aborted.
    ///
    /// [`serve`]: Http3Server::serve
    pub fn shutdown<F>(mut self, future: F) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.shutdown = Some(Box::pin(future));
        self
    }

    /// Binds a QUIC listener and runs the server until shutdown.
    ///
    /// Pre-bind a [`std::net::UdpSocket`] or [`quic::Endpoint`] to learn the
    /// bound port, or pass a [`std::net::SocketAddr`] to bind it here.
    ///
    /// # Errors
    ///
    /// Returns an error when TLS is missing, the ALPN list has no `h3`, 0-RTT
    /// is enabled, or the listener cannot be bound.
    pub async fn serve<L: super::listener::IntoHttp3Listener>(self, listener: L) -> Result<(), Error> {
        let config = self.config;
        let tls = config
            .tls
            .as_ref()
            .ok_or_else(|| Error::Listener("HTTP/3 requires TLS".into()))?;
        if !tls.alpn_protocols.iter().any(|value| value.as_slice() == b"h3") {
            return Err(Error::Listener("HTTP/3 requires the h3 ALPN".into()));
        }
        if tls.max_early_data_size != 0 {
            return Err(Error::Listener("HTTP/3 0-RTT is not supported".into()));
        }
        if config.http3.max_concurrent_uni_streams < 3 {
            return Err(Error::Listener(
                "HTTP/3 requires at least 3 concurrent unidirectional streams".into(),
            ));
        }
        if config.http3.max_concurrent_bidi_streams == 0 {
            return Err(Error::Listener(
                "HTTP/3 requires at least 1 concurrent bidirectional stream".into(),
            ));
        }
        if config.max_header_fields == 0 {
            return Err(Error::Listener("HTTP/3 max_header_fields must be non-zero".into()));
        }
        if config.http3.max_field_section_size == 0 || config.http3.max_header_block == 0 {
            return Err(Error::Listener("HTTP/3 header limits must be non-zero".into()));
        }
        #[cfg(feature = "websocket")]
        if let Some(websocket) = &config.websocket {
            websocket.validate().map_err(Error::Listener)?;
        }
        let common = config.common();
        let http3 = config.http3;
        let default_headers = Arc::new(config.default_headers.clone());
        let limits = config.server_limits();
        #[cfg(feature = "websocket")]
        let websocket = config.websocket_support();
        let listener = listener.into_http3_listener(config).await?;
        let state = ServerState::new(self.handler, limits);
        http3::run(
            listener,
            state,
            http3,
            common,
            default_headers,
            self.shutdown,
            #[cfg(feature = "websocket")]
            websocket,
        )
        .await
    }
}

pub(crate) struct ServerState {
    shutdown: watch::Sender<bool>,
    websocket_shutdown: Arc<Notify>,
    pub(crate) slots: Option<Arc<Semaphore>>,
    pub(crate) per_ip: Mutex<HashMap<IpAddr, usize>>,
    pub(crate) handler: BoxedHandler,
    pub(crate) limits: ServerLimits,
}

impl ServerState {
    fn new(handler: BoxedHandler, limits: ServerLimits) -> Arc<Self> {
        let (shutdown, _) = watch::channel(false);
        let slots = (limits.max_connections > 0).then(|| Arc::new(Semaphore::new(limits.max_connections)));
        Arc::new(ServerState {
            shutdown,
            websocket_shutdown: Arc::new(Notify::new()),
            slots,
            per_ip: Mutex::new(HashMap::new()),
            handler,
            limits,
        })
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub(crate) fn request_shutdown(&self) {
        self.shutdown.send_replace(true);
        self.websocket_shutdown.notify_waiters();
    }

    /// Returns a signal that fires when the server starts shutting down.
    ///
    /// WebSocket connections race their reads against it so they can send a
    /// `1001` close frame instead of being aborted.
    #[cfg(feature = "websocket")]
    pub(crate) fn websocket_shutdown(&self) -> Arc<Notify> {
        self.websocket_shutdown.clone()
    }

    pub(crate) fn try_admit(self: &Arc<Self>, peer: &PeerAddr) -> Option<ConnectionGuard> {
        let permit = match &self.slots {
            Some(slots) => Some(slots.clone().try_acquire_owned().ok()?),
            None => None,
        };
        let ip = if self.limits.max_connections_per_ip > 0 {
            peer.as_socket_addr().map(|addr| addr.ip())
        } else {
            None
        };
        if let Some(ip) = ip {
            let mut per_ip = self.per_ip.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let count = per_ip.entry(ip).or_insert(0);
            if *count >= self.limits.max_connections_per_ip {
                return None;
            }
            *count += 1;
        }
        Some(ConnectionGuard {
            state: self.clone(),
            _permit: permit,
            ip,
        })
    }

    pub(crate) fn connection_context(&self, meta: ConnectionMeta, tls: Option<Arc<TlsInfo>>) -> ConnectionContext {
        ConnectionContext {
            peer: meta.peer,
            local: meta.local,
            tls,
        }
    }

    pub(crate) fn request_limits(
        &self,
        max_body: usize,
        body_timeout: Duration,
        request_timeout: Duration,
        max_response: usize,
    ) -> Arc<RequestLimits> {
        Arc::new(RequestLimits {
            max_body_bytes: max_body,
            body_read_timeout: body_timeout,
            request_timeout,
            max_response_body_bytes: max_response,
        })
    }
}

pub(crate) struct ConnectionGuard {
    state: Arc<ServerState>,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ip: Option<IpAddr>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(ip) = self.ip {
            let mut per_ip = self
                .state
                .per_ip
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(count) = per_ip.get_mut(&ip) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    per_ip.remove(&ip);
                }
            }
        }
    }
}

pub(crate) struct HttpServerInner {
    pub(crate) config: HttpServerConfig,
    #[cfg(feature = "websocket")]
    pub(crate) websocket: Option<Arc<WebSocketSupport>>,
}

#[cfg(unix)]
struct FdReserve {
    file: Option<std::fs::File>,
}

#[cfg(unix)]
impl FdReserve {
    fn new() -> Self {
        FdReserve {
            file: std::fs::File::open("/dev/null").ok(),
        }
    }

    fn take(&mut self) -> bool {
        self.file.take().is_some()
    }

    fn restore(&mut self) {
        if self.file.is_none() {
            self.file = std::fs::File::open("/dev/null").ok();
        }
    }
}

#[cfg(unix)]
fn fd_exhausted(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(code) if code == libc::EMFILE || code == libc::ENFILE)
}

async fn run_http(
    listener: HttpListener,
    state: Arc<ServerState>,
    inner: Arc<HttpServerInner>,
    shutdown: Option<BoxFuture<'static, ()>>,
) -> Result<(), Error> {
    let mut connections = JoinSet::new();
    #[cfg(unix)]
    let mut reserve = FdReserve::new();
    let mut shutdown = shutdown;
    let shutdown = async {
        match shutdown.as_mut() {
            Some(future) => future.as_mut().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, meta)) => {
                        let Some(guard) = state.try_admit(&meta.peer) else {
                            drop(stream);
                            continue;
                        };
                        let state = state.clone();
                        let inner = inner.clone();
                        connections.spawn(async move {
                            let _guard = guard;
                            serve_connection(stream, meta, state, inner).await;
                        });
                    }
                    Err(error) => {
                        if state.is_shutdown() {
                            break;
                        }
                        #[cfg(unix)]
                        if fd_exhausted(&error) && reserve.take() {
                            // Free one descriptor so the queued connection can be
                            // accepted and closed, then restore the reserve.
                            if let Ok(Ok((stream, _))) =
                                tokio::time::timeout(Duration::from_secs(1), listener.accept()).await
                            {
                                drop(stream);
                            }
                            reserve.restore();
                            continue;
                        }
                        let _ = error;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    state.request_shutdown();
    // Close the listening socket before draining: with SO_REUSEPORT a draining
    // process must not keep stealing new connections it will not accept.
    drop(listener);
    let deadline = Instant::now() + state.limits.shutdown_timeout;
    drain_connections(&mut connections, deadline).await;
    Ok(())
}

/// Drains connection tasks until the deadline, then aborts the remainder.
pub(crate) async fn drain_connections(connections: &mut JoinSet<()>, deadline: Instant) {
    loop {
        if connections.is_empty() {
            return;
        }
        match timeout_at(deadline, connections.join_next()).await {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(_) => {
                connections.abort_all();
                while connections.join_next().await.is_some() {}
                return;
            }
        }
    }
}

async fn serve_connection(
    mut stream: Box<dyn super::listener::Connection>,
    meta: ConnectionMeta,
    state: Arc<ServerState>,
    inner: Arc<HttpServerInner>,
) {
    let config = &inner.config;
    let common = config.common();
    #[cfg(feature = "websocket")]
    let websocket = inner.websocket.clone();
    if let Some(tls) = &config.tls {
        let accept = async {
            let start = LazyConfigAcceptor::new(Acceptor::default(), stream).await.ok()?;
            let selected = match &config.tls_provider {
                Some(provider) => provider.get_tls_config(&meta, start.client_hello()).await,
                None => None,
            };
            start.into_stream(selected.unwrap_or_else(|| tls.clone())).await.ok()
        };
        let handshake = tokio::time::timeout(state.limits.handshake_timeout, accept).await;
        let Ok(Some(tls_stream)) = handshake else {
            return;
        };
        let (_, connection) = tls_stream.get_ref();
        let alpn = connection.alpn_protocol().map(|value| value.to_vec());
        let tls_info = Arc::new(TlsInfo {
            alpn: alpn.clone(),
            server_name: connection.server_name().map(|name| name.to_owned()),
            peer_certificate: connection.peer_certificates().is_some(),
        });
        let context = state.connection_context(meta, Some(tls_info));
        if alpn.as_deref() == Some(b"h2")
            && let Some(http2) = config.http2
        {
            let limits = state.request_limits(
                common.max_body_bytes,
                common.header_read_timeout,
                common.request_timeout,
                common.max_response_body_bytes,
            );
            let _ = http2::serve(
                tls_stream,
                state.clone(),
                http2,
                common,
                config.alt_svc.clone(),
                &config.default_headers,
                context,
                limits,
                #[cfg(feature = "websocket")]
                websocket.clone(),
            )
            .await;
        } else if alpn.as_deref().is_none_or(|protocol| protocol == b"http/1.1")
            && let Some(http1) = config.http1
        {
            let limits = state.request_limits(
                common.max_body_bytes,
                http1.body_read_timeout,
                common.request_timeout,
                common.max_response_body_bytes,
            );
            let _ = http1::serve(
                tls_stream,
                state.clone(),
                http1,
                common,
                config.alt_svc.clone(),
                &config.default_headers,
                context,
                limits,
                #[cfg(feature = "websocket")]
                websocket.clone(),
            )
            .await;
        }
    } else {
        let context = state.connection_context(meta, None);
        if let Some(http2) = config.http2 {
            let (is_h2, prefix) = match detect_h2c(&mut stream, common.header_read_timeout).await {
                Ok(result) => result,
                Err(_) => return,
            };
            let stream = PrefixedIo::new(prefix, stream);
            if is_h2 {
                let limits = state.request_limits(
                    common.max_body_bytes,
                    common.header_read_timeout,
                    common.request_timeout,
                    common.max_response_body_bytes,
                );
                let _ = http2::serve(
                    stream,
                    state.clone(),
                    http2,
                    common,
                    None,
                    &config.default_headers,
                    context,
                    limits,
                    #[cfg(feature = "websocket")]
                    websocket.clone(),
                )
                .await;
            } else if let Some(http1) = config.http1 {
                let limits = state.request_limits(
                    common.max_body_bytes,
                    http1.body_read_timeout,
                    common.request_timeout,
                    common.max_response_body_bytes,
                );
                let _ = http1::serve(
                    stream,
                    state.clone(),
                    http1,
                    common,
                    None,
                    &config.default_headers,
                    context,
                    limits,
                    #[cfg(feature = "websocket")]
                    websocket.clone(),
                )
                .await;
            }
        } else if let Some(http1) = config.http1 {
            let limits = state.request_limits(
                common.max_body_bytes,
                http1.body_read_timeout,
                common.request_timeout,
                common.max_response_body_bytes,
            );
            let _ = http1::serve(
                stream,
                state.clone(),
                http1,
                common,
                None,
                &config.default_headers,
                context,
                limits,
                #[cfg(feature = "websocket")]
                websocket.clone(),
            )
            .await;
        }
    }
}

async fn detect_h2c<T>(io: &mut T, timeout_duration: Duration) -> Result<(bool, Bytes), Error>
where
    T: AsyncRead + Unpin,
{
    let deadline = Instant::now() + timeout_duration;
    let mut prefix = BytesMut::with_capacity(PREFACE.len());
    loop {
        let compared = &prefix[..prefix.len().min(PREFACE.len())];
        if compared.iter().zip(PREFACE).any(|(byte, expected)| byte != expected) {
            return Ok((false, prefix.freeze()));
        }
        if prefix.len() >= PREFACE.len() {
            return Ok((true, prefix.freeze()));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::Timeout);
        }
        prefix.reserve(PREFACE.len() - prefix.len());
        let read = tokio::time::timeout(remaining, io.read_buf(&mut prefix))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(Error::Io)?;
        if read == 0 {
            return Ok((false, prefix.freeze()));
        }
    }
}

struct PrefixedIo<T> {
    prefix: Bytes,
    position: usize,
    inner: T,
}

impl<T> PrefixedIo<T> {
    fn new(prefix: Bytes, inner: T) -> Self {
        PrefixedIo {
            prefix,
            position: 0,
            inner,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for PrefixedIo<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if this.position < this.prefix.len() {
            let remaining = &this.prefix[this.position..];
            let take = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..take]);
            this.position += take;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.as_mut().get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.as_mut().get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.as_mut().get_mut().inner).poll_shutdown(cx)
    }
}
