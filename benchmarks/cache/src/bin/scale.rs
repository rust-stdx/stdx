//! Multi-thread throughput for `cache` and moka.
//!
//! Run from `benchmarks/cache`:
//!
//! ```console
//! cargo run --release --bin scale
//! ```

use std::{
    hint::black_box,
    sync::{Arc, Barrier},
    thread,
    time::Instant,
};

use cache::Cache;

const CAPACITY: usize = 100_000;
const TOTAL_OPS: usize = 4_000_000;

fn key_for(mut state: u64) -> u64 {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    state % CAPACITY as u64
}

fn bench_ours(threads: usize, mixed: bool) -> f64 {
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::new(CAPACITY));
    for key in 0..CAPACITY as u64 {
        cache.insert(key, key);
    }
    let barrier = Arc::new(Barrier::new(threads));
    let per_thread = TOTAL_OPS / threads;
    let start = Instant::now();
    thread::scope(|scope| {
        for thread_index in 0..threads {
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ (thread_index as u64) << 32;
                let mut churn = CAPACITY as u64;
                barrier.wait();
                for index in 0..per_thread {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    if mixed && index.is_multiple_of(10) {
                        churn += 1;
                        cache.insert(CAPACITY as u64 + churn, churn);
                    } else {
                        let _ = black_box(cache.get(black_box(&key_for(state))));
                    }
                }
            });
        }
    });
    TOTAL_OPS as f64 / start.elapsed().as_secs_f64() / 1e6
}

fn bench_moka(threads: usize, mixed: bool) -> f64 {
    let cache: Arc<moka::sync::Cache<u64, u64>> = Arc::new(moka::sync::Cache::new(CAPACITY as u64));
    for key in 0..CAPACITY as u64 {
        cache.insert(key, key);
    }
    let barrier = Arc::new(Barrier::new(threads));
    let per_thread = TOTAL_OPS / threads;
    let start = Instant::now();
    thread::scope(|scope| {
        for thread_index in 0..threads {
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ (thread_index as u64) << 32;
                let mut churn = CAPACITY as u64;
                barrier.wait();
                for index in 0..per_thread {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    if mixed && index.is_multiple_of(10) {
                        churn += 1;
                        cache.insert(CAPACITY as u64 + churn, churn);
                    } else {
                        let _ = black_box(cache.get(black_box(&key_for(state))));
                    }
                }
            });
        }
    });
    TOTAL_OPS as f64 / start.elapsed().as_secs_f64() / 1e6
}

fn main() {
    println!("{TOTAL_OPS} operations per run, capacity {CAPACITY}");
    println!("{:<8} {:>6} {:>12} {:>12}", "workload", "threads", "stdx Mops/s", "moka Mops/s");
    for mixed in [false, true] {
        let name = if mixed { "90/10" } else { "read" };
        for threads in [1, 2, 4, 8, 16] {
            let ours = bench_ours(threads, mixed);
            let moka = bench_moka(threads, mixed);
            println!("{name:<8} {threads:>6} {ours:>12.2} {moka:>12.2}");
        }
    }
}
