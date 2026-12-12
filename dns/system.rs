//! System resolver configuration.

#[cfg(all(feature = "system-config", unix))]
use std::ffi::CString;
#[cfg(feature = "system-config")]
use std::{net::IpAddr, str::FromStr};

#[cfg(feature = "system-config")]
use crate::config::NameServer;
use crate::config::{ResolverConfig, ResolverOptions};

#[cfg(feature = "system-config")]
const MAX_NAME_SERVERS: usize = 8;
#[cfg(feature = "system-config")]
const MAX_SEARCH_DOMAINS: usize = 6;
#[cfg(feature = "system-config")]
const MAX_TIMEOUT_SECS: u64 = 30;
#[cfg(feature = "system-config")]
const MAX_RESOLV_CONF_BYTES: usize = 64 * 1024;
#[cfg(feature = "system-config")]
const MAX_CONFIG_LINE_BYTES: usize = 4096;

/// Returns the system resolver configuration, or Cloudflare when no usable
/// configuration is available.
pub fn system_config() -> (ResolverConfig, ResolverOptions) {
    #[cfg(feature = "system-config")]
    if let Some(data) = read_capped("/etc/resolv.conf", MAX_RESOLV_CONF_BYTES) {
        let (config, options) = parse_resolv_conf(&data);
        if config.name_servers.is_empty() {
            let mut fallback = ResolverConfig::cloudflare();
            fallback.search = config.search;
            return (fallback, options);
        }
        return (config, options);
    }

    (ResolverConfig::cloudflare(), ResolverOptions::default())
}

#[cfg(feature = "system-config")]
fn read_capped(path: &str, limit: usize) -> Option<Vec<u8>> {
    use std::io::Read;

    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > limit as u64 {
        return None;
    }
    let mut data = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut data).ok()?;
    (data.len() <= limit).then_some(data)
}

/// Parses `/etc/resolv.conf` contents.
///
/// Malformed `nameserver` lines are ignored. When no name server is present,
/// the caller decides whether to fall back to a public resolver.
#[cfg(feature = "system-config")]
pub(crate) fn parse_resolv_conf(data: &[u8]) -> (ResolverConfig, ResolverOptions) {
    let text = String::from_utf8_lossy(data);
    let mut search: Vec<String> = Vec::new();
    let mut domain: Option<String> = None;
    let mut options = ResolverOptions::default();
    let mut name_servers: Vec<NameServer> = Vec::new();
    let mut force_tcp = false;

    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if line.len() > MAX_CONFIG_LINE_BYTES {
            continue;
        }
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("nameserver") => {
                let Some(value) = fields.next() else {
                    continue;
                };
                let Some((address, scope_id)) = parse_nameserver(value) else {
                    continue;
                };
                if name_servers.len() >= MAX_NAME_SERVERS {
                    continue;
                }
                let mut server = if force_tcp {
                    NameServer::tcp(address)
                } else {
                    NameServer::udp(address)
                };
                server.scope_id = scope_id;
                name_servers.push(server);
            }
            Some("search") => {
                search = fields.filter_map(normalize_domain).take(MAX_SEARCH_DOMAINS).collect();
            }
            Some("domain") => {
                domain = fields.next().and_then(normalize_domain);
            }
            Some("options") => {
                for option in fields {
                    if let Some(value) = option.strip_prefix("ndots:") {
                        if let Ok(value) = value.parse::<usize>() {
                            options.ndots = value.min(15);
                        }
                    } else if let Some(value) = option.strip_prefix("timeout:") {
                        if let Ok(value) = value.parse::<u64>() {
                            options.timeout = std::time::Duration::from_secs(value.clamp(1, MAX_TIMEOUT_SECS));
                        }
                    } else if let Some(value) = option.strip_prefix("attempts:") {
                        if let Ok(value) = value.parse::<usize>() {
                            options.attempts = value.clamp(1, 10);
                        }
                    } else if option == "edns0" {
                        options.edns0 = true;
                    } else if matches!(option, "use-vc" | "usevc" | "tcp") {
                        force_tcp = true;
                    }
                }
            }
            _ => {}
        }
    }

    if search.is_empty()
        && let Some(domain) = domain
    {
        search.push(domain);
    }

    // A `use-vc` option can appear after the nameserver lines it affects.
    if force_tcp {
        for server in &mut name_servers {
            if matches!(server.protocol, crate::config::NameServerProtocol::Udp) {
                server.protocol = crate::config::NameServerProtocol::Tcp;
            }
        }
    }

    (
        ResolverConfig {
            search,
            name_servers,
        },
        options,
    )
}

#[cfg(feature = "system-config")]
fn parse_nameserver(value: &str) -> Option<(IpAddr, Option<u32>)> {
    let (address, zone) = match value.split_once('%') {
        Some((address, zone)) => (address, Some(zone)),
        None => (value, None),
    };
    let address = IpAddr::from_str(address).ok()?;
    let scope_id = match (address, zone) {
        (IpAddr::V6(_), Some(zone)) => interface_index(zone),
        _ => None,
    };
    Some((address, scope_id))
}

/// Resolves an IPv6 zone identifier to an interface index.
///
/// A numeric zone (`%7`) is already an interface index and is accepted on every
/// platform. A named zone (`%en0`) is resolved with `if_nametoindex` on Unix and
/// is rejected elsewhere.
#[cfg(feature = "system-config")]
fn interface_index(zone: &str) -> Option<u32> {
    if let Ok(index) = zone.parse::<u32>() {
        return Some(index);
    }
    interface_index_from_name(zone)
}

#[cfg(all(feature = "system-config", unix))]
fn interface_index_from_name(zone: &str) -> Option<u32> {
    let name = CString::new(zone).ok()?;
    // SAFETY: `name` is a valid NUL-terminated C string for the duration of
    // the call, and `if_nametoindex` does not retain the pointer.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    (index != 0).then_some(index)
}

#[cfg(all(feature = "system-config", not(unix)))]
fn interface_index_from_name(_zone: &str) -> Option<u32> {
    None
}

#[cfg(all(feature = "fuzzing", feature = "system-config"))]
#[doc(hidden)]
pub fn __fuzz_parse_resolv_conf(data: &[u8]) -> usize {
    let (config, options) = parse_resolv_conf(data);
    config.name_servers.len() + config.search.len() + options.attempts + options.ndots
}

#[cfg(feature = "system-config")]
fn normalize_domain(domain: &str) -> Option<String> {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty() || domain == "--" {
        None
    } else {
        Some(domain)
    }
}

#[cfg(all(test, feature = "system-config"))]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    #[test]
    fn parses_common_directives() {
        let (config, options) = parse_resolv_conf(
            b"# comment\nnameserver 192.0.2.53\nnameserver fe80::1%en0\nnameserver fe80::2%7\nsearch example.test corp.test\noptions ndots:2 timeout:3 attempts:4 edns0\n",
        );
        assert_eq!(config.name_servers.len(), 3);
        assert_eq!(config.name_servers[0].address, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53)));
        assert_eq!(config.name_servers[1].address, IpAddr::from_str("fe80::1").unwrap());
        assert_eq!(config.name_servers[2].address, IpAddr::from_str("fe80::2").unwrap());
        assert_eq!(config.name_servers[2].scope_id, Some(7));
        assert_eq!(config.search, vec!["example.test", "corp.test"]);
        assert_eq!(options.ndots, 2);
        assert_eq!(options.timeout, std::time::Duration::from_secs(3));
        assert_eq!(options.attempts, 4);
    }

    #[test]
    fn domain_sets_search_when_missing() {
        let (config, _) = parse_resolv_conf(b"domain example.test\nnameserver 192.0.2.53\n");
        assert_eq!(config.search, vec!["example.test"]);
    }

    #[test]
    fn use_vc_selects_tcp() {
        let (config, _) = parse_resolv_conf(b"nameserver 192.0.2.53\noptions use-vc\n");
        assert!(matches!(
            config.name_servers[0].protocol,
            crate::config::NameServerProtocol::Tcp
        ));
    }

    #[test]
    fn caps_search_domains_and_timeout() {
        let (config, options) = parse_resolv_conf(
            b"nameserver 192.0.2.53\nsearch a.test b.test c.test d.test e.test f.test g.test h.test\noptions timeout:999\n",
        );
        assert_eq!(config.search.len(), 6);
        assert_eq!(config.search.last().map(String::as_str), Some("f.test"));
        assert_eq!(options.timeout, std::time::Duration::from_secs(30));
    }

    #[test]
    fn tolerates_invalid_utf8_and_crlf() {
        let (config, options) = parse_resolv_conf(b"nameserver 192.0.2.53\r\nsearch example.test\r\n\xff\n");
        assert_eq!(config.name_servers.len(), 1);
        assert_eq!(config.search, vec!["example.test"]);
        assert!(options.timeout > std::time::Duration::ZERO);
    }

    #[test]
    fn comments_and_inline_semicolons_are_ignored() {
        let (config, _) = parse_resolv_conf(b"# comment\n; another\nnameserver 192.0.2.53 ; trailing\n");
        assert_eq!(config.name_servers.len(), 1);
    }

    #[test]
    fn ignores_overlong_lines() {
        let mut data = vec![b'a'; MAX_CONFIG_LINE_BYTES + 1];
        data.extend_from_slice(b"\nnameserver 192.0.2.53\n");
        let (config, _) = parse_resolv_conf(&data);
        assert_eq!(config.name_servers.len(), 1);
    }

    #[test]
    fn ignores_invalid_servers() {
        let (config, _) = parse_resolv_conf(b"nameserver not-an-ip\nnameserver 192.0.2.53\n");
        assert_eq!(config.name_servers.len(), 1);
    }
}
