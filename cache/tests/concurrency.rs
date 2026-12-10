//! Concurrent behavior tests.
//!
//! These tests are skipped on wasm, where `std::thread` is unavailable.

#![cfg(not(target_arch = "wasm32"))]

use std::{
    collections::HashSet,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use cache::Cache;

#[test]
fn disjoint_keys_are_never_lost() {
    const THREADS: u64 = 8;
    const KEYS: u64 = 2_000;
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards((THREADS * KEYS * 4) as usize, THREADS as usize));
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let mut handles = Vec::new();
    for thread in 0..THREADS {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let start = thread * KEYS;
            for key in start..start + KEYS {
                cache.insert(key, key * 3);
            }
            barrier.wait();
            for key in start..start + KEYS {
                assert_eq!(cache.get(&key), Some(key * 3), "lost key {key}");
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(cache.len(), (THREADS * KEYS) as usize);
}

#[test]
fn same_key_updates_are_never_torn() {
    const THREADS: u64 = 8;
    const ITERS: u64 = 20_000;
    const KEYS: u64 = 4;
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards(KEYS as usize, 1));
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let mut handles = Vec::new();
    for thread in 0..THREADS {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for index in 0..ITERS {
                let key = (index + thread) % KEYS;
                let generation = thread * ITERS + index;
                cache.insert(key, generation * KEYS + key);
                if let Some(value) = cache.get(&key) {
                    assert_eq!(value % KEYS, key, "value {value} returned for key {key}");
                }
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(cache.len(), KEYS as usize);
    for key in 0..KEYS {
        let value = cache.get(&key).unwrap();
        assert_eq!(value % KEYS, key);
    }
}

#[test]
fn hot_key_contention_is_safe() {
    const THREADS: u64 = 16;
    const ITERS: u64 = 50_000;
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards(1, 1));
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let mut handles = Vec::new();
    for thread in 0..THREADS {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for index in 0..ITERS {
                let value = thread * ITERS + index;
                cache.insert(0, value);
                if let Some(seen) = cache.get(&0) {
                    // Any inserted value is valid.
                    assert!(seen < THREADS * ITERS);
                }
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(cache.len(), 1);
    assert!(cache.get(&0).is_some());
}

#[test]
fn eviction_stress_preserves_values_and_capacity() {
    const THREADS: u64 = 8;
    const KEYS_PER_THREAD: u64 = 5_000;
    const CAPACITY: usize = 256;
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards(CAPACITY, 8));
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let mut handles = Vec::new();
    for thread in 0..THREADS {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let start = thread * KEYS_PER_THREAD;
            for key in start..start + KEYS_PER_THREAD {
                cache.insert(key, key ^ 0xdead_beef);
                if let Some(value) = cache.get(&key) {
                    assert_eq!(value, key ^ 0xdead_beef);
                }
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert!(cache.len() <= CAPACITY, "len {} > capacity", cache.len());

    let mut seen = HashSet::new();
    for key in 0..THREADS * KEYS_PER_THREAD {
        if let Some(value) = cache.remove(&key) {
            assert!(seen.insert(key), "duplicate resident key {key}");
            assert_eq!(value, key ^ 0xdead_beef);
        }
    }
    assert_eq!(cache.len(), 0);
    assert!(seen.len() <= CAPACITY);
}

#[test]
fn concurrent_clear_is_safe() {
    const THREADS: usize = 8;
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards(1_000, 8));
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for thread in 0..THREADS {
        let cache = Arc::clone(&cache);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let mut key = thread as u64;
            while !stop.load(Ordering::Relaxed) {
                cache.insert(key, key);
                let _ = cache.get(&key);
                key = key.wrapping_add(THREADS as u64);
            }
        }));
    }
    for _ in 0..100 {
        cache.clear();
        thread::yield_now();
    }
    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().unwrap();
    }
    cache.clear();
    assert_eq!(cache.len(), 0);
    assert!(cache.is_empty());
}

#[test]
fn concurrent_ttl_never_returns_expired_values_after_the_deadline() {
    const THREADS: u64 = 8;
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards(4_000, 1));
    for key in 0..1_000 {
        cache.insert_with_ttl(key, key, Duration::from_millis(20));
    }
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let mut handles = Vec::new();
    for thread in 0..THREADS {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for index in 0..20_000u64 {
                let key = (index * THREADS + thread) % 1_000;
                if let Some(value) = cache.get(&key) {
                    assert_eq!(value, key);
                }
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    thread::sleep(Duration::from_millis(50));
    for key in 0..1_000 {
        assert_eq!(cache.get(&key), None, "expired key {key} was returned");
    }
    let _ = cache.clear_expired();
    assert_eq!(cache.len(), 0);
}

#[test]
fn clone_is_usable_from_another_thread() {
    let cache: Cache<u64, u64> = Cache::with_shards(16, 1);
    let clone = cache.clone();
    let handle = thread::spawn(move || {
        clone.insert(1, 1);
        clone.get(&1)
    });
    assert_eq!(handle.join().unwrap(), Some(1));
    assert_eq!(cache.get(&1), Some(1));
}

#[test]
#[ignore = "long-running soak test"]
fn soak_eviction_and_ttl() {
    const THREADS: u64 = 8;
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards(512, 8));
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(THREADS as usize));
    let mut handles = Vec::new();
    for thread in 0..THREADS {
        let cache = Arc::clone(&cache);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let mut key = thread;
            while !stop.load(Ordering::Relaxed) {
                match key % 16 {
                    0..=9 => {
                        cache.insert(key, key);
                        if let Some(value) = cache.get(&key) {
                            assert_eq!(value, key);
                        }
                    }
                    10..=12 => {
                        cache.insert_with_ttl(key, key, Duration::from_millis(5));
                    }
                    13..=14 => {
                        let _ = cache.remove(&key);
                    }
                    _ => {
                        let _ = cache.clear_expired();
                    }
                }
                key = key.wrapping_add(THREADS);
            }
        }));
    }
    thread::sleep(Duration::from_secs(5));
    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().unwrap();
    }
    assert!(cache.len() <= cache.capacity());
}

#[test]
fn hot_key_reads_do_not_make_inserts_disappear() {
    const READERS: usize = 8;
    const CAPACITY: usize = 64;
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards(CAPACITY, 1));
    for key in 0..CAPACITY as u64 {
        cache.insert(key, key);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(READERS + 1));
    let mut handles = Vec::new();
    for _ in 0..READERS {
        let cache = Arc::clone(&cache);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let _ = cache.get(&0);
            }
        }));
    }
    barrier.wait();
    for key in 1_000..51_000u64 {
        cache.insert(key, key);
        assert_eq!(cache.len(), CAPACITY, "insert was silently dropped");
    }
    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(cache.len(), CAPACITY);
}
