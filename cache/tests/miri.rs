//! Small tests intended to run under Miri.

#![cfg(not(target_arch = "wasm32"))]

use std::{sync::Arc, thread};

use cache::Cache;

#[test]
fn two_threads_share_a_cache() {
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::with_shards(64, 1));
    let mut handles = Vec::new();
    for thread in 0..2u64 {
        let cache = Arc::clone(&cache);
        handles.push(thread::spawn(move || {
            for index in 0..64u64 {
                let key = thread * 64 + index;
                cache.insert(key, key);
                assert_eq!(cache.get(&key), Some(key));
                let _ = cache.remove(&key);
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(cache.len(), 0);
}

#[test]
fn eviction_and_ttl_smoke() {
    let cache: Cache<u64, u64> = Cache::builder(4).shards(1).hot_allocation(0.5).build();
    for key in 0..16 {
        cache.insert(key, key);
        assert!(cache.len() <= 4);
    }
    cache.insert_with_ttl(100, 100, std::time::Duration::ZERO);
    assert_eq!(cache.get(&100), None);
    assert!(!cache.contains(&100));
    assert_eq!(cache.try_get(&100), Ok(None));
    let _ = cache.clear_expired();
    cache.clear();
    assert!(cache.is_empty());
}
