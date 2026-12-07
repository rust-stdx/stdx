use std::sync::Arc;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use singleflight::Group;
use tokio::{sync::Barrier, task::JoinSet};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().build().unwrap()
}

/// Runs `callers` concurrent calls for one key and returns the number of
/// results. The leader yields once inside the closure so every other caller
/// has a chance to join the same flight.
async fn fanout(group: Arc<Group<&'static str, u64>>, callers: usize) -> usize {
    let barrier = Arc::new(Barrier::new(callers));
    let mut tasks = JoinSet::new();
    for _ in 0..callers {
        let barrier = barrier.clone();
        let group = group.clone();
        tasks.spawn(async move {
            barrier.wait().await;
            group
                .call_async("hot", || async {
                    tokio::task::yield_now().await;
                    42
                })
                .await
                .val
        });
    }

    let mut seen = 0usize;
    while let Some(result) = tasks.join_next().await {
        assert_eq!(result.unwrap(), 42);
        seen += 1;
    }
    seen
}

async fn distinct_keys(group: Arc<Group<u32, u64>>, keys: u32) -> usize {
    let mut tasks = JoinSet::new();
    for key in 0..keys {
        let group = group.clone();
        tasks.spawn(async move {
            group
                .call_async(key, || async {
                    tokio::task::yield_now().await;
                    42
                })
                .await
                .val
        });
    }

    let mut seen = 0usize;
    while let Some(result) = tasks.join_next().await {
        assert_eq!(result.unwrap(), 42);
        seen += 1;
    }
    seen
}

fn bench_leader(c: &mut Criterion) {
    let rt = runtime();
    let mut group = c.benchmark_group("leader");

    let string_group = Group::<&'static str, u64>::new();
    group.bench_function("u64", |b| {
        b.to_async(&rt)
            .iter(|| async { string_group.call_async("key", || async { 42u64 }).await.val });
    });

    let string_group = Group::<String, String>::new();
    group.bench_function("string", |b| {
        b.to_async(&rt).iter(|| async {
            string_group
                .call_async("key".to_string(), || async { "value".to_string() })
                .await
                .val
        });
    });

    group.finish();
}

fn bench_fanout(c: &mut Criterion) {
    let rt = runtime();
    let mut group = c.benchmark_group("fanout");
    let group_state = Arc::new(Group::<&'static str, u64>::new());

    for callers in [1usize, 10, 100, 1_000] {
        group.throughput(Throughput::Elements(callers as u64));
        group.bench_with_input(BenchmarkId::from_parameter(callers), &callers, |b, &callers| {
            b.to_async(&rt).iter(|| fanout(group_state.clone(), callers));
        });
    }

    group.finish();
}

fn bench_distinct_keys(c: &mut Criterion) {
    let rt = runtime();
    let mut group = c.benchmark_group("distinct_keys");
    let group_state = Arc::new(Group::<u32, u64>::new());

    for keys in [1u32, 64, 256] {
        group.throughput(Throughput::Elements(u64::from(keys)));
        group.bench_with_input(BenchmarkId::from_parameter(keys), &keys, |b, &keys| {
            b.to_async(&rt).iter(|| distinct_keys(group_state.clone(), keys));
        });
    }

    group.finish();
}

fn bench_large_values(c: &mut Criterion) {
    let rt = runtime();
    let mut group = c.benchmark_group("large_value_fanout");
    const VALUE_SIZE: usize = 1024;
    const CALLERS: usize = 100;

    let owned = Arc::new(Group::<&'static str, Vec<u8>>::new());
    group.bench_function("vec", |b| {
        let owned = owned.clone();
        b.to_async(&rt).iter(move || {
            let owned = owned.clone();
            async move {
                let barrier = Arc::new(Barrier::new(CALLERS));
                let mut tasks = JoinSet::new();
                for _ in 0..CALLERS {
                    let barrier = barrier.clone();
                    let owned = owned.clone();
                    tasks.spawn(async move {
                        barrier.wait().await;
                        owned
                            .call_async("hot", || async {
                                let value = vec![0xABu8; VALUE_SIZE];
                                tokio::task::yield_now().await;
                                value
                            })
                            .await
                            .val
                            .len()
                    });
                }
                while let Some(result) = tasks.join_next().await {
                    assert_eq!(result.unwrap(), VALUE_SIZE);
                }
            }
        });
    });

    let shared = Arc::new(Group::<&'static str, Arc<Vec<u8>>>::new());
    group.bench_function("arc", |b| {
        let shared = shared.clone();
        b.to_async(&rt).iter(move || {
            let shared = shared.clone();
            async move {
                let barrier = Arc::new(Barrier::new(CALLERS));
                let mut tasks = JoinSet::new();
                for _ in 0..CALLERS {
                    let barrier = barrier.clone();
                    let shared = shared.clone();
                    tasks.spawn(async move {
                        barrier.wait().await;
                        shared
                            .call_async("hot", || async {
                                let value = Arc::new(vec![0xABu8; VALUE_SIZE]);
                                tokio::task::yield_now().await;
                                value
                            })
                            .await
                            .val
                            .len()
                    });
                }
                while let Some(result) = tasks.join_next().await {
                    assert_eq!(result.unwrap(), VALUE_SIZE);
                }
            }
        });
    });

    group.finish();
}

criterion_group!(benches, bench_leader, bench_fanout, bench_distinct_keys, bench_large_values);
criterion_main!(benches);
