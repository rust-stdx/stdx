//! Listener abstraction for the HTTP/TCP and HTTP/3/QUIC servers.

use std::net::SocketAddr;

#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
};

#[cfg(feature = "http3")]
use super::config::Http3ServerConfig;
use super::{error::Error, handler::BoxFuture};
use crate::request_context::{LocalAddr, PeerAddr};

/// A byte stream accepted by a TCP/Unix listener.
pub trait Connection: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Connection for T {}

/// Peer and local address metadata for an accepted connection.
#[derive(Clone, Debug)]
pub struct ConnectionMeta {
    /// The peer address.
    pub peer: PeerAddr,
    /// The local address.
    pub local: LocalAddr,
}

/// A listener that accepts byte streams.
pub trait StreamListener: Send + Sync + 'static {
    /// Accepts one connection.
    fn accept(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<(Box<dyn Connection>, ConnectionMeta)>> + Send + '_>,
    >;

    /// Returns the local address, when known.
    fn local_address(&self) -> Option<LocalAddr>;
}

/// A bound TCP/Unix listener.
pub struct HttpListener {
    inner: Box<dyn StreamListener>,
}

impl HttpListener {
    /// Wraps a stream listener.
    pub fn new(listener: impl StreamListener) -> Self {
        HttpListener {
            inner: Box::new(listener),
        }
    }

    /// Returns the local address, when known.
    pub fn local_address(&self) -> Option<LocalAddr> {
        self.inner.local_address()
    }

    pub(crate) async fn accept(&self) -> std::io::Result<(Box<dyn Connection>, ConnectionMeta)> {
        self.inner.accept().await
    }
}

/// Converts a value into an [`HttpListener`].
///
/// String inputs are parsed as [`SocketAddr`] only; DNS names are not resolved.
/// A pre-bound [`std::net::TcpListener`] can be used to apply socket options such
/// as `SO_REUSEPORT`.
pub trait IntoHttpListener {
    /// Converts this value into a listener.
    fn into_http_listener(self) -> BoxFuture<'static, Result<HttpListener, Error>>;
}

impl IntoHttpListener for HttpListener {
    fn into_http_listener(self) -> BoxFuture<'static, Result<HttpListener, Error>> {
        Box::pin(async move { Ok(self) })
    }
}

impl IntoHttpListener for SocketAddr {
    fn into_http_listener(self) -> BoxFuture<'static, Result<HttpListener, Error>> {
        Box::pin(async move {
            let listener = TcpListener::bind(self).await?;
            Ok(HttpListener::new(listener))
        })
    }
}

impl IntoHttpListener for &str {
    fn into_http_listener(self) -> BoxFuture<'static, Result<HttpListener, Error>> {
        let address = self
            .parse::<SocketAddr>()
            .map_err(|error| Error::Listener(error.to_string()));
        Box::pin(async move { address?.into_http_listener().await })
    }
}

impl IntoHttpListener for String {
    fn into_http_listener(self) -> BoxFuture<'static, Result<HttpListener, Error>> {
        Box::pin(async move { self.as_str().into_http_listener().await })
    }
}

impl IntoHttpListener for std::net::TcpListener {
    fn into_http_listener(self) -> BoxFuture<'static, Result<HttpListener, Error>> {
        Box::pin(async move {
            self.set_nonblocking(true)?;
            let listener = TcpListener::from_std(self)?;
            Ok(HttpListener::new(listener))
        })
    }
}

#[cfg(unix)]
impl IntoHttpListener for std::os::unix::net::UnixListener {
    fn into_http_listener(self) -> BoxFuture<'static, Result<HttpListener, Error>> {
        Box::pin(async move {
            self.set_nonblocking(true)?;
            let listener = UnixListener::from_std(self)?;
            Ok(HttpListener::new(listener))
        })
    }
}

impl<L: StreamListener> IntoHttpListener for L {
    fn into_http_listener(self) -> BoxFuture<'static, Result<HttpListener, Error>> {
        Box::pin(async move { Ok(HttpListener::new(self)) })
    }
}

impl StreamListener for TcpListener {
    fn accept(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<(Box<dyn Connection>, ConnectionMeta)>> + Send + '_>,
    > {
        Box::pin(async move {
            let (stream, peer) = self.accept().await?;
            let _ = stream.set_nodelay(true);
            Ok((
                Box::new(stream) as Box<dyn Connection>,
                ConnectionMeta {
                    peer: PeerAddr::Inet(peer),
                    local: self.local_addr().map(LocalAddr::Inet).unwrap_or(LocalAddr::Unknown),
                },
            ))
        })
    }

    fn local_address(&self) -> Option<LocalAddr> {
        self.local_addr().ok().map(LocalAddr::Inet)
    }
}

#[cfg(unix)]
impl StreamListener for UnixListener {
    fn accept(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<(Box<dyn Connection>, ConnectionMeta)>> + Send + '_>,
    > {
        Box::pin(async move {
            let (stream, peer) = self.accept().await?;
            Ok((
                Box::new(stream) as Box<dyn Connection>,
                ConnectionMeta {
                    peer: PeerAddr::Unix(Some(peer.into())),
                    local: self
                        .local_addr()
                        .ok()
                        .map(|addr| LocalAddr::Unix(addr.as_pathname().map(|p| p.to_path_buf()).unwrap_or_default()))
                        .unwrap_or(LocalAddr::Unknown),
                },
            ))
        })
    }

    fn local_address(&self) -> Option<LocalAddr> {
        self.local_addr()
            .ok()
            .map(|addr| LocalAddr::Unix(addr.as_pathname().map(|p| p.to_path_buf()).unwrap_or_default()))
    }
}

/// A bound QUIC listener.
#[cfg(feature = "http3")]
pub struct Http3Listener {
    endpoint: quic::Endpoint,
    local: SocketAddr,
}

#[cfg(feature = "http3")]
impl Http3Listener {
    /// Wraps a QUIC endpoint and its local address.
    pub fn new(endpoint: quic::Endpoint, local: SocketAddr) -> Self {
        Http3Listener {
            endpoint,
            local,
        }
    }

    /// Wraps a QUIC endpoint, reading its local address.
    pub fn from_endpoint(endpoint: quic::Endpoint) -> Result<Self, Error> {
        let local = endpoint
            .local_addr()
            .map_err(|error| Error::Listener(error.to_string()))?;
        Ok(Http3Listener {
            endpoint,
            local,
        })
    }

    /// Returns the bound UDP address.
    pub fn local_address(&self) -> SocketAddr {
        self.local
    }

    pub(crate) fn endpoint(&self) -> &quic::Endpoint {
        &self.endpoint
    }
}

/// Converts a value into an [`Http3Listener`].
#[cfg(feature = "http3")]
pub trait IntoHttp3Listener {
    /// Converts this value into a QUIC listener.
    fn into_http3_listener(self, config: Http3ServerConfig) -> BoxFuture<'static, Result<Http3Listener, Error>>;
}

#[cfg(feature = "http3")]
impl IntoHttp3Listener for Http3Listener {
    fn into_http3_listener(self, _config: Http3ServerConfig) -> BoxFuture<'static, Result<Http3Listener, Error>> {
        Box::pin(async move { Ok(self) })
    }
}

#[cfg(feature = "http3")]
impl IntoHttp3Listener for SocketAddr {
    fn into_http3_listener(self, config: Http3ServerConfig) -> BoxFuture<'static, Result<Http3Listener, Error>> {
        Box::pin(async move {
            let tls = config
                .tls
                .clone()
                .ok_or_else(|| Error::Listener("HTTP/3 requires TLS".into()))?;
            let endpoint = super::http3::bind_endpoint(
                self,
                tls,
                config.common(),
                config.http3,
                config.quic_migration,
                config.quic_retry,
            )?;
            Http3Listener::from_endpoint(endpoint)
        })
    }
}

#[cfg(feature = "http3")]
impl IntoHttp3Listener for &str {
    fn into_http3_listener(self, config: Http3ServerConfig) -> BoxFuture<'static, Result<Http3Listener, Error>> {
        let address = self
            .parse::<SocketAddr>()
            .map_err(|error| Error::Listener(error.to_string()));
        Box::pin(async move { address?.into_http3_listener(config).await })
    }
}

#[cfg(feature = "http3")]
impl IntoHttp3Listener for String {
    fn into_http3_listener(self, config: Http3ServerConfig) -> BoxFuture<'static, Result<Http3Listener, Error>> {
        Box::pin(async move { self.as_str().into_http3_listener(config).await })
    }
}

#[cfg(feature = "http3")]
impl IntoHttp3Listener for std::net::UdpSocket {
    fn into_http3_listener(self, config: Http3ServerConfig) -> BoxFuture<'static, Result<Http3Listener, Error>> {
        Box::pin(async move {
            let tls = config
                .tls
                .clone()
                .ok_or_else(|| Error::Listener("HTTP/3 requires TLS".into()))?;
            let endpoint = super::http3::endpoint_from_socket(
                self,
                tls,
                config.common(),
                config.http3,
                config.quic_migration,
                config.quic_retry,
            )?;
            Http3Listener::from_endpoint(endpoint)
        })
    }
}

#[cfg(feature = "http3")]
impl IntoHttp3Listener for quic::Endpoint {
    fn into_http3_listener(self, _config: Http3ServerConfig) -> BoxFuture<'static, Result<Http3Listener, Error>> {
        Box::pin(async move { Http3Listener::from_endpoint(self) })
    }
}
