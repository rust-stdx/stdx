//! The sharded cache engine: hash table, slot arena, TTL, and the hot/cold
//! CLOCK policy.

use std::{
    borrow::Borrow,
    sync::{
        PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicU16, Ordering},
    },
    time::Instant,
};

use hashbrown::HashTable;
use small_collections::SmallVec;

use crate::policy::{Ghost, NIL, Ring};

/// Hard upper bound on the number of shards, so a pathological `shards` value
/// cannot allocate an enormous lock array.
const MAX_SHARDS: usize = 256;

/// Entries whose eviction/replacement produced values to drop after unlocking.
pub(crate) type Pending<K, V> = SmallVec<(K, V), 4>;

/// A removed entry whose key and value are dropped after the shard lock is
/// released. `expired` records whether the entry was past its deadline.
pub(crate) struct Removed<K, V> {
    pub(crate) key: K,
    pub(crate) value: V,
    pub(crate) expired: bool,
}

/// The state of a resident slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// The hot ring: recently valuable entries.
    Hot,
    /// The cold probation ring.
    Cold,
}

/// One resident entry in the arena.
pub(crate) struct Slot<V> {
    pub(crate) value: Option<V>,
    pub(crate) prev: u32,
    pub(crate) next: u32,
    pub(crate) hash: u64,
    pub(crate) state: State,
    pub(crate) ref_count: AtomicU16,
    pub(crate) expires_at: Option<Instant>,
}

impl<V> Slot<V> {
    /// Creates an empty slot for the free list.
    fn empty() -> Self {
        Slot {
            value: None,
            prev: NIL,
            next: NIL,
            hash: 0,
            state: State::Hot,
            ref_count: AtomicU16::new(0),
            expires_at: None,
        }
    }

    /// Records one access without moving the entry.
    ///
    /// The counter is clamped at two. The compare-exchange loop makes the
    /// clamp exact even when many readers hit the same entry concurrently.
    #[inline]
    pub(crate) fn visit(&self) {
        let mut count = self.ref_count.load(Ordering::Relaxed);
        while count < 2 {
            match self
                .ref_count
                .compare_exchange_weak(count, count + 1, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(actual) => count = actual,
            }
        }
    }
}

/// Per-shard state, guarded by a single `RwLock`.
pub(crate) struct ShardData<K, V> {
    /// Maps a key to its slot index. The table stores the key exactly once.
    pub(crate) table: HashTable<(K, u32)>,
    /// Slot arena. Slots are reused through `free`.
    pub(crate) slots: Vec<Slot<V>>,
    /// Head of the free slot list (`next` is the free-list link).
    pub(crate) free: u32,
    /// Hot CLOCK ring.
    pub(crate) hot: Ring,
    /// Cold probation CLOCK ring.
    pub(crate) cold: Ring,
    /// Bounded hashes of recently evicted cold entries.
    pub(crate) ghost: Ghost,
    /// Number of resident entries in this shard.
    pub(crate) len: usize,
    /// Number of resident entries with a deadline.
    pub(crate) expiring: usize,
    /// Maximum number of resident entries in this shard.
    pub(crate) capacity: usize,
    /// Target hot-ring length.
    pub(crate) hot_target: usize,
}

impl<K, V> ShardData<K, V> {
    /// Creates an empty shard.
    pub(crate) fn new(capacity: usize, hot_target: usize, ghost_capacity: usize) -> Self {
        ShardData {
            table: HashTable::new(),
            slots: Vec::new(),
            free: NIL,
            hot: Ring::EMPTY,
            cold: Ring::EMPTY,
            ghost: Ghost::new(ghost_capacity),
            len: 0,
            expiring: 0,
            capacity,
            hot_target,
        }
    }

    /// Returns a shared slot reference.
    #[inline]
    pub(crate) fn slot(&self, idx: u32) -> &Slot<V> {
        &self.slots[idx as usize]
    }

    /// Returns a mutable slot reference.
    #[inline]
    fn slot_mut(&mut self, idx: u32) -> &mut Slot<V> {
        &mut self.slots[idx as usize]
    }

    /// Returns the ring for `state`.
    #[inline]
    fn ring(&self, state: State) -> Ring {
        match state {
            State::Hot => self.hot,
            State::Cold => self.cold,
        }
    }

    /// Pushes `idx` at the back of the ring for `state`.
    fn push_back(&mut self, state: State, idx: u32) {
        let tail = match state {
            State::Hot => self.hot.tail,
            State::Cold => self.cold.tail,
        };
        {
            let slot = self.slot_mut(idx);
            slot.prev = tail;
            slot.next = NIL;
            slot.state = state;
        }
        if tail != NIL {
            self.slot_mut(tail).next = idx;
        } else {
            match state {
                State::Hot => self.hot.head = idx,
                State::Cold => self.cold.head = idx,
            }
        }
        match state {
            State::Hot => {
                self.hot.tail = idx;
                self.hot.len += 1;
            }
            State::Cold => {
                self.cold.tail = idx;
                self.cold.len += 1;
            }
        }
    }

    /// Removes and returns the oldest entry of the ring for `state`.
    fn pop_front(&mut self, state: State) -> Option<u32> {
        let head = match state {
            State::Hot => self.hot.head,
            State::Cold => self.cold.head,
        };
        if head == NIL {
            return None;
        }
        let next = self.slot(head).next;
        if next != NIL {
            self.slot_mut(next).prev = NIL;
        }
        match state {
            State::Hot => {
                self.hot.head = next;
                if next == NIL {
                    self.hot.tail = NIL;
                }
                self.hot.len -= 1;
            }
            State::Cold => {
                self.cold.head = next;
                if next == NIL {
                    self.cold.tail = NIL;
                }
                self.cold.len -= 1;
            }
        }
        {
            let slot = self.slot_mut(head);
            slot.prev = NIL;
            slot.next = NIL;
        }
        Some(head)
    }

    /// Unlinks a resident slot from its ring.
    fn unlink(&mut self, idx: u32) {
        let state = self.slot(idx).state;
        let prev = self.slot(idx).prev;
        let next = self.slot(idx).next;
        if prev != NIL {
            self.slot_mut(prev).next = next;
        } else {
            match state {
                State::Hot => self.hot.head = next,
                State::Cold => self.cold.head = next,
            }
        }
        if next != NIL {
            self.slot_mut(next).prev = prev;
        } else {
            match state {
                State::Hot => self.hot.tail = prev,
                State::Cold => self.cold.tail = prev,
            }
        }
        match state {
            State::Hot => self.hot.len -= 1,
            State::Cold => self.cold.len -= 1,
        }
        let slot = self.slot_mut(idx);
        slot.prev = NIL;
        slot.next = NIL;
    }

    /// Reserves a slot index, reusing a freed slot when possible.
    fn allocate_slot(&mut self) -> u32 {
        if self.free != NIL {
            let idx = self.free;
            self.free = self.slot(idx).next;
            idx
        } else {
            let idx = self.slots.len() as u32;
            self.slots.push(Slot::empty());
            idx
        }
    }

    /// Returns a slot to the free list.
    fn free_slot(&mut self, idx: u32) {
        debug_assert!(
            self.slot(idx).value.is_none(),
            "free_slot called while the slot still holds a value"
        );
        if self.slot(idx).expires_at.is_some() {
            self.expiring = self.expiring.saturating_sub(1);
        }
        let free = self.free;
        {
            let slot = self.slot_mut(idx);
            slot.value = None;
            slot.prev = NIL;
            slot.next = free;
            slot.hash = 0;
            slot.state = State::Hot;
            *slot.ref_count.get_mut() = 0;
            slot.expires_at = None;
        }
        self.free = idx;
    }

    /// Removes a slot that is already unlinked from its ring.
    ///
    /// The returned key and value must be dropped by the caller after the lock
    /// is released.
    fn remove_unlinked(&mut self, idx: u32) -> (K, V) {
        let hash = self.slot(idx).hash;
        let entry = self
            .table
            .find_entry(hash, |(_, slot)| *slot == idx)
            .ok()
            .expect("resident slot is missing from the hash table");
        let ((key, _), _) = entry.remove();
        let value = self.slot_mut(idx).value.take().expect("resident slot has no value");
        self.free_slot(idx);
        self.len -= 1;
        (key, value)
    }

    /// Returns `true` if the slot's deadline has passed at `now`.
    #[inline]
    fn is_expired(&self, idx: u32, now: Instant) -> bool {
        self.slot(idx).expires_at.is_some_and(|deadline| now >= deadline)
    }

    /// Reads the reference counter.
    #[inline]
    fn ref_count(&self, idx: u32) -> u16 {
        self.slot(idx).ref_count.load(Ordering::Relaxed)
    }

    /// Decrements the reference counter under the write lock.
    #[inline]
    fn decrement_ref(&mut self, idx: u32) {
        let counter = self.slot_mut(idx).ref_count.get_mut();
        *counter = counter.saturating_sub(1);
    }

    /// Increments the reference counter under the write lock.
    #[inline]
    fn increment_ref(&mut self, idx: u32) {
        let counter = self.slot_mut(idx).ref_count.get_mut();
        *counter = counter.saturating_add(1).min(2);
    }

    /// Advances the hot hand once.
    ///
    /// Returns `true` when an entry was removed (expired or evicted), and
    /// `false` when the entry merely received a second chance. The caller must
    /// check `len` and retry; every rotation decrements a counter, so a bounded
    /// number of attempts always makes progress.
    fn advance_hot(&mut self, now: Instant, pending: &mut Pending<K, V>) -> bool {
        let Some(idx) = self.pop_front(State::Hot) else {
            return false;
        };
        if self.is_expired(idx, now) {
            let (key, value) = self.remove_unlinked(idx);
            pending.push((key, value));
            return true;
        }
        if self.ref_count(idx) > 0 {
            self.decrement_ref(idx);
            self.push_back(State::Hot, idx);
            return false;
        }
        let (key, value) = self.remove_unlinked(idx);
        pending.push((key, value));
        true
    }

    /// Demotes unreferenced hot entries to cold until the hot ring is at or
    /// below its target.
    ///
    /// Unlike [`ShardData::advance_hot`], this never evicts a live entry; it
    /// only moves it to the probation ring. It is used when a ghost hit admits
    /// a new entry to hot while the cache still has free capacity.
    fn trim_hot(&mut self, now: Instant, pending: &mut Pending<K, V>) -> bool {
        let bound = self.hot.len.saturating_mul(2).saturating_add(2);
        for _ in 0..bound {
            if self.hot.len <= self.hot_target {
                return true;
            }
            let Some(idx) = self.pop_front(State::Hot) else {
                return false;
            };
            if self.is_expired(idx, now) {
                let (key, value) = self.remove_unlinked(idx);
                pending.push((key, value));
                continue;
            }
            if self.ref_count(idx) > 0 {
                self.decrement_ref(idx);
                self.push_back(State::Hot, idx);
                continue;
            }
            self.push_back(State::Cold, idx);
        }
        debug_assert!(false, "hot trim made no progress");
        false
    }

    /// Evicts one entry, reclaiming expired entries whenever they are found.
    ///
    /// Returns `false` only when the shard is already empty.
    fn evict_one(&mut self, now: Instant, pending: &mut Pending<K, V>) -> bool {
        if self.len == 0 {
            return false;
        }

        if let Some(idx) = self.pop_front(State::Cold) {
            if self.is_expired(idx, now) {
                let (key, value) = self.remove_unlinked(idx);
                pending.push((key, value));
                return true;
            }
            if self.ref_count(idx) > 0 {
                self.decrement_ref(idx);
                self.push_back(State::Hot, idx);
                let mut steps = 0usize;
                let bound = self.len.saturating_mul(2).saturating_add(2);
                while self.hot.len > self.hot_target && steps < bound {
                    if self.advance_hot(now, pending) {
                        return true;
                    }
                    steps += 1;
                }
            } else {
                let hash = self.slot(idx).hash;
                let (key, value) = self.remove_unlinked(idx);
                self.ghost.insert(hash);
                pending.push((key, value));
                return true;
            }
        }

        // Either cold was empty, or a promotion did not reduce `len`. Advance
        // the hot hand until something is removed.
        let bound = self.len.saturating_mul(2).saturating_add(2);
        for _ in 0..bound {
            if self.advance_hot(now, pending) {
                return true;
            }
            if self.len == 0 {
                return false;
            }
        }
        debug_assert!(false, "eviction made no progress");
        false
    }

    /// Evicts until there is room for one more resident entry.
    fn make_room(&mut self, now: Instant, pending: &mut Pending<K, V>) {
        if self.capacity == 0 {
            return;
        }
        let mut attempts = 0usize;
        let bound = self.capacity.saturating_mul(4).saturating_add(8);
        while self.len >= self.capacity {
            if !self.evict_one(now, pending) {
                break;
            }
            attempts += 1;
            debug_assert!(attempts <= bound, "eviction exceeded its progress bound");
            if attempts > bound {
                break;
            }
        }
    }

    /// Inserts a key that is not currently resident.
    ///
    /// On failure the key and value are returned so the caller can drop them
    /// after releasing the shard lock. Failure is only possible when the shard
    /// cannot make room, which would indicate an internal bug.
    pub(crate) fn insert_new(
        &mut self,
        hash: u64,
        key: K,
        value: V,
        expires_at: Option<Instant>,
        pending: &mut Pending<K, V>,
        now: Instant,
    ) -> Result<(), (K, V)> {
        if self.capacity == 0 {
            return Err((key, value));
        }

        let ghost_hit = self.ghost.take(hash);
        self.make_room(now, pending);
        if self.len >= self.capacity {
            debug_assert!(false, "shard still full after eviction");
            return Err((key, value));
        }

        // Reserve table space before touching the arena. The table rehashes
        // from the hashes stored in the slots, so a user `Hash` panic cannot
        // lose entries while the shard lock is held. If `reserve` itself
        // panics (for example on allocation failure), the shard is left
        // unchanged instead of containing an orphaned slot.
        let slots = &self.slots;
        self.table.reserve(1, |(_, idx)| slots[*idx as usize].hash);

        let state = if ghost_hit || self.hot.len < self.hot_target {
            State::Hot
        } else {
            State::Cold
        };
        let idx = self.allocate_slot();
        {
            let slot = self.slot_mut(idx);
            slot.value = Some(value);
            slot.hash = hash;
            slot.prev = NIL;
            slot.next = NIL;
            slot.state = state;
            *slot.ref_count.get_mut() = 0;
            slot.expires_at = expires_at;
        }
        let slots = &self.slots;
        self.table
            .insert_unique(hash, (key, idx), |(_, idx)| slots[*idx as usize].hash);
        self.push_back(state, idx);
        self.len += 1;
        if expires_at.is_some() {
            self.expiring += 1;
        }

        if ghost_hit {
            let _ = self.trim_hot(now, pending);
        }
        Ok(())
    }

    /// Replaces the value of a resident slot.
    ///
    /// The new key is not stored (std `HashMap` semantics: the original key is
    /// kept) and is returned in `pending` together with the old value.
    pub(crate) fn replace_resident(
        &mut self,
        idx: u32,
        key: K,
        value: V,
        expires_at: Option<Instant>,
        pending: &mut Pending<K, V>,
    ) {
        let (old, had_expiry) = {
            let slot = self.slot_mut(idx);
            let had_expiry = slot.expires_at.is_some();
            let old = slot.value.replace(value).expect("resident slot has no value");
            slot.expires_at = expires_at;
            (old, had_expiry)
        };
        match (had_expiry, expires_at.is_some()) {
            (true, false) => self.expiring = self.expiring.saturating_sub(1),
            (false, true) => self.expiring += 1,
            _ => {}
        }
        self.increment_ref(idx);
        pending.push((key, old));
    }

    /// Removes every expired entry in this shard.
    pub(crate) fn remove_expired(&mut self, now: Instant, pending: &mut Pending<K, V>) -> usize {
        if self.expiring == 0 {
            return 0;
        }
        let expiring = self.expiring;
        let mut reserved = false;
        let mut removed = 0usize;
        for state in [State::Hot, State::Cold] {
            let mut cursor = self.ring(state).head;
            while cursor != NIL {
                let next = self.slot(cursor).next;
                if self.is_expired(cursor, now) {
                    if !reserved {
                        // Reserve once for the whole scan so a large expiry
                        // wave does not grow the pending buffer repeatedly.
                        pending.reserve(expiring);
                        reserved = true;
                    }
                    self.unlink(cursor);
                    let (key, value) = self.remove_unlinked(cursor);
                    pending.push((key, value));
                    removed += 1;
                }
                cursor = next;
            }
        }
        removed
    }

    /// Removes and returns the table and arena so the caller can drop them
    /// after releasing the lock.
    pub(crate) fn take_all(&mut self) -> (HashTable<(K, u32)>, Vec<Slot<V>>) {
        let table = std::mem::take(&mut self.table);
        let slots = std::mem::take(&mut self.slots);
        self.free = NIL;
        self.hot.clear();
        self.cold.clear();
        self.ghost.reset();
        self.len = 0;
        self.expiring = 0;
        (table, slots)
    }

    /// Removes a key if it is still present and still expired.
    ///
    /// Used by `get` to reclaim an entry that was observed expired. The check
    /// is repeated under the write lock so a concurrent replacement is not
    /// removed.
    pub(crate) fn remove_if_expired<Q>(&mut self, hash: u64, key: &Q, now: Instant) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: Eq + ?Sized,
    {
        let idx = self
            .table
            .find(hash, |(stored, _)| stored.borrow() == key)
            .map(|(_, index)| *index)?;
        if !self.is_expired(idx, now) {
            return None;
        }
        self.unlink(idx);
        Some(self.remove_unlinked(idx))
    }

    /// Removes a key by a borrowed form.
    ///
    /// The caller drops the returned key and value after releasing the lock.
    /// `expired` records whether the entry was past its deadline at `now`.
    pub(crate) fn remove_key<Q>(&mut self, hash: u64, key: &Q, now: Instant) -> Option<Removed<K, V>>
    where
        K: Borrow<Q>,
        Q: Eq + ?Sized,
    {
        let entry = self.table.find_entry(hash, |(stored, _)| stored.borrow() == key).ok()?;
        let idx = entry.get().1;
        let expired = self.slots[idx as usize]
            .expires_at
            .is_some_and(|deadline| now >= deadline);
        let ((stored_key, _), _) = entry.remove();
        self.unlink(idx);
        let value = self.slot_mut(idx).value.take().expect("resident slot has no value");
        self.free_slot(idx);
        self.len -= 1;
        Some(Removed {
            key: stored_key,
            value,
            expired,
        })
    }

    /// Returns the keys in the hot and cold rings, in eviction order. Test only.
    #[cfg(test)]
    pub(crate) fn debug_rings(&self) -> (Vec<K>, Vec<K>)
    where
        K: Clone,
    {
        fn collect<K, V>(shard: &ShardData<K, V>, head: u32) -> Vec<K>
        where
            K: Clone,
        {
            let mut keys = Vec::new();
            let mut cursor = head;
            while cursor != NIL {
                let slot = shard.slot(cursor);
                if let Some((key, _)) = shard.table.find(slot.hash, |(_, index)| *index == cursor) {
                    keys.push(key.clone());
                }
                cursor = slot.next;
            }
            keys
        }
        (collect(self, self.hot.head), collect(self, self.cold.head))
    }

    /// Returns the hashes with a positive ghost count, sorted. Test only.
    #[cfg(test)]
    pub(crate) fn debug_ghost(&self) -> Vec<u64> {
        self.ghost.hashes()
    }

    /// Checks all policy and container invariants. Test and fuzzing only.
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.len > self.capacity {
            return Err(format!("len {} exceeds capacity {}", self.len, self.capacity));
        }
        if self.hot.len + self.cold.len != self.len {
            return Err(format!("ring lengths {} + {} != len {}", self.hot.len, self.cold.len, self.len));
        }
        if self.hot.len > self.hot_target {
            return Err(format!("hot ring length {} exceeds target {}", self.hot.len, self.hot_target));
        }
        if self.table.len() != self.len {
            return Err(format!("table length {} != shard len {}", self.table.len(), self.len));
        }
        let expiring = self.slots.iter().filter(|slot| slot.expires_at.is_some()).count();
        if expiring != self.expiring {
            return Err(format!("expiring count {} != slots with deadlines {expiring}", self.expiring));
        }

        let mut seen = vec![false; self.slots.len()];
        let mut resident = 0usize;

        let mut check_ring = |head: u32, state: State, ring_len: usize| -> Result<(), String> {
            let mut count = 0usize;
            let mut prev = NIL;
            let mut cursor = head;
            while cursor != NIL {
                if cursor as usize >= self.slots.len() {
                    return Err(format!("{state:?} ring index {cursor} out of bounds"));
                }
                if seen[cursor as usize] {
                    return Err(format!("{state:?} ring visits slot {cursor} twice"));
                }
                seen[cursor as usize] = true;
                let slot = self.slot(cursor);
                if slot.state != state {
                    return Err(format!("{state:?} ring contains slot {cursor} in state {:?}", slot.state));
                }
                if slot.prev != prev {
                    return Err(format!("{state:?} ring slot {cursor} has prev {}, expected {prev}", slot.prev));
                }
                if slot.value.is_none() {
                    return Err(format!("{state:?} ring slot {cursor} has no value"));
                }
                if slot.ref_count.load(Ordering::Relaxed) > 2 {
                    return Err(format!(
                        "slot {cursor} ref count {} is out of range",
                        slot.ref_count.load(Ordering::Relaxed)
                    ));
                }
                prev = cursor;
                count += 1;
                cursor = slot.next;
            }
            if count != ring_len {
                return Err(format!("{state:?} ring length {count} != header length {ring_len}"));
            }
            Ok(())
        };
        check_ring(self.hot.head, State::Hot, self.hot.len)?;
        check_ring(self.cold.head, State::Cold, self.cold.len)?;
        resident += self.hot.len + self.cold.len;

        for (_, idx) in self.table.iter() {
            if *idx as usize >= self.slots.len() {
                return Err(format!("table points to out-of-bounds slot {idx}"));
            }
            if !seen[*idx as usize] {
                return Err(format!("table slot {idx} is not linked into a ring"));
            }
            let slot = self.slot(*idx);
            if self.table.find(slot.hash, |(_, candidate)| candidate == idx).is_none() {
                return Err(format!("table lookup by slot {idx} failed"));
            }
        }

        let mut freed = 0usize;
        let mut cursor = self.free;
        let mut free_seen = vec![false; self.slots.len()];
        while cursor != NIL {
            if cursor as usize >= self.slots.len() {
                return Err(format!("free-list index {cursor} out of bounds"));
            }
            if free_seen[cursor as usize] {
                return Err(format!("free list visits slot {cursor} twice"));
            }
            free_seen[cursor as usize] = true;
            if seen[cursor as usize] {
                return Err(format!("slot {cursor} is both free and resident"));
            }
            let slot = self.slot(cursor);
            if slot.value.is_some() {
                return Err(format!("free slot {cursor} still has a value"));
            }
            freed += 1;
            cursor = slot.next;
        }
        if resident + freed != self.slots.len() {
            return Err(format!("resident {resident} + free {freed} != slots {}", self.slots.len()));
        }

        self.ghost.validate()?;
        Ok(())
    }
}

/// The immutable cache-wide state behind the `Arc` in `Cache`.
pub(crate) struct Inner<K, V, S> {
    pub(crate) hasher: S,
    pub(crate) shards: Box<[RwLock<ShardData<K, V>>]>,
    pub(crate) capacity: usize,
    pub(crate) hot_allocation: f64,
    /// A clock reading from construction, used when a shard has no deadlines.
    pub(crate) epoch: Instant,
}

impl<K, V, S> Inner<K, V, S> {
    /// Builds the shards and distributes the capacity across them.
    pub(crate) fn new(capacity: usize, shards: usize, hot_allocation: f64, hasher: S) -> Self {
        // Slot indices are `u32`. A larger cache is not practical in-process.
        let capacity = capacity.min(u32::MAX as usize);
        let shards = if capacity == 0 {
            1
        } else {
            shards.max(1).min(capacity).min(MAX_SHARDS)
        };
        let base = capacity / shards;
        let remainder = capacity % shards;
        let hot_allocation = hot_allocation.clamp(0.0, 1.0);

        let mut shard_data = Vec::with_capacity(shards);
        for index in 0..shards {
            let shard_capacity = base + usize::from(index < remainder);
            let hot_target = if shard_capacity == 0 {
                0
            } else {
                ((shard_capacity as f64) * hot_allocation) as usize
            }
            .clamp(usize::from(shard_capacity > 0), shard_capacity);
            let ghost_capacity = shard_capacity / 2;
            shard_data.push(RwLock::new(ShardData::new(shard_capacity, hot_target, ghost_capacity)));
        }

        Inner {
            hasher,
            shards: shard_data.into_boxed_slice(),
            capacity,
            hot_allocation,
            epoch: Instant::now(),
        }
    }

    /// Maps a hash to a shard using multiply-shift, which supports any shard
    /// count without a division.
    #[inline]
    pub(crate) fn shard_index(&self, hash: u64) -> usize {
        if self.shards.len() == 1 {
            0
        } else {
            ((u128::from(hash) * self.shards.len() as u128) >> 64) as usize
        }
    }
}

/// Error-recovering read lock.
#[inline]
pub(crate) fn read_shard<K, V>(lock: &RwLock<ShardData<K, V>>) -> RwLockReadGuard<'_, ShardData<K, V>> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

/// Error-recovering write lock.
#[inline]
pub(crate) fn write_shard<K, V>(lock: &RwLock<ShardData<K, V>>) -> RwLockWriteGuard<'_, ShardData<K, V>> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}
