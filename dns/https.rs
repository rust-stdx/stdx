//! HTTPS service binding records (RFC 9460).

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::wire::{Alpn, IpHint, Ipv6Hint, Mandatory, SVCB, SvcParamKey, SvcParamValue};

/// One HTTPS service binding record (RFC 9460).
///
/// The resolver follows `AliasMode` records itself, so records returned by
/// [`crate::Resolver::lookup_https`] are always `ServiceMode` records.
/// Records that require a `mandatory` parameter the resolver does not support
/// are omitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpsRecord {
    /// The record priority. Lower values are preferred.
    pub priority: u16,
    /// The effective target host name, or `None` for the owner name.
    pub target: Option<String>,
    /// The alternative port, or `None` for the origin port.
    pub port: Option<u16>,
    /// The advertised ALPN identifiers. An empty list means only the default
    /// HTTP ALPN set is available.
    pub alpn: Vec<String>,
    /// Whether the default HTTP ALPN set is unavailable.
    pub no_default_alpn: bool,
    /// IPv4 address hints.
    ///
    /// These are unauthenticated DNS data (unless DNSSEC is used) and should be
    /// treated as untrusted by callers.
    pub ipv4_hint: Vec<Ipv4Addr>,
    /// IPv6 address hints.
    ///
    /// These are unauthenticated DNS data (unless DNSSEC is used) and should be
    /// treated as untrusted by callers.
    pub ipv6_hint: Vec<Ipv6Addr>,
}

/// Parses one service-mode SVCB record.
///
/// Returns `None` when the record requires an unsupported `mandatory` key or
/// when a listed mandatory key is absent. This follows RFC 9460's requirement
/// that clients ignore records they cannot fully understand.
pub(crate) fn parse_https_record(svcb: &SVCB) -> Option<HttpsRecord> {
    if let Some((_, SvcParamValue::Mandatory(Mandatory(mandatory)))) =
        svcb.svc_params.iter().find(|(key, _)| *key == SvcParamKey::Mandatory)
    {
        for required in mandatory {
            if !is_supported_key(*required) || !svcb.svc_params.iter().any(|(key, _)| key == required) {
                return None;
            }
        }
    }

    let mut record = HttpsRecord {
        priority: svcb.svc_priority,
        target: None,
        port: None,
        alpn: Vec::new(),
        no_default_alpn: false,
        ipv4_hint: Vec::new(),
        ipv6_hint: Vec::new(),
    };

    let target = svcb.target_name.to_utf8();
    if target != "." && !target.is_empty() {
        let target = target.trim_end_matches('.');
        if !target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        {
            return None;
        }
        record.target = Some(target.to_owned());
    }

    for (key, value) in &svcb.svc_params {
        match (key, value) {
            (SvcParamKey::Alpn, SvcParamValue::Alpn(Alpn(alpn))) => record.alpn = alpn.clone(),
            (SvcParamKey::NoDefaultAlpn, SvcParamValue::NoDefaultAlpn) => record.no_default_alpn = true,
            (SvcParamKey::Port, SvcParamValue::Port(port)) => record.port = Some(*port),
            (SvcParamKey::Ipv4Hint, SvcParamValue::Ipv4Hint(IpHint(hints))) => {
                record.ipv4_hint = hints.iter().map(|hint| hint.0).collect();
            }
            (SvcParamKey::Ipv6Hint, SvcParamValue::Ipv6Hint(Ipv6Hint(hints))) => {
                record.ipv6_hint = hints.iter().map(|hint| hint.0).collect();
            }
            _ => {}
        }
    }

    Some(record)
}

fn is_supported_key(key: SvcParamKey) -> bool {
    matches!(
        key,
        SvcParamKey::Mandatory
            | SvcParamKey::Alpn
            | SvcParamKey::NoDefaultAlpn
            | SvcParamKey::Port
            | SvcParamKey::Ipv4Hint
            | SvcParamKey::Ipv6Hint
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{Mandatory, Name, SVCB, SvcParamKey, SvcParamValue};

    fn target() -> Name {
        let mut name = Name::from_utf8("svc.example.test.").unwrap();
        name.set_fqdn(true);
        name
    }

    #[test]
    fn parses_supported_parameters() {
        let svcb = SVCB::new(
            1,
            target(),
            vec![
                (SvcParamKey::Port, SvcParamValue::Port(8443)),
                (SvcParamKey::Alpn, SvcParamValue::Alpn(Alpn(vec!["h3".to_owned()]))),
            ],
        );
        let record = parse_https_record(&svcb).unwrap();
        assert_eq!(record.port, Some(8443));
        assert_eq!(record.target.as_deref(), Some("svc.example.test"));
        assert_eq!(record.alpn, vec!["h3"]);
    }

    #[test]
    fn rejects_unknown_mandatory_key() {
        let svcb = SVCB::new(
            1,
            target(),
            vec![(
                SvcParamKey::Mandatory,
                SvcParamValue::Mandatory(Mandatory(vec![SvcParamKey::EchConfigList])),
            )],
        );
        assert!(parse_https_record(&svcb).is_none());
    }

    #[test]
    fn rejects_missing_mandatory_key() {
        let svcb = SVCB::new(
            1,
            target(),
            vec![(
                SvcParamKey::Mandatory,
                SvcParamValue::Mandatory(Mandatory(vec![SvcParamKey::Port])),
            )],
        );
        assert!(parse_https_record(&svcb).is_none());
    }

    #[test]
    fn accepts_supported_mandatory_key() {
        let svcb = SVCB::new(
            1,
            target(),
            vec![
                (
                    SvcParamKey::Mandatory,
                    SvcParamValue::Mandatory(Mandatory(vec![SvcParamKey::Alpn])),
                ),
                (SvcParamKey::Alpn, SvcParamValue::Alpn(Alpn(vec!["h3".to_owned()]))),
            ],
        );
        assert!(parse_https_record(&svcb).is_some());
    }

    #[test]
    fn rejects_unusable_target_but_keeps_owner_target() {
        let mut bad = Name::from_utf8("bad_target").unwrap();
        bad.set_fqdn(true);
        assert!(parse_https_record(&SVCB::new(1, bad, Vec::new())).is_none());
        assert!(parse_https_record(&SVCB::new(1, Name::root(), Vec::new())).is_some());
    }
}
