//! TTL-aware DNS response cache.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ::cache::Cache as ConcurrentCache;
use hickory_proto::{
    op::{Message, Query},
    rr::Name,
};

use crate::{config::CacheConfig, message::Lookup};

/// How often an insert may trigger a full expired-entry sweep.
///
/// Reads reclaim expired entries on access, but a resolver that stops reading
/// and stays below capacity would otherwise retain expired responses forever.
/// The sweep is deliberately infrequent because it scans every entry.
const SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// A cached response plus the metadata needed to build a [`Lookup`].
#[derive(Clone)]
struct CacheEntry {
    message: Arc<Message>,
    received: Instant,
    negative: bool,
    final_name: Name,
    found: bool,
    next: Option<Name>,
}

pub(crate) struct Cache {
    inner: ConcurrentCache<Query, CacheEntry>,
    config: CacheConfig,
    next_sweep: Mutex<Instant>,
}

impl Cache {
    pub(crate) fn new(config: CacheConfig) -> Self {
        let capacity = usize::try_from(config.capacity).unwrap_or(usize::MAX);
        let now = Instant::now();
        Cache {
            inner: ConcurrentCache::builder(capacity).build(),
            config,
            next_sweep: Mutex::new(now.checked_add(SWEEP_INTERVAL).unwrap_or(now)),
        }
    }

    pub(crate) fn get(&self, query: &Query) -> Option<Lookup> {
        if let Some(entry) = self.inner.get(query) {
            return Some(Lookup {
                message: entry.message,
                negative: entry.negative,
                received: entry.received,
                final_name: entry.final_name,
                found: entry.found,
                next: entry.next,
            });
        }
        // A read-only workload that only sees misses should also eventually
        // release expired entries that are never looked up again.
        self.sweep_if_due();
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert(
        &self,
        query: Query,
        message: Arc<Message>,
        ttl: Duration,
        negative: bool,
        received: Instant,
        final_name: Name,
        found: bool,
        next: Option<Name>,
    ) {
        let (min_ttl, max_ttl) = if negative {
            (self.config.negative_min_ttl, self.config.negative_max_ttl)
        } else {
            (self.config.positive_min_ttl, self.config.positive_max_ttl)
        };
        if min_ttl > max_ttl {
            return;
        }
        let ttl = ttl.clamp(min_ttl, max_ttl);
        if ttl.is_zero() || estimate_message_bytes(&message) > self.config.max_entry_bytes {
            return;
        }
        self.inner.insert_with_ttl(
            query,
            CacheEntry {
                message,
                received,
                negative,
                final_name,
                found,
                next,
            },
            ttl,
        );
        self.sweep_if_due();
    }

    /// Runs at most one expired-entry sweep per [`SWEEP_INTERVAL`].
    ///
    /// The timestamp is advanced before the sweep so concurrent inserts do not
    /// all start one. The global cache lock is not held while scanning.
    fn sweep_if_due(&self) {
        let now = Instant::now();
        {
            let mut next = self
                .next_sweep
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if now < *next {
                return;
            }
            *next = now.checked_add(SWEEP_INTERVAL).unwrap_or(now);
        }
        self.inner.clear_expired();
    }

    pub(crate) fn clear(&self) {
        // Removal is eager: the cache releases entries and their memory before
        // `clear` returns.
        self.inner.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }
}

/// Estimates the heap retained by a parsed message.
///
/// hickory owns a `Name` and the RDATA for every record, so parsed messages are
/// much larger than their wire form (about 17x for a maximum-size A response in
/// our measurements). The estimate is deliberately conservative and only used
/// to decide whether an entry is small enough to cache.
fn estimate_message_bytes(message: &Message) -> usize {
    // Serialize to account for large RDATA (TXT, unknown types, SVCB params),
    // not just record count. Parsed messages retain roughly 8-17x their wire
    // size in our measurements; 16x is a conservative budget.
    match message.to_vec() {
        Ok(bytes) => bytes.len().saturating_mul(16).saturating_add(512),
        Err(_) => usize::MAX,
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use hickory_proto::{
        op::{Message, OpCode, Query},
        rr::{RData, Record, RecordType, rdata::A},
    };

    use super::*;

    fn name(value: &str) -> Name {
        let mut name = Name::from_utf8(value).unwrap();
        name.set_fqdn(true);
        name
    }

    fn response(answer_count: usize) -> Arc<Message> {
        let owner = name("example.test.");
        let mut message = Message::response(1, OpCode::Query);
        message.add_query(Query::query(owner.clone(), RecordType::A));
        for i in 0..answer_count {
            message.add_answer(Record::from_rdata(
                owner.clone(),
                60,
                RData::A(A(Ipv4Addr::from(u32::from_be_bytes([10, 0, (i >> 8) as u8, i as u8])))),
            ));
        }
        Arc::new(message)
    }

    fn key() -> Query {
        Query::query(name("example.test."), RecordType::A)
    }

    #[test]
    fn round_trips_a_lookup() {
        let cache = Cache::new(CacheConfig::default());
        let message = response(1);
        cache.insert(
            key(),
            message,
            Duration::from_secs(60),
            false,
            Instant::now(),
            name("example.test."),
            true,
            None,
        );
        let lookup = cache.get(&key()).unwrap();
        assert!(!lookup.negative);
        assert!(lookup.found);
        assert_eq!(lookup.final_name, name("example.test."));
    }

    #[test]
    fn oversized_entries_are_not_cached() {
        let cache = Cache::new(CacheConfig {
            max_entry_bytes: 1024,
            ..CacheConfig::default()
        });
        cache.insert(
            key(),
            response(64),
            Duration::from_secs(60),
            false,
            Instant::now(),
            name("example.test."),
            true,
            None,
        );
        assert!(cache.get(&key()).is_none());
    }

    #[test]
    fn zero_ttl_is_not_cached() {
        let cache = Cache::new(CacheConfig::default());
        cache.insert(
            key(),
            response(1),
            Duration::ZERO,
            false,
            Instant::now(),
            name("example.test."),
            true,
            None,
        );
        assert!(cache.get(&key()).is_none());
    }

    #[test]
    fn extreme_ttl_does_not_panic() {
        let cache = Cache::new(CacheConfig {
            positive_min_ttl: Duration::MAX,
            positive_max_ttl: Duration::MAX,
            ..CacheConfig::default()
        });
        cache.insert(
            key(),
            response(1),
            Duration::MAX,
            false,
            Instant::now(),
            name("example.test."),
            true,
            None,
        );
        // Either the entry is skipped or it is cached with a representable
        // instant; the important property is that this does not panic.
        let _ = cache.get(&key());
    }

    #[test]
    fn clear_releases_entries() {
        let cache = Cache::new(CacheConfig::default());
        for i in 0..10u32 {
            let key = Query::query(name(&format!("{i}.test.")), RecordType::A);
            cache.insert(
                key,
                response(1),
                Duration::from_secs(60),
                false,
                Instant::now(),
                name("example.test."),
                true,
                None,
            );
        }
        assert!(cache.len() > 0);
        cache.clear();
        assert_eq!(cache.len(), 0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn periodic_sweep_reclaims_unread_expired_entries() {
        let cache = Cache::new(CacheConfig::default());
        for i in 0..10u32 {
            let key = Query::query(name(&format!("expired-{i}.test.")), RecordType::A);
            cache.insert(
                key,
                response(1),
                Duration::from_millis(1),
                false,
                Instant::now(),
                name("example.test."),
                true,
                None,
            );
        }
        std::thread::sleep(Duration::from_millis(20));

        // Force the next insert to be due for a sweep without waiting 30s.
        *cache
            .next_sweep
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now() - Duration::from_secs(1);

        cache.insert(
            Query::query(name("live.test."), RecordType::A),
            response(1),
            Duration::from_secs(60),
            false,
            Instant::now(),
            name("live.test."),
            true,
            None,
        );
        assert_eq!(cache.len(), 1, "expired entries were not swept");
        assert!(cache.get(&Query::query(name("live.test."), RecordType::A)).is_some());

        // A read-only workload also triggers a due sweep. Add an unread
        // expired entry, then force the next `get` to sweep it.
        cache.insert(
            Query::query(name("expired-unread.test."), RecordType::A),
            response(1),
            Duration::from_millis(1),
            false,
            Instant::now(),
            name("expired-unread.test."),
            true,
            None,
        );
        std::thread::sleep(Duration::from_millis(20));
        *cache
            .next_sweep
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Instant::now() - Duration::from_secs(1);
        assert!(cache.get(&Query::query(name("missing.test."), RecordType::A)).is_none());
        assert_eq!(cache.len(), 1, "get did not sweep the expired entry");
    }
}
