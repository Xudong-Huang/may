//! An unbounded multi-producer, single-consumer queue and channel.
//!
//! Two backends are available, selected by the `ring` feature:
//!
//! * By default, all targets use the original packed-pointer tail algorithm
//!   (`legacy`), the fastest measured implementation. The tail packs a block
//!   pointer, slot id, and switch bit into one atomic word; a stalled producer
//!   can observe pointer ABA if a freed block address is reused at the same
//!   slot id. Hardware behaves correctly because the packed word encodes the
//!   full position, while strict-provenance tools such as Miri may report the
//!   recycled pointer. `len`/`is_empty`/`peek` use a separate block-start
//!   atomic and never dereference a block loaded from the packed tail.
//! * With the `ring` feature, the ring-index plus block-hint algorithm
//!   (`ring`) is used instead. It only needs `usize` atomics and avoids pointer
//!   packing. Its index wraps every ~2^31 pushes on 32-bit; a thread stalled
//!   across a full cycle could revisit a block pointer, the same theoretical
//!   ABA window crossbeam accepts on its `usize` fallback.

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
use std::sync::Arc;

/// Number of slots in each block.
const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;
/// Mask for the slot offset within a block.
const BLOCK_MASK: usize = BLOCK_SIZE - 1;
/// Log2 of [`BLOCK_SIZE`].
const BLOCK_SHIFT: usize = 6;
/// Number of `spin_loop` iterations `pop`/`bulk_pop` wait for a just-claimed
/// slot to become ready before consulting the tail index.
///
/// The producer claims a slot with the tail CAS and marks it ready a few
/// instructions later. Reading the tail to decide empty/claimed while the
/// consumer is chasing the producer touches the producer's hot tail cache
/// line, forcing a cross-core transfer on every push; a short ready spin
/// resolves the common case without touching the tail.
const READY_SPINS: usize = 4;

/// The producing half of a split [`Queue`]. It is cloneable, `Send`, and
/// `Sync` for `T: Send`, so multiple producers can share it and push safely.
pub struct Sender<T> {
    queue: Arc<Queue<T>>,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Sender {
            queue: self.queue.clone(),
        }
    }
}

// Matches `std::sync::mpsc`: `Debug` does not require `T: Debug`.
impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sender {{ .. }}")
    }
}

// Matching `std::sync::mpsc`, both halves are unwind-safe regardless of `T`.
impl<T> std::panic::UnwindSafe for Sender<T> {}
impl<T> std::panic::RefUnwindSafe for Sender<T> {}

/// The consuming half of a split [`Queue`]. It is `Send` but not `Sync`.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<may_queue::mpsc::Receiver<i32>>();
/// ```
pub struct Receiver<T> {
    queue: Arc<Queue<T>>,
    // `Cell<bool>` is `!Sync`, keeping `Receiver` `!Sync`, and records an
    // active `peek_with` so reentrant pops cannot invalidate its reference.
    peeking: Cell<bool>,
}

/// Clears the receiver's active-peek flag when `peek_with` returns or panics.
struct PeekGuard<'a>(&'a Cell<bool>);

impl Drop for PeekGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

// Matching `std::sync::mpsc`, `Debug` and unwind safety are unconditional; the
// `Cell<bool>` peeking flag on `Receiver` only makes it `!Sync`.
impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Receiver {{ .. }}")
    }
}

impl<T> std::panic::UnwindSafe for Receiver<T> {}
impl<T> std::panic::RefUnwindSafe for Receiver<T> {}

impl<T> Sender<T> {
    /// Push a value to the queue.
    pub fn push(&self, v: T) {
        self.queue.push(v)
    }

    /// The number of elements in the queue, approximate under concurrency.
    ///
    /// The value is approximate under concurrency and never underflows; see
    /// [`Queue::len`].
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
    ///
    /// Panics if called while a [`Self::peek_with`] closure is running.
    pub fn pop(&self) -> Option<T> {
        assert!(
            !self.peeking.get(),
            "pop cannot run while peek_with is active"
        );
        // SAFETY: `Receiver` is `!Sync` and not cloneable, so `&self` cannot
        // be shared with another thread and no other consumer can run
        // concurrently.
        unsafe { self.queue.pop() }
    }

    /// Pop all the currently available values, up to one block's worth.
    ///
    /// The returned `SmallVec` stores up to `BLOCK_SIZE` values inline, so
    /// calling this with a large `T` on a small stack can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack.
    ///
    /// If the head slot has not been published yet, this may spin until the
    /// producer(s) that reserved the current block's slots publish them.
    ///
    /// Panics if called while a [`Self::peek_with`] closure is running.
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        assert!(
            !self.peeking.get(),
            "bulk_pop cannot run while peek_with is active"
        );
        // SAFETY: `Receiver` is `!Sync` and not cloneable, so `&self` cannot
        // be shared with another thread and no other consumer can run
        // concurrently.
        unsafe { self.queue.bulk_pop() }
    }

    /// Peek at the head value without popping it.
    ///
    /// The returned reference borrows `self` mutably, so `pop`/`bulk_pop`
    /// cannot run while it is alive.
    ///
    /// ```compile_fail
    /// use may_queue::mpsc::channel;
    ///
    /// let (tx, mut rx) = channel::<i32>();
    /// tx.push(1);
    /// let v = rx.peek();
    /// let _ = rx.pop();
    /// assert!(v.is_some());
    /// ```
    pub fn peek(&mut self) -> Option<&T> {
        // SAFETY: `Receiver` is `!Sync`, and `&mut self` makes `self` the
        // unique consumer access, so no pop/bulk_pop can run while the borrow
        // is alive. The producer only writes tail slots and cannot free the
        // head block.
        unsafe { self.queue.peek() }
    }

    /// Call `f` with a reference to the head value without popping it.
    ///
    /// Returns `None` if the queue is empty. The reference is only valid for
    /// the duration of `f`, so no mutable receiver binding is needed; calling
    /// `pop`, `bulk_pop`, or `peek_with` from inside `f` panics.
    pub fn peek_with<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&T) -> R,
    {
        if self.peeking.get() {
            panic!("peek_with is not reentrant");
        }
        self.peeking.set(true);
        let _guard = PeekGuard(&self.peeking);
        // SAFETY: `Receiver` is `!Sync` and `peeking` stays set while `f`
        // holds the reference, so pop/bulk_pop cannot run. The producer only
        // writes tail slots and cannot free the head block.
        unsafe { self.queue.peek().map(f) }
    }

    /// The number of elements in the queue, approximate under concurrency.
    ///
    /// The value is approximate under concurrency and never underflows; see
    /// [`Queue::len`].
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Check if the queue is empty, approximate under concurrency.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

impl<T> Queue<T> {
    /// Split the queue into a multi-producer [`Sender`] and a single-consumer
    /// [`Receiver`].
    pub fn split(self) -> (Sender<T>, Receiver<T>) {
        let queue = Arc::new(self);
        (
            Sender {
                queue: queue.clone(),
            },
            Receiver {
                queue,
                peeking: Cell::new(false),
            },
        )
    }
}

/// Create a new multi-producer, single-consumer channel.
pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
    Queue::new().split()
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Queue::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize as StdAtomicUsize;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn split_traits() {
        fn is_send<S: Send>() {}
        fn is_sync<S: Sync>() {}
        fn is_clone<S: Clone>() {}
        fn is_debug<S: std::fmt::Debug>() {}
        fn is_unwind<S: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        is_send::<Sender<usize>>();
        is_sync::<Sender<usize>>();
        is_clone::<Sender<usize>>();
        is_send::<Receiver<usize>>();
        // `T: Send` is enough even when `T` is `!Sync`
        is_send::<Sender<std::cell::Cell<u8>>>();
        is_sync::<Sender<std::cell::Cell<u8>>>();
        is_send::<Receiver<std::cell::Cell<u8>>>();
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
    fn split_multi_producer() {
        let (tx, rx) = channel::<usize>();
        let tx2 = tx.clone();
        let h1 = thread::spawn(move || {
            for i in 0..500usize {
                tx.push(i);
            }
        });
        let h2 = thread::spawn(move || {
            for i in 500..1000usize {
                tx2.push(i);
            }
        });

        let mut count = 0;
        let mut sum = 0;
        while count < 1000 {
            if let Some(v) = rx.pop() {
                assert!(v < 1000);
                count += 1;
                sum += v;
            }
        }
        h1.join().unwrap();
        h2.join().unwrap();
        assert_eq!(sum, (0..1000).sum::<usize>());
    }

    #[test]
    fn queue_peek() {
        let q = Queue::<usize>::new();
        // SAFETY: single consumer on this thread
        assert_eq!(unsafe { q.peek() }, None);
        q.push(1);
        // SAFETY: single consumer, no pop while the reference is held
        assert_eq!(unsafe { q.peek() }, Some(&1));
        assert_eq!(unsafe { q.pop() }, Some(1));
        // SAFETY: single consumer on this thread
        assert_eq!(unsafe { q.peek() }, None);
    }

    #[test]
    fn receiver_peek() {
        let (tx, mut rx) = channel::<usize>();
        assert_eq!(rx.peek(), None);
        tx.push(7);
        assert_eq!(rx.peek(), Some(&7));
        assert_eq!(rx.peek(), Some(&7));
        assert_eq!(rx.pop(), Some(7));
        assert_eq!(rx.peek(), None);
    }

    #[test]
    fn receiver_peek_with() {
        let (tx, rx) = channel::<String>();
        assert_eq!(rx.peek_with(|v| v.len()), None);
        tx.push("hello".to_string());
        assert_eq!(rx.peek_with(|v| v.len()), Some(5));
        assert_eq!(rx.peek_with(|v| v.clone()), Some("hello".to_string()));
        assert_eq!(rx.pop(), Some("hello".to_string()));
        assert!(rx.peek_with(|_| ()).is_none());

        // Reentrant pop and closure panics panic/clean up without wedging the
        // receiver.
        tx.push("world".to_string());
        let reentrant =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rx.peek_with(|_| rx.pop())));
        assert!(reentrant.is_err());
        let reentrant_bulk = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.peek_with(|_| rx.bulk_pop())
        }));
        assert!(reentrant_bulk.is_err());
        let nested = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.peek_with(|_| rx.peek_with(|_| ()))
        }));
        assert!(nested.is_err());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.peek_with(|_| -> () { panic!("boom") })
        }));
        assert!(panicked.is_err());
        assert_eq!(rx.pop(), Some("world".to_string()));
    }

    #[test]
    fn receiver_bulk_pop() {
        let (tx, rx) = channel::<usize>();
        let total = BLOCK_SIZE + 3;
        for i in 0..total {
            tx.push(i);
        }
        let v = rx.bulk_pop();
        assert_eq!(v.len(), BLOCK_SIZE);
        for (i, item) in v.iter().enumerate() {
            assert_eq!(*item, i);
        }
        let v = rx.bulk_pop();
        assert_eq!(
            v.iter().copied().collect::<Vec<_>>(),
            (BLOCK_SIZE..total).collect::<Vec<_>>()
        );
        assert!(rx.bulk_pop().is_empty());
    }

    #[test]
    fn queue_bulk_pop_no_delay() {
        let q = Queue::<usize>::new();
        // SAFETY: single consumer on this thread
        assert!(unsafe { q.bulk_pop_no_delay() }.is_empty());
        let total = BLOCK_SIZE * 2 + 3;
        for i in 0..total {
            q.push(i);
        }
        let mut got = Vec::new();
        loop {
            // SAFETY: single consumer on this thread
            let v = unsafe { q.bulk_pop_no_delay() };
            if v.is_empty() {
                break;
            }
            got.extend(v);
        }
        assert_eq!(got, (0..total).collect::<Vec<_>>());
        assert_eq!(q.len(), 0);
    }

    struct DropCounter(Arc<StdAtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn drop_drops_every_value_once() {
        let sizes = [
            0usize,
            1,
            BLOCK_SIZE - 1,
            BLOCK_SIZE,
            BLOCK_SIZE + 1,
            BLOCK_SIZE * 2,
            BLOCK_SIZE * 2 + 1,
            BLOCK_SIZE * 2 + 5,
        ];
        for total in sizes {
            let dropped = Arc::new(StdAtomicUsize::new(0));
            let q = Queue::<DropCounter>::new();
            for _ in 0..total {
                q.push(DropCounter(dropped.clone()));
            }
            let keep = total / 2;
            let mut kept = Vec::with_capacity(keep);
            for _ in 0..keep {
                // SAFETY: single consumer in this test
                kept.push(unsafe { q.pop() }.unwrap());
            }
            assert_eq!(dropped.load(Ordering::SeqCst), 0);
            drop(q);
            assert_eq!(dropped.load(Ordering::SeqCst), total - keep);
            drop(kept);
            assert_eq!(dropped.load(Ordering::SeqCst), total);
        }
    }

    #[test]
    fn len_never_exceeds_pushes() {
        const PRODUCERS: usize = 4;
        let per_producer = if cfg!(miri) { 50 } else { 2_000 };
        let total = PRODUCERS * per_producer;

        let (tx, rx) = channel::<usize>();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observer_tx = tx.clone();
        let observer_stop = stop.clone();
        let observer = thread::spawn(move || {
            while !observer_stop.load(Ordering::Relaxed) {
                let len = observer_tx.len();
                assert!(len <= total, "len {len} exceeded total pushes {total}");
                thread::yield_now();
            }
        });

        let mut producers = Vec::new();
        for p in 0..PRODUCERS {
            let tx = tx.clone();
            producers.push(thread::spawn(move || {
                for i in 0..per_producer {
                    tx.push(p * per_producer + i);
                }
            }));
        }
        drop(tx);

        let mut sum = 0usize;
        let mut count = 0usize;
        while count < total {
            if let Some(v) = rx.pop() {
                count += 1;
                sum += v;
            } else {
                thread::yield_now();
            }
        }
        for producer in producers {
            producer.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        observer.join().unwrap();

        assert_eq!(sum, (0..total).sum::<usize>());
        assert!(rx.is_empty());
        assert_eq!(rx.len(), 0);
    }
}

#[cfg(all(nightly, test))]
mod test {
    extern crate test;
    use self::test::Bencher;
    use super::*;

    use crossbeam_utils::Backoff;
    use std::sync::Arc;
    use std::thread;

    use crate::test_queue::ScBlockPop;

    impl<T: Send> ScBlockPop<T> for super::Queue<T> {
        fn block_pop(&self) -> T {
            let backoff = Backoff::new();
            loop {
                // SAFETY: tests/benches use a single consumer
                match unsafe { self.pop() } {
                    Some(v) => return v,
                    None => backoff.snooze(),
                }
            }
        }
    }

    impl<T: Send> ScBlockPop<T> for crossbeam_queue::SegQueue<T> {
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

    #[test]
    fn queue_sanity() {
        let q = Queue::<usize>::new();
        assert_eq!(q.len(), 0);
        for i in 0..100 {
            q.push(i);
        }
        assert_eq!(q.len(), 100);
        // println!("{q:?}");

        for i in 0..100 {
            // SAFETY: single consumer
            assert_eq!(unsafe { q.pop() }, Some(i));
        }
        // SAFETY: single consumer
        assert_eq!(unsafe { q.pop() }, None);
        assert_eq!(q.len(), 0);
    }

    #[bench]
    fn single_thread_test(b: &mut Bencher) {
        let q = Queue::new();
        let mut i = 0;
        b.iter(|| {
            q.push(i);
            // SAFETY: single consumer benchmark
            assert_eq!(unsafe { q.pop() }, Some(i));
            i += 1;
        });
    }

    #[bench]
    fn single_thread_bulk_pop_test(b: &mut Bencher) {
        let q = Queue::new();
        let mut i = 0;
        b.iter(|| {
            q.push(i);
            // SAFETY: single consumer benchmark
            let v = unsafe { q.bulk_pop() };
            assert_eq!(v.as_slice(), &[i]);
            i += 1;
        });
    }

    #[bench]
    fn single_thread_bulk_pop_no_delay_test(b: &mut Bencher) {
        let q = Queue::new();
        let mut i = 0;
        b.iter(|| {
            q.push(i);
            // SAFETY: single consumer benchmark
            let v = unsafe { q.bulk_pop_no_delay() };
            assert_eq!(v.as_slice(), &[i]);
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
    fn multi_crossbeam_1p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(crossbeam_queue::SegQueue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            let _q = q.clone();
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
    fn multi_2p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            let mut total = 0u64;

            thread::scope(|s| {
                let threads = 20;
                for i in 0..threads {
                    let q = q.clone();
                    s.spawn(move || {
                        let len = total_work / threads;
                        let start = i * len;
                        for v in start..start + len {
                            q.push(v);
                        }
                    });
                }
                s.spawn(|| {
                    for _ in 0..total_work {
                        total += q.block_pop() as u64;
                    }
                });
            });
            assert!(q.is_empty());
            assert_eq!(total, (0..total_work as u64).sum::<u64>());
        });
    }

    #[bench]
    fn multi_crossbeam_2p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(crossbeam_queue::SegQueue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            let mut total = 0u64;

            thread::scope(|s| {
                let threads = 20;
                for i in 0..threads {
                    let q = q.clone();
                    s.spawn(move || {
                        let len = total_work / threads;
                        let start = i * len;
                        for v in start..start + len {
                            q.push(v);
                        }
                    });
                }
                s.spawn(|| {
                    for _i in 0..total_work {
                        total += q.block_pop() as u64;
                    }
                });
            });
            assert!(q.is_empty());
            assert_eq!(total, (0..total_work as u64).sum::<u64>());
        });
    }

    #[bench]
    fn bulk_pop_1p1c_bench(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            let _q = q.clone();
            // in other thread the value should be still 100
            thread::spawn(move || {
                for i in 0..total_work {
                    _q.push(i);
                }
            });

            let mut size = 0;
            while size < total_work {
                // SAFETY: single consumer benchmark
                let v = unsafe { q.bulk_pop() };
                for (start, i) in v.iter().enumerate() {
                    assert_eq!(*i, start + size);
                }
                size += v.len();
            }
        });
    }

    #[bench]
    fn bulk_pop_no_delay_1p1c_bench(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            let _q = q.clone();
            // in other thread the value should be still 100
            thread::spawn(move || {
                for i in 0..total_work {
                    _q.push(i);
                }
            });

            let mut size = 0;
            while size < total_work {
                // SAFETY: single consumer benchmark
                let v = unsafe { q.bulk_pop_no_delay() };
                for (start, i) in v.iter().enumerate() {
                    assert_eq!(*i, start + size);
                }
                size += v.len();
            }
        });
    }

    #[bench]
    fn bulk_2p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            let mut total = 0u64;

            thread::scope(|s| {
                let threads = 20;
                for i in 0..threads {
                    let q = q.clone();
                    s.spawn(move || {
                        let len = total_work / threads;
                        let start = i * len;
                        for v in start..start + len {
                            q.push(v);
                        }
                    });
                }
                s.spawn(|| {
                    let mut size = 0;
                    while size < total_work {
                        // SAFETY: single consumer thread
                        let v = unsafe { q.bulk_pop() };
                        size += v.len();
                        for data in v {
                            total += data as u64;
                        }
                    }
                });
            });
            assert!(q.is_empty());
            assert_eq!(total, (0..total_work as u64).sum::<u64>());
        });
    }

    #[bench]
    fn bulk_pop_no_delay_2p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            let mut total = 0u64;

            thread::scope(|s| {
                let threads = 20;
                for i in 0..threads {
                    let q = q.clone();
                    s.spawn(move || {
                        let len = total_work / threads;
                        let start = i * len;
                        for v in start..start + len {
                            q.push(v);
                        }
                    });
                }
                s.spawn(|| {
                    let mut size = 0;
                    while size < total_work {
                        // SAFETY: single consumer thread
                        let v = unsafe { q.bulk_pop_no_delay() };
                        size += v.len();
                        for data in v {
                            total += data as u64;
                        }
                    }
                });
            });
            assert!(q.is_empty());
            assert_eq!(total, (0..total_work as u64).sum::<u64>());
        });
    }
}
