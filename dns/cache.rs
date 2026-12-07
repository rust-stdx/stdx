//! TTL-aware DNS response cache.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use hickory_proto::{
    op::{Message, Query},
    rr::Name,
};
use moka::{Expiry, sync::Cache as MokaCache};

use crate::{config::CacheConfig, message::Lookup};

/// Run a moka maintenance pass roughly every this many inserts so evictions
/// keep up with a burst instead of waiting for the next cache operation.
const MAINTENANCE_INTERVAL: usize = 64;

#[derive(Clone)]
struct CacheEntry {
    message: Arc<Message>,
    received: Instant,
    valid_until: Instant,
    negative: bool,
    final_name: Name,
    found: bool,
    next: Option<Name>,
}

impl CacheEntry {
    fn ttl(&self, now: Instant) -> Duration {
        self.valid_until.saturating_duration_since(now)
    }
}

struct EntryExpiry;

impl Expiry<Query, CacheEntry> for EntryExpiry {
    fn expire_after_create(&self, _key: &Query, value: &CacheEntry, created_at: Instant) -> Option<Duration> {
        Some(value.ttl(created_at))
    }

    fn expire_after_update(
        &self,
        _key: &Query,
        value: &CacheEntry,
        updated_at: Instant,
        _duration_until_expiry: Option<Duration>,
    ) -> Option<Duration> {
        Some(value.ttl(updated_at))
    }
}

pub(crate) struct Cache {
    inner: MokaCache<Query, CacheEntry>,
    config: CacheConfig,
    inserts: AtomicUsize,
}

impl Cache {
    pub(crate) fn new(config: CacheConfig) -> Self {
        let inner = MokaCache::builder()
            .max_capacity(config.capacity)
            .expire_after(EntryExpiry)
            .build();
        Cache {
            inner,
            config,
            inserts: AtomicUsize::new(0),
        }
    }

    pub(crate) fn get(&self, query: &Query) -> Option<Lookup> {
        let entry = self.inner.get(query)?;
        let now = Instant::now();
        if now >= entry.valid_until {
            return None;
        }
        Some(Lookup {
            message: entry.message,
            negative: entry.negative,
            received: entry.received,
            final_name: entry.final_name,
            found: entry.found,
            next: entry.next,
        })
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
        let now = Instant::now();
        // `Instant + Duration` overflows for extreme configured TTLs. Skip the
        // entry rather than panicking on a valid (if unusual) configuration.
        let Some(valid_until) = now.checked_add(ttl) else {
            return;
        };
        self.inner.insert(
            query,
            CacheEntry {
                message,
                received,
                valid_until,
                negative,
                final_name,
                found,
                next,
            },
        );

        if self
            .inserts
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(MAINTENANCE_INTERVAL)
        {
            self.inner.run_pending_tasks();
        }
    }

    pub(crate) fn clear(&self) {
        self.inner.invalidate_all();
        // moka performs removal lazily on a later cache operation. A caller
        // asking to clear the cache expects the memory to be released.
        self.inner.run_pending_tasks();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> u64 {
        self.inner.entry_count()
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
}
