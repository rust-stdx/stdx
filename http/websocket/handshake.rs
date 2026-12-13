//! The WebSocket opening handshake (RFC 6455, RFC 8441, and RFC 9220).

use std::{
    collections::HashSet,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
use std::{future::Future, sync::Arc};

use base64::Alphabet;
use bytes::Bytes;
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
use bytes::BytesMut;
use crypto::{Hasher, sha1::Sha1};
use futures_util::{Stream, StreamExt};
use random::{SystemRng, TryRng};
#[cfg(feature = "http2")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::OwnedSemaphorePermit,
};
use url::Url;

#[cfg(feature = "http2")]
use super::WebSocketHttp2;
use super::{HandshakeError, WebSocket, WebSocketRequest};
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
use crate::http3::{
    Http3,
    client::IncomingBody,
    connection::{H3Conn, H3WebSocket, StreamSlot},
};
use crate::{
    client::Client,
    connector::{Alpn, PoolKey, RawConn, authority_of},
    error::{Error, TimeoutPhase},
    http_types::{
        HeaderMap, HeaderName, HeaderValue, Method, Request as HttpRequest, StatusCode, Uri, Version,
        header::{CONNECTION, HOST, ORIGIN, UPGRADE},
    },
    request::Override,
    timeout::{Deadlines, at},
};

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HANDSHAKE_ERROR_BODY: usize = 64 * 1024;
const MAX_SUBPROTOCOLS: usize = 16;
const MAX_REQUEST_HEADERS: usize = 1024;

pub(crate) async fn connect(client: &Client, request: WebSocketRequest) -> Result<WebSocket, Error> {
    request.config.validate()?;
    validate_subprotocols(&request.subprotocols)?;

    let url = resolve_url(client, &request.url)?;
    validate_url(&url)?;

    let tls = matches!(url.scheme(), "wss" | "https");
    let http_scheme = if tls { "https" } else { "http" };
    let mut mapped = url.clone();
    mapped
        .set_scheme(http_scheme)
        .map_err(|_| Error::WebSocketUrl("unsupported URL scheme".into()))?;
    // `url` preserves malformed percent escapes and some literals that the
    // request-target parser rejects; validate before `deadlines` parses it.
    let _: crate::http_types::Uri = mapped
        .as_str()
        .parse()
        .map_err(|error| Error::InvalidResponse(format!("invalid WebSocket request target: {error}")))?;

    let key = PoolKey::from_url(&mapped)?;
    let ws_url = normalize_ws_url(&url);
    let deadlines = deadlines(client, &mapped, &request);

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    {
        #[cfg(feature = "http2")]
        if request.http3 == Http3::Required && request.http2 == WebSocketHttp2::Required {
            return Err(Error::WebSocketUrl("cannot require both HTTP/2 and HTTP/3 WebSockets".into()));
        }

        let http3_required = request.http3 == Http3::Required;
        if http3_required && !tls {
            return Err(Error::WebSocketUrl("HTTP/3 WebSockets require a wss:// or https:// URL".into()));
        }
        if http3_required && (client.http3_mode() == Http3::Disabled || client.http3_pool().is_none()) {
            return Err(Error::Http3(crate::Http3Error::Unsupported));
        }

        #[cfg(feature = "http2")]
        let http2_required = request.http2 == WebSocketHttp2::Required;
        #[cfg(not(feature = "http2"))]
        let http2_required = false;

        let mut eligible =
            !http2_required && tls && client.http3_mode() != Http3::Disabled && request.http3 != Http3::Disabled;
        if eligible && http3_required {
            eligible = client.http3_pool().is_some();
        } else if eligible {
            eligible = client.http3_mode() == Http3::Required;
            if !eligible && let Some(pool) = client.http3_pool() {
                // A live connection is always usable; a fresh attempt on an
                // advertised origin is skipped while HTTP/3 is in backoff.
                eligible = pool.has_live_connection(&mapped)
                    || (!pool.in_backoff(&mapped) && pool.advertised(&mapped, &deadlines).await);
            }
        }

        if eligible {
            match connect_h3(client, &request, &mapped, &ws_url, deadlines).await {
                Ok(websocket) => return Ok(websocket),
                Err(error) if request.http3 == Http3::Auto && should_fallback_h3(&error) => {
                    // A server that simply lacks extended CONNECT is not a
                    // connection failure: keep HTTP/3 for ordinary requests.
                    if is_connection_failure_h3(&error)
                        && let Some(pool) = client.http3_pool()
                    {
                        pool.suppress_origin(&mapped);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    #[cfg(feature = "http2")]
    {
        let mode = request.http2;
        if tls && mode != WebSocketHttp2::Disabled {
            let alpn = match mode {
                WebSocketHttp2::Auto => Alpn::Http2OrHttp1,
                WebSocketHttp2::Required => Alpn::Http2,
                WebSocketHttp2::Disabled => unreachable!(),
            };

            match connect_once(client, &request, &key, &mapped, &ws_url, deadlines, alpn).await {
                Ok(websocket) => return Ok(websocket),
                Err(error) if mode == WebSocketHttp2::Auto && should_fallback(&error) => {}
                Err(error) => return Err(error),
            }
        } else if !tls && mode == WebSocketHttp2::Required {
            return Err(Error::WebSocketUrl("HTTP/2 WebSockets require a wss:// or https:// URL".into()));
        }
    }

    connect_once(client, &request, &key, &mapped, &ws_url, deadlines, Alpn::Http1).await
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
async fn connect_h3(
    client: &Client,
    request: &WebSocketRequest,
    mapped: &Url,
    ws_url: &Url,
    deadlines: Deadlines,
) -> Result<WebSocket, Error> {
    let pool = client
        .http3_pool()
        .ok_or(Error::Http3(crate::Http3Error::Unsupported))?;
    let connection = pool.connect(mapped, &deadlines).await?;
    let authority = authority_of(mapped);
    let headers = build_headers(client, request, &authority, true, "")?;
    let H3WebSocket {
        parts,
        body,
        mut send,
        conn,
        slot,
    } = pool.open_websocket(connection, mapped, &headers, &deadlines).await?;

    let status = parts.status;
    if !status.is_success() {
        let body = read_body_capped(body, deadlines.read).await;
        let _ = send.reset(crate::http3::H3_REQUEST_CANCELLED);
        return Err(HandshakeError::response(
            status,
            parts.headers.clone(),
            body,
            format!("unexpected handshake status {status}"),
        )
        .into());
    }
    if parts.headers.contains_key("sec-websocket-accept")
        || parts.headers.contains_key("sec-websocket-key")
        || parts.headers.contains_key("sec-websocket-extensions")
        || parts.headers.contains_key(crate::http_types::header::CONTENT_LENGTH)
        || parts.headers.contains_key(crate::http_types::header::TRANSFER_ENCODING)
    {
        let _ = send.reset(crate::http3::H3_REQUEST_CANCELLED);
        return Err(HandshakeError::response(
            status,
            parts.headers.clone(),
            Bytes::new(),
            "invalid extended CONNECT response",
        )
        .into());
    }
    let subprotocol = match validate_response_subprotocol(&parts, &request.subprotocols) {
        Ok(subprotocol) => subprotocol,
        Err(error) => {
            let _ = send.reset(crate::http3::H3_REQUEST_CANCELLED);
            return Err(error.into());
        }
    };
    let response_headers = parts.headers.clone();
    client.observe_alt_svc(mapped, &response_headers);
    let io = H3Io::new(send, body, conn, slot);
    Ok(WebSocket::new(
        Box::new(io),
        ws_url.clone(),
        Version::HTTP_3,
        subprotocol,
        response_headers,
        request.config,
        None,
        #[cfg(feature = "http2")]
        None,
    ))
}

/// Returns `true` when an HTTP/3 error means the connection itself failed.
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
fn is_connection_failure_h3(error: &Error) -> bool {
    matches!(
        error,
        Error::Http3(
            crate::Http3Error::Connect(_)
                | crate::Http3Error::Handshake(_)
                | crate::Http3Error::NoSupportedProtocol
                | crate::Http3Error::ConnectionClosed { .. }
                | crate::Http3Error::GoAway
                | crate::Http3Error::Io(_),
        )
    )
}

/// Returns `true` when an `Auto` HTTP/3 WebSocket may be retried over TCP.
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
fn should_fallback_h3(error: &Error) -> bool {
    match error {
        Error::Http3(
            crate::Http3Error::Connect(_)
            | crate::Http3Error::Handshake(_)
            | crate::Http3Error::NoSupportedProtocol
            | crate::Http3Error::ConnectionClosed {
                ..
            }
            | crate::Http3Error::GoAway
            | crate::Http3Error::ExtendedConnectNotSupported
            | crate::Http3Error::Io(_),
        ) => true,
        Error::WebSocketHandshake(handshake) => handshake.status() == Some(StatusCode::NOT_IMPLEMENTED),
        _ => false,
    }
}

async fn connect_once(
    client: &Client,
    request: &WebSocketRequest,
    key: &PoolKey,
    mapped: &Url,
    ws_url: &Url,
    deadlines: Deadlines,
    alpn: Alpn,
) -> Result<WebSocket, Error> {
    let (raw, permit) = client.pool().connect_dedicated(key, &deadlines, alpn).await?;
    let ws_key = generate_key();
    let authority = authority_of(mapped);

    match raw {
        RawConn::Http1 {
            sender,
        } => {
            let headers = build_headers(client, request, &authority, false, &ws_key)?;
            handshake_h1(
                client, request, mapped, ws_url, headers, deadlines, sender, permit, &ws_key, &authority,
            )
            .await
        }
        #[cfg(feature = "http2")]
        RawConn::Http2 {
            sender,
        } => {
            let headers = build_headers(client, request, &authority, true, &ws_key)?;
            handshake_h2(client, request, mapped, ws_url, headers, deadlines, sender, permit, &authority).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handshake_h1(
    client: &Client,
    request: &WebSocketRequest,
    mapped: &Url,
    ws_url: &Url,
    headers: HeaderMap,
    deadlines: Deadlines,
    sender: crate::http1::SendRequest,
    permit: OwnedSemaphorePermit,
    ws_key: &str,
    authority: &str,
) -> Result<WebSocket, Error> {
    let _ = client;
    let uri: Uri = crate::http_types::uri::parse_path_and_query(&path_and_query(mapped), false)
        .map_err(|error| Error::InvalidResponse(format!("invalid request URI: {error}")))?;
    let mut http_request = HttpRequest::builder().method(Method::GET).uri(uri).body(Bytes::new())?;
    *http_request.headers_mut() = headers;
    let done = std::sync::Arc::new(tokio::sync::Notify::new());

    let mut sender = sender;
    let mut response = {
        let future = async {
            sender
                .send_request_with(
                    http_request,
                    crate::http1::RequestFraming::Normalize,
                    false,
                    authority,
                    done.clone(),
                )
                .await
                .map_err(Error::Http1)
        };
        client.await_headers(future, done.clone(), &deadlines).await?
    };

    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Err(read_handshake_error_h1(response, deadlines).await.into());
    }

    let subprotocol = validate_h1_response(&response.parts, ws_key, &request.subprotocols)?;
    let version = response.version();
    let response_headers = response.headers().clone();
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    client.observe_alt_svc(mapped, &response_headers);
    let upgrade = response
        .parts
        .extensions
        .remove::<crate::http1::Upgrade>()
        .ok_or_else(|| Error::WebSocketUrl("missing HTTP upgrade handoff".into()))?;
    drop(response.into_body());

    let upgraded = at(deadlines.total, TimeoutPhase::Total, upgrade.await_upgrade()).await??;
    drop(sender);

    Ok(WebSocket::new(
        Box::new(UpgradedIo {
            prefix: upgraded.buffer,
            io: upgraded.io,
        }),
        ws_url.clone(),
        version,
        subprotocol,
        response_headers,
        request.config,
        Some(permit),
        #[cfg(feature = "http2")]
        None,
    ))
}

/// Combines bytes already read after a `101` response with the upgraded socket.
struct UpgradedIo {
    prefix: bytes::BytesMut,
    io: Box<dyn crate::http1::conn::ReadWrite + Unpin>,
}

impl AsyncRead for UpgradedIo {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let take = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..take]);
            let _ = self.prefix.split_to(take);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for UpgradedIo {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

#[cfg(feature = "http2")]
#[allow(clippy::too_many_arguments)]
async fn handshake_h2(
    client: &Client,
    request: &WebSocketRequest,
    mapped: &Url,
    ws_url: &Url,
    headers: HeaderMap,
    deadlines: Deadlines,
    sender: crate::http2::SendRequest,
    permit: OwnedSemaphorePermit,
    authority: &str,
) -> Result<WebSocket, Error> {
    let _ = client;
    let uri: Uri = crate::http_types::uri::parse_path_and_query(&path_and_query(mapped), false)
        .map_err(|error| Error::InvalidResponse(format!("invalid request URI: {error}")))?;
    let mut http_request = HttpRequest::builder()
        .method(Method::CONNECT)
        .uri(uri)
        .body(Bytes::new())?;
    *http_request.headers_mut() = headers;
    let body_done = std::sync::Arc::new(tokio::sync::Notify::new());
    let future = async {
        sender
            .send_request_with_options(
                http_request,
                "https",
                authority,
                body_done.clone(),
                Some("websocket".to_owned()),
                true,
            )
            .await
            .map_err(Error::Http2)
    };
    let headers_deadline = deadlines.phase(deadlines.headers);
    let total_deadline = deadlines.total;
    let headers_timer = async {
        match headers_deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending::<()>().await,
        }
    };
    let total_timer = async {
        match total_deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending::<()>().await,
        }
    };
    let (response, stream_id) = tokio::select! {
        result = future => result?,
        _ = headers_timer => return Err(Error::Timeout { phase: TimeoutPhase::Headers }),
        _ = total_timer => return Err(Error::Timeout { phase: TimeoutPhase::Total }),
    };

    if response.status() != StatusCode::OK {
        return Err(read_handshake_error_h2(response, deadlines).await.into());
    }

    let subprotocol = validate_h2_response(&response.parts, &request.subprotocols)?;
    let version = response.version();
    let response_headers = response.headers().clone();
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    client.observe_alt_svc(mapped, &response_headers);
    let body = response.into_body();

    // Bridge the HTTP/2 DATA stream to a duplex I/O object. This keeps the
    // WebSocket layer independent of HTTP/2 flow-control details.
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut read_half, mut write_half) = tokio::io::split(server_io);
    let mut body = body;
    let body_task = tokio::spawn(async move {
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(data) => {
                    if write_half.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = write_half.shutdown().await;
    });
    let write_sender = sender.clone();
    let write_task = tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match read_half.read(&mut buf).await {
                Ok(0) => {
                    let _ = write_sender.send_data(stream_id, Bytes::new(), true).await;
                    break;
                }
                Ok(n) => {
                    if write_sender
                        .send_data(stream_id, Bytes::copy_from_slice(&buf[..n]), false)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => {
                    let _ = write_sender.reset_stream(stream_id, 0x08).await;
                    break;
                }
            }
        }
    });

    Ok(WebSocket::new(
        Box::new(client_io),
        ws_url.clone(),
        version,
        subprotocol,
        response_headers,
        request.config,
        Some(permit),
        #[cfg(feature = "http2")]
        Some(crate::websocket::BridgeGuard::new(vec![body_task, write_task])),
    ))
}

fn build_headers(
    client: &Client,
    request: &WebSocketRequest,
    authority: &str,
    is_h2: bool,
    ws_key: &str,
) -> Result<HeaderMap, Error> {
    let mut headers = HeaderMap::new();

    for (name, value) in client.default_headers() {
        if is_reserved_header(name.as_str()) {
            continue;
        }
        headers
            .try_append(name.clone(), value.clone())
            .map_err(|_| Error::TooManyHeaders {
                limit: MAX_REQUEST_HEADERS,
            })?;
    }

    if request.headers.len() > MAX_REQUEST_HEADERS {
        return Err(Error::TooManyHeaders {
            limit: MAX_REQUEST_HEADERS,
        });
    }
    for (name, value) in &request.headers {
        let name = HeaderName::from_bytes(name.as_bytes())?;
        if is_reserved_header(name.as_str()) {
            return Err(Error::WebSocketUrl(format!(
                "the `{name}` header is set by the WebSocket handshake"
            )));
        }
        headers
            .try_append(name, HeaderValue::from_str(value)?)
            .map_err(|_| Error::TooManyHeaders {
                limit: MAX_REQUEST_HEADERS,
            })?;
    }

    if !is_h2 {
        headers.insert(HOST, HeaderValue::from_str(authority)?);
        headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(HeaderName::from_static("sec-websocket-key"), HeaderValue::from_str(ws_key)?);
    }

    headers.insert(HeaderName::from_static("sec-websocket-version"), HeaderValue::from_static("13"));

    if !request.subprotocols.is_empty() {
        let joined = request.subprotocols.join(", ");
        headers.insert(
            HeaderName::from_static("sec-websocket-protocol"),
            HeaderValue::from_str(&joined)?,
        );
    }

    if let Some(origin) = &request.origin {
        headers.insert(ORIGIN, HeaderValue::from_str(origin)?);
    }

    Ok(headers)
}

fn is_reserved_header(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "upgrade"
            | "content-length"
            | "transfer-encoding"
            | "sec-websocket-key"
            | "sec-websocket-version"
            | "sec-websocket-protocol"
            | "sec-websocket-extensions"
    )
}

fn validate_h1_response(
    response: &crate::http_types::response::Parts,
    ws_key: &str,
    subprotocols: &[String],
) -> Result<Option<String>, HandshakeError> {
    if response.version != Version::HTTP_11 {
        return Err(invalid_response(response, "handshake response was not HTTP/1.1"));
    }

    let headers = &response.headers;
    if !header_contains_token(headers, "upgrade", "websocket") {
        return Err(invalid_response(response, "response is missing `Upgrade: websocket`"));
    }
    if !header_contains_token(headers, "connection", "upgrade") {
        return Err(invalid_response(response, "response is missing `Connection: Upgrade`"));
    }

    let accept: Vec<_> = headers.get_all("sec-websocket-accept").iter().collect();
    if accept.len() != 1 {
        return Err(invalid_response(
            response,
            "response must contain exactly one `Sec-WebSocket-Accept` header",
        ));
    }
    let accept = accept[0]
        .to_str()
        .map_err(|_| invalid_response(response, "invalid `Sec-WebSocket-Accept` value"))?;
    let expected = compute_accept(ws_key);
    if accept != expected {
        return Err(invalid_response(
            response,
            "`Sec-WebSocket-Accept` does not match the request key",
        ));
    }

    if headers.contains_key("sec-websocket-extensions") {
        return Err(invalid_response(
            response,
            "server selected an extension that was not requested",
        ));
    }

    validate_response_subprotocol(response, subprotocols)
}

#[cfg(feature = "http2")]
fn validate_h2_response(
    response: &crate::http_types::response::Parts,
    subprotocols: &[String],
) -> Result<Option<String>, HandshakeError> {
    if response.headers.contains_key("sec-websocket-extensions") {
        return Err(invalid_response(
            response,
            "server selected an extension that was not requested",
        ));
    }
    validate_response_subprotocol(response, subprotocols)
}

fn validate_response_subprotocol(
    response: &crate::http_types::response::Parts,
    requested: &[String],
) -> Result<Option<String>, HandshakeError> {
    let values: Vec<_> = response.headers.get_all("sec-websocket-protocol").iter().collect();

    if values.is_empty() {
        if requested.is_empty() {
            return Ok(None);
        }
        return Err(invalid_response(
            response,
            "server did not select one of the requested subprotocols",
        ));
    }

    if values.len() != 1 {
        return Err(invalid_response(response, "response contains multiple subprotocol headers"));
    }

    let value = values[0]
        .to_str()
        .map_err(|_| invalid_response(response, "invalid subprotocol header"))?;
    let mut tokens = value.split(',').map(str::trim);
    let Some(token) = tokens.next() else {
        return Err(invalid_response(response, "empty subprotocol header"));
    };
    if token.is_empty() {
        return Err(invalid_response(response, "invalid subprotocol header"));
    }
    if let Some(next) = tokens.next() {
        if next.is_empty() {
            return Err(invalid_response(response, "invalid subprotocol header"));
        }
        return Err(invalid_response(response, "server selected more than one subprotocol"));
    }

    if !requested.iter().any(|requested| requested == token) {
        return Err(invalid_response(
            response,
            "server selected a subprotocol that was not requested",
        ));
    }

    Ok(Some(token.to_owned()))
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

fn invalid_response(response: &crate::http_types::response::Parts, reason: impl Into<String>) -> HandshakeError {
    HandshakeError::response(response.status, response.headers.clone(), Bytes::new(), reason)
}

async fn read_handshake_error_h1(response: crate::http1::IncomingResponse, deadlines: Deadlines) -> HandshakeError {
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().map(|chunk| chunk.map_err(Error::Http1));
    let body = read_body_capped(body, deadlines.read).await;
    HandshakeError::response(status, headers, body, format!("unexpected handshake status {status}"))
}

#[cfg(feature = "http2")]
async fn read_handshake_error_h2(response: crate::http2::IncomingResponse, deadlines: Deadlines) -> HandshakeError {
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().map(|chunk| chunk.map_err(Error::Http2));
    let body = read_body_capped(body, deadlines.read).await;
    HandshakeError::response(status, headers, body, format!("unexpected handshake status {status}"))
}

async fn read_body_capped<S>(body: S, timeout: Option<Duration>) -> Bytes
where
    S: Stream<Item = Result<Bytes, Error>>,
{
    let read = async {
        tokio::pin!(body);
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await {
            let Ok(data) = chunk else {
                break;
            };
            let remaining = MAX_HANDSHAKE_ERROR_BODY.saturating_sub(out.len());
            if data.len() >= remaining {
                out.extend_from_slice(&data[..remaining]);
                break;
            }
            out.extend_from_slice(&data);
        }
        Bytes::from(out)
    };

    let timeout = timeout.unwrap_or(Duration::from_secs(5));
    tokio::time::timeout(timeout, read).await.unwrap_or_default()
}

fn resolve_url(client: &Client, raw: &str) -> Result<Url, Error> {
    match Url::parse(raw) {
        Ok(url) => Ok(url),
        Err(_) => match client.base_url() {
            Some(base) => Ok(base.join(raw)?),
            None => Err(Error::InvalidUrl(url::ParseError::RelativeUrlWithoutBase)),
        },
    }
}

fn validate_url(url: &Url) -> Result<(), Error> {
    match url.scheme() {
        "ws" | "wss" | "http" | "https" => {}
        other => return Err(Error::UnsupportedScheme(other.to_string())),
    }

    if url.fragment().is_some() {
        return Err(Error::WebSocketUrl("WebSocket URLs must not contain a fragment".into()));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::WebSocketUrl(
            "WebSocket URLs must not contain credentials; set an Authorization header instead".into(),
        ));
    }

    if url.host().is_none() {
        return Err(Error::WebSocketUrl("WebSocket URL is missing a host".into()));
    }

    Ok(())
}

fn normalize_ws_url(url: &Url) -> Url {
    let mut url = url.clone();
    let scheme = match url.scheme() {
        "http" | "ws" => Some("ws"),
        "https" | "wss" => Some("wss"),
        _ => None,
    };
    if let Some(scheme) = scheme {
        let _ = url.set_scheme(scheme);
    }
    url
}

fn path_and_query(url: &Url) -> String {
    let mut path = url.path().to_string();
    if path.is_empty() {
        path.push('/');
    }
    if let Some(query) = url.query() {
        path.push('?');
        path.push_str(query);
    }
    path
}

fn deadlines(client: &Client, mapped: &Url, request: &WebSocketRequest) -> Deadlines {
    let mut http = HttpRequest::new(Method::GET, mapped.as_str()).expect("resolved WebSocket URL is valid");

    match request.timeout {
        Override::Inherit => {}
        Override::Disabled => http = http.no_timeout(),
        Override::Set(timeout) => http = http.timeout(timeout),
    }
    match request.headers_timeout {
        Override::Inherit => {}
        Override::Disabled => http = http.no_headers_timeout(),
        Override::Set(timeout) => http = http.headers_timeout(timeout),
    }
    match request.acquire_timeout {
        Override::Inherit => {}
        Override::Disabled => http = http.no_acquire_timeout(),
        Override::Set(timeout) => http = http.acquire_timeout(timeout),
    }

    client.deadlines(&http)
}

fn generate_key() -> String {
    let mut key = [0u8; 16];
    SystemRng
        .try_fill_bytes(&mut key)
        .expect("failed to obtain system entropy");
    base64::encode(key, Alphabet::Standard)
}

fn compute_accept(key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID);
    base64::encode(hasher.sum().as_ref(), Alphabet::Standard)
}

fn validate_subprotocols(subprotocols: &[String]) -> Result<(), Error> {
    if subprotocols.len() > MAX_SUBPROTOCOLS {
        return Err(Error::WebSocketUrl(format!(
            "at most {MAX_SUBPROTOCOLS} subprotocols may be requested"
        )));
    }

    let mut seen = HashSet::new();
    for subprotocol in subprotocols {
        if !is_token(subprotocol) {
            return Err(Error::WebSocketUrl(format!("invalid subprotocol `{subprotocol}`")));
        }
        if !seen.insert(subprotocol.as_str()) {
            return Err(Error::WebSocketUrl(format!("duplicate subprotocol `{subprotocol}`")));
        }
    }

    Ok(())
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

#[cfg(feature = "http2")]
fn should_fallback(error: &Error) -> bool {
    matches!(error, Error::Http2(_) | Error::WebSocketHandshake(_) | Error::WebSocket(_))
}

/// Adapts one RFC 9220 QUIC stream to the WebSocket frame core.
#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
struct H3Io {
    send: Option<quic::SendStream>,
    body: IncomingBody,
    read_buf: Bytes,
    pending: Option<Pin<Box<dyn Future<Output = Result<(), quic::WriteError>> + Send>>>,
    pending_len: usize,
    finished: bool,
    _conn: Arc<H3Conn>,
    _slot: StreamSlot,
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
impl H3Io {
    fn new(send: quic::SendStream, body: IncomingBody, conn: Arc<H3Conn>, slot: StreamSlot) -> Self {
        H3Io {
            send: Some(send),
            body,
            read_buf: Bytes::new(),
            pending: None,
            pending_len: 0,
            finished: false,
            _conn: conn,
            _slot: slot,
        }
    }

    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Some(pending) = self.pending.as_mut() else {
            return Poll::Ready(Ok(0));
        };
        match pending.as_mut().poll(cx) {
            Poll::Ready(Ok(())) => {
                self.pending = None;
                Poll::Ready(Ok(self.pending_len))
            }
            Poll::Ready(Err(error)) => {
                self.pending = None;
                Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, error.to_string())))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
impl AsyncRead for H3Io {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        loop {
            if !self.read_buf.is_empty() {
                let take = self.read_buf.len().min(buf.remaining());
                buf.put_slice(&self.read_buf[..take]);
                self.read_buf = self.read_buf.slice(take..);
                return Poll::Ready(Ok(()));
            }
            if buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            match Pin::new(&mut self.body).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => self.read_buf = chunk,
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, error.to_string())));
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
impl AsyncWrite for H3Io {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let Some(send) = self.send.as_ref() else {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        };
        if self.pending.is_some() {
            return self.poll_pending(cx);
        }
        let mut framed = BytesMut::with_capacity(data.len() + 8);
        crate::http3::frame::encode_data_header(data.len() as u64, &mut framed);
        framed.extend_from_slice(data);
        let payload = framed.freeze();
        let mut send = send.clone();
        self.pending_len = data.len();
        self.pending = Some(Box::pin(async move { send.write_bytes(payload).await }));
        self.poll_pending(cx)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_some() {
            match self.poll_pending(cx) {
                Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
                Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                Poll::Pending => Poll::Pending,
            }
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_some() {
            match self.poll_pending(cx) {
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        if let Some(mut send) = self.send.take() {
            let _ = send.finish();
        }
        self.finished = true;
        Poll::Ready(Ok(()))
    }
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
impl Drop for H3Io {
    fn drop(&mut self) {
        if !self.finished
            && let Some(mut send) = self.send.take()
        {
            let _ = send.reset(crate::http3::H3_REQUEST_CANCELLED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_6455_accept_vector() {
        assert_eq!(compute_accept("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=",);
    }

    #[test]
    fn generated_key_is_base64_16_bytes() {
        let key = generate_key();
        let decoded = base64::decode(&key, Alphabet::Standard).unwrap();
        assert_eq!(decoded.len(), 16);
    }

    #[test]
    fn subprotocol_tokens() {
        assert!(is_token("chat.v2"));
        assert!(is_token("a!#$%&'*+-.^_`|~"));
        assert!(!is_token(""));
        assert!(!is_token("chat, v2"));
        assert!(!is_token("chat v2"));
    }

    #[test]
    fn parses_header_tokens() {
        let mut headers = HeaderMap::new();
        headers.insert("connection", HeaderValue::from_static("keep-alive, Upgrade"));
        assert!(header_contains_token(&headers, "connection", "upgrade"));
        assert!(!header_contains_token(&headers, "connection", "close"));
    }

    #[test]
    fn rejects_duplicate_subprotocols() {
        let protocols = vec!["chat".to_string(), "chat".to_string()];
        assert!(validate_subprotocols(&protocols).is_err());
    }
}
