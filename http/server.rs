//! An async HTTP/1.1, HTTP/2, and HTTP/3 server.
//!
//! [`HttpServer`] serves HTTP/1.1 and HTTP/2 over TCP or Unix sockets.
//! `Http3Server` serves HTTP/3 over QUIC. Both take their handler and
//! configuration at construction and run with `serve`:
//!
//! ```no_run
//! use http::server::{HttpServer, HttpServerConfig, Router};
//! use http::{Request, Response};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! async fn hello(_request: Request) -> Result<Response, Response> {
//!     Ok(Response::from_text("hello"))
//! }
//!
//! let app = Router::new().get("/", hello);
//! let address: std::net::SocketAddr = "127.0.0.1:8080".parse()?;
//!
//! HttpServer::new(app, HttpServerConfig::default())
//!     .shutdown(async {
//!         tokio::signal::ctrl_c().await.expect("ctrl-c handler");
//!     })
//!     .serve(address)
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Configuration
//!
//! [`HttpServerConfig`] and [`Http3ServerConfig`] are plain structs with
//! `Default` implementations, so only the fields that differ need to be set:
//!
//! ```no_run
//! # use http::server::{HttpServer, HttpServerConfig, Router};
//! # use http::Response;
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! # let tls = unreachable!();
//! let server = HttpServer::new(
//!     Router::new(),
//!     HttpServerConfig {
//!         tls: Some(tls),
//!         ..Default::default()
//!     },
//! );
//! # let _ = server;
//! # Ok(())
//! # }
//! ```
//!
//! `HttpServerConfig::default()` enables HTTP/1.1 and HTTP/2 without TLS:
//! plaintext connections use HTTP/1.1 or prior-knowledge h2c. Set `http2` to
//! `None` for an HTTP/1.1-only server, or `http1` to `None` for an h2c-only
//! server. TLS connections negotiate HTTP/2 and HTTP/1.1 with ALPN.
//!
//! # Graceful shutdown
//!
//! [`HttpServer::shutdown`] and `Http3Server::shutdown` install a future that
//! triggers a graceful stop. When it resolves, the server stops accepting
//! connections, asks active connections to drain, waits up to
//! [`HttpServerConfig::shutdown_timeout`], and then aborts the remainder.
//! `serve` returns after the drain. Without a shutdown future, the server runs
//! until the `serve` future is dropped or its task is aborted; dropping it
//! closes the listener and aborts connection tasks.
//!
//! Multiple servers can share one shutdown signal:
//!
//! ```no_run
//! # #[cfg(all(feature = "http3", not(target_arch = "wasm32")))] {
//! use http::server::{Http3Server, Http3ServerConfig, HttpServer, HttpServerConfig, Router};
//! use http::{Request, Response};
//! use tokio::sync::watch;
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! # async fn hello(_request: Request) -> Result<Response, Response> {
//! #     Ok(Response::from_text("hello"))
//! # }
//! let app = Router::new().get("/", hello);
//! let (shutdown_tx, shutdown_rx) = watch::channel(false);
//!
//! // In another task: wait for SIGINT/SIGTERM, then send `true`.
//! let http_shutdown = {
//!     let mut rx = shutdown_rx.clone();
//!     async move {
//!         let _ = rx.changed().await;
//!     }
//! };
//! let h3_shutdown = {
//!     let mut rx = shutdown_rx.clone();
//!     async move {
//!         let _ = rx.changed().await;
//!     }
//! };
//!
//! let tcp = tokio::net::TcpListener::bind("127.0.0.1:8443").await?;
//! let udp = std::net::UdpSocket::bind("127.0.0.1:8443")?;
//! # let tls = unreachable!();
//! # let quic_tls = unreachable!();
//!
//! let http = HttpServer::new(
//!     app.clone(),
//!     HttpServerConfig {
//!         tls: Some(tls),
//!         ..Default::default()
//!     },
//! )
//! .shutdown(http_shutdown);
//! let h3 = Http3Server::new(
//!     app,
//!     Http3ServerConfig {
//!         tls: Some(quic_tls),
//!         ..Default::default()
//!     },
//! )
//! .shutdown(h3_shutdown);
//!
//! tokio::join!(http.serve(tcp), h3.serve(udp));
//! let _ = shutdown_tx;
//! # Ok(())
//! # }
//! # }
//! ```
//!
//! # Dynamic ports
//!
//! `serve` binds the listener and runs until shutdown, so the selected port is
//! not exposed by the server itself. For port `0`, pre-bind the listener and
//! pass it to `serve`; the address is available from `local_addr`:
//!
//! ```no_run
//! # use http::server::{HttpServer, HttpServerConfig, Router};
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
//! let address = listener.local_addr()?;
//! println!("listening on {address}");
//! HttpServer::new(Router::new(), HttpServerConfig::default())
//!     .serve(listener)
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # WebSockets
//!
//! With the `websocket` feature, enabling [`HttpServerConfig::websocket`]
//! accepts `Upgrade: websocket` on HTTP/1.1 and extended `CONNECT` (RFC 8441
//! and RFC 9220) on HTTP/2 and HTTP/3 automatically. A route opts in by
//! returning a [`WebSocketUpgrade`] response:
//!
//! ```no_run
//! # #[cfg(all(feature = "websocket", not(target_arch = "wasm32")))] {
//! use http::{Request, Response, server::{Router, websocket::{ServerWebSocket, WebSocketUpgrade}}};
//!
//! async fn chat(mut request: Request) -> Result<Response, Response> {
//!     let upgrade = WebSocketUpgrade::from_request(&mut request)?;
//!     Ok(upgrade.on_upgrade(|mut socket: ServerWebSocket| async move {
//!         while let Ok(message) = socket.receive().await {
//!             if socket.send(message).await.is_err() {
//!                 break;
//!             }
//!         }
//!     }))
//! }
//!
//! let app = Router::new().websocket("/chat", chat);
//! # let _ = app;
//! # }
//! ```
//!
//! `Origin` is validated with
//! [`OriginPolicy::SameOrigin`](websocket::OriginPolicy) by default. Upgrade
//! requests that carry a body are rejected, a non-`101` response to an upgrade
//! attempt closes the connection, and `permessage-deflate` is never selected.
//!
//! # Body handling
//!
//! Request bodies are streamed to the handler through
//! [`RequestBody`](crate::RequestBody); `max_body_bytes` is enforced as the
//! body is consumed. A handler that drops the body early cancels only that
//! request: HTTP/2 resets the stream, HTTP/3 stops and resets it, and HTTP/1.1
//! closes the connection after writing the response. `Request::bytes()`
//! collects the stream under the configured limit when a handler wants the
//! whole body.
//!
//! Response bodies are streamed as well: HTTP/1.1 uses chunked encoding,
//! HTTP/2 applies stream and connection flow control, and HTTP/3 writes DATA
//! frames directly to the request stream.
//!
//! By default `max_connections` is `32_000`, `max_connections_per_ip` is `0`
//! (unlimited), `max_body_bytes` is 256 MiB, and `max_response_body_bytes` is
//! `0` (unlimited). A limit of `0` disables that limit. With the `websocket`
//! feature, `websocket` defaults to `Some(..)`: upgrades are accepted on every
//! enabled HTTP version, each connection may reassemble 16 MiB messages, and
//! the server buffers at most 64 MiB of partial messages across all
//! connections.
//!
//! HTTP/2 is enabled by default. TLS connections negotiate it with ALPN;
//! plaintext connections use prior knowledge (h2c). `Upgrade: h2c` is never
//! used. HTTP/3 always requires TLS. `Alt-Svc` is an explicit header value set
//! with [`HttpServerConfig::alt_svc`] or with application middleware.
//! [`HttpServerConfig::default_headers`] are added to every response, including
//! protocol-generated errors.
//!
//! # Security defaults
//!
//! HTTP/1.1 framing is strict: `Transfer-Encoding` with `Content-Length`,
//! duplicate framing fields, bare LF, folded headers, GET/HEAD bodies, and
//! ambiguous request targets are rejected. HTTP/2 enforces decoded header-list,
//! stream, reset, empty-DATA, CONTINUATION-frame, and cheap-frame limits, and
//! backpressures handlers when a peer is not reading. HTTP/3 uses the QPACK
//! static table only (dynamic-table capacity and blocked streams are zero),
//! disables server push, and rejects 0-RTT configurations.

#[allow(clippy::module_inception)]
mod config;
mod date;
mod error;
mod handler;
mod http1;
mod http2;
#[cfg(feature = "http3")]
mod http3;
mod listener;
mod router;
#[cfg(feature = "websocket")]
pub mod websocket;

pub use config::{Http1Config, Http2Config, Http3Config, HttpServer, HttpServerConfig, TlsConfigProvider};
#[cfg(feature = "http3")]
pub use config::{Http3Server, Http3ServerConfig};
pub use error::Error;
pub use handler::{BoxFuture, BoxedHandler, Handler, IntoHandler, Middleware, Next};
pub use listener::{Connection, ConnectionMeta, HttpListener, IntoHttpListener, StreamListener};
#[cfg(feature = "http3")]
pub use listener::{Http3Listener, IntoHttp3Listener};
pub use router::Router;
#[cfg(feature = "websocket")]
pub use websocket::{
    OriginPolicy, ServerWebSocket, WebSocketHandler, WebSocketServerConfig, WebSocketUpgrade, WebSocketUpgradeError,
};

pub use crate::{
    Request, Response,
    request_context::{ConnectionContext, LocalAddr, PeerAddr, RequestLimits, ServerContext, TlsInfo},
};
