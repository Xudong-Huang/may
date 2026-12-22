//! Index + block-hint mpmc backend, used with the `ring` feature.
//!
//! Both the head and the tail positions are ring indices in `0..SWITCH` plus
//! block hints; only the scalar indices are CASed, so a recycled block address
//! cannot cause pointer ABA. The top bit of each index is a switch flag while
//! the position moves to the next block. Masking off the switch bit always
//! yields the next position (the next block's start during a handoff), so
//! empty checks and range claims do not need to wait for the handoff to
//! finish.

use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::UnsafeCell;
use std::cmp;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::panic::RefUnwindSafe;
use std::ptr;
use std::sync::atomic::Ordering;

use super::{BLOCK_MASK, BLOCK_SIZE};

/// Top bit of a position index, used while the last-slot thread moves the
/// position to the next block.
///
/// The index itself is kept in `0..SWITCH` and wraps to 0 via `INDEX_MASK`.
/// Since `BLOCK_SIZE` divides `SWITCH`, the wrap lands on a block boundary and
/// reuses the same last-slot handoff. This gives ~2^63 pushes on 64-bit and
/// ~2^31 on 32-bit before the numeric index repeats; a thread stalled across a
/// full cycle could still revisit a cached block pointer, the same theoretical
/// ABA window crossbeam accepts on its `usize` fallback.
const SWITCH: usize = 1 << (usize::BITS - 1);

/// Mask that keeps an index in `0..SWITCH`.
const INDEX_MASK: usize = SWITCH - 1;

/// Number of ring positions from `from` to `to`, wrapping at `SWITCH`.
#[inline]
fn wrap_distance(from: usize, to: usize) -> usize {
    to.wrapping_sub(from) & INDEX_MASK
}

/// A slot in a block.
struct Slot<T> {
    /// The value.
    value: UnsafeCell<MaybeUninit<T>>,
    ready: AtomicUsize,
}

impl<T> RefUnwindSafe for Slot<T> {}

/// a block node contains a bunch of items stored in a array
/// this could make the malloc/free not that frequent, also
/// the array could speed up list operations
#[repr(align(64))]
struct BlockNode<T> {
    data: [Slot<T>; BLOCK_SIZE],
    /// Number of slots in this block that have not been read yet.
    used: AtomicUsize,
    next: AtomicPtr<BlockNode<T>>,
    /// Preallocated block after `next`, installed by the last-slot producer
    /// without touching the next block from the slot-0 producer. Any leftover
    /// block is freed with this block.
    spare: AtomicPtr<BlockNode<T>>,
}

/// we don't implement the block node Drop trait
/// the queue is responsible to drop all the items
/// and would call its get() method for the dropping
impl<T> BlockNode<T> {
    /// Allocate the block directly on the heap.
    ///
    /// `Box::new(BlockNode { .. })` first materialises the whole node -
    /// BLOCK_SIZE slots of `T` - on the caller's stack and then moves it to
    /// the heap. With a large `T` on a small coroutine stack that is a
    /// guard-page hit at an arbitrary push, and a coroutine killed by stack
    /// overflow does not unwind, so the queue is left corrupted mid-push
    /// and every later consumer blocks forever.
    ///
    /// `alloc_zeroed` never touches the stack: zeroed memory is a valid
    /// state for every field here (atomics at 0 / null, `MaybeUninit`
    /// slots), and any non-zero field is written through a raw pointer, so
    /// no `BlockNode` value ever exists on the stack. Blocks are freed with
    /// `Box::from_raw`, which pairs with the global allocator used here.
    fn new() -> *mut BlockNode<T> {
        unsafe {
            let layout = std::alloc::Layout::new::<BlockNode<T>>();
            let ptr = std::alloc::alloc_zeroed(layout).cast::<BlockNode<T>>();
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            ptr::addr_of_mut!((*ptr).used).write(AtomicUsize::new(BLOCK_SIZE));
            ptr
        }
    }

    /// write index with data
    #[inline]
    fn set(&self, id: usize, v: T) {
        debug_assert!(id < BLOCK_SIZE);
        unsafe {
            let data = self.data.get_unchecked(id);
            data.value.get().write(MaybeUninit::new(v));

            // mark the data ready; the release store publishes the value
            data.ready.store(1, Ordering::Release);
        }
    }

    #[inline]
    fn get(&self, id: usize) -> T {
        debug_assert!(id < BLOCK_SIZE);
        let data = unsafe { self.data.get_unchecked(id) };
        while data.ready.load(Ordering::Acquire) == 0 {
            std::hint::spin_loop();
        }
        unsafe { data.value.get().read().assume_init() }
    }

    /// make a range of slots read; returns `true` when this call read the
    /// last unread slot of the block, so the caller can free it
    #[inline]
    fn mark_slots_read(&self, size: usize) -> bool {
        // AcqRel so the thread that frees the block sees all the reads from
        // the other threads.
        let old = self.used.fetch_sub(size, Ordering::AcqRel);
        old == size
    }

    /// Return the next block. `push` installs `next` before a block can be
    /// filled or consumed, so the pointer is always non-null.
    #[inline]
    fn next_block(&self) -> *mut BlockNode<T> {
        let next = self.next.load(Ordering::Acquire);
        debug_assert!(!next.is_null());
        next
    }

    #[inline]
    fn copy_to_bulk(&self, start: usize, len: usize) -> SmallVec<[T; BLOCK_SIZE]> {
        let start = start & BLOCK_MASK;
        SmallVec::from_iter((start..start + len).map(|i| self.get(i)))
    }
}

/// Consumer position. `index` is a ring counter in `0..SWITCH` and is the only
/// field used in the reservation CAS, so pointer reuse cannot cause ABA within
/// a cycle. `block` is a hint pointing to the block containing `index`; it is
/// updated under the switch bit.
#[derive(Debug)]
struct Head<T> {
    /// Global index of the next pop (top bit is set while moving blocks).
    index: AtomicUsize,
    /// Block containing the next pop index.
    block: AtomicPtr<BlockNode<T>>,
    /// Non-zero when the current head block is known to be fully claimed by
    /// producers (the tail is in a later block), so `pop` can skip loading the
    /// contended tail index to check for emptiness.
    has_next: AtomicUsize,
}

/// Producer position. `index` is a ring counter in `0..SWITCH` and is the only
/// field used in the claim CAS; `block` is a hint for the current tail block.
///
/// The two fields get separate cache lines, matching `mpsc::Tail`: every
/// producer CASes `index` while `block` is a separately written boundary hint.
#[derive(Debug)]
struct Tail<T> {
    /// Global index of the next push (top bit is set while moving blocks).
    index: CachePadded<AtomicUsize>,
    /// Block that receives the next push.
    block: CachePadded<AtomicPtr<BlockNode<T>>>,
}

/// An unbounded multi-producer, multi-consumer queue.
///
/// With the `ring` feature this uses the ring-index plus block-hint algorithm;
/// see the [`mpmc`](super) module documentation for the theoretical index-wrap
/// ABA caveat.
#[derive(Debug)]
pub struct Queue<T> {
    // ----------------------------------------
    // use for pop
    // Unlike `mpsc::Tail`, `Head` keeps both fields in one `CachePadded`
    // region: every pop touches both, and splitting them measured slower in
    // `spmc`.
    head: CachePadded<Head<T>>,

    // -----------------------------------------
    // use for push
    tail: Tail<T>,

    /// Indicates that dropping a `Queue<T>` may drop values of type `T`.
    _marker: PhantomData<T>,
}

unsafe impl<T: Send> Send for Queue<T> {}
unsafe impl<T: Send> Sync for Queue<T> {}

// The atomic fields contain `UnsafeCell`; `T` is never exposed via `&self`.
impl<T> RefUnwindSafe for Queue<T> {}

impl<T> Queue<T> {
    /// create an mpmc queue
    pub fn new() -> Self {
        let init_block = BlockNode::new();
        let next_block = BlockNode::new();
        unsafe {
            (&*init_block).next.store(next_block, Ordering::Relaxed);
        }
        Queue {
            head: CachePadded::new(Head {
                index: AtomicUsize::new(0),
                block: AtomicPtr::new(init_block),
                has_next: AtomicUsize::new(0),
            }),
            tail: Tail {
                index: CachePadded::new(AtomicUsize::new(0)),
                block: CachePadded::new(AtomicPtr::new(init_block)),
            },
            _marker: PhantomData,
        }
    }

    /// Free a block together with any preallocated spare block it still holds.
    #[inline]
    fn free_block(block_ptr: *mut BlockNode<T>) {
        let spare = unsafe { (*block_ptr).spare.load(Ordering::Acquire) };
        drop(unsafe { Box::from_raw(block_ptr) });
        if !spare.is_null() {
            drop(unsafe { Box::from_raw(spare) });
        }
    }

    /// Install the block after `next_block`, reusing the preallocated spare
    /// block from `block` when available.
    fn install_next_next(block: &BlockNode<T>, next_block: *mut BlockNode<T>) {
        let next = unsafe { &*next_block };
        if next.next.load(Ordering::Acquire).is_null() {
            let spare = block.spare.swap(ptr::null_mut(), Ordering::AcqRel);
            let new_block = if spare.is_null() {
                BlockNode::new()
            } else {
                spare
            };
            if next
                .next
                .compare_exchange(
                    ptr::null_mut(),
                    new_block,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                drop(unsafe { Box::from_raw(new_block) });
            }
        }
    }

    /// push a value to the back of queue
    pub fn push(&self, v: T) {
        let backoff = Backoff::new();
        let mut tail_index = self.tail.index.load(Ordering::Acquire);
        let mut cached_block_start = usize::MAX;
        let mut block_ptr = ptr::null_mut();

        loop {
            if tail_index & SWITCH != 0 {
                backoff.spin();
                tail_index = self.tail.index.load(Ordering::Acquire);
                cached_block_start = usize::MAX;
                continue;
            }

            let block_start = tail_index & !BLOCK_MASK;
            if block_start != cached_block_start {
                block_ptr = self.tail.block.load(Ordering::Acquire);
                cached_block_start = block_start;
            }
            let id = tail_index & BLOCK_MASK;
            // Wrap within `0..SWITCH`. Because BLOCK_SIZE divides SWITCH, the
            // wrap from `SWITCH - 1` to 0 happens at the last slot of a block
            // (`id == BLOCK_MASK`) and uses the normal switch handoff with
            // `new_index` already masked to 0.
            let new_index = (tail_index + 1) & INDEX_MASK;
            let target = if id == BLOCK_MASK {
                new_index | SWITCH
            } else {
                new_index
            };

            match self.tail.index.compare_exchange_weak(
                tail_index,
                target,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let block = unsafe { &*block_ptr };
                    if id == BLOCK_MASK {
                        let next_block = block.next_block();
                        // Fallback for a delayed slot-0 producer. Normally the
                        // next-next block was already preallocated into
                        // `block.spare` at slot 0.
                        Self::install_next_next(block, next_block);
                        self.tail.block.store(next_block, Ordering::Relaxed);
                        self.tail.index.store(new_index, Ordering::Release);
                    } else if id == 0 {
                        // Preallocate the next-next block outside the boundary
                        // handoff, so the last-slot producer does no allocation.
                        // It is stored in this block rather than linked into
                        // the next block: consumers can free the next block
                        // while a delayed slot-0 producer is still running.
                        let spare = BlockNode::new();
                        if block
                            .spare
                            .compare_exchange(
                                ptr::null_mut(),
                                spare,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_err()
                        {
                            drop(unsafe { Box::from_raw(spare) });
                        }
                    }
                    // set the data
                    block.set(id, v);
                    return;
                }
                Err(old) => {
                    tail_index = old;
                    backoff.spin();
                }
            }
        }
    }

    /// pop from the queue, if it's empty return None
    pub fn pop(&self) -> Option<T> {
        let backoff = Backoff::new();
        let mut head_index = self.head.index.load(Ordering::Acquire);

        loop {
            if head_index & SWITCH != 0 {
                // Another consumer is moving the head to the next block.
                backoff.snooze();
                head_index = self.head.index.load(Ordering::Acquire);
                continue;
            }
            if self.head.has_next.load(Ordering::Relaxed) == 0 {
                // Masking off the switch bit always yields the logical next
                // push position, including while a producer is moving blocks.
                let tail_index = self.tail.index.load(Ordering::Acquire) & INDEX_MASK;
                if head_index == tail_index {
                    return None;
                }
            }

            let block_ptr = self.head.block.load(Ordering::Acquire);
            let id = head_index & BLOCK_MASK;
            let new_index = (head_index + 1) & INDEX_MASK;
            let target = if id == BLOCK_MASK {
                new_index | SWITCH
            } else {
                new_index
            };

            match self.head.index.compare_exchange_weak(
                head_index,
                target,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let block = unsafe { &*block_ptr };
                    if id == BLOCK_MASK {
                        let next_block = block.next_block();
                        let tail_index = self.tail.index.load(Ordering::Acquire) & INDEX_MASK;
                        let has_next = wrap_distance(new_index, tail_index) >= BLOCK_SIZE;
                        self.head
                            .has_next
                            .store(has_next as usize, Ordering::Relaxed);
                        self.head.block.store(next_block, Ordering::Relaxed);
                        self.head.index.store(new_index, Ordering::Release);
                    }
                    // Wait for the producer to publish the value, then read it.
                    let v = block.get(id);
                    if block.mark_slots_read(1) {
                        Self::free_block(block_ptr);
                    }
                    return Some(v);
                }
                Err(old) => {
                    head_index = old;
                    backoff.spin();
                }
            }
        }
    }

    /// Pop a batch of elements from the queue, or return an empty vec if the
    /// queue is empty. The batch never crosses a block boundary.
    ///
    /// The returned `SmallVec` stores up to `BLOCK_SIZE` values inline, so
    /// calling this with a large `T` on a small stack can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack.
    ///
    /// If a claimed slot has not been published yet, this may spin until the
    /// producer(s) that reserved the current block's slots publish them.
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        let backoff = Backoff::new();
        let mut head_index = self.head.index.load(Ordering::Acquire);

        loop {
            if head_index & SWITCH != 0 {
                backoff.snooze();
                head_index = self.head.index.load(Ordering::Acquire);
                continue;
            }
            let start = head_index & BLOCK_MASK;
            let (len, tail_index) = if self.head.has_next.load(Ordering::Relaxed) != 0 {
                // The tail is in a later block, so the rest of the head block
                // is fully claimed.
                (BLOCK_SIZE - start, None)
            } else {
                let tail_index = self.tail.index.load(Ordering::Acquire) & INDEX_MASK;
                if head_index == tail_index {
                    return SmallVec::new();
                }
                let available = wrap_distance(head_index, tail_index);
                (cmp::min(available, BLOCK_SIZE - start), Some(tail_index))
            };
            let block_ptr = self.head.block.load(Ordering::Acquire);
            let end = (head_index + len) & INDEX_MASK;
            let crossing = end & BLOCK_MASK == 0;
            let target = if crossing { end | SWITCH } else { end };

            match self.head.index.compare_exchange_weak(
                head_index,
                target,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let block = unsafe { &*block_ptr };
                    if crossing {
                        let next_block = block.next_block();
                        let tail_index = match tail_index {
                            Some(tail_index) => tail_index,
                            None => self.tail.index.load(Ordering::Acquire) & INDEX_MASK,
                        };
                        let has_next = wrap_distance(end, tail_index) >= BLOCK_SIZE;
                        self.head
                            .has_next
                            .store(has_next as usize, Ordering::Relaxed);
                        self.head.block.store(next_block, Ordering::Relaxed);
                        self.head.index.store(end, Ordering::Release);
                    }
                    let value = block.copy_to_bulk(head_index, len);
                    if block.mark_slots_read(len) {
                        Self::free_block(block_ptr);
                    }
                    return value;
                }
                Err(old) => {
                    head_index = old;
                    backoff.spin();
                }
            }
        }
    }

    /// Get an approximate number of elements in the queue.
    ///
    /// The head and tail indices are not snapshotted atomically, so under
    /// concurrent access the returned value may overestimate the length
    /// (e.g. include elements popped between the two loads), but it never
    /// underflows.
    #[inline]
    pub fn len(&self) -> usize {
        let head_index = self.head.index.load(Ordering::Acquire) & INDEX_MASK;
        let tail_index = self.tail.index.load(Ordering::Acquire) & INDEX_MASK;
        wrap_distance(head_index, tail_index)
    }

    /// Check whether the queue is empty, approximately under concurrency.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T> Drop for Queue<T> {
    fn drop(&mut self) {
        // Drain one item at a time. bulk_pop() returns
        // SmallVec<[T; BLOCK_SIZE]>, which reserves BLOCK_SIZE payloads
        // inline on the dropping stack - for a large T that alone can
        // overflow a small coroutine stack. pop() moves one T at a time.
        while self.pop().is_some() {}

        let head_index = self.head.index.load(Ordering::Acquire) & INDEX_MASK;
        let tail_index = self.tail.index.load(Ordering::Acquire) & INDEX_MASK;
        assert_eq!(head_index, tail_index);

        let head = self.head.block.load(Ordering::Acquire);
        let tail = self.tail.block.load(Ordering::Acquire);
        assert_eq!(head, tail);

        let mut block = head;
        while !block.is_null() {
            let next = unsafe { (*block).next.load(Ordering::Acquire) };
            Self::free_block(block);
            block = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize as StdAtomicUsize;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn index_wrap() {
        let q = Queue::<usize>::new();
        let wrap_start = SWITCH - BLOCK_SIZE;
        q.head.index.store(wrap_start, Ordering::Relaxed);
        q.tail.index.store(wrap_start, Ordering::Relaxed);

        let total = BLOCK_SIZE * 2 + 5;
        for i in 0..total {
            q.push(i);
        }
        assert_eq!(q.len(), total);
        assert_eq!(q.pop(), Some(0));
        assert_eq!(q.len(), total - 1);

        let mut got = vec![0];
        while got.len() < total {
            let v = q.bulk_pop();
            assert!(!v.is_empty());
            got.extend(v);
        }
        assert_eq!(got, (0..total).collect::<Vec<_>>());
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn concurrent_wrap() {
        let q = Arc::new(Queue::<usize>::new());
        let wrap_start = SWITCH - BLOCK_SIZE;
        q.head.index.store(wrap_start, Ordering::Relaxed);
        q.tail.index.store(wrap_start, Ordering::Relaxed);

        let total = BLOCK_SIZE * 4;
        let producers = 2;
        let per_producer = total / producers;
        let sum = StdAtomicUsize::new(0);

        thread::scope(|s| {
            for p in 0..producers {
                let q = q.clone();
                s.spawn(move || {
                    let start = p * per_producer;
                    for v in start..start + per_producer {
                        q.push(v);
                    }
                });
            }
            for _ in 0..2 {
                let q = q.clone();
                let sum = &sum;
                s.spawn(move || {
                    for _ in 0..per_producer {
                        loop {
                            if let Some(v) = q.pop() {
                                sum.fetch_add(v, Ordering::Relaxed);
                                break;
                            }
                            thread::yield_now();
                        }
                    }
                });
            }
        });

        assert_eq!(sum.load(Ordering::Relaxed), (0..total).sum::<usize>());
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn drop_drops_every_value_once_across_wrap() {
        struct DropCounter(Arc<StdAtomicUsize>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(StdAtomicUsize::new(0));
        let q = Queue::<DropCounter>::new();
        let wrap_start = SWITCH - BLOCK_SIZE;
        q.head.index.store(wrap_start, Ordering::Relaxed);
        q.tail.index.store(wrap_start, Ordering::Relaxed);

        let total = BLOCK_SIZE * 2 + 5;
        for _ in 0..total {
            q.push(DropCounter(dropped.clone()));
        }
        let keep = BLOCK_SIZE + 3;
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
