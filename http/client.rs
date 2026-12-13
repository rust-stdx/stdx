//! Client construction and the request execution loop.

use std::{collections::HashSet, future::Future, path::PathBuf, sync::Arc, time::Duration};

use bytes::Bytes;
use futures_util::StreamExt;
use tokio::sync::Notify;
use url::Url;

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
use crate::http3::{Http3, Http3Config, Http3Pool};
use crate::{
    connector::{Connector, PoolKey, PoolTarget, authority_of},
    dns::{DnsResolver, DnsSource},
    error::{Error, TimeoutPhase},
    http_types::{
        HeaderMap, HeaderName, HeaderValue, Method, Request as HttpRequest, Response, StatusCode, Uri, Version,
        header::{CONNECTION, HOST, LOCATION},
    },
    http1,
    pool::{ConnLease, Pool, PoolSettings},
    redirect::RedirectPolicy,
    request::{ClientOptions, FramingPolicy, Override, RequestBody},
    response::{BodyGuard, ResponseBody},
    timeout::{Deadlines, deadline_after, min_deadline},
};

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
type Http3Selection = Http3;
#[cfg(not(all(feature = "http3", not(target_arch = "wasm32"))))]
#[derive(Clone, Copy, Debug, Default)]
struct Http3Selection;

const DEFAULT_DNS_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_TLS_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_HEADERS_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_MAX_CONNECTIONS_PER_HOST: usize = 512;
const DEFAULT_MAX_IDLE_PER_HOST: usize = 64;
const DEFAULT_MAX_IDLE_CONNECTIONS: usize = 512;
const MAX_REDIRECT_BODY_DRAIN: usize = 64 * 1024;
/// Upper bound on user-supplied request/default headers. The header map has a
/// larger global limit; enforce a smaller, predictable client limit first.
const MAX_REQUEST_HEADERS: usize = 1024;

/// A clonable, concurrency-safe HTTP client.
///
/// Build one with [`Client::new`] (which returns a [`ClientBuilder`]) or use
/// [`Client::default`]. Clones share the same connection pool.
#[derive(Clone)]
pub struct Client {
    inner: Arc<ClientInner>,
}

struct ClientInner {
    config: Config,
    pool: Pool,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3: Option<Arc<Http3Pool>>,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_mode: Http3,
}

struct Config {
    base_url: Option<Url>,
    default_headers: HeaderMap,
    total_timeout: Option<Duration>,
    acquire_timeout: Option<Duration>,
    headers_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    redirect_policy: RedirectPolicy,
    framing_policy: FramingPolicy,
    max_response_body_size: Option<usize>,
    unix_socket: Option<PathBuf>,
}

/// A fluent client builder.
///
/// Created by [`Client::new`]. The only fallible step is [`build`](Self::build).
#[derive(Clone)]
pub struct ClientBuilder {
    base_url: Option<String>,
    default_headers: Vec<(String, String)>,
    total_timeout: Option<Duration>,
    dns_timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    tls_timeout: Option<Duration>,
    acquire_timeout: Option<Duration>,
    headers_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    pool_idle_timeout: Option<Duration>,
    max_connections_per_host: usize,
    max_idle_per_host: usize,
    max_idle_connections: usize,
    redirect_policy: RedirectPolicy,
    framing_policy: FramingPolicy,
    max_response_body_size: Option<usize>,
    unix_socket: Option<PathBuf>,
    dns_resolver: Option<Arc<dyn DnsResolver>>,
    #[cfg(feature = "dns")]
    dns_config: Option<::dns::ResolverConfig>,
    #[cfg(feature = "dns")]
    dns_options: Option<::dns::ResolverOptions>,
    #[cfg(feature = "dns")]
    doh_server: Option<::dns::NameServer>,
    root_certificates: Vec<rustls::pki_types::CertificateDer<'static>>,
    http2: bool,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3: Http3,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_discovery: bool,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_optimistic: bool,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_race_delay: Duration,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_grace: Duration,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_negative_backoff: Duration,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_idle_timeout: Duration,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_max_field_section_size: usize,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_qpack_max_table_capacity: usize,
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    http3_max_concurrent_streams: usize,
}

impl Default for ClientBuilder {
    fn default() -> Self {
        ClientBuilder {
            base_url: None,
            default_headers: Vec::new(),
            total_timeout: None,
            dns_timeout: Some(DEFAULT_DNS_TIMEOUT),
            connect_timeout: Some(DEFAULT_CONNECT_TIMEOUT),
            tls_timeout: Some(DEFAULT_TLS_TIMEOUT),
            acquire_timeout: Some(DEFAULT_ACQUIRE_TIMEOUT),
            headers_timeout: Some(DEFAULT_HEADERS_TIMEOUT),
            write_timeout: Some(DEFAULT_WRITE_TIMEOUT),
            read_timeout: Some(DEFAULT_READ_TIMEOUT),
            pool_idle_timeout: Some(DEFAULT_POOL_IDLE_TIMEOUT),
            max_connections_per_host: DEFAULT_MAX_CONNECTIONS_PER_HOST,
            max_idle_per_host: DEFAULT_MAX_IDLE_PER_HOST,
            max_idle_connections: DEFAULT_MAX_IDLE_CONNECTIONS,
            redirect_policy: RedirectPolicy::default(),
            framing_policy: FramingPolicy::default(),
            max_response_body_size: None,
            unix_socket: None,
            dns_resolver: None,
            #[cfg(feature = "dns")]
            dns_config: None,
            #[cfg(feature = "dns")]
            dns_options: None,
            #[cfg(feature = "dns")]
            doh_server: None,
            root_certificates: Vec::new(),
            http2: cfg!(feature = "http2"),
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3: Http3::Auto,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_discovery: true,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_optimistic: true,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_race_delay: crate::http3::DEFAULT_HTTP3_RACE_DELAY,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_grace: crate::http3::DEFAULT_HTTP3_GRACE,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_negative_backoff: crate::http3::DEFAULT_HTTP3_NEGATIVE_BACKOFF,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_idle_timeout: crate::http3::DEFAULT_HTTP3_IDLE_TIMEOUT,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_max_field_section_size: crate::http3::DEFAULT_HTTP3_MAX_FIELD_SECTION_SIZE,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_qpack_max_table_capacity: crate::http3::qpack::DEFAULT_MAX_TABLE_CAPACITY,
            #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
            http3_max_concurrent_streams: crate::http3::DEFAULT_HTTP3_MAX_CONCURRENT_STREAMS,
        }
    }
}

impl ClientBuilder {
    /// Sets the base URL used to resolve relative request paths.
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// Adds a default header applied to every request unless overridden.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_headers.push((name.into(), value.into()));
        self
    }

    /// Adds several default headers.
    pub fn headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in headers {
            self.default_headers.push((name.into(), value.into()));
        }
        self
    }

    /// Sets the total request timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = Some(timeout);
        self
    }

    /// Disables the total request timeout.
    pub fn no_timeout(mut self) -> Self {
        self.total_timeout = None;
        self
    }

    /// Sets the DNS lookup timeout.
    pub fn dns_timeout(mut self, timeout: Duration) -> Self {
        self.dns_timeout = Some(timeout);
        self
    }

    /// Disables the DNS lookup timeout.
    pub fn no_dns_timeout(mut self) -> Self {
        self.dns_timeout = None;
        self
    }

    /// Sets the TCP connect timeout, including the happy-eyeballs race.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Disables the TCP connect timeout.
    pub fn no_connect_timeout(mut self) -> Self {
        self.connect_timeout = None;
        self
    }

    /// Sets the TLS handshake timeout.
    pub fn tls_timeout(mut self, timeout: Duration) -> Self {
        self.tls_timeout = Some(timeout);
        self
    }

    /// Disables the TLS handshake timeout.
    pub fn no_tls_timeout(mut self) -> Self {
        self.tls_timeout = None;
        self
    }

    /// Sets how long to wait for a pooled connection or an HTTP/3 stream permit.
    pub fn acquire_timeout(mut self, timeout: Duration) -> Self {
        self.acquire_timeout = Some(timeout);
        self
    }

    /// Disables the pool-acquisition timeout.
    pub fn no_acquire_timeout(mut self) -> Self {
        self.acquire_timeout = None;
        self
    }

    /// Sets how long to wait for response headers after the request body has
    /// been handed to the protocol encoder.
    pub fn headers_timeout(mut self, timeout: Duration) -> Self {
        self.headers_timeout = Some(timeout);
        self
    }

    /// Disables the response-headers timeout.
    pub fn no_headers_timeout(mut self) -> Self {
        self.headers_timeout = None;
        self
    }

    /// Sets how long the request may wait for the protocol encoder to accept
    /// it: a pending HTTP/2 stream slot, HTTP/3 stream credit, or a blocked
    /// request-body write.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    /// Disables the request-write timeout.
    pub fn no_write_timeout(mut self) -> Self {
        self.write_timeout = None;
        self
    }

    /// Sets how long a response-body read may remain idle.
    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = Some(timeout);
        self
    }

    /// Disables the response-body read timeout.
    pub fn no_read_timeout(mut self) -> Self {
        self.read_timeout = None;
        self
    }

    /// Sets how long an idle pooled connection is kept.
    pub fn pool_idle_timeout(mut self, timeout: Duration) -> Self {
        self.pool_idle_timeout = Some(timeout);
        self
    }

    /// Disables idle connection expiry.
    pub fn no_pool_idle_timeout(mut self) -> Self {
        self.pool_idle_timeout = None;
        self
    }

    /// Sets the maximum number of connections per host, including dialing,
    /// active, and idle connections. `0` means unlimited.
    ///
    /// WebSocket connections also count against this limit.
    pub fn max_connections_per_host(mut self, max: usize) -> Self {
        self.max_connections_per_host = max;
        self
    }

    /// Sets the maximum number of idle connections kept per host. `0` disables
    /// keeping idle connections.
    pub fn max_idle_per_host(mut self, max: usize) -> Self {
        self.max_idle_per_host = max;
        self
    }

    /// Sets the maximum number of idle connections across all hosts. `0` means
    /// unlimited.
    pub fn max_idle_connections(mut self, max: usize) -> Self {
        self.max_idle_connections = max;
        self
    }

    /// Sets the redirect policy.
    pub fn redirect_policy(mut self, policy: RedirectPolicy) -> Self {
        self.redirect_policy = policy;
        self
    }

    /// Sets an optional maximum response body size for buffered bodies.
    ///
    /// This applies to [`Response::bytes`](crate::Response::bytes) and
    /// [`Response::text`](crate::Response::text). Streaming through
    /// [`Response::into_stream`](crate::Response::into_stream) is unaffected.
    pub fn max_response_body_size(mut self, limit: usize) -> Self {
        self.max_response_body_size = Some(limit);
        self
    }

    /// Sends all requests over a Unix domain socket.
    ///
    /// This disables DNS, TCP, TLS, HTTP/2, and HTTP/3 for this client. Request
    /// URLs must use the `http` scheme; the host and port are used only for
    /// relative URL resolution, the `Host` header, and connection pooling.
    ///
    /// The socket is opened lazily on the first request. A missing or
    /// inaccessible socket produces [`Error::Connect`] on that request.
    pub fn unix_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.unix_socket = Some(path.into());
        self
    }

    /// Sets the default request framing policy.
    ///
    /// [`FramingPolicy::Verbatim`] is intended for server-correctness tests and
    /// disables connection reuse, automatic retries, and redirect following.
    pub fn framing_policy(mut self, policy: FramingPolicy) -> Self {
        self.framing_policy = policy;
        self
    }

    /// Uses a custom DNS resolver.
    pub fn dns_resolver(mut self, resolver: impl DnsResolver + 'static) -> Self {
        self.dns_resolver = Some(Arc::new(resolver));
        self
    }

    /// Uses an explicit DNS resolver configuration.
    ///
    /// DoH name servers in the configuration use the client's HTTP/2 and
    /// HTTP/3 stacks. Use [`dns_options`](Self::dns_options) to override the
    /// resolver timeout, cache, or lookup strategy.
    ///
    /// This takes precedence over [`doh`](Self::doh). Use
    /// [`dns_resolver`](Self::dns_resolver) instead for a fully custom
    /// resolver.
    #[cfg(feature = "dns")]
    pub fn dns_config(mut self, config: ::dns::ResolverConfig) -> Self {
        self.dns_config = Some(config);
        self
    }

    /// Sets resolver options used with [`dns_config`](Self::dns_config) or
    /// [`doh`](Self::doh).
    ///
    /// Without either of those, the options are applied to a resolver built
    /// from the current system configuration. That resolver does not reload
    /// `/etc/resolv.conf`; let `http` build the default system resolver to
    /// keep automatic reloads.
    #[cfg(feature = "dns")]
    pub fn dns_options(mut self, options: ::dns::ResolverOptions) -> Self {
        self.dns_options = Some(options);
        self
    }

    /// Resolves names through a DNS-over-HTTPS server.
    ///
    /// The name server must use `dns::NameServerProtocol::Https`. The other
    /// search and resolver options are taken from the system configuration.
    ///
    /// This overrides the default system resolver. Use
    /// [`dns_resolver`](Self::dns_resolver) instead for a fully custom
    /// resolver.
    #[cfg(feature = "dns")]
    pub fn doh(mut self, name_server: ::dns::NameServer) -> Self {
        self.doh_server = Some(name_server);
        self
    }

    /// Adds a trusted root certificate.
    pub fn add_root_certificate(mut self, certificate: rustls::pki_types::CertificateDer<'static>) -> Self {
        self.root_certificates.push(certificate);
        self
    }

    /// Enables or disables HTTP/2 negotiation for regular HTTP requests.
    ///
    /// WebSocket connections choose their HTTP version per request with
    /// [`WebSocketRequest::http2`](crate::WebSocketRequest::http2).
    #[cfg(feature = "http2")]
    pub fn http2(mut self, enabled: bool) -> Self {
        self.http2 = enabled;
        self
    }

    /// Sets the HTTP/3 mode for requests that do not override it.
    ///
    /// [`Http3::Auto`] prefers HTTP/3 when an origin advertises it through an
    /// HTTPS DNS record or `Alt-Svc`, and otherwise optimistically races QUIC
    /// against TCP. [`Http3::Required`] fails instead of falling back.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3(mut self, mode: Http3) -> Self {
        self.http3 = mode;
        self
    }

    /// Enables or disables HTTPS DNS and `Alt-Svc` discovery for HTTP/3.
    ///
    /// Disabling discovery leaves optimistic racing controlled by
    /// [`http3_optimistic`](Self::http3_optimistic).
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_discovery(mut self, enabled: bool) -> Self {
        self.http3_discovery = enabled;
        self
    }

    /// Enables or disables optimistic QUIC racing when no discovery hint is
    /// available.
    ///
    /// This is enabled by default. An origin that loses a race is put into a
    /// negative-backoff cache, so repeated requests do not keep racing QUIC.
    /// The first request to a TCP-only origin can add up to
    /// [`http3_grace`](Self::http3_grace) of latency.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_optimistic(mut self, enabled: bool) -> Self {
        self.http3_optimistic = enabled;
        self
    }

    /// Sets the head start given to QUIC when an origin advertises HTTP/3.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_race_delay(mut self, delay: Duration) -> Self {
        self.http3_race_delay = delay.min(Duration::from_secs(10 * 365 * 24 * 60 * 60));
        self
    }

    /// Sets how long to wait for QUIC after TCP has already connected.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_grace(mut self, grace: Duration) -> Self {
        self.http3_grace = grace.min(Duration::from_secs(10 * 365 * 24 * 60 * 60));
        self
    }

    /// Sets the idle timeout for HTTP/3 connections.
    ///
    /// Zero is treated as one millisecond.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_idle_timeout(mut self, timeout: Duration) -> Self {
        self.http3_idle_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    /// Sets how long a failed HTTP/3 attempt suppresses optimistic racing for
    /// the same origin.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_negative_backoff(mut self, backoff: Duration) -> Self {
        self.http3_negative_backoff = backoff.min(Duration::from_secs(10 * 365 * 24 * 60 * 60));
        self
    }

    /// Sets the maximum number of concurrent HTTP/3 request streams per
    /// origin.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_max_concurrent_streams(mut self, streams: usize) -> Self {
        self.http3_max_concurrent_streams = streams.min(tokio::sync::Semaphore::MAX_PERMITS);
        self
    }

    /// Sets the maximum decoded response header section accepted over HTTP/3.
    ///
    /// Values are clamped to `1..=512 KiB`. This bounds the decoded header
    /// bytes; the field *count* is separately capped by the QPACK decoder.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_max_field_section_size(mut self, bytes: usize) -> Self {
        self.http3_max_field_section_size = bytes.clamp(1, 512 * 1024);
        self
    }

    /// Sets the QPACK dynamic table capacity advertised over HTTP/3.
    ///
    /// The default is 4096 bytes. A value of zero disables the dynamic table,
    /// restoring stateless QPACK decoding. Values are clamped to
    /// `0..=1 MiB`.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub fn http3_qpack_max_table_capacity(mut self, bytes: usize) -> Self {
        self.http3_qpack_max_table_capacity = bytes.min(1024 * 1024);
        self
    }

    /// Builds the client.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid base URL, invalid default header, an
    /// invalid root certificate, or an unsupported TLS configuration.
    pub fn build(self) -> Result<Client, Error> {
        let base_url = match self.base_url {
            Some(base_url) => Some(Url::parse(&base_url)?),
            None => None,
        };

        if self.default_headers.len() > MAX_REQUEST_HEADERS {
            return Err(Error::TooManyHeaders {
                limit: MAX_REQUEST_HEADERS,
            });
        }
        let mut default_headers = HeaderMap::new();
        for (name, value) in self.default_headers {
            let name = HeaderName::from_bytes(name.as_bytes())?;
            let value = HeaderValue::from_str(&value)?;
            default_headers
                .try_append(name, value)
                .map_err(|_| Error::TooManyHeaders {
                    limit: MAX_REQUEST_HEADERS,
                })?;
        }

        let mut roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        for certificate in &self.root_certificates {
            roots
                .add(certificate.clone())
                .map_err(|error| Error::InvalidResponse(format!("invalid root certificate: {error}")))?;
        }

        let provider = Arc::new(crypto_rustls::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = if self.http2 {
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        } else {
            vec![b"http/1.1".to_vec()]
        };

        #[cfg(feature = "dns")]
        let dns = match self.dns_resolver {
            Some(resolver) => DnsSource::explicit(resolver),
            None => {
                let dns_options = self.dns_options;
                if let Some(config) = self.dns_config {
                    let mut options = dns_options.unwrap_or_default();
                    if let Some(timeout) = self.dns_timeout {
                        options.timeout = timeout;
                    }
                    let transport = crate::dns::doh_transport(self.root_certificates.clone(), self.dns_timeout);
                    DnsSource::explicit(Arc::new(
                        ::dns::Resolver::with_options(config, options).with_doh_transport(transport),
                    ))
                } else if let Some(name_server) = self.doh_server {
                    if !matches!(name_server.protocol, ::dns::NameServerProtocol::Https(_)) {
                        return Err(Error::Dns(Box::new(::dns::Error::Config(
                            "ClientBuilder::doh requires an HTTPS name server".to_owned(),
                        ))));
                    }
                    let (mut config, system_options) = ::dns::system_config();
                    config.name_servers = vec![name_server];
                    let mut options = dns_options.unwrap_or(system_options);
                    if let Some(timeout) = self.dns_timeout {
                        options.timeout = timeout;
                    }
                    let transport = crate::dns::doh_transport(self.root_certificates.clone(), self.dns_timeout);
                    DnsSource::explicit(Arc::new(
                        ::dns::Resolver::with_options(config, options).with_doh_transport(transport),
                    ))
                } else if let Some(options) = dns_options {
                    let (config, _) = ::dns::system_config();
                    let mut options = options;
                    if let Some(timeout) = self.dns_timeout {
                        options.timeout = timeout;
                    }
                    let transport = crate::dns::doh_transport(self.root_certificates.clone(), self.dns_timeout);
                    DnsSource::explicit(Arc::new(
                        ::dns::Resolver::with_options(config, options).with_doh_transport(transport),
                    ))
                } else {
                    DnsSource::system(self.dns_timeout)
                }
            }
        };
        #[cfg(not(feature = "dns"))]
        let dns = match self.dns_resolver {
            Some(resolver) => DnsSource::explicit(resolver),
            None => DnsSource::system(self.dns_timeout),
        };
        let connector = Arc::new(Connector::new(
            dns,
            Arc::new(tls),
            self.dns_timeout,
            self.connect_timeout,
            self.tls_timeout,
            self.unix_socket.clone(),
            self.http2,
        ));
        let pool = Pool::new(
            connector.clone(),
            PoolSettings {
                max_connections_per_host: self.max_connections_per_host,
                max_idle_per_host: self.max_idle_per_host,
                max_idle_connections: self.max_idle_connections,
                pool_idle_timeout: self.pool_idle_timeout,
            },
        );

        #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
        let http3 = Some(Arc::new(Http3Pool::new(
            connector,
            pool.clone(),
            Http3Config {
                discovery: self.http3_discovery,
                optimistic: self.http3_optimistic,
                race_delay: self.http3_race_delay,
                grace: self.http3_grace,
                negative_backoff: self.http3_negative_backoff,
                idle_timeout: self.http3_idle_timeout,
                max_field_section_size: self.http3_max_field_section_size,
                qpack_max_table_capacity: self.http3_qpack_max_table_capacity,
                max_concurrent_streams: self.http3_max_concurrent_streams,
            },
        )));

        Ok(Client {
            inner: Arc::new(ClientInner {
                config: Config {
                    base_url,
                    default_headers,
                    total_timeout: self.total_timeout,
                    acquire_timeout: self.acquire_timeout,
                    headers_timeout: self.headers_timeout,
                    write_timeout: self.write_timeout,
                    read_timeout: self.read_timeout,
                    redirect_policy: self.redirect_policy,
                    framing_policy: self.framing_policy,
                    max_response_body_size: self.max_response_body_size,
                    unix_socket: self.unix_socket,
                },
                pool,
                #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
                http3,
                #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
                http3_mode: self.http3,
            }),
        })
    }
}

impl Client {
    /// Starts a client builder with default values.
    ///
    /// This intentionally returns a [`ClientBuilder`] rather than `Self`.
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> ClientBuilder {
        ClientBuilder::default()
    }

    /// Sends raw bytes over a fresh HTTP/1.1 connection and returns every
    /// response byte the server writes before closing.
    ///
    /// This is a server-correctness testing tool: the bytes are written
    /// verbatim, so they may contain invalid header syntax, conflicting
    /// framing, or request-smuggling payloads that [`Request`](crate::Request) cannot express.
    /// The connection is never pooled, reused, retried, or redirected, it does
    /// not count against the per-host connection limit, and the response is
    /// not parsed. DNS, TCP, and TLS still use the client's configured
    /// resolver, roots, and timeouts.
    ///
    /// Reading stops at EOF or at the configured
    /// [`ClientBuilder::max_response_body_size`] limit (8 MiB by default for
    /// this method). A server that keeps the connection open until the read
    /// timeout produces [`Error::Timeout`] with [`TimeoutPhase::Read`].
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid URL or scheme, DNS/TCP/TLS failures,
    /// timeouts, and I/O failures.
    pub async fn send_raw_http1(&self, url: impl AsRef<str>, request: impl Into<Bytes>) -> Result<Bytes, Error> {
        let mut connection = self.open_raw_http1(url.as_ref()).await?;
        connection.write_all(&request.into()).await?;
        connection.flush().await?;
        connection.read_to_end().await
    }

    pub(crate) async fn open_raw_http1(&self, url: &str) -> Result<crate::testing::RawHttp1Connection, Error> {
        let url = self.resolve_url(url)?;
        let key = PoolKey::from_url(&url)?;
        let total = deadline_after(self.inner.config.total_timeout);
        let io = self.inner.pool.connect_raw(&key, total).await?;
        let cap = self.inner.config.max_response_body_size.unwrap_or(8 * 1024 * 1024);
        Ok(crate::testing::RawHttp1Connection::new(
            io,
            total,
            self.inner.config.read_timeout,
            cap,
        ))
    }

    /// Sends a request.
    ///
    /// The client owns redirect handling, connection pooling, DNS, and
    /// timeouts. A 3xx response is returned as-is when the redirect policy is
    /// [`RedirectPolicy::None`] or when the redirect limit is exhausted.
    pub async fn send(&self, request: HttpRequest) -> Result<Response, Error> {
        if let Some(error) = request.client_options().and_then(|options| options.error.clone()) {
            return Err(error.into());
        }
        let options = request.client_options().cloned().unwrap_or_default();
        let deadlines = self.deadlines(&request);
        let mut url = self.resolve_url(request.url())?;
        let mut method = request.method().clone();
        let mut headers = self.build_headers(&request)?;
        let selection = self.http3_selection(&request);
        let mut body = request.into_body();
        let policy = options.redirect_policy.unwrap_or(self.inner.config.redirect_policy);
        let framing = options.framing_policy.unwrap_or(self.inner.config.framing_policy);
        let effective_policy = if framing == FramingPolicy::Verbatim {
            RedirectPolicy::None
        } else {
            policy
        };
        let mut redirects = 0usize;
        let mut retried_stale = false;

        loop {
            let replay = body.try_clone();
            let result = self
                .send_once(
                    url.clone(),
                    method.clone(),
                    headers.clone(),
                    body,
                    deadlines,
                    selection,
                    framing,
                )
                .await;

            let response = match result {
                Ok(response) => {
                    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
                    if let Some(http3) = &self.inner.http3
                        && let Some(url) = response.url()
                    {
                        http3.observe_response(url, response.headers());
                    }
                    response
                }
                Err(error)
                    if !retried_stale
                        && replay.is_some()
                        && framing != FramingPolicy::Verbatim
                        && is_idempotent(&method)
                        && error.is_connection_closed() =>
                {
                    // A reused connection may have been closed by the peer just
                    // before the request was written. Retry idempotent requests
                    // once on a fresh connection when the body can be replayed.
                    retried_stale = true;
                    body = replay.expect("checked above");
                    continue;
                }
                Err(error) => return Err(error),
            };

            let Some(limit) = effective_policy.limit() else {
                return Ok(response);
            };
            if !is_redirect(response.status()) {
                return Ok(response);
            }

            if redirects >= limit {
                return Err(Error::TooManyRedirects {
                    limit,
                });
            }

            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let Some(location) = location else {
                return Ok(response);
            };

            let next_url = url.join(&location)?;
            let status = response.status();
            let (next_method, next_body) = redirect_method(&method, replay, status)?;
            drain(response).await;

            if origin(&url) != origin(&next_url) {
                strip_sensitive_headers(&mut headers);
            }
            if next_method != method && next_method == Method::GET {
                strip_content_headers(&mut headers);
            }

            url = next_url;
            method = next_method;
            body = next_body;
            redirects += 1;
            // A redirect is a new request. Do not carry the stale-connection
            // retry across it.
            retried_stale = false;
        }
    }

    pub(crate) fn deadlines(&self, request: &HttpRequest) -> Deadlines {
        let config = &self.inner.config;
        let default_options = ClientOptions::default();
        let options = request.client_options().unwrap_or(&default_options);
        let total = deadline_after(options.timeout.resolve(config.total_timeout));
        Deadlines {
            total,
            acquire: options.acquire_timeout.resolve(config.acquire_timeout),
            headers: options.headers_timeout.resolve(config.headers_timeout),
            write: options.write_timeout.resolve(config.write_timeout),
            read: options.read_timeout.resolve(config.read_timeout),
        }
    }

    fn resolve_url(&self, raw: &str) -> Result<Url, Error> {
        let url = match Url::parse(raw) {
            Ok(url) => url,
            Err(_) => match &self.inner.config.base_url {
                Some(base) => base.join(raw)?,
                None => return Err(Error::InvalidUrl(url::ParseError::RelativeUrlWithoutBase)),
            },
        };
        match url.scheme() {
            "http" | "https" => {}
            other => return Err(Error::UnsupportedScheme(other.to_string())),
        }
        if self.inner.config.unix_socket.is_some() && url.scheme() != "http" {
            return Err(Error::UnsupportedScheme(
                "Unix socket requests must use the http scheme".to_string(),
            ));
        }
        Ok(url)
    }

    fn build_headers(&self, request: &HttpRequest) -> Result<HeaderMap, Error> {
        if request.headers().len() > MAX_REQUEST_HEADERS {
            return Err(Error::TooManyHeaders {
                limit: MAX_REQUEST_HEADERS,
            });
        }
        let mut headers = self.inner.config.default_headers.clone();
        let mut replaced = HashSet::new();
        for (name, value) in request.headers() {
            if replaced.insert(name.clone()) {
                headers.remove(name);
            }
            headers
                .try_append(name.clone(), value.clone())
                .map_err(|_| Error::TooManyHeaders {
                    limit: MAX_REQUEST_HEADERS,
                })?;
        }
        Ok(headers)
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    fn http3_selection(&self, request: &HttpRequest) -> Http3Selection {
        request
            .client_options()
            .and_then(|options| options.http3)
            .unwrap_or(self.inner.http3_mode)
    }

    #[cfg(not(all(feature = "http3", not(target_arch = "wasm32"))))]
    fn http3_selection(&self, _request: &HttpRequest) -> Http3Selection {
        Http3Selection
    }

    async fn send_once(
        &self,
        url: Url,
        method: Method,
        headers: HeaderMap,
        body: RequestBody,
        deadlines: Deadlines,
        selection: Http3Selection,
        framing: FramingPolicy,
    ) -> Result<Response, Error> {
        #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
        {
            self.send_selected(url, method, headers, body, deadlines, selection, framing)
                .await
        }
        #[cfg(not(all(feature = "http3", not(target_arch = "wasm32"))))]
        {
            let _ = selection;
            self.send_tcp_once(url, method, headers, body, deadlines, framing).await
        }
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    async fn send_selected(
        &self,
        url: Url,
        method: Method,
        headers: HeaderMap,
        body: RequestBody,
        deadlines: Deadlines,
        selection: Http3Selection,
        framing: FramingPolicy,
    ) -> Result<Response, Error> {
        // Verbatim framing is sent over TCP by default. A caller that requires
        // HTTP/3 can still exercise an HTTP/3 server's framing checks.
        if framing == FramingPolicy::Verbatim && selection != Http3::Required {
            return self.send_tcp_once(url, method, headers, body, deadlines, framing).await;
        }
        let Some(http3) = &self.inner.http3 else {
            return self.send_tcp_once(url, method, headers, body, deadlines, framing).await;
        };
        if selection == Http3::Required {
            if method == Method::CONNECT {
                return Err(Error::Http3(crate::http3::Http3Error::InvalidResponse(
                    "CONNECT is not supported over HTTP/3".into(),
                )));
            }
            if url.scheme() != "https" {
                return Err(Error::Http3(crate::http3::Http3Error::RequiresTls));
            }
            if framing != FramingPolicy::Verbatim && crate::http3::request::host_override_conflicts(&url, &headers) {
                return Err(Error::Http3(crate::http3::Http3Error::InvalidResponse(
                    "HTTP/3 does not support overriding the Host header".into(),
                )));
            }
            return self.send_h3_once(url, method, headers, body, deadlines, framing).await;
        }
        if method == Method::CONNECT
            || url.scheme() != "https"
            || selection == Http3::Disabled
            || crate::http3::request::host_override_conflicts(&url, &headers)
        {
            return self.send_tcp_once(url, method, headers, body, deadlines, framing).await;
        }

        if http3.in_backoff(&url) {
            return self.send_tcp_once(url, method, headers, body, deadlines, framing).await;
        }

        let advertised = http3.advertised(&url, &deadlines).await;
        let optimistic = http3.config().optimistic;
        if !advertised && !optimistic {
            return self.send_tcp_once(url, method, headers, body, deadlines, framing).await;
        }

        let delay = if advertised {
            http3.config().race_delay
        } else {
            Duration::ZERO
        };
        let grace = http3.config().grace;

        // Race only connection establishment. Sending the request on both
        // transports would duplicate non-idempotent requests.
        enum Winner {
            Http3(crate::http3::connection::H3Connection),
            Tcp(ConnLease),
        }

        let winner = {
            let h3_url = url.clone();
            let tcp_url = url.clone();
            let mut h3 = Box::pin(http3.connect(&h3_url, &deadlines));
            let mut tcp = Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                self.acquire_tcp(&tcp_url, &deadlines).await
            });

            tokio::select! {
                h3_result = h3.as_mut() => match h3_result {
                    Ok(connection) => Winner::Http3(connection),
                    Err(_) => Winner::Tcp(tcp.as_mut().await?),
                },
                tcp_result = tcp.as_mut() => match tcp_result {
                    Ok(lease) => match tokio::time::timeout(grace, h3.as_mut()).await {
                        Ok(Ok(connection)) => Winner::Http3(connection),
                        _ => {
                            http3.suppress_origin(&url);
                            Winner::Tcp(lease)
                        }
                    },
                    Err(tcp_error) => {
                        if is_permanent_tcp_error(&tcp_error) {
                            return Err(tcp_error);
                        }
                        match h3.as_mut().await {
                            Ok(connection) => Winner::Http3(connection),
                            Err(_) => return Err(tcp_error),
                        }
                    }
                },
            }
        };

        match winner {
            Winner::Http3(connection) => {
                let h3 = http3
                    .send_on(connection, &url, method, &headers, body, &deadlines, framing)
                    .await?;
                Ok(h3_response(url, h3, deadlines, self.inner.config.max_response_body_size))
            }
            Winner::Tcp(lease) => {
                self.send_tcp_lease(url, method, headers, body, deadlines, lease, framing)
                    .await
            }
        }
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    async fn send_h3_once(
        &self,
        url: Url,
        method: Method,
        headers: HeaderMap,
        body: RequestBody,
        deadlines: Deadlines,
        framing: FramingPolicy,
    ) -> Result<Response, Error> {
        let http3 = self
            .inner
            .http3
            .as_ref()
            .ok_or(Error::Http3(crate::http3::Http3Error::Unsupported))?;
        let h3 = http3.send(&url, method, &headers, body, &deadlines, framing).await?;
        Ok(h3_response(url, h3, deadlines, self.inner.config.max_response_body_size))
    }

    async fn acquire_tcp(&self, url: &Url, deadlines: &Deadlines) -> Result<ConnLease, Error> {
        let target = PoolTarget::from_url(url)?;
        self.inner.pool.acquire(&target, deadlines).await
    }

    async fn send_tcp_once(
        &self,
        url: Url,
        method: Method,
        headers: HeaderMap,
        body: RequestBody,
        deadlines: Deadlines,
        framing: FramingPolicy,
    ) -> Result<Response, Error> {
        let lease = self.acquire_tcp(&url, &deadlines).await?;
        self.send_tcp_lease(url, method, headers, body, deadlines, lease, framing)
            .await
    }

    async fn send_tcp_lease(
        &self,
        url: Url,
        method: Method,
        headers: HeaderMap,
        body: RequestBody,
        deadlines: Deadlines,
        lease: ConnLease,
        framing: FramingPolicy,
    ) -> Result<Response, Error> {
        let authority = authority_of(&url);

        let mut path = url.path().to_string();
        if let Some(query) = url.query() {
            path.push('?');
            path.push_str(query);
        }
        let uri: Uri = crate::http_types::uri::parse_path_and_query(&path, false)
            .map_err(|error| Error::InvalidResponse(format!("invalid request URI: {error}")))?;

        match lease {
            ConnLease::Http1(mut lease) => {
                let mut request = HttpRequest::builder().method(method).uri(uri).body(body)?;
                *request.headers_mut() = headers;
                let request_close = has_connection_close(request.headers());
                let h1_framing = match framing {
                    FramingPolicy::Normalize => http1::RequestFraming::Normalize,
                    FramingPolicy::Verbatim => http1::RequestFraming::Verbatim,
                };
                let allow_reuse = framing == FramingPolicy::Normalize && !request_close;
                let done = Arc::new(Notify::new());
                let mut sender = lease.take_sender();
                let response = {
                    let future = async {
                        sender
                            .send_request_with(request, h1_framing, allow_reuse, authority.as_str(), done.clone())
                            .await
                            .map_err(Error::Http1)
                    };
                    match self.await_headers(future, done.clone(), &deadlines).await {
                        Ok(response) => response,
                        Err(error) => {
                            drop(lease);
                            return Err(error);
                        }
                    }
                };
                lease.put_sender(sender);
                if framing == FramingPolicy::Verbatim || !reusable_http1(response.version(), response.headers()) {
                    lease.mark_unreusable();
                }

                Ok(build_response_http1(
                    url,
                    response,
                    BodyGuard::Http1(lease),
                    deadlines,
                    self.inner.config.max_response_body_size,
                ))
            }
            #[cfg(feature = "http2")]
            ConnLease::Http2(lease) => {
                let mut request = HttpRequest::builder().method(method).uri(uri).body(body)?;
                *request.headers_mut() = headers;
                let sender = lease.sender();
                let done = Arc::new(Notify::new());
                let scheme = url.scheme().to_owned();
                let authority = authority.clone();
                let future = {
                    let done = done.clone();
                    let verbatim = framing == FramingPolicy::Verbatim;
                    async move {
                        if verbatim {
                            sender
                                .send_request_verbatim(request, scheme, authority, done)
                                .await
                                .map_err(Error::Http2)
                        } else {
                            sender
                                .send_request(request, scheme, authority, done)
                                .await
                                .map_err(Error::Http2)
                        }
                    }
                };
                let response = self.await_headers(future, done, &deadlines).await?;
                Ok(build_response_http2(
                    url,
                    response,
                    BodyGuard::Http2(lease),
                    deadlines,
                    self.inner.config.max_response_body_size,
                ))
            }
        }
    }

    pub(crate) async fn await_headers<F, R>(
        &self,
        future: F,
        body_done: Arc<Notify>,
        deadlines: &Deadlines,
    ) -> Result<R, Error>
    where
        F: Future<Output = Result<R, Error>>,
    {
        tokio::pin!(future);

        let headers_timeout = deadlines.headers;
        let total_deadline = deadlines.total;
        let write_deadline = min_deadline(deadline_after(deadlines.write), deadlines.total);

        let body_ready = body_done.notified();
        tokio::pin!(body_ready);
        let total_timer = async {
            match total_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => futures_util::future::pending::<()>().await,
            }
        };

        // Bound how long the request may wait for a stream slot or for the
        // protocol encoder to accept it. Without this, a peer SETTINGS with
        // MAX_CONCURRENT_STREAMS=0 (or zero flow-control credit) suppresses the
        // headers timeout forever.
        match write_deadline {
            Some(deadline) => {
                tokio::select! {
                    result = &mut future => return result,
                    _ = tokio::time::sleep_until(deadline) => {
                        return Err(Error::Timeout { phase: TimeoutPhase::Write });
                    }
                    _ = &mut body_ready => {}
                    _ = total_timer => {
                        return Err(Error::Timeout { phase: TimeoutPhase::Total });
                    }
                }
            }
            None => {
                tokio::select! {
                    result = &mut future => return result,
                    _ = &mut body_ready => {}
                    _ = total_timer => {
                        return Err(Error::Timeout { phase: TimeoutPhase::Total });
                    }
                }
            }
        }

        let headers_timer = async {
            match headers_timeout {
                Some(timeout) => tokio::time::sleep(timeout).await,
                None => futures_util::future::pending::<()>().await,
            }
        };

        let total_timer = async {
            match total_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => futures_util::future::pending::<()>().await,
            }
        };

        tokio::select! {
            result = &mut future => result,
            _ = headers_timer => Err(Error::Timeout { phase: TimeoutPhase::Headers }),
            _ = total_timer => Err(Error::Timeout { phase: TimeoutPhase::Total }),
        }
    }

    #[cfg(feature = "websocket")]
    pub(crate) fn pool(&self) -> &Pool {
        &self.inner.pool
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) fn http3_pool(&self) -> Option<&Arc<Http3Pool>> {
        self.inner.http3.as_ref()
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) fn http3_mode(&self) -> Http3 {
        self.inner.http3_mode
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) fn observe_alt_svc(&self, url: &Url, headers: &HeaderMap) {
        if let Some(http3) = &self.inner.http3 {
            http3.observe_response(url, headers);
        }
    }

    #[cfg(feature = "websocket")]
    pub(crate) fn default_headers(&self) -> &HeaderMap {
        &self.inner.config.default_headers
    }

    #[cfg(feature = "websocket")]
    pub(crate) fn base_url(&self) -> Option<&Url> {
        self.inner.config.base_url.as_ref()
    }
}

impl Default for Client {
    /// Builds a client with default values.
    ///
    /// # Panics
    ///
    /// This can only panic if the built-in TLS or client configuration becomes
    /// invalid, which is a compile-time invariant of this crate.
    fn default() -> Self {
        Client::new()
            .build()
            .expect("the built-in HTTP client configuration is valid")
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
fn h3_response(
    url: Url,
    h3: crate::http3::connection::H3Response,
    deadlines: Deadlines,
    max_body_size: Option<usize>,
) -> Response {
    let (body, parts) = crate::http3::body::H3Body::new(h3);
    let body = ResponseBody::new_h3(body, deadlines.total, deadlines.read, url, max_body_size);
    Response {
        status: parts.status,
        version: parts.version,
        headers: parts.headers,
        extensions: parts.extensions,
        body,
    }
}

#[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
fn is_permanent_tcp_error(error: &Error) -> bool {
    matches!(
        error,
        Error::Tls(_)
            | Error::Dns(_)
            | Error::InvalidUrl(_)
            | Error::UnsupportedScheme(_)
            | Error::InvalidHeaderName(_)
            | Error::InvalidHeaderValue(_)
            | Error::Http(_)
            | Error::Timeout { .. }
    ) || matches!(error, Error::Io(error) if error.kind() == std::io::ErrorKind::InvalidData)
}

fn build_response_http1(
    url: Url,
    response: http1::IncomingResponse,
    guard: BodyGuard,
    deadlines: Deadlines,
    max_body_size: Option<usize>,
) -> Response {
    let (parts, body) = response.into_parts();
    let body = ResponseBody::new_http1(body, guard, deadlines.total, deadlines.read, url, max_body_size);
    Response {
        status: parts.status,
        version: parts.version,
        headers: parts.headers,
        extensions: parts.extensions,
        body,
    }
}

#[cfg(feature = "http2")]
fn build_response_http2(
    url: Url,
    response: crate::http2::IncomingResponse,
    guard: BodyGuard,
    deadlines: Deadlines,
    max_body_size: Option<usize>,
) -> Response {
    let (parts, body) = response.into_parts();
    let body = ResponseBody::new_http2(body, guard, deadlines.total, deadlines.read, url, max_body_size);
    Response {
        status: parts.status,
        version: parts.version,
        headers: parts.headers,
        extensions: parts.extensions,
        body,
    }
}

fn has_connection_close(headers: &HeaderMap) -> bool {
    headers
        .get_all(crate::http_types::header::CONNECTION)
        .iter()
        .any(|value| {
            value
                .to_str()
                .ok()
                .is_some_and(|value| value.split(',').any(|token| token.trim().eq_ignore_ascii_case("close")))
        })
}

fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn redirect_method(
    method: &Method,
    replay: Option<RequestBody>,
    status: StatusCode,
) -> Result<(Method, RequestBody), Error> {
    match status {
        StatusCode::SEE_OTHER => {
            if method == Method::HEAD {
                Ok((Method::HEAD, RequestBody::empty()))
            } else {
                Ok((Method::GET, RequestBody::empty()))
            }
        }
        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND if method == Method::POST => {
            Ok((Method::GET, RequestBody::empty()))
        }
        _ => match replay {
            Some(body) => Ok((method.clone(), body)),
            None => Err(Error::NonReplayableBodyRedirect {
                status,
            }),
        },
    }
}

fn is_idempotent(method: &Method) -> bool {
    method.is_idempotent()
}

fn origin(url: &Url) -> (String, String, Option<u16>) {
    (
        url.scheme().to_string(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default(),
    )
}

fn strip_sensitive_headers(headers: &mut HeaderMap) {
    headers.remove(crate::http_types::header::AUTHORIZATION);
    headers.remove(crate::http_types::header::COOKIE);
    headers.remove(crate::http_types::header::PROXY_AUTHORIZATION);
    headers.remove(HOST);
}

fn strip_content_headers(headers: &mut HeaderMap) {
    let names: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("content-"))
        .cloned()
        .collect();
    for name in names {
        headers.remove(name);
    }
}

fn reusable_http1(version: Version, headers: &HeaderMap) -> bool {
    let mut keep_alive = false;
    let mut close = false;
    for value in headers.get_all(CONNECTION).iter() {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for token in value.split(',').map(str::trim) {
            if token.eq_ignore_ascii_case("keep-alive") {
                keep_alive = true;
            } else if token.eq_ignore_ascii_case("close") {
                close = true;
            }
        }
    }
    match version {
        Version::HTTP_10 => keep_alive && !close,
        _ => !close,
    }
}

async fn drain(response: Response) {
    let mut body = response.body;
    let mut drained = 0usize;
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(chunk) => {
                drained += chunk.len();
                if drained > MAX_REDIRECT_BODY_DRAIN {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

#[allow(dead_code)]
fn _assert_override_is_copy() {
    fn assert_copy<T: Copy>() {}
    assert_copy::<Override<Duration>>();
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Client>();
    assert_send_sync::<ClientBuilder>();
}
