//! `/etc/hosts` parsing and lookup.

#[cfg(any(feature = "system-config", feature = "fuzzing", test))]
use std::str::FromStr;
use std::{collections::HashMap, net::IpAddr};

/// A parsed hosts file.
#[derive(Clone, Debug, Default)]
pub(crate) struct Hosts {
    entries: HashMap<String, Vec<IpAddr>>,
}

impl Hosts {
    /// Reads the system hosts file.
    ///
    /// Missing or unreadable files produce an empty table.
    pub(crate) fn from_system() -> Self {
        #[cfg(all(feature = "system-config", unix))]
        {
            match std::fs::read("/etc/hosts") {
                Ok(data) => Hosts::parse(&data),
                Err(_) => Hosts::default(),
            }
        }
        #[cfg(not(all(feature = "system-config", unix)))]
        {
            Hosts::default()
        }
    }

    /// Parses hosts-file contents.
    #[cfg(any(feature = "system-config", feature = "fuzzing", test))]
    #[cfg_attr(any(target_arch = "wasm32", not(feature = "system-config")), allow(dead_code))]
    pub(crate) fn parse(data: &[u8]) -> Self {
        let text = String::from_utf8_lossy(data);
        let mut entries: HashMap<String, Vec<IpAddr>> = HashMap::new();

        for line in text.lines() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            let mut fields = line.split_whitespace();
            let Some(address) = fields.next() else {
                continue;
            };
            let Ok(address) = IpAddr::from_str(address) else {
                continue;
            };
            for name in fields {
                let name = normalize(name);
                if name.is_empty() {
                    continue;
                }
                let addresses = entries.entry(name).or_default();
                if !addresses.contains(&address) {
                    addresses.push(address);
                }
            }
        }

        Hosts {
            entries,
        }
    }

    #[cfg(feature = "fuzzing")]
    pub(crate) fn __fuzz_parse(data: &[u8]) -> usize {
        Hosts::parse(data).entries.len()
    }

    /// Returns the addresses for `name`, if present.
    ///
    /// Names are matched case-insensitively with an optional trailing dot. The
    /// common already-lowercase form does not allocate.
    pub(crate) fn lookup(&self, name: &str) -> Option<Vec<IpAddr>> {
        if self.entries.is_empty() {
            return None;
        }
        let name = name.strip_suffix('.').unwrap_or(name);
        if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
            self.entries.get(&name.to_ascii_lowercase()).cloned()
        } else {
            self.entries.get(name).cloned()
        }
    }
}

#[cfg_attr(any(target_arch = "wasm32", not(feature = "system-config")), allow(dead_code))]
fn normalize(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addresses_and_aliases() {
        let hosts = Hosts::parse(
            b"127.0.0.1 localhost localhost.localdomain\n::1 localhost\n192.0.2.1 example.test alias.test\n",
        );
        assert_eq!(
            hosts.lookup("LOCALHOST"),
            Some(vec![IpAddr::from_str("127.0.0.1").unwrap(), IpAddr::from_str("::1").unwrap(),])
        );
        assert_eq!(hosts.lookup("alias.test."), Some(vec![IpAddr::from_str("192.0.2.1").unwrap()]));
    }

    #[test]
    fn deduplicates_addresses_and_tolerates_invalid_utf8() {
        let hosts = Hosts::parse(b"192.0.2.1 host host.\n192.0.2.1 HOST\n\xff host\n");
        assert_eq!(hosts.lookup("host"), Some(vec![IpAddr::from_str("192.0.2.1").unwrap()]));
    }

    #[test]
    fn lookup_strips_a_single_trailing_dot_and_is_case_insensitive() {
        let hosts = Hosts::parse(b"192.0.2.1 Example.Test\n");
        assert!(hosts.lookup("example.test").is_some());
        assert!(hosts.lookup("EXAMPLE.TEST.").is_some());
        assert!(hosts.lookup("example.test..").is_none());
    }

    #[test]
    fn ignores_comments_and_invalid_lines() {
        let hosts = Hosts::parse(b"# comment\nnot-an-ip host\n192.0.2.1 host # trailing\n");
        assert_eq!(hosts.lookup("host"), Some(vec![IpAddr::from_str("192.0.2.1").unwrap()]));
    }
}
