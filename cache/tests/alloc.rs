//! Allocation and leak regression tests.
//!
//! `alloc_counter` attributes allocations to the calling thread, so every
//! measured operation runs on this thread.

use std::{sync::Arc, time::Duration};

use alloc_counter::{counters, measure};
use cache::Cache;

#[test]
fn cache_hit_does_not_allocate_for_copy_values() {
    let cache: Cache<u64, u64> = Cache::builder(32).shards(1).build();
    for key in 0..32 {
        cache.insert(key, key);
    }
    let (_, counters) = measure(|| {
        for _ in 0..10_000 {
            let _ = cache.get(&7);
        }
    });
    assert_eq!(counters.calls, 0, "cache hit allocated");
}

#[test]
fn cache_hit_does_not_allocate_for_arc_values() {
    let cache: Cache<u64, Arc<u64>> = Cache::builder(32).shards(1).build();
    for key in 0..32 {
        cache.insert(key, Arc::new(key));
    }
    let (_, counters) = measure(|| {
        for _ in 0..10_000 {
            let _ = cache.get(&7);
        }
    });
    assert_eq!(counters.calls, 0, "cache hit allocated");
}

#[test]
fn replacing_a_value_does_not_allocate() {
    let cache: Cache<u64, u64> = Cache::builder(32).shards(1).build();
    for key in 0..32 {
        cache.insert(key, key);
    }
    let (_, counters) = measure(|| {
        for key in 0..32 {
            cache.insert(key, key + 1);
        }
    });
    assert_eq!(counters.calls, 0, "replacement allocated");
}

#[test]
fn steady_state_insert_and_evict_does_not_allocate() {
    let cache: Cache<u64, u64> = Cache::builder(32).shards(1).build();
    for key in 0..1_000 {
        cache.insert(key, key);
    }

    // The hash tables may perform one bounded resize per table when deleted
    // entry bookkeeping exhausts its growth budget. The resize happens at a
    // hash-dependent point, so allow a few windows to observe the steady state,
    // but require one of them to be completely allocation-free.
    let mut key = 1_000;
    let mut clean = false;
    for _ in 0..4 {
        let (_, counters) = measure(|| {
            for inserted in key..key + 1_000 {
                cache.insert(inserted, inserted);
            }
        });
        key += 1_000;
        if counters.calls == 0 {
            clean = true;
            break;
        }
    }
    assert!(clean, "steady-state insert/evict kept allocating");
}

#[test]
fn remove_does_not_allocate() {
    let cache: Cache<u64, u64> = Cache::builder(64).shards(1).build();
    for key in 0..64 {
        cache.insert(key, key);
    }
    let (_, counters) = measure(|| {
        for key in 0..64 {
            let _ = cache.remove(&key);
        }
    });
    assert_eq!(counters.calls, 0, "remove allocated");
}

#[test]
fn clear_does_not_allocate() {
    let cache: Cache<u64, u64> = Cache::builder(64).shards(1).build();
    for key in 0..64 {
        cache.insert(key, key);
    }
    let (_, counters) = measure(|| cache.clear());
    assert_eq!(counters.calls, 0, "clear allocated");
}

#[test]
fn clone_does_not_allocate() {
    let cache: Cache<u64, u64> = Cache::builder(64).shards(1).build();
    let (_, counters) = measure(|| {
        for _ in 0..1_000 {
            let _ = cache.clone();
        }
    });
    assert_eq!(counters.calls, 0, "clone allocated");
}

#[test]
fn ttl_get_and_clear_expired_do_not_allocate() {
    let cache: Cache<u64, u64> = Cache::builder(64).shards(1).build();
    for key in 0..64 {
        cache.insert_with_ttl(key, key, Duration::from_secs(3600));
    }
    let (_, counters) = measure(|| {
        for _ in 0..1_000 {
            let _ = cache.get(&7);
        }
        let _ = cache.clear_expired();
    });
    assert_eq!(counters.calls, 0, "TTL maintenance allocated");
}

#[test]
fn dropping_the_cache_releases_its_bytes() {
    let before = counters().live_bytes;
    {
        let cache: Cache<u64, String> = Cache::builder(64).shards(1).build();
        for key in 0..64 {
            cache.insert(key, format!("value-{key}"));
        }
        assert!(counters().live_bytes > before);
    }
    assert_eq!(counters().live_bytes, before, "cache retained allocations after drop");
}

#[test]
fn clearing_releases_values() {
    let cache: Cache<u64, String> = Cache::builder(64).shards(1).build();
    for key in 0..64 {
        cache.insert(key, format!("value-{key}"));
    }
    let before_clear = counters().live_bytes;
    cache.clear();
    assert!(counters().live_bytes < before_clear, "clear retained value allocations");
    assert_eq!(cache.len(), 0);
}

#[test]
fn empty_cache_does_not_preallocate_ghost_metadata() {
    let before = counters().live_bytes;
    let cache: Cache<u64, u64> = Cache::new(1_000_000);
    let after = counters().live_bytes;
    assert!(after - before < 64 * 1024, "empty cache preallocated {} bytes", after - before);
    drop(cache);

    let before = counters().live_bytes;
    let cache: Cache<u64, u64> = Cache::with_shards(1_000_000, 256);
    let after = counters().live_bytes;
    assert!(
        after - before < 256 * 1024,
        "empty many-shard cache preallocated {} bytes",
        after - before
    );
    drop(cache);
}

#[test]
fn contains_and_try_get_do_not_allocate_for_copy_values() {
    let cache: Cache<u64, u64> = Cache::builder(32).shards(1).build();
    for key in 0..32 {
        cache.insert(key, key);
    }
    let (_, counters) = measure(|| {
        for _ in 0..10_000 {
            assert!(cache.contains(&7));
            assert_eq!(cache.try_get(&7), Ok(Some(7)));
            assert_eq!(cache.try_get(&u64::MAX), Ok(None));
        }
    });
    assert_eq!(counters.calls, 0, "contains/try_get allocated");
}

#[test]
fn clear_releases_metadata() {
    let cache: Cache<u64, u64> = Cache::builder(64).shards(1).build();
    for key in 0..10_000 {
        cache.insert(key, key);
    }
    let before = counters().live_bytes;
    cache.clear();
    assert!(counters().live_bytes < before, "clear retained cache metadata");
    assert_eq!(cache.len(), 0);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn clear_expired_uses_at_most_one_pending_buffer() {
    let cache: Cache<u64, u64> = Cache::builder(128).shards(1).build();
    for key in 0..128 {
        cache.insert_with_ttl(key, key, Duration::from_nanos(1));
    }
    std::thread::sleep(Duration::from_millis(5));

    let mut removed = 0;
    let (_, counters) = measure(|| {
        removed = cache.clear_expired();
    });
    assert_eq!(removed, 128);
    assert!(counters.calls <= 1, "clear_expired performed {} allocations", counters.calls);
    assert_eq!(cache.len(), 0);
}
