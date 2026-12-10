//! Drop, re-entrancy, panic, and poison-recovery tests.

#![cfg(not(target_arch = "wasm32"))]

use std::{
    hash::{Hash, Hasher},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use cache::Cache;

#[derive(Clone)]
struct DropCounter {
    drops: Arc<AtomicUsize>,
}

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

fn counter() -> (DropCounter, Arc<AtomicUsize>) {
    let drops = Arc::new(AtomicUsize::new(0));
    (
        DropCounter {
            drops: Arc::clone(&drops),
        },
        drops,
    )
}

#[test]
fn replacement_drops_the_old_value_exactly_once() {
    let cache: Cache<u64, DropCounter> = Cache::new(8);
    let (first, drops) = counter();
    cache.insert(1, first);
    let (second, _) = counter();
    cache.insert(1, second);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn remove_returns_the_value_without_dropping_it() {
    let cache: Cache<u64, DropCounter> = Cache::new(8);
    let (value, drops) = counter();
    cache.insert(1, value);
    let removed = cache.remove(&1).unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(removed);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn eviction_drops_the_victim_exactly_once() {
    let cache: Cache<u64, DropCounter> = Cache::new(1);
    let (first, first_drops) = counter();
    cache.insert(1, first);
    let (second, second_drops) = counter();
    cache.insert(2, second);
    assert_eq!(first_drops.load(Ordering::SeqCst), 1);
    assert_eq!(second_drops.load(Ordering::SeqCst), 0);
}

#[test]
fn clear_drops_every_value_exactly_once() {
    let cache: Cache<u64, DropCounter> = Cache::new(16);
    let mut drops = Vec::new();
    for key in 0..16 {
        let (value, counter) = counter();
        drops.push(counter);
        cache.insert(key, value);
    }
    cache.clear();
    for counter in drops {
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }
    assert_eq!(cache.len(), 0);
}

#[test]
fn dropping_the_cache_drops_values_exactly_once() {
    let mut drops = Vec::new();
    {
        let cache: Cache<u64, DropCounter> = Cache::new(16);
        for key in 0..16 {
            let (value, counter) = counter();
            drops.push(counter);
            cache.insert(key, value);
        }
    }
    for counter in drops {
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }
}

struct Reentrant {
    cache: Weak<Cache<u64, Reentrant>>,
}

impl Clone for Reentrant {
    fn clone(&self) -> Self {
        Reentrant {
            cache: self.cache.clone(),
        }
    }
}

impl Drop for Reentrant {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.upgrade() {
            // Taking the read lock would deadlock if the value were dropped
            // while the shard write lock was still held.
            let _ = cache.len();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn value_drop_may_reenter_the_cache() {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let cache: Arc<Cache<u64, Reentrant>> = Arc::new(Cache::new(1));
        let weak = Arc::downgrade(&cache);
        cache.insert(
            1,
            Reentrant {
                cache: Weak::clone(&weak),
            },
        );
        // Evicts key 1; its destructor re-enters the cache.
        cache.insert(
            2,
            Reentrant {
                cache: weak,
            },
        );
        sender.send(cache.len()).unwrap();
    });
    let len = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("value drop deadlocked while the shard lock was held");
    assert_eq!(len, 1);
    handle.join().unwrap();
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn clear_value_drop_may_reenter_the_cache() {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let cache: Arc<Cache<u64, Reentrant>> = Arc::new(Cache::new(8));
        let weak = Arc::downgrade(&cache);
        for key in 0..8 {
            cache.insert(
                key,
                Reentrant {
                    cache: weak.clone(),
                },
            );
        }
        cache.clear();
        sender.send(cache.len()).unwrap();
    });
    let len = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("value drop deadlocked during clear");
    assert_eq!(len, 0);
    handle.join().unwrap();
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn expired_get_value_drop_may_reenter_the_cache() {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let cache: Arc<Cache<u64, Reentrant>> = Arc::new(Cache::new(8));
        let weak = Arc::downgrade(&cache);
        cache.insert_with_ttl(
            1,
            Reentrant {
                cache: weak,
            },
            Duration::from_nanos(1),
        );
        thread::sleep(Duration::from_millis(5));
        // `get` reclaims the expired entry and drops its value.
        assert!(cache.get(&1).is_none());
        sender.send(cache.len()).unwrap();
    });
    let len = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("value drop deadlocked while get reclaimed an expired entry");
    assert_eq!(len, 0);
    handle.join().unwrap();
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn clear_expired_value_drop_may_reenter_the_cache() {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let cache: Arc<Cache<u64, Reentrant>> = Arc::new(Cache::new(8));
        let weak = Arc::downgrade(&cache);
        for key in 0..8 {
            cache.insert_with_ttl(
                key,
                Reentrant {
                    cache: weak.clone(),
                },
                Duration::from_nanos(1),
            );
        }
        thread::sleep(Duration::from_millis(5));
        let removed = cache.clear_expired();
        sender.send((removed, cache.len())).unwrap();
    });
    let (removed, len) = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("value drop deadlocked during clear_expired");
    assert_eq!(removed, 8);
    assert_eq!(len, 0);
    handle.join().unwrap();
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_clone_does_not_corrupt_the_cache() {
    struct PanicClone {
        value: u64,
        panic: Arc<AtomicBool>,
    }

    impl Clone for PanicClone {
        fn clone(&self) -> Self {
            if self.panic.load(Ordering::SeqCst) {
                panic!("intentional clone panic");
            }
            PanicClone {
                value: self.value,
                panic: Arc::clone(&self.panic),
            }
        }
    }

    let panic = Arc::new(AtomicBool::new(false));
    let cache: Cache<u64, PanicClone> = Cache::new(8);
    cache.insert(
        1,
        PanicClone {
            value: 1,
            panic: Arc::clone(&panic),
        },
    );
    panic.store(true, Ordering::SeqCst);
    let result = catch_unwind(AssertUnwindSafe(|| {
        let _ = cache.get(&1);
    }));
    assert!(result.is_err());
    panic.store(false, Ordering::SeqCst);
    assert_eq!(cache.get(&1).unwrap().value, 1);
    cache.insert(
        2,
        PanicClone {
            value: 2,
            panic: Arc::clone(&panic),
        },
    );
    assert!(cache.len() <= 8);
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_value_drop_does_not_poison_the_cache() {
    struct PanicOnDrop(bool);

    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            if self.0 {
                panic!("intentional drop panic");
            }
        }
    }

    let cache: Cache<u64, PanicOnDrop> = Cache::new(1);
    cache.insert(1, PanicOnDrop(true));
    let result = catch_unwind(AssertUnwindSafe(|| {
        cache.insert(2, PanicOnDrop(false));
    }));
    assert!(result.is_err());
    assert!(cache.len() <= 1);
    cache.insert(3, PanicOnDrop(false));
    assert_eq!(cache.len(), 1);
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_hash_does_not_poison_the_cache() {
    struct PanicKey {
        value: u64,
        panic: Arc<AtomicBool>,
    }

    impl Hash for PanicKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            if self.panic.load(Ordering::SeqCst) {
                panic!("intentional hash panic");
            }
            self.value.hash(state);
        }
    }

    impl PartialEq for PanicKey {
        fn eq(&self, other: &Self) -> bool {
            self.value == other.value
        }
    }

    impl Eq for PanicKey {}

    let panic = Arc::new(AtomicBool::new(false));
    let cache: Cache<PanicKey, u64> = Cache::new(8);
    cache.insert(
        PanicKey {
            value: 1,
            panic: Arc::clone(&panic),
        },
        1,
    );

    panic.store(true, Ordering::SeqCst);
    let result = catch_unwind(AssertUnwindSafe(|| {
        let _ = cache.get(&PanicKey {
            value: 1,
            panic: Arc::clone(&panic),
        });
    }));
    assert!(result.is_err());

    panic.store(false, Ordering::SeqCst);
    assert_eq!(
        cache.get(&PanicKey {
            value: 1,
            panic: Arc::clone(&panic),
        }),
        Some(1)
    );
    cache.insert(
        PanicKey {
            value: 2,
            panic: Arc::clone(&panic),
        },
        2,
    );
    assert!(cache.len() <= 8);
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_eq_while_holding_the_write_lock_is_recovered() {
    struct PanicEqKey {
        value: u64,
        panic: Arc<AtomicBool>,
    }

    impl Hash for PanicEqKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.value.hash(state);
        }
    }

    impl PartialEq for PanicEqKey {
        fn eq(&self, other: &Self) -> bool {
            if self.panic.load(Ordering::SeqCst) {
                panic!("intentional eq panic");
            }
            self.value == other.value
        }
    }

    impl Eq for PanicEqKey {}

    let panic = Arc::new(AtomicBool::new(false));
    let cache: Cache<PanicEqKey, u64> = Cache::new(8);
    cache.insert(
        PanicEqKey {
            value: 1,
            panic: Arc::clone(&panic),
        },
        1,
    );

    panic.store(true, Ordering::SeqCst);
    let result = catch_unwind(AssertUnwindSafe(|| {
        cache.insert(
            PanicEqKey {
                value: 1,
                panic: Arc::clone(&panic),
            },
            2,
        );
    }));
    assert!(result.is_err());

    // The write lock was poisoned and recovered; the cache must still work.
    panic.store(false, Ordering::SeqCst);
    cache.insert(
        PanicEqKey {
            value: 2,
            panic: Arc::clone(&panic),
        },
        2,
    );
    assert!(cache.len() <= 8);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn remove_expired_drops_value_exactly_once() {
    let cache: Cache<u64, DropCounter> = Cache::new(8);
    let (value, drops) = counter();
    cache.insert_with_ttl(1, value, Duration::from_nanos(1));
    thread::sleep(Duration::from_millis(5));
    assert!(cache.remove(&1).is_none());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(cache.len(), 0);
}

#[derive(Debug)]
struct DropKey {
    value: u64,
    drops: Arc<AtomicUsize>,
}

impl Drop for DropKey {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl Hash for DropKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.value.hash(state);
    }
}

impl PartialEq for DropKey {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl Eq for DropKey {}

impl std::borrow::Borrow<u64> for DropKey {
    fn borrow(&self) -> &u64 {
        &self.value
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn remove_expired_drops_stored_key_exactly_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let cache: Cache<DropKey, u64> = Cache::new(8);
    cache.insert_with_ttl(
        DropKey {
            value: 1,
            drops: Arc::clone(&drops),
        },
        1,
        Duration::from_nanos(1),
    );
    thread::sleep(Duration::from_millis(5));
    assert_eq!(cache.remove(&1u64), None);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn remove_expired_value_drop_may_reenter_the_cache() {
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let cache: Arc<Cache<u64, Reentrant>> = Arc::new(Cache::new(8));
        let weak = Arc::downgrade(&cache);
        cache.insert_with_ttl(
            1,
            Reentrant {
                cache: weak,
            },
            Duration::from_nanos(1),
        );
        thread::sleep(Duration::from_millis(5));
        assert!(cache.remove(&1).is_none());
        sender.send(cache.len()).unwrap();
    });
    let len = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("value drop deadlocked while remove reclaimed an expired entry");
    assert_eq!(len, 0);
    handle.join().unwrap();
}

#[test]
fn clear_drops_every_key_exactly_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let cache: Cache<DropKey, u64> = Cache::new(16);
    for value in 0..16 {
        cache.insert(
            DropKey {
                value,
                drops: Arc::clone(&drops),
            },
            value,
        );
    }
    cache.clear();
    assert_eq!(drops.load(Ordering::SeqCst), 16);
}

#[test]
fn dropping_the_cache_drops_keys_exactly_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    {
        let cache: Cache<DropKey, u64> = Cache::new(16);
        for value in 0..16 {
            cache.insert(
                DropKey {
                    value,
                    drops: Arc::clone(&drops),
                },
                value,
            );
        }
    }
    assert_eq!(drops.load(Ordering::SeqCst), 16);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn clear_expired_drops_keys_and_values_exactly_once() {
    let key_drops = Arc::new(AtomicUsize::new(0));
    let value_drops = Arc::new(AtomicUsize::new(0));
    let cache: Cache<DropKey, DropCounter> = Cache::new(16);
    for value in 0..16 {
        cache.insert_with_ttl(
            DropKey {
                value,
                drops: Arc::clone(&key_drops),
            },
            DropCounter {
                drops: Arc::clone(&value_drops),
            },
            Duration::from_nanos(1),
        );
    }
    thread::sleep(Duration::from_millis(5));
    assert_eq!(cache.clear_expired(), 16);
    assert_eq!(key_drops.load(Ordering::SeqCst), 16);
    assert_eq!(value_drops.load(Ordering::SeqCst), 16);
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_hash_during_insert_is_recovered() {
    struct PanicKey {
        value: u64,
        panic: Arc<AtomicBool>,
    }

    impl Hash for PanicKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            if self.panic.load(Ordering::SeqCst) {
                panic!("intentional hash panic");
            }
            self.value.hash(state);
        }
    }

    impl PartialEq for PanicKey {
        fn eq(&self, other: &Self) -> bool {
            self.value == other.value
        }
    }

    impl Eq for PanicKey {}

    let panic = Arc::new(AtomicBool::new(false));
    let cache: Cache<PanicKey, u64> = Cache::new(8);
    cache.insert(
        PanicKey {
            value: 1,
            panic: Arc::clone(&panic),
        },
        1,
    );
    panic.store(true, Ordering::SeqCst);
    let result = catch_unwind(AssertUnwindSafe(|| {
        cache.insert(
            PanicKey {
                value: 2,
                panic: Arc::clone(&panic),
            },
            2,
        );
    }));
    assert!(result.is_err());
    panic.store(false, Ordering::SeqCst);
    cache.insert(
        PanicKey {
            value: 2,
            panic: Arc::clone(&panic),
        },
        2,
    );
    assert!(cache.len() <= 8);
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_eq_during_get_and_remove_is_recovered() {
    struct PanicEqKey {
        value: u64,
        panic: Arc<AtomicBool>,
    }

    impl Hash for PanicEqKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.value.hash(state);
        }
    }

    impl PartialEq for PanicEqKey {
        fn eq(&self, other: &Self) -> bool {
            if self.panic.load(Ordering::SeqCst) {
                panic!("intentional eq panic");
            }
            self.value == other.value
        }
    }

    impl Eq for PanicEqKey {}

    let panic = Arc::new(AtomicBool::new(false));
    let cache: Cache<PanicEqKey, u64> = Cache::new(8);
    cache.insert(
        PanicEqKey {
            value: 1,
            panic: Arc::clone(&panic),
        },
        1,
    );

    panic.store(true, Ordering::SeqCst);
    let result = catch_unwind(AssertUnwindSafe(|| {
        let _ = cache.get(&PanicEqKey {
            value: 1,
            panic: Arc::clone(&panic),
        });
    }));
    assert!(result.is_err());
    let result = catch_unwind(AssertUnwindSafe(|| {
        let _ = cache.remove(&PanicEqKey {
            value: 1,
            panic: Arc::clone(&panic),
        });
    }));
    assert!(result.is_err());

    panic.store(false, Ordering::SeqCst);
    assert_eq!(
        cache.get(&PanicEqKey {
            value: 1,
            panic: Arc::clone(&panic),
        }),
        Some(1)
    );
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_value_drop_during_clear_is_recovered() {
    struct PanicOnDrop(bool);

    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            if self.0 {
                panic!("intentional drop panic");
            }
        }
    }

    let cache: Cache<u64, PanicOnDrop> = Cache::new(4);
    cache.insert(1, PanicOnDrop(true));
    let result = catch_unwind(AssertUnwindSafe(|| cache.clear()));
    assert!(result.is_err());
    assert_eq!(cache.len(), 0);
    cache.insert(2, PanicOnDrop(false));
    assert_eq!(cache.len(), 1);
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_key_drop_during_remove_is_recovered() {
    struct PanicKey {
        value: u64,
        panic: bool,
    }

    impl Drop for PanicKey {
        fn drop(&mut self) {
            if self.panic {
                panic!("intentional key drop panic");
            }
        }
    }

    impl Hash for PanicKey {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.value.hash(state);
        }
    }

    impl PartialEq for PanicKey {
        fn eq(&self, other: &Self) -> bool {
            self.value == other.value
        }
    }

    impl Eq for PanicKey {}

    let cache: Cache<PanicKey, u64> = Cache::new(4);
    cache.insert(
        PanicKey {
            value: 1,
            panic: true,
        },
        1,
    );
    let result = catch_unwind(AssertUnwindSafe(|| {
        let _ = cache.remove(&PanicKey {
            value: 1,
            panic: false,
        });
    }));
    assert!(result.is_err());
    assert_eq!(cache.len(), 0);
    cache.insert(
        PanicKey {
            value: 2,
            panic: false,
        },
        2,
    );
    assert_eq!(cache.len(), 1);
}
