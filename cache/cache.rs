//! A fast, concurrent, bounded in-memory cache.
//!
//! `cache` provides a small thread-safe cache with:
//!
//! * a bounded number of entries,
//! * per-entry time-to-live,
//! * a scan-resistant hot/cold CLOCK eviction policy with ghost admission,
//! * no background threads, no callbacks, and no `unsafe` code in this crate,
//! * support for `wasm32-wasip1` and other targets with `std`.
//!
//! The crate requires the Rust standard library; it does not support `no_std`.
//!
//! # Example
//!
//! ```
//! use std::time::Duration;
//! use cache::Cache;
//!
//! let cache: Cache<u64, String> = Cache::new(10_000);
//!
//! cache.insert(1, "one".to_owned());
//! assert_eq!(cache.get(&1), Some("one".to_owned()));
//! assert!(cache.contains(&1));
//!
//! cache.insert_with_ttl(2, "two".to_owned(), Duration::from_secs(30));
//! assert_eq!(cache.get(&2), Some("two".to_owned()));
//! assert_eq!(cache.try_get(&2).unwrap(), Some("two".to_owned()));
//!
//! cache.remove(&1);
//! assert_eq!(cache.get(&1), None);
//! ```
//!
//! # Value clones
//!
//! [`Cache::get`] returns an owned clone of the stored value, like many Rust
//! caches. Values are cloned while the shard's read lock is held, so expensive
//! `Clone` implementations block writers to that shard. Store `Arc<T>` for
//! large or expensive-to-clone values.
//!
//! [`Cache::contains`] never clones, and [`Cache::try_get`] gives up instead of
//! waiting when a shard lock is unavailable.
//!
//! # Eviction policy
//!
//! Entries live in a small hot ring and a cold probation ring. A hit only
//! increments a two-bit reference counter; it never moves the entry. New
//! entries fill the hot ring first, then the cold ring. When the cache is full,
//! the cold hand promotes referenced entries to hot and evicts unreferenced
//! ones; their hashes are remembered in a bounded ghost list. A later insertion
//! whose hash is in the ghost list is admitted directly to hot. The hot ring
//! gives referenced entries a second chance before eviction.
//!
//! A ghost admission that makes the hot ring too large demotes an unreferenced
//! hot entry to the cold ring; it does not evict a live entry while the cache
//! still has free capacity.
//!
//! The ghost list stores only 64-bit hashes. A hash collision can cause an
//! unnecessary hot admission, but it can never return a wrong value: resident
//! lookups always compare the full key. Ghost storage is allocated lazily, so a
//! cache that never evicts does not pay for it.
//!
//! Eviction is amortized O(1). The hands skip referenced entries while
//! decrementing their counters, so an individual insert can occasionally scan
//! many entries; this is a latency trade-off, not unbounded work.
//!
//! # Concurrency and consistency
//!
//! The cache is split into shards, each guarded by an `RwLock`. Reads take a
//! read lock and only use relaxed atomics for the reference counter. Inserts,
//! removals, clears, and evictions take the shard's write lock.
//!
//! * Operations on one key are linearizable within their shard.
//! * [`Cache::clear`] is per-shard, not globally atomic with concurrent
//!   inserts.
//! * [`Cache::len`] is a shard-by-shard snapshot and may be stale under
//!   concurrency. It is always less than or equal to [`Cache::capacity`].
//! * Per-shard capacity is a fraction of the total, so hash skew can make the
//!   effective usable capacity lower than the requested total.
//! * A single hot key maps to one shard; reads of that key are limited by that
//!   shard's read lock. More shards do not help a single key.
//!
//! Most operations are short and synchronous. [`Cache::clear`] and
//! [`Cache::clear_expired`] are O(n); on a large cache, run them on a blocking
//! task rather than a latency-sensitive async executor. Otherwise operations
//! do not perform I/O or `await`.
//!
//! Keys and values removed from the cache are dropped after the shard lock is
//! released. This makes destructors that call back into the cache safe. A value
//! that holds a strong `Cache` handle creates a reference cycle and leaks the
//! storage; use `Weak` for callbacks.
//!
//! # Expiration
//!
//! Expiration is lazy. An expired entry is never returned by [`Cache::get`],
//! [`Cache::contains`], or [`Cache::try_get`]. `get` reclaims an expired entry
//! with a short write-lock upgrade; `contains` and `try_get` leave reclamation
//! to `get`, [`Cache::remove`], [`Cache::clear_expired`], or eviction.
//! [`Cache::len`] includes expired entries that have not been reclaimed yet.
//!
//! [`Cache::remove`] treats an expired resident entry as absent: it removes the
//! entry, drops its key and value, and returns `None`.
//!
//! If entries have TTLs and a workload may stop reading them while the cache is
//! below capacity, call [`Cache::clear_expired`] periodically. It is an O(n)
//! maintenance scan and releases expired values promptly.
//!
//! Time is measured with [`std::time::Instant`], which is monotonic. TTLs
//! therefore do not follow wall-clock changes (including suspend/resume on
//! platforms whose monotonic clock stops during suspend). A TTL starts when the
//! entry is inserted, after the shard lock is acquired; reads do not extend it.
//!
//! Zero TTL removes any existing entry and stores nothing. Extremely large
//! TTLs are clamped to a representable far-future deadline instead of
//! panicking.
//!
//! # Panics and user traits
//!
//! This crate forbids `unsafe` code, so a panic in a user `Hash`, `Eq`,
//! `Clone`, or `Drop` implementation cannot cause memory unsafety. The hash
//! table rehashes from the hashes stored in the cache's slots, so a user `Hash`
//! is never called while a shard lock is held. A panic in `Hash` before locking
//! or in `Eq`/`Clone` under a lock leaves the cache structurally consistent;
//! locks are poison-recovered.
//!
//! Do not call any cache method from a `Hash`, `Eq`, or `Clone`
//! implementation. `Clone` runs under a read lock, `Eq` runs under a read or
//! write lock, and methods such as `len` and `clear` lock every shard; calling
//! back into the cache can therefore deadlock. `Drop` implementations run
//! without the shard lock and may call the cache.
//!
//! # Hashing and untrusted keys
//!
//! The default hasher is [`std::collections::hash_map::RandomState`], which is
//! keyed and mitigates hash-flooding (HashDoS) attacks. Replacing it with a
//! fast, non-keyed hasher removes that protection; only do so for trusted
//! keys. On `wasm32-unknown-unknown`, the standard library may not have access
//! to strong entropy for `RandomState`; use a keyed custom hasher for
//! untrusted input on that target.
//!
//! Keys are opaque to the cache: it does not parse, normalize, or namespace
//! them. If keys are derived from untrusted input, include every dimension that
//! affects the value (for example tenant, host, scheme, method, and auth
//! context). A key that omits one of those dimensions can cause cache poisoning
//! or cross-tenant data leakage.
//!
//! # Memory
//!
//! Capacity bounds the number of entries, not the number of bytes. A single
//! large key or value can consume unbounded memory; bound key and value sizes
//! at the call site, or store boxed/`Arc` values, when input is untrusted.
//!
//! [`Cache::remove`] and [`Cache::clear_expired`] do not shrink the slot arena
//! or hash table. [`Cache::clear`] releases the table, slots, and ghost storage
//! but retains the shard array. The cache does not preallocate capacity slots;
//! ghost metadata is allocated lazily.
//!
//! # Thread safety
//!
//! `Cache<K, V, S>` is `Send` and `Sync` only when `K`, `V`, and `S` are.
//! There are no manual `unsafe` implementations.
//!
//! ```compile_fail
//! use cache::Cache;
//! use std::rc::Rc;
//!
//! fn assert_send<T: Send>() {}
//! assert_send::<Cache<Rc<()>, ()>>();
//! ```
//!
//! ```compile_fail
//! use cache::Cache;
//! use std::cell::Cell;
//!
//! fn assert_sync<T: Sync>() {}
//! assert_sync::<Cache<(), Cell<()>>>();
//! ```
//!
//! # Secrets
//!
//! The cache does not zeroize keys or values when they are removed. Do not
//! cache secrets unless the value type is itself a zeroizing wrapper and the
//! surrounding allocator policy is acceptable. Cache keys and values may also
//! remain reachable in memory until the allocator reuses their storage.
//!
//! # Non-goals
//!
//! This crate deliberately does not provide loading (`get_with`), eviction
//! listeners, weighted capacity, asynchronous variants, or iteration. Compose
//! it with the `singleflight` crate for cache-stampede protection.
//!
//! # Name
//!
//! This is the `stdx` cache crate. It is unrelated to the unmaintained
//! crates.io crate named `cache`.
#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod policy;
mod shard;

#[cfg(test)]
mod model_tests;

use std::{
    collections::hash_map::RandomState,
    fmt,
    hash::{BuildHasher, Hash},
    marker::PhantomData,
    sync::Arc,
    time::{Duration, Instant},
};

use shard::{Inner, Pending, Removed, read_shard, write_shard};

/// The largest TTL accepted by [`Cache::insert_with_ttl`].
///
/// Larger values are clamped to this duration (100 years). This keeps every
/// deadline representable without panicking or silently caching forever.
const MAX_TTL: Duration = Duration::from_secs(3_153_600_000);

/// The default maximum number of shards.
const DEFAULT_SHARDS: usize = 32;

/// The minimum number of entries a default-sized shard should be able to hold.
const MIN_ENTRIES_PER_SHARD: usize = 128;

/// The default fraction of each shard reserved for the hot ring.
const DEFAULT_HOT_ALLOCATION: f64 = 0.90;

/// How a private insertion installs an expiration time.
#[derive(Clone, Copy)]
#[cfg_attr(not(any(test, feature = "fuzzing")), allow(dead_code))]
enum Expiry {
    /// The entry never expires.
    Never,
    /// The entry expires after the duration, measured from insertion.
    After(Duration),
    /// The entry expires at a fixed instant. Used by tests and fuzzing.
    At(Instant),
}

impl Expiry {
    /// Returns whether resolving this expiry needs a real clock reading.
    fn needs_now(&self) -> bool {
        !matches!(self, Expiry::Never)
    }

    /// Resolves the expiry at `now`.
    fn deadline(self, now: Instant) -> Option<Instant> {
        match self {
            Expiry::Never => None,
            Expiry::After(ttl) => Some(add_ttl(now, ttl)),
            Expiry::At(at) => Some(at),
        }
    }
}

/// Adds a clamped TTL to `now` without panicking.
fn add_ttl(now: Instant, ttl: Duration) -> Instant {
    let ttl = ttl.min(MAX_TTL);
    now.checked_add(ttl).or_else(|| now.checked_add(MAX_TTL)).unwrap_or(now)
}

/// Error returned by [`Cache::try_get`] when a shard lock cannot be acquired
/// without blocking.
///
/// This means the lookup did not run; the key may or may not be present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TryGetError;

impl fmt::Display for TryGetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the cache shard is locked")
    }
}

impl std::error::Error for TryGetError {}

/// A fast, concurrent, bounded in-memory cache.
///
/// `K` is the key type, `V` the value type, and `S` the hasher. Cloning a
/// `Cache` is cheap: clones share the same storage.
///
/// See the [crate-level documentation](crate) for guarantees and semantics.
pub struct Cache<K, V, S = RandomState> {
    inner: Arc<Inner<K, V, S>>,
}

impl<K, V> Cache<K, V, RandomState> {
    /// Creates a cache that holds at most `max_capacity` entries.
    ///
    /// The default number of shards is up to 32, scaled down so each shard can
    /// hold at least 128 entries. The cache does not preallocate
    /// `max_capacity` slots or ghost storage; memory grows as entries are
    /// inserted and the cache starts evicting. A capacity of zero creates a
    /// cache that stores nothing.
    ///
    /// # Example
    ///
    /// ```
    /// use cache::Cache;
    ///
    /// let cache: Cache<u64, u64> = Cache::new(1024);
    /// cache.insert(1, 10);
    /// assert_eq!(cache.get(&1), Some(10));
    /// ```
    pub fn new(max_capacity: usize) -> Self {
        Builder::new(max_capacity).build()
    }

    /// Creates a cache with an explicit number of shards.
    ///
    /// More shards reduce lock contention but also reduce the effective
    /// capacity as hash skew concentrates entries in some shards. The value is
    /// clamped to at least one, at most the cache capacity (except that a
    /// zero-capacity cache keeps one empty shard), and at most 256.
    ///
    /// # Example
    ///
    /// ```
    /// use cache::Cache;
    ///
    /// let cache: Cache<u64, u64> = Cache::with_shards(1024, 1);
    /// cache.insert(1, 10);
    /// assert_eq!(cache.get(&1), Some(10));
    /// ```
    pub fn with_shards(max_capacity: usize, shards: usize) -> Self {
        Builder::new(max_capacity).shards(shards).build()
    }

    /// Creates a builder for advanced configuration.
    ///
    /// # Example
    ///
    /// ```
    /// use cache::Cache;
    ///
    /// let cache: Cache<u64, u64> = Cache::builder(1024)
    ///     .shards(1)
    ///     .hot_allocation(0.5)
    ///     .build();
    /// cache.insert(1, 10);
    /// assert_eq!(cache.get(&1), Some(10));
    /// ```
    pub fn builder(max_capacity: usize) -> Builder<K, V, RandomState> {
        Builder::new(max_capacity)
    }
}

impl<K, V, S> Cache<K, V, S> {
    /// Creates a cache with a custom hasher.
    ///
    /// The hasher is responsible for its own HashDoS properties. Prefer the
    /// default `RandomState` unless you have measured that it is too slow and
    /// the keys are trusted.
    ///
    /// # Example
    ///
    /// ```
    /// use std::collections::hash_map::RandomState;
    /// use cache::Cache;
    ///
    /// let cache: Cache<u64, u64> = Cache::with_hasher(1024, RandomState::new());
    /// cache.insert(1, 10);
    /// assert_eq!(cache.get(&1), Some(10));
    /// ```
    pub fn with_hasher(max_capacity: usize, hasher: S) -> Self
    where
        S: BuildHasher,
    {
        Builder::new(max_capacity).hasher(hasher).build()
    }

    /// Returns the effective maximum number of entries.
    ///
    /// This is an entry count, not a byte limit. Capacities larger than the
    /// representable slot-index space are clamped.
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// Returns the number of stored entries.
    ///
    /// Expired entries that have not been reclaimed are included. Under
    /// concurrent modification this is a snapshot across shards and may be
    /// stale.
    pub fn len(&self) -> usize {
        if self.inner.capacity == 0 {
            return 0;
        }
        self.inner.shards.iter().map(|shard| read_shard(shard).len).sum()
    }

    /// Returns `true` if no entries are stored.
    ///
    /// Expired entries that have not been reclaimed count as stored entries.
    pub fn is_empty(&self) -> bool {
        if self.inner.capacity == 0 {
            return true;
        }
        self.inner.shards.iter().all(|shard| read_shard(shard).len == 0)
    }

    /// Returns the fraction of each shard reserved for the hot ring.
    ///
    /// A non-empty shard always reserves at least one hot slot, even when the
    /// configured fraction is `0.0`.
    pub fn hot_allocation(&self) -> f64 {
        self.inner.hot_allocation
    }

    /// Removes every entry from the cache.
    ///
    /// The operation is performed shard by shard. Concurrent inserts may land
    /// in a shard before or after its turn, so `clear` is not globally atomic
    /// with respect to concurrent writers.
    ///
    /// Keys, values, the hash table, slot arena, and ghost storage are dropped
    /// after each shard lock is released. The shard array itself is retained.
    ///
    /// Do not rely on `clear` as the only step for security-sensitive
    /// invalidation while other threads may be inserting.
    pub fn clear(&self) {
        if self.inner.capacity == 0 {
            return;
        }
        for lock in self.inner.shards.iter() {
            let (table, slots) = {
                let mut shard = write_shard(lock);
                shard.take_all()
            };
            // Keys and values are dropped only after the lock is released.
            drop(table);
            drop(slots);
        }
    }
}

impl<K, V, S> Cache<K, V, S>
where
    K: Eq + Hash,
    S: BuildHasher,
{
    /// Inserts a value without an expiration time.
    ///
    /// If the key already exists, its value and expiration are replaced. The
    /// originally stored key is kept, matching `std::collections::HashMap`.
    /// The old value is dropped after the shard lock is released.
    ///
    /// This method is a no-op when the cache capacity is zero.
    pub fn insert(&self, key: K, value: V) {
        if self.inner.capacity == 0 {
            return;
        }
        self.insert_with_expiry(key, value, Expiry::Never);
    }

    /// Inserts a value that expires after `ttl`.
    ///
    /// A zero TTL removes any existing value and stores nothing. TTLs longer
    /// than 100 years are clamped. Replacing an entry replaces its expiration
    /// time as well; use [`Cache::insert`] to clear an expiration.
    ///
    /// The TTL starts when the entry is inserted, after the shard lock has
    /// been acquired. Reads do not extend it.
    ///
    /// This method is a no-op when the cache capacity is zero.
    pub fn insert_with_ttl(&self, key: K, value: V, ttl: Duration) {
        if self.inner.capacity == 0 {
            return;
        }
        if ttl.is_zero() {
            if let Some(value) = self.remove(&key) {
                drop(value);
            }
            return;
        }
        self.insert_with_expiry(key, value, Expiry::After(ttl));
    }

    /// Returns `true` if a live entry is stored for `key`.
    ///
    /// This does not clone the value and does not record an eviction hit. An
    /// expired entry is treated as absent but is not reclaimed; [`Cache::len`]
    /// may still include it until it is removed or evicted.
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if self.inner.capacity == 0 {
            return false;
        }
        let hash = self.inner.hasher.hash_one(key);
        let index = self.inner.shard_index(hash);
        let lock = &self.inner.shards[index];
        let guard = read_shard(lock);
        let Some(slot_index) = guard
            .table
            .find(hash, |(stored, _)| stored.borrow() == key)
            .map(|(_, index)| *index)
        else {
            return false;
        };
        match guard.slot(slot_index).expires_at {
            Some(deadline) => Instant::now() < deadline,
            None => true,
        }
    }

    /// Removes an entry and returns its value.
    ///
    /// Returns `None` if the key is absent or if the entry has expired. An
    /// expired entry is still removed; its key and value are dropped after the
    /// shard lock is released.
    pub fn remove<Q>(&self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if self.inner.capacity == 0 {
            return None;
        }
        let hash = self.inner.hasher.hash_one(key);
        let index = self.inner.shard_index(hash);
        let lock = &self.inner.shards[index];
        let epoch = self.inner.epoch;
        let removed = {
            let mut shard = write_shard(lock);
            let now = if shard.expiring > 0 { Instant::now() } else { epoch };
            shard.remove_key(hash, key, now)
        };
        match removed {
            None => None,
            Some(Removed {
                key,
                value,
                expired,
            }) => {
                // The stored key and, for an expired entry, the value are
                // dropped after the shard lock has been released.
                drop(key);
                if expired {
                    drop(value);
                    None
                } else {
                    Some(value)
                }
            }
        }
    }

    /// Removes every expired entry and returns how many were removed.
    ///
    /// This is an O(n) maintenance operation. It is useful for workloads with
    /// short TTLs and few reads, where lazy expiration would otherwise retain
    /// entries until eviction. When more than a handful of entries expire, it
    /// allocates a buffer so their keys and values can be dropped after the
    /// shard lock is released.
    pub fn clear_expired(&self) -> usize {
        if self.inner.capacity == 0 {
            return 0;
        }
        let mut removed = 0usize;
        for lock in self.inner.shards.iter() {
            let mut pending = Pending::new();
            {
                let mut shard = write_shard(lock);
                if shard.expiring > 0 {
                    removed += shard.remove_expired(Instant::now(), &mut pending);
                }
            }
            drop(pending);
        }
        removed
    }

    /// Returns a clone of the value stored for `key`.
    ///
    /// Expired entries are treated as absent and are reclaimed. A cache hit
    /// increments the entry's eviction reference counter without moving it.
    pub fn get<Q>(&self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        V: Clone,
    {
        if self.inner.capacity == 0 {
            return None;
        }
        let hash = self.inner.hasher.hash_one(key);
        let index = self.inner.shard_index(hash);
        let lock = &self.inner.shards[index];
        {
            let guard = read_shard(lock);
            let slot_index = guard
                .table
                .find(hash, |(stored, _)| stored.borrow() == key)
                .map(|(_, index)| *index)?;
            let slot = guard.slot(slot_index);
            if let Some(deadline) = slot.expires_at
                && Instant::now() >= deadline
            {
                // Drop the read guard before taking the write lock.
            } else {
                slot.visit();
                return slot.value.clone();
            }
        }

        // Reclaim the expired entry. Re-check under the write lock so a
        // concurrent replacement with a fresh value is left alone.
        let removed = {
            let mut shard = write_shard(lock);
            shard.remove_if_expired(hash, key, Instant::now())
        };
        // The expired value is dropped after the lock is released.
        drop(removed);
        None
    }

    /// Non-blocking variant of [`Cache::get`].
    ///
    /// Returns:
    ///
    /// * `Ok(Some(value))` for a live entry; this counts as a cache hit.
    /// * `Ok(None)` if the key is absent or expired.
    /// * `Err(TryGetError)` if the shard's read lock is not immediately
    ///   available. The lookup did not run.
    ///
    /// Expired entries are not reclaimed by this method; use [`Cache::get`] or
    /// [`Cache::clear_expired`] for reclamation.
    pub fn try_get<Q>(&self, key: &Q) -> Result<Option<V>, TryGetError>
    where
        K: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        V: Clone,
    {
        if self.inner.capacity == 0 {
            return Ok(None);
        }
        let hash = self.inner.hasher.hash_one(key);
        let index = self.inner.shard_index(hash);
        let lock = &self.inner.shards[index];
        let guard = match lock.try_read() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(_) => return Err(TryGetError),
        };
        let Some(slot_index) = guard
            .table
            .find(hash, |(stored, _)| stored.borrow() == key)
            .map(|(_, index)| *index)
        else {
            return Ok(None);
        };
        let slot = guard.slot(slot_index);
        if let Some(deadline) = slot.expires_at
            && Instant::now() >= deadline
        {
            return Ok(None);
        }
        slot.visit();
        Ok(slot.value.clone())
    }

    fn insert_with_expiry(&self, key: K, value: V, expiry: Expiry) {
        let hash = self.inner.hasher.hash_one(&key);
        let index = self.inner.shard_index(hash);
        let lock = &self.inner.shards[index];
        let mut pending = Pending::new();
        let epoch = self.inner.epoch;
        {
            let mut shard = write_shard(lock);
            if shard.capacity == 0 {
                drop(shard);
                return;
            }
            let existing = shard
                .table
                .find(hash, |(stored, _)| stored == &key)
                .map(|(_, index)| *index);
            if let Some(slot_index) = existing {
                let expires_at = match expiry {
                    Expiry::Never => None,
                    Expiry::After(ttl) => Some(add_ttl(Instant::now(), ttl)),
                    Expiry::At(at) => Some(at),
                };
                shard.replace_resident(slot_index, key, value, expires_at, &mut pending);
            } else {
                let now = if shard.expiring > 0 || expiry.needs_now() {
                    Instant::now()
                } else {
                    epoch
                };
                let expires_at = expiry.deadline(now);
                if let Err((key, value)) = shard.insert_new(hash, key, value, expires_at, &mut pending, now) {
                    // The shard could not make room. Drop the rejected entry
                    // outside the lock with the other pending values.
                    pending.push((key, value));
                }
            }
        }
        // Keys and values from replacements/evictions are dropped here, after
        // the shard lock has been released.
        drop(pending);
    }

    #[cfg(test)]
    fn insert_at(&self, key: K, value: V, expires_at: Option<Instant>) {
        self.insert_with_expiry(key, value, expires_at.map(Expiry::At).unwrap_or(Expiry::Never));
    }

    /// Inserts a value with an explicit deadline. Exposed for fuzz targets;
    /// not stable.
    #[cfg(feature = "fuzzing")]
    #[doc(hidden)]
    pub fn insert_at_for_fuzzing(&self, key: K, value: V, deadline: Option<Instant>) {
        self.insert_with_expiry(key, value, deadline.map(Expiry::At).unwrap_or(Expiry::Never));
    }

    /// Validates internal invariants. Exposed for fuzz targets; not stable.
    #[cfg(feature = "fuzzing")]
    #[doc(hidden)]
    pub fn validate(&self) -> Result<(), String> {
        self.validate_internal()
    }

    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn validate_internal(&self) -> Result<(), String> {
        for (index, lock) in self.inner.shards.iter().enumerate() {
            read_shard(lock)
                .validate()
                .map_err(|error| format!("shard {index}: {error}"))?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn debug_keys(&self) -> Vec<K>
    where
        K: Clone,
    {
        let mut keys = Vec::new();
        for lock in self.inner.shards.iter() {
            let shard = read_shard(lock);
            for (key, _) in shard.table.iter() {
                keys.push(key.clone());
            }
        }
        keys
    }

    #[cfg(test)]
    pub(crate) fn debug_shard(&self, index: usize) -> (usize, usize, usize, usize) {
        let shard = read_shard(&self.inner.shards[index]);
        (shard.len, shard.hot.len, shard.cold.len, shard.hot_target)
    }

    #[cfg(test)]
    pub(crate) fn debug_rings(&self, index: usize) -> (Vec<K>, Vec<K>)
    where
        K: Clone,
    {
        read_shard(&self.inner.shards[index]).debug_rings()
    }

    #[cfg(test)]
    pub(crate) fn debug_ghost(&self, index: usize) -> Vec<u64> {
        read_shard(&self.inner.shards[index]).debug_ghost()
    }
}

impl<K, V, S> Clone for Cache<K, V, S> {
    fn clone(&self) -> Self {
        Cache {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<K, V, S> fmt::Debug for Cache<K, V, S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Cache")
            .field("capacity", &self.inner.capacity)
            .field("hot_allocation", &self.inner.hot_allocation)
            .field("shards", &self.inner.shards.len())
            .field("len", &self.len())
            .finish()
    }
}

/// Builder for [`Cache`].
///
/// The common path is [`Cache::new`]; use the builder when you need to tune
/// the shard count, the hasher, or the hot-ring fraction.
pub struct Builder<K, V, S = RandomState> {
    max_capacity: usize,
    shards: Option<usize>,
    hot_allocation: f64,
    hasher: S,
    marker: PhantomData<fn() -> (K, V)>,
}

impl<K, V> Builder<K, V, RandomState> {
    /// Creates a builder for a cache with the default hasher.
    pub fn new(max_capacity: usize) -> Self {
        Builder {
            max_capacity,
            shards: None,
            hot_allocation: DEFAULT_HOT_ALLOCATION,
            hasher: RandomState::new(),
            marker: PhantomData,
        }
    }
}

impl<K, V, S> Builder<K, V, S> {
    /// Sets the number of shards.
    ///
    /// The value is clamped to at least one, at most the cache capacity (except
    /// that a zero-capacity cache keeps one empty shard), and at most 256.
    /// By default the cache uses up to 32 shards, scaled down so each shard can
    /// hold at least 128 entries.
    pub fn shards(mut self, shards: usize) -> Self {
        self.shards = Some(shards);
        self
    }

    /// Sets the fraction of each shard reserved for the hot ring.
    ///
    /// Finite values are clamped to `0.0..=1.0`. Non-finite values use the
    /// default of `0.90`. A non-empty shard always reserves at least one hot
    /// slot. Lower values favor recency-heavy workloads; higher values favor
    /// frequency-skewed workloads.
    pub fn hot_allocation(mut self, fraction: f64) -> Self {
        self.hot_allocation = if fraction.is_finite() {
            fraction
        } else {
            DEFAULT_HOT_ALLOCATION
        };
        self
    }

    /// Replaces the hasher.
    ///
    /// The hasher must satisfy the usual `Hash`/`Borrow` consistency rules.
    /// Custom hashers are responsible for HashDoS resistance.
    pub fn hasher<H>(self, hasher: H) -> Builder<K, V, H> {
        Builder {
            max_capacity: self.max_capacity,
            shards: self.shards,
            hot_allocation: self.hot_allocation,
            hasher,
            marker: PhantomData,
        }
    }
}

impl<K, V, S> Builder<K, V, S>
where
    S: BuildHasher,
{
    /// Builds the cache.
    pub fn build(self) -> Cache<K, V, S> {
        let shards = self.shards.unwrap_or_else(|| default_shards(self.max_capacity));
        Cache {
            inner: Arc::new(Inner::new(self.max_capacity, shards, self.hot_allocation, self.hasher)),
        }
    }
}

/// Chooses a shard count from the capacity.
///
/// The default is up to [`DEFAULT_SHARDS`] shards, scaled down so each shard
/// can hold at least [`MIN_ENTRIES_PER_SHARD`] entries. This keeps small
/// caches from being shredded into one- or two-entry shards while giving
/// large caches enough locks to scale.
fn default_shards(capacity: usize) -> usize {
    if capacity == 0 {
        return 1;
    }
    let by_capacity = (capacity / MIN_ENTRIES_PER_SHARD).max(1);
    DEFAULT_SHARDS.min(by_capacity).min(capacity).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shards_is_bounded() {
        assert_eq!(default_shards(0), 1);
        assert_eq!(default_shards(1), 1);
        assert_eq!(default_shards(64), 1);
        assert_eq!(default_shards(128), 1);
        assert_eq!(default_shards(256), 2);
        assert_eq!(default_shards(1_000), 7);
        assert_eq!(default_shards(4_096), 32);
        assert_eq!(default_shards(1 << 20), DEFAULT_SHARDS);
    }

    #[test]
    fn capacity_zero_stores_nothing() {
        let cache: Cache<u64, String> = Cache::new(0);
        cache.insert(1, "one".to_owned());
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());
        assert_eq!(cache.capacity(), 0);
    }

    #[test]
    fn basic_round_trip() {
        let cache: Cache<u64, String> = Cache::with_shards(100, 1);
        cache.insert(1, "one".to_owned());
        assert_eq!(cache.get(&1).as_deref(), Some("one"));
        assert_eq!(cache.len(), 1);
        assert!(!cache.is_empty());
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn borrowed_key_lookup() {
        let cache: Cache<String, u64> = Cache::with_shards(10, 1);
        cache.insert("hello".to_owned(), 1);
        assert_eq!(cache.get("hello"), Some(1));
        assert_eq!(cache.remove("hello"), Some(1));
        assert_eq!(cache.get("hello"), None);
    }

    #[test]
    fn replacement_keeps_length_and_updates_value() {
        let cache: Cache<u64, u64> = Cache::with_shards(4, 1);
        cache.insert(1, 10);
        cache.insert(1, 20);
        assert_eq!(cache.get(&1), Some(20));
        assert_eq!(cache.len(), 1);
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn zero_ttl_removes_existing() {
        let cache: Cache<u64, u64> = Cache::with_shards(4, 1);
        cache.insert(1, 1);
        cache.insert_with_ttl(1, 2, Duration::ZERO);
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn future_ttl_is_visible() {
        let cache: Cache<u64, u64> = Cache::with_shards(4, 1);
        cache.insert_with_ttl(1, 1, Duration::from_secs(3600));
        assert_eq!(cache.get(&1), Some(1));
    }

    #[test]
    fn past_deadline_is_not_visible() {
        let cache: Cache<u64, u64> = Cache::with_shards(4, 1);
        cache.insert_at(1, 1, Some(Instant::now() - Duration::from_secs(1)));
        assert_eq!(cache.get(&1), None);
        // `get` reclaimed the expired entry.
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.clear_expired(), 0);
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn replacing_an_expired_entry_makes_it_live_again() {
        let cache: Cache<u64, u64> = Cache::with_shards(4, 1);
        cache.insert_at(1, 1, Some(Instant::now() - Duration::from_secs(1)));
        cache.insert(1, 2);
        assert_eq!(cache.get(&1), Some(2));
        assert_eq!(cache.len(), 1);
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn extreme_ttl_does_not_panic() {
        let cache: Cache<u64, u64> = Cache::with_shards(4, 1);
        cache.insert_with_ttl(1, 1, Duration::MAX);
        let _ = cache.get(&1);
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn clear_removes_everything() {
        let cache: Cache<u64, u64> = Cache::with_shards(8, 1);
        for key in 0..8 {
            cache.insert(key, key);
        }
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(cache.is_empty());
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn eviction_promotes_referenced_cold_entries() {
        // Capacity 2 with a 50% hot allocation: one hot and one cold slot.
        let cache: Cache<u64, u64> = Cache::builder(2).shards(1).hot_allocation(0.5).build();
        cache.insert(1, 1); // hot
        cache.insert(2, 2); // cold
        assert_eq!(cache.get(&2), Some(2)); // reference the cold entry
        cache.insert(3, 3); // should promote 2 and evict 1
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.get(&2), Some(2));
        assert_eq!(cache.get(&3), Some(3));
        cache.validate_internal().unwrap();
    }

    #[test]
    fn eviction_gives_hot_entries_a_second_chance() {
        // Capacity 2, both entries hot; a referenced hot entry survives.
        let cache: Cache<u64, u64> = Cache::builder(2).shards(1).hot_allocation(1.0).build();
        cache.insert(1, 1);
        cache.insert(2, 2);
        assert_eq!(cache.get(&1), Some(1));
        cache.insert(3, 3);
        assert_eq!(cache.get(&1), Some(1));
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.get(&3), Some(3));
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn ghost_hit_admits_directly_to_hot() {
        let cache: Cache<u64, u64> = Cache::builder(2).shards(1).hot_allocation(0.5).build();
        cache.insert(1, 1); // hot
        cache.insert(2, 2); // cold
        cache.insert(3, 3); // evicts cold 2 into the ghost
        assert_eq!(cache.get(&2), None);
        cache.insert(2, 22); // ghost hit
        assert_eq!(cache.get(&2), Some(22));
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn expired_entries_are_reclaimed_during_eviction() {
        let cache: Cache<u64, u64> = Cache::builder(2).shards(1).hot_allocation(1.0).build();
        cache.insert_at(1, 1, Some(Instant::now() - Duration::from_secs(1)));
        cache.insert(2, 2);
        cache.insert(3, 3);
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.get(&2), Some(2));
        assert_eq!(cache.get(&3), Some(3));
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn hot_target_follows_the_configured_fraction() {
        let cache: Cache<u64, u64> = Cache::builder(10).shards(1).hot_allocation(0.5).build();
        let (_, hot, cold, target) = cache.debug_shard(0);
        assert_eq!((hot, cold, target), (0, 0, 5));
    }

    #[test]
    fn expired_entries_in_both_rings_are_reclaimed() {
        let cache: Cache<u64, u64> = Cache::builder(4).shards(1).hot_allocation(0.5).build();
        let past = Instant::now() - Duration::from_secs(1);
        // The first two entries enter hot, the next two enter cold.
        cache.insert_at(1, 1, Some(past));
        cache.insert_at(2, 2, Some(past));
        cache.insert_at(3, 3, None);
        cache.insert_at(4, 4, None);
        assert_eq!(cache.clear_expired(), 2);
        assert_eq!(cache.get(&1), None);
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.get(&3), Some(3));
        assert_eq!(cache.get(&4), Some(4));
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn remove_if_expired_does_not_remove_a_replacement() {
        let cache: Cache<u64, u64> = Cache::builder(4).shards(1).build();
        let hash = cache.inner.hasher.hash_one(1u64);
        cache.insert_at(1, 1, Some(Instant::now() - Duration::from_secs(1)));
        // Replace the expired entry with a live value, as a concurrent writer
        // could do between `get`'s read and write phases.
        cache.insert(1, 2);
        let mut shard = write_shard(&cache.inner.shards[0]);
        assert!(shard.remove_if_expired(hash, &1u64, Instant::now()).is_none());
        drop(shard);
        assert_eq!(cache.get(&1), Some(2));
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn non_finite_hot_allocation_falls_back_to_the_default() {
        let cache: Cache<u64, u64> = Cache::builder(8).shards(1).hot_allocation(f64::NAN).build();
        assert_eq!(cache.hot_allocation(), DEFAULT_HOT_ALLOCATION);
        let cache: Cache<u64, u64> = Cache::builder(8).shards(1).hot_allocation(f64::INFINITY).build();
        assert_eq!(cache.hot_allocation(), DEFAULT_HOT_ALLOCATION);
        let cache: Cache<u64, u64> = Cache::builder(8).shards(1).hot_allocation(f64::NEG_INFINITY).build();
        assert_eq!(cache.hot_allocation(), DEFAULT_HOT_ALLOCATION);
    }

    #[test]
    fn zero_hot_allocation_still_reserves_one_hot_slot() {
        let cache: Cache<u64, u64> = Cache::builder(8).shards(1).hot_allocation(0.0).build();
        let (_, hot, cold, target) = cache.debug_shard(0);
        assert_eq!((hot, cold, target), (0, 0, 1));
        for key in 0..8 {
            cache.insert(key, key);
        }
        assert_eq!(cache.len(), 8);
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn pathological_shard_count_is_bounded() {
        let cache: Cache<u64, u64> = Cache::with_shards(1_000, usize::MAX);
        for key in 0..1_000 {
            cache.insert(key, key);
        }
        assert!(cache.len() <= 1_000);
        for key in 0..1_000 {
            if let Some(value) = cache.get(&key) {
                assert_eq!(value, key);
            }
        }
    }

    #[test]
    fn invalid_hot_allocations_are_clamped() {
        let cache: Cache<u64, u64> = Cache::builder(4).shards(1).hot_allocation(-1.0).build();
        assert_eq!(cache.hot_allocation(), 0.0);
        cache.insert(1, 1);
        assert!(cache.validate_internal().is_ok());

        let cache: Cache<u64, u64> = Cache::builder(4).shards(1).hot_allocation(2.0).build();
        assert_eq!(cache.hot_allocation(), 1.0);
        cache.insert(1, 1);
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn huge_capacity_is_clamped() {
        let cache: Cache<u64, u64> = Cache::new(usize::MAX);
        assert_eq!(cache.capacity(), u32::MAX as usize);
    }

    #[test]
    fn ghost_hit_keeps_the_cache_full() {
        let cache: Cache<u64, u64> = Cache::builder(4).shards(1).hot_allocation(0.5).build();
        for key in 1..=4 {
            cache.insert(key, key);
        }
        cache.insert(5, 5); // evicts cold 3 and remembers its hash
        cache.insert(3, 3); // ghost hit
        assert_eq!(cache.len(), 4, "ghost hit must demote, not evict");
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn ghost_hits_keep_a_cyclic_working_set_full() {
        for fraction in [0.0, 0.1, 0.5, 0.9, 1.0] {
            let capacity = if cfg!(miri) { 16 } else { 1_000 };
            let working_set = capacity + 1;
            let cache: Cache<u64, u64> = Cache::builder(capacity).shards(1).hot_allocation(fraction).build();
            let operations = if cfg!(miri) { 100 } else { 5_000 };
            for index in 0..operations {
                cache.insert(index % working_set as u64, index);
                if index >= capacity as u64 {
                    assert_eq!(cache.len(), capacity, "cache lost an entry at hot fraction {fraction}");
                }
            }
            assert!(cache.validate_internal().is_ok());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn concurrent_hits_keep_reference_count_bounded() {
        use std::{
            sync::{Arc, Barrier},
            thread,
        };

        let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::builder(64).shards(1).build());
        for key in 0..64 {
            cache.insert(key, key);
        }
        let barrier = Arc::new(Barrier::new(16));
        let iterations = if cfg!(miri) { 100 } else { 100_000 };
        let mut handles = Vec::new();
        for _ in 0..16 {
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                for _ in 0..iterations {
                    let _ = cache.get(&0);
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        cache.validate_internal().unwrap();
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn hash_panic_during_rehash_does_not_corrupt_the_cache() {
        use std::{
            hash::{BuildHasher, Hasher},
            panic::{AssertUnwindSafe, catch_unwind},
            sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        };

        static PANIC: AtomicBool = AtomicBool::new(false);
        static PANIC_BELOW: AtomicU64 = AtomicU64::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);

        #[derive(PartialEq, Eq)]
        struct Key(u64);

        impl std::hash::Hash for Key {
            fn hash<H: Hasher>(&self, state: &mut H) {
                CALLS.fetch_add(1, Ordering::SeqCst);
                if PANIC.load(Ordering::SeqCst) && self.0 < PANIC_BELOW.load(Ordering::SeqCst) {
                    panic!("intentional Hash panic for key {}", self.0);
                }
                self.0.hash(state);
            }
        }

        #[derive(Clone, Default)]
        struct IdentityBuild;

        struct Identity(u64);

        impl Hasher for Identity {
            fn finish(&self) -> u64 {
                self.0
            }

            fn write(&mut self, bytes: &[u8]) {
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

        impl BuildHasher for IdentityBuild {
            type Hasher = Identity;

            fn build_hasher(&self) -> Identity {
                Identity(0)
            }
        }

        // 896 is the hashbrown capacity of a 1024-bucket table. Filling it
        // makes `growth_left` zero, and deleting a contiguous prefix leaves
        // DELETED slots so the next insert performs an in-place rehash.
        let cache: Cache<Key, u64, IdentityBuild> = Cache::builder(896).shards(1).hasher(IdentityBuild).build();
        for key in 0..896u64 {
            cache.insert(Key(key), key);
        }
        for key in 0..449u64 {
            assert!(cache.remove(&Key(key)).is_some());
        }

        PANIC_BELOW.store(900, Ordering::SeqCst);
        PANIC.store(true, Ordering::SeqCst);
        CALLS.store(0, Ordering::SeqCst);
        let result = catch_unwind(AssertUnwindSafe(|| cache.insert(Key(900), 900)));
        PANIC.store(false, Ordering::SeqCst);

        assert!(
            result.is_ok(),
            "rehash must not call the user Hash while the shard lock is held"
        );
        assert_eq!(CALLS.load(Ordering::SeqCst), 1, "only the new key should be hashed");
        assert!(cache.validate_internal().is_ok());

        for key in 1_000..1_200u64 {
            cache.insert(Key(key), key);
        }
        assert!(cache.validate_internal().is_ok());
    }

    #[test]
    fn cache_clone_shares_storage() {
        let cache: Cache<u64, u64> = Cache::with_shards(4, 1);
        let clone = cache.clone();
        cache.insert(1, 1);
        assert_eq!(clone.get(&1), Some(1));
    }
}
