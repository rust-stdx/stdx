//! Tests for `contains` and `try_get`.

use std::hash::{Hash, Hasher};

use cache::{Cache, TryGetError};

#[test]
fn contains_live_absent_and_borrowed_keys() {
    let cache: Cache<String, u64> = Cache::with_shards(8, 1);
    cache.insert("hello".to_owned(), 1);
    assert!(cache.contains("hello"));
    assert!(!cache.contains("missing"));
    assert_eq!(cache.get("hello"), Some(1));
    assert!(cache.contains("hello"));
}

#[test]
fn contains_does_not_require_clone() {
    struct NotClone;

    let cache: Cache<u64, NotClone> = Cache::with_shards(8, 1);
    cache.insert(1, NotClone);
    assert!(cache.contains(&1));
    assert!(!cache.contains(&2));
}

#[test]
fn contains_does_not_record_a_hit() {
    // Capacity 2 with a 50% hot allocation: one hot slot and one cold slot.
    let cache: Cache<u64, u64> = Cache::builder(2).shards(1).hot_allocation(0.5).build();
    cache.insert(1, 1); // hot
    cache.insert(2, 2); // cold
    assert!(cache.contains(&2));
    // If `contains` recorded a hit, 2 would be promoted and 1 evicted.
    cache.insert(3, 3);
    assert_eq!(cache.get(&1), Some(1));
    assert_eq!(cache.get(&2), None);
    assert_eq!(cache.get(&3), Some(3));
}

#[test]
fn try_get_hit_miss_and_borrowed_keys() {
    let cache: Cache<String, u64> = Cache::with_shards(8, 1);
    cache.insert("hello".to_owned(), 1);
    assert_eq!(cache.try_get("hello"), Ok(Some(1)));
    assert_eq!(cache.try_get("missing"), Ok(None));
}

#[test]
fn try_get_capacity_zero_does_not_hash() {
    struct PanicKey;

    impl Hash for PanicKey {
        fn hash<H: Hasher>(&self, _state: &mut H) {
            panic!("Hash must not run for a zero-capacity cache");
        }
    }

    impl PartialEq for PanicKey {
        fn eq(&self, _other: &Self) -> bool {
            true
        }
    }

    impl Eq for PanicKey {}

    let cache: Cache<PanicKey, u64> = Cache::new(0);
    cache.insert(PanicKey, 1);
    cache.insert_with_ttl(PanicKey, 2, std::time::Duration::from_secs(1));
    assert_eq!(cache.try_get(&PanicKey), Ok(None));
    assert!(!cache.contains(&PanicKey));
    assert_eq!(cache.get(&PanicKey), None);
    assert_eq!(cache.remove(&PanicKey), None);
    assert_eq!(cache.clear_expired(), 0);
    cache.clear();
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn contains_and_try_get_treat_expired_entries_as_absent() {
    use std::{thread, time::Duration};

    let cache: Cache<u64, u64> = Cache::with_shards(8, 1);
    cache.insert_with_ttl(1, 1, Duration::from_nanos(1));
    thread::sleep(Duration::from_millis(5));

    assert!(!cache.contains(&1));
    assert_eq!(cache.try_get(&1), Ok(None));
    // Neither read method reclaims the entry.
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.get(&1), None);
    assert_eq!(cache.len(), 0);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn try_get_returns_locked_without_waiting_for_a_writer() {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    struct BlockingKey {
        value: u64,
        block: Arc<AtomicBool>,
        started: Arc<Mutex<Option<mpsc::Sender<()>>>>,
    }

    impl Hash for BlockingKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.value.hash(state);
        }
    }

    impl PartialEq for BlockingKey {
        fn eq(&self, other: &Self) -> bool {
            if self.block.load(Ordering::SeqCst) {
                if let Some(sender) = self.started.lock().unwrap().take() {
                    let _ = sender.send(());
                }
                thread::sleep(Duration::from_millis(100));
            }
            self.value == other.value
        }
    }

    impl Eq for BlockingKey {}

    let block = Arc::new(AtomicBool::new(true));
    let (sender, receiver) = mpsc::channel();
    let started = Arc::new(Mutex::new(Some(sender)));
    let cache: Arc<Cache<BlockingKey, u64>> = Arc::new(Cache::with_shards(8, 1));

    cache.insert(
        BlockingKey {
            value: 1,
            block: Arc::clone(&block),
            started: Arc::clone(&started),
        },
        1,
    );

    let writer = {
        let cache = Arc::clone(&cache);
        let started = Arc::clone(&started);
        thread::spawn(move || {
            cache.insert(
                BlockingKey {
                    value: 1,
                    block: Arc::new(AtomicBool::new(false)),
                    started,
                },
                2,
            );
        })
    };

    receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("writer did not acquire the shard lock");

    // The writer holds the shard write lock while the stored key's `Eq` runs.
    let query = BlockingKey {
        value: 1,
        block: Arc::new(AtomicBool::new(false)),
        started: Arc::clone(&started),
    };
    assert_eq!(cache.try_get(&query), Err(TryGetError));

    block.store(false, Ordering::SeqCst);
    writer.join().unwrap();
    assert_eq!(cache.try_get(&query), Ok(Some(2)));
}

#[test]
fn try_get_error_is_displayable_and_an_error() {
    let error = TryGetError;
    assert!(error.to_string().contains("locked"));
    let _: &dyn std::error::Error = &error;
}

#[test]
fn try_get_records_a_hit() {
    // Capacity 2 with a 50% hot allocation: one hot slot and one cold slot.
    let cache: Cache<u64, u64> = Cache::builder(2).shards(1).hot_allocation(0.5).build();
    cache.insert(1, 1); // hot
    cache.insert(2, 2); // cold
    assert_eq!(cache.try_get(&2), Ok(Some(2)));
    // The hit on 2 should give it a second chance; 1 is evicted instead.
    cache.insert(3, 3);
    assert_eq!(cache.get(&1), None);
    assert_eq!(cache.get(&2), Some(2));
    assert_eq!(cache.get(&3), Some(3));
}
