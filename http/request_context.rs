//! Server-side request context shared by the message and server layers.
//!
//! A [`crate::Request`] carries an optional [`ServerContext`]. Client requests
//! leave it empty; server requests populate it with connection metadata, the
//! matched route, and any captured path parameters.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use small_collections::SmallVec;

/// The address of a connected peer.
#[derive(Clone, Debug)]
pub enum PeerAddr {
    /// An IPv4 or IPv6 peer.
    Inet(SocketAddr),
    /// A Unix-domain peer. The address is absent for unnamed clients.
    #[cfg(unix)]
    Unix(Option<std::os::unix::net::SocketAddr>),
    /// A listener that does not expose a peer address.
    Unknown,
}

impl PeerAddr {
    /// Returns the socket address for an IP peer.
    pub fn as_socket_addr(&self) -> Option<SocketAddr> {
        match self {
            PeerAddr::Inet(addr) => Some(*addr),
            #[cfg(unix)]
            PeerAddr::Unix(_) => None,
            PeerAddr::Unknown => None,
        }
    }
}

/// The local address a connection was accepted on.
#[derive(Clone, Debug)]
pub enum LocalAddr {
    /// An IPv4 or IPv6 local address.
    Inet(SocketAddr),
    /// A Unix-domain socket path.
    #[cfg(unix)]
    Unix(std::path::PathBuf),
    /// A listener that does not expose a local address.
    Unknown,
}

impl LocalAddr {
    /// Returns the socket address for an IP listener.
    pub fn as_socket_addr(&self) -> Option<SocketAddr> {
        match self {
            LocalAddr::Inet(addr) => Some(*addr),
            #[cfg(unix)]
            LocalAddr::Unix(_) => None,
            LocalAddr::Unknown => None,
        }
    }
}

/// TLS details for one accepted connection.
#[derive(Clone, Debug)]
pub struct TlsInfo {
    /// The negotiated ALPN protocol, if any.
    pub alpn: Option<Vec<u8>>,
    /// The SNI server name, if the client supplied one.
    pub server_name: Option<String>,
    /// Whether the peer presented a client certificate.
    pub peer_certificate: bool,
}

/// Connection-wide state shared by every request on one connection.
#[derive(Clone, Debug)]
pub struct ConnectionContext {
    /// The peer address.
    pub peer: PeerAddr,
    /// The local address.
    pub local: LocalAddr,
    /// TLS information for TLS connections.
    pub tls: Option<Arc<TlsInfo>>,
}

/// Limits copied into each server request.
#[derive(Clone, Copy, Debug)]
pub struct RequestLimits {
    /// Maximum request body size. `0` disables the limit.
    pub max_body_bytes: usize,
    /// Maximum time spent reading a request body.
    pub body_read_timeout: Duration,
    /// Maximum total time for one request.
    pub request_timeout: Duration,
    /// Maximum response body size. `0` disables the limit.
    pub max_response_body_bytes: usize,
}

impl Default for RequestLimits {
    fn default() -> Self {
        RequestLimits {
            max_body_bytes: 256 * 1024 * 1024,
            body_read_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(60),
            max_response_body_bytes: 0,
        }
    }
}

/// A captured path parameter range inside the request target.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ParamRange {
    pub(crate) index: u16,
    pub(crate) start: u32,
    pub(crate) end: u32,
}

/// One segment of a compiled route pattern.
#[derive(Clone, Debug)]
pub(crate) enum Segment {
    /// A literal segment.
    Static(Box<str>),
    /// A single-segment capture.
    Param(u16),
    /// A trailing capture that consumes the remaining path.
    Rest(u16),
}

/// A compiled route path.
#[derive(Clone, Debug)]
pub struct Route {
    pub(crate) pattern: Box<str>,
    pub(crate) segments: Vec<Segment>,
    pub(crate) param_names: Vec<Box<str>>,
}

impl Route {
    /// Returns the original route pattern.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    pub(crate) fn param_index(&self, name: &str) -> Option<u16> {
        self.param_names
            .iter()
            .position(|candidate| candidate.as_ref() == name)
            .and_then(|index| u16::try_from(index).ok())
    }
}

/// Server-only request state.
#[derive(Clone, Debug)]
pub struct ServerContext {
    pub(crate) connection: Arc<ConnectionContext>,
    pub(crate) limits: Arc<RequestLimits>,
    pub(crate) authority: Option<Bytes>,
    pub(crate) route: Option<Arc<Route>>,
    pub(crate) params: SmallVec<ParamRange, 4>,
}

impl ServerContext {
    /// Returns the connection metadata.
    pub fn connection(&self) -> &ConnectionContext {
        &self.connection
    }

    /// Returns the peer address.
    pub fn peer(&self) -> &PeerAddr {
        &self.connection.peer
    }

    /// Returns the local address.
    pub fn local(&self) -> &LocalAddr {
        &self.connection.local
    }

    /// Returns TLS details when the connection uses TLS.
    pub fn tls(&self) -> Option<&TlsInfo> {
        self.connection.tls.as_deref()
    }

    /// Returns the limits copied into this request.
    pub fn limits(&self) -> &RequestLimits {
        &self.limits
    }

    /// Returns the request authority (`:authority` or `Host`), if present.
    pub fn authority(&self) -> Option<&str> {
        self.authority
            .as_ref()
            .and_then(|value| std::str::from_utf8(value).ok())
    }

    /// Returns the matched route pattern, if the request was routed.
    pub fn route(&self) -> Option<&Route> {
        self.route.as_deref()
    }

    pub(crate) fn param_in<'a>(&'a self, path: &'a str, name: &str) -> Option<&'a str> {
        let route = self.route.as_ref()?;
        let index = route.param_index(name)?;
        let range = self.params.iter().find(|range| range.index == index)?;
        path.get(range.start as usize..range.end as usize)
    }
}
