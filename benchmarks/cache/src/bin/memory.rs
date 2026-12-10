//! Heap overhead per resident entry, measured with a counting allocator.
//!
//! Run from `benchmarks/cache`:
//!
//! ```console
//! cargo run --release --bin memory
//! ```
//!
//! Values are `u64`, so the measurement isolates cache metadata and table
//! growth rather than payload size. `alloc_counter` attributes allocations to
//! the calling thread.

use alloc_counter::counters;
use cache::Cache;

const CAPACITIES: &[usize] = &[1_000, 100_000, 1_000_000];

fn our_memory(capacity: usize) -> (i64, i64) {
    let before = counters().live_bytes;
    let cache: Cache<u64, u64> = Cache::new(capacity);
    let empty = counters().live_bytes;
    for key in 0..capacity as u64 {
        cache.insert(key, key);
    }
    let filled = counters().live_bytes;
    drop(cache);
    (empty - before, filled - empty)
}

fn moka_memory(capacity: usize) -> (i64, i64) {
    let before = counters().live_bytes;
    let cache: moka::sync::Cache<u64, u64> = moka::sync::Cache::new(capacity as u64);
    let empty = counters().live_bytes;
    for key in 0..capacity as u64 {
        cache.insert(key, key);
    }
    let filled = counters().live_bytes;
    drop(cache);
    (empty - before, filled - empty)
}

fn main() {
    println!("u64 keys and values; measured live heap bytes on the calling thread");
    println!(
        "{:<18} {:>10} {:>14} {:>14} {:>10}",
        "impl", "capacity", "empty bytes", "resident bytes", "bytes/entry"
    );
    for capacity in CAPACITIES.iter().copied() {
        let (empty, filled) = our_memory(capacity);
        println!(
            "{:<18} {capacity:>10} {empty:>14} {filled:>14} {:>10.1}",
            "stdx-cache",
            filled as f64 / capacity as f64
        );
        let (empty, filled) = moka_memory(capacity);
        println!(
            "{:<18} {capacity:>10} {empty:>14} {filled:>14} {:>10.1}",
            "moka",
            filled as f64 / capacity as f64
        );
    }
}
