//! Public API behavior tests.

use std::{
    collections::hash_map::{DefaultHasher, RandomState},
    hash::{BuildHasher, BuildHasherDefault, Hasher},
};

use cache::Cache;

#[test]
fn insert_get_remove_clear() {
    let cache: Cache<u64, String> = Cache::new(64);
    assert!(cache.is_empty());

    cache.insert(1, "one".to_owned());
    cache.insert(2, "two".to_owned());
    assert_eq!(cache.get(&1).as_deref(), Some("one"));
    assert_eq!(cache.get(&2).as_deref(), Some("two"));
    assert_eq!(cache.len(), 2);

    assert_eq!(cache.remove(&1).as_deref(), Some("one"));
    assert_eq!(cache.get(&1), None);
    assert_eq!(cache.remove(&1), None);
    assert_eq!(cache.len(), 1);

    cache.clear();
    assert_eq!(cache.len(), 0);
    assert!(cache.is_empty());
}

#[test]
fn replacement_keeps_one_entry() {
    let cache: Cache<u64, u64> = Cache::new(8);
    for value in 0..100 {
        cache.insert(7, value);
        assert_eq!(cache.get(&7), Some(value));
        assert_eq!(cache.len(), 1);
    }
}

#[test]
fn borrowed_keys() {
    let strings: Cache<String, u64> = Cache::new(8);
    strings.insert("hello".to_owned(), 1);
    assert_eq!(strings.get("hello"), Some(1));
    assert_eq!(strings.remove("hello"), Some(1));

    let bytes: Cache<Vec<u8>, u64> = Cache::new(8);
    bytes.insert(b"abc".to_vec(), 2);
    assert_eq!(bytes.get(b"abc".as_slice()), Some(2));

    let boxes: Cache<Box<str>, u64> = Cache::new(8);
    boxes.insert("boxed".into(), 3);
    assert_eq!(boxes.get("boxed"), Some(3));
}

#[test]
fn zero_sized_types() {
    let cache: Cache<(), ()> = Cache::new(1);
    cache.insert((), ());
    assert_eq!(cache.get(&()), Some(()));
    assert_eq!(cache.len(), 1);
    cache.insert((), ());
    assert_eq!(cache.len(), 1);
}

#[test]
fn capacity_one_keeps_one_entry() {
    let cache: Cache<u64, u64> = Cache::new(1);
    for key in 0..1000 {
        cache.insert(key, key);
        assert!(cache.len() <= 1);
        assert_eq!(cache.get(&key), Some(key));
    }
}

#[test]
fn eviction_never_exceeds_capacity() {
    let cache: Cache<u64, u64> = Cache::new(32);
    for key in 0..10_000 {
        cache.insert(key, key * 3);
        assert!(cache.len() <= 32);
    }
    for key in 0..10_000 {
        if let Some(value) = cache.get(&key) {
            assert_eq!(value, key * 3);
        }
    }
}

#[test]
fn zero_capacity_is_a_no_op() {
    let cache: Cache<u64, String> = Cache::new(0);
    cache.insert(1, "one".to_owned());
    assert_eq!(cache.get(&1), None);
    assert!(!cache.contains(&1));
    assert_eq!(cache.try_get(&1), Ok(None));
    assert_eq!(cache.remove(&1), None);
    assert_eq!(cache.len(), 0);
    assert!(cache.is_empty());
    assert_eq!(cache.capacity(), 0);
    assert_eq!(cache.clear_expired(), 0);
    cache.clear();
}

#[test]
fn shards_are_clamped() {
    let cache: Cache<u64, u64> = Cache::with_shards(8, 0);
    cache.insert(1, 1);
    assert_eq!(cache.get(&1), Some(1));

    let cache: Cache<u64, u64> = Cache::with_shards(8, 100);
    for key in 0..8 {
        cache.insert(key, key);
    }
    assert!(cache.len() <= 8);
    for key in 0..8 {
        if let Some(value) = cache.get(&key) {
            assert_eq!(value, key);
        }
    }

    let cache: Cache<u64, u64> = Cache::with_shards(0, 0);
    assert_eq!(cache.capacity(), 0);
    assert_eq!(cache.len(), 0);
    assert!(cache.is_empty());
}

#[test]
fn custom_hasher_is_used() {
    #[derive(Clone, Default)]
    struct OneHasher;

    impl BuildHasher for OneHasher {
        type Hasher = One;

        fn build_hasher(&self) -> Self::Hasher {
            One
        }
    }

    struct One;

    impl Hasher for One {
        fn finish(&self) -> u64 {
            1
        }

        fn write(&mut self, _bytes: &[u8]) {}
    }

    let cache: Cache<u64, u64, OneHasher> = Cache::with_hasher(16, OneHasher);
    for key in 0..16 {
        cache.insert(key, key);
    }
    // Every key hashes to the same value, but full-key equality still works.
    for key in 0..16 {
        assert_eq!(cache.get(&key), Some(key));
    }
}

#[test]
fn custom_hasher_builder_changes_type() {
    let cache: Cache<u64, u64, BuildHasherDefault<DefaultHasher>> = Cache::builder(16)
        .hasher(BuildHasherDefault::<DefaultHasher>::default())
        .build();
    cache.insert(1, 1);
    assert_eq!(cache.get(&1), Some(1));
}

#[test]
fn hot_allocation_is_clamped_and_reported() {
    let cache: Cache<u64, u64> = Cache::builder(16).shards(1).hot_allocation(0.5).build();
    assert!((cache.hot_allocation() - 0.5).abs() < f64::EPSILON);

    let cache: Cache<u64, u64> = Cache::builder(16).hot_allocation(-100.0).build();
    assert_eq!(cache.hot_allocation(), 0.0);

    let cache: Cache<u64, u64> = Cache::builder(16).hot_allocation(100.0).build();
    assert_eq!(cache.hot_allocation(), 1.0);
}

#[test]
fn custom_hasher_collisions_never_return_wrong_values() {
    #[derive(Clone, Default)]
    struct ConstantHasher;

    impl BuildHasher for ConstantHasher {
        type Hasher = Constant;

        fn build_hasher(&self) -> Self::Hasher {
            Constant
        }
    }

    struct Constant;

    impl Hasher for Constant {
        fn finish(&self) -> u64 {
            0
        }

        fn write(&mut self, _bytes: &[u8]) {}
    }

    let cache: Cache<u64, u64, ConstantHasher> = Cache::builder(4).shards(1).hasher(ConstantHasher).build();
    for key in 0..64 {
        cache.insert(key, key + 1);
        assert!(cache.len() <= 4);
    }
    for key in 0..64 {
        if let Some(value) = cache.get(&key) {
            assert_eq!(value, key + 1, "wrong value for key {key}");
        }
    }
    for key in 0..64 {
        if let Some(value) = cache.remove(&key) {
            assert_eq!(value, key + 1);
        }
    }
    assert_eq!(cache.len(), 0);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn remove_expired_resident_entry_returns_none_and_reclaims_it() {
    let cache: Cache<u64, u64> = Cache::new(8);
    cache.insert_with_ttl(1, 7, std::time::Duration::from_nanos(1));
    // Ensure the deadline has passed without using `get` (which would reclaim
    // the entry).
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(cache.remove(&1), None);
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.get(&1), None);
}

#[test]
fn values_do_not_need_to_be_cloneable() {
    struct NotClone(u64);

    let cache: Cache<u64, NotClone> = Cache::new(4);
    cache.insert(1, NotClone(1));
    let removed = cache.remove(&1).unwrap();
    assert_eq!(removed.0, 1);
    cache.insert(2, NotClone(2));
    cache.clear();
    assert!(cache.is_empty());
}

#[test]
fn cache_is_send_sync_clone() {
    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_clone<T: Clone>() {}
    assert_send_sync::<Cache<u64, String>>();
    assert_clone::<Cache<u64, String>>();
}

#[test]
fn clone_shares_storage() {
    let cache: Cache<u64, u64> = Cache::new(8);
    let clone = cache.clone();
    cache.insert(1, 1);
    assert_eq!(clone.get(&1), Some(1));
    clone.insert(2, 2);
    assert_eq!(cache.get(&2), Some(2));
}

#[test]
fn many_keys_remain_correct_with_one_shard() {
    let cache: Cache<u64, u64, RandomState> = Cache::builder(100).shards(1).hasher(RandomState::new()).build();
    for key in 0..100 {
        cache.insert(key, key + 1);
    }
    for key in 0..100 {
        assert_eq!(cache.get(&key), Some(key + 1));
    }
}

#[test]
fn values_are_not_confused_across_keys() {
    let cache: Cache<u64, String> = Cache::new(64);
    for key in 0..64u64 {
        cache.insert(key, format!("value-{key}"));
    }
    for key in 0..64u64 {
        assert_eq!(cache.get(&key), Some(format!("value-{key}")));
    }
}

#[test]
fn clear_expired_on_empty_cache() {
    let cache: Cache<u64, u64> = Cache::new(8);
    assert_eq!(cache.clear_expired(), 0);
    assert_eq!(cache.len(), 0);
}
