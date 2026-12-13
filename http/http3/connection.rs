//! QUIC connection establishment, HTTP/3 connection pooling, and request
//! execution.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex, Once, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use quic::{Endpoint, IdleTimeout, SendStream, VarInt};
use random::RngExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::{Host, Url};

use super::{
    Http3Error,
    alt_svc::{AltSvcCache, Authority},
    client::{Client, IncomingBody},
    discovery::{self, H3Target},
    request, tls,
};
use crate::{
    connector::{Connector, PoolTarget},
    error::{Error, TimeoutPhase},
    http_types::{HeaderMap, Method},
    pool::Pool,
    timeout::{Deadlines, at, deadline_after, min_deadline},
};

/// Per-client HTTP/3 configuration.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Http3Config {
    pub(crate) discovery: bool,
    pub(crate) optimistic: bool,
    pub(crate) race_delay: Duration,
    pub(crate) grace: Duration,
    pub(crate) negative_backoff: Duration,
    pub(crate) idle_timeout: Duration,
    pub(crate) max_field_section_size: usize,
    pub(crate) qpack_max_table_capacity: usize,
    pub(crate) max_concurrent_streams: usize,
}

impl Default for Http3Config {
    fn default() -> Self {
        Http3Config {
            discovery: true,
            optimistic: true,
            race_delay: super::DEFAULT_HTTP3_RACE_DELAY,
            grace: super::DEFAULT_HTTP3_GRACE,
            negative_backoff: super::DEFAULT_HTTP3_NEGATIVE_BACKOFF,
            idle_timeout: super::DEFAULT_HTTP3_IDLE_TIMEOUT,
            max_field_section_size: super::DEFAULT_HTTP3_MAX_FIELD_SECTION_SIZE,
            qpack_max_table_capacity: super::qpack::DEFAULT_MAX_TABLE_CAPACITY,
            max_concurrent_streams: super::DEFAULT_HTTP3_MAX_CONCURRENT_STREAMS,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Origin {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl Origin {
    pub(crate) fn from_url(url: &Url) -> Result<Self, Error> {
        if url.scheme() != "https" {
            return Err(Error::Http3(Http3Error::RequiresTls));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Error::Http3(Http3Error::InvalidResponse(
                "HTTP/3 URLs must not contain credentials; use an Authorization header".into(),
            )));
        }
        let host = match url.host() {
            Some(Host::Domain(domain)) => domain.to_ascii_lowercase(),
            Some(Host::Ipv4(ip)) => ip.to_string(),
            Some(Host::Ipv6(ip)) => ip.to_string(),
            None => {
                return Err(Error::Http3(Http3Error::Connect("URL is missing a host".into())));
            }
        };
        let port = url.port_or_known_default().unwrap_or(443);
        Ok(Origin {
            host,
            port,
        })
    }
}

/// The endpoint used for one HTTP/3 connection.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    host: String,
    port: u16,
    hints: Vec<IpAddr>,
    alt: Option<Authority>,
}

impl Target {
    fn origin(origin: &Origin) -> Self {
        Target {
            host: origin.host.clone(),
            port: origin.port,
            hints: Vec::new(),
            alt: None,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.host == other.host && self.port == other.port && self.alt == other.alt
    }
}

#[derive(Clone)]
struct DiscoveryCache {
    target: Option<Target>,
    expires: Instant,
}

struct OriginState {
    conn: Mutex<Option<Arc<H3Conn>>>,
    gate: tokio::sync::Mutex<()>,
    backoff_until: Mutex<Option<Instant>>,
}

impl OriginState {
    fn new() -> Self {
        OriginState {
            conn: Mutex::new(None),
            gate: tokio::sync::Mutex::new(()),
            backoff_until: Mutex::new(None),
        }
    }
}

/// Upper bound on per-origin HTTP/3 state retained by a client. Failed origins
/// keep a negative-backoff entry, so an unbounded crawler must not grow this
/// map indefinitely.
const MAX_ORIGINS: usize = 4096;

/// A pooled HTTP/3 connection for one origin.
pub(crate) struct H3Conn {
    connection: quic::Connection,
    client: Client,
    target: Target,
    stream_sem: Arc<Semaphore>,
    in_flight: AtomicUsize,
    last_used: Mutex<Instant>,
    _permit: OwnedSemaphorePermit,
}

impl H3Conn {
    fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }

    fn is_going_away(&self) -> bool {
        self.client.is_going_away()
    }

    fn close(&self) {
        self.client.close(super::H3_NO_ERROR, "");
    }

    pub(crate) fn touch(&self) {
        *self.last_used.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    }
}

impl Drop for H3Conn {
    fn drop(&mut self) {
        self.close();
    }
}

/// A checked-out HTTP/3 request slot.
///
/// Dropping it releases the stream-concurrency permit and marks the connection
/// as no longer carrying an application request.
pub(crate) struct StreamSlot {
    conn: Arc<H3Conn>,
    permit: Option<OwnedSemaphorePermit>,
}

impl StreamSlot {
    fn new(conn: Arc<H3Conn>, permit: OwnedSemaphorePermit) -> Self {
        conn.in_flight.fetch_add(1, Ordering::AcqRel);
        StreamSlot {
            conn,
            permit: Some(permit),
        }
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        if self.permit.take().is_some() {
            self.conn.in_flight.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// A live HTTP/3 connection and its target, before a request is sent.
pub(crate) struct H3Connection {
    conn: Arc<H3Conn>,
    target: Target,
}

/// A completed HTTP/3 response whose body is still attached to a QUIC stream.
pub(crate) struct H3Response {
    pub(crate) parts: crate::http_types::response::Parts,
    pub(crate) body: IncomingBody,
    pub(crate) conn: Arc<H3Conn>,
    pub(crate) slot: StreamSlot,
    pub(crate) method: Method,
    pub(crate) declared_length: Option<u64>,
}

/// A live extended `CONNECT` WebSocket stream.
///
/// Holds the stream slot and the connection so the socket stays accounted for
/// until it is dropped.
pub(crate) struct H3WebSocket {
    pub(crate) parts: crate::http_types::response::Parts,
    pub(crate) body: IncomingBody,
    pub(crate) send: SendStream,
    pub(crate) conn: Arc<H3Conn>,
    pub(crate) slot: StreamSlot,
}

struct Http3PoolInner {
    connector: Arc<Connector>,
    pool: Pool,
    config: Http3Config,
    endpoint: Mutex<Option<Endpoint>>,
    client_config: Mutex<Option<quic::ClientConfig>>,
    origins: Mutex<HashMap<String, HashMap<u16, Arc<OriginState>>>>,
    alt_svc: Mutex<AltSvcCache>,
    discovery: Mutex<HashMap<String, HashMap<u16, DiscoveryCache>>>,
    reaper_started: Once,
    closed: AtomicBool,
}

/// The client-wide HTTP/3 endpoint, connection pool, and discovery cache.
#[derive(Clone)]
pub(crate) struct Http3Pool {
    inner: Arc<Http3PoolInner>,
}

impl Http3Pool {
    pub(crate) fn new(connector: Arc<Connector>, pool: Pool, config: Http3Config) -> Self {
        Http3Pool {
            inner: Arc::new(Http3PoolInner {
                connector,
                pool,
                config,
                endpoint: Mutex::new(None),
                client_config: Mutex::new(None),
                origins: Mutex::new(HashMap::new()),
                alt_svc: Mutex::new(AltSvcCache::default()),
                discovery: Mutex::new(HashMap::new()),
                reaper_started: Once::new(),
                closed: AtomicBool::new(false),
            }),
        }
    }

    pub(crate) fn config(&self) -> &Http3Config {
        &self.inner.config
    }

    /// Returns `true` when the origin advertises HTTP/3 via `Alt-Svc` or an
    /// HTTPS RR.
    pub(crate) async fn advertised(&self, url: &Url, deadlines: &Deadlines) -> bool {
        if !self.inner.config.discovery {
            return false;
        }
        let Ok(origin) = Origin::from_url(url) else {
            return false;
        };
        // Do not let a slow HTTPS RR lookup starve the connection race. The
        // optimistic path still starts QUIC, and a late answer is picked up
        // by a later request.
        tokio::time::timeout(Duration::from_millis(50), self.resolve_target(&origin, deadlines))
            .await
            .ok()
            .and_then(Result::ok)
            .map(|(_, hinted)| hinted)
            .unwrap_or(false)
    }

    /// Returns `true` when a live, usable HTTP/3 connection is pooled for
    /// `url`.
    pub(crate) fn has_live_connection(&self, url: &Url) -> bool {
        let Ok(origin) = Origin::from_url(url) else {
            return false;
        };
        let Some(state) = self.existing_origin(&origin) else {
            return false;
        };
        let guard = state.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .is_some_and(|conn| !conn.is_closed() && !conn.is_going_away())
    }

    /// Opens an RFC 9220 WebSocket on `connection`.
    ///
    /// Waits for the peer's SETTINGS, requires
    /// `SETTINGS_ENABLE_CONNECT_PROTOCOL`, and leaves the request stream open
    /// for WebSocket frames. The returned slot and connection keep the stream
    /// accounted for until the caller drops them.
    pub(crate) async fn open_websocket(
        &self,
        connection: H3Connection,
        url: &Url,
        headers: &HeaderMap,
        deadlines: &Deadlines,
    ) -> Result<H3WebSocket, Error> {
        let H3Connection {
            conn,
            target,
        } = connection;
        let origin = Origin::from_url(url)?;
        if request::host_override_conflicts(url, headers) {
            return Err(Error::Http3(Http3Error::InvalidResponse(
                "HTTP/3 WebSockets do not support overriding the Host header".into(),
            )));
        }
        let stream_permit = at(
            deadlines.phase(deadlines.acquire),
            TimeoutPhase::Acquire,
            conn.stream_sem.clone().acquire_owned(),
        )
        .await?
        .map_err(|_| {
            Error::Http3(Http3Error::ConnectionClosed {
                code: 0,
                reason: "HTTP/3 connection closed".into(),
            })
        })?;
        let slot = StreamSlot::new(conn.clone(), stream_permit);

        let enabled = conn
            .client
            .wait_connect_protocol(deadlines.phase(deadlines.headers))
            .await?;
        if !enabled {
            return Err(Error::Http3(Http3Error::ExtendedConnectNotSupported));
        }

        let mut headers = headers.clone();
        if let Some(alt) = &target.alt {
            request::set_alt_used(&mut headers, &alt.to_header_value(&origin.host));
        }
        let exchange = at(
            min_deadline(deadline_after(deadlines.headers), deadlines.total),
            TimeoutPhase::Headers,
            conn.client.open_extended_connect(url, headers),
        )
        .await??;
        conn.touch();
        self.note_success(&origin);
        Ok(H3WebSocket {
            parts: exchange.parts,
            body: exchange.body,
            send: exchange.send,
            conn,
            slot,
        })
    }

    /// Returns `true` when optimistic HTTP/3 is currently suppressed for the
    /// origin.
    pub(crate) fn in_backoff(&self, url: &Url) -> bool {
        let Ok(origin) = Origin::from_url(url) else {
            return true;
        };
        let Some(state) = self.existing_origin(&origin) else {
            return false;
        };
        let backoff = *state
            .backoff_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        backoff.is_some_and(|until| until > Instant::now())
    }

    /// Records a failed HTTP/3 attempt for the origin, temporarily
    /// suppressing optimistic racing.
    pub(crate) fn suppress_origin(&self, url: &Url) {
        if let Ok(origin) = Origin::from_url(url) {
            self.retire_idle_connection(&origin);
            self.note_failure(&origin);
        }
    }

    /// Closes an idle pooled connection for `origin`, if no request is using
    /// it and the pool holds the only reference.
    ///
    /// This is used when a connection race is lost: a QUIC connection that
    /// was established just as the race was decided must not linger in the
    /// pool while HTTP/3 is suppressed for the origin.
    fn retire_idle_connection(&self, origin: &Origin) {
        let Some(state) = self.existing_origin(origin) else {
            return;
        };
        let mut slot = state.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let idle = slot
            .as_ref()
            .is_some_and(|conn| conn.in_flight.load(Ordering::Acquire) == 0 && Arc::strong_count(conn) == 1);
        if idle {
            let conn = slot.take().expect("checked above");
            drop(slot);
            conn.close();
        }
    }

    /// Records an `Alt-Svc` header from a response.
    pub(crate) fn observe_response(&self, url: &Url, headers: &HeaderMap) {
        if !self.inner.config.discovery || url.scheme() != "https" {
            return;
        }
        let Ok(origin) = Origin::from_url(url) else {
            return;
        };
        self.inner
            .alt_svc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .observe(&origin.host, origin.port, headers, Instant::now());
    }

    /// Opens (or reuses) an HTTP/3 connection for `url`.
    pub(crate) async fn connect(&self, url: &Url, deadlines: &Deadlines) -> Result<H3Connection, Error> {
        let origin = Origin::from_url(url)?;
        self.ensure_reaper();
        let result = async {
            let (target, _) = self.resolve_target(&origin, deadlines).await?;
            let conn = self.acquire(&origin, &target, deadlines).await?;
            Ok(H3Connection {
                conn,
                target,
            })
        }
        .await;
        if let Err(error) = &result
            && !matches!(error, Error::Http3(Http3Error::GoAway))
        {
            self.note_failure(&origin);
        }
        result
    }

    /// Sends one request on an already-established HTTP/3 connection.
    pub(crate) async fn send_on(
        &self,
        connection: H3Connection,
        url: &Url,
        method: Method,
        headers: &HeaderMap,
        body: crate::RequestBody,
        deadlines: &Deadlines,
        framing: crate::FramingPolicy,
    ) -> Result<H3Response, Error> {
        let origin = Origin::from_url(url)?;
        let failed = connection.conn.clone();
        let result = self
            .send_on_inner(connection, url, method, headers, body, deadlines, framing)
            .await;
        if let Err(error) = &result {
            let connection_level = matches!(
                error,
                Error::Http3(
                    Http3Error::ConnectionClosed { .. }
                        | Http3Error::Handshake(_)
                        | Http3Error::Connect(_)
                        | Http3Error::Io(_)
                        | Http3Error::NoSupportedProtocol
                )
            );
            if connection_level {
                // GOAWAY is graceful: do not penalize the origin and do not
                // close connections that still have in-flight requests.
                if !matches!(error, Error::Http3(Http3Error::GoAway)) {
                    self.note_failure(&origin);
                }
                if matches!(error, Error::Http3(Http3Error::ConnectionClosed { .. })) {
                    self.invalidate_origin(&origin, &failed);
                }
            }
        }
        result
    }

    async fn send_on_inner(
        &self,
        connection: H3Connection,
        url: &Url,
        method: Method,
        headers: &HeaderMap,
        body: crate::RequestBody,
        deadlines: &Deadlines,
        framing: crate::FramingPolicy,
    ) -> Result<H3Response, Error> {
        let H3Connection {
            conn,
            target,
        } = connection;
        let origin = Origin::from_url(url)?;
        let stream_permit = at(
            deadlines.phase(deadlines.acquire),
            TimeoutPhase::Acquire,
            conn.stream_sem.clone().acquire_owned(),
        )
        .await?
        .map_err(|_| {
            Error::Http3(Http3Error::ConnectionClosed {
                code: 0,
                reason: "HTTP/3 connection closed".into(),
            })
        })?;
        let slot = StreamSlot::new(conn.clone(), stream_permit);

        let mut headers = headers.clone();
        if let Some(alt) = &target.alt {
            request::set_alt_used(&mut headers, &alt.to_header_value(&origin.host));
        }

        let body_done = Arc::new(tokio::sync::Notify::new());
        let wait_for_response = async {
            let request = conn.client.send_request(
                url,
                method.clone(),
                headers,
                body,
                body_done.clone(),
                framing == crate::FramingPolicy::Verbatim,
            );
            tokio::pin!(request);
            let body_ready = body_done.notified();
            tokio::pin!(body_ready);
            let total_timer = async {
                match deadlines.total {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(total_timer);

            // Bound the pre-body phase: opening a stream and writing a body
            // that the peer refuses to accept must not hang forever.
            let write_deadline = min_deadline(deadline_after(deadlines.write), deadlines.total);
            match write_deadline {
                Some(deadline) => {
                    tokio::select! {
                        result = &mut request => return result,
                        _ = tokio::time::sleep_until(deadline) => {
                            return Err(Error::Timeout { phase: TimeoutPhase::Write });
                        }
                        _ = &mut body_ready => {}
                        _ = &mut total_timer => {
                            return Err(Error::Timeout { phase: TimeoutPhase::Total });
                        }
                    }
                }
                None => {
                    tokio::select! {
                        result = &mut request => return result,
                        _ = &mut body_ready => {}
                        _ = &mut total_timer => {
                            return Err(Error::Timeout { phase: TimeoutPhase::Total });
                        }
                    }
                }
            }

            let headers_timer = async {
                match deadlines.headers {
                    Some(timeout) => tokio::time::sleep(timeout).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                result = &mut request => result,
                _ = headers_timer => Err(Error::Timeout { phase: TimeoutPhase::Headers }),
                _ = total_timer => Err(Error::Timeout { phase: TimeoutPhase::Total }),
            }
        };
        let response = wait_for_response.await?;

        let declared_length = request::validate_response(&response.parts, self.inner.config.max_field_section_size)
            .map_err(Error::Http3)?;
        conn.touch();
        self.note_success(&origin);
        Ok(H3Response {
            parts: response.parts,
            body: response.body,
            conn,
            slot,
            method,
            declared_length,
        })
    }

    /// Connects and sends one request over HTTP/3.
    pub(crate) async fn send(
        &self,
        url: &Url,
        method: Method,
        headers: &HeaderMap,
        body: crate::RequestBody,
        deadlines: &Deadlines,
        framing: crate::FramingPolicy,
    ) -> Result<H3Response, Error> {
        let connection = self.connect(url, deadlines).await?;
        self.send_on(connection, url, method, headers, body, deadlines, framing)
            .await
    }

    async fn resolve_target(&self, origin: &Origin, deadlines: &Deadlines) -> Result<(Target, bool), Error> {
        if !self.inner.config.discovery {
            return Ok((Target::origin(origin), false));
        }
        let now = Instant::now();
        if let Some(authority) = self
            .inner
            .alt_svc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&origin.host, origin.port, now)
        {
            return Ok((
                Target {
                    host: authority.host(&origin.host).to_owned(),
                    port: authority.port,
                    hints: Vec::new(),
                    alt: Some(authority),
                },
                true,
            ));
        }

        if origin.host.parse::<IpAddr>().is_ok() {
            return Ok((Target::origin(origin), false));
        }

        if let Some(cache) = self.discovery_get(origin, now) {
            let hinted = cache.target.is_some();
            return Ok((cache.target.unwrap_or_else(|| Target::origin(origin)), hinted));
        }

        let records = match self.inner.connector.lookup_https(&origin.host, deadlines.total).await {
            Ok(records) => records,
            Err(error) => {
                // Negative-cache failed HTTPS lookups briefly. Without this,
                // an origin without HTTPS records would trigger a lookup on
                // every request.
                self.discovery_insert(
                    origin,
                    DiscoveryCache {
                        target: None,
                        expires: now + Duration::from_secs(60),
                    },
                    now,
                );
                return Err(error);
            }
        };
        let target = discovery::h3_target(&origin.host, origin.port, &records).map(
            |H3Target {
                 host,
                 port,
                 hints,
             }| Target {
                host,
                port,
                hints,
                alt: None,
            },
        );
        let hinted = target.is_some();
        let target = target.unwrap_or_else(|| Target::origin(origin));

        self.discovery_insert(
            origin,
            DiscoveryCache {
                target: hinted.then(|| target.clone()),
                expires: now + Duration::from_secs(300),
            },
            now,
        );
        Ok((target, hinted))
    }

    async fn acquire(&self, origin: &Origin, target: &Target, deadlines: &Deadlines) -> Result<Arc<H3Conn>, Error> {
        let state = self.origin_state(origin);

        if let Some(conn) = self.live_connection(&state, target) {
            return Ok(conn);
        }

        let _gate = at(deadlines.phase(deadlines.acquire), TimeoutPhase::Acquire, state.gate.lock()).await?;
        if let Some(conn) = self.live_connection(&state, target) {
            return Ok(conn);
        }

        let pool_target = PoolTarget {
            tls: true,
            host: std::borrow::Cow::Borrowed(&origin.host),
            port: origin.port,
        };
        let permit = self.inner.pool.acquire_host_permit(&pool_target, deadlines).await?;
        let conn = self.connect_quic(origin, target, permit, deadlines).await?;
        *state.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(conn.clone());
        Ok(conn)
    }

    fn live_connection(&self, state: &Arc<OriginState>, target: &Target) -> Option<Arc<H3Conn>> {
        let mut slot = state.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let conn = slot.as_ref()?;
        if !conn.is_closed()
            && !conn.is_going_away()
            && (conn.target.matches(target) || conn.in_flight.load(Ordering::Acquire) > 0)
        {
            return Some(conn.clone());
        }
        let conn = slot.take().expect("checked above");
        drop(slot);
        // A GOAWAY connection may still be serving in-flight requests. Let
        // those finish and close it when the last handle is dropped instead of
        // aborting them with a connection close.
        if !conn.is_going_away() || conn.in_flight.load(Ordering::Acquire) == 0 {
            conn.close();
        }
        None
    }

    async fn connect_quic(
        &self,
        origin: &Origin,
        target: &Target,
        permit: OwnedSemaphorePermit,
        deadlines: &Deadlines,
    ) -> Result<Arc<H3Conn>, Error> {
        let addrs = if target.hints.is_empty() {
            self.inner.connector.resolve(&target.host, deadlines.total).await?
        } else {
            target.hints.clone()
        };
        if addrs.is_empty() {
            return Err(Error::Http3(Http3Error::Connect("DNS returned no addresses".into())));
        }
        if target.host != origin.host && addrs.iter().copied().any(is_private_or_local) {
            return Err(Error::Http3(Http3Error::Connect(
                "alternative service resolves to a private or local address".into(),
            )));
        }
        let mut addrs = shuffle(addrs);
        addrs.truncate(16);

        let endpoint = self.endpoint()?;
        let client_config = self.client_config()?;
        let deadline = min_deadline(deadline_after(self.inner.connector.connect_timeout()), deadlines.total);
        let server_name = origin.host.clone();
        let port = target.port;

        let connection = at(deadline, TimeoutPhase::Connect, async {
            let mut attempts = FuturesUnordered::new();
            for (index, addr) in addrs.into_iter().enumerate() {
                let endpoint = endpoint.clone();
                let config = client_config.clone();
                let server_name = server_name.clone();
                attempts.push(async move {
                    if index > 0 {
                        tokio::time::sleep(Duration::from_millis(250 * index as u64)).await;
                    }
                    endpoint
                        .connect_with(config, SocketAddr::new(addr, port), &server_name)
                        .map_err(|error| Http3Error::Connect(error.to_string()))?
                        .await
                        .map_err(|error| Http3Error::Handshake(error.to_string()))
                });
            }

            let mut last_error = None;
            while let Some(result) = attempts.next().await {
                match result {
                    Ok(connection) => return Ok(connection),
                    Err(error) => last_error = Some(error),
                }
            }
            Err(last_error.unwrap_or_else(|| Http3Error::Connect("no addresses to connect".into())))
        })
        .await??;

        let negotiated = connection
            .handshake_data()
            .and_then(|data| data.downcast::<tls::HandshakeData>().ok())
            .and_then(|data| data.protocol);
        if negotiated.as_deref() != Some(b"h3") {
            connection.close(0, b"http/3 not negotiated");
            return Err(Error::Http3(Http3Error::NoSupportedProtocol));
        }

        let client = at(
            deadline,
            TimeoutPhase::Connect,
            Client::connect(
                connection.clone(),
                self.inner.config.max_field_section_size,
                self.inner.config.qpack_max_table_capacity,
            ),
        )
        .await??;

        Ok(Arc::new(H3Conn {
            connection,
            client,
            target: target.clone(),
            stream_sem: Arc::new(Semaphore::new(self.inner.config.max_concurrent_streams.max(1))),
            in_flight: AtomicUsize::new(0),
            last_used: Mutex::new(Instant::now()),
            _permit: permit,
        }))
    }

    fn endpoint(&self) -> Result<Endpoint, Error> {
        let mut slot = self
            .inner
            .endpoint
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(endpoint) = slot.as_ref() {
            return Ok(endpoint.clone());
        }
        let endpoint = build_endpoint().map_err(|error| Error::Http3(Http3Error::Connect(error)))?;
        *slot = Some(endpoint.clone());
        Ok(endpoint)
    }

    fn client_config(&self) -> Result<quic::ClientConfig, Error> {
        let mut slot = self
            .inner
            .client_config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(config) = slot.as_ref() {
            return Ok(config.clone());
        }
        let config = self.build_client_config()?;
        *slot = Some(config.clone());
        Ok(config)
    }

    fn build_client_config(&self) -> Result<quic::ClientConfig, Error> {
        let mut tls = (**self.inner.connector.tls()).clone();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        tls.enable_early_data = false;

        let crypto = tls::QuicClientConfig::new(Arc::new(tls))
            .map_err(|error| Error::Http3(Http3Error::Connect(error.to_string())))?;
        let mut client_config = quic::ClientConfig::new(Arc::new(crypto));

        let idle = IdleTimeout::try_from(self.inner.config.idle_timeout)
            .map_err(|error| Error::Http3(Http3Error::Connect(error.to_string())))?;
        let mut transport = quic::TransportConfig::default();
        transport.max_idle_timeout(Some(idle));
        transport.keep_alive_interval(None);
        transport.datagram_receive_buffer_size(None);
        transport.max_concurrent_bidi_streams(VarInt::from_u32(0));
        transport.max_concurrent_uni_streams(VarInt::from_u32(8));
        transport.receive_window(VarInt::from_u32(8 * 1024 * 1024));
        client_config.transport_config(Arc::new(transport));
        Ok(client_config)
    }

    fn existing_origin(&self, origin: &Origin) -> Option<Arc<OriginState>> {
        self.inner
            .origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&origin.host)
            .and_then(|by_port| by_port.get(&origin.port))
            .cloned()
    }

    fn origin_state(&self, origin: &Origin) -> Arc<OriginState> {
        let mut origins = self
            .inner
            .origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = origins.get(&origin.host).and_then(|by_port| by_port.get(&origin.port)) {
            return state.clone();
        }
        if Self::origin_count(&origins) >= MAX_ORIGINS {
            let now = Instant::now();
            origins.retain(|_, by_port| {
                by_port.retain(|_, state| {
                    let backoff = state
                        .backoff_until
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .is_some_and(|until| until > now);
                    let has_connection = state
                        .conn
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .is_some();
                    Arc::strong_count(state) > 1 || backoff || has_connection
                });
                !by_port.is_empty()
            });
        }
        if Self::origin_count(&origins) >= MAX_ORIGINS {
            // Still full of live origins. Use an uncached state for this
            // request rather than growing without bound.
            return Arc::new(OriginState::new());
        }
        origins
            .entry(origin.host.clone())
            .or_default()
            .entry(origin.port)
            .or_insert_with(|| Arc::new(OriginState::new()))
            .clone()
    }

    fn origin_count(origins: &HashMap<String, HashMap<u16, Arc<OriginState>>>) -> usize {
        origins.values().map(HashMap::len).sum()
    }

    fn discovery_get(&self, origin: &Origin, now: Instant) -> Option<DiscoveryCache> {
        self.inner
            .discovery
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&origin.host)
            .and_then(|by_port| by_port.get(&origin.port))
            .filter(|cache| cache.expires > now)
            .cloned()
    }

    fn discovery_insert(&self, origin: &Origin, entry: DiscoveryCache, now: Instant) {
        let mut cache = self
            .inner
            .discovery
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Self::discovery_count(&cache) >= 1024 {
            cache.retain(|_, by_port| {
                by_port.retain(|_, entry| entry.expires > now);
                !by_port.is_empty()
            });
        }
        if Self::discovery_count(&cache) < 1024 {
            cache.entry(origin.host.clone()).or_default().insert(origin.port, entry);
        }
    }

    fn discovery_count(cache: &HashMap<String, HashMap<u16, DiscoveryCache>>) -> usize {
        cache.values().map(HashMap::len).sum()
    }

    fn invalidate_origin(&self, origin: &Origin, failed: &Arc<H3Conn>) {
        let state = self.origin_state(origin);
        let mut slot = state.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.as_ref().is_some_and(|current| Arc::ptr_eq(current, failed)) {
            *slot = None;
            drop(slot);
            failed.close();
        }
    }

    fn note_failure(&self, origin: &Origin) {
        let state = self.origin_state(origin);
        *state
            .backoff_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(Instant::now() + self.inner.config.negative_backoff);
    }

    fn note_success(&self, origin: &Origin) {
        if let Some(state) = self.existing_origin(origin) {
            *state
                .backoff_until
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    fn ensure_reaper(&self) {
        self.inner.reaper_started.call_once(|| {
            let inner = Arc::downgrade(&self.inner);
            tokio::spawn(reap_loop(inner));
        });
    }
}

fn build_endpoint() -> Result<Endpoint, String> {
    let mut last_error = None;
    for addr in ["[::]:0", "0.0.0.0:0"] {
        let Ok(addr) = addr.parse::<std::net::SocketAddr>() else {
            continue;
        };
        let socket = match std::net::UdpSocket::bind(addr) {
            Ok(socket) => socket,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        let Some(runtime) = quic::default_runtime() else {
            return Err("no async runtime for QUIC".to_string());
        };
        match Endpoint::new(quic::EndpointConfig::new(tls::reset_key()?), None, socket, runtime) {
            Ok(endpoint) => return Ok(endpoint),
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    Err(last_error.unwrap_or_else(|| "no usable UDP socket".to_string()))
}

async fn reap_loop(inner: Weak<Http3PoolInner>) {
    loop {
        let Some(strong) = inner.upgrade() else {
            return;
        };
        if strong.closed.load(Ordering::Acquire) {
            return;
        }
        let interval = strong
            .config
            .idle_timeout
            .clamp(Duration::from_millis(100), Duration::from_secs(30));
        drop(strong);
        tokio::time::sleep(interval).await;

        let Some(inner) = inner.upgrade() else {
            return;
        };
        let now = Instant::now();
        let timeout = inner.config.idle_timeout;
        let mut origins = inner.origins.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        origins.retain(|_, by_port| {
            by_port.retain(|_, state| {
                let backoff_active = state
                    .backoff_until
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_some_and(|until| until > now);
                let mut slot = state.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let remove = slot.as_ref().is_some_and(|conn| {
                    let idle =
                        now.duration_since(*conn.last_used.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
                    conn.is_closed() || (conn.in_flight.load(Ordering::Acquire) == 0 && idle > timeout)
                });
                if remove && let Some(conn) = slot.take() {
                    conn.close();
                }
                backoff_active || Arc::strong_count(state) > 1 || slot.is_some()
            });
            !by_port.is_empty()
        });
    }
}

fn is_private_or_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unspecified() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

fn shuffle(mut addrs: Vec<IpAddr>) -> Vec<IpAddr> {
    if addrs.len() < 2 {
        return addrs;
    }
    let mut rng = random::thread_rng();
    for i in (1..addrs.len()).rev() {
        let j = rng.random_range(0..=i);
        addrs.swap(i, j);
    }
    addrs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_origin_is_unbracketed() {
        let url = Url::parse("https://[2001:db8::1]:8443/").unwrap();
        let origin = Origin::from_url(&url).unwrap();
        assert_eq!(origin.host, "2001:db8::1");
        assert_eq!(origin.port, 8443);
        assert_eq!(Target::origin(&origin).host, "2001:db8::1");
    }

    #[test]
    fn ipv6_default_port_origin() {
        let url = Url::parse("https://[::1]/").unwrap();
        let origin = Origin::from_url(&url).unwrap();
        assert_eq!(origin.host, "::1");
        assert_eq!(origin.port, 443);
    }
}
