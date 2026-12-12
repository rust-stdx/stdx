//! `/etc/hosts` parsing and lookup.

#[cfg(any(feature = "system-config", feature = "fuzzing", test))]
use std::str::FromStr;
use std::{collections::HashMap, net::IpAddr};

/// Maximum size of a hosts file that will be read.
#[cfg(all(feature = "system-config", unix))]
const MAX_HOSTS_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of names accepted from one hosts file.
#[cfg(any(feature = "system-config", feature = "fuzzing", test))]
const MAX_HOSTS_ENTRIES: usize = 100_000;
/// Maximum length of one hosts line.
#[cfg(any(feature = "system-config", feature = "fuzzing", test))]
const MAX_HOSTS_LINE: usize = 4096;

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
            match read_capped("/etc/hosts", MAX_HOSTS_BYTES) {
                Some(data) => Hosts::parse(&data),
                None => Hosts::default(),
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
            if line.len() > MAX_HOSTS_LINE {
                continue;
            }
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
                if entries.len() >= MAX_HOSTS_ENTRIES && !entries.contains_key(&name) {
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
    pub(crate) fn lookup_into(&self, name: &str, addresses: &mut small_collections::SmallVec<IpAddr, 8>) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let name = name.strip_suffix('.').unwrap_or(name);
        let entry = if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
            self.entries.get(&name.to_ascii_lowercase())
        } else {
            self.entries.get(name)
        };
        let Some(entry) = entry else {
            return false;
        };
        addresses.clear();
        addresses.extend_from_slice(entry);
        true
    }

    /// Returns the addresses for `name`, if present.
    ///
    /// This convenience wrapper allocates; the resolver uses
    /// [`Hosts::lookup_into`] instead.
    #[cfg(test)]
    pub(crate) fn lookup(&self, name: &str) -> Option<Vec<IpAddr>> {
        let mut addresses = small_collections::SmallVec::new();
        self.lookup_into(name, &mut addresses).then(|| addresses.to_vec())
    }
}

#[cfg(all(feature = "system-config", unix))]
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
    fn ignores_overlong_lines() {
        let mut data = vec![b'a'; MAX_HOSTS_LINE + 1];
        data.extend_from_slice(b"\n192.0.2.1 host\n");
        let hosts = Hosts::parse(&data);
        assert_eq!(hosts.lookup("host"), Some(vec![IpAddr::from_str("192.0.2.1").unwrap()]));
    }

    #[test]
    fn ignores_comments_and_invalid_lines() {
        let hosts = Hosts::parse(b"# comment\nnot-an-ip host\n192.0.2.1 host # trailing\n");
        assert_eq!(hosts.lookup("host"), Some(vec![IpAddr::from_str("192.0.2.1").unwrap()]));
    }
}
