//! A small async HTTP/1.1, HTTP/2, HTTP/3, and WebSocket client and server.
//!
//! `http` owns its TCP, TLS, HTTP/1.1, HTTP/2, and HTTP/3 stacks, including
//! the HTTP message, header, and request-target types. It has no `reqwest`,
//! `hyper`, `hyper-util`, `tower`, `http`, or platform certificate verifier
//! dependencies. DNS is provided by the optional [`dns`](https://docs.rs/dns)
//! feature, TLS always uses the stdx [`crypto_rustls`] provider, HTTP/3 runs on
//! the in-tree QUIC transport, and the connection pool is implemented in this crate.
//!
//! The low-level protocol codecs are public in [`http1`], [`http2`], and
//! [`http3`] for packages that need frame or message codecs without the
//! high-level client.
//!
//! The `server` feature (enabled by default) adds [`server::HttpServer`] for
//! HTTP/1.1 and HTTP/2 over TCP, [`server::Http3Server`] for HTTP/3 over QUIC,
//! a [`server::Router`], handlers, and middleware. `Alt-Svc` is an explicit
//! header value set with [`server::HttpServerConfig::alt_svc`] or with
//! middleware.
//!
//! # Example
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use http::{Client, Method, Request};
//!
//! # async fn run() -> Result<(), http::Error> {
//! let client = Client::new()
//!     .base_url("https://api.example.com")
//!     .timeout(Duration::from_secs(30))
//!     .build()?;
//!
//! let response = client
//!     .send(Request::new(Method::GET, "/v1/things")?)
//!     .await?;
//! let body = response.bytes().await?;
//! # let _ = body;
//! # Ok(())
//! # }
//! ```
//!
//! [`Client::default`] builds a default client without any configuration:
//!
//! ```no_run
//! let client = http::Client::default();
//! ```
//!
//! # Server
//!
//! ```no_run
//! # #[cfg(all(feature = "server", not(target_arch = "wasm32")))] {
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
//! HttpServer::new(app, HttpServerConfig::default())
//!     .shutdown(async {
//!         tokio::signal::ctrl_c().await.expect("ctrl-c handler");
//!     })
//!     .serve(address)
//!     .await?;
//! # Ok(())
//! # }
//! # }
//! ```
//!
//! # WebSockets
//!
//! The `websocket` feature (enabled by default) adds a client **and server**
//! WebSocket implementation. Build a [`WebSocketRequest`], then connect it with
//! [`Client::websocket`]:
//!
//! ```no_run
//! # #[cfg(feature = "websocket")] {
//! use http::{CloseCode, Client, Message, WebSocketRequest};
//!
//! # async fn run() -> Result<(), http::Error> {
//! let client = Client::default();
//! let mut ws = client
//!     .websocket(
//!         WebSocketRequest::new("wss://example.com/chat")
//!             .subprotocol("chat.v1")
//!             .header("authorization", "Bearer token"),
//!     )
//!     .await?;
//!
//! ws.send_text("hello").await.map_err(http::Error::WebSocket)?;
//! let message: Message = ws.receive().await.map_err(http::Error::WebSocket)?;
//! # let _ = message;
//! ws.close(CloseCode::NORMAL, "bye")
//!     .await
//!     .map_err(http::Error::WebSocket)?;
//! # Ok(())
//! # }
//! # }
//! ```
//!
//! WebSocket connections are dedicated: they use the client's DNS, TLS,
//! default headers, and timeouts, and are not returned to the HTTP connection
//! pool. HTTP/1.1 uses RFC 6455, HTTP/2 uses the RFC 8441 extended `CONNECT`
//! handshake by default, and HTTP/3 uses RFC 9220 when the origin advertises
//! it (`Alt-Svc` or an HTTPS DNS record) or a connection is already pooled.
//! [`WebSocketRequest::http3`] forces or disables that choice per socket;
//! `Auto` falls back to HTTP/2 or HTTP/1.1 when the server does not enable
//! extended `CONNECT` (including a `501` response). Redirects are never
//! followed, `permessage-deflate` is not supported, and every handshake
//! response is validated strictly.
//!
//! Servers opt in per route with
//! [`server::WebSocketUpgrade`](server::websocket::WebSocketUpgrade). The same
//! handler serves HTTP/1.1, HTTP/2 (RFC 8441) and HTTP/3 (RFC 9220):
//!
//! ```no_run
//! # #[cfg(all(feature = "server", feature = "websocket", not(target_arch = "wasm32")))] {
//! use http::{Request, Response, server::{HttpServer, HttpServerConfig, Router, websocket::{ServerWebSocket, WebSocketUpgrade}}};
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
//! # let _ = (app, HttpServerConfig::default);
//! # }
//! ```
//!
//! Server frames are never masked, unmasked client frames are a protocol
//! error, message and fragment sizes are bounded, and an optional server-wide
//! byte budget caps reassembly across every connection. `Origin` is checked
//! with [`server::OriginPolicy::SameOrigin`](server::websocket::OriginPolicy)
//! by default and can be changed per handler. `permessage-deflate` is never
//! negotiated on either side.
//!
//! # HTTP/3
//!
//! The `http3` feature (enabled by default) adds client-side HTTP/3 over QUIC.
//! It is selected transparently by [`Client::send`] and can be controlled per
//! request with [`Request::http3`]:
//!
//! ```no_run
//! # #[cfg(all(feature = "http3", not(target_arch = "wasm32")))] {
//! use http::{Client, Http3, Method, Request};
//!
//! # async fn run() -> Result<(), http::Error> {
//! let client = Client::new().http3(Http3::Auto).build()?;
//! let response = client
//!     .send(Request::new(Method::GET, "https://example.com/")?.http3(Http3::Required))
//!     .await?;
//! # let _ = response;
//! # Ok(())
//! # }
//! # }
//! ```
//!
//! HTTP/3 is discovered from HTTPS DNS records ([RFC 9460]) and `Alt-Svc`
//! ([RFC 7838]). When an origin advertises the `h3` ALPN, QUIC is started
//! first and TCP is started after a short head start. Without a discovery
//! hint, the client optimistically races QUIC against TCP and prefers QUIC if
//! it completes within a short grace period after TCP. The next request to an
//! origin that advertised `Alt-Svc` uses HTTP/3 directly.
//!
//! Client WebSocket connections use RFC 9220 over HTTP/3 when the origin
//! advertises it or a connection is already pooled, or when
//! [`WebSocketRequest::http3`] requires it. HTTP/3 is never used for `http`
//! URLs or when the feature is disabled. Servers accept RFC 9220 WebSockets
//! over HTTP/3. HTTP/3 connections are dedicated per origin, are never coalesced
//! across origins, and count against
//! [`ClientBuilder::max_connections_per_host`].
//!
//! `Alt-Svc` is trusted only from HTTPS responses and is cached in memory (it
//! is never persisted to disk). Alternatives are validated for the origin and
//! for privileged/unprivileged port changes. 0-RTT, connection coalescing,
//! server push, HTTP datagrams/WebTransport are not supported.
//!
//! [RFC 9460]: https://www.rfc-editor.org/rfc/rfc9460
//! [RFC 7838]: https://www.rfc-editor.org/rfc/rfc7838
//!
//! # Behavior
//!
//! - [`ClientBuilder::unix_socket`] sends requests over a Unix domain socket.
//!   It disables DNS, TCP, TLS, HTTP/2, and HTTP/3; URLs must use `http`.
//! - The `dns` feature (enabled by default) supplies a resolver that returns
//!   all A/AAAA records and supports UDP, TCP, and DNS-over-HTTPS. The client
//!   shuffles them, keeps at most 16, and races them with a 250 ms
//!   happy-eyeballs stagger. A custom resolver can be installed with
//!   [`ClientBuilder::dns_resolver`]; a DNS-over-HTTPS server can be selected
//!   with `ClientBuilder::doh`.
//! - TLS is TLS 1.3 only, using the in-tree [`crypto_rustls`] provider and the
//!   Mozilla roots from [`webpki_roots`]. Additional roots can be supplied with
//!   [`ClientBuilder::add_root_certificate`].
//! - The default features enable DNS, HTTP/2, HTTP/3, and reading the operating
//!   system DNS configuration. Use `default-features = false` for an
//!   HTTP/1.1-only client with an explicit DNS resolver or no resolver at all.
//! - `headers_timeout` starts after the request body has been handed to the
//!   protocol encoder, matching Go's `ResponseHeaderTimeout` semantics. A
//!   separate `write_timeout` (five minutes by default) bounds a request that
//!   a peer refuses to accept via stream or flow-control credit, including
//!   HTTP/3 streams that are never granted credit.
//! - Request framing headers are normalized by default. Per-request
//!   [`FramingPolicy::Verbatim`] preserves the caller's framing headers for
//!   server-correctness testing and disables reuse, retries, and redirects.
//!   [`Client::send_raw_http1`] goes further and writes arbitrary bytes over a
//!   fresh HTTP/1.1 connection, for requests that the typed builder cannot
//!   represent. [`testing::RawHttp1Connection`] exposes the same connection as
//!   an incremental read/write object.
//! - Peer close reasons are stored as [`CloseReason`]. `Display` and
//!   [`CloseReason::escaped`] escape control characters, while
//!   [`CloseReason::as_str`] returns the raw text. WebSocket text payloads use a
//!   `Text` type that validates UTF-8 once and can share the receive buffer.
//! - Request bodies are replayable bytes or single-use streams. Streaming
//!   requests use chunked HTTP/1.1 framing or HTTP/2/HTTP/3 DATA frames, are
//!   never retried automatically, and fail with
//!   [`Error::NonReplayableBodyRedirect`] if a redirect requires replaying the
//!   body. The optional `json` feature adds `Request::json` and `Response::json`.
//! - [`Response::bytes`] and [`Response::text`] are unbounded unless
//!   [`ClientBuilder::max_response_body_size`] or the per-call `*_with_limit`
//!   methods are used.
//! - Idle connections are pooled per host. The default limits are 512 total
//!   connections per host, 64 idle connections per host, and 512 idle
//!   connections across all hosts.
//! - WebSocket connections are dedicated and prefer HTTP/3 when the origin
//!   advertises it or a connection is pooled. Every client frame is masked with
//!   a fresh unpredictable key, server frames are never masked, and message,
//!   frame, and fragment sizes are bounded by [`WebSocketConfig`]. Servers
//!   additionally cap reassembly across all connections with
//!   [`server::WebSocketServerConfig::max_buffered_bytes`](server::websocket::WebSocketServerConfig).
//! - HTTP/3 response header sections are bounded to 64 KiB by default to guard
//!   against QPACK header amplification. A 4096-byte QPACK dynamic table is
//!   enabled by default and can be disabled with
//!   [`ClientBuilder::http3_qpack_max_table_capacity`] (capacity zero).
//!   Responses with a `Content-Length` that disagrees with the DATA frames, or
//!   with connection-specific headers, are rejected.

#![warn(missing_docs)]
#![warn(unreachable_pub)]

mod client;
mod connector;
mod dns;
mod error;
pub mod http1;
pub mod http2;
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
pub mod http3;
mod http_types;
mod huffman;
mod pool;
mod redirect;
mod request;
mod request_context;
mod response;
#[cfg(all(feature = "server", not(target_arch = "wasm32")))]
pub mod server;
pub mod testing;
mod timeout;
#[cfg(feature = "websocket")]
mod websocket;

#[cfg(feature = "dns")]
pub use ::dns::{
    CacheConfig, DohEndpoint, DohNameServer, DohProtocol, DohResponse, DohTransport, IpStrategy, NameServer,
    NameServerProtocol, Resolver, ResolverConfig, ResolverOptions,
};
pub use client::{Client, ClientBuilder};
pub use dns::{DnsResolver, HttpsRecord};
pub use error::{CloseReason, DnsError, Error, TimeoutPhase};
pub use http_types::{
    Extensions, HeaderMap, HeaderName, HeaderValue, InvalidMethod, InvalidStatusCode, InvalidUri, Method, Request,
    Response, StatusCode, Uri, Version, header,
};
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
pub use http3::{
    DEFAULT_HTTP3_GRACE, DEFAULT_HTTP3_IDLE_TIMEOUT, DEFAULT_HTTP3_MAX_CONCURRENT_STREAMS,
    DEFAULT_HTTP3_MAX_FIELD_SECTION_SIZE, DEFAULT_HTTP3_NEGATIVE_BACKOFF, DEFAULT_HTTP3_RACE_DELAY, Http3, Http3Error,
};
pub use redirect::RedirectPolicy;
pub use request::{FramingPolicy, RequestBody};
pub use response::ResponseBody;

/// Generic HTTP message helpers shared by the client and low-level codecs.
pub mod message {
    pub use crate::http_types::{
        Error, Extensions, HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri, Version,
        header::{GetAll, GetAllIter, Iter, Keys, MaxSizeReached, Values},
        request::{Builder as RequestBuilder, Parts as RequestParts},
        response::{Builder as ResponseBuilder, Parts as ResponseParts},
    };
}
pub use rustls::pki_types::CertificateDer;
pub use testing::RawHttp1Connection;
pub use url::Url;
#[cfg(all(feature = "websocket", feature = "http2"))]
pub use websocket::WebSocketHttp2;
#[cfg(feature = "websocket")]
pub use websocket::{
    CloseCode, CloseFrame, DEFAULT_CLOSE_TIMEOUT, DEFAULT_MAX_FRAGMENTS, DEFAULT_MAX_FRAME_SIZE,
    DEFAULT_MAX_MESSAGE_SIZE, DEFAULT_MAX_PENDING_CONTROL_FRAMES, DEFAULT_SERVER_MAX_BUFFERED_BYTES,
    DEFAULT_SERVER_MAX_FRAGMENTS, DEFAULT_SERVER_MAX_FRAME_SIZE, DEFAULT_SERVER_MAX_MESSAGE_SIZE,
    DEFAULT_SERVER_WRITE_FRAME_SIZE, DEFAULT_WRITE_FRAME_SIZE, DEFAULT_WRITE_TIMEOUT, HandshakeError, Message, Text,
    WebSocket, WebSocketConfig, WebSocketError, WebSocketRequest, WebSocketTimeoutPhase,
};

/// Internal entry point used by fuzz targets for the private WebSocket frame
/// parser.
#[cfg(feature = "websocket")]
#[doc(hidden)]
pub fn fuzz_websocket_frame(data: &[u8]) {
    websocket::fuzz_frame(data);
}

/// Internal entry point used by benchmarks.
#[cfg(feature = "websocket")]
#[doc(hidden)]
pub fn bench_websocket_mask(data: &mut [u8], offset: usize) {
    websocket::bench_mask(data, offset);
}

/// Internal entry point used by benchmarks.
#[cfg(feature = "websocket")]
#[doc(hidden)]
pub fn bench_websocket_parse_header(data: &[u8], max: usize) {
    websocket::bench_parse_header(data, max);
}
