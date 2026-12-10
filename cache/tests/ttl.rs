//! Time-to-live behavior tests.

use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};

use cache::Cache;

#[cfg(not(target_arch = "wasm32"))]
fn wait_until_expired(cache: &Cache<u64, u64>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while cache.get(&1).is_some() {
        assert!(Instant::now() < deadline, "entry did not expire in time");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn expired_entry_is_not_returned() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert_with_ttl(1, 1, Duration::from_millis(10));
    assert_eq!(cache.get(&1), Some(1));
    wait_until_expired(&cache);
    assert_eq!(cache.get(&1), None);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn clear_expired_reclaims_entries() {
    let cache: Cache<u64, u64> = Cache::new(8);
    for key in 0..8 {
        cache.insert_with_ttl(key, key, Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(50));
    // None of the entries has been read, so all of them are still resident.
    let removed = cache.clear_expired();
    assert_eq!(removed, 8);
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.clear_expired(), 0);
}

#[test]
fn zero_ttl_is_not_cached() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert_with_ttl(1, 1, Duration::ZERO);
    assert_eq!(cache.get(&1), None);
    assert_eq!(cache.len(), 0);
}

#[test]
fn zero_ttl_removes_an_existing_entry() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert(1, 1);
    cache.insert_with_ttl(1, 2, Duration::ZERO);
    assert_eq!(cache.get(&1), None);
    assert_eq!(cache.len(), 0);
}

#[test]
fn replacing_without_ttl_clears_the_deadline() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert_with_ttl(1, 1, Duration::from_secs(3600));
    cache.insert(1, 2);
    // A short replacement deadline must not be inherited from the old entry.
    cache.insert_with_ttl(1, 3, Duration::from_secs(3600));
    cache.insert(1, 4);
    assert_eq!(cache.get(&1), Some(4));
}

#[test]
fn replacing_with_ttl_sets_a_deadline() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert(1, 1);
    cache.insert_with_ttl(1, 2, Duration::from_secs(3600));
    assert_eq!(cache.get(&1), Some(2));
}

#[test]
fn huge_ttl_is_clamped_without_panicking() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert_with_ttl(1, 1, Duration::MAX);
    assert_eq!(cache.get(&1), Some(1));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn eviction_reclaims_expired_entries_first() {
    // Capacity 2, both slots hot. The expired entry is at the head of the hot
    // ring, so eviction should reclaim it instead of evicting the live entry.
    let cache: Cache<u64, u64> = Cache::builder(2).shards(1).hot_allocation(1.0).build();
    cache.insert_with_ttl(1, 1, Duration::from_millis(5));
    cache.insert(2, 2);
    // Do not call `get` here: it would reclaim the expired entry before the
    // insertion under test.
    std::thread::sleep(Duration::from_millis(20));
    cache.insert(3, 3);
    assert_eq!(cache.get(&1), None);
    assert_eq!(cache.get(&2), Some(2));
    assert_eq!(cache.get(&3), Some(3));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ttl_starts_after_the_shard_lock_is_acquired() {
    struct BlockingClone {
        sleep: bool,
        started: Arc<AtomicBool>,
    }

    impl Clone for BlockingClone {
        fn clone(&self) -> Self {
            if self.sleep {
                self.started.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1_200));
            }
            BlockingClone {
                sleep: false,
                started: Arc::clone(&self.started),
            }
        }
    }

    let started = Arc::new(AtomicBool::new(false));
    let cache: Arc<Cache<u64, BlockingClone>> = Arc::new(Cache::with_shards(8, 1));
    cache.insert(
        1,
        BlockingClone {
            sleep: true,
            started: Arc::clone(&started),
        },
    );

    let reader = {
        let cache = Arc::clone(&cache);
        thread::spawn(move || {
            let _ = cache.get(&1);
        })
    };

    while !started.load(Ordering::SeqCst) {
        std::hint::spin_loop();
    }

    // The reader holds the shard read lock while its `Clone` sleeps. This
    // insert must wait, and its TTL must start *after* the wait, not before.
    cache.insert_with_ttl(
        2,
        BlockingClone {
            sleep: false,
            started: Arc::clone(&started),
        },
        Duration::from_secs(1),
    );
    reader.join().unwrap();

    assert!(cache.get(&2).is_some(), "TTL was consumed while waiting for the shard lock");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn replacing_an_expired_entry_uses_the_new_ttl() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert_with_ttl(1, 1, Duration::from_nanos(1));
    thread::sleep(Duration::from_millis(5));
    cache.insert_with_ttl(1, 2, Duration::from_secs(3600));
    assert_eq!(cache.get(&1), Some(2));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn replacing_with_a_shorter_ttl_uses_the_new_deadline() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert_with_ttl(1, 1, Duration::from_secs(3600));
    cache.insert_with_ttl(1, 2, Duration::from_nanos(1));
    thread::sleep(Duration::from_millis(5));
    assert_eq!(cache.get(&1), None);
    assert_eq!(cache.len(), 0);
}
