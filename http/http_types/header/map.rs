//! An ordered multimap of HTTP header fields.

use std::{
    collections::HashMap,
    fmt,
    hash::{BuildHasherDefault, Hasher},
    slice,
};

use small_collections::SmallVec;

use super::{
    name::{AsHeaderName, HeaderName, IntoHeaderName},
    value::HeaderValue,
};

/// Upper bound on the number of fields retained by an infallible operation.
pub const MAX_HEADER_FIELDS: usize = 32_768;

type NameIndex = HashMap<u64, SmallVec<usize, 1>, BuildHasherDefault<IdentityHasher>>;

/// A collection of HTTP header fields.
///
/// Entries preserve insertion order. A name may appear more than once, and
/// iteration yields one pair per value. The index is keyed by a fast
/// non-cryptographic hash; a peer can only cause collisions within the bounded
/// header section, so collision attacks are bounded.
///
/// Use [`get`](Self::get) for the first value with a name and
/// [`get_all`](Self::get_all) for every value; there is no indexing syntax
/// because a name can map to multiple values.
#[derive(Clone, PartialEq, Eq)]
pub struct HeaderMap {
    entries: SmallVec<(HeaderName, HeaderValue), 2>,
    index: NameIndex,
}

/// Returned when an infallible insert/append would exceed
/// [`MAX_HEADER_FIELDS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxSizeReached {
    _priv: (),
}

impl Default for HeaderMap {
    fn default() -> Self {
        HeaderMap {
            entries: SmallVec::new(),
            index: NameIndex::default(),
        }
    }
}

impl HeaderMap {
    /// Creates an empty map.
    pub fn new() -> Self {
        HeaderMap::default()
    }

    /// Creates an empty map with space for at least `capacity` fields.
    pub fn with_capacity(capacity: usize) -> Self {
        HeaderMap {
            entries: SmallVec::with_capacity(capacity),
            index: NameIndex::with_capacity_and_hasher(capacity, BuildHasherDefault::default()),
        }
    }

    /// Returns the number of stored values.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no values are stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Removes every stored value.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.index.clear();
    }

    /// Reserves capacity for at least `additional` more fields.
    pub fn reserve(&mut self, additional: usize) {
        self.entries.reserve(additional);
        self.index.reserve(additional);
    }

    /// Returns the first value for `name`.
    pub fn get<K: AsHeaderName>(&self, name: K) -> Option<&HeaderValue> {
        let index = self.find_str(name.as_header_name())?;
        Some(&self.entries[index].1)
    }

    /// Returns the first mutable value for `name`.
    pub fn get_mut<K: AsHeaderName>(&mut self, name: K) -> Option<&mut HeaderValue> {
        let index = self.find_str(name.as_header_name())?;
        Some(&mut self.entries[index].1)
    }

    /// Returns every value for `name`.
    pub fn get_all<K: AsHeaderName>(&self, name: K) -> GetAll<'_> {
        let name = name.as_header_name();
        if name.is_empty() || name.len() > 1024 || !name.bytes().all(|byte| byte.is_ascii()) {
            return GetAll {
                entries: &[],
                name: SmallVec::new(),
            };
        }
        let mut stored: SmallVec<u8, 32> = SmallVec::new();
        stored.extend(name.bytes().map(|byte| byte.to_ascii_lowercase()));
        GetAll {
            entries: &self.entries,
            name: stored,
        }
    }

    /// Returns `true` when at least one value is stored for `name`.
    pub fn contains_key<K: AsHeaderName>(&self, name: K) -> bool {
        self.find_str(name.as_header_name()).is_some()
    }

    /// Inserts a value, replacing every existing value with the same name.
    ///
    /// Panics when the map already contains [`MAX_HEADER_FIELDS`] values.
    pub fn insert<K: IntoHeaderName>(&mut self, name: K, value: HeaderValue) -> Option<HeaderValue> {
        self.try_insert(name, value).expect("too many header fields")
    }

    /// Inserts a value, replacing every existing value with the same name.
    ///
    /// Returns [`MaxSizeReached`] instead of modifying the map when inserting
    /// would exceed [`MAX_HEADER_FIELDS`].
    pub fn try_insert<K: IntoHeaderName>(
        &mut self,
        name: K,
        value: HeaderValue,
    ) -> Result<Option<HeaderValue>, MaxSizeReached> {
        let name = name.into_header_name();
        let previous = self.remove_values(name.as_str());
        if self.entries.len() >= MAX_HEADER_FIELDS {
            return Err(MaxSizeReached {
                _priv: (),
            });
        }
        self.push_new(name, value);
        Ok(previous)
    }

    /// Appends a value for `name`.
    ///
    /// Panics when the map already contains [`MAX_HEADER_FIELDS`] values.
    pub fn append<K: IntoHeaderName>(&mut self, name: K, value: HeaderValue) -> bool {
        self.try_append(name, value).expect("too many header fields")
    }

    /// Appends a value for `name`, returning whether the name was absent.
    ///
    /// Returns [`MaxSizeReached`] instead of modifying the map when the map is
    /// full.
    pub fn try_append<K: IntoHeaderName>(&mut self, name: K, value: HeaderValue) -> Result<bool, MaxSizeReached> {
        if self.entries.len() >= MAX_HEADER_FIELDS {
            return Err(MaxSizeReached {
                _priv: (),
            });
        }
        let name = name.into_header_name();
        let hash = name_hash(name.as_str());
        match self.index.entry(hash) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().iter().any(|&index| self.entries[index].0 == name) {
                    self.entries.push((name, value));
                    Ok(false)
                } else {
                    entry.get_mut().push(self.entries.len());
                    self.entries.push((name, value));
                    Ok(true)
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let mut indices = SmallVec::new();
                indices.push(self.entries.len());
                entry.insert(indices);
                self.entries.push((name, value));
                Ok(true)
            }
        }
    }

    /// Removes every value for `name`, returning the first one.
    pub fn remove<K: AsHeaderName>(&mut self, name: K) -> Option<HeaderValue> {
        self.remove_values(name.as_header_name())
    }

    fn find(&self, name: &HeaderName) -> Option<usize> {
        let hash = name_hash(name.as_str());
        self.index
            .get(&hash)?
            .iter()
            .find(|&&index| self.entries[index].0 == *name)
            .copied()
    }

    fn find_str(&self, name: &str) -> Option<usize> {
        let hash = name_hash_lower(name);
        self.index
            .get(&hash)?
            .iter()
            .find(|&&index| self.entries[index].0.as_str().eq_ignore_ascii_case(name))
            .copied()
    }

    fn push_new(&mut self, name: HeaderName, value: HeaderValue) {
        let hash = name_hash(name.as_str());
        self.push_new_at_hash(hash, name, value);
    }

    fn push_new_at_hash(&mut self, hash: u64, name: HeaderName, value: HeaderValue) {
        self.index.entry(hash).or_default().push(self.entries.len());
        self.entries.push((name, value));
    }

    fn remove_values(&mut self, name: &str) -> Option<HeaderValue> {
        self.find_str(name)?;
        let mut first = None;
        let mut index = 0;
        while index < self.entries.len() {
            if self.entries[index].0.as_str().eq_ignore_ascii_case(name) {
                let (_, value) = self.entries.remove(index);
                if first.is_none() {
                    first = Some(value);
                }
            } else {
                index += 1;
            }
        }
        self.reindex();
        first
    }

    fn reindex(&mut self) {
        self.index.clear();
        for (index, (name, _)) in self.entries.iter().enumerate() {
            let hash = name_hash(name.as_str());
            self.index.entry(hash).or_default().push(index);
        }
    }

    /// Iterates over every field in insertion order.
    pub fn iter(&self) -> Iter<'_> {
        Iter {
            entries: self.entries.iter(),
        }
    }

    /// Iterates over every name, yielding each distinct name once.
    pub fn keys(&self) -> Keys<'_> {
        Keys {
            map: self,
            index: 0,
        }
    }

    /// Iterates over every value.
    pub fn values(&self) -> Values<'_> {
        Values {
            entries: self.entries.iter(),
        }
    }
}

impl fmt::Debug for HeaderMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl fmt::Display for MaxSizeReached {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("too many HTTP header fields")
    }
}

impl std::error::Error for MaxSizeReached {}

/// Iterator over all header fields.
pub struct Iter<'a> {
    entries: slice::Iter<'a, (HeaderName, HeaderValue)>,
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a HeaderName, &'a HeaderValue);

    fn next(&mut self) -> Option<Self::Item> {
        self.entries.next().map(|(name, value)| (name, value))
    }
}

impl<'a> IntoIterator for &'a HeaderMap {
    type Item = (&'a HeaderName, &'a HeaderValue);
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over the distinct header names.
pub struct Keys<'a> {
    map: &'a HeaderMap,
    index: usize,
}

impl<'a> Iterator for Keys<'a> {
    type Item = &'a HeaderName;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some((name, _)) = self.map.entries.get(self.index) {
            let current = self.index;
            self.index += 1;
            if self.map.find(name) == Some(current) {
                return Some(name);
            }
        }
        None
    }
}

/// Iterator over all header values.
pub struct Values<'a> {
    entries: slice::Iter<'a, (HeaderName, HeaderValue)>,
}

impl<'a> Iterator for Values<'a> {
    type Item = &'a HeaderValue;

    fn next(&mut self) -> Option<Self::Item> {
        self.entries.next().map(|(_, value)| value)
    }
}

/// All values associated with one header name.
pub struct GetAll<'a> {
    entries: &'a [(HeaderName, HeaderValue)],
    name: SmallVec<u8, 32>,
}

impl<'a> GetAll<'a> {
    /// Iterates over the matching values.
    pub fn iter(&self) -> GetAllIter<'a> {
        GetAllIter {
            entries: self.entries,
            name: self.name.clone(),
            index: 0,
        }
    }

    /// Returns the number of matching values.
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// Returns `true` when no matching values exist.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<'a> IntoIterator for GetAll<'a> {
    type Item = &'a HeaderValue;
    type IntoIter = GetAllIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        GetAllIter {
            entries: self.entries,
            name: self.name,
            index: 0,
        }
    }
}

/// Iterator over the values for one header name.
pub struct GetAllIter<'a> {
    entries: &'a [(HeaderName, HeaderValue)],
    name: SmallVec<u8, 32>,
    index: usize,
}

impl<'a> Iterator for GetAllIter<'a> {
    type Item = &'a HeaderValue;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some((name, value)) = self.entries.get(self.index) {
            self.index += 1;
            if name.as_str().as_bytes().eq_ignore_ascii_case(&self.name) {
                return Some(value);
            }
        }
        None
    }
}

#[derive(Default)]
struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = FnvHasher::new();
        hash.write(bytes);
        self.0 = hash.finish();
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

struct FnvHasher(u64);

impl FnvHasher {
    #[inline]
    const fn new() -> Self {
        FnvHasher(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

#[inline]
fn name_hash(name: &str) -> u64 {
    let mut hash = FnvHasher::new();
    hash.write(name.as_bytes());
    hash.finish()
}

#[inline]
fn name_hash_lower(name: &str) -> u64 {
    let mut hash = FnvHasher::new();
    for &byte in name.as_bytes() {
        hash.0 ^= u64::from(byte.to_ascii_lowercase());
        hash.0 = hash.0.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_types::header::{CONTENT_LENGTH, HOST, SET_COOKIE};

    fn value(value: &str) -> HeaderValue {
        HeaderValue::from_str(value).unwrap()
    }

    #[test]
    fn insert_replaces_all_values() {
        let mut map = HeaderMap::new();
        assert_eq!(map.insert(HOST, value("a")), None);
        map.append(HOST, value("b"));
        assert_eq!(map.get_all(HOST).len(), 2);
        assert_eq!(map.insert(HOST, value("c")), Some(value("a")));
        assert_eq!(map.get_all(HOST).len(), 1);
        assert_eq!(map.get(HOST), Some(&value("c")));
    }

    #[test]
    fn append_preserves_values_and_order() {
        let mut map = HeaderMap::new();
        map.append(SET_COOKIE, value("a=1"));
        map.append(SET_COOKIE, value("b=2"));
        let values: Vec<_> = map.get_all(SET_COOKIE).iter().map(|v| v.as_bytes()).collect();
        assert_eq!(values, vec![b"a=1".as_slice(), b"b=2".as_slice()]);
    }

    #[test]
    fn get_is_case_insensitive() {
        let mut map = HeaderMap::new();
        map.insert(CONTENT_LENGTH, value("5"));
        assert_eq!(map.get("Content-Length"), Some(&value("5")));
        assert!(map.contains_key("CONTENT-LENGTH"));
    }

    #[test]
    fn remove_returns_first_value_and_removes_all() {
        let mut map = HeaderMap::new();
        map.append(SET_COOKIE, value("a"));
        map.append(SET_COOKIE, value("b"));
        assert_eq!(map.remove(SET_COOKIE), Some(value("a")));
        assert!(!map.contains_key(SET_COOKIE));
    }

    #[test]
    fn keys_are_unique_and_iteration_is_ordered() {
        let mut map = HeaderMap::new();
        map.append(HOST, value("a"));
        map.append(SET_COOKIE, value("b"));
        map.append(HOST, value("c"));
        assert_eq!(
            map.keys().map(HeaderName::as_str).collect::<Vec<_>>(),
            vec!["host", "set-cookie"]
        );
        assert_eq!(map.iter().count(), 3);
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn invalid_lookups_return_none_instead_of_panicking() {
        let mut map = HeaderMap::new();
        map.insert(HOST, value("a"));
        assert!(map.get("bad name").is_none());
        assert!(map.get_mut("bad name").is_none());
        assert!(!map.contains_key("bad name"));
        assert!(map.get_all("bad name").is_empty());
        assert!(map.remove("bad name").is_none());
    }

    #[test]
    fn get_all_finds_interleaved_duplicates() {
        let mut map = HeaderMap::new();
        map.append(HOST, value("a"));
        map.append(SET_COOKIE, value("b"));
        map.append(HOST, value("c"));
        let values: Vec<_> = map.get_all(HOST).iter().map(|v| v.as_bytes()).collect();
        assert_eq!(values, vec![b"a".as_slice(), b"c".as_slice()]);
        assert_eq!(map.get(HOST), Some(&value("a")));
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn remove_reindexes_remaining_names() {
        let mut map = HeaderMap::new();
        map.append(HOST, value("a"));
        map.append(CONTENT_LENGTH, value("1"));
        map.append(SET_COOKIE, value("b"));
        map.remove(HOST);
        assert_eq!(map.get(SET_COOKIE), Some(&value("b")));
        assert_eq!(map.get(CONTENT_LENGTH), Some(&value("1")));
        assert!(map.get(HOST).is_none());
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn append_keeps_the_first_index() {
        let mut map = HeaderMap::new();
        map.append(HOST, value("a"));
        let before = map.len();
        assert!(!map.append(HOST, value("b")));
        assert_eq!(map.len(), before + 1);
        assert_eq!(map.get(HOST), Some(&value("a")));
        assert_eq!(map.get_all(HOST).len(), 2);
    }

    #[test]
    fn try_append_rejects_over_the_limit() {
        let mut map = HeaderMap::new();
        for index in 0..MAX_HEADER_FIELDS {
            map.try_append(HeaderName::from_bytes(format!("x-{index}").as_bytes()).unwrap(), value("v"))
                .unwrap();
        }
        assert!(
            map.try_append(HeaderName::from_bytes(b"x-overflow").unwrap(), value("v"))
                .is_err()
        );
    }
}
