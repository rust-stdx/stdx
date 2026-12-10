//! Criterion microbenchmarks for `cache` against moka.

use std::{hint::black_box, time::Duration};

use cache::Cache;
use criterion::{Criterion, criterion_group, criterion_main};

const CAPACITY: usize = 10_000;
const KEY: u64 = 4_242;

fn prefill_ours(cache: &Cache<u64, u64>) {
    for key in 0..CAPACITY as u64 {
        cache.insert(key, key);
    }
}

fn prefill_moka(cache: &moka::sync::Cache<u64, u64>) {
    for key in 0..CAPACITY as u64 {
        cache.insert(key, key);
    }
}

fn prefill_ours_ttl(cache: &Cache<u64, u64>) {
    for key in 0..CAPACITY as u64 {
        cache.insert_with_ttl(key, key, Duration::from_secs(3600));
    }
}

fn bench_get_hit(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    let moka: moka::sync::Cache<u64, u64> = moka::sync::Cache::new(CAPACITY as u64);
    prefill_ours(&ours);
    prefill_moka(&moka);
    assert!(ours.get(&KEY).is_some(), "stdx cache setup did not admit the key");
    assert!(moka.get(&KEY).is_some(), "moka setup did not admit the key");

    let mut group = c.benchmark_group("get_hit");
    group.bench_function("stdx-cache", |b| {
        b.iter(|| black_box(ours.get(black_box(&KEY))));
    });
    group.bench_function("moka", |b| {
        b.iter(|| black_box(moka.get(black_box(&KEY))));
    });
    group.finish();
}

fn bench_get_miss(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    let moka: moka::sync::Cache<u64, u64> = moka::sync::Cache::new(CAPACITY as u64);
    prefill_ours(&ours);
    prefill_moka(&moka);

    let mut group = c.benchmark_group("get_miss");
    group.bench_function("stdx-cache", |b| {
        b.iter(|| black_box(ours.get(black_box(&u64::MAX))));
    });
    group.bench_function("moka", |b| {
        b.iter(|| black_box(moka.get(black_box(&u64::MAX))));
    });
    group.finish();
}

fn bench_insert_replace(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    let moka: moka::sync::Cache<u64, u64> = moka::sync::Cache::new(CAPACITY as u64);
    prefill_ours(&ours);
    prefill_moka(&moka);

    let mut group = c.benchmark_group("insert_replace");
    group.bench_function("stdx-cache", |b| {
        let mut value = 0u64;
        b.iter(|| {
            value = value.wrapping_add(1);
            ours.insert(black_box(KEY), black_box(value));
        });
    });
    group.bench_function("moka", |b| {
        let mut value = 0u64;
        b.iter(|| {
            value = value.wrapping_add(1);
            moka.insert(black_box(KEY), black_box(value));
        });
    });
    group.finish();
}

fn bench_insert_churn(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    let moka: moka::sync::Cache<u64, u64> = moka::sync::Cache::new(CAPACITY as u64);
    prefill_ours(&ours);
    prefill_moka(&moka);

    let mut group = c.benchmark_group("insert_churn");
    group.bench_function("stdx-cache", |b| {
        let mut key = CAPACITY as u64;
        b.iter(|| {
            key = key.wrapping_add(1);
            ours.insert(black_box(key), black_box(key));
        });
    });
    group.bench_function("moka", |b| {
        let mut key = CAPACITY as u64;
        b.iter(|| {
            key = key.wrapping_add(1);
            moka.insert(black_box(key), black_box(key));
        });
    });
    group.finish();
}

fn bench_insert_replace_ttl(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    let moka: moka::sync::Cache<u64, u64> = moka::sync::Cache::builder()
        .max_capacity(CAPACITY as u64)
        .time_to_live(Duration::from_secs(3600))
        .build();
    prefill_ours_ttl(&ours);
    prefill_moka(&moka);

    let mut group = c.benchmark_group("insert_replace_ttl");
    group.bench_function("stdx-cache", |b| {
        let mut value = 0u64;
        b.iter(|| {
            value = value.wrapping_add(1);
            ours.insert_with_ttl(black_box(KEY), black_box(value), Duration::from_secs(3600));
        });
    });
    group.bench_function("moka", |b| {
        let mut value = 0u64;
        b.iter(|| {
            value = value.wrapping_add(1);
            moka.insert(black_box(KEY), black_box(value));
        });
    });
    group.finish();
}

fn bench_contains(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    let moka: moka::sync::Cache<u64, u64> = moka::sync::Cache::new(CAPACITY as u64);
    prefill_ours(&ours);
    prefill_moka(&moka);

    let mut group = c.benchmark_group("contains");
    group.bench_function("stdx-cache", |b| {
        b.iter(|| black_box(ours.contains(black_box(&KEY))));
    });
    group.bench_function("moka", |b| {
        b.iter(|| black_box(moka.contains_key(black_box(&KEY))));
    });
    group.finish();
}

fn bench_try_get_hit(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    prefill_ours(&ours);
    assert!(ours.get(&KEY).is_some(), "stdx cache setup did not admit the key");

    let mut group = c.benchmark_group("try_get_hit");
    group.bench_function("stdx-cache", |b| {
        b.iter(|| black_box(ours.try_get(black_box(&KEY))));
    });
    group.finish();
}

fn bench_mixed(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    let moka: moka::sync::Cache<u64, u64> = moka::sync::Cache::new(CAPACITY as u64);
    prefill_ours(&ours);
    prefill_moka(&moka);

    let mut group = c.benchmark_group("mixed_90_10");
    group.bench_function("stdx-cache", |b| {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut key = 0u64;
        b.iter(|| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            if state.is_multiple_of(10) {
                key = key.wrapping_add(1);
                ours.insert(black_box(CAPACITY as u64 + key), black_box(key));
            } else {
                let _ = black_box(ours.get(black_box(&(state % CAPACITY as u64))));
            }
        });
    });
    group.bench_function("moka", |b| {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut key = 0u64;
        b.iter(|| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            if state.is_multiple_of(10) {
                key = key.wrapping_add(1);
                moka.insert(black_box(CAPACITY as u64 + key), black_box(key));
            } else {
                let _ = black_box(moka.get(black_box(&(state % CAPACITY as u64))));
            }
        });
    });
    group.finish();
}

fn bench_ttl(c: &mut Criterion) {
    let ours: Cache<u64, u64> = Cache::builder(CAPACITY).shards(1).build();
    let moka: moka::sync::Cache<u64, u64> = moka::sync::Cache::builder()
        .max_capacity(CAPACITY as u64)
        .time_to_live(Duration::from_secs(3600))
        .build();
    prefill_ours_ttl(&ours);
    prefill_moka(&moka);
    assert!(ours.get(&KEY).is_some(), "stdx TTL setup did not admit the key");
    assert!(moka.get(&KEY).is_some(), "moka TTL setup did not admit the key");

    let mut group = c.benchmark_group("ttl_get_hit");
    group.bench_function("stdx-cache", |b| {
        b.iter(|| black_box(ours.get(black_box(&KEY))));
    });
    group.bench_function("moka", |b| {
        b.iter(|| black_box(moka.get(black_box(&KEY))));
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_get_hit,
    bench_get_miss,
    bench_insert_replace,
    bench_insert_churn,
    bench_insert_replace_ttl,
    bench_contains,
    bench_try_get_hit,
    bench_mixed,
    bench_ttl
);
criterion_main!(benches);
