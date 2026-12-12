//! DNS transports.
//!
//! UDP and TCP are unavailable on WebAssembly; DoH remains available because
//! it is provided by an external [`DohTransport`] implementation.

use std::{future::Future, net::SocketAddr, pin::Pin, time::Duration};

use bytes::Bytes;

use crate::{Error, config::DohProtocol};

#[cfg(not(target_arch = "wasm32"))]
mod tcp;
#[cfg(not(target_arch = "wasm32"))]
mod udp;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use tcp::{TcpPool, exchange as tcp_exchange};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use udp::exchange as udp_exchange;

/// A boxed future returned by [`DohTransport`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One DNS-over-HTTPS endpoint.
#[derive(Clone, Copy, Debug)]
pub struct DohEndpoint<'a> {
    /// The address to connect to.
    pub address: SocketAddr,
    /// The TLS server name used for SNI and certificate verification.
    pub server_name: &'a str,
    /// The HTTP path used for DNS queries. It must start with `/`.
    pub path: &'a str,
    /// The preferred HTTP version.
    pub protocol: DohProtocol,
}

impl DohEndpoint<'_> {
    /// Rejects endpoints that could alter the request authority or inject
    /// control characters into an HTTP request.
    ///
    /// Endpoints normally come from configuration, but configuration is often
    /// assembled from environment variables or URIs.
    pub fn validate(&self) -> Result<(), Error> {
        let forbidden = |byte: u8| byte.is_ascii_control() || byte == b' ' || byte == b'\t';

        if self.server_name.is_empty()
            || self
                .server_name
                .bytes()
                .any(|byte| forbidden(byte) || matches!(byte, b'/' | b'@' | b'?' | b'#' | b'[' | b']'))
        {
            return Err(Error::Doh("invalid DNS-over-HTTPS server name".to_owned()));
        }
        // A colon is valid only in an IPv6 literal. In a DNS name it would be
        // interpreted as a port separator when the URL is assembled.
        if self.server_name.parse::<std::net::IpAddr>().is_err() && self.server_name.contains(':') {
            return Err(Error::Doh("invalid DNS-over-HTTPS server name".to_owned()));
        }
        if !self.path.starts_with('/')
            || self
                .path
                .bytes()
                .any(|byte| forbidden(byte) || matches!(byte, b'?' | b'#'))
        {
            return Err(Error::Doh("invalid DNS-over-HTTPS path".to_owned()));
        }
        Ok(())
    }
}

/// A DNS-over-HTTPS response.
#[derive(Clone, Debug)]
pub struct DohResponse {
    /// The raw DNS response body.
    ///
    /// The body is buffered in memory before the resolver validates it, so the
    /// transport must cap it at 65,535 bytes (the DNS message limit). The
    /// built-in `http` transport does this with
    /// `ClientBuilder::max_response_body_size(65_535)`. A transport that
    /// returns a larger body is rejected by the resolver, but the transport
    /// has already paid the allocation cost.
    pub body: Bytes,
    /// The HTTP `Age` header, when present.
    ///
    /// The resolver subtracts this value from DNS TTLs and from the receive
    /// timestamp, as required by RFC 8484.
    pub age: Option<Duration>,
}

/// Sends DNS-over-HTTPS queries.
///
/// The transport is responsible for TLS, HTTP framing, status validation,
/// content-type validation, and bounding the response body to 65,535 bytes.
/// It receives the raw DNS query and must return the raw DNS response body plus
/// the HTTP `Age` metadata.
///
/// Transports must be cancellation-safe and must not block the executor: the
/// resolver wraps each call in a timeout, but a blocking implementation can
/// prevent that timeout from firing.
///
/// Transports must not follow HTTP redirects. TLS certificate verification,
/// HTTP status validation, `Content-Type` validation, and the 65,535-byte body
/// limit are the transport's responsibility.
pub trait DohTransport: Send + Sync {
    /// Performs one DoH exchange.
    fn exchange<'a>(
        &'a self,
        endpoint: &'a DohEndpoint<'a>,
        query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_endpoint_injection() {
        let base = DohEndpoint {
            address: "127.0.0.1:443".parse().unwrap(),
            server_name: "dns.example.test",
            path: "/dns-query",
            protocol: DohProtocol::Http2,
        };
        assert!(base.validate().is_ok());
        assert!(
            DohEndpoint {
                server_name: "dns.example.test/path",
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(
            DohEndpoint {
                server_name: "dns.example.test:443",
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(
            DohEndpoint {
                path: "/dns-query?x=1",
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(
            DohEndpoint {
                path: "dns-query",
                ..base
            }
            .validate()
            .is_err()
        );
    }
}
