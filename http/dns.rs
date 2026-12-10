//! DNS resolution for [`crate::Client`].
//!
//! The `dns` feature (enabled by default) supplies a default resolver from the
//! [`dns`] crate. Disabling it removes the dependency; in that case a custom
//! resolver must be installed with [`crate::ClientBuilder::dns_resolver`], or
//! requests to host names fail with a clear error.
//!
//! The resolver is built from the operating system configuration. If that
//! configuration cannot be read, the client falls back to Cloudflare's public
//! resolver so that [`crate::Client::default`] never fails to build.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
#[cfg(feature = "dns")]
use tokio::sync::OnceCell;

use crate::error::DnsError;

/// One HTTPS service binding record (RFC 9460).
///
/// The resolver follows `AliasMode` records itself, so records returned by
/// [`DnsResolver::lookup_https`] are always `ServiceMode` records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpsRecord {
    /// The record priority. Lower values are preferred.
    pub priority: u16,
    /// The effective target host name, or `None` for the owner name.
    pub target: Option<String>,
    /// The alternative port, or `None` for the origin port.
    pub port: Option<u16>,
    /// The advertised ALPN identifiers. An empty list means only the default
    /// HTTP ALPN set is available.
    pub alpn: Vec<String>,
    /// Whether the default HTTP ALPN set is unavailable.
    pub no_default_alpn: bool,
    /// IPv4 address hints.
    pub ipv4_hint: Vec<Ipv4Addr>,
    /// IPv6 address hints.
    pub ipv6_hint: Vec<Ipv6Addr>,
}

/// Resolves host names to IP addresses and HTTPS service bindings.
///
/// The default implementation is `dns::Resolver` when the `dns` feature is
/// enabled. Any resolver can be supplied to
/// [`crate::ClientBuilder::dns_resolver`].
pub trait DnsResolver: Send + Sync {
    /// Resolves `host` to one or more IP addresses.
    ///
    /// The returned list may contain both IPv4 and IPv6 addresses. The client
    /// shuffles the list before racing connection attempts.
    fn lookup_ip<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<IpAddr>, DnsError>>;

    /// Resolves HTTPS service binding records for `host`.
    ///
    /// The default implementation returns no records, which disables
    /// DNS-based HTTP/3 discovery for custom resolvers that do not implement
    /// it. Implementations must follow `AliasMode` chains (bounded) and return
    /// only compatible `ServiceMode` records.
    fn lookup_https<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<HttpsRecord>, DnsError>> {
        let _ = host;
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[cfg(feature = "dns")]
impl From<::dns::HttpsRecord> for HttpsRecord {
    fn from(record: ::dns::HttpsRecord) -> Self {
        HttpsRecord {
            priority: record.priority,
            target: record.target,
            port: record.port,
            alpn: record.alpn,
            no_default_alpn: record.no_default_alpn,
            ipv4_hint: record.ipv4_hint,
            ipv6_hint: record.ipv6_hint,
        }
    }
}

#[cfg(feature = "dns")]
impl DnsResolver for ::dns::Resolver {
    fn lookup_ip<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<IpAddr>, DnsError>> {
        Box::pin(async move {
            ::dns::Resolver::lookup_ip(self, host)
                .await
                .map_err(|error| Box::new(error) as DnsError)
        })
    }

    fn lookup_https<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<HttpsRecord>, DnsError>> {
        Box::pin(async move {
            let records = ::dns::Resolver::lookup_https(self, host)
                .await
                .map_err(|error| Box::new(error) as DnsError)?;
            Ok(records.into_iter().map(HttpsRecord::from).collect())
        })
    }
}

/// Where the client gets its resolver from.
pub(crate) enum DnsSource {
    /// A resolver explicitly supplied by the user.
    Explicit(Arc<dyn DnsResolver>),
    /// The system resolver, built lazily on first use.
    ///
    /// Building it lazily keeps [`crate::Client::default`] and
    /// [`crate::ClientBuilder::build`] usable outside a Tokio runtime.
    #[cfg(feature = "dns")]
    System {
        timeout: Option<Duration>,
        cell: OnceCell<Arc<dyn DnsResolver>>,
    },
    /// The `dns` feature is disabled and no custom resolver was supplied.
    #[cfg(not(feature = "dns"))]
    Missing,
}

impl DnsSource {
    pub(crate) fn explicit(resolver: Arc<dyn DnsResolver>) -> Self {
        DnsSource::Explicit(resolver)
    }

    pub(crate) fn system(timeout: Option<Duration>) -> Self {
        #[cfg(feature = "dns")]
        {
            DnsSource::System {
                timeout,
                cell: OnceCell::new(),
            }
        }
        #[cfg(not(feature = "dns"))]
        {
            let _ = timeout;
            DnsSource::Missing
        }
    }

    pub(crate) async fn get(&self) -> Result<Arc<dyn DnsResolver>, DnsError> {
        match self {
            DnsSource::Explicit(resolver) => Ok(resolver.clone()),
            #[cfg(feature = "dns")]
            DnsSource::System {
                timeout,
                cell,
            } => {
                let timeout = *timeout;
                let resolver = cell
                    .get_or_try_init(|| async move {
                        let built =
                            tokio::task::spawn_blocking(move || ::dns::Resolver::from_system_with_timeout(timeout))
                                .await
                                .map_err(|error| Box::new(error) as DnsError)?;
                        Ok::<Arc<dyn DnsResolver>, DnsError>(Arc::new(built))
                    })
                    .await?;
                Ok(resolver.clone())
            }
            #[cfg(not(feature = "dns"))]
            DnsSource::Missing => Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no DNS resolver configured; enable the `dns` feature or call ClientBuilder::dns_resolver",
            ))),
        }
    }
}

#[cfg(feature = "dns")]
pub(crate) fn doh_transport(
    roots: Vec<rustls::pki_types::CertificateDer<'static>>,
    timeout: Option<Duration>,
) -> Arc<dyn ::dns::DohTransport> {
    Arc::new(HttpDohTransport {
        roots,
        timeout,
        clients: std::sync::Mutex::new(std::collections::HashMap::new()),
    })
}

/// Rejects DoH endpoints that could alter the request authority or inject
/// control characters into the URL. Endpoints come from configuration, but
/// configuration is often assembled from environment variables or URIs.
#[cfg(feature = "dns")]
fn validate_endpoint(endpoint: &::dns::DohEndpoint<'_>) -> Result<(), ::dns::Error> {
    let forbidden = |byte: u8| byte.is_ascii_control() || byte == b' ' || byte == b'\t';

    if endpoint.server_name.is_empty()
        || endpoint
            .server_name
            .bytes()
            .any(|byte| forbidden(byte) || matches!(byte, b'/' | b'@' | b'?' | b'#' | b'[' | b']'))
    {
        return Err(::dns::Error::Doh("invalid DNS-over-HTTPS server name".to_owned()));
    }
    // A colon is valid only in an IPv6 literal. In a DNS name it would be
    // interpreted as a port separator when the URL is assembled.
    if endpoint.server_name.parse::<IpAddr>().is_err() && endpoint.server_name.contains(':') {
        return Err(::dns::Error::Doh("invalid DNS-over-HTTPS server name".to_owned()));
    }
    if !endpoint.path.starts_with('/')
        || endpoint
            .path
            .bytes()
            .any(|byte| forbidden(byte) || matches!(byte, b'?' | b'#'))
    {
        return Err(::dns::Error::Doh("invalid DNS-over-HTTPS path".to_owned()));
    }
    Ok(())
}

#[cfg(feature = "dns")]
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct DohKey {
    address: std::net::SocketAddr,
    server_name: String,
    path: String,
    protocol: ::dns::DohProtocol,
}

#[cfg(feature = "dns")]
struct HttpDohTransport {
    roots: Vec<rustls::pki_types::CertificateDer<'static>>,
    timeout: Option<Duration>,
    clients: std::sync::Mutex<std::collections::HashMap<DohKey, crate::Client>>,
}

#[cfg(feature = "dns")]
impl HttpDohTransport {
    fn client_for(
        &self,
        endpoint: &::dns::DohEndpoint<'_>,
        protocol: ::dns::DohProtocol,
    ) -> Result<crate::Client, ::dns::Error> {
        let key = DohKey {
            address: endpoint.address,
            server_name: endpoint.server_name.to_owned(),
            path: endpoint.path.to_owned(),
            protocol,
        };
        if let Some(client) = self
            .clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned()
        {
            return Ok(client);
        }

        let client = self.build_client(endpoint, protocol)?;
        self.clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, client.clone());
        Ok(client)
    }

    #[allow(unreachable_code, unused_assignments)]
    fn build_client(
        &self,
        endpoint: &::dns::DohEndpoint<'_>,
        protocol: ::dns::DohProtocol,
    ) -> Result<crate::Client, ::dns::Error> {
        let mut builder = crate::Client::new()
            .dns_resolver(FixedResolver {
                host: endpoint.server_name.to_owned(),
                address: endpoint.address.ip(),
            })
            .redirect_policy(crate::RedirectPolicy::None)
            .max_response_body_size(65_535);
        for certificate in &self.roots {
            builder = builder.add_root_certificate(certificate.clone());
        }
        if let Some(timeout) = self.timeout {
            builder = builder.timeout(timeout);
        }

        match protocol {
            ::dns::DohProtocol::Http2 => {
                #[cfg(feature = "http2")]
                {
                    builder = builder.http2(true);
                }
                #[cfg(not(feature = "http2"))]
                {
                    return Err(::dns::Error::Doh("HTTP/2 support is disabled".to_owned()));
                }
                #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
                {
                    builder = builder.http3(crate::Http3::Disabled);
                }
            }
            ::dns::DohProtocol::Http3 => {
                #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
                {
                    builder = builder.http3(crate::Http3::Required).http3_discovery(false);
                }
                #[cfg(not(all(feature = "http3", not(target_arch = "wasm32"))))]
                {
                    return Err(::dns::Error::Doh("HTTP/3 support is disabled".to_owned()));
                }
            }
            ::dns::DohProtocol::Http3WithHttp2Fallback => {
                #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
                {
                    builder = builder.http3(crate::Http3::Required).http3_discovery(false);
                }
                #[cfg(not(all(feature = "http3", not(target_arch = "wasm32"))))]
                {
                    return Err(::dns::Error::Doh("HTTP/3 support is disabled".to_owned()));
                }
            }
        }

        builder.build().map_err(|error| ::dns::Error::Doh(error.to_string()))
    }

    async fn exchange_with(
        &self,
        endpoint: &::dns::DohEndpoint<'_>,
        query: &[u8],
        protocol: ::dns::DohProtocol,
    ) -> Result<::dns::DohResponse, ::dns::Error> {
        validate_endpoint(endpoint)?;
        let client = self.client_for(endpoint, protocol)?;
        let host = match endpoint.server_name.parse::<IpAddr>() {
            Ok(IpAddr::V6(address)) => format!("[{address}]"),
            Ok(IpAddr::V4(address)) => address.to_string(),
            Err(_) => endpoint.server_name.to_owned(),
        };
        let authority = if endpoint.address.port() == 443 {
            host
        } else {
            format!("{host}:{}", endpoint.address.port())
        };
        let url = format!("https://{authority}{}", endpoint.path);
        let request = crate::Request::new(crate::Method::POST, url)
            .map_err(|error| ::dns::Error::Doh(error.to_string()))?
            .header("content-type", "application/dns-message")
            .header("accept", "application/dns-message")
            .with_body(query.to_vec());
        let response = client
            .send(request)
            .await
            .map_err(|error| ::dns::Error::Doh(error.to_string()))?;
        if !response.status().is_success() {
            return Err(::dns::Error::Doh(format!(
                "DNS-over-HTTPS server returned {}",
                response.status()
            )));
        }
        let Some(value) = response.headers().get("content-type") else {
            return Err(::dns::Error::Doh("DNS-over-HTTPS response is missing content-type".to_owned()));
        };
        let value = value.to_str().map_err(|error| ::dns::Error::Doh(error.to_string()))?;
        let mime = value.split(';').next().unwrap_or_default().trim();
        if !mime.eq_ignore_ascii_case("application/dns-message") {
            return Err(::dns::Error::Doh(format!("unexpected DNS-over-HTTPS content type `{value}`")));
        }
        let age = response
            .headers()
            .get("age")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let body = response
            .bytes()
            .await
            .map_err(|error| ::dns::Error::Doh(error.to_string()))?;
        Ok(::dns::DohResponse {
            body,
            age,
        })
    }
}

#[cfg(feature = "dns")]
impl ::dns::DohTransport for HttpDohTransport {
    fn exchange<'a>(
        &'a self,
        endpoint: &'a ::dns::DohEndpoint<'a>,
        query: &'a [u8],
    ) -> ::dns::BoxFuture<'a, Result<::dns::DohResponse, ::dns::Error>> {
        Box::pin(async move {
            match endpoint.protocol {
                ::dns::DohProtocol::Http2 => self.exchange_with(endpoint, query, ::dns::DohProtocol::Http2).await,
                ::dns::DohProtocol::Http3 => self.exchange_with(endpoint, query, ::dns::DohProtocol::Http3).await,
                ::dns::DohProtocol::Http3WithHttp2Fallback => {
                    // Leave room for the HTTP/2 fallback inside the resolver's
                    // overall DoH timeout.
                    let attempt = self
                        .timeout
                        .map(|timeout| timeout / 2)
                        .unwrap_or(Duration::from_secs(2));
                    match tokio::time::timeout(attempt, self.exchange_with(endpoint, query, ::dns::DohProtocol::Http3))
                        .await
                    {
                        Ok(Ok(body)) => Ok(body),
                        Ok(Err(first)) => self
                            .exchange_with(endpoint, query, ::dns::DohProtocol::Http2)
                            .await
                            .map_err(|second| {
                                ::dns::Error::Doh(format!("HTTP/3 failed ({first}); HTTP/2 fallback failed ({second})"))
                            }),
                        Err(_) => self
                            .exchange_with(endpoint, query, ::dns::DohProtocol::Http2)
                            .await
                            .map_err(|second| {
                                ::dns::Error::Doh(format!("HTTP/3 timed out; HTTP/2 fallback failed ({second})"))
                            }),
                    }
                }
            }
        })
    }
}

#[cfg(feature = "dns")]
struct FixedResolver {
    host: String,
    address: IpAddr,
}

#[cfg(feature = "dns")]
impl DnsResolver for FixedResolver {
    fn lookup_ip<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<IpAddr>, DnsError>> {
        let matches = host.eq_ignore_ascii_case(&self.host);
        let address = self.address;
        Box::pin(async move {
            if matches {
                Ok(vec![address])
            } else {
                Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("no address configured for `{host}`"),
                )) as DnsError)
            }
        })
    }
}

#[cfg(all(test, feature = "dns"))]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::*;

    fn endpoint<'a>(server_name: &'a str, path: &'a str) -> ::dns::DohEndpoint<'a> {
        ::dns::DohEndpoint {
            address: SocketAddr::from((Ipv4Addr::LOCALHOST, 443)),
            server_name,
            path,
            protocol: ::dns::DohProtocol::Http2,
        }
    }

    #[test]
    fn accepts_normal_endpoint() {
        assert!(validate_endpoint(&endpoint("dns.example.test", "/dns-query")).is_ok());
        assert!(validate_endpoint(&endpoint("192.0.2.1", "/dns-query")).is_ok());
        assert!(validate_endpoint(&endpoint("::1", "/dns-query")).is_ok());
        let _ = IpAddr::V4(Ipv4Addr::LOCALHOST);
    }

    #[test]
    fn rejects_authority_injection() {
        assert!(validate_endpoint(&endpoint("dns.example.test@evil.test", "/dns-query")).is_err());
        assert!(validate_endpoint(&endpoint("dns.example.test/evil", "/dns-query")).is_err());
        assert!(validate_endpoint(&endpoint("dns.example.test\r\nx", "/dns-query")).is_err());
        assert!(validate_endpoint(&endpoint("dns.example.test:8443", "/dns-query")).is_err());
        assert!(validate_endpoint(&endpoint("", "/dns-query")).is_err());
    }

    #[test]
    fn rejects_path_injection() {
        assert!(validate_endpoint(&endpoint("dns.example.test", "dns-query")).is_err());
        assert!(validate_endpoint(&endpoint("dns.example.test", "/dns-query?x=1")).is_err());
        assert!(validate_endpoint(&endpoint("dns.example.test", "/dns-query\r\nx")).is_err());
    }
}
