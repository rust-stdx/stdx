//! HTTP/1.1 server connection driver.

use std::{panic::AssertUnwindSafe, sync::Arc, time::Duration};

use bytes::{Bytes, BytesMut};
use futures_util::{FutureExt, StreamExt};
#[cfg(feature = "websocket")]
use tokio::sync::oneshot;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    time::{Instant, timeout},
};

#[cfg(feature = "websocket")]
use super::websocket::{ReadWriteIo, ServerUpgrade, WebSocketSupport, take_on_upgrade};
use super::{
    config::{Http1Config, HttpCommon, ServerState},
    date,
    error::Error,
};
#[cfg(feature = "websocket")]
use crate::http1::Upgraded;
use crate::{
    RequestBody,
    http_types::{
        HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Version,
        header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, EXPECT, HOST, TRAILER, TRANSFER_ENCODING, UPGRADE},
        request::Parts,
    },
    http1::{
        BodyLength, RequestHead,
        chunked::{ChunkedDecoder, ChunkedError, ChunkedLimits, ChunkedOutput},
        decode::{HeadEndScanner, Limits as HeadLimits, parse_request_head_bytes},
    },
    request::BodyLimitError,
    request_context::{ConnectionContext, RequestLimits, ServerContext},
};

const READ_CHUNK: usize = 16 * 1024;
const BODY_CHANNEL: usize = 4;

pub(crate) async fn serve<T>(
    mut io: T,
    state: Arc<ServerState>,
    config: Http1Config,
    common: HttpCommon,
    alt_svc: Option<HeaderValue>,
    default_headers: &HeaderMap,
    context: ConnectionContext,
    limits: Arc<RequestLimits>,
    #[cfg(feature = "websocket")] websocket: Option<Arc<WebSocketSupport>>,
) -> Result<(), Error>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let connection = Arc::new(context);
    let alt_svc = alt_svc.as_ref();
    let mut buf = BytesMut::with_capacity(READ_CHUNK);
    let mut requests = 0usize;
    let mut shutdown = state.subscribe();

    loop {
        if state.is_shutdown() {
            break;
        }
        let head = match read_head(
            &mut io,
            &mut buf,
            &config,
            &common,
            if requests == 0 {
                common.header_read_timeout
            } else {
                common.idle_timeout
            },
            &mut shutdown,
        )
        .await
        {
            Ok(Some(head)) => head,
            Ok(None) => break,
            Err(error) => {
                let response = error.into_response();
                let _ = write_response(
                    &mut io,
                    &Method::GET,
                    Version::HTTP_11,
                    response,
                    true,
                    &config,
                    limits.max_response_body_bytes,
                    alt_svc,
                    default_headers,
                )
                .await;
                break;
            }
        };

        if let Err(error) = validate_head(&head, &common) {
            let response = error.into_response();
            let _ = write_response(
                &mut io,
                &head.method,
                head.version,
                response,
                true,
                &config,
                limits.max_response_body_bytes,
                alt_svc,
                default_headers,
            )
            .await;
            break;
        }

        let expect_continue = expects_continue(&head);
        if expect_continue
            && !matches!(
                timeout(common.header_read_timeout, io.write_all(b"HTTP/1.1 100 Continue\r\n\r\n"),).await,
                Ok(Ok(()))
            )
        {
            break;
        }

        let has_body = !matches!(head.body, BodyLength::None | BodyLength::Fixed(0));
        let (body, body_tx) = if has_body {
            let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(BODY_CHANNEL);
            let body = RequestBody::stream(futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            }));
            (body, Some(tx))
        } else {
            (RequestBody::empty(), None)
        };

        let authority = authority_bytes(&head);
        let server = ServerContext {
            connection: connection.clone(),
            limits: limits.clone(),
            authority,
            route: None,
            params: small_collections::SmallVec::new(),
        };
        #[cfg_attr(not(feature = "websocket"), allow(unused_mut))]
        let mut parts = Parts {
            method: head.method.clone(),
            uri: head.target.clone(),
            version: head.version,
            headers: head.headers.clone(),
            extensions: Default::default(),
            server: Some(server),
        };
        // An upgrade is offered only for a body-less HTTP/1.1 GET that asks for
        // it. Handing over a socket with unread body bytes would let those
        // bytes be parsed as WebSocket frames.
        #[cfg(feature = "websocket")]
        let mut upgrade_tx = None;
        #[cfg(feature = "websocket")]
        if let Some(support) = websocket.as_ref()
            && head.version == Version::HTTP_11
            && head.method == Method::GET
            && matches!(head.body, BodyLength::None | BodyLength::Fixed(0))
            && header_contains_token(&head.headers, UPGRADE.as_str(), "websocket")
        {
            let (tx, rx) = oneshot::channel();
            parts
                .extensions
                .insert(ServerUpgrade::new(rx, support.config.connection));
            upgrade_tx = Some(tx);
        }
        let request = Request::from_parts(parts, body);

        let handler = timeout(
            common.request_timeout,
            AssertUnwindSafe(state.handler.call(request)).catch_unwind(),
        );
        tokio::pin!(handler);

        let (handler_result, body_complete, body_error) = if let Some(body_tx) = body_tx {
            let body_length = head.body;
            let mut pump = std::pin::pin!(pump_body(&mut io, &mut buf, body_length, &config, &common, body_tx));
            let mut pump_done = false;
            let mut body_complete = false;
            let mut body_error = None;
            let mut handler_result = None;
            loop {
                tokio::select! {
                    result = &mut handler => {
                        handler_result = Some(result);
                        break;
                    }
                    outcome = &mut pump, if !pump_done => {
                        pump_done = true;
                        body_complete = outcome.complete;
                        if let Some(error) = outcome.error {
                            body_error = Some(error);
                            break;
                        }
                    }
                }
            }
            (handler_result, body_complete, body_error)
        } else {
            (Some(handler.await), true, None)
        };

        let (response, handler_failed) = if let Some(error) = body_error {
            (error.into_response(), true)
        } else {
            match handler_result.expect("handler runs unless the body fails") {
                Ok(Ok(Ok(response))) => (response, false),
                Ok(Ok(Err(response))) => (response, false),
                Ok(Err(_)) => (Response::from(StatusCode::INTERNAL_SERVER_ERROR), true),
                Err(_) => (Response::from(StatusCode::REQUEST_TIMEOUT), true),
            }
        };

        #[cfg(feature = "websocket")]
        let upgrade_offered = upgrade_tx.is_some();
        #[cfg(not(feature = "websocket"))]
        let upgrade_offered = false;

        #[cfg(feature = "websocket")]
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            let mut response = response;
            let upgrade = take_on_upgrade(&mut response);
            if let (Some(on_upgrade), Some(tx), Some(support)) = (upgrade, upgrade_tx.take(), websocket.as_ref())
                && on_upgrade.is_http1()
                && on_upgrade.accept().is_some()
                && let Some(receiver) = on_upgrade.http1_receiver()
            {
                if write_upgrade_response(&mut io, &on_upgrade, &config).await.is_ok() {
                    let _ = tx.send(Upgraded {
                        io: Box::new(io),
                        buffer: buf,
                    });
                    if let Ok(upgraded) = receiver.await {
                        super::websocket::serve_upgraded(
                            on_upgrade,
                            Box::new(ReadWriteIo(upgraded.io)),
                            Some(upgraded.buffer),
                            support,
                            Some(state.websocket_shutdown()),
                        )
                        .await;
                    }
                }
                return Ok(());
            }
            // A `101` without a valid offer is a handler bug; never hand the
            // connection to the WebSocket layer.
            let _ = write_response(
                &mut io,
                &head.method,
                head.version,
                Response::from(StatusCode::INTERNAL_SERVER_ERROR),
                true,
                &config,
                limits.max_response_body_bytes,
                alt_svc,
                default_headers,
            )
            .await;
            return Ok(());
        }

        requests += 1;
        let close = handler_failed
            || !head.keep_alive
            || (config.max_requests_per_connection != 0 && requests >= config.max_requests_per_connection)
            || state.is_shutdown()
            || !body_complete
            || response.headers().contains_key(CONNECTION)
            // Never keep a connection alive after a rejected upgrade attempt:
            // bytes the client sent optimistically must not be parsed as HTTP.
            || upgrade_offered;
        if let Err(error) = write_response(
            &mut io,
            &head.method,
            head.version,
            response,
            close,
            &config,
            limits.max_response_body_bytes,
            alt_svc,
            default_headers,
        )
        .await
        {
            let _ = error;
            break;
        }
        if close {
            break;
        }
    }
    Ok(())
}

async fn read_head<T>(
    io: &mut T,
    buf: &mut BytesMut,
    config: &Http1Config,
    common: &HttpCommon,
    timeout_duration: Duration,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Option<RequestHead>, Error>
where
    T: AsyncRead + Unpin,
{
    let limits = head_limits(config, common);
    let deadline = Instant::now() + timeout_duration;
    let mut scanner = HeadEndScanner::new();
    loop {
        if let Some(end) = scanner.scan(buf, config.max_header_bytes, limits.require_crlf)? {
            let head = buf.split_to(end).freeze();
            let (head, _) = parse_request_head_bytes(head, &limits)?;
            return Ok(Some(head));
        }
        if buf.len() > config.max_header_bytes {
            return Err(Error::HeaderTooLarge {
                limit: config.max_header_bytes,
            });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::Timeout);
        }
        let read = tokio::select! {
            _ = shutdown.changed() => return Ok(None),
            read = timeout(remaining, io.read_buf(buf)) => read
                .map_err(|_| Error::Timeout)?
                .map_err(Error::Io)?,
        };
        if read == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(Error::IncompleteBody);
        }
    }
}

fn head_limits(config: &Http1Config, common: &HttpCommon) -> HeadLimits {
    HeadLimits {
        max_header_bytes: config.max_header_bytes,
        max_headers: common.max_header_fields,
        max_start_line: config.max_start_line,
        max_header_line: config.max_header_line,
        require_crlf: true,
        ..HeadLimits::default()
    }
}

fn validate_head(head: &RequestHead, common: &HttpCommon) -> Result<(), Error> {
    if head.version == crate::http_types::Version::HTTP_10 && head.body == BodyLength::Chunked {
        return Err(Error::BadRequest("HTTP/1.0 does not support chunked requests".into()));
    }
    if head.body == BodyLength::CloseDelimited {
        return Err(Error::BadRequest("close-delimited request bodies are not accepted".into()));
    }

    let transfer_encodings: Vec<_> = head.headers.get_all(TRANSFER_ENCODING).iter().collect();
    let content_lengths: Vec<_> = head.headers.get_all(CONTENT_LENGTH).iter().collect();
    if !transfer_encodings.is_empty() && !content_lengths.is_empty() {
        return Err(Error::BadRequest(
            "Transfer-Encoding and Content-Length must not be combined".into(),
        ));
    }
    if transfer_encodings.len() > 1 || content_lengths.len() > 1 {
        return Err(Error::BadRequest("duplicate framing headers".into()));
    }
    if let Some(value) = content_lengths.first() {
        let text = value
            .to_str()
            .map_err(|_| Error::BadRequest("invalid Content-Length".into()))?;
        if text.contains(',') {
            return Err(Error::BadRequest("multiple Content-Length values".into()));
        }
    }
    if let Some(value) = transfer_encodings.first() {
        let text = value
            .to_str()
            .map_err(|_| Error::BadRequest("invalid Transfer-Encoding".into()))?;
        let mut codings = text.split(',').map(str::trim).filter(|coding| !coding.is_empty());
        if !codings
            .next()
            .is_some_and(|coding| coding.eq_ignore_ascii_case("chunked"))
            || codings.next().is_some()
        {
            return Err(Error::BadRequest("only chunked transfer coding is supported".into()));
        }
    }

    let hosts: Vec<_> = head.headers.get_all(HOST).iter().collect();
    if head.version == crate::http_types::Version::HTTP_11 && hosts.len() != 1 {
        return Err(Error::BadRequest("HTTP/1.1 requires exactly one Host header".into()));
    }
    if hosts.len() > 1 {
        return Err(Error::BadRequest("multiple Host headers".into()));
    }
    if let Some(host) = hosts.first() {
        let host = host
            .to_str()
            .map_err(|_| Error::BadRequest("invalid Host header".into()))?;
        if host.is_empty() || host.contains('@') || crate::http_types::uri::validate_authority(host).is_err() {
            return Err(Error::BadRequest("invalid Host header".into()));
        }
        if let Some(authority) = head.target.authority()
            && !authority.eq_ignore_ascii_case(host)
        {
            return Err(Error::BadRequest("request-target authority does not match Host".into()));
        }
    }

    if let Some(scheme) = head.target.scheme()
        && !scheme.eq_ignore_ascii_case("http")
        && !scheme.eq_ignore_ascii_case("https")
    {
        return Err(Error::BadRequest("unsupported absolute-form scheme".into()));
    }
    if head.method == Method::CONNECT {
        return Err(Error::BadRequest("CONNECT is not supported".into()));
    }

    if (head.method == Method::GET || head.method == Method::HEAD)
        && !matches!(head.body, BodyLength::None | BodyLength::Fixed(0))
    {
        return Err(Error::BadRequest("GET and HEAD requests must not carry a body".into()));
    }
    if head.method == Method::QUERY && !head.headers.contains_key(CONTENT_TYPE) {
        return Err(Error::BadRequest("QUERY requires a Content-Type header".into()));
    }
    if let Some(expect) = head.headers.get(EXPECT) {
        let value = expect
            .to_str()
            .map_err(|_| Error::BadRequest("invalid Expect header".into()))?;
        if !value.trim().eq_ignore_ascii_case("100-continue") {
            return Err(Error::BadRequest("unsupported expectation".into()));
        }
    }
    if let BodyLength::Fixed(length) = head.body
        && common.max_body_bytes != 0
        && length > common.max_body_bytes as u64
    {
        return Err(Error::BodyTooLarge {
            limit: common.max_body_bytes,
        });
    }
    Ok(())
}

fn expects_continue(head: &RequestHead) -> bool {
    head.headers.get(EXPECT).is_some_and(|value| {
        value
            .to_str()
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("100-continue"))
    })
}

fn authority_bytes(head: &RequestHead) -> Option<Bytes> {
    head.target
        .authority()
        .map(|authority| Bytes::copy_from_slice(authority.as_bytes()))
        .or_else(|| {
            head.headers
                .get(HOST)
                .and_then(|value| value.to_str().ok())
                .map(|host| Bytes::copy_from_slice(host.as_bytes()))
        })
}

struct PumpOutcome {
    complete: bool,
    error: Option<Error>,
}

fn body_limit_error(limit: usize) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        BodyLimitError {
            limit,
        },
    )
}

fn body_io_error(error: &Error) -> std::io::Error {
    match error {
        Error::BodyTooLarge {
            limit,
        } => body_limit_error(*limit),
        Error::Timeout => std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timeout"),
        Error::IncompleteBody => std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "incomplete body"),
        other => std::io::Error::new(std::io::ErrorKind::InvalidData, other.to_string()),
    }
}

async fn pump_body<T>(
    io: &mut T,
    buf: &mut BytesMut,
    body: BodyLength,
    config: &Http1Config,
    common: &HttpCommon,
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
) -> PumpOutcome
where
    T: AsyncRead + Unpin,
{
    let incomplete = |error: Option<Error>| PumpOutcome {
        complete: false,
        error,
    };
    let deadline = Instant::now() + config.body_read_timeout;
    match body {
        BodyLength::None => PumpOutcome {
            complete: true,
            error: None,
        },
        BodyLength::Fixed(length) => {
            let mut remaining = length;
            while remaining > 0 {
                if buf.is_empty() {
                    match read_more(io, buf, deadline).await {
                        Ok(0) => {
                            let error = Error::IncompleteBody;
                            let _ = tx.send(Err(body_io_error(&error))).await;
                            return incomplete(Some(error));
                        }
                        Ok(_) => {}
                        Err(error) => {
                            let _ = tx.send(Err(body_io_error(&error))).await;
                            return incomplete(Some(error));
                        }
                    }
                }
                let take = remaining.min(buf.len() as u64) as usize;
                let chunk = buf.split_to(take).freeze();
                remaining -= take as u64;
                if tx.send(Ok(chunk)).await.is_err() {
                    return incomplete(None);
                }
            }
            PumpOutcome {
                complete: true,
                error: None,
            }
        }
        BodyLength::Chunked => {
            let mut decoder = ChunkedDecoder::new();
            let limits = ChunkedLimits {
                max_chunk_size: if common.max_body_bytes == 0 {
                    u64::MAX
                } else {
                    common.max_body_bytes as u64
                },
                max_line: config.max_header_line,
                max_trailer_bytes: 8 * 1024,
                max_trailer_fields: 32,
                require_crlf: true,
            };
            let mut total = 0usize;
            loop {
                let output = match decoder.decode(buf, &limits) {
                    Ok(output) => output,
                    Err(error) => {
                        let error = match error {
                            ChunkedError::ChunkTooLarge {
                                ..
                            }
                            | ChunkedError::TooLarge => Error::BodyTooLarge {
                                limit: common.max_body_bytes,
                            },
                            other => Error::BadRequest(other.to_string()),
                        };
                        let _ = tx.send(Err(body_io_error(&error))).await;
                        return incomplete(Some(error));
                    }
                };
                match output {
                    Some(ChunkedOutput::Data(data)) => {
                        total = total.saturating_add(data.len());
                        if common.max_body_bytes != 0 && total > common.max_body_bytes {
                            let error = Error::BodyTooLarge {
                                limit: common.max_body_bytes,
                            };
                            let _ = tx.send(Err(body_io_error(&error))).await;
                            return incomplete(Some(error));
                        }
                        if tx.send(Ok(data)).await.is_err() {
                            return incomplete(None);
                        }
                    }
                    Some(ChunkedOutput::End(_trailers)) => {
                        return PumpOutcome {
                            complete: true,
                            error: None,
                        };
                    }
                    None => match read_more(io, buf, deadline).await {
                        Ok(0) => {
                            let error = Error::IncompleteBody;
                            let _ = tx.send(Err(body_io_error(&error))).await;
                            return incomplete(Some(error));
                        }
                        Ok(_) => {}
                        Err(error) => {
                            let _ = tx.send(Err(body_io_error(&error))).await;
                            return incomplete(Some(error));
                        }
                    },
                }
            }
        }
        BodyLength::CloseDelimited => {
            let error = Error::BadRequest("close-delimited body".into());
            let _ = tx.send(Err(body_io_error(&error))).await;
            incomplete(Some(error))
        }
    }
}

#[cfg(feature = "websocket")]
fn header_contains_token(headers: &HeaderMap, name: &str, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|value| value.eq_ignore_ascii_case(token))
}

/// Writes the `101 Switching Protocols` response for an accepted handshake.
#[cfg(feature = "websocket")]
async fn write_upgrade_response<T>(
    io: &mut T,
    on_upgrade: &super::websocket::OnUpgrade,
    config: &Http1Config,
) -> Result<(), Error>
where
    T: AsyncWrite + Unpin,
{
    let mut head = BytesMut::with_capacity(192);
    head.extend_from_slice(
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ",
    );
    head.extend_from_slice(on_upgrade.accept().unwrap_or("").as_bytes());
    head.extend_from_slice(b"\r\n");
    if let Some(protocol) = on_upgrade.protocol() {
        head.extend_from_slice(b"Sec-WebSocket-Protocol: ");
        head.extend_from_slice(protocol.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    timeout(config.write_timeout, io.write_all(&head))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::Io)?;
    timeout(config.write_timeout, io.flush())
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::Io)?;
    Ok(())
}

fn is_connection_specific(name: &crate::http_types::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection" | "proxy-connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "te"
    )
}

async fn read_more<T>(io: &mut T, buf: &mut BytesMut, deadline: Instant) -> Result<usize, Error>
where
    T: AsyncRead + Unpin,
{
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(Error::Timeout);
    }
    timeout(remaining, io.read_buf(buf))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::Io)
}

async fn write_response<T>(
    io: &mut T,
    method: &Method,
    version: Version,
    response: Response,
    mut close: bool,
    config: &Http1Config,
    max_body: usize,
    alt_svc: Option<&HeaderValue>,
    default_headers: &HeaderMap,
) -> Result<(), Error>
where
    T: AsyncWrite + Unpin,
{
    let mut response = response;
    if response.status().is_informational() {
        response = Response::from(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let status = response.status();
    let no_body = method == Method::HEAD
        || status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED;

    for name in [CONNECTION, CONTENT_LENGTH, TRAILER, TRANSFER_ENCODING, UPGRADE] {
        response.headers_mut().remove(name);
    }
    if !response.headers().contains_key(crate::http_types::header::DATE) {
        let _ = response
            .headers_mut()
            .try_insert(crate::http_types::header::DATE, date::http_date_value());
    }
    if let Some(value) = alt_svc
        && !response.headers().contains_key(crate::http_types::header::ALT_SVC)
    {
        let _ = response
            .headers_mut()
            .try_insert(crate::http_types::header::ALT_SVC, value.clone());
    }
    for (name, value) in default_headers {
        if is_connection_specific(name) || response.headers().contains_key(name) {
            continue;
        }
        let _ = response.headers_mut().try_insert(name.clone(), value.clone());
    }

    let body_len = response.body().len();
    let mut chunked = false;
    if status == StatusCode::NO_CONTENT || status.is_informational() {
        response.headers_mut().remove(CONTENT_LENGTH);
    } else if let Some(length) = body_len {
        if !no_body || method == Method::HEAD {
            let _ = response.headers_mut().try_insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&length.to_string()).expect("length is a valid header value"),
            );
        }
    } else if no_body {
        response.headers_mut().remove(CONTENT_LENGTH);
    } else if version == Version::HTTP_11 {
        chunked = true;
        let _ = response
            .headers_mut()
            .try_insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    } else {
        close = true;
    }
    if close {
        let _ = response
            .headers_mut()
            .try_insert(CONNECTION, HeaderValue::from_static("close"));
    } else if method == Method::HEAD {
        response.headers_mut().remove(CONNECTION);
    }

    let mut head = BytesMut::with_capacity(256);
    head.extend_from_slice(if version == Version::HTTP_10 {
        b"HTTP/1.0 "
    } else {
        b"HTTP/1.1 "
    });
    head.extend_from_slice(status.as_u16().to_string().as_bytes());
    head.extend_from_slice(b" ");
    head.extend_from_slice(status.canonical_reason().unwrap_or("").as_bytes());
    head.extend_from_slice(b"\r\n");
    for (name, value) in response.headers() {
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    timeout(config.write_timeout, io.write_all(&head))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::Io)?;

    if no_body {
        return Ok(());
    }

    let mut total = 0usize;
    let mut body = response.into_body();
    if let Some(bytes) = body.as_bytes() {
        if max_body != 0 && bytes.len() > max_body {
            return Err(Error::BodyTooLarge {
                limit: max_body,
            });
        }
        timeout(config.write_timeout, io.write_all(bytes))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(Error::Io)?;
    } else {
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| Error::Protocol(error.to_string()))?;
            total = total.saturating_add(chunk.len());
            if max_body != 0 && total > max_body {
                return Err(Error::BodyTooLarge {
                    limit: max_body,
                });
            }
            if chunked {
                let mut header = [0u8; 20];
                let len = crate::http1::encode::encode_chunk_size(chunk.len(), &mut header);
                timeout(config.write_timeout, io.write_all(&header[..len]))
                    .await
                    .map_err(|_| Error::Timeout)?
                    .map_err(Error::Io)?;
            }
            timeout(config.write_timeout, io.write_all(&chunk))
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(Error::Io)?;
            if chunked {
                timeout(config.write_timeout, io.write_all(b"\r\n"))
                    .await
                    .map_err(|_| Error::Timeout)?
                    .map_err(Error::Io)?;
            }
        }
    }
    if chunked {
        timeout(config.write_timeout, io.write_all(b"0\r\n\r\n"))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(Error::Io)?;
    }
    timeout(config.write_timeout, io.flush())
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::Io)?;
    Ok(())
}
