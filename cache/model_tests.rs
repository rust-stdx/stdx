//! Model-based tests for the hot/cold CLOCK policy.
//!
//! The reference model is written independently from the cache engine and
//! mirrors the policy's rings, reference counters, and ghost list. After every
//! operation the cache's exact ring order, resident set, and ghost set must
//! match the model.

use std::{
    collections::{HashMap, VecDeque},
    hash::{BuildHasher, Hasher},
};

use crate::Cache;

#[derive(Clone, Default)]
struct IdentityBuild;

struct Identity(u64);

impl Hasher for Identity {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

impl BuildHasher for IdentityBuild {
    type Hasher = Identity;

    fn build_hasher(&self) -> Self::Hasher {
        Identity(0)
    }
}

struct Model {
    capacity: usize,
    hot_target: usize,
    ghost_capacity: usize,
    resident: HashMap<u64, u16>,
    values: HashMap<u64, u64>,
    hot: VecDeque<u64>,
    cold: VecDeque<u64>,
    ghost_order: VecDeque<u64>,
    ghost_counts: HashMap<u64, u32>,
}

impl Model {
    fn new(capacity: usize, hot_fraction: f64) -> Self {
        let hot_target = if capacity == 0 {
            0
        } else {
            ((capacity as f64) * hot_fraction) as usize
        }
        .clamp(usize::from(capacity > 0), capacity);
        Model {
            capacity,
            hot_target,
            ghost_capacity: capacity / 2,
            resident: HashMap::new(),
            values: HashMap::new(),
            hot: VecDeque::new(),
            cold: VecDeque::new(),
            ghost_order: VecDeque::new(),
            ghost_counts: HashMap::new(),
        }
    }

    fn len(&self) -> usize {
        self.resident.len()
    }

    fn get(&mut self, key: u64) -> bool {
        if let Some(reference) = self.resident.get_mut(&key) {
            *reference = (*reference + 1).min(2);
            true
        } else {
            false
        }
    }

    fn insert(&mut self, key: u64, value: u64) {
        if let Some(reference) = self.resident.get_mut(&key) {
            *reference = (*reference + 1).min(2);
            self.values.insert(key, value);
            return;
        }
        if self.capacity == 0 {
            return;
        }
        let ghost_hit = self.ghost_take(key);
        self.make_room();
        if self.resident.len() >= self.capacity {
            return;
        }
        let hot = ghost_hit || self.hot.len() < self.hot_target;
        self.resident.insert(key, 0);
        self.values.insert(key, value);
        if hot {
            self.hot.push_back(key);
        } else {
            self.cold.push_back(key);
        }
        if ghost_hit {
            self.trim_hot();
        }
    }

    fn trim_hot(&mut self) {
        let bound = self.hot.len().saturating_mul(2).saturating_add(2);
        for _ in 0..bound {
            if self.hot.len() <= self.hot_target {
                return;
            }
            let Some(key) = self.hot.pop_front() else {
                return;
            };
            let reference = self.resident.get(&key).copied().unwrap_or(0);
            if reference > 0 {
                self.resident.insert(key, reference - 1);
                self.hot.push_back(key);
            } else {
                self.cold.push_back(key);
            }
        }
    }

    fn remove(&mut self, key: u64) -> Option<u64> {
        self.resident.remove(&key)?;
        remove_key(&mut self.hot, key);
        remove_key(&mut self.cold, key);
        self.values.remove(&key)
    }

    fn clear(&mut self) {
        self.resident.clear();
        self.values.clear();
        self.hot.clear();
        self.cold.clear();
        self.ghost_order.clear();
        self.ghost_counts.clear();
    }

    fn make_room(&mut self) {
        if self.capacity == 0 {
            return;
        }
        let bound = self.capacity.saturating_mul(4).saturating_add(8);
        let mut attempts = 0usize;
        while self.len() >= self.capacity && attempts < bound {
            if !self.evict_one() {
                break;
            }
            attempts += 1;
        }
    }

    fn evict_one(&mut self) -> bool {
        if self.len() == 0 {
            return false;
        }
        if let Some(key) = self.cold.pop_front() {
            let reference = self.resident.get(&key).copied().unwrap_or(0);
            if reference > 0 {
                self.resident.insert(key, reference - 1);
                self.hot.push_back(key);
                let bound = self.len().saturating_mul(2).saturating_add(2);
                let mut steps = 0usize;
                while self.hot.len() > self.hot_target && steps < bound {
                    if self.advance_hot() {
                        return true;
                    }
                    steps += 1;
                }
            } else {
                self.resident.remove(&key);
                self.values.remove(&key);
                self.ghost_insert(key);
                return true;
            }
        }
        let bound = self.len().saturating_mul(2).saturating_add(2);
        for _ in 0..bound {
            if self.advance_hot() {
                return true;
            }
            if self.len() == 0 {
                return false;
            }
        }
        false
    }

    fn advance_hot(&mut self) -> bool {
        let Some(key) = self.hot.pop_front() else {
            return false;
        };
        let reference = self.resident.get(&key).copied().unwrap_or(0);
        if reference > 0 {
            self.resident.insert(key, reference - 1);
            self.hot.push_back(key);
            false
        } else {
            self.resident.remove(&key);
            self.values.remove(&key);
            true
        }
    }

    fn ghost_take(&mut self, key: u64) -> bool {
        let Some(count) = self.ghost_counts.get_mut(&key) else {
            return false;
        };
        *count -= 1;
        if *count == 0 {
            self.ghost_counts.remove(&key);
        }
        true
    }

    fn ghost_insert(&mut self, key: u64) {
        if self.ghost_capacity == 0 {
            return;
        }
        if self.ghost_order.len() == self.ghost_capacity
            && let Some(old) = self.ghost_order.pop_front()
            && let Some(count) = self.ghost_counts.get_mut(&old)
        {
            *count -= 1;
            if *count == 0 {
                self.ghost_counts.remove(&old);
            }
        }
        self.ghost_order.push_back(key);
        *self.ghost_counts.entry(key).or_insert(0) += 1;
    }

    fn resident_keys(&self) -> Vec<u64> {
        let mut keys: Vec<u64> = self.resident.keys().copied().collect();
        keys.sort_unstable();
        keys
    }

    fn ghost_hashes(&self) -> Vec<u64> {
        let mut keys: Vec<u64> = self.ghost_counts.keys().copied().collect();
        keys.sort_unstable();
        keys
    }
}

fn remove_key(ring: &mut VecDeque<u64>, key: u64) {
    if let Some(index) = ring.iter().position(|candidate| *candidate == key) {
        ring.remove(index);
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }
}

fn run_model(capacity: usize, hot_fraction: f64, seed: u64, operations: usize) {
    let cache: Cache<u64, u64, IdentityBuild> = Cache::builder(capacity)
        .shards(1)
        .hot_allocation(hot_fraction)
        .hasher(IdentityBuild)
        .build();
    let mut model = Model::new(capacity, hot_fraction);
    let mut rng = SplitMix64(seed);

    for step in 0..operations {
        let key = rng.next() % 32;
        match rng.next() % 10 {
            0..=4 => {
                let cache_hit = cache.get(&key);
                let model_hit = model.get(key);
                assert_eq!(
                    cache_hit.is_some(),
                    model_hit,
                    "hit mismatch for key {key} at step {step} (capacity {capacity}, fraction {hot_fraction})"
                );
                if let Some(value) = cache_hit {
                    assert_eq!(value, model.values[&key], "value mismatch for key {key} at step {step}");
                }
            }
            5..=7 => {
                let value = rng.next();
                cache.insert(key, value);
                model.insert(key, value);
            }
            8 => {
                let cache_value = cache.remove(&key);
                let model_value = model.remove(key);
                assert_eq!(cache_value, model_value, "remove mismatch for key {key} at step {step}");
            }
            _ => {
                if rng.next().is_multiple_of(32) {
                    cache.clear();
                    model.clear();
                } else {
                    let value = rng.next();
                    cache.insert(key, value);
                    model.insert(key, value);
                }
            }
        }

        let mut resident = cache.debug_keys();
        resident.sort_unstable();
        assert_eq!(
            resident,
            model.resident_keys(),
            "resident set mismatch at step {step} (capacity {capacity}, fraction {hot_fraction})"
        );

        let (hot, cold) = cache.debug_rings(0);
        assert_eq!(
            hot,
            model.hot.iter().copied().collect::<Vec<_>>(),
            "hot ring mismatch at step {step}"
        );
        assert_eq!(
            cold,
            model.cold.iter().copied().collect::<Vec<_>>(),
            "cold ring mismatch at step {step}"
        );
        assert_eq!(cache.debug_ghost(0), model.ghost_hashes(), "ghost set mismatch at step {step}");

        cache
            .validate_internal()
            .unwrap_or_else(|error| panic!("invalid at step {step}: {error}"));
    }
}

#[test]
fn model_matches_small_shapes() {
    let operations = if cfg!(miri) { 64 } else { 2_000 };
    let seeds = if cfg!(miri) { 1 } else { 3 };
    for capacity in [1, 2, 3, 8, 16] {
        for hot_fraction in [0.5, 0.9, 1.0] {
            for seed in 0..seeds {
                run_model(capacity, hot_fraction, seed, operations);
            }
        }
    }
}

#[test]
fn model_matches_larger_capacity() {
    let operations = if cfg!(miri) { 64 } else { 4_000 };
    let seeds = if cfg!(miri) { 1 } else { 4 };
    for seed in 0..seeds {
        run_model(32, 0.9, seed, operations);
    }
}

fn shard_of(key: u64, shards: usize) -> usize {
    if shards == 1 {
        0
    } else {
        ((u128::from(key) * shards as u128) >> 64) as usize
    }
}

fn run_multi_shard_model(capacity: usize, shards: usize, seed: u64, operations: usize) {
    let cache: Cache<u64, u64, IdentityBuild> = Cache::builder(capacity)
        .shards(shards)
        .hot_allocation(0.9)
        .hasher(IdentityBuild)
        .build();
    let base = capacity / shards;
    let remainder = capacity % shards;
    let mut models: Vec<Model> = (0..shards)
        .map(|index| Model::new(base + usize::from(index < remainder), 0.9))
        .collect();
    let mut rng = SplitMix64(seed);

    for step in 0..operations {
        let key = rng.next() % 32;
        let shard = shard_of(key, shards);
        let model = &mut models[shard];
        match rng.next() % 10 {
            0..=4 => {
                let cache_hit = cache.get(&key);
                let model_hit = model.get(key);
                assert_eq!(
                    cache_hit.is_some(),
                    model_hit,
                    "hit mismatch for key {key} at step {step} (shards {shards})"
                );
                if let Some(value) = cache_hit {
                    assert_eq!(value, model.values[&key]);
                }
            }
            5..=7 => {
                let value = rng.next();
                cache.insert(key, value);
                model.insert(key, value);
            }
            8 => {
                let cache_value = cache.remove(&key);
                let model_value = model.remove(key);
                assert_eq!(cache_value, model_value, "remove mismatch at step {step}");
            }
            _ => {
                if rng.next().is_multiple_of(32) {
                    cache.clear();
                    for model in &mut models {
                        model.clear();
                    }
                } else {
                    let value = rng.next();
                    cache.insert(key, value);
                    model.insert(key, value);
                }
            }
        }

        for (index, model) in models.iter().enumerate() {
            let (len, hot, cold, target) = cache.debug_shard(index);
            assert_eq!(
                (len, hot, cold, target),
                (model.len(), model.hot.len(), model.cold.len(), model.hot_target),
                "shard {index} header mismatch at step {step}"
            );
            let (cache_hot, cache_cold) = cache.debug_rings(index);
            assert_eq!(
                cache_hot,
                model.hot.iter().copied().collect::<Vec<_>>(),
                "shard {index} hot ring mismatch at step {step}"
            );
            assert_eq!(
                cache_cold,
                model.cold.iter().copied().collect::<Vec<_>>(),
                "shard {index} cold ring mismatch at step {step}"
            );
            assert_eq!(
                cache.debug_ghost(index),
                model.ghost_hashes(),
                "shard {index} ghost mismatch at step {step}"
            );
        }
        cache
            .validate_internal()
            .unwrap_or_else(|error| panic!("invalid at step {step}: {error}"));
    }
}

#[test]
fn model_matches_multiple_shards() {
    let operations = if cfg!(miri) { 64 } else { 1_000 };
    for capacity in [8, 32, 100] {
        for shards in [2, 3, 4] {
            run_multi_shard_model(capacity, shards, 0, operations);
        }
    }
}
