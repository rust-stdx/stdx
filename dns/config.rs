//! Resolver configuration and defaults.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};

/// How a name server is contacted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameServerProtocol {
    /// Plain DNS over UDP, retrying over TCP when the response is truncated.
    Udp,
    /// Plain DNS over TCP.
    Tcp,
    /// DNS over HTTPS.
    Https(DohNameServer),
}

/// A configured DNS name server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameServer {
    /// The name server address.
    pub address: IpAddr,
    /// The name server port.
    pub port: u16,
    /// The IPv6 scope identifier, for link-local nameservers.
    pub scope_id: Option<u32>,
    /// The transport used to reach the name server.
    pub protocol: NameServerProtocol,
}

impl NameServer {
    /// Creates a UDP name server, with TCP fallback on truncation.
    pub fn udp(address: IpAddr) -> Self {
        NameServer {
            address,
            port: 53,
            scope_id: None,
            protocol: NameServerProtocol::Udp,
        }
    }

    /// Creates a TCP name server.
    pub fn tcp(address: IpAddr) -> Self {
        NameServer {
            address,
            port: 53,
            scope_id: None,
            protocol: NameServerProtocol::Tcp,
        }
    }

    /// Creates a DNS-over-HTTPS name server.
    ///
    /// `server_name` is used for TLS SNI and certificate verification, and is
    /// either a DNS host name or an IP address. `path` must start with `/` and
    /// is not URI-template expanded; the default is `/dns-query`.
    ///
    /// The address is used directly, so the DoH server name does not need to be
    /// resolved by this resolver.
    pub fn https(address: IpAddr, server_name: impl Into<String>) -> Self {
        NameServer {
            address,
            port: 443,
            scope_id: None,
            protocol: NameServerProtocol::Https(DohNameServer {
                server_name: server_name.into(),
                path: "/dns-query".to_owned(),
                protocol: DohProtocol::Http2,
            }),
        }
    }

    /// Returns the socket address, including the IPv6 scope identifier.
    pub fn socket_addr(&self) -> SocketAddr {
        match self.address {
            IpAddr::V4(address) => SocketAddr::V4(SocketAddrV4::new(address, self.port)),
            IpAddr::V6(address) => SocketAddr::V6(SocketAddrV6::new(address, self.port, 0, self.scope_id.unwrap_or(0))),
        }
    }
}

/// DNS-over-HTTPS configuration for one name server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DohNameServer {
    /// The TLS server name. A DNS host name or an IP address.
    pub server_name: String,
    /// The HTTP path used for DNS queries. It must start with `/`.
    pub path: String,
    /// The preferred HTTP version.
    pub protocol: DohProtocol,
}

/// The HTTP version used for DNS-over-HTTPS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DohProtocol {
    /// HTTP/2 over TCP.
    #[default]
    Http2,
    /// HTTP/3 over QUIC.
    Http3,
    /// Prefer HTTP/3, falling back to HTTP/2 if QUIC fails.
    Http3WithHttp2Fallback,
}

/// The search and name-server configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolverConfig {
    /// Search domains appended to relative names.
    ///
    /// [`Resolver`](crate::Resolver) keeps at most six entries, matching common
    /// system resolver behavior.
    pub search: Vec<String>,
    /// Name servers, tried in order. [`Resolver`](crate::Resolver) keeps at
    /// most eight entries.
    pub name_servers: Vec<NameServer>,
}

impl ResolverConfig {
    /// Creates a configuration from a list of name servers.
    pub fn new(name_servers: Vec<NameServer>) -> Self {
        ResolverConfig {
            search: Vec::new(),
            name_servers,
        }
    }

    /// Returns Cloudflare's public DNS servers.
    pub fn cloudflare() -> Self {
        ResolverConfig::new(vec![
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))),
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(1, 0, 0, 1))),
            NameServer::udp(IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111))),
            NameServer::udp(IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1001))),
        ])
    }

    /// Returns Google Public DNS servers, which apply no filtering.
    pub fn google() -> Self {
        ResolverConfig::new(vec![
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(8, 8, 4, 4))),
            NameServer::udp(IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888))),
            NameServer::udp(IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8844))),
        ])
    }

    /// Returns Quad9's public DNS servers.
    ///
    /// These are the standard Quad9 addresses, which block domains flagged by
    /// Quad9's threat-intelligence partners.
    pub fn quad9() -> Self {
        ResolverConfig::new(vec![
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))),
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(149, 112, 112, 112))),
            NameServer::udp(IpAddr::V6(Ipv6Addr::new(0x2620, 0xfe, 0, 0, 0, 0, 0, 0xfe))),
            NameServer::udp(IpAddr::V6(Ipv6Addr::new(0x2620, 0xfe, 0, 0, 0, 0, 0, 9))),
        ])
    }

    /// Returns NextDNS's public anycast DNS servers.
    ///
    /// These unconfigured addresses resolve without filtering. To apply a
    /// NextDNS configuration, build a [`NameServer`] for the configuration's
    /// own address or DoH endpoint instead.
    pub fn nextdns() -> Self {
        ResolverConfig::new(vec![
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(45, 90, 28, 0))),
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(45, 90, 30, 0))),
            NameServer::udp(IpAddr::V6(Ipv6Addr::new(0x2a07, 0xa8c0, 0, 0, 0, 0, 0, 0))),
            NameServer::udp(IpAddr::V6(Ipv6Addr::new(0x2a07, 0xa8c1, 0, 0, 0, 0, 0, 0))),
        ])
    }
}

/// How `lookup_ip` queries address families.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IpStrategy {
    /// Query A and AAAA concurrently.
    #[default]
    Ipv4AndIpv6,
    /// Query only A records. IPv6 answers are never returned.
    Ipv4Only,
    /// Query only AAAA records. IPv4 answers are never returned.
    Ipv6Only,
}

/// Cache configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    /// Whether responses are cached.
    pub enabled: bool,
    /// Maximum number of cached responses.
    ///
    /// This is an entry count, not a byte size. See [`CacheConfig::max_entry_bytes`]
    /// for the per-entry memory bound.
    pub capacity: u64,
    /// Responses estimated to need more than this many bytes are not cached.
    ///
    /// This is an estimate of the parsed message's heap footprint, not its
    /// wire size; parsed records and names retain more memory than the bytes
    /// they were decoded from. The default keeps the worst-case cache at
    /// roughly `capacity * max_entry_bytes` while still caching ordinary
    /// responses. Set to zero to disable caching of every response.
    pub max_entry_bytes: usize,
    /// Minimum TTL applied to positive responses.
    pub positive_min_ttl: Duration,
    /// Maximum TTL applied to positive responses.
    pub positive_max_ttl: Duration,
    /// Minimum TTL applied to negative responses.
    pub negative_min_ttl: Duration,
    /// Maximum TTL applied to negative responses.
    pub negative_max_ttl: Duration,
}

impl Default for CacheConfig {
    fn default() -> Self {
        CacheConfig {
            enabled: true,
            capacity: 8_192,
            max_entry_bytes: 16 * 1024,
            positive_min_ttl: Duration::ZERO,
            positive_max_ttl: Duration::from_secs(86_400),
            negative_min_ttl: Duration::ZERO,
            negative_max_ttl: Duration::from_secs(86_400),
        }
    }
}

/// Resolver behavior that is not part of the name-server list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolverOptions {
    /// Per-server (and per-address-family) query timeout.
    pub timeout: Duration,
    /// Optional deadline for one whole logical lookup, including search
    /// candidates and CNAME/HTTPS alias hops.
    ///
    /// The default is 30 seconds. `None` removes the overall bound; the
    /// per-server timeout and the bounded number of candidates still apply.
    pub total_timeout: Option<Duration>,
    /// Number of attempts per name server. Values are clamped to `1..=10`.
    pub attempts: usize,
    /// Number of dots after which a name is tried without search domains first.
    /// Values are clamped to `0..=15`.
    pub ndots: usize,
    /// Whether to request EDNS(0).
    pub edns0: bool,
    /// Whether to set the recursion-desired bit.
    pub recursion_desired: bool,
    /// Address family strategy for `lookup_ip`.
    pub ip_strategy: IpStrategy,
    /// Cache configuration.
    pub cache: CacheConfig,
    /// Maximum number of transport exchanges in flight at once.
    ///
    /// This bounds sockets and per-query memory when many distinct names are
    /// resolved concurrently. Values are clamped to `1..=65536`; the default is
    /// 1024. The limit applies to individual exchanges, not to whole logical
    /// lookups, so a lookup that queries A and AAAA uses up to two permits.
    pub max_inflight: usize,
}

impl Default for ResolverOptions {
    fn default() -> Self {
        ResolverOptions {
            timeout: Duration::from_secs(5),
            total_timeout: Some(Duration::from_secs(30)),
            attempts: 2,
            ndots: 1,
            edns0: true,
            recursion_desired: true,
            ip_strategy: IpStrategy::Ipv4AndIpv6,
            cache: CacheConfig::default(),
            max_inflight: 1024,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_udp_preset(config: ResolverConfig, expected: [&str; 4]) {
        assert!(config.search.is_empty());
        assert_eq!(config.name_servers.len(), expected.len());
        for (server, expected) in config.name_servers.iter().zip(expected) {
            assert_eq!(server.address, expected.parse::<IpAddr>().unwrap());
            assert_eq!(server.port, 53);
            assert_eq!(server.scope_id, None);
            assert_eq!(server.protocol, NameServerProtocol::Udp);
        }
    }

    #[test]
    fn cloudflare_preset() {
        assert_udp_preset(
            ResolverConfig::cloudflare(),
            ["1.1.1.1", "1.0.0.1", "2606:4700:4700::1111", "2606:4700:4700::1001"],
        );
    }

    #[test]
    fn google_preset() {
        assert_udp_preset(
            ResolverConfig::google(),
            ["8.8.8.8", "8.8.4.4", "2001:4860:4860::8888", "2001:4860:4860::8844"],
        );
    }

    #[test]
    fn quad9_preset() {
        assert_udp_preset(
            ResolverConfig::quad9(),
            ["9.9.9.9", "149.112.112.112", "2620:fe::fe", "2620:fe::9"],
        );
    }

    #[test]
    fn nextdns_preset() {
        assert_udp_preset(
            ResolverConfig::nextdns(),
            ["45.90.28.0", "45.90.30.0", "2a07:a8c0::", "2a07:a8c1::"],
        );
    }
}
