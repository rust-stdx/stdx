//! Deduplicate concurrent async function calls by key.
//!
//! A [`Group`] ensures that only one execution is in-flight for a given key
//! at a time. Duplicate callers wait for the original to finish and receive
//! the same result. This is useful for cache stampede prevention, expensive
//! lookups, or any scenario where concurrent identical work should be
//! coalesced into a single operation.
//!
//! # Example
//!
//! ```
//! use singleflight::Group;
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let group = Group::<String, String>::new();
//!
//! let (tx, mut rx) = tokio::sync::mpsc::channel(16);
//!
//! for _ in 0..10 {
//!     let group = group.clone();
//!     let mut tx = tx.clone();
//!     tokio::spawn(async move {
//!         let call = group
//!             .call_async("key".to_string(), || async {
//!                 tokio::time::sleep(std::time::Duration::from_millis(10)).await;
//!                 "computed".to_string()
//!             })
//!             .await;
//!         tx.send(call.shared).await.unwrap();
//!     });
//! }
//! drop(tx);
//!
//! // Exactly one caller was the original (shared = false), the rest are duplicates.
//! let mut originals = 0;
//! let mut duplicates = 0;
//! while let Some(shared) = rx.recv().await {
//!     if shared { duplicates += 1; } else { originals += 1; }
//! }
//! assert_eq!(originals, 1);
//! assert_eq!(duplicates, 9);
//! # }
//! ```
//!
//! # Semantics
//!
//! [`Call::shared`] is `true` exactly when the caller received a value that was
//! produced by another caller. The caller that actually executes the closure
//! always receives `shared = false`, even if duplicates joined its execution.
//! Whether a caller is shared is timing-dependent: a caller that arrives while
//! the completed entry is still registered can observe `shared = true` just
//! before the entry is removed.
//!
//! The group is not a cache. The entry for a key is removed as soon as the
//! execution finishes, so a call that starts after completion executes the
//! closure again. Use a separate cache if completed values must be retained.
//!
//! Values must be [`Clone`]; every waiter receives a clone. For large values
//! use `V = Arc<T>` so waiters only clone an `Arc`.
//!
//! # Cancellation and panics
//!
//! [`Group::call_async`] retries when the in-flight leader is dropped (for
//! example because its task was cancelled) or panics. A retry may execute the
//! caller's closure, so the closures supplied for one key must be equivalent
//! and ideally idempotent. The leader's own panic still propagates to the
//! leader's task. At most one execution runs at a time, but an abort can cause
//! the closure to run several times sequentially (a late retry may start a new
//! flight after a promoted leader has already completed).
//!
//! [`Group::try_call_async`] never retries. Its waiters receive
//! [`CallError::LeaderCancelled`] or [`CallError::LeaderPanicked`] instead.
//!
//! Leader panics are detected on a best-effort basis: a future dropped while
//! its task is unwinding is reported as panicking. An unrelated panic that
//! drops the leader's future in the same task is indistinguishable from a
//! panic produced by the closure.
//!
//! # Reentrancy
//!
//! Do not call `call_async` or `try_call_async` for the same key from inside
//! the closure: the leader would wait for its own result and deadlock. Calls
//! for other keys are independent.
//!
//! # Scope
//!
//! The group does not limit concurrency and does not time out executions. A
//! closure that never completes keeps its waiters waiting until they are
//! cancelled. Memory use is proportional to the number of distinct in-flight
//! keys; callers that accept untrusted keys should bound concurrency
//! externally.
//!
//! As with any container, key and value implementations of [`Hash`], [`Eq`],
//! [`Clone`] and [`Drop`] must not panic. Panics are recovered where possible,
//! but a panic while a value is being dropped during unwinding aborts the
//! process, as usual.
//!
//! This crate requires Tokio because it uses [`tokio::sync::Notify`].
#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::{
    borrow::Borrow,
    collections::HashMap,
    fmt,
    future::Future,
    hash::Hash,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::Notify;

/// The result of a singleflight call.
///
/// `val` is the value produced by the executed function.
/// `shared` is `true` when this caller received a result that was computed
/// by another caller rather than executing the function itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call<V> {
    /// The value produced by the executed function.
    pub val: V,
    /// Whether this caller received another caller's result.
    pub shared: bool,
}

/// Error returned by [`Group::try_call_async`] when the leader disappears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallError {
    /// The leader's future was dropped before producing a value, for example
    /// because its task was cancelled.
    LeaderCancelled,
    /// The leader panicked before producing a value.
    ///
    /// This is detected on a best-effort basis; see the [crate-level
    /// documentation][crate#cancellation-and-panics].
    LeaderPanicked,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::LeaderCancelled => f.write_str("singleflight leader was cancelled"),
            CallError::LeaderPanicked => f.write_str("singleflight leader panicked"),
        }
    }
}

impl std::error::Error for CallError {}

/// Why an in-flight entry was abandoned.
#[derive(Clone, Copy)]
enum AbortReason {
    Cancelled,
    Panicked,
}

impl From<AbortReason> for CallError {
    fn from(reason: AbortReason) -> Self {
        match reason {
            AbortReason::Cancelled => CallError::LeaderCancelled,
            AbortReason::Panicked => CallError::LeaderPanicked,
        }
    }
}

/// The state of an in-flight call.
enum State<V> {
    /// The leader is still running.
    Pending,
    /// The leader produced a value.
    Done(V),
    /// The leader was dropped or panicked before producing a value.
    Aborted(AbortReason),
}

/// One in-flight call for a key.
struct Entry<K, V> {
    /// The key is stored here so the entry can be removed without borrowing
    /// the caller's key across an await point.
    key: K,
    state: Mutex<State<V>>,
    notify: Notify,
}

/// A `Group` represents a namespace in which work can be deduplicated by key.
///
/// Only one caller per key executes the function; concurrent callers for the
/// same key receive the same result once it is ready.
///
/// Cloning a `Group` is cheap: all clones share the same in-flight registry.
///
/// # Cancellation and panics
///
/// [`call_async`][Group::call_async] retries when the leader is cancelled or
/// panics. [`try_call_async`][Group::try_call_async] returns a [`CallError`]
/// instead. Closures supplied for the same key should be equivalent and
/// idempotent because a retry may execute them more than once.
///
/// The closure passed to a call **must not** call `call_async` or
/// `try_call_async` for the same key, otherwise the leader waits for itself
/// and deadlocks.
pub struct Group<K, V> {
    inner: Arc<Mutex<HashMap<K, Arc<Entry<K, V>>>>>,
}

// --- inherent impls independent of Eq/Hash ----------------------------------

impl<K, V> Group<K, V> {
    /// Creates a new empty `Group`.
    #[must_use]
    pub fn new() -> Self {
        Group {
            inner: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Creates a new empty `Group` with room for `capacity` in-flight keys.
    ///
    /// Pre-allocating avoids rehashing the in-flight map while many distinct
    /// keys are starting at once.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Group {
            inner: Arc::new(Mutex::new(HashMap::with_capacity(capacity))),
        }
    }
}

impl<K, V> Default for Group<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

// --- Clone ------------------------------------------------------------------

impl<K, V> Clone for Group<K, V> {
    fn clone(&self) -> Self {
        Group {
            inner: self.inner.clone(),
        }
    }
}

// --- API requiring Eq + Hash on K -------------------------------------------

impl<K, V> Group<K, V>
where
    K: Eq + Hash,
{
    /// Tells the `Group` to forget about a key.
    ///
    /// The current in-flight entry is detached from the registry, but not
    /// cancelled: callers already waiting on it still receive its result.
    /// Calls that arrive after this method execute their own function instead
    /// of joining the detached call.
    ///
    /// Returns `true` when an in-flight entry was detached. Completed entries
    /// are removed automatically, so this is `false` when no call is in-flight
    /// for `key`.
    pub fn forget<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        // Drop the removed entry only after the map lock is released: K and V
        // may run arbitrary destructors.
        let removed = { lock(&self.inner).remove(key) };
        let found = removed.is_some();
        drop(removed);
        found
    }

    /// Returns the number of in-flight calls currently registered.
    ///
    /// Entries are removed as soon as their call completes, is cancelled, or
    /// panics, so this is normally the number of distinct keys with running
    /// work.
    pub fn in_flight(&self) -> usize {
        lock(&self.inner).len()
    }

    /// Returns `true` when no call is in-flight.
    pub fn is_empty(&self) -> bool {
        self.in_flight() == 0
    }

    /// Shrinks the in-flight map's allocation as much as possible.
    ///
    /// The map never shrinks automatically. After a burst of many distinct
    /// keys, call this to release the retained capacity once the burst is
    /// over. It is not necessary during steady-state use.
    pub fn shrink_to_fit(&self) {
        lock(&self.inner).shrink_to_fit();
    }

    /// Removes `entry` only if it is still the current entry for its key.
    ///
    /// This is what prevents a finishing (or cancelled) leader from deleting
    /// a newer entry installed after [`Group::forget`] or after a waiter was
    /// promoted to leader.
    fn remove_if_current(&self, entry: &Arc<Entry<K, V>>) {
        let removed = {
            let mut map = lock(&self.inner);
            if map.get(&entry.key).is_some_and(|current| Arc::ptr_eq(current, entry)) {
                map.remove(&entry.key)
            } else {
                None
            }
        };
        // V/K destructors must not run while the registry is locked.
        drop(removed);
    }
}

// --- internal helpers --------------------------------------------------------

/// Locks a mutex, recovering the data if a previous holder panicked.
///
/// A panic while holding one of these locks cannot corrupt the protected
/// value: the map is only mutated after hashing/equality checks succeed, and
/// the state assignment is a single move.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The result of waiting for an in-flight entry.
enum Wait<V> {
    Done(V),
    Aborted(AbortReason),
}

/// Yields to the executor once without requiring a particular runtime.
///
/// Used between retry attempts so a waiter cannot spin while an aborted entry
/// is still being removed from the registry.
async fn yield_once() {
    let mut first = true;
    std::future::poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
}

impl<K, V> Group<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Atomically finds or installs an entry for `key`.
    ///
    /// Returns the entry, whether this caller became the leader, and the
    /// caller's key for the waiter path. The leader path moves the key into
    /// the map (the entry keeps a clone), so it returns `None`.
    fn acquire(&self, key: K) -> (Arc<Entry<K, V>>, bool, Option<K>) {
        // Fast path: a leader is already registered.
        let existing = { lock(&self.inner).get(&key).cloned() };
        if let Some(entry) = existing {
            return (entry, false, Some(key));
        }

        // Build the entry outside the map lock so user code (K::clone) and
        // allocation do not run while the registry is locked.
        let entry = Arc::new(Entry {
            key: key.clone(),
            state: Mutex::new(State::Pending),
            notify: Notify::new(),
        });

        // Re-check under the lock. Another caller may have installed an entry
        // between the fast-path lookup and this point; if so, join it instead
        // of starting a second leader.
        let mut map = lock(&self.inner);
        if let Some(existing) = map.get(&key).cloned() {
            drop(map);
            return (existing, false, Some(key));
        }

        let previous = map.insert(key, entry.clone());
        drop(map);
        // The re-check above and this insert happen under one lock, so the key
        // cannot already exist here. Drop defensively outside the lock anyway.
        // Never panic between the insertion and the leader guard: a panicking
        // task would leave an entry without an owner and hang its waiters.
        drop(previous);

        (entry, true, None)
    }
}

/// Waits for `entry` to produce a value or be aborted.
async fn wait_for<K, V>(entry: &Arc<Entry<K, V>>) -> Wait<V>
where
    V: Clone,
{
    loop {
        // Create and enable the notification before checking the state, so a
        // leader that publishes between the check and the await cannot be
        // missed.
        let notified = entry.notify.notified();
        let mut notified = std::pin::pin!(notified);
        let _ = notified.as_mut().enable();

        {
            let state = lock(&entry.state);
            match &*state {
                State::Done(value) => return Wait::Done(value.clone()),
                State::Aborted(reason) => return Wait::Aborted(*reason),
                State::Pending => {}
            }
        }

        notified.as_mut().await;
    }
}

// --- call_async / try_call_async --------------------------------------------

impl<K, V> Group<K, V>
where
    K: Eq + Hash + Clone + Send + Sync,
    V: Clone + Send,
{
    /// Executes `f` for the given `key`, coalescing duplicate callers.
    ///
    /// If no other call is in-flight for `key`, this call executes `f` and
    /// returns its result with `shared = false`.
    ///
    /// If another call for the same key is already in-flight, this call
    /// awaits that call's completion and returns the same result with
    /// `shared = true`.
    ///
    /// If the leader is cancelled or panics before producing a value, this
    /// method retries: it may become the leader itself and execute its own
    /// `f`, or join a later leader. Supplied closures for one key should be
    /// equivalent and idempotent. Use [`Group::try_call_async`] if retrying is
    /// not acceptable.
    ///
    /// # Panics
    ///
    /// A panic from this caller's own `f` propagates to this caller. A panic
    /// from another caller's `f` is reported to this caller as a retry, not
    /// re-raised.
    pub async fn call_async<F, Fut>(&self, key: K, f: F) -> Call<V>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
    {
        let mut key = key;
        let mut f = f;
        loop {
            match self.call_once(key, f).await {
                Ok(call) => return call,
                Err((next_key, next_f, _)) => {
                    key = next_key;
                    f = next_f;
                    yield_once().await;
                }
            }
        }
    }

    /// Executes `f` for `key` or joins the in-flight call, without retrying.
    ///
    /// This behaves like [`Group::call_async`] on success, but when the
    /// in-flight leader is cancelled or panics before producing a value, this
    /// returns [`CallError::LeaderCancelled`] or
    /// [`CallError::LeaderPanicked`] instead of executing `f`.
    ///
    /// The leader still executes `f` and its own panic propagates to its own
    /// task; this error is observed by the *waiting* callers.
    pub async fn try_call_async<F, Fut>(&self, key: K, f: F) -> Result<Call<V>, CallError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
    {
        self.call_once(key, f).await.map_err(|(_, _, error)| error)
    }

    async fn call_once<F, Fut>(&self, key: K, f: F) -> Result<Call<V>, (K, F, CallError)>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
    {
        let (entry, leader, key) = self.acquire(key);

        if !leader {
            let key = key.expect("the waiter path retains its key");
            return match wait_for(&entry).await {
                Wait::Done(val) => Ok(Call {
                    val,
                    shared: true,
                }),
                Wait::Aborted(reason) => Err((key, f, reason.into())),
            };
        }

        // From this point on, `entry` is registered in the map. The guard must
        // exist before `f` is called so a panic in the closure itself (before
        // it returns a future) also cleans up the entry.
        let mut guard = LeaderGuard::new(self, entry.clone());
        let result = f().await;

        // Publish the value, wake waiters, then remove the entry. A caller may
        // join between the store and the removal and observe `shared = true`.
        *lock(&entry.state) = State::Done(result.clone());
        entry.notify.notify_waiters();
        self.remove_if_current(&entry);
        guard.disarm();

        Ok(Call {
            val: result,
            shared: false,
        })
    }
}

/// Cleans up an in-flight entry if the leader goes away without completing.
struct LeaderGuard<'a, K, V>
where
    K: Eq + Hash,
{
    group: &'a Group<K, V>,
    entry: Arc<Entry<K, V>>,
    armed: bool,
}

impl<'a, K, V> LeaderGuard<'a, K, V>
where
    K: Eq + Hash,
{
    fn new(group: &'a Group<K, V>, entry: Arc<Entry<K, V>>) -> Self {
        Self {
            group,
            entry,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<K, V> Drop for LeaderGuard<'_, K, V>
where
    K: Eq + Hash,
{
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let reason = if std::thread::panicking() {
            AbortReason::Panicked
        } else {
            AbortReason::Cancelled
        };

        let aborted = {
            let mut state = lock(&self.entry.state);
            if matches!(*state, State::Pending) {
                *state = State::Aborted(reason);
                true
            } else {
                false
            }
        };

        if aborted {
            // Wake waiters first so they can recover even if removal has to
            // unwind (for example because a key's Hash implementation panics).
            // The identity check in `remove_if_current` prevents this guard
            // from deleting a newer entry installed by a woken waiter.
            self.entry.notify.notify_waiters();
            self.group.remove_if_current(&self.entry);
        }
    }
}

// ----------------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------------

#[cfg(test)]
mod test {
    use std::{
        hint::black_box,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };

    use tokio::sync::{Barrier, oneshot};

    use super::*;

    #[tokio::test]
    async fn single_caller_is_not_shared() {
        let group = Group::<&str, u32>::new();
        let call = group.call_async("a", || async { 42 }).await;
        assert_eq!(call.val, 42);
        assert!(!call.shared);
        assert_eq!(group.in_flight(), 0);
    }

    #[tokio::test]
    async fn duplicate_callers_share_result() {
        let group = Group::<String, String>::new();

        let barrier = Arc::new(Barrier::new(10));
        let started = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..10 {
            let group = group.clone();
            let barrier = barrier.clone();
            let started = started.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;

                group
                    .call_async("key".to_string(), || async {
                        started.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        "hello".to_string()
                    })
                    .await
            }));
        }

        let mut originals = 0;
        let mut duplicates = 0;
        for h in handles {
            let call = h.await.unwrap();
            assert_eq!(call.val, "hello");
            if call.shared {
                duplicates += 1;
            } else {
                originals += 1;
            }
        }

        assert_eq!(originals, 1);
        assert_eq!(duplicates, 9);
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert_eq!(group.in_flight(), 0);
    }

    #[tokio::test]
    async fn different_keys_dont_interfere() {
        let group = Group::<String, u32>::new();

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);

        for k in ["a", "b"] {
            let group = group.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let call = group
                    .call_async(k.to_string(), || async {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        1
                    })
                    .await;
                tx.send((k.to_string(), call.shared)).await.unwrap();
            });
        }
        drop(tx);

        let mut results = HashMap::new();
        while let Some((k, shared)) = rx.recv().await {
            results.entry(k).or_insert(Vec::new()).push(shared);
        }

        assert_eq!(results.len(), 2);
        for shareds in results.values() {
            assert_eq!(shareds.len(), 1);
            assert!(!shareds[0]);
        }
    }

    #[tokio::test]
    async fn forget_stops_dedup() {
        let group = Group::<&str, u32>::new();

        let first = group
            .call_async("k", || async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                1
            })
            .await;
        assert_eq!(first.val, 1);
        assert!(!first.shared);
        assert!(!group.forget(&"k"), "completed entries are already removed");

        let second = group.call_async("k", || async { 2 }).await;
        assert_eq!(second.val, 2);
        assert!(!second.shared);
    }

    #[tokio::test]
    async fn forget_unknown_key_is_noop() {
        let group = Group::<&str, u32>::new();
        assert!(!group.forget(&"nonexistent"));

        let call = group.call_async("k", || async { 7 }).await;
        assert_eq!(call.val, 7);
    }

    #[tokio::test]
    async fn call_after_completion_starts_fresh() {
        let group = Group::<&str, u32>::new();
        let counter = Arc::new(AtomicUsize::new(0));

        let c = counter.clone();
        let first = group
            .call_async("k", || async {
                c.fetch_add(1, Ordering::SeqCst);
                10
            })
            .await;
        assert_eq!(first.val, 10);

        let c = counter.clone();
        let second = group
            .call_async("k", || async {
                c.fetch_add(1, Ordering::SeqCst);
                20
            })
            .await;
        assert_eq!(second.val, 20);
        assert!(!second.shared);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert_eq!(group.in_flight(), 0);
    }

    /// Regression test for the non-atomic lookup/insert race. The test uses a
    /// multi-thread runtime because a current-thread runtime cannot switch
    /// tasks between the lookup and the insertion.
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn multi_thread_callers_execute_once() {
        const CALLERS: usize = 64;

        tokio::time::timeout(Duration::from_secs(10), async {
            for _ in 0..20 {
                let group = Group::<&'static str, u32>::new();
                let executions = Arc::new(AtomicUsize::new(0));
                let originals = Arc::new(AtomicUsize::new(0));
                let barrier = Arc::new(Barrier::new(CALLERS));
                let mut handles = Vec::with_capacity(CALLERS);

                for _ in 0..CALLERS {
                    let group = group.clone();
                    let executions = executions.clone();
                    let originals = originals.clone();
                    let barrier = barrier.clone();
                    handles.push(tokio::spawn(async move {
                        barrier.wait().await;
                        let call = group
                            .call_async("hot", || async {
                                executions.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(2)).await;
                                42
                            })
                            .await;
                        if !call.shared {
                            originals.fetch_add(1, Ordering::SeqCst);
                        }
                        call.val
                    }));
                }

                for handle in handles {
                    assert_eq!(handle.await.unwrap(), 42);
                }

                assert_eq!(
                    executions.load(Ordering::SeqCst),
                    1,
                    "the closure must execute exactly once for one key"
                );
                assert_eq!(originals.load(Ordering::SeqCst), 1);
                assert_eq!(group.in_flight(), 0);
            }
        })
        .await
        .expect("concurrent callers must not hang");
    }

    /// Regression test for Go's `TestForget`: a leader that finishes while a
    /// newer leader is in flight must not remove the newer entry.
    #[tokio::test]
    async fn forget_does_not_clobber_new_leader() {
        let group = Group::<&'static str, u32>::new();
        let executions = Arc::new(AtomicUsize::new(0));

        // Leader 1 starts and blocks.
        let (started1_tx, started1_rx) = oneshot::channel();
        let (release1_tx, release1_rx) = oneshot::channel();
        let g1 = group.clone();
        let e1 = executions.clone();
        let h1 = tokio::spawn(async move {
            g1.call_async("k", || async move {
                e1.fetch_add(1, Ordering::SeqCst);
                let _ = started1_tx.send(());
                let _ = release1_rx.await;
                1
            })
            .await
        });
        started1_rx.await.unwrap();

        // Detach it and start leader 2.
        assert!(group.forget(&"k"));

        let (started2_tx, started2_rx) = oneshot::channel();
        let (release2_tx, release2_rx) = oneshot::channel();
        let g2 = group.clone();
        let e2 = executions.clone();
        let h2 = tokio::spawn(async move {
            g2.call_async("k", || async move {
                e2.fetch_add(1, Ordering::SeqCst);
                let _ = started2_tx.send(());
                let _ = release2_rx.await;
                2
            })
            .await
        });
        started2_rx.await.unwrap();

        // Finish leader 1 while leader 2 is still in flight.
        let _ = release1_tx.send(());
        assert_eq!(h1.await.unwrap().val, 1);

        // The third caller must join leader 2 and wait for it. With the old
        // unconditional `remove`, leader 1 deleted leader 2's entry and this
        // caller ran its own closure immediately.
        let g3 = group.clone();
        let e3 = executions.clone();
        let third = tokio::spawn(async move {
            g3.call_async("k", || async move {
                e3.fetch_add(1, Ordering::SeqCst);
                3
            })
            .await
        });
        let mut third = third;
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut third)
                .await
                .is_err(),
            "the third caller must wait for the second leader"
        );

        let _ = release2_tx.send(());
        assert_eq!(h2.await.unwrap().val, 2);
        let third = third.await.unwrap();
        assert_eq!(third.val, 2);
        assert!(third.shared);
        assert_eq!(executions.load(Ordering::SeqCst), 2);
        assert_eq!(group.in_flight(), 0);
    }

    /// The original `forget` test: forgetting an in-flight key lets a new
    /// caller start a fresh execution.
    #[tokio::test]
    async fn forget_during_flight_lets_new_callers_start_fresh() {
        let group = Group::<&str, u32>::new();

        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let g1 = group.clone();
        let h1 = tokio::spawn(async move {
            g1.call_async("k", || async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                42
            })
            .await
        });
        started_rx.await.unwrap();
        assert_eq!(group.in_flight(), 1);

        assert!(group.forget(&"k"));

        let g2 = group.clone();
        let h2 = tokio::spawn(async move { g2.call_async("k", || async { 99 }).await });

        let _ = release_tx.send(());
        assert_eq!(h1.await.unwrap().val, 42);
        let c2 = h2.await.unwrap();
        assert_eq!(c2.val, 99);
        assert!(!c2.shared);
        assert_eq!(group.in_flight(), 0);
    }

    /// A cancelled leader must be cleaned up and future callers must be able
    /// to run instead of waiting forever.
    #[tokio::test]
    async fn cancelled_leader_is_recovered() {
        let group = Group::<&'static str, u32>::new();

        let (started_tx, started_rx) = oneshot::channel();
        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k", || async move {
                let _ = started_tx.send(());
                std::future::pending::<u32>().await
            })
            .await
        });
        started_rx.await.unwrap();
        assert_eq!(group.in_flight(), 1);

        leader.abort();
        assert!(leader.await.unwrap_err().is_cancelled());
        assert_eq!(group.in_flight(), 0);

        let call = tokio::time::timeout(Duration::from_secs(1), group.call_async("k", || async { 7u32 }))
            .await
            .expect("a new caller must not hang behind a cancelled leader");
        assert_eq!(call.val, 7);
        assert!(!call.shared);
    }

    /// Cancelling a leader must wake waiters, not only future callers.
    #[tokio::test]
    async fn cancelled_leader_wakes_waiters() {
        let group = Group::<&'static str, u32>::new();
        let (started_tx, started_rx) = oneshot::channel();
        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k", || async move {
                let _ = started_tx.send(());
                std::future::pending::<u32>().await
            })
            .await
        });
        started_rx.await.unwrap();

        let g = group.clone();
        let (waiter_tx, waiter_rx) = oneshot::channel();
        let waiter = tokio::spawn(async move {
            let _ = waiter_tx.send(());
            g.call_async("k", || async { 7u32 }).await
        });
        waiter_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        leader.abort();
        let _ = leader.await;

        let call = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("waiters must be woken after leader cancellation")
            .unwrap();
        assert_eq!(call.val, 7);
        assert!(!call.shared);
        assert_eq!(group.in_flight(), 0);
    }

    /// Cancelling a leader with many waiters must never produce concurrent
    /// leaders. Retries may execute the closure more than once sequentially
    /// (a late waiter can start a new flight after the promoted leader has
    /// already completed), but two executions must never overlap.
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn cancelled_leader_promotes_without_concurrent_duplicates() {
        const WAITERS: usize = 8;

        tokio::time::timeout(Duration::from_secs(10), async {
            for _ in 0..50 {
                let group = Group::<&'static str, u32>::new();
                let executions = Arc::new(AtomicUsize::new(0));
                let running = Arc::new(AtomicUsize::new(0));
                let max_running = Arc::new(AtomicUsize::new(0));
                let (started_tx, started_rx) = oneshot::channel();
                let g = group.clone();
                let leader = tokio::spawn(async move {
                    g.call_async("k", || async move {
                        let _ = started_tx.send(());
                        std::future::pending::<u32>().await
                    })
                    .await
                });
                started_rx.await.unwrap();

                let barrier = Arc::new(Barrier::new(WAITERS));
                let mut waiters = Vec::with_capacity(WAITERS);
                for _ in 0..WAITERS {
                    let g = group.clone();
                    let executions = executions.clone();
                    let running = running.clone();
                    let max_running = max_running.clone();
                    let barrier = barrier.clone();
                    waiters.push(tokio::spawn(async move {
                        barrier.wait().await;
                        g.call_async("k", || async move {
                            executions.fetch_add(1, Ordering::SeqCst);
                            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                            max_running.fetch_max(now, Ordering::SeqCst);
                            tokio::task::yield_now().await;
                            running.fetch_sub(1, Ordering::SeqCst);
                            7u32
                        })
                        .await
                    }));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;

                leader.abort();
                let _ = leader.await;

                for waiter in waiters {
                    assert_eq!(waiter.await.unwrap().val, 7);
                }
                assert!(executions.load(Ordering::SeqCst) >= 1);
                assert_eq!(
                    max_running.load(Ordering::SeqCst),
                    1,
                    "two executions for one key must never overlap"
                );
                assert_eq!(group.in_flight(), 0);
            }
        })
        .await
        .expect("cancellation recovery must not hang");
    }

    /// `try_call_async` reports cancellation instead of retrying.
    #[tokio::test]
    async fn try_call_reports_cancelled_leader() {
        let group = Group::<&'static str, u32>::new();

        let (started_tx, started_rx) = oneshot::channel();
        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k", || async move {
                let _ = started_tx.send(());
                std::future::pending::<u32>().await
            })
            .await
        });
        started_rx.await.unwrap();

        let g = group.clone();
        let (try_started_tx, try_started_rx) = oneshot::channel();
        let follower = tokio::spawn(async move {
            let _ = try_started_tx.send(());
            g.try_call_async("k", || async { 9u32 }).await
        });
        try_started_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        leader.abort();
        let _ = leader.await;

        let result = tokio::time::timeout(Duration::from_secs(1), follower)
            .await
            .expect("try_call_async must not hang")
            .unwrap();
        assert_eq!(result, Err(CallError::LeaderCancelled));
        assert_eq!(group.in_flight(), 0);
    }

    /// Cancelling waiters must not leak entries or affect the leader.
    #[tokio::test]
    async fn cancelled_waiters_do_not_leak() {
        let group = Group::<&'static str, u32>::new();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();

        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k", || async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                1
            })
            .await
        });
        started_rx.await.unwrap();

        let mut waiters = Vec::new();
        for _ in 0..100 {
            let g = group.clone();
            waiters.push(tokio::spawn(async move { g.call_async("k", || async { 2u32 }).await }));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        for waiter in &waiters {
            waiter.abort();
        }
        for waiter in waiters {
            let _ = waiter.await;
        }

        let _ = release_tx.send(());
        assert_eq!(leader.await.unwrap().val, 1);
        assert_eq!(group.in_flight(), 0);

        let call = group.call_async("k", || async { 3u32 }).await;
        assert_eq!(call.val, 3);
    }

    #[tokio::test]
    async fn try_call_shares_value() {
        let group = Group::<&'static str, u32>::new();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();

        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k", || async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                5u32
            })
            .await
        });
        started_rx.await.unwrap();

        let g = group.clone();
        let follower = tokio::spawn(async move { g.try_call_async("k", || async { 6u32 }).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = release_tx.send(());

        assert_eq!(leader.await.unwrap().val, 5);
        let follower = follower.await.unwrap().unwrap();
        assert_eq!(follower.val, 5);
        assert!(follower.shared);
    }

    #[cfg(panic = "unwind")]
    #[tokio::test]
    async fn panicking_leader_is_retried_by_call_async() {
        let group = Group::<&'static str, u32>::new();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();

        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k", || async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                panic!("leader panicked");
            })
            .await
        });
        started_rx.await.unwrap();

        let g = group.clone();
        let follower = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(1), g.call_async("k", || async { 11u32 })).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = release_tx.send(());

        assert!(leader.await.unwrap_err().is_panic());
        let call = follower
            .await
            .unwrap()
            .expect("a waiter must not hang after a leader panic");
        assert_eq!(call.val, 11);
        assert_eq!(group.in_flight(), 0);
    }

    #[cfg(panic = "unwind")]
    #[tokio::test]
    async fn try_call_reports_panicked_leader() {
        let group = Group::<&'static str, u32>::new();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();

        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k", || async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                panic!("leader panicked");
            })
            .await
        });
        started_rx.await.unwrap();

        let g = group.clone();
        let follower = tokio::spawn(async move { g.try_call_async("k", || async { 12u32 }).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = release_tx.send(());

        assert!(leader.await.unwrap_err().is_panic());
        let result = tokio::time::timeout(Duration::from_secs(1), follower)
            .await
            .expect("try_call_async must not hang after a leader panic")
            .unwrap();
        assert_eq!(result, Err(CallError::LeaderPanicked));
        assert_eq!(group.in_flight(), 0);
    }

    #[cfg(panic = "unwind")]
    #[tokio::test]
    async fn panicking_closure_is_cleaned_up() {
        let group = Group::<&'static str, u32>::new();
        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k", || -> std::future::Ready<u32> {
                panic!("closure panicked before returning a future")
            })
            .await
        });
        assert!(leader.await.unwrap_err().is_panic());
        assert_eq!(group.in_flight(), 0);

        let call = tokio::time::timeout(Duration::from_secs(1), group.call_async("k", || async { 3u32 }))
            .await
            .expect("the group must remain usable after a closure panic");
        assert_eq!(call.val, 3);
    }

    /// A panic in `V::clone` happens while the state mutex is held. The lock
    /// must be recovered, the entry removed, and other calls must still work.
    #[cfg(panic = "unwind")]
    #[tokio::test]
    async fn panicking_value_clone_is_isolated() {
        #[derive(Debug)]
        struct PanicClone(Arc<AtomicBool>);

        impl Clone for PanicClone {
            fn clone(&self) -> Self {
                if self.0.load(Ordering::SeqCst) {
                    panic!("clone panicked");
                }
                Self(self.0.clone())
            }
        }

        let group = Group::<&'static str, PanicClone>::new();
        let panicking = Arc::new(AtomicBool::new(true));

        let p = panicking.clone();
        let leader_group = group.clone();
        let leader = tokio::spawn(async move { leader_group.call_async("k", || async move { PanicClone(p) }).await });
        assert!(leader.await.unwrap_err().is_panic());
        assert_eq!(group.in_flight(), 0);

        // The value mutex was poisoned by the clone panic, but the group must
        // still be usable for this key.
        panicking.store(false, Ordering::SeqCst);
        let p = panicking.clone();
        let call = tokio::time::timeout(Duration::from_secs(1), group.call_async("k", || async move { PanicClone(p) }))
            .await
            .expect("a poisoned state mutex must be recovered");
        assert!(!call.shared);
        assert_eq!(group.in_flight(), 0);
    }

    /// A key whose `Hash` panics poisons the registry mutex. Recovery must
    /// keep the group usable for other keys.
    #[cfg(panic = "unwind")]
    #[tokio::test]
    async fn panicking_key_hash_does_not_brick_group() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        struct PoisonHash(bool);

        impl Hash for PoisonHash {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                if self.0 {
                    panic!("hash panicked");
                }
                0u8.hash(state);
            }
        }

        let group = Group::<PoisonHash, u32>::new();

        let g = group.clone();
        let leader = tokio::spawn(async move { g.call_async(PoisonHash(true), || async { 1u32 }).await });
        assert!(leader.await.unwrap_err().is_panic());

        let call = tokio::time::timeout(Duration::from_secs(1), group.call_async(PoisonHash(false), || async { 2u32 }))
            .await
            .expect("a poisoned registry mutex must be recovered");
        assert_eq!(call.val, 2);
        assert_eq!(group.in_flight(), 0);
    }

    /// Cancelling many unique leaders must not leave entries behind.
    #[tokio::test]
    async fn cancelled_calls_leave_no_entries() {
        let group = Group::<u32, u32>::new();

        for key in 0..1_000u32 {
            let (started_tx, started_rx) = oneshot::channel();
            let g = group.clone();
            let leader = tokio::spawn(async move {
                g.call_async(key, || async move {
                    let _ = started_tx.send(());
                    std::future::pending::<u32>().await
                })
                .await
            });
            started_rx.await.unwrap();
            leader.abort();
            let _ = leader.await;
        }

        assert_eq!(group.in_flight(), 0);
    }

    #[tokio::test]
    async fn completed_calls_leave_no_entries() {
        let group = Group::<u32, u32>::new();
        for key in 0..10_000u32 {
            let call = group.call_async(key, || async move { key }).await;
            assert_eq!(call.val, key);
        }
        assert_eq!(group.in_flight(), 0);
    }

    /// A duplicate waiter with a small `Copy` value must not allocate on the
    /// heap. The leader still allocates its `Arc<Entry>`.
    #[test]
    fn duplicate_waiters_do_not_allocate_per_waiter() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let group = Group::<&'static str, u64>::new();
        runtime.block_on(group.call_async("warm", || async { 0u64 }));

        let barrier = Arc::new(Barrier::new(6));
        let release = Arc::new(tokio::sync::Notify::new());

        let group_leader = group.clone();
        let barrier_leader = barrier.clone();
        let release_leader = release.clone();
        let leader = async move {
            group_leader
                .call_async("hot", || async move {
                    barrier_leader.wait().await;
                    release_leader.notified().await;
                    7u64
                })
                .await
        };
        let group_waiter1 = group.clone();
        let barrier_waiter1 = barrier.clone();
        let waiter1 = async move {
            barrier_waiter1.wait().await;
            group_waiter1.call_async("hot", || async { 99u64 }).await
        };
        let group_waiter2 = group.clone();
        let barrier_waiter2 = barrier.clone();
        let waiter2 = async move {
            barrier_waiter2.wait().await;
            group_waiter2.call_async("hot", || async { 98u64 }).await
        };
        let group_waiter3 = group.clone();
        let barrier_waiter3 = barrier.clone();
        let waiter3 = async move {
            barrier_waiter3.wait().await;
            group_waiter3.call_async("hot", || async { 97u64 }).await
        };
        let group_waiter4 = group.clone();
        let barrier_waiter4 = barrier.clone();
        let waiter4 = async move {
            barrier_waiter4.wait().await;
            group_waiter4.call_async("hot", || async { 96u64 }).await
        };
        let barrier_releaser = barrier.clone();
        let release_releaser = release.clone();
        let releaser = async move {
            barrier_releaser.wait().await;
            tokio::task::yield_now().await;
            release_releaser.notify_one();
        };

        let ((), counters) = alloc_counter::measure(|| {
            runtime.block_on(async {
                let (leader_call, waiter1, waiter2, waiter3, waiter4, ()) =
                    tokio::join!(leader, waiter1, waiter2, waiter3, waiter4, releaser);
                assert_eq!(leader_call.val, 7);
                for waiter in [waiter1, waiter2, waiter3, waiter4] {
                    assert_eq!(waiter.val, 7);
                    assert!(waiter.shared);
                }
            });
        });

        // One allocation for the leader's Arc<Entry>, plus a small fixed amount
        // of executor/barrier bookkeeping. Crucially, the count must not grow
        // by one per waiter: four waiters must stay well below five calls.
        assert!(
            counters.calls <= 4,
            "unexpected allocations: {} ({} bytes)",
            counters.calls,
            counters.bytes
        );
        assert_eq!(group.in_flight(), 0);
        black_box(&counters);
    }

    #[tokio::test]
    async fn with_capacity_and_shrink() {
        let group = Group::<u32, u32>::with_capacity(64);
        assert!(group.is_empty());
        let call = group.call_async(1, || async { 1 }).await;
        assert_eq!(call.val, 1);
        assert!(group.is_empty());
        group.shrink_to_fit();
    }

    #[tokio::test]
    async fn forget_accepts_borrowed_key() {
        let group = Group::<String, u32>::new();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let g = group.clone();
        let leader = tokio::spawn(async move {
            g.call_async("k".to_string(), || async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                1
            })
            .await
        });
        started_rx.await.unwrap();
        assert!(group.forget("k"));
        let _ = release_tx.send(());
        assert_eq!(leader.await.unwrap().val, 1);
    }

    /// A constant-hash key exercises the collision path. This is a
    /// correctness test, not a performance test.
    #[tokio::test]
    async fn constant_hash_keys_are_correct() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        struct ConstantKey(u32);

        impl Hash for ConstantKey {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                0u8.hash(state);
            }
        }

        let group = Group::<ConstantKey, u32>::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        for value in 0..64u32 {
            let group = group.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let call = group.call_async(ConstantKey(value), || async move { value }).await;
                tx.send((value, call.val)).await.unwrap();
            });
        }
        drop(tx);
        while let Some((key, value)) = rx.recv().await {
            assert_eq!(key, value);
        }
        assert_eq!(group.in_flight(), 0);
    }
}
