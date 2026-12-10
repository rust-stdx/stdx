//! Eviction policy data structures.
//!
//! The cache uses a hot/cold CLOCK policy with a bounded ghost list:
//!
//! * Resident entries live in one of two FIFO rings, `hot` and `cold`.
//! * A hit only increments a per-entry reference counter (0..=2). It does not
//!   move the entry, so cache hits only need a read lock.
//! * New entries fill the hot ring first and then enter the cold ring.
//! * When the cold hand reaches a referenced entry it is promoted to hot. When
//!   it reaches an unreferenced entry, that entry is evicted and its hash is
//!   recorded in the ghost list.
//! * The hot hand gives referenced entries a second chance and evicts
//!   unreferenced ones.
//! * A later insertion whose hash is in the ghost list is admitted directly to
//!   the hot ring.
//!
//! This is the same family of policy as `quick_cache`'s modified CLOCK-Pro,
//! with unit weights and a fixed hot fraction. The ghost list stores only
//! 64-bit hashes: a collision can cause an unnecessary hot admission, but it
//! can never return a wrong value because resident lookups always compare the
//! full key.

use std::{
    collections::{HashMap, VecDeque},
    hash::{BuildHasherDefault, Hasher},
};

/// Sentinel index used by the intrusive rings and free list.
pub(crate) const NIL: u32 = u32::MAX;

/// A FIFO ring header.
///
/// `head` is the oldest entry and the next eviction candidate. `tail` is the
/// newest entry. Entries themselves are stored in the shard arena; the ring
/// only stores indices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ring {
    pub(crate) head: u32,
    pub(crate) tail: u32,
    pub(crate) len: usize,
}

impl Ring {
    /// An empty ring.
    pub(crate) const EMPTY: Self = Ring {
        head: NIL,
        tail: NIL,
        len: 0,
    };

    /// Resets the ring to empty without touching the arena.
    pub(crate) fn clear(&mut self) {
        *self = Self::EMPTY;
    }
}

/// A hasher for keys that are already 64-bit hashes.
///
/// The ghost list indexes hashes, so re-hashing them would add cost without
/// adding entropy. Only `write_u64` is used by the standard-library collections
/// for `u64` keys; the byte-oriented methods are a deterministic fallback.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        // FNV-1a fallback. This is only reachable if the hasher is used with a
        // type that does not call `write_u64`; the ghost list only uses `u64`.
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

/// The ghost list: a bounded FIFO of hashes plus a multiplicity map.
///
/// A hash can occur more than once when the same key is evicted repeatedly.
/// The multiplicity map lets aging remove one occurrence at a time. Stale
/// entries left behind by a ghost hit only cause a missed ghost hint, never a
/// correctness issue. Storage is allocated lazily.
pub(crate) struct Ghost {
    capacity: usize,
    order: VecDeque<u64>,
    counts: HashMap<u64, u32, BuildHasherDefault<IdentityHasher>>,
}

impl Ghost {
    /// Creates an empty ghost list that can hold at most `capacity` hashes.
    ///
    /// The storage grows lazily: a cache that never evicts does not pay for
    /// ghost metadata.
    pub(crate) fn new(capacity: usize) -> Self {
        Ghost {
            capacity,
            order: VecDeque::new(),
            counts: HashMap::with_hasher(BuildHasherDefault::new()),
        }
    }

    /// Returns the maximum number of remembered hashes.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns `true` if the hash is remembered, consuming one occurrence.
    ///
    /// Consuming on a hit matches the admission behavior of the reference
    /// implementation: once a ghost entry is admitted it is no longer a ghost.
    pub(crate) fn take(&mut self, hash: u64) -> bool {
        let Some(count) = self.counts.get_mut(&hash) else {
            return false;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.counts.remove(&hash);
        }
        true
    }

    /// Records an evicted hash, aging out the oldest entry when full.
    pub(crate) fn insert(&mut self, hash: u64) {
        if self.capacity == 0 {
            return;
        }
        if self.order.len() == self.capacity
            && let Some(old) = self.order.pop_front()
            && let Some(count) = self.counts.get_mut(&old)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.counts.remove(&old);
            }
        }
        self.order.push_back(hash);
        let count = self.counts.entry(hash).or_insert(0);
        *count = count.saturating_add(1);
    }

    /// Removes every remembered hash and releases the ghost storage.
    pub(crate) fn reset(&mut self) {
        self.order = VecDeque::new();
        self.counts = HashMap::with_hasher(BuildHasherDefault::new());
    }

    /// Removes every remembered hash.
    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.order.clear();
        self.counts.clear();
    }

    /// Returns the number of remembered occurrences.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    /// Returns the hashes that still have a positive count, sorted. Test only.
    #[cfg(test)]
    pub(crate) fn hashes(&self) -> Vec<u64> {
        let mut hashes: Vec<u64> = self.counts.keys().copied().collect();
        hashes.sort_unstable();
        hashes
    }

    /// Validates the ghost list's internal invariants.
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.order.len() > self.capacity {
            return Err(format!(
                "ghost order length {} exceeds capacity {}",
                self.order.len(),
                self.capacity
            ));
        }
        let mut expected: HashMap<u64, u32> = HashMap::new();
        for hash in &self.order {
            *expected.entry(*hash).or_insert(0) += 1;
        }
        for (hash, count) in &self.counts {
            let expected_count = expected.get(hash).copied().unwrap_or(0);
            if *count > expected_count {
                return Err(format!("ghost count for {hash:#x} is {count}, order contains {expected_count}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ghost_is_bounded_and_ages_out_oldest() {
        let mut ghost = Ghost::new(2);
        ghost.insert(1);
        ghost.insert(2);
        assert_eq!(ghost.len(), 2);
        assert!(ghost.take(1));
        assert!(!ghost.take(1));
        ghost.insert(3);
        // 1 was consumed, 2 and 3 remain.
        assert!(!ghost.take(1));
        assert!(ghost.take(2));
        assert!(ghost.take(3));
        assert_eq!(ghost.len(), 2);
    }

    #[test]
    fn ghost_handles_duplicate_hashes() {
        let mut ghost = Ghost::new(4);
        ghost.insert(7);
        ghost.insert(7);
        assert!(ghost.take(7));
        assert!(ghost.take(7));
        assert!(!ghost.take(7));
        ghost.validate().unwrap();
    }

    #[test]
    fn ghost_zero_capacity_stores_nothing() {
        let mut ghost = Ghost::new(0);
        ghost.insert(9);
        assert!(!ghost.take(9));
        assert_eq!(ghost.capacity(), 0);
        assert_eq!(ghost.len(), 0);
        ghost.validate().unwrap();
    }

    #[test]
    fn ghost_clear_removes_entries() {
        let mut ghost = Ghost::new(2);
        ghost.insert(1);
        ghost.insert(2);
        ghost.clear();
        assert!(!ghost.take(1));
        assert!(!ghost.take(2));
        assert_eq!(ghost.len(), 0);
    }

    #[test]
    fn ring_defaults_and_clear() {
        let mut ring = Ring::EMPTY;
        assert_eq!(ring.len, 0);
        ring.head = 1;
        ring.tail = 2;
        ring.len = 3;
        ring.clear();
        assert_eq!(ring, Ring::EMPTY);
    }

    #[test]
    fn identity_hasher_finishes_with_the_input() {
        let mut hasher = IdentityHasher::default();
        hasher.write_u64(0x1234_5678_9abc_def0);
        assert_eq!(hasher.finish(), 0x1234_5678_9abc_def0);
    }
}
