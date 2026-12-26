//! An unbounded single-producer, multi-consumer queue, channel, and local run
//! queue handles.
//!
//! Two backends are available, selected by the `ring` feature:
//!
//! * By default, all targets use the original packed-pointer head algorithm
//!   (`legacy`), the fastest measured implementation. The head packs a block
//!   pointer, slot id, switch bit, and (on 64-bit targets) a `has_next` hint
//!   into one atomic word; a stalled consumer can observe pointer ABA if a
//!   freed block address is reused at the same slot id. Hardware behaves
//!   correctly because the packed word encodes the full position, while strict
//!   provenance tools such as Miri may report the recycled pointer, and stale
//!   `tail_block`/`push_index` snapshots can claim not-yet-pushed slots.
//!   `len`/`is_empty` use a separate head block-start atomic and never
//!   dereference a block loaded from the packed head.
//! * With the `ring` feature, the ring-index plus block-hint algorithm
//!   (`ring`) is used instead. It only needs `usize` atomics and avoids pointer
//!   packing. Its index wraps every ~2^30 pushes on 32-bit (~2^62 on 64-bit);
//!   a thread stalled across a full cycle could revisit a block pointer, the
//!   same theoretical ABA window crossbeam accepts on its `usize` fallback.

#[cfg(not(feature = "ring"))]
mod legacy;
#[cfg(feature = "ring")]
mod ring;

#[cfg(not(feature = "ring"))]
pub use legacy::Queue;
#[cfg(feature = "ring")]
pub use ring::Queue;

use smallvec::SmallVec;

use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::Arc;

/// Number of slots in each block.
const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;
/// Mask for the slot offset within a block.
const BLOCK_MASK: usize = BLOCK_SIZE - 1;
/// Log2 of [`BLOCK_SIZE`].
const BLOCK_SHIFT: usize = 6;
/// Batches smaller than this get a short helper delay before `bulk_pop`
/// copies them, giving the producer time to fill the current cache line/block.
const SMALL_BATCH_LIMIT: usize = BLOCK_SIZE;
/// Number of `spin_loop` iterations to delay small `bulk_pop` batches.
const SMALL_BATCH_SPINS: usize = 32;

/// The producing half of a split [`Queue`]. It is `Send` for `T: Send`, but
/// not cloneable and not `Sync`: `push` takes `&self` and uses interior
/// mutability (like [`Cell`]), so it can be moved between threads but only
/// one thread at a time can push.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<may_queue::spmc::Sender<i32>>();
/// ```
pub struct Sender<T> {
    queue: Arc<Queue<T>>,
    // `Cell<()>` is `Send` but `!Sync`. `push` performs unsynchronized
    // producer-side access, so the handle must never be shared between threads.
    _not_sync: PhantomData<Cell<()>>,
}

/// The consuming half of a split [`Queue`]. It is cloneable and may be used
/// from many threads concurrently.
///
/// Unlike the single-consumer `spsc`/`mpsc` receivers, it has no `peek` /
/// `peek_with` methods: a shared head cannot be pinned safely without a
/// reservation protocol against other consumers.
pub struct Receiver<T> {
    queue: Arc<Queue<T>>,
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        Receiver {
            queue: self.queue.clone(),
        }
    }
}

// Matches `std::sync::mpsc`: `Debug` is unconditional and does not print the
// queue contents, so `T` does not need to be `Debug`.
impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sender {{ .. }}")
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Receiver {{ .. }}")
    }
}

// Both halves only hold a shared reference to the queue; values are moved in
// and out, so they are unwind-safe regardless of `T`.
impl<T> UnwindSafe for Sender<T> {}
impl<T> RefUnwindSafe for Sender<T> {}
impl<T> UnwindSafe for Receiver<T> {}
impl<T> RefUnwindSafe for Receiver<T> {}

impl<T> Sender<T> {
    /// Push a value to the queue.
    pub fn push(&self, v: T) {
        // SAFETY: `Sender` is not cloneable and `!Sync`, so at most one thread
        // can call `push` at a time; `push` does not call user code, so calls
        // on a thread cannot overlap either.
        unsafe { self.queue.push(v) }
    }

    /// The number of elements in the queue, approximate under concurrency.
    ///
    /// May overestimate the length but never underflows; see [`Queue::len`].
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Check if the queue is empty, approximate under concurrency.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

impl<T> Receiver<T> {
    /// Pop a value from the queue.
    pub fn pop(&self) -> Option<T> {
        self.queue.pop()
    }

    /// Pop all the currently available values, up to one block's worth.
    ///
    /// The returned `SmallVec` stores up to `BLOCK_SIZE` values inline, so
    /// calling this with a large `T` on a small stack can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack.
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        self.queue.bulk_pop()
    }

    /// The number of elements in the queue, approximate under concurrency.
    ///
    /// May overestimate the length but never underflows; see [`Queue::len`].
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Check if the queue is empty, approximate under concurrency.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

impl<T> Queue<T> {
    /// Split the queue into a single-producer [`Sender`] and a cloneable
    /// multi-consumer [`Receiver`].
    pub fn split(self) -> (Sender<T>, Receiver<T>) {
        let queue = Arc::new(self);
        (
            Sender {
                queue: queue.clone(),
                _not_sync: PhantomData,
            },
            Receiver { queue },
        )
    }
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Queue::new()
    }
}

/// Create a new single-producer, multi-consumer channel.
pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
    Queue::new().split()
}

/// Create a new local run-queue
pub fn local<T: 'static>() -> (Steal<T>, Local<T>) {
    let inner = Arc::new(Queue::new());

    let local = Local(inner.clone(), PhantomData);

    let remote = Steal(inner);

    (remote, local)
}

/// Producer handle. May only be used from a single thread.
///
/// `push_back`/`pop` take `&self` and use interior mutability (like [`Cell`]),
/// so the handle is `!Sync` and cannot be shared between threads.
///
/// Dropping a `Local` does not drain the queue: entries that remain stay in
/// the shared queue and can still be stolen through [`Steal`], or are dropped
/// when the queue is dropped.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<may_queue::spmc::Local<i32>>();
/// ```
pub struct Local<T: 'static>(Arc<Queue<T>>, PhantomData<Cell<()>>);

/// Consumer handle. May be used from many threads.
///
/// Like [`Receiver`], it has no peek methods because consumers share the head.
pub struct Steal<T: 'static>(Arc<Queue<T>>);

impl<T> fmt::Debug for Local<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Local {{ .. }}")
    }
}

impl<T> fmt::Debug for Steal<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Steal {{ .. }}")
    }
}

// Matching the split handles, `Debug` and unwind safety are unconditional; the
// `Cell<()>` marker on `Local` only keeps it `!Sync`.
impl<T> UnwindSafe for Local<T> {}
impl<T> RefUnwindSafe for Local<T> {}
impl<T> UnwindSafe for Steal<T> {}
impl<T> RefUnwindSafe for Steal<T> {}

impl<T> Local<T> {
    /// Returns true if there are any entries in the queue.
    ///
    /// Approximate under concurrency; see [`Queue::is_empty`].
    #[inline]
    pub fn has_tasks(&self) -> bool {
        !self.0.is_empty()
    }

    /// Pushes a task to the back of the local queue
    #[inline]
    pub fn push_back(&self, task: T) {
        // SAFETY: `Local` is the unique producer handle for the queue and is
        // `!Sync`, so at most one thread can call `push_back` at a time;
        // `push_back` does not call user code, so calls cannot overlap.
        unsafe { self.0.push(task) }
    }

    /// Pops a task from the local queue.
    #[inline]
    pub fn pop(&self) -> Option<T> {
        self.0.local_pop()
    }
}

impl<T> Steal<T> {
    /// Returns true if there are any entries in the queue.
    ///
    /// Approximate under concurrency; see [`Queue::is_empty`].
    #[inline]
    pub fn has_tasks(&self) -> bool {
        !self.0.is_empty()
    }

    /// Steals a batch of tasks from `self` and places all but one into `dst`.
    ///
    /// Steals up to one block's worth of the oldest tasks and returns the
    /// newest task within that stolen batch, or `None` if the queue is empty.
    /// The remaining tasks are pushed into `dst` in FIFO order.
    ///
    /// If `self` and `dst` refer to the same queue, this is a no-op returning
    /// `None`.
    ///
    /// Because the batch is held inline in a `SmallVec`, this can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack.
    #[inline]
    pub fn steal_into(&self, dst: &Local<T>) -> Option<T> {
        if Arc::ptr_eq(&self.0, &dst.0) {
            return None;
        }
        let mut v = self.0.bulk_pop();
        let ret = v.pop();
        for t in v {
            dst.push_back(t);
        }
        ret
    }
}

impl<T> Clone for Steal<T> {
    fn clone(&self) -> Steal<T> {
        Steal(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::thread;

    #[test]
    fn queue_boundaries() {
        for total in [0usize, 1, 2, 31, 32, 33, 63, 64, 65, 100] {
            let q = Queue::new();
            for i in 0..total {
                // SAFETY: single-threaded test
                unsafe { q.push(i) };
            }
            assert_eq!(q.len(), total);
            assert_eq!(q.is_empty(), total == 0);
            for i in 0..total {
                assert_eq!(q.pop(), Some(i));
            }
            assert_eq!(q.pop(), None);
            assert_eq!(q.len(), 0);
            assert!(q.is_empty());
        }
    }

    #[test]
    fn bulk_pop_boundaries() {
        let q = Queue::new();
        for i in 0..100 {
            // SAFETY: single-threaded test
            unsafe { q.push(i) };
        }
        let mut got = Vec::new();
        loop {
            let v = q.bulk_pop();
            if v.is_empty() {
                break;
            }
            assert!(v.len() <= BLOCK_SIZE);
            got.extend(v);
        }
        assert_eq!(got, (0..100).collect::<Vec<_>>());
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn has_next_full_blocks() {
        // Prefill enough blocks that crossing into a block can set the
        // has_next hint, then leave the final block partial so the hint is
        // also cleared at a later handoff.
        let total = BLOCK_SIZE * 3 + 5;

        let q = Queue::<usize>::new();
        for i in 0..total {
            // SAFETY: single-threaded test
            unsafe { q.push(i) };
        }
        for i in 0..total {
            assert_eq!(q.pop(), Some(i));
        }
        assert_eq!(q.pop(), None);

        let q = Queue::<usize>::new();
        for i in 0..total {
            // SAFETY: single-threaded test
            unsafe { q.push(i) };
        }
        let mut got = Vec::new();
        loop {
            let v = q.bulk_pop();
            if v.is_empty() {
                break;
            }
            got.extend(v);
        }
        assert_eq!(got, (0..total).collect::<Vec<_>>());

        let (steal, local) = local::<usize>();
        for i in 0..total {
            local.push_back(i);
        }
        for i in 0..total {
            assert_eq!(local.pop(), Some(i));
        }
        assert_eq!(local.pop(), None);
        drop(steal);
    }

    #[test]
    fn drop_all_values() {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let q = Queue::new();
        let total = BLOCK_SIZE + 5;
        for _ in 0..total {
            // SAFETY: single-threaded test
            unsafe { q.push(Counted(dropped.clone())) };
        }
        let batch = q.bulk_pop();
        assert_eq!(batch.len(), BLOCK_SIZE);
        drop(batch);
        assert_eq!(dropped.load(Ordering::Relaxed), BLOCK_SIZE);
        drop(q);
        assert_eq!(dropped.load(Ordering::Relaxed), total);
    }

    #[test]
    fn split_traits() {
        fn is_send<S: Send>() {}
        fn is_sync<S: Sync>() {}
        fn is_clone<S: Clone>() {}
        fn is_debug<S: std::fmt::Debug>() {}
        fn is_unwind<S: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        is_send::<Sender<usize>>();
        is_clone::<Receiver<usize>>();
        is_send::<Receiver<usize>>();
        is_sync::<Receiver<usize>>();
        // `T: Send` is enough even when `T` is `!Sync`
        is_send::<Sender<std::cell::Cell<u8>>>();
        is_clone::<Receiver<std::cell::Cell<u8>>>();
        is_send::<Receiver<std::cell::Cell<u8>>>();
        is_sync::<Receiver<std::cell::Cell<u8>>>();
        // `Debug` and unwind safety are unconditional, like `std::sync::mpsc`
        is_debug::<Sender<*mut ()>>();
        is_debug::<Receiver<*mut ()>>();
        is_unwind::<Sender<*mut ()>>();
        is_unwind::<Receiver<*mut ()>>();
        is_unwind::<Sender<&'static mut ()>>();
        is_unwind::<Receiver<&'static mut ()>>();

        let (tx, rx) = channel::<*mut ()>();
        assert_eq!(format!("{tx:?}"), "Sender { .. }");
        assert_eq!(format!("{rx:?}"), "Receiver { .. }");
    }

    #[test]
    fn local_traits() {
        fn is_send<S: Send>() {}
        fn is_sync<S: Sync>() {}
        fn is_clone<S: Clone>() {}
        fn is_debug<S: std::fmt::Debug>() {}
        fn is_unwind<S: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        is_send::<Local<usize>>();
        is_clone::<Steal<usize>>();
        is_send::<Steal<usize>>();
        is_sync::<Steal<usize>>();
        is_debug::<Local<*mut ()>>();
        is_debug::<Steal<*mut ()>>();
        is_unwind::<Local<*mut ()>>();
        is_unwind::<Steal<*mut ()>>();
        is_unwind::<Local<&'static mut ()>>();
        is_unwind::<Steal<&'static mut ()>>();

        let (steal, local) = local::<*mut ()>();
        assert_eq!(format!("{local:?}"), "Local { .. }");
        assert_eq!(format!("{steal:?}"), "Steal { .. }");
    }

    #[test]
    fn local_drop_keeps_queued_tasks() {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let (steal, local) = super::local::<Counted>();
        local.push_back(Counted(dropped.clone()));

        // Dropping a non-empty Local does not panic or pop an entry; the
        // queued task stays available to stealers.
        drop(local);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        assert!(steal.has_tasks());

        let (_other_steal, dst) = super::local::<Counted>();
        let stolen = steal.steal_into(&dst);
        assert!(stolen.is_some());
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        drop(stolen);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);

        // If no stealer takes the remaining entry, dropping the queue releases it.
        let (steal, local) = super::local::<Counted>();
        local.push_back(Counted(dropped.clone()));
        drop(local);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        drop(steal);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn queue_sanity() {
        let q = Queue::<usize>::new();
        assert!(q.is_empty());
        for i in 0..100 {
            // SAFETY: single-threaded test
            unsafe { q.push(i) };
        }
        assert_eq!(q.len(), 100);
        println!("{q:?}");

        for i in 0..100 {
            assert_eq!(q.pop(), Some(i));
        }
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn same_queue_steal_is_noop() {
        let (steal, local) = local();
        local.push_back(1);
        assert!(steal.steal_into(&local).is_none());
        assert_eq!(local.pop(), Some(1));
        assert!(local.pop().is_none());
        assert!(!steal.has_tasks());
    }

    #[test]
    fn steal_into_order() {
        let (steal, src) = local::<usize>();
        let (_dst_steal, dst) = local::<usize>();
        let total = BLOCK_SIZE * 2 + 5;
        for i in 0..total {
            src.push_back(i);
        }

        assert_eq!(steal.steal_into(&dst), Some(BLOCK_SIZE - 1));
        let mut stolen = Vec::new();
        while let Some(v) = dst.pop() {
            stolen.push(v);
        }
        assert_eq!(stolen, (0..BLOCK_SIZE - 1).collect::<Vec<_>>());

        let mut remaining = Vec::new();
        while let Some(v) = src.pop() {
            remaining.push(v);
        }
        assert_eq!(remaining, (BLOCK_SIZE..total).collect::<Vec<_>>());
        assert!(!steal.has_tasks());
    }

    #[test]
    fn split_bulk_pop() {
        let (tx, rx) = channel::<usize>();
        for i in 0..100 {
            tx.push(i);
        }
        let mut got = Vec::new();
        loop {
            let v = rx.bulk_pop();
            if v.is_empty() {
                break;
            }
            assert!(v.len() <= BLOCK_SIZE);
            got.extend(v);
        }
        assert_eq!(got, (0..100).collect::<Vec<_>>());
        assert!(rx.is_empty());
        assert_eq!(rx.len(), 0);
    }

    #[test]
    fn split_multi_consumer() {
        let (tx, rx) = channel::<usize>();
        let total = if cfg!(miri) { 200 } else { 10_000 };
        for i in 0..total {
            tx.push(i);
        }

        let mut handles = Vec::new();
        for _ in 0..4 {
            let rx = rx.clone();
            handles.push(thread::spawn(move || {
                let mut sum = 0usize;
                while let Some(v) = rx.pop() {
                    sum += v;
                }
                sum
            }));
        }

        let mut sum = 0usize;
        for h in handles {
            sum += h.join().unwrap();
        }
        assert_eq!(sum, (0..total).sum::<usize>());
        assert!(rx.is_empty());
    }

    #[test]
    fn len_never_exceeds_pushes() {
        let total = if cfg!(miri) { 100 } else { 5_000 };
        let (tx, rx) = channel::<usize>();
        let stop = Arc::new(AtomicBool::new(false));
        let observer_rx = rx.clone();
        let observer_stop = stop.clone();
        let observer = thread::spawn(move || {
            while !observer_stop.load(Ordering::Relaxed) {
                let len = observer_rx.len();
                assert!(len <= total, "len {len} exceeded total pushes {total}");
                let _ = observer_rx.is_empty();
                thread::yield_now();
            }
        });

        let producer = thread::spawn(move || {
            for i in 0..total {
                tx.push(i);
            }
        });

        let mut count = 0usize;
        let mut sum = 0usize;
        while count < total {
            if let Some(v) = rx.pop() {
                count += 1;
                sum += v;
            } else {
                thread::yield_now();
            }
        }
        producer.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        observer.join().unwrap();

        assert_eq!(sum, (0..total).sum::<usize>());
        assert!(rx.is_empty());
        assert_eq!(rx.len(), 0);
    }

    #[test]
    fn local_and_steal_stress() {
        let (steal, owner) = super::local::<usize>();
        let total = if cfg!(miri) { 500 } else { 50_000 };
        let done = Arc::new(AtomicBool::new(false));
        let collected = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();

        for _ in 0..4 {
            let stealer = steal.clone();
            let done = done.clone();
            let collected = collected.clone();
            handles.push(thread::spawn(move || {
                let (_unused, dst) = super::local::<usize>();
                let mut values = Vec::new();
                loop {
                    if let Some(v) = stealer.steal_into(&dst) {
                        values.push(v);
                    }
                    while let Some(v) = dst.pop() {
                        values.push(v);
                    }
                    if done.load(Ordering::Acquire) && !stealer.has_tasks() {
                        break;
                    }
                    thread::yield_now();
                }
                collected.lock().unwrap().extend(values);
            }));
        }

        let mut values = Vec::new();
        for i in 0..total {
            owner.push_back(i);
            if i % 7 == 0 {
                if let Some(v) = owner.pop() {
                    values.push(v);
                }
            }
        }
        while let Some(v) = owner.pop() {
            values.push(v);
        }
        done.store(true, Ordering::Release);

        for h in handles {
            h.join().unwrap();
        }
        values.extend(collected.lock().unwrap().iter().copied());
        values.sort_unstable();
        assert_eq!(values, (0..total).collect::<Vec<_>>());
        assert!(!steal.has_tasks());
    }
}

#[cfg(all(nightly, test))]
mod test {
    extern crate test;
    use self::test::Bencher;
    use super::*;

    use crossbeam_utils::Backoff;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    use crate::test_queue::ScBlockPop;

    impl<T> ScBlockPop<T> for super::Queue<T> {
        fn block_pop(&self) -> T {
            let backoff = Backoff::new();
            loop {
                match self.pop() {
                    Some(v) => return v,
                    None => backoff.snooze(),
                }
            }
        }
    }

    #[bench]
    fn single_thread_test(b: &mut Bencher) {
        let q = Queue::new();
        let mut i = 0;
        b.iter(|| {
            // SAFETY: single-threaded benchmark
            unsafe { q.push(i) };
            assert_eq!(q.pop(), Some(i));
            i += 1;
        });
    }

    #[bench]
    fn multi_1p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            let _q = q.clone();
            // in other thread the value should be still 100
            thread::spawn(move || {
                for i in 0..total_work {
                    // SAFETY: this is the only producer of the queue
                    unsafe { _q.push(i) };
                }
            });

            for i in 0..total_work {
                let v = q.block_pop();
                assert_eq!(i, v);
            }
        });
    }

    #[bench]
    fn multi_crossbeam_1p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(crossbeam_queue::SegQueue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            let _q = q.clone();
            // in other thread the value should be still 100
            thread::spawn(move || {
                for i in 0..total_work {
                    _q.push(i);
                }
            });

            for i in 0..total_work {
                let v = q.block_pop();
                assert_eq!(i, v);
            }
        });
    }

    #[bench]
    fn multi_1p2c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            for i in 0..total_work {
                // SAFETY: single producer before the consumers start
                unsafe { q.push(i) };
            }

            let sum = AtomicU64::new(0);
            let threads = 20;
            thread::scope(|s| {
                (0..threads).for_each(|_| {
                    s.spawn(|| {
                        let mut total = 0u64;
                        for _i in 0..total_work / threads {
                            total += q.block_pop() as u64;
                        }
                        sum.fetch_add(total, Ordering::Relaxed);
                    });
                });
            });
            assert!(q.is_empty());
            assert_eq!(
                sum.load(Ordering::Relaxed),
                (0..total_work as u64).sum::<u64>()
            );
        });
    }

    #[bench]
    fn multi_crossbeam_1p2c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(crossbeam_queue::SegQueue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            for i in 0..total_work {
                q.push(i);
            }

            let sum = AtomicU64::new(0);
            let threads = 20;
            thread::scope(|s| {
                (0..threads).for_each(|_| {
                    s.spawn(|| {
                        let mut total = 0u64;
                        for _i in 0..total_work / threads {
                            total += q.block_pop() as u64;
                        }
                        sum.fetch_add(total, Ordering::Relaxed);
                    });
                });
            });
            assert!(q.is_empty());
            assert_eq!(
                sum.load(Ordering::Relaxed),
                (0..total_work as u64).sum::<u64>()
            );
        });
    }

    #[bench]
    fn bulk_1p2c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            for i in 0..total_work {
                // SAFETY: single producer before the consumers start
                unsafe { q.push(i) };
            }

            let total = Arc::new(AtomicUsize::new(0));

            thread::scope(|s| {
                let threads = 20;
                for _ in 0..threads {
                    let q = q.clone();
                    let total = total.clone();
                    s.spawn(move || {
                        while !q.is_empty() {
                            let v = q.bulk_pop();
                            if !v.is_empty() {
                                total.fetch_add(v.len(), Ordering::AcqRel);
                            }
                        }
                    });
                }
            });
            assert!(q.is_empty());
            assert_eq!(total.load(Ordering::Acquire), total_work);
        });
    }
}
