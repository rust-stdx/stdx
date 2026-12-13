//! Server-side WebSocket upgrades.
//!
//! A handler opts in per route by extracting [`WebSocketUpgrade`] from the
//! request and returning its response:
//!
//! ```no_run
//! use http::{Request, Response, server::websocket::{ServerWebSocket, WebSocketUpgrade}};
//!
//! async fn chat(mut request: Request) -> Result<Response, Response> {
//!     let upgrade = WebSocketUpgrade::from_request(&mut request)?;
//!     Ok(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
//!         while let Ok(message) = socket.receive().await {
//!             let _ = socket.send(message).await;
//!         }
//!     }))
//! }
//! ```
//!
//! The same handler works over HTTP/1.1 (`Upgrade: websocket`), HTTP/2
//! (RFC 8441 extended `CONNECT`) and HTTP/3 (RFC 9220 extended `CONNECT`).
//! The transport is chosen by the driver; the callback receives a
//! transport-agnostic [`ServerWebSocket`].
//!
//! # Security
//!
//! - [`OriginPolicy::SameOrigin`] is the default. It rejects a present
//!   `Origin` that does not match the request's scheme/host/port, and always
//!   rejects `Origin: null`. Requests without `Origin` are accepted so that
//!   non-browser clients keep working. Origin is not authentication.
//! - `permessage-deflate` is never negotiated. RSV1 is a protocol error.
//! - The handshake key must decode to 16 bytes and the version must be `13`.
//! - Requests that carry a body are never upgraded, so body bytes can never be
//!   mistaken for frames.

use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

use base64::Alphabet;
use bytes::Bytes;
use crypto::{Hasher, sha1::Sha1};
use futures_util::{Sink, SinkExt, Stream, StreamExt, stream::FusedStream};
use small_collections::{SmallString, SmallVec};
use tokio::sync::oneshot;
use url::Url;

use super::handler::BoxFuture;
use crate::{
    CloseCode, Message, Text, WebSocketConfig, WebSocketError,
    http_types::{
        HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri, Version,
        header::{
            CONNECTION, ORIGIN, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION,
            UPGRADE,
        },
    },
    http1::Upgraded,
    request_context::{ConnectionContext, LocalAddr, PeerAddr, TlsInfo},
    websocket::core::{AsyncReadWrite, Core, MessageBudget, Role, State},
};

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_SUBPROTOCOLS: usize = 32;
const MAX_ORIGINS: usize = 4;

/// Server-wide WebSocket settings.
///
/// `HttpServerConfig::websocket: Some(_)` enables HTTP/1.1 upgrades and
/// RFC 8441/9220 extended `CONNECT` automatically on every HTTP version the
/// server runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebSocketServerConfig {
    /// Per-connection protocol limits and timeouts.
    pub connection: WebSocketConfig,
    /// Server-wide cap on message bytes buffered across every upgraded
    /// connection. `0` disables the cap.
    ///
    /// When non-zero it must be at least `connection.max_message_size`, and
    /// the worst-case buffered memory is the smaller of this value and
    /// `max_connections * connection.max_message_size`.
    pub max_buffered_bytes: usize,
}

impl Default for WebSocketServerConfig {
    fn default() -> Self {
        WebSocketServerConfig {
            connection: WebSocketConfig::server(),
            max_buffered_bytes: crate::DEFAULT_SERVER_MAX_BUFFERED_BYTES,
        }
    }
}

impl WebSocketServerConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        self.connection.validate().map_err(|error| error.to_string())?;
        if self.max_buffered_bytes != 0 && self.max_buffered_bytes < self.connection.max_message_size {
            return Err(format!(
                "websocket max_buffered_bytes ({}) must be 0 or at least max_message_size ({})",
                self.max_buffered_bytes, self.connection.max_message_size
            ));
        }
        Ok(())
    }
}

/// Internal state shared by every upgraded connection on one server.
pub(crate) struct WebSocketSupport {
    pub(crate) config: WebSocketServerConfig,
    pub(crate) budget: Option<Arc<MessageBudget>>,
}

impl WebSocketSupport {
    pub(crate) fn new(config: WebSocketServerConfig) -> Self {
        let budget = (config.max_buffered_bytes != 0).then(|| Arc::new(MessageBudget::new(config.max_buffered_bytes)));
        WebSocketSupport {
            config,
            budget,
        }
    }
}

/// How a request may be upgraded.
#[derive(Clone)]
enum Transport {
    /// HTTP/1.1: the receiver for the socket handed over after the `101`.
    Http1(ServerUpgrade),
    /// HTTP/2 or HTTP/3 extended `CONNECT`: the transport driver owns the
    /// stream and picks up the upgrade from the response.
    ExtendedConnect,
}

/// The one-shot HTTP/1.1 socket handoff placed in request extensions.
#[derive(Clone)]
pub(crate) struct ServerUpgrade {
    rx: Arc<Mutex<Option<oneshot::Receiver<Upgraded>>>>,
    config: WebSocketConfig,
}

impl ServerUpgrade {
    pub(crate) fn new(rx: oneshot::Receiver<Upgraded>, config: WebSocketConfig) -> Self {
        ServerUpgrade {
            rx: Arc::new(Mutex::new(Some(rx))),
            config,
        }
    }

    fn take(&self) -> Option<oneshot::Receiver<Upgraded>> {
        self.rx.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// Marks an extended `CONNECT` request whose `:protocol` is `websocket`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ExtendedWebSocket {
    pub(crate) config: WebSocketConfig,
}

/// The `Origin` check applied to a handshake.
///
/// The default is [`OriginPolicy::SameOrigin`]. Origin is a defense against
/// cross-site WebSocket hijacking; it is not authentication.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OriginPolicy {
    /// Accept every origin, including `null` and malformed values.
    Any,
    /// Accept a missing `Origin`, but require a present one to match the
    /// request's scheme, host, and effective port.
    #[default]
    SameOrigin,
    /// Accept a missing `Origin`, or one of the listed exact origins.
    AllowList(Box<SmallVec<SmallString<48>, MAX_ORIGINS>>),
}

impl OriginPolicy {
    /// Builds an allowlist policy from origins such as `https://example.com`.
    pub fn allow_list<I, S>(origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        OriginPolicy::AllowList(Box::new(
            origins
                .into_iter()
                .take(MAX_ORIGINS)
                .map(|origin| SmallString::from_str(origin.as_ref()))
                .collect(),
        ))
    }
}

/// A failed WebSocket upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSocketUpgradeError {
    /// The request was not HTTP/1.1, HTTP/2, or HTTP/3.
    UnsupportedVersion,
    /// The request method was not `GET` (HTTP/1.1) or `CONNECT` (HTTP/2+).
    UnsupportedMethod,
    /// `Connection` did not contain the `upgrade` token.
    MissingConnection,
    /// `Upgrade` did not contain the `websocket` token.
    MissingUpgrade,
    /// `Sec-WebSocket-Version` was not exactly `13`.
    UnsupportedVersionHeader,
    /// `Sec-WebSocket-Key` was missing.
    MissingKey,
    /// `Sec-WebSocket-Key` was duplicated.
    DuplicateKey,
    /// `Sec-WebSocket-Key` did not decode to 16 bytes.
    InvalidKey,
    /// The request carried a body.
    BodyNotAllowed,
    /// A present `Origin` was rejected by the configured policy.
    OriginForbidden,
    /// The `:protocol` pseudo-header was not `websocket`.
    NotExtendedConnect,
    /// The server has WebSocket support disabled.
    Disabled,
    /// A requested subprotocol list was malformed or too long.
    InvalidSubprotocol,
}

impl WebSocketUpgradeError {
    /// Returns the HTTP status used when the error is converted to a response.
    pub fn status(self) -> StatusCode {
        match self {
            WebSocketUpgradeError::UnsupportedMethod => StatusCode::METHOD_NOT_ALLOWED,
            WebSocketUpgradeError::UnsupportedVersionHeader => StatusCode::UPGRADE_REQUIRED,
            WebSocketUpgradeError::OriginForbidden => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_REQUEST,
        }
    }
}

impl fmt::Display for WebSocketUpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WebSocketUpgradeError::UnsupportedVersion => "WebSocket upgrade requires HTTP/1.1, HTTP/2, or HTTP/3",
            WebSocketUpgradeError::UnsupportedMethod => "WebSocket upgrade requires GET or CONNECT",
            WebSocketUpgradeError::MissingConnection => "`Connection` header did not include `upgrade`",
            WebSocketUpgradeError::MissingUpgrade => "`Upgrade` header did not include `websocket`",
            WebSocketUpgradeError::UnsupportedVersionHeader => "`Sec-WebSocket-Version` must be 13",
            WebSocketUpgradeError::MissingKey => "`Sec-WebSocket-Key` is missing",
            WebSocketUpgradeError::DuplicateKey => "`Sec-WebSocket-Key` must appear exactly once",
            WebSocketUpgradeError::InvalidKey => "`Sec-WebSocket-Key` must be base64 of 16 bytes",
            WebSocketUpgradeError::BodyNotAllowed => "a WebSocket upgrade request must not carry a body",
            WebSocketUpgradeError::OriginForbidden => "WebSocket origin is not allowed",
            WebSocketUpgradeError::NotExtendedConnect => "extended CONNECT requires `:protocol: websocket`",
            WebSocketUpgradeError::Disabled => "WebSocket support is disabled on this server",
            WebSocketUpgradeError::InvalidSubprotocol => "invalid `Sec-WebSocket-Protocol` list",
        })
    }
}

impl std::error::Error for WebSocketUpgradeError {}

impl From<WebSocketUpgradeError> for Response {
    fn from(error: WebSocketUpgradeError) -> Self {
        let mut response = Response::from(error.status());
        if error == WebSocketUpgradeError::UnsupportedVersionHeader {
            let _ = response
                .headers_mut()
                .try_insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
        }
        if error == WebSocketUpgradeError::UnsupportedMethod {
            let _ = response
                .headers_mut()
                .try_insert(crate::http_types::header::ALLOW, HeaderValue::from_static("GET, CONNECT"));
        }
        response
    }
}

/// A validated WebSocket upgrade request.
#[derive(Clone)]
pub struct WebSocketUpgrade {
    transport: Transport,
    config: WebSocketConfig,
    version: Version,
    key: Option<SmallString<32>>,
    requested: SmallVec<SmallString<24>, MAX_SUBPROTOCOLS>,
    selected: Option<SmallString<24>>,
    uri: Uri,
    headers: HeaderMap,
    connection: Arc<ConnectionContext>,
    authority: Option<SmallString<280>>,
    secure: bool,
}

impl fmt::Debug for WebSocketUpgrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSocketUpgrade")
            .field("version", &self.version)
            .field("requested", &self.requested)
            .field("selected", &self.selected)
            .field("authority", &self.authority)
            .field("secure", &self.secure)
            .finish_non_exhaustive()
    }
}

impl WebSocketUpgrade {
    /// Validates a WebSocket handshake with [`OriginPolicy::SameOrigin`].
    ///
    /// The request must have been offered an upgrade by the server; otherwise
    /// [`WebSocketUpgradeError::Disabled`] is returned.
    pub fn from_request(request: &mut Request) -> Result<Self, WebSocketUpgradeError> {
        Self::from_request_with_origin(request, OriginPolicy::SameOrigin)
    }

    /// Validates a WebSocket handshake with an explicit origin policy.
    ///
    /// Use this when a route needs a different policy than
    /// [`OriginPolicy::SameOrigin`], for example
    /// `OriginPolicy::allow_list(["https://app.example.com"])`.
    pub fn from_request_with_origin(
        request: &mut Request,
        origin: OriginPolicy,
    ) -> Result<Self, WebSocketUpgradeError> {
        let version = request.version();
        let connection = request
            .server()
            .map(|server| server.connection.clone())
            .ok_or(WebSocketUpgradeError::Disabled)?;
        let authority = request.authority().map(SmallString::from_str);
        let secure = request.tls_info().is_some();

        let (transport, config) = match version {
            Version::HTTP_11 => {
                if request.method() != Method::GET {
                    return Err(WebSocketUpgradeError::UnsupportedMethod);
                }
                if request.body().len() != Some(0) {
                    return Err(WebSocketUpgradeError::BodyNotAllowed);
                }
                validate_h1_headers(request.headers())?;
                let upgrade = request
                    .extensions_mut()
                    .remove::<ServerUpgrade>()
                    .ok_or(WebSocketUpgradeError::Disabled)?;
                let config = upgrade.config;
                (Transport::Http1(upgrade), config)
            }
            Version::HTTP_2 | Version::HTTP_3 => {
                if request.method() != Method::CONNECT {
                    return Err(WebSocketUpgradeError::UnsupportedMethod);
                }
                if request.body().len() != Some(0) {
                    return Err(WebSocketUpgradeError::BodyNotAllowed);
                }
                let extended = request
                    .extensions_mut()
                    .remove::<ExtendedWebSocket>()
                    .ok_or(WebSocketUpgradeError::NotExtendedConnect)?;
                validate_version_header(request.headers())?;
                (Transport::ExtendedConnect, extended.config)
            }
            _ => return Err(WebSocketUpgradeError::UnsupportedVersion),
        };

        let key = match version {
            Version::HTTP_11 => Some(validate_key(request.headers())?),
            _ => None,
        };

        check_origin(&origin, request.headers(), authority.as_deref(), secure)?;

        let requested = parse_subprotocols(request.headers())?;

        Ok(WebSocketUpgrade {
            transport,
            config,
            version,
            key,
            requested,
            selected: None,
            uri: request.uri().clone(),
            headers: request.headers().clone(),
            connection,
            authority,
            secure,
        })
    }

    /// Replaces the per-connection limits.
    pub fn config(mut self, config: WebSocketConfig) -> Self {
        self.config = config;
        self
    }

    /// Sets the maximum size of an incoming message.
    pub fn max_message_size(mut self, bytes: usize) -> Self {
        self.config.max_message_size = bytes.max(1);
        self
    }

    /// Sets the maximum size of a single incoming frame.
    pub fn max_frame_size(mut self, bytes: usize) -> Self {
        self.config.max_frame_size = bytes.max(1);
        self
    }

    /// Sets the maximum number of fragments in one message.
    pub fn max_fragments(mut self, count: usize) -> Self {
        self.config.max_fragments = count.max(1);
        self
    }

    /// Sets the idle read timeout.
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.config.read_timeout = Some(timeout);
        self
    }

    /// Disables the idle read timeout.
    pub fn no_read_timeout(mut self) -> Self {
        self.config.read_timeout = None;
        self
    }

    /// Sets the write timeout.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.config.write_timeout = Some(timeout);
        self
    }

    /// Sets the close-handshake timeout.
    pub fn close_timeout(mut self, timeout: Duration) -> Self {
        self.config.close_timeout = Some(timeout);
        self
    }

    /// Enables or disables automatic pong replies.
    pub fn auto_pong(mut self, enabled: bool) -> Self {
        self.config.auto_pong = enabled;
        self
    }

    /// Selects the first of `protocols`, in server preference order, that the
    /// client offered.
    pub fn protocols<I, S>(mut self, protocols: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.selected = protocols
            .into_iter()
            .take(MAX_SUBPROTOCOLS)
            .find(|protocol| {
                self.requested
                    .iter()
                    .any(|requested| requested.as_str() == protocol.as_ref())
            })
            .map(|protocol| SmallString::from_str(protocol.as_ref()));
        self
    }

    /// Selects `protocol` explicitly.
    ///
    /// Returns an error when the client did not offer it.
    pub fn select_protocol(mut self, protocol: &str) -> Result<Self, WebSocketUpgradeError> {
        if !self.requested.iter().any(|requested| requested.as_str() == protocol) {
            return Err(WebSocketUpgradeError::InvalidSubprotocol);
        }
        self.selected = Some(SmallString::from_str(protocol));
        Ok(self)
    }

    /// Returns the selected subprotocol, if one has been chosen.
    pub fn selected_protocol(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Returns the subprotocols offered by the client, in order.
    pub fn requested_protocols(&self) -> impl Iterator<Item = &str> {
        self.requested.iter().map(SmallString::as_str)
    }

    /// Returns the `Sec-WebSocket-Key` from an HTTP/1.1 handshake.
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// Returns the HTTP version used by the handshake.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns the request authority.
    pub fn authority(&self) -> Option<&str> {
        self.authority.as_deref()
    }

    /// Returns `true` for TLS handshakes.
    pub fn secure(&self) -> bool {
        self.secure
    }

    /// Completes the upgrade and runs `handler` once the response is sent.
    ///
    /// The returned response must be returned from the HTTP handler. The
    /// handler runs in the connection task, so the server tracks it for
    /// shutdown, connection limits, and panic isolation.
    #[must_use = "return this response from the handler to complete the upgrade"]
    pub fn on_upgrade<H: WebSocketHandler>(self, handler: H) -> Response {
        // Per-route overrides are validated here: a zero write frame size would
        // otherwise make the encoder emit empty fragments forever.
        if self.config.validate().is_err() {
            return Response::from(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let accept = self.key.as_deref().map(compute_accept);
        let protocol = self.selected.map(|selected| selected.into_string());
        let config = self.config;
        let meta = UpgradeMeta {
            uri: self.uri,
            headers: self.headers,
            subprotocol: protocol.clone(),
            version: self.version,
            connection: self.connection,
            secure: self.secure,
        };

        let handler: Box<dyn FnOnce(ServerWebSocket) -> BoxFuture<'static, ()> + Send> =
            Box::new(move |socket| WebSocketHandler::handle(handler, socket));
        let on_upgrade = OnUpgrade {
            transport: self.transport,
            config,
            accept,
            protocol,
            meta,
            handler: Arc::new(Mutex::new(Some(handler))),
        };

        let mut response = if self.version == Version::HTTP_11 {
            Response::builder()
                .status(StatusCode::SWITCHING_PROTOCOLS)
                .header(UPGRADE, HeaderValue::from_static("websocket"))
                .header(CONNECTION, HeaderValue::from_static("Upgrade"))
                .header(
                    SEC_WEBSOCKET_ACCEPT,
                    on_upgrade
                        .accept
                        .as_deref()
                        .map(|value| HeaderValue::from_str(value).expect("base64 accept is a valid header value"))
                        .unwrap_or_else(|| HeaderValue::from_static("")),
                )
                .body(Bytes::new())
                .expect("valid upgrade response")
        } else {
            Response::builder()
                .status(StatusCode::OK)
                .body(Bytes::new())
                .expect("valid upgrade response")
        };

        if let Some(protocol) = on_upgrade.protocol.as_deref() {
            let _ = response.headers_mut().try_insert(
                SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_str(protocol).expect("validated subprotocol is a valid header value"),
            );
        }
        response.extensions_mut().insert(on_upgrade);
        response
    }
}

impl fmt::Debug for OnUpgrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnUpgrade")
            .field("accept", &self.accept)
            .field("protocol", &self.protocol)
            .field("version", &self.meta.version)
            .finish_non_exhaustive()
    }
}

/// The handler inside a response that will run after the handshake.
#[derive(Clone)]
pub(crate) struct OnUpgrade {
    transport: Transport,
    config: WebSocketConfig,
    accept: Option<String>,
    protocol: Option<String>,
    meta: UpgradeMeta,
    handler: Arc<Mutex<Option<Box<dyn FnOnce(ServerWebSocket) -> BoxFuture<'static, ()> + Send>>>>,
}

#[derive(Clone)]
struct UpgradeMeta {
    uri: Uri,
    headers: HeaderMap,
    subprotocol: Option<String>,
    version: Version,
    connection: Arc<ConnectionContext>,
    secure: bool,
}

impl OnUpgrade {
    pub(crate) fn take_handler(&self) -> Option<Box<dyn FnOnce(ServerWebSocket) -> BoxFuture<'static, ()> + Send>> {
        self.handler.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    pub(crate) fn accept(&self) -> Option<&str> {
        self.accept.as_deref()
    }

    pub(crate) fn protocol(&self) -> Option<&str> {
        self.protocol.as_deref()
    }

    pub(crate) fn is_http1(&self) -> bool {
        matches!(self.transport, Transport::Http1(_))
    }

    pub(crate) fn is_extended_connect(&self) -> bool {
        matches!(self.transport, Transport::ExtendedConnect)
    }

    pub(crate) fn http1_receiver(&self) -> Option<oneshot::Receiver<Upgraded>> {
        match &self.transport {
            Transport::Http1(upgrade) => upgrade.take(),
            Transport::ExtendedConnect => None,
        }
    }
}

/// A WebSocket handler.
///
/// Implemented automatically for every `FnOnce(ServerWebSocket) -> Future`, so
/// async fn items and closures can be passed directly to
/// [`WebSocketUpgrade::on_upgrade`]. Implement it on a struct when a named
/// handler is preferable.
pub trait WebSocketHandler: Send + 'static {
    /// Runs one upgraded connection.
    fn handle(self, socket: ServerWebSocket) -> BoxFuture<'static, ()>;
}

impl<F, Fut> WebSocketHandler for F
where
    F: FnOnce(ServerWebSocket) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    fn handle(self, socket: ServerWebSocket) -> BoxFuture<'static, ()> {
        Box::pin(self(socket))
    }
}

/// A connected server-side WebSocket.
///
/// Implements [`Stream`] and [`Sink`], so `futures_util::StreamExt::split` can
/// be used for concurrent reading and writing. Dropping the socket closes the
/// transport without a closing handshake; call [`close`](Self::close) for a
/// graceful close.
pub struct ServerWebSocket {
    core: Core,
    uri: Uri,
    headers: HeaderMap,
    subprotocol: Option<String>,
    version: Version,
    connection: Arc<ConnectionContext>,
    secure: bool,
}

impl ServerWebSocket {
    /// Receives the next message.
    ///
    /// Returns [`WebSocketError::Closed`] when the peer closes, and
    /// [`WebSocketError::Closed`] with code `1001` when the server drains.
    pub async fn receive(&mut self) -> Result<Message, WebSocketError> {
        match StreamExt::next(self).await {
            Some(result) => result,
            None => Err(WebSocketError::AlreadyClosed),
        }
    }

    /// Sends a message.
    pub async fn send(&mut self, message: Message) -> Result<(), WebSocketError> {
        SinkExt::send(self, message).await
    }

    /// Sends a text message.
    pub async fn send_text(&mut self, text: impl Into<Text>) -> Result<(), WebSocketError> {
        self.send(Message::Text(text.into())).await
    }

    /// Sends a binary message.
    pub async fn send_binary(&mut self, data: impl Into<Bytes>) -> Result<(), WebSocketError> {
        self.send(Message::Binary(data.into())).await
    }

    /// Sends a ping.
    pub async fn ping(&mut self, data: impl Into<Bytes>) -> Result<(), WebSocketError> {
        self.send(Message::Ping(data.into())).await
    }

    /// Sends a pong.
    pub async fn pong(&mut self, data: impl Into<Bytes>) -> Result<(), WebSocketError> {
        self.send(Message::Pong(data.into())).await
    }

    /// Starts the closing handshake and waits for the peer's Close frame.
    pub async fn close(&mut self, code: CloseCode, reason: impl Into<String>) -> Result<(), WebSocketError> {
        let reason = reason.into();
        if !CloseCode::is_valid_send(code.as_u16()) {
            return Err(WebSocketError::Protocol("invalid close code".into()));
        }
        if reason.len() > 123 {
            return Err(WebSocketError::Protocol("close reason exceeds 123 bytes".into()));
        }
        self.core.close(Some(code), &reason).await
    }

    /// Starts the closing handshake with no status code.
    pub async fn close_without_code(&mut self) -> Result<(), WebSocketError> {
        self.core.close(None, "").await
    }

    /// Returns the negotiated subprotocol.
    pub fn subprotocol(&self) -> Option<&str> {
        self.subprotocol.as_deref()
    }

    /// Returns the handshake request headers.
    pub fn request_headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Returns the handshake request target.
    pub fn uri(&self) -> &Uri {
        &self.uri
    }

    /// Returns the HTTP version used by the handshake.
    pub fn version(&self) -> Version {
        self.version
    }

    /// Returns `true` when the handshake used TLS.
    pub fn secure(&self) -> bool {
        self.secure
    }

    /// Returns the peer address.
    pub fn peer(&self) -> &PeerAddr {
        &self.connection.peer
    }

    /// Returns the local address.
    pub fn local(&self) -> &LocalAddr {
        &self.connection.local
    }

    /// Returns TLS details.
    pub fn tls(&self) -> Option<&TlsInfo> {
        self.connection.tls.as_deref()
    }

    /// Returns the close code received from the peer.
    pub fn close_code(&self) -> Option<CloseCode> {
        self.core.close_info().map(|frame| frame.code)
    }

    /// Returns the close reason received from the peer.
    pub fn close_reason(&self) -> Option<&str> {
        self.core.close_info().map(|frame| frame.reason.as_str())
    }

    /// Returns `true` when the connection is closed.
    pub fn is_closed(&self) -> bool {
        self.core.state() == State::Closed
    }

    /// Returns the connection configuration.
    pub fn config(&self) -> &WebSocketConfig {
        self.core.config()
    }
}

impl Stream for ServerWebSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().core.poll_next(cx)
    }
}

impl FusedStream for ServerWebSocket {
    fn is_terminated(&self) -> bool {
        self.core.is_failed()
    }
}

impl Sink<Message> for ServerWebSocket {
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        if this.core.state() != State::Open {
            return Poll::Ready(Err(WebSocketError::AlreadyClosed));
        }
        this.core.poll_flush_inner(cx)
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), Self::Error> {
        self.get_mut().core.start_send(message)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().core.poll_flush_inner(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().core.poll_close(cx)
    }
}

impl fmt::Debug for ServerWebSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerWebSocket")
            .field("uri", &self.uri)
            .field("version", &self.version)
            .field("subprotocol", &self.subprotocol)
            .field("state", &self.core.state())
            .finish_non_exhaustive()
    }
}

/// Bridges a type-erased transport into [`Core`].
///
/// `Box<dyn ReadWrite + Unpin>` already implements `AsyncRead + AsyncWrite`,
/// but Rust cannot upcast between trait objects, so a thin wrapper lets the
/// driver erase the client-side transport trait without an extra copy.
pub(crate) struct ReadWriteIo<T>(pub T);

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for ReadWriteIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for ReadWriteIo<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }
}

/// Builds the socket and runs the upgrade handler.
///
/// `read_buf` carries bytes that were already read after the handshake.
pub(crate) async fn serve_upgraded(
    on_upgrade: OnUpgrade,
    io: Box<dyn AsyncReadWrite + Send + Unpin>,
    read_buf: Option<bytes::BytesMut>,
    support: &WebSocketSupport,
    shutdown: Option<Arc<tokio::sync::Notify>>,
) {
    let Some(handler) = on_upgrade.take_handler() else {
        return;
    };
    let meta = on_upgrade.meta;
    let socket = ServerWebSocket {
        core: Core::new(io, Role::Server, on_upgrade.config, support.budget.clone(), shutdown, read_buf),
        uri: meta.uri,
        headers: meta.headers,
        subprotocol: meta.subprotocol,
        version: meta.version,
        connection: meta.connection,
        secure: meta.secure,
    };
    let future = std::panic::AssertUnwindSafe(handler(socket));
    let _ = futures_util::FutureExt::catch_unwind(future).await;
}

/// Extracts an `OnUpgrade` from a response, if present.
pub(crate) fn take_on_upgrade(response: &mut Response) -> Option<OnUpgrade> {
    response.extensions_mut().remove::<OnUpgrade>()
}

/// Validates the headers of an HTTP/1.1 handshake.
fn validate_h1_headers(headers: &HeaderMap) -> Result<(), WebSocketUpgradeError> {
    if !header_contains_token(headers, CONNECTION.as_str(), "upgrade") {
        return Err(WebSocketUpgradeError::MissingConnection);
    }
    if !header_contains_token(headers, UPGRADE.as_str(), "websocket") {
        return Err(WebSocketUpgradeError::MissingUpgrade);
    }
    validate_version_header(headers)
}

fn validate_version_header(headers: &HeaderMap) -> Result<(), WebSocketUpgradeError> {
    let mut values = headers.get_all(SEC_WEBSOCKET_VERSION).iter();
    let Some(value) = values.next() else {
        return Err(WebSocketUpgradeError::UnsupportedVersionHeader);
    };
    if values.next().is_some() {
        return Err(WebSocketUpgradeError::UnsupportedVersionHeader);
    }
    let value = value
        .to_str()
        .map_err(|_| WebSocketUpgradeError::UnsupportedVersionHeader)?;
    if value.trim() != "13" {
        return Err(WebSocketUpgradeError::UnsupportedVersionHeader);
    }
    Ok(())
}

fn validate_key(headers: &HeaderMap) -> Result<SmallString<32>, WebSocketUpgradeError> {
    let mut values = headers.get_all(SEC_WEBSOCKET_KEY).iter();
    let Some(value) = values.next() else {
        return Err(WebSocketUpgradeError::MissingKey);
    };
    if values.next().is_some() {
        return Err(WebSocketUpgradeError::DuplicateKey);
    }
    let key = value.to_str().map_err(|_| WebSocketUpgradeError::InvalidKey)?;
    let mut decoded = [0u8; 16];
    let length = base64::decode_into(&mut decoded, key.as_bytes(), Alphabet::Standard)
        .map_err(|_| WebSocketUpgradeError::InvalidKey)?;
    if length != 16 {
        return Err(WebSocketUpgradeError::InvalidKey);
    }
    if key.len() > 31 || !key.is_ascii() {
        return Err(WebSocketUpgradeError::InvalidKey);
    }
    Ok(SmallString::from_str(key))
}

fn parse_subprotocols(
    headers: &HeaderMap,
) -> Result<SmallVec<SmallString<24>, MAX_SUBPROTOCOLS>, WebSocketUpgradeError> {
    let mut protocols: SmallVec<SmallString<24>, MAX_SUBPROTOCOLS> = SmallVec::new();
    for value in headers.get_all(SEC_WEBSOCKET_PROTOCOL).iter() {
        let value = value.to_str().map_err(|_| WebSocketUpgradeError::InvalidSubprotocol)?;
        for token in value.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            if !is_token(token) {
                return Err(WebSocketUpgradeError::InvalidSubprotocol);
            }
            if protocols.iter().any(|existing| existing.as_str() == token) {
                continue;
            }
            if protocols.len() >= MAX_SUBPROTOCOLS {
                return Err(WebSocketUpgradeError::InvalidSubprotocol);
            }
            protocols.push(SmallString::from_str(token));
        }
    }
    Ok(protocols)
}

fn check_origin(
    policy: &OriginPolicy,
    headers: &HeaderMap,
    authority: Option<&str>,
    secure: bool,
) -> Result<(), WebSocketUpgradeError> {
    if matches!(policy, OriginPolicy::Any) {
        return Ok(());
    }
    let mut values = headers.get_all(ORIGIN).iter();
    let Some(value) = values.next() else {
        return Ok(());
    };
    if values.next().is_some() {
        return Err(WebSocketUpgradeError::OriginForbidden);
    }
    let origin = value.to_str().map_err(|_| WebSocketUpgradeError::OriginForbidden)?;
    if origin.trim().eq_ignore_ascii_case("null") {
        return Err(WebSocketUpgradeError::OriginForbidden);
    }
    match policy {
        OriginPolicy::Any => Ok(()),
        OriginPolicy::AllowList(allowed) => {
            if allowed
                .iter()
                .any(|candidate| origin_matches(candidate.as_str(), origin))
            {
                Ok(())
            } else {
                Err(WebSocketUpgradeError::OriginForbidden)
            }
        }
        OriginPolicy::SameOrigin => {
            let authority = authority.ok_or(WebSocketUpgradeError::OriginForbidden)?;
            let expected = format!("{}://{}", if secure { "https" } else { "http" }, authority);
            if origin_matches(&expected, origin) {
                Ok(())
            } else {
                Err(WebSocketUpgradeError::OriginForbidden)
            }
        }
    }
}

fn origin_matches(expected: &str, actual: &str) -> bool {
    let Ok(expected) = Url::parse(expected) else {
        return false;
    };
    let Ok(actual) = Url::parse(actual) else {
        return false;
    };
    expected.scheme() == actual.scheme()
        && expected.host_str() == actual.host_str()
        && expected.port_or_known_default() == actual.port_or_known_default()
}

fn header_contains_token(headers: &HeaderMap, name: &str, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|value| value.eq_ignore_ascii_case(token))
}

fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            matches!(
                byte,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
                    | b'0'..=b'9'
                    | b'A'..=b'Z'
                    | b'a'..=b'z'
            )
        })
}

fn compute_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID);
    base64::encode(hasher.sum().as_ref(), Alphabet::Standard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        http_types::{HeaderName, header::HOST},
        request_context::{ConnectionContext, LocalAddr, PeerAddr, RequestLimits, ServerContext},
    };

    fn request(version: Version, method: Method, headers: &[(&str, &str)]) -> Request {
        let mut request = Request::builder()
            .method(method)
            .uri("/chat")
            .version(version)
            .body(Bytes::new())
            .unwrap();
        request.server = Some(ServerContext {
            connection: Arc::new(ConnectionContext {
                peer: PeerAddr::Unknown,
                local: LocalAddr::Unknown,
                tls: None,
            }),
            limits: Arc::new(RequestLimits::default()),
            authority: None,
            route: None,
            params: small_collections::SmallVec::new(),
        });
        for (name, value) in headers {
            let _ = request.headers_mut().try_append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        request.extensions_mut().insert(ServerUpgrade::new(
            {
                let (_tx, rx) = oneshot::channel();
                rx
            },
            WebSocketConfig::server(),
        ));
        request
    }

    #[test]
    fn computes_the_rfc_6455_accept_vector() {
        assert_eq!(compute_accept("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn key_must_decode_to_sixteen_bytes() {
        let headers = request(
            Version::HTTP_11,
            Method::GET,
            &[
                ("connection", "Upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", "dG9vIHNob3J0"),
            ],
        );
        let mut headers = headers;
        assert_eq!(
            WebSocketUpgrade::from_request_with_origin(&mut headers, OriginPolicy::Any).unwrap_err(),
            WebSocketUpgradeError::InvalidKey
        );
    }

    #[test]
    fn version_must_be_13() {
        let mut request = request(
            Version::HTTP_11,
            Method::GET,
            &[
                ("connection", "Upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-version", "12"),
                ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ],
        );
        assert_eq!(
            WebSocketUpgrade::from_request_with_origin(&mut request, OriginPolicy::Any).unwrap_err(),
            WebSocketUpgradeError::UnsupportedVersionHeader
        );
    }

    #[test]
    fn origin_policy_is_exact() {
        let authority = Some("example.com:8000");
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static("http://example.com:8000"));
        assert!(check_origin(&OriginPolicy::SameOrigin, &headers, authority, false).is_ok());
        headers.insert(ORIGIN, HeaderValue::from_static("https://example.com:8000"));
        assert!(check_origin(&OriginPolicy::SameOrigin, &headers, authority, false).is_err());
        headers.insert(ORIGIN, HeaderValue::from_static("http://example.com:8001"));
        assert!(check_origin(&OriginPolicy::SameOrigin, &headers, authority, false).is_err());
        headers.insert(ORIGIN, HeaderValue::from_static("null"));
        assert!(check_origin(&OriginPolicy::SameOrigin, &headers, authority, false).is_err());
    }

    #[test]
    fn missing_origin_is_allowed() {
        assert!(check_origin(&OriginPolicy::SameOrigin, &HeaderMap::new(), Some("example.com"), false).is_ok());
    }

    #[test]
    fn subprotocol_tokens_are_validated() {
        let mut headers = HeaderMap::new();
        headers.insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("chat, super chat"));
        assert!(parse_subprotocols(&headers).is_err());
        headers.insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("chat, chat.v2"));
        assert_eq!(parse_subprotocols(&headers).unwrap().len(), 2);
    }

    #[test]
    fn connection_tokens_are_split() {
        let mut headers = HeaderMap::new();
        headers.insert(CONNECTION, HeaderValue::from_static("keep-alive, Upgrade"));
        assert!(header_contains_token(&headers, "connection", "upgrade"));
        assert!(!header_contains_token(&headers, "connection", "close"));
    }

    #[test]
    fn select_protocol_requires_an_offer() {
        let mut request = request(
            Version::HTTP_11,
            Method::GET,
            &[
                ("connection", "Upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
                ("sec-websocket-protocol", "chat.v1"),
            ],
        );
        let upgrade = WebSocketUpgrade::from_request_with_origin(&mut request, OriginPolicy::Any).unwrap();
        assert_eq!(
            upgrade.clone().select_protocol("other").unwrap_err(),
            WebSocketUpgradeError::InvalidSubprotocol
        );
        assert_eq!(upgrade.select_protocol("chat.v1").unwrap().selected_protocol(), Some("chat.v1"));
    }

    #[test]
    fn allow_list_is_exact() {
        let policy = OriginPolicy::allow_list(["https://app.example.com", "https://admin.example.com:8443"]);
        let authority = Some("app.example.com");
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static("https://app.example.com"));
        assert!(check_origin(&policy, &headers, authority, true).is_ok());
        headers.insert(ORIGIN, HeaderValue::from_static("https://app.example.com:444"));
        assert!(check_origin(&policy, &headers, authority, true).is_err());
        headers.insert(ORIGIN, HeaderValue::from_static("http://app.example.com"));
        assert!(check_origin(&policy, &headers, authority, true).is_err());
        headers.insert(ORIGIN, HeaderValue::from_static("https://admin.example.com:8443"));
        assert!(check_origin(&policy, &headers, authority, true).is_ok());
        headers.insert(ORIGIN, HeaderValue::from_static("null"));
        assert!(check_origin(&policy, &headers, authority, true).is_err());
    }

    #[test]
    fn error_statuses_are_rfc_6455_compatible() {
        assert_eq!(
            WebSocketUpgradeError::UnsupportedVersionHeader.status(),
            StatusCode::UPGRADE_REQUIRED
        );
        assert_eq!(
            WebSocketUpgradeError::UnsupportedMethod.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(WebSocketUpgradeError::OriginForbidden.status(), StatusCode::FORBIDDEN);
        assert_eq!(WebSocketUpgradeError::InvalidKey.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn server_defaults_are_bounded() {
        let config = WebSocketConfig::server();
        assert_eq!(config.max_message_size, 16 * 1024 * 1024);
        assert_eq!(config.max_frame_size, 16 * 1024 * 1024);
        assert_eq!(config.write_frame_size, 16 * 1024);
    }

    #[test]
    fn http1_upgrade_requires_offer() {
        let mut request = Request::builder()
            .method(Method::GET)
            .uri("/chat")
            .body(Bytes::new())
            .unwrap();
        request
            .headers_mut()
            .insert(HOST, HeaderValue::from_static("example.com"));
        assert_eq!(
            WebSocketUpgrade::from_request_with_origin(&mut request, OriginPolicy::Any).unwrap_err(),
            WebSocketUpgradeError::Disabled
        );
    }
}
