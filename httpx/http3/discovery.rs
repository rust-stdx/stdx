//! HTTPS RR (RFC 9460) filtering for HTTP/3 discovery.

use std::net::IpAddr;

use crate::dns::HttpsRecord;

/// A resolved HTTP/3 endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct H3Target {
    /// The host to resolve and connect to.
    pub(crate) host: String,
    /// The UDP port to connect to.
    pub(crate) port: u16,
    /// Address hints from the HTTPS record, if any.
    pub(crate) hints: Vec<IpAddr>,
}

/// Returns the highest-priority HTTPS record that advertises `h3`.
///
/// Records whose SVCB ALPN set does not contain `h3` are skipped. An empty
/// `alpn` list means only the scheme's default set (`http/1.1` for `https`) is
/// advertised, so it cannot select HTTP/3.
pub(crate) fn h3_target(origin_host: &str, origin_port: u16, records: &[HttpsRecord]) -> Option<H3Target> {
    // Bound work for custom `DnsResolver` implementations that do not apply
    // the built-in resolver's record cap.
    const MAX_RECORDS: usize = 16;
    let mut records: Vec<&HttpsRecord> = records.iter().collect();
    records.sort_by_key(|record| record.priority);

    for record in records.into_iter().take(MAX_RECORDS) {
        if !record.alpn.iter().any(|alpn| alpn == "h3") {
            continue;
        }
        let host = record.target.clone().unwrap_or_else(|| origin_host.to_owned());
        let port = record.port.unwrap_or(origin_port);
        if port == 0 {
            continue;
        }
        let mut hints = Vec::with_capacity(record.ipv4_hint.len() + record.ipv6_hint.len());
        hints.extend(record.ipv4_hint.iter().copied().map(IpAddr::V4));
        hints.extend(record.ipv6_hint.iter().copied().map(IpAddr::V6));
        return Some(H3Target {
            host,
            port,
            hints,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    fn record(priority: u16, alpn: &[&str]) -> HttpsRecord {
        HttpsRecord {
            priority,
            target: None,
            port: None,
            alpn: alpn.iter().map(|value| (*value).to_owned()).collect(),
            no_default_alpn: false,
            ipv4_hint: Vec::new(),
            ipv6_hint: Vec::new(),
        }
    }

    #[test]
    fn selects_lowest_priority_h3_record() {
        let mut first = record(10, &["h2"]);
        first.port = Some(8443);
        let mut second = record(20, &["h3"]);
        second.target = Some("h3.example.net".into());
        second.port = Some(9443);
        second.ipv4_hint = vec![Ipv4Addr::new(192, 0, 2, 1)];
        second.ipv6_hint = vec![Ipv6Addr::LOCALHOST];

        let target = h3_target("example.com", 443, &[second, first]).unwrap();
        assert_eq!(target.host, "h3.example.net");
        assert_eq!(target.port, 9443);
        assert_eq!(target.hints.len(), 2);
    }

    #[test]
    fn rejects_records_without_h3() {
        assert!(h3_target("example.com", 443, &[record(1, &["h2"]), record(2, &[])]).is_none());
    }

    #[test]
    fn no_default_alpn_still_allows_h3() {
        let mut record = record(1, &["h3"]);
        record.no_default_alpn = true;
        assert!(h3_target("example.com", 443, &[record]).is_some());
    }

    #[test]
    fn empty_record_uses_origin() {
        let target = h3_target("example.com", 443, &[record(1, &["h3"])]).unwrap();
        assert_eq!(target.host, "example.com");
        assert_eq!(target.port, 443);
        assert!(target.hints.is_empty());
    }
}
