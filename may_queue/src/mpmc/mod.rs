//! An unbounded multi-producer, multi-consumer queue.
//!
//! Two backends are available, selected by the `ring` feature:
//!
//! * By default, all targets use the packed-pointer algorithm (`legacy`). Both
//!   the tail and the head pack a block pointer, slot id, and switch bit into
//!   one atomic word; a stalled thread can observe pointer ABA if a freed
//!   block address is reused at the same slot id. Hardware behaves correctly
//!   because the packed word encodes the full position, while strict
//!   provenance tools such as Miri may report the recycled pointer.
//!   `len`/`is_empty` use separate block-start atomics and never dereference a
//!   block loaded from the packed positions.
//! * With the `ring` feature, the ring-index plus block-hint algorithm
//!   (`ring`) is used instead. It only needs `usize` atomics and avoids pointer
//!   packing. Its indices wrap every ~2^31 pushes on 32-bit; a thread stalled
//!   across a full cycle could revisit a block pointer, the same theoretical
//!   ABA window crossbeam accepts on its `usize` fallback.
//!
//! Slots carry a ready flag: a producer claims a slot by advancing the tail
//! and then publishes the value, so a consumer that has claimed the matching
//! head position may need to wait until that value is written. Blocks are
//! reference-counted by their unread slot count, and the consumer that reads
//! the last slot of a block frees it.
//!
//! The shared [`Queue`] is `Send` and `Sync` for `T: Send`, so producers and
//! consumers can share it directly (like `crossbeam_queue::SegQueue`); there
//! are no split handles.

#[cfg(not(feature = "ring"))]
mod legacy;
#[cfg(feature = "ring")]
mod ring;

#[cfg(not(feature = "ring"))]
pub use legacy::Queue;
#[cfg(feature = "ring")]
pub use ring::Queue;

/// Number of slots in each block.
const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;
/// Mask for the slot offset within a block.
const BLOCK_MASK: usize = BLOCK_SIZE - 1;
/// Log2 of [`BLOCK_SIZE`].
const BLOCK_SHIFT: usize = 6;

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Queue::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize as StdAtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn queue_traits() {
        fn is_send<S: Send>() {}
        fn is_sync<S: Sync>() {}
        fn is_debug<S: std::fmt::Debug>() {}
        fn is_unwind<S: std::panic::RefUnwindSafe>() {}
        is_send::<Queue<usize>>();
        is_sync::<Queue<usize>>();
        // `T: Send` is enough even when `T` is `!Sync`
        is_send::<Queue<std::cell::Cell<u8>>>();
        is_sync::<Queue<std::cell::Cell<u8>>>();
        is_debug::<Queue<*mut ()>>();
        is_unwind::<Queue<*mut ()>>();
        is_unwind::<Queue<&'static mut ()>>();
    }

    #[test]
    fn queue_boundaries() {
        for total in [0usize, 1, 2, 31, 32, 33, 63, 64, 65, 100] {
            let q = Queue::new();
            for i in 0..total {
                q.push(i);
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
    fn interleaved_push_pop() {
        let q = Queue::new();
        let mut next_push = 0usize;
        let mut got = Vec::new();
        for round in 0..200usize {
            q.push(next_push);
            next_push += 1;
            if round % 3 == 0 {
                q.push(next_push);
                next_push += 1;
            }
            if round % 2 == 0 {
                if let Some(v) = q.pop() {
                    got.push(v);
                }
            }
        }
        while let Some(v) = q.pop() {
            got.push(v);
        }
        assert_eq!(got, (0..next_push).collect::<Vec<_>>());
        assert!(q.is_empty());
    }

    #[test]
    fn reuse_after_empty() {
        let q = Queue::new();
        for round in 0..4usize {
            let total = BLOCK_SIZE * (round + 1) + round;
            for i in 0..total {
                q.push(i);
            }
            assert_eq!(q.len(), total);
            for i in 0..total {
                assert_eq!(q.pop(), Some(i));
            }
            assert_eq!(q.pop(), None);
            assert_eq!(q.len(), 0);
            assert!(q.is_empty());
        }

        for round in 0..3usize {
            let total = BLOCK_SIZE * 2 + round;
            for i in 0..total {
                q.push(i);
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
            assert!(q.is_empty());
            assert_eq!(q.len(), 0);
            assert_eq!(q.pop(), None);
        }
    }

    #[test]
    fn bulk_pop_boundaries() {
        let q = Queue::new();
        for i in 0..100 {
            q.push(i);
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
                kept.push(q.pop().unwrap());
            }
            assert_eq!(dropped.load(Ordering::SeqCst), 0);
            drop(q);
            assert_eq!(dropped.load(Ordering::SeqCst), total - keep);
            drop(kept);
            assert_eq!(dropped.load(Ordering::SeqCst), total);
        }
    }

    #[test]
    fn multi_producer_consumer() {
        let q = Arc::new(Queue::<usize>::new());
        let producers = 4usize;
        let per_producer = if cfg!(miri) { 50 } else { 2_000 };
        let total = producers * per_producer;

        let mut producers_handles = Vec::new();
        for p in 0..producers {
            let q = q.clone();
            producers_handles.push(thread::spawn(move || {
                for i in 0..per_producer {
                    q.push(p * per_producer + i);
                }
            }));
        }

        let done = Arc::new(AtomicBool::new(false));
        let mut consumer_handles = Vec::new();
        for _ in 0..4 {
            let q = q.clone();
            let done = done.clone();
            consumer_handles.push(thread::spawn(move || {
                let mut count = 0usize;
                let mut sum = 0usize;
                loop {
                    match q.pop() {
                        Some(v) => {
                            count += 1;
                            sum += v;
                        }
                        None => {
                            if done.load(Ordering::Acquire) && q.is_empty() {
                                break;
                            }
                            thread::yield_now();
                        }
                    }
                }
                (count, sum)
            }));
        }

        for h in producers_handles {
            h.join().unwrap();
        }
        done.store(true, Ordering::Release);

        let mut count = 0usize;
        let mut sum = 0usize;
        for h in consumer_handles {
            let (c, s) = h.join().unwrap();
            count += c;
            sum += s;
        }
        assert_eq!(count, total);
        assert_eq!(sum, (0..total).sum::<usize>());
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn multi_consumer_bulk_pop() {
        let q = Arc::new(Queue::<usize>::new());
        let producers = 2usize;
        let per_producer = if cfg!(miri) { 60 } else { 2_000 };
        let total = producers * per_producer;

        let mut producers_handles = Vec::new();
        for p in 0..producers {
            let q = q.clone();
            producers_handles.push(thread::spawn(move || {
                for i in 0..per_producer {
                    q.push(p * per_producer + i);
                }
            }));
        }

        let done = Arc::new(AtomicBool::new(false));
        let mut consumer_handles = Vec::new();
        for _ in 0..3 {
            let q = q.clone();
            let done = done.clone();
            consumer_handles.push(thread::spawn(move || {
                let mut values = Vec::new();
                loop {
                    let v = q.bulk_pop();
                    if !v.is_empty() {
                        values.extend(v);
                        continue;
                    }
                    if done.load(Ordering::Acquire) && q.is_empty() {
                        break;
                    }
                    thread::yield_now();
                }
                values
            }));
        }

        for h in producers_handles {
            h.join().unwrap();
        }
        done.store(true, Ordering::Release);

        let mut values = Vec::new();
        for h in consumer_handles {
            values.extend(h.join().unwrap());
        }
        values.sort_unstable();
        assert_eq!(values, (0..total).collect::<Vec<_>>());
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn len_never_exceeds_pushes() {
        const PRODUCERS: usize = 4;
        let per_producer = if cfg!(miri) { 50 } else { 2_000 };
        let total = PRODUCERS * per_producer;

        let q = Arc::new(Queue::<usize>::new());
        let stop = Arc::new(AtomicBool::new(false));
        let observer_q = q.clone();
        let observer_stop = stop.clone();
        let observer = thread::spawn(move || {
            while !observer_stop.load(Ordering::Relaxed) {
                let len = observer_q.len();
                assert!(len <= total, "len {len} exceeded total pushes {total}");
                let _ = observer_q.is_empty();
                thread::yield_now();
            }
        });

        let mut producers = Vec::new();
        for p in 0..PRODUCERS {
            let q = q.clone();
            producers.push(thread::spawn(move || {
                for i in 0..per_producer {
                    q.push(p * per_producer + i);
                }
            }));
        }

        let mut sum = 0usize;
        let mut count = 0usize;
        while count < total {
            if let Some(v) = q.pop() {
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
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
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

    impl<T: Send> ScBlockPop<T> for super::Queue<T> {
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

        for i in 0..100 {
            assert_eq!(q.pop(), Some(i));
        }
        assert_eq!(q.pop(), None);
        assert_eq!(q.len(), 0);
    }

    #[bench]
    fn single_thread_test(b: &mut Bencher) {
        let q = Queue::new();
        let mut i = 0;
        b.iter(|| {
            q.push(i);
            assert_eq!(q.pop(), Some(i));
            i += 1;
        });
    }

    #[bench]
    fn single_crossbeam_test(b: &mut Bencher) {
        let q = crossbeam_queue::SegQueue::new();
        let mut i = 0;
        b.iter(|| {
            q.push(i);
            assert_eq!(q.pop(), Some(i));
            i += 1;
        });
    }

    #[bench]
    fn multi_1p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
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
    fn multi_crossbeam_1p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(crossbeam_queue::SegQueue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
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
    fn multi_1p2c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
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
    fn multi_crossbeam_1p2c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(crossbeam_queue::SegQueue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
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
    fn multi_4p4c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            let threads = 4;
            let per_thread = total_work / threads;

            let sum = AtomicU64::new(0);
            thread::scope(|s| {
                for i in 0..threads {
                    let q = q.clone();
                    s.spawn(move || {
                        let start = i * per_thread;
                        for v in start..start + per_thread {
                            q.push(v);
                        }
                    });
                }
                for _ in 0..threads {
                    let q = q.clone();
                    let sum = &sum;
                    s.spawn(move || {
                        let mut total = 0u64;
                        for _ in 0..per_thread {
                            total += q.block_pop() as u64;
                        }
                        sum.fetch_add(total, Ordering::Relaxed);
                    });
                }
            });
            assert!(q.is_empty());
            assert_eq!(
                sum.load(Ordering::Relaxed),
                (0..total_work as u64).sum::<u64>()
            );
        });
    }

    #[bench]
    fn multi_crossbeam_4p4c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(crossbeam_queue::SegQueue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            let threads = 4;
            let per_thread = total_work / threads;

            let sum = AtomicU64::new(0);
            thread::scope(|s| {
                for i in 0..threads {
                    let q = q.clone();
                    s.spawn(move || {
                        let start = i * per_thread;
                        for v in start..start + per_thread {
                            q.push(v);
                        }
                    });
                }
                for _ in 0..threads {
                    let q = q.clone();
                    let sum = &sum;
                    s.spawn(move || {
                        let mut total = 0u64;
                        for _ in 0..per_thread {
                            total += q.block_pop() as u64;
                        }
                        sum.fetch_add(total, Ordering::Relaxed);
                    });
                }
            });
            assert!(q.is_empty());
            assert_eq!(
                sum.load(Ordering::Relaxed),
                (0..total_work as u64).sum::<u64>()
            );
        });
    }

    #[bench]
    fn bulk_1p1c_bench(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            let _q = q.clone();
            thread::spawn(move || {
                for i in 0..total_work {
                    _q.push(i);
                }
            });

            let mut size = 0;
            while size < total_work {
                let v = q.bulk_pop();
                for (start, i) in v.iter().enumerate() {
                    assert_eq!(*i, start + size);
                }
                size += v.len();
            }
        });
    }

    #[bench]
    fn bulk_4p4c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            let threads = 4;
            let per_thread = total_work / threads;

            let total = Arc::new(AtomicUsize::new(0));
            thread::scope(|s| {
                for i in 0..threads {
                    let q = q.clone();
                    s.spawn(move || {
                        let start = i * per_thread;
                        for v in start..start + per_thread {
                            q.push(v);
                        }
                    });
                }
                for _ in 0..threads {
                    let q = q.clone();
                    let total = total.clone();
                    s.spawn(move || {
                        while total.load(Ordering::Acquire) < total_work {
                            let v = q.bulk_pop();
                            if !v.is_empty() {
                                total.fetch_add(v.len(), Ordering::AcqRel);
                            } else {
                                thread::yield_now();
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
