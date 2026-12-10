//! Parsing and caching of the `Alt-Svc` response header (RFC 7838).

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use url::Host;

use crate::http_types::HeaderMap;

const MAX_ALT_SVC_VALUE: usize = 4 * 1024;
const MAX_ALT_SVC_ENTRIES: usize = 256;
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The authority advertised by an alternative service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Authority {
    /// The alternative host, or `None` to reuse the origin host.
    pub(crate) host: Option<String>,
    /// The alternative port.
    pub(crate) port: u16,
}

impl Authority {
    pub(crate) fn host<'a>(&'a self, origin_host: &'a str) -> &'a str {
        self.host.as_deref().unwrap_or(origin_host)
    }

    pub(crate) fn to_header_value(&self, origin_host: &str) -> String {
        let host = self.host(origin_host);
        if host.contains(':') {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AltSvcEntry {
    pub(crate) authority: Authority,
    expires: Instant,
}

/// A bounded, in-memory `Alt-Svc` cache keyed by origin.
#[derive(Default)]
pub(crate) struct AltSvcCache {
    entries: HashMap<String, HashMap<u16, AltSvcEntry>>,
}

impl AltSvcCache {
    /// Returns the live `h3` alternative for `origin`, if any.
    pub(crate) fn get(&mut self, host: &str, port: u16, now: Instant) -> Option<Authority> {
        let mut drop_host = false;
        let result = match self.entries.get_mut(host) {
            Some(by_port) => match by_port.get(&port) {
                Some(entry) if entry.expires > now => Some(entry.authority.clone()),
                Some(_) => {
                    by_port.remove(&port);
                    drop_host = by_port.is_empty();
                    None
                }
                None => None,
            },
            None => None,
        };
        if drop_host {
            self.entries.remove(host);
        }
        result
    }

    /// Applies the `Alt-Svc` headers from a response for `origin`.
    ///
    /// A valid `Alt-Svc` header replaces the cached alternative for that
    /// origin, as required by RFC 7838. This client keeps one alternative per
    /// origin (the first usable `h3` entry). `clear` and `ma=0` remove it.
    pub(crate) fn observe(&mut self, host: &str, port: u16, headers: &HeaderMap, now: Instant) {
        let values: Vec<_> = headers.get_all("alt-svc").iter().collect();
        if values.is_empty() {
            return;
        }

        let mut parsed = Vec::new();
        let mut clear = false;
        let mut saw_header = false;
        for value in values {
            let Ok(value) = value.to_str() else {
                continue;
            };
            if value.len() > MAX_ALT_SVC_VALUE {
                continue;
            }
            saw_header = true;
            for item in split_list(value) {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if item.eq_ignore_ascii_case("clear") {
                    clear = true;
                    continue;
                }
                if let Some(entry) = parse_entry(item, port, now) {
                    parsed.push(entry);
                }
            }
        }

        if clear {
            self.remove(host, port);
            return;
        }
        if !saw_header {
            return;
        }

        let existing = usize::from(
            self.entries
                .get(host)
                .is_some_and(|by_port| by_port.contains_key(&port)),
        );
        let total = self.total_entries() - existing;
        let drop_host = {
            let by_port = self.entries.entry(host.to_owned()).or_default();
            by_port.remove(&port);
            for (authority, expires) in parsed {
                if expires <= now || total >= MAX_ALT_SVC_ENTRIES {
                    continue;
                }
                by_port.insert(
                    port,
                    AltSvcEntry {
                        authority,
                        expires,
                    },
                );
                // The cache holds one alternative per origin. Keep the first
                // usable entry rather than letting a later one overwrite it.
                break;
            }
            by_port.is_empty()
        };
        if drop_host {
            self.entries.remove(host);
        }
    }

    fn remove(&mut self, host: &str, port: u16) {
        let mut drop_host = false;
        if let Some(by_port) = self.entries.get_mut(host) {
            by_port.remove(&port);
            drop_host = by_port.is_empty();
        }
        if drop_host {
            self.entries.remove(host);
        }
    }

    fn total_entries(&self) -> usize {
        self.entries.values().map(HashMap::len).sum()
    }
}

fn parse_entry(item: &str, origin_port: u16, now: Instant) -> Option<(Authority, Instant)> {
    let (protocol, rest) = item.split_once('=')?;
    if !protocol.trim().eq_ignore_ascii_case("h3") {
        return None;
    }
    let rest = rest.trim();
    let (authority, params) = parse_quoted(rest)?;
    let authority = parse_authority(&authority, origin_port)?;

    let mut max_age = DEFAULT_MAX_AGE;
    let mut persist = false;
    for param in params.split(';') {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        let Some((name, value)) = param.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim().trim_matches('"');
        if name.eq_ignore_ascii_case("ma") {
            let seconds = value.parse::<u64>().ok()?;
            max_age = Duration::from_secs(seconds).min(MAX_MAX_AGE);
        } else if name.eq_ignore_ascii_case("persist") {
            persist = value == "1" || value.eq_ignore_ascii_case("true");
        }
    }
    let _ = persist;

    Some((authority, now + max_age))
}

fn parse_quoted(value: &str) -> Option<(String, &str)> {
    let mut chars = value.char_indices();
    let (_, first) = chars.next()?;
    if first != '"' {
        return None;
    }
    for (index, ch) in chars {
        if ch == '"' {
            let quoted = &value[1..index];
            let rest = &value[index + 1..];
            return Some((quoted.to_owned(), rest));
        }
        if ch == '\\' || ch.is_control() {
            return None;
        }
    }
    None
}

fn parse_authority(value: &str, origin_port: u16) -> Option<Authority> {
    if value.is_empty()
        || value
            .bytes()
            .any(|byte| matches!(byte, b'/' | b'?' | b'#' | b'@' | b'\\') || byte.is_ascii_control())
    {
        return None;
    }

    let (host, port) = if let Some(rest) = value.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let port = rest[end + 1..].strip_prefix(':')?;
        (Some(host.to_owned()), port)
    } else {
        let (host, port) = value.rsplit_once(':')?;
        (if host.is_empty() { None } else { Some(host.to_owned()) }, port)
    };

    let port = port.parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    // Chrome-style hardening: do not allow an advertisement to move between a
    // privileged and an unprivileged port.
    if (port < 1024) != (origin_port < 1024) {
        return None;
    }

    let host = match host {
        Some(host) => {
            let parsed = if host.contains(':') {
                Host::Ipv6(host.parse().ok()?)
            } else {
                Host::parse(host.trim()).ok()?
            };
            Some(match parsed {
                Host::Domain(domain) => domain.to_ascii_lowercase(),
                Host::Ipv4(ip) => ip.to_string(),
                Host::Ipv6(ip) => ip.to_string(),
            })
        }
        None => None,
    };

    Some(Authority {
        host,
        port,
    })
}

fn split_list(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, ch) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                out.push(&value[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    out.push(&value[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_types::{HeaderName, HeaderValue};

    fn headers(value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(HeaderName::from_static("alt-svc"), HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn parses_same_host() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 8443);
        cache.observe(origin.0, origin.1, &headers(r#"h3=":8443"; ma=60"#), now);
        assert_eq!(
            cache.get(origin.0, origin.1, now),
            Some(Authority {
                host: None,
                port: 8443
            })
        );
    }

    #[test]
    fn parses_alternate_host_and_ignores_other_protocols() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 8443);
        cache.observe(
            origin.0,
            origin.1,
            &headers(r#"h2="alt.example.com:8443"; ma=60, h3="cdn.example.com:8443"; ma=60"#),
            now,
        );
        assert_eq!(
            cache.get(origin.0, origin.1, now),
            Some(Authority {
                host: Some("cdn.example.com".to_owned()),
                port: 8443
            })
        );
    }

    #[test]
    fn multiple_h3_alternatives_keep_the_first() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 8443);
        cache.observe(origin.0, origin.1, &headers(r#"h3=":8443"; ma=60, h3=":9443"; ma=60"#), now);
        assert_eq!(
            cache.get(origin.0, origin.1, now),
            Some(Authority {
                host: None,
                port: 8443
            })
        );
    }

    #[test]
    fn clear_removes_entries() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 8443);
        cache.observe(origin.0, origin.1, &headers(r#"h3=":8443""#), now);
        assert!(cache.get(origin.0, origin.1, now).is_some());
        cache.observe(origin.0, origin.1, &headers("clear"), now);
        assert!(cache.get(origin.0, origin.1, now).is_none());
    }

    #[test]
    fn ma_zero_removes_the_entry() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 8443);
        cache.observe(origin.0, origin.1, &headers(r#"h3=":8443""#), now);
        assert!(cache.get(origin.0, origin.1, now).is_some());
        cache.observe(origin.0, origin.1, &headers(r#"h3=":8443"; ma=0"#), now);
        assert!(cache.get(origin.0, origin.1, now).is_none());
    }

    #[test]
    fn a_non_h3_header_replaces_cached_h3() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 8443);
        cache.observe(origin.0, origin.1, &headers(r#"h3=":8443""#), now);
        assert!(cache.get(origin.0, origin.1, now).is_some());
        cache.observe(origin.0, origin.1, &headers(r#"h2=":8443""#), now);
        assert!(cache.get(origin.0, origin.1, now).is_none());
    }

    #[test]
    fn rejects_missing_or_path_like_authority() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 443);
        cache.observe(origin.0, origin.1, &headers(r#"h3="/admin""#), now);
        assert!(cache.get(origin.0, origin.1, now).is_none());

        cache.observe(origin.0, origin.1, &headers(r#"h3="user@example.com:8443""#), now);
        assert!(cache.get(origin.0, origin.1, now).is_none());
    }

    #[test]
    fn rejects_privileged_port_switch() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 443);
        cache.observe(origin.0, origin.1, &headers(r#"h3=":8443""#), now);
        assert!(cache.get(origin.0, origin.1, now).is_none());
    }

    #[test]
    fn parses_ipv6_authority() {
        let now = Instant::now();
        let mut cache = AltSvcCache::default();
        let origin = ("example.com", 8443);
        cache.observe(origin.0, origin.1, &headers(r#"h3="[2001:db8::1]:8443""#), now);
        assert_eq!(
            cache.get(origin.0, origin.1, now),
            Some(Authority {
                host: Some("2001:db8::1".to_owned()),
                port: 8443
            })
        );
    }
}
