//! Insert tail-latency under read-heavy contention.
//!
//! Run from `benchmarks/cache`:
//!
//! ```console
//! cargo run --release --bin tail
//! ```
//!
//! The writer inserts new keys, forcing evictions while eight reader threads
//! hammer resident keys. This exercises the CLOCK hand's worst case: many
//! referenced hot entries before a victim is found.

use std::{
    hint::black_box,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use cache::Cache;

const CAPACITY: usize = 100_000;
const READERS: usize = 8;
const DURATION: Duration = Duration::from_secs(5);

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn our_latencies(shards: usize) -> Vec<u64> {
    let cache: Arc<Cache<u64, u64>> = Arc::new(Cache::builder(CAPACITY).shards(shards).build());
    for key in 0..CAPACITY as u64 {
        cache.insert(key, key);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(READERS + 2));
    thread::scope(|scope| {
        for reader in 0..READERS {
            let cache = Arc::clone(&cache);
            let stop = Arc::clone(&stop);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ ((reader as u64) << 32);
                barrier.wait();
                while !stop.load(Ordering::Relaxed) {
                    let key = next(&mut state) % CAPACITY as u64;
                    let _ = black_box(cache.get(black_box(&key)));
                }
            });
        }

        let writer = {
            let cache = Arc::clone(&cache);
            let stop = Arc::clone(&stop);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                let mut latencies = Vec::with_capacity(1 << 20);
                let mut key = CAPACITY as u64;
                barrier.wait();
                while !stop.load(Ordering::Relaxed) {
                    key = key.wrapping_add(1);
                    let start = Instant::now();
                    cache.insert(key, key);
                    latencies.push(start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64);
                }
                latencies
            })
        };

        barrier.wait();
        thread::sleep(DURATION);
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap()
    })
}

fn moka_latencies() -> Vec<u64> {
    let cache: Arc<moka::sync::Cache<u64, u64>> = Arc::new(moka::sync::Cache::new(CAPACITY as u64));
    for key in 0..CAPACITY as u64 {
        cache.insert(key, key);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(READERS + 2));
    thread::scope(|scope| {
        for reader in 0..READERS {
            let cache = Arc::clone(&cache);
            let stop = Arc::clone(&stop);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ ((reader as u64) << 32);
                barrier.wait();
                while !stop.load(Ordering::Relaxed) {
                    let key = next(&mut state) % CAPACITY as u64;
                    let _ = black_box(cache.get(black_box(&key)));
                }
            });
        }

        let writer = {
            let cache = Arc::clone(&cache);
            let stop = Arc::clone(&stop);
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                let mut latencies = Vec::with_capacity(1 << 20);
                let mut key = CAPACITY as u64;
                barrier.wait();
                while !stop.load(Ordering::Relaxed) {
                    key = key.wrapping_add(1);
                    let start = Instant::now();
                    cache.insert(key, key);
                    latencies.push(start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64);
                }
                latencies
            })
        };

        barrier.wait();
        thread::sleep(DURATION);
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap()
    })
}

fn percentile(sorted: &[u64], numerator: usize, denominator: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = (sorted.len() - 1) * numerator / denominator;
    sorted[index]
}

fn report(label: &str, mut latencies: Vec<u64>) {
    latencies.sort_unstable();
    println!(
        "{label:<18} {:>10} {:>10.1} {:>10.1} {:>10.1} {:>10.1}",
        latencies.len(),
        percentile(&latencies, 50, 100) as f64 / 1000.0,
        percentile(&latencies, 99, 100) as f64 / 1000.0,
        percentile(&latencies, 999, 1000) as f64 / 1000.0,
        percentile(&latencies, 100, 100) as f64 / 1000.0,
    );
}

fn main() {
    println!("{READERS} reader threads, {DURATION:?}, capacity {CAPACITY}; insert latency in microseconds");
    println!(
        "{:<18} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "impl", "samples", "p50", "p99", "p999", "max"
    );
    for shards in [1, 4, 8, 16] {
        let label = format!("stdx shards={shards}");
        report(&label, our_latencies(shards));
    }
    report("moka", moka_latencies());
}
