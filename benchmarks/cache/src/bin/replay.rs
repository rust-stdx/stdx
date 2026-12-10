//! Replay synthetic or ARC-format traces through `cache` and moka.
//!
//! Run from `benchmarks/cache`:
//!
//! ```console
//! cargo run --release --bin replay
//! cargo run --release --bin replay -- --trace /tmp/S3.lis --capacities 100000,400000,800000
//! cargo run --release --bin replay -- --trace /tmp/DS1.lis --limit 10000000 --capacities 1000000,4000000
//! ```
//!
//! ARC/LIRS trace files contain one request per line. ARC lines are
//! `start count ignored request_number`; the range `start..start+count` is
//! expanded exactly like mokabench. LIRS-style files contain a single key per
//! line. Blank and `*` lines are ignored.
//!
//! Synthetic traces are used when `--trace` is not provided. The default cache
//! shard count is one so the comparison measures the eviction policy rather
//! than the per-shard capacity split.

use std::{
    collections::HashSet,
    fs::File,
    hint::black_box,
    io::{BufRead, BufReader},
    time::Instant,
};

use cache::Cache;

const KEYS: usize = 200_000;
const LENGTH: usize = 1_000_000;
const DEFAULT_LIMIT: usize = 5_000_000;
const DEFAULT_CAPACITIES: &[usize] = &[1_000, 8_000, 50_000];

struct Options {
    shards: usize,
    trace: Option<String>,
    limit: usize,
    capacities: Vec<usize>,
}

fn usage() -> ! {
    eprintln!(
        "usage: replay [--shards N] [--trace PATH] [--limit N] [--capacities A,B,C]\n\
         \n\
         Without --trace, synthetic traces are generated."
    );
    std::process::exit(2);
}

fn parse_args() -> Options {
    let mut options = Options {
        shards: 1,
        trace: None,
        limit: DEFAULT_LIMIT,
        capacities: DEFAULT_CAPACITIES.to_vec(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => usage(),
            "--shards" => {
                options.shards = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_else(|| usage());
            }
            "--trace" => {
                options.trace = Some(args.next().unwrap_or_else(|| usage()));
            }
            "--limit" => {
                options.limit = args
                    .next()
                    .and_then(|value| value.parse().ok())
                    .filter(|value| *value > 0)
                    .unwrap_or_else(|| usage());
            }
            "--capacities" => {
                let value = args.next().unwrap_or_else(|| usage());
                let capacities: Vec<usize> = value
                    .split(',')
                    .filter_map(|part| part.trim().parse().ok())
                    .filter(|value| *value > 0)
                    .collect();
                if capacities.is_empty() {
                    usage();
                }
                options.capacities = capacities;
            }
            _ => {
                if let Ok(shards) = arg.parse() {
                    options.shards = shards;
                } else if options.trace.is_none() {
                    options.trace = Some(arg);
                } else {
                    usage();
                }
            }
        }
    }
    options.shards = options.shards.max(1);
    options
}

fn zipf_cdf(keys: usize, alpha: f64) -> Vec<f64> {
    let mut weights = Vec::with_capacity(keys);
    let mut total = 0.0;
    for rank in 0..keys {
        let weight = 1.0 / ((rank + 1) as f64).powf(alpha);
        total += weight;
        weights.push(weight);
    }
    let mut cumulative = 0.0;
    for weight in &mut weights {
        cumulative += *weight / total;
        *weight = cumulative;
    }
    weights
}

fn sample_zipf(cdf: &[f64], state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    let value = (*state >> 11) as f64 / (1u64 << 53) as f64;
    cdf.partition_point(|threshold| *threshold < value) as u64
}

fn generate(name: &str, capacity: usize) -> Vec<u64> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    match name {
        "uniform" => (0..LENGTH)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % KEYS as u64
            })
            .collect(),
        "zipf0.8" => {
            let cdf = zipf_cdf(KEYS, 0.8);
            (0..LENGTH).map(|_| sample_zipf(&cdf, &mut state)).collect()
        }
        "zipf1.0" => {
            let cdf = zipf_cdf(KEYS, 1.0);
            (0..LENGTH).map(|_| sample_zipf(&cdf, &mut state)).collect()
        }
        "zipf1.2" => {
            let cdf = zipf_cdf(KEYS, 1.2);
            (0..LENGTH).map(|_| sample_zipf(&cdf, &mut state)).collect()
        }
        "scan" => {
            let hot = zipf_cdf(2_000, 0.8);
            let mut position = 0u64;
            (0..LENGTH)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    if !state.is_multiple_of(10) {
                        sample_zipf(&hot, &mut state)
                    } else {
                        let key = KEYS as u64 + position % KEYS as u64;
                        position += 1;
                        key
                    }
                })
                .collect()
        }
        "loop" => (0..LENGTH)
            .map(|index| (index % (capacity * 4).max(2)) as u64)
            .collect(),
        _ => panic!("unknown trace {name}"),
    }
}

fn load_trace(path: &str, limit: usize) -> std::io::Result<Vec<u64>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut trace = Vec::with_capacity(limit.min(1 << 20));
    for line in reader.lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line == "*" {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(start) = parts.next() else {
            continue;
        };
        let Ok(start) = start.parse::<u64>() else {
            continue;
        };
        let count = parts.next().and_then(|value| value.parse::<u64>().ok()).unwrap_or(1);
        for key in start..start.saturating_add(count) {
            trace.push(key);
            if trace.len() >= limit {
                return Ok(trace);
            }
        }
    }
    Ok(trace)
}

fn replay_ours(trace: &[u64], capacity: usize, shards: usize) -> (f64, f64) {
    let cache: Cache<u64, u64> = Cache::builder(capacity).shards(shards).build();
    let warmup = trace.len() / 10;
    let mut hits = 0usize;
    let start = Instant::now();
    for (index, key) in trace.iter().enumerate() {
        if cache.get(black_box(key)).is_some() {
            if index >= warmup {
                hits += 1;
            }
        } else {
            cache.insert(*key, *key);
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    (hits as f64 / (trace.len() - warmup) as f64, elapsed)
}

fn replay_moka(trace: &[u64], capacity: usize) -> (f64, f64) {
    let cache: moka::sync::Cache<u64, u64> = moka::sync::Cache::new(capacity as u64);
    let warmup = trace.len() / 10;
    let mut hits = 0usize;
    let start = Instant::now();
    for (index, key) in trace.iter().enumerate() {
        if cache.get(black_box(key)).is_some() {
            if index >= warmup {
                hits += 1;
            }
        } else {
            cache.insert(*key, *key);
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    (hits as f64 / (trace.len() - warmup) as f64, elapsed)
}

fn print_row(label: &str, capacity: usize, trace: &[u64], shards: usize) {
    let (ours, ours_time) = replay_ours(trace, capacity, shards);
    let (moka, moka_time) = replay_moka(trace, capacity);
    println!(
        "{label:<20} {capacity:>9} {:>9.2}% {:>9.2}% {:>10.3} {:>10.3}",
        ours * 100.0,
        moka * 100.0,
        ours_time,
        moka_time
    );
}

fn main() {
    let options = parse_args();
    println!(
        "{:<20} {:>9} {:>10} {:>10} {:>10} {:>10}",
        "trace", "capacity", "ours", "moka", "ours s", "moka s"
    );

    if let Some(path) = &options.trace {
        let trace = load_trace(path, options.limit).unwrap_or_else(|error| {
            eprintln!("failed to read trace {path}: {error}");
            std::process::exit(1);
        });
        if trace.is_empty() {
            eprintln!("trace {path} contained no requests");
            std::process::exit(1);
        }
        let unique = trace.iter().copied().collect::<HashSet<_>>().len();
        println!("# {path}: {} requests, {unique} keys, shards={}", trace.len(), options.shards);
        let label = std::path::Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path);
        for capacity in options.capacities.iter().copied() {
            print_row(label, capacity, &trace, options.shards);
        }
        return;
    }

    println!(
        "# synthetic: {LENGTH} requests, {KEYS} keys, 10% warmup, shards={}",
        options.shards
    );
    for capacity in options.capacities.iter().copied() {
        for name in ["uniform", "zipf0.8", "zipf1.0", "zipf1.2", "scan"] {
            let trace = generate(name, capacity);
            print_row(name, capacity, &trace, options.shards);
        }
        let trace = generate("loop", capacity);
        print_row("loop", capacity, &trace, options.shards);
    }
}
