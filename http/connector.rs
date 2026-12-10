//! DNS, TCP, TLS, and protocol connection establishment.

use std::{
    borrow::Cow,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use random::RngExt;
use rustls::pki_types::ServerName;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::Instant,
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use url::{Host, Url};

use crate::{
    dns::DnsSource,
    error::{Error, TimeoutPhase},
    timeout::{at, deadline_after, min_deadline},
};

/// The ALPN protocols to offer for a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Alpn {
    /// HTTP/1.1 only.
    Http1,
    /// HTTP/2 only.
    #[cfg(feature = "http2")]
    #[cfg_attr(not(feature = "websocket"), allow(dead_code))]
    Http2,
    /// Prefer HTTP/2, fall back to HTTP/1.1.
    #[cfg(feature = "http2")]
    Http2OrHttp1,
}

/// The part of a URL that identifies a reusable connection.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PoolKey {
    pub(crate) tls: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl PoolKey {
    pub(crate) fn from_url(url: &Url) -> Result<Self, Error> {
        Ok(PoolTarget::from_url(url)?.to_key())
    }
}

/// A borrowed connection target used for pool lookups.
///
/// Domains borrow the URL's already-normalized host, so the hot path does not
/// allocate. IP literals use an owned string because [`PoolKey`] stores the
/// unbracketed form while a URL serializes IPv6 with brackets.
#[derive(Clone, Debug)]
pub(crate) struct PoolTarget<'a> {
    pub(crate) tls: bool,
    pub(crate) host: Cow<'a, str>,
    pub(crate) port: u16,
}

impl<'a> PoolTarget<'a> {
    pub(crate) fn from_url(url: &'a Url) -> Result<Self, Error> {
        let tls = match url.scheme() {
            "http" => false,
            "https" => true,
            other => return Err(Error::UnsupportedScheme(other.to_string())),
        };
        let host = match url.host() {
            Some(Host::Domain(domain)) => Cow::Borrowed(domain),
            Some(Host::Ipv4(ip)) => Cow::Owned(ip.to_string()),
            Some(Host::Ipv6(ip)) => Cow::Owned(ip.to_string()),
            None => return Err(Error::InvalidUrl(url::ParseError::EmptyHost)),
        };
        let port = url
            .port_or_known_default()
            .ok_or_else(|| Error::UnsupportedScheme(url.scheme().to_string()))?;
        Ok(PoolTarget {
            tls,
            host,
            port,
        })
    }

    #[cfg(feature = "websocket")]
    pub(crate) fn from_key(key: &'a PoolKey) -> Self {
        PoolTarget {
            tls: key.tls,
            host: Cow::Borrowed(&key.host),
            port: key.port,
        }
    }

    pub(crate) fn to_key(&self) -> PoolKey {
        PoolKey {
            tls: self.tls,
            host: self.host.as_ref().to_owned(),
            port: self.port,
        }
    }
}

/// Formats the authority (host and non-default port) of `url`.
pub(crate) fn authority_of(url: &Url) -> String {
    let default_port = if url.scheme() == "https" { 443 } else { 80 };
    let port = url.port_or_known_default().unwrap_or(default_port);
    let host = match url.host() {
        Some(Host::Domain(domain)) => domain.to_owned(),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => format!("[{ip}]"),
        None => String::new(),
    };
    if port == default_port {
        host
    } else {
        format!("{host}:{port}")
    }
}

pub(crate) struct Connector {
    dns: DnsSource,
    tls: Arc<rustls::ClientConfig>,
    dns_timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    tls_timeout: Option<Duration>,
    unix_socket: Option<std::path::PathBuf>,
    #[cfg_attr(not(feature = "http2"), allow(dead_code))]
    http2: bool,
}

impl Connector {
    pub(crate) fn new(
        dns: DnsSource,
        tls: Arc<rustls::ClientConfig>,
        dns_timeout: Option<Duration>,
        connect_timeout: Option<Duration>,
        tls_timeout: Option<Duration>,
        unix_socket: Option<std::path::PathBuf>,
        http2: bool,
    ) -> Self {
        Connector {
            dns,
            tls,
            dns_timeout,
            connect_timeout,
            tls_timeout,
            unix_socket,
            http2,
        }
    }

    async fn connect_unix(&self, total: Option<Instant>) -> Result<Io, Error> {
        let Some(path) = self.unix_socket.as_ref() else {
            return Err(Error::Connect("no Unix socket configured".to_string()));
        };
        let deadline = min_deadline(deadline_after(self.connect_timeout), total);
        #[cfg(unix)]
        {
            let stream = at(deadline, TimeoutPhase::Connect, tokio::net::UnixStream::connect(path))
                .await?
                .map_err(|error| Error::Connect(error.to_string()))?;
            Ok(Io::Unix(stream))
        }
        #[cfg(not(unix))]
        {
            let _ = (deadline, path);
            Err(Error::Connect("Unix sockets are not supported on this platform".to_string()))
        }
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) fn tls(&self) -> &Arc<rustls::ClientConfig> {
        &self.tls
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) fn connect_timeout(&self) -> Option<Duration> {
        self.connect_timeout
    }

    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) async fn lookup_https(
        &self,
        host: &str,
        total: Option<Instant>,
    ) -> Result<Vec<crate::dns::HttpsRecord>, Error> {
        let deadline = min_deadline(deadline_after(self.dns_timeout), total);
        let resolver = self.dns.get().await.map_err(Error::Dns)?;
        let lookup = at(deadline, TimeoutPhase::Dns, resolver.lookup_https(host)).await?;
        lookup.map_err(Error::Dns)
    }

    pub(crate) async fn connect(&self, key: &PoolKey, total: Option<Instant>) -> Result<RawConn, Error> {
        #[cfg(feature = "http2")]
        let alpn = if self.http2 { Alpn::Http2OrHttp1 } else { Alpn::Http1 };
        #[cfg(not(feature = "http2"))]
        let alpn = Alpn::Http1;
        self.connect_with(key, total, alpn).await
    }

    pub(crate) async fn connect_with(
        &self,
        key: &PoolKey,
        total: Option<Instant>,
        alpn: Alpn,
    ) -> Result<RawConn, Error> {
        #[cfg(feature = "http2")]
        if !key.tls && matches!(alpn, Alpn::Http2) {
            return Err(Error::Connect("HTTP/2 requires TLS".to_string()));
        }

        if self.unix_socket.is_some() {
            let io = self.connect_unix(total).await?;
            let sender = crate::http1::handshake(io);
            return Ok(RawConn::Http1 {
                sender,
            });
        }

        let (io, alpn_h2) = self.connect_raw(key, total, alpn).await?;

        #[cfg(feature = "http2")]
        let use_h2 = alpn_h2 && matches!(alpn, Alpn::Http2 | Alpn::Http2OrHttp1);

        #[cfg(feature = "http2")]
        if matches!(alpn, Alpn::Http2) && !use_h2 {
            return Err(Error::Connect("server did not negotiate HTTP/2".to_string()));
        }

        #[cfg(feature = "http2")]
        if use_h2 {
            let sender = crate::http2::handshake(io);
            return Ok(RawConn::Http2 {
                sender,
            });
        }

        let _ = alpn_h2;
        let sender = crate::http1::handshake(io);
        Ok(RawConn::Http1 {
            sender,
        })
    }

    /// Connects and completes DNS, TCP, and TLS without starting a protocol
    /// driver. The returned flag reports whether TLS negotiated `h2`.
    pub(crate) async fn connect_raw(
        &self,
        key: &PoolKey,
        total: Option<Instant>,
        alpn: Alpn,
    ) -> Result<(Io, bool), Error> {
        let _ = alpn;
        if self.unix_socket.is_some() {
            return Ok((self.connect_unix(total).await?, false));
        }
        let addrs = self.resolve(&key.host, total).await?;
        let mut addrs = shuffle(addrs);
        addrs.truncate(16);
        let tcp = self.connect_tcp(&addrs, key.port, total).await?;
        tcp.set_nodelay(true)?;

        let (io, alpn_h2) = if key.tls {
            let deadline = min_deadline(deadline_after(self.tls_timeout), total);
            let mut tls = (*self.tls).clone();
            tls.alpn_protocols = match alpn {
                Alpn::Http1 => vec![b"http/1.1".to_vec()],
                #[cfg(feature = "http2")]
                Alpn::Http2 => vec![b"h2".to_vec()],
                #[cfg(feature = "http2")]
                Alpn::Http2OrHttp1 => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            };
            let connector = TlsConnector::from(Arc::new(tls));
            let server_name = match key.host.parse::<IpAddr>() {
                Ok(ip) => ServerName::IpAddress(ip.into()),
                Err(_) => ServerName::try_from(key.host.clone())
                    .map_err(|error| Error::Connect(format!("invalid TLS server name: {error}")))?,
            };
            let stream = at(deadline, TimeoutPhase::Tls, connector.connect(server_name, tcp)).await??;
            let alpn_h2 = stream
                .get_ref()
                .1
                .alpn_protocol()
                .is_some_and(|protocol| protocol == b"h2");
            (Io::Tls(Box::new(stream)), alpn_h2)
        } else {
            (Io::Plain(tcp), false)
        };

        Ok((io, alpn_h2))
    }

    pub(crate) async fn resolve(&self, host: &str, total: Option<Instant>) -> Result<Vec<IpAddr>, Error> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }

        let deadline = min_deadline(deadline_after(self.dns_timeout), total);
        let resolver = self.dns.get().await.map_err(Error::Dns)?;
        let lookup = at(deadline, TimeoutPhase::Dns, resolver.lookup_ip(host)).await?;
        let addrs = lookup.map_err(Error::Dns)?;
        if addrs.is_empty() {
            return Err(Error::Connect(format!("DNS returned no addresses for `{host}`")));
        }
        // A malicious or misconfigured DNS server can return thousands of
        // records. Attempting all of them (with a 250 ms stagger per address)
        // can occupy the connect timeout and allocate thousands of futures.
        let mut addrs = shuffle(addrs);
        addrs.truncate(16);
        Ok(addrs)
    }

    async fn connect_tcp(&self, addrs: &[IpAddr], port: u16, total: Option<Instant>) -> Result<TcpStream, Error> {
        let deadline = min_deadline(deadline_after(self.connect_timeout), total);
        at(deadline, TimeoutPhase::Connect, async {
            let mut attempts = FuturesUnordered::new();
            for (index, addr) in addrs.iter().copied().enumerate() {
                attempts.push(async move {
                    if index > 0 {
                        tokio::time::sleep(Duration::from_millis(250 * index as u64)).await;
                    }
                    TcpStream::connect(SocketAddr::new(addr, port)).await
                });
            }

            let mut last_error = None;
            while let Some(result) = attempts.next().await {
                match result {
                    Ok(stream) => return Ok(stream),
                    Err(error) => last_error = Some(error),
                }
            }
            Err(last_error
                .unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no addresses to connect")))
        })
        .await?
        .map_err(|error| Error::Connect(error.to_string()))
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

pub(crate) enum RawConn {
    Http1 {
        sender: crate::http1::SendRequest,
    },
    #[cfg(feature = "http2")]
    Http2 {
        sender: crate::http2::SendRequest,
    },
}

pub(crate) enum Io {
    Plain(TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Io {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Io::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Io::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
            Io::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Io {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Io::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            Io::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
            Io::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Io::Plain(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Io::Unix(stream) => Pin::new(stream).poll_flush(cx),
            Io::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Io::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Io::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
            Io::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Io::Plain(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            #[cfg(unix)]
            Io::Unix(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            Io::Tls(stream) => Pin::new(stream.as_mut()).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Io::Plain(stream) => stream.is_write_vectored(),
            #[cfg(unix)]
            Io::Unix(stream) => stream.is_write_vectored(),
            Io::Tls(stream) => stream.as_ref().is_write_vectored(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_key_normalizes_domains_and_ports() {
        let key = PoolKey::from_url(&Url::parse("https://Example.COM/path").unwrap()).unwrap();
        assert_eq!(key.host, "example.com");
        assert_eq!(key.port, 443);

        let key = PoolKey::from_url(&Url::parse("http://example.com:8080/").unwrap()).unwrap();
        assert_eq!(key.host, "example.com");
        assert_eq!(key.port, 8080);
    }

    #[test]
    fn pool_key_handles_ip_literals() {
        let key = PoolKey::from_url(&Url::parse("http://127.0.0.1:9000/").unwrap()).unwrap();
        assert_eq!(key.host, "127.0.0.1");

        let key = PoolKey::from_url(&Url::parse("http://[::1]:9000/").unwrap()).unwrap();
        assert_eq!(key.host, "::1");
    }

    #[test]
    fn authority_formats_domains_and_ip_literals() {
        assert_eq!(authority_of(&Url::parse("https://Example.COM/path").unwrap()), "example.com");
        assert_eq!(
            authority_of(&Url::parse("http://example.com:8080/").unwrap()),
            "example.com:8080"
        );
        assert_eq!(authority_of(&Url::parse("http://127.0.0.1:9000/").unwrap()), "127.0.0.1:9000");
        assert_eq!(authority_of(&Url::parse("http://[::1]:9000/").unwrap()), "[::1]:9000");
        assert_eq!(authority_of(&Url::parse("https://[::1]/").unwrap()), "[::1]");
    }

    #[test]
    fn pool_target_borrows_domains() {
        let url = Url::parse("https://example.com/").unwrap();
        let target = PoolTarget::from_url(&url).unwrap();
        assert!(matches!(target.host, Cow::Borrowed("example.com")));
    }
}
