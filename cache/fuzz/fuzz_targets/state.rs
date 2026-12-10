//! Fuzz the cache state machine and its internal invariants.

#![no_main]

use std::time::{Duration, Instant};

use cache::Cache;
use libfuzzer_sys::fuzz_target;

fn byte(data: &[u8], index: &mut usize) -> u8 {
    let Some(value) = data.get(*index) else {
        return 0;
    };
    *index += 1;
    *value
}

fn word(data: &[u8], index: &mut usize) -> u64 {
    let mut value = 0u64;
    for _ in 0..8 {
        value = (value << 8) | u64::from(byte(data, index));
    }
    value
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 3 {
        return;
    }
    let mut index = 0usize;
    let capacity = usize::from(byte(data, &mut index) % 64);
    let shards = usize::from(byte(data, &mut index) % 4) + 1;
    let hot_selector = byte(data, &mut index) % 5;
    let hot_allocation = match hot_selector {
        0 => 0.0,
        1 => 0.5,
        2 => 0.85,
        3 => 0.9,
        _ => 1.0,
    };

    let cache: Cache<u32, u64> = Cache::builder(capacity)
        .shards(shards)
        .hot_allocation(hot_allocation)
        .build();

    for _ in 0..256 {
        let op = byte(data, &mut index);
        let key = u32::from(byte(data, &mut index)) % 48;
        match op % 11 {
            0..=2 => {
                let value = word(data, &mut index);
                cache.insert(key, value);
            }
            3 => {
                let value = word(data, &mut index);
                let ttl = match byte(data, &mut index) % 5 {
                    0 => Duration::ZERO,
                    1 => Duration::from_nanos(1),
                    2 => Duration::from_millis(1),
                    3 => Duration::from_secs(3600),
                    _ => Duration::MAX,
                };
                cache.insert_with_ttl(key, value, ttl);
            }
            4 => {
                let value = word(data, &mut index);
                let now = Instant::now();
                let deadline = match byte(data, &mut index) % 4 {
                    0 => now.checked_sub(Duration::from_nanos(1)),
                    1 => now.checked_add(Duration::from_nanos(1)),
                    2 => now.checked_add(Duration::from_secs(3600)),
                    _ => None,
                };
                cache.insert_at_for_fuzzing(key, value, deadline);
            }
            5 | 6 => {
                let _ = cache.get(&key);
            }
            7 => {
                let _ = cache.remove(&key);
            }
            8 => {
                let _ = cache.contains(&key);
                let _ = cache.try_get(&key);
            }
            9 => {
                let _ = cache.get(&key);
                let _ = cache.try_get(&key);
            }
            _ => match byte(data, &mut index) % 7 {
                0 => cache.clear(),
                1 => {
                    let _ = cache.clear_expired();
                }
                2 => {
                    let _ = cache.len();
                    let _ = cache.is_empty();
                }
                3 => {
                    let _ = cache.capacity();
                    let _ = cache.hot_allocation();
                }
                _ => {
                    let _ = cache.clear_expired();
                }
            },
        }
        if let Err(error) = cache.validate() {
            panic!("cache invariant failed: {error}");
        }
    }
});
