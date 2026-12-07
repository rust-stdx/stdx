//! A small async DNS stub resolver.
//!
//! The resolver owns DNS message handling, `/etc/hosts` lookups, system
//! configuration parsing, UDP and TCP transports, TTL-aware caching, and
//! CNAME/HTTPS alias chasing. DNS-over-HTTPS is supported through the
//! [`DohTransport`] trait so that packages such as `httpx` can provide HTTP/2
//! or HTTP/3 transports without creating a dependency cycle.
//!
//! Concurrent lookups for the same question are deduplicated. On Unix and
//! macOS with the `system-config` feature, the resolver re-reads
//! `/etc/resolv.conf` and `/etc/hosts` when their modification times change.
//! The cache is bounded by both an entry count and an estimated per-entry size.
//!
//! This is a stub resolver, not a full libc NSS implementation: name service
//! switch modules, mDNS/LLMNR, DNS64, DNS-over-TLS, and DNSSEC are not
//! implemented. DNAME synthesis is not performed (a server-supplied CNAME is
//! followed normally), address ordering is not RFC 6724, and 0x20 case
//! randomization/DNS cookies are not used. WebAssembly targets can use DoH
//! through a user-supplied [`DohTransport`]; plain UDP/TCP transports are
//! unavailable there.
//!
//! # Example
//!
//! ```no_run
//! use dns::{Resolver, ResolverConfig};
//!
//! # async fn run() -> Result<(), dns::Error> {
//! let resolver = Resolver::new(ResolverConfig::cloudflare());
//! let addresses = resolver.lookup_ip("example.com").await?;
//! # let _ = addresses;
//! # Ok(())
//! # }
//! ```
//!
//! # Public resolver presets
//!
//! [`ResolverConfig::cloudflare`], [`ResolverConfig::google`],
//! [`ResolverConfig::quad9`], and [`ResolverConfig::nextdns`] provide
//! ready-made configurations for popular public resolvers.
//!
//! # Features
//!
//! - `system-config` (default): reads `/etc/resolv.conf` and `/etc/hosts` on
//!   Unix and macOS. Without it, [`Resolver::from_system`] falls back to
//!   Cloudflare's public resolvers and the hosts table is empty.

#![warn(missing_docs)]
#![warn(unreachable_pub)]

mod cache;
mod config;
mod error;
mod hosts;
mod https;
mod message;
mod resolver;
mod system;
mod transport;

pub use config::{
    CacheConfig, DohNameServer, DohProtocol, IpStrategy, NameServer, NameServerProtocol, ResolverConfig,
    ResolverOptions,
};
pub use error::Error;
pub use hickory_proto::rr::RecordType;
pub use https::HttpsRecord;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub use message::__fuzz_inspect;
pub use resolver::Resolver;
#[cfg(all(feature = "fuzzing", feature = "system-config"))]
#[doc(hidden)]
pub use system::__fuzz_parse_resolv_conf;
pub use system::system_config;
pub use transport::{BoxFuture, DohEndpoint, DohResponse, DohTransport};
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn __fuzz_parse_hosts(data: &[u8]) -> usize {
    hosts::Hosts::__fuzz_parse(data)
}
