//! A small async DNS stub resolver.
//!
//! The resolver owns DNS wire parsing and encoding, `/etc/hosts` lookups,
//! system configuration parsing, UDP and TCP transports, TTL-aware caching,
//! and CNAME/HTTPS alias chasing. DNS-over-HTTPS is supported through the
//! [`DohTransport`] trait so that packages such as `http` can provide HTTP/2
//! or HTTP/3 transports without creating a dependency cycle.
//!
//! The wire format supports the common record types and preserves unknown
//! record types losslessly. Names are parsed with strict bounds: compression
//! pointers must point backwards, label and name lengths are enforced, and the
//! decoder never allocates from header counts. Encoding writes uncompressed
//! messages; name compression is optional in DNS and is not needed for the
//! single-name queries this resolver sends. Non-ASCII host input is converted
//! with IDNA before it reaches the wire format.
//!
//! Concurrent lookups for the same question are deduplicated. On Unix and
//! macOS with the `system-config` feature, the resolver re-reads
//! `/etc/resolv.conf` and `/etc/hosts` when their modification times change.
//! The cache is bounded by both an entry count and an estimated per-entry size.
//!
//! This is a stub resolver, not a full libc NSS implementation: name service
//! switch modules, mDNS/LLMNR, DNS64, DNS-over-TLS, DNSSEC validation, and
//! 0x20 case randomization/DNS cookies are not implemented. DNSSEC records
//! (`DNSKEY`, `RRSIG`, `DS`, `NSEC`, `NSEC3`) are parsed and preserved as data,
//! but signatures are not validated. DNAME synthesis is not performed (a
//! server-supplied CNAME is followed normally), and address ordering is not
//! RFC 6724. WebAssembly targets can use DoH through a user-supplied
//! [`DohTransport`]; plain UDP/TCP transports are unavailable there.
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
//! - `fuzzing`: exposes hidden helpers used by the fuzz targets.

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
mod wire;

pub use config::{
    CacheConfig, DohNameServer, DohProtocol, IpStrategy, NameServer, NameServerProtocol, ResolverConfig,
    ResolverOptions,
};
pub use error::Error;
pub use https::HttpsRecord;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub use message::__fuzz_inspect;
pub use wire::{
    A, AAAA, Alpn, CAA, CNAME, DNSClass, DNSKEY, DS, DecodeError, Edns, EdnsOption, EncodeError, HINFO, HTTPS, IpHint,
    Ipv6Hint, MX, Mandatory, Message, MessageMetadata, MessageType, NAPTR, NS, NSEC, NSEC3, NSEC3PARAM, Name,
    NameError, OpCode, PTR, Query, RData, RRSIG, Record, RecordType, ResponseCode, SOA, SRV, SSHFP, SVCB, SvcParamKey,
    SvcParamValue, TLSA, TXT, UnknownRData,
};

/// Parses and re-encodes arbitrary bytes. Hidden and only compiled for fuzzing.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn __fuzz_message(data: &[u8]) -> usize {
    match wire::Message::from_vec(data) {
        Ok(message) => {
            let _ = message.to_vec();
            message.estimated_heap_bytes()
        }
        Err(_) => 0,
    }
}

/// Parses and formats an arbitrary presentation-format name. Hidden and only
/// compiled for fuzzing.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn __fuzz_name(data: &str) {
    if let Ok(name) = wire::Name::from_utf8(data) {
        let _ = name.to_utf8();
    }
}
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
