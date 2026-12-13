//! Domain names.

use std::{
    borrow::Cow,
    fmt,
    hash::{Hash, Hasher},
};

use small_collections::SmallVec;

use super::{DecodeError, EncodeError, MAX_LABEL_SIZE, MAX_NAME_SIZE};

/// Maximum size of a name in presentation format, including escapes.
const MAX_PRESENTATION_NAME: usize = 4096;

/// A domain name stored as uncompressed wire labels.
///
/// Equality and hashing are case-insensitive but label-aware, as required by
/// DNS. The original case is preserved for display and re-encoding.
#[derive(Clone)]
pub struct Name {
    // Concatenated length-prefixed labels without the terminating root label.
    wire: SmallVec<u8, 24>,
    fqdn: bool,
}

/// An error produced while parsing a domain name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NameError {
    reason: &'static str,
}

impl NameError {
    fn new(reason: &'static str) -> Self {
        NameError {
            reason,
        }
    }

    /// Returns a short human-readable description of the error.
    pub fn reason(self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason)
    }
}

impl core::error::Error for NameError {}

impl Default for Name {
    fn default() -> Self {
        Name::root()
    }
}

impl Name {
    /// Creates the root name (`.`).
    pub fn root() -> Self {
        Name {
            wire: SmallVec::new(),
            fqdn: true,
        }
    }

    /// Returns whether this is the root name.
    pub fn is_root(&self) -> bool {
        self.wire.is_empty()
    }

    /// Returns whether the name is fully qualified (ends in the root label).
    pub fn is_fqdn(&self) -> bool {
        self.fqdn
    }

    /// Marks an absolute or relative name as fully qualified.
    pub fn set_fqdn(&mut self, fqdn: bool) {
        self.fqdn = fqdn;
    }

    /// Returns this name as a fully qualified name.
    #[must_use]
    pub fn to_fqdn(mut self) -> Self {
        self.fqdn = true;
        self
    }

    /// Returns the number of labels, excluding the root label.
    pub fn num_labels(&self) -> usize {
        let mut labels = 0;
        let mut offset = 0;
        while offset < self.wire.len() {
            let len = self.wire[offset] as usize;
            labels += 1;
            offset += 1 + len;
        }
        labels
    }

    /// Parses a presentation-format name.
    ///
    /// Non-ASCII input is converted with IDNA (UTS #46) first. Escapes are
    /// accepted as `\DDD` (a three-digit decimal octet) or `\X` (a literal
    /// octet), matching common DNS configuration files.
    ///
    /// # Errors
    ///
    /// Returns [`NameError`] when the input is empty, contains an empty label,
    /// a label longer than 63 bytes, a name longer than 255 wire bytes, an
    /// unescaped control character, or invalid IDNA input.
    pub fn from_utf8(value: &str) -> Result<Self, NameError> {
        if value.is_empty() {
            return Err(NameError::new("name is empty"));
        }
        if value.len() > MAX_PRESENTATION_NAME {
            return Err(NameError::new("name is too long"));
        }
        if value.is_ascii() {
            return Self::from_ascii(value);
        }
        let ascii = idna::domain_to_ascii_cow(value.as_bytes(), idna::AsciiDenyList::URL)
            .map_err(|_| NameError::new("invalid internationalized name"))?;
        Self::from_ascii(&ascii)
    }

    /// Parses an ASCII presentation-format name.
    ///
    /// # Errors
    ///
    /// See [`Name::from_utf8`].
    pub fn from_ascii(value: &str) -> Result<Self, NameError> {
        if value.is_empty() {
            return Err(NameError::new("name is empty"));
        }
        if value.len() > MAX_PRESENTATION_NAME {
            return Err(NameError::new("name is too long"));
        }
        if value == "." {
            return Ok(Name::root());
        }
        if value == ".." {
            return Err(NameError::new("name contains an empty label"));
        }

        let bytes = value.as_bytes();
        let mut wire: SmallVec<u8, 24> = SmallVec::new();
        let mut label: SmallVec<u8, 24> = SmallVec::new();
        let mut index = 0;
        let mut fqdn = false;

        while index < bytes.len() {
            match bytes[index] {
                b'.' => {
                    Self::push_label(&mut wire, &mut label)?;
                    index += 1;
                    if index == bytes.len() {
                        fqdn = true;
                    }
                }
                b'\\' => {
                    index += 1;
                    if index == bytes.len() {
                        return Err(NameError::new("trailing escape in name"));
                    }
                    if index + 2 < bytes.len() && bytes[index].is_ascii_digit() {
                        let mut value = 0u16;
                        for digit in &bytes[index..index + 3] {
                            if !digit.is_ascii_digit() {
                                return Err(NameError::new("invalid decimal escape in name"));
                            }
                            value = value * 10 + u16::from(digit - b'0');
                        }
                        if value > 255 {
                            return Err(NameError::new("decimal escape is larger than 255"));
                        }
                        label.push(value as u8);
                        index += 3;
                    } else {
                        if bytes[index] > 0x7e || bytes[index] < 0x21 {
                            return Err(NameError::new("invalid escaped character in name"));
                        }
                        label.push(bytes[index]);
                        index += 1;
                    }
                }
                byte if !(0x21..=0x7e).contains(&byte) => {
                    return Err(NameError::new("name contains an unescaped control or non-ASCII byte"));
                }
                byte => {
                    label.push(byte);
                    index += 1;
                }
            }
        }

        if !label.is_empty() || !fqdn {
            Self::push_label(&mut wire, &mut label)?;
        }
        if wire.len() + 1 > MAX_NAME_SIZE {
            return Err(NameError::new("name is longer than 255 bytes"));
        }
        Ok(Name {
            wire,
            fqdn,
        })
    }

    fn push_label(wire: &mut SmallVec<u8, 24>, label: &mut SmallVec<u8, 24>) -> Result<(), NameError> {
        if label.is_empty() {
            return Err(NameError::new("name contains an empty label"));
        }
        if label.len() > MAX_LABEL_SIZE {
            return Err(NameError::new("label is longer than 63 bytes"));
        }
        wire.push(label.len() as u8);
        wire.extend_from_slice(label);
        label.clear();
        Ok(())
    }

    /// Builds a name from validated uncompressed wire labels (without the root).
    pub(crate) fn from_wire(wire: &[u8]) -> Result<Self, DecodeError> {
        let mut offset = 0;
        let mut total = 1;
        while offset < wire.len() {
            let len = wire[offset] as usize;
            if len > MAX_LABEL_SIZE {
                return Err(DecodeError::LabelTooLong);
            }
            if offset + 1 + len > wire.len() {
                return Err(DecodeError::UnexpectedEnd);
            }
            total += 1 + len;
            if total > MAX_NAME_SIZE {
                return Err(DecodeError::NameTooLong);
            }
            offset += 1 + len;
        }
        if offset != wire.len() {
            return Err(DecodeError::UnexpectedEnd);
        }
        let mut name = Name {
            wire: SmallVec::with_capacity(wire.len()),
            fqdn: true,
        };
        name.wire.extend_from_slice(wire);
        Ok(name)
    }

    /// Returns the uncompressed wire labels, without the terminating root.
    pub fn labels_wire(&self) -> &[u8] {
        &self.wire
    }

    /// Iterates over the labels, without the root label.
    pub fn labels(&self) -> impl Iterator<Item = &[u8]> {
        Labels {
            wire: &self.wire,
            offset: 0,
        }
    }

    /// Appends `domain` to this relative name.
    ///
    /// # Errors
    ///
    /// Returns an error when the result would exceed the DNS name length
    /// limit. The result is fully qualified when `domain` is.
    pub fn append_domain(&self, domain: &Name) -> Result<Name, NameError> {
        if self.wire.len() + domain.wire.len() + 1 > MAX_NAME_SIZE {
            return Err(NameError::new("name is longer than 255 bytes"));
        }
        let mut wire = SmallVec::with_capacity(self.wire.len() + domain.wire.len());
        wire.extend_from_slice(&self.wire);
        wire.extend_from_slice(&domain.wire);
        Ok(Name {
            wire,
            fqdn: domain.fqdn,
        })
    }

    /// Returns the parent name, or `None` for the root.
    pub fn parent(&self) -> Option<Name> {
        if self.wire.is_empty() {
            return None;
        }
        let first = 1 + self.wire[0] as usize;
        let mut wire = SmallVec::with_capacity(self.wire.len().saturating_sub(first));
        wire.extend_from_slice(&self.wire[first..]);
        Some(Name {
            wire,
            fqdn: self.fqdn,
        })
    }

    /// Returns whether this name is equal to or below `parent`.
    pub fn is_subdomain_of(&self, parent: &Name) -> bool {
        if parent.is_root() {
            return true;
        }
        if self.wire.len() < parent.wire.len() {
            return false;
        }
        let self_labels: SmallVec<&[u8], 8> = self.labels().collect();
        let parent_labels: SmallVec<&[u8], 8> = parent.labels().collect();
        if self_labels.len() < parent_labels.len() {
            return false;
        }
        self_labels[self_labels.len() - parent_labels.len()..]
            .iter()
            .zip(parent_labels.iter())
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    }

    /// Returns the presentation form, escaping bytes that are not printable
    /// ASCII or that would otherwise change the meaning of the name.
    pub fn to_utf8(&self) -> String {
        if self.wire.is_empty() {
            return ".".to_owned();
        }
        let mut output = String::with_capacity(self.wire.len() + 8);
        for (index, label) in self.labels().enumerate() {
            if index != 0 {
                output.push('.');
            }
            for &byte in label {
                match byte {
                    b'.' | b'\\' => {
                        output.push('\\');
                        output.push(char::from(byte));
                    }
                    0x21..=0x7e => output.push(char::from(byte)),
                    _ => {
                        output.push('\\');
                        output.push(char::from(b'0' + byte / 100));
                        output.push(char::from(b'0' + (byte / 10) % 10));
                        output.push(char::from(b'0' + byte % 10));
                    }
                }
            }
        }
        if self.fqdn {
            output.push('.');
        }
        output
    }

    /// Returns the heap bytes retained by names that spilled out of their
    /// inline storage.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.wire.capacity().saturating_sub(SmallVec::<u8, 24>::inline_size())
    }

    /// Writes this name in uncompressed wire format, including the root label.
    pub(crate) fn write_wire(&self, output: &mut Vec<u8>) -> Result<(), EncodeError> {
        if self.wire.len() + 1 > MAX_NAME_SIZE {
            return Err(EncodeError::NameTooLong);
        }
        output.extend_from_slice(&self.wire);
        output.push(0);
        Ok(())
    }
}

struct Labels<'a> {
    wire: &'a [u8],
    offset: usize,
}

impl<'a> Iterator for Labels<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset >= self.wire.len() {
            return None;
        }
        let len = self.wire[self.offset] as usize;
        let start = self.offset + 1;
        self.offset = start + len;
        Some(&self.wire[start..start + len])
    }
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        self.fqdn == other.fqdn
            && self.wire.len() == other.wire.len()
            && self
                .labels()
                .zip(other.labels())
                .all(|(left, right)| left.eq_ignore_ascii_case(right))
    }
}

impl Eq for Name {}

impl Hash for Name {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.fqdn.hash(state);
        for label in self.labels() {
            label.len().hash(state);
            for byte in label {
                byte.to_ascii_lowercase().hash(state);
            }
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_utf8())
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_utf8())
    }
}

impl core::str::FromStr for Name {
    type Err = NameError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Name::from_utf8(value)
    }
}

impl From<Name> for Cow<'_, Name> {
    fn from(name: Name) -> Self {
        Cow::Owned(name)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
    };

    use super::*;

    fn hash(name: &Name) -> u64 {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn parses_and_formats_names() {
        let name = Name::from_ascii("example.com.").unwrap();
        assert!(name.is_fqdn());
        assert_eq!(name.num_labels(), 2);
        assert_eq!(name.to_utf8(), "example.com.");
        assert_eq!(Name::from_ascii(".").unwrap(), Name::root());
    }

    #[test]
    fn handles_escapes_and_case_insensitive_equality() {
        let escaped = Name::from_ascii("a\\.b.example.").unwrap();
        assert_eq!(escaped.labels().next().unwrap(), b"a.b");
        assert_eq!(escaped.to_utf8(), "a\\.b.example.");
        assert_eq!(
            Name::from_ascii("EXAMPLE.test").unwrap(),
            Name::from_ascii("example.TEST").unwrap()
        );
    }

    #[test]
    fn hash_respects_label_boundaries() {
        let one = Name::from_ascii("a.bc").unwrap();
        let two = Name::from_ascii("ab.c").unwrap();
        assert_ne!(one, two);
        assert_ne!(hash(&one), hash(&two));
    }

    #[test]
    fn rejects_invalid_names() {
        assert!(Name::from_ascii("").is_err());
        assert!(Name::from_ascii("a..b").is_err());
        assert!(Name::from_ascii("a b").is_err());
        assert!(Name::from_ascii(&"a".repeat(64)).is_err());
        assert!(
            Name::from_ascii(&format!(
                "{}.{}.{}.{}.",
                "a".repeat(63),
                "b".repeat(63),
                "c".repeat(63),
                "d".repeat(63)
            ))
            .is_err()
        );
        assert!(Name::from_ascii(r"\999").is_err());
    }

    #[test]
    fn parent_and_subdomain() {
        let name = Name::from_ascii("a.b.example.").unwrap();
        assert!(name.is_subdomain_of(&Name::from_ascii("example.").unwrap()));
        assert!(!name.is_subdomain_of(&Name::from_ascii("other.").unwrap()));
        assert_eq!(name.parent().unwrap(), Name::from_ascii("b.example.").unwrap());
    }

    #[test]
    fn appends_search_domains() {
        let name = Name::from_ascii("www").unwrap();
        let domain = Name::from_ascii("example.test.").unwrap();
        assert_eq!(name.append_domain(&domain).unwrap().to_utf8(), "www.example.test.");
    }

    #[test]
    fn idna_input_is_converted() {
        let name = Name::from_utf8("bücher.example").unwrap();
        assert_eq!(name.to_utf8(), "xn--bcher-kva.example");
    }
}
