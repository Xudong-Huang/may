//! Index + block-hint spmc backend, used with the `ring` feature.
//!
//! The head position is a ring index in `0..HEAD_HAS_NEXT` plus a block hint;
//! only the scalar index is CASed, so a recycled block address cannot cause
//! pointer ABA. The top bit of the index is a switch flag while the head moves
//! to the next block, and the bit below it is the `HEAD_HAS_NEXT` hint.

use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::panic::RefUnwindSafe;
use std::ptr;
use std::sync::atomic::Ordering;

use super::{BLOCK_MASK, BLOCK_SIZE};

/// High bit of `Head::index` used while a consumer moves the head pointer to
/// the next block. It prevents other consumers from reserving slots until the
/// block pointer is updated.
///
/// The index itself is kept in `0..HEAD_HAS_NEXT` and wraps to 0 via
/// `INDEX_MASK`. Since `BLOCK_SIZE` divides `HEAD_HAS_NEXT`, the wrap lands on
/// a block boundary and reuses the same last-slot handoff. This gives ~2^62
/// pushes on 64-bit and ~2^30 on 32-bit before the numeric index repeats; a
/// thread stalled across a full cycle could still revisit a cached block
/// pointer, the same theoretical ABA window crossbeam accepts on its `usize`
/// fallback.
const HEAD_SWITCH: usize = 1 << (usize::BITS - 1);

/// Bit below `HEAD_SWITCH`, set when the current head block is known to be
/// fully pushed by the producer (the `has_next` hint from `mpmc`).
///
/// When set, `pop`/`local_pop`/`bulk_pop` can consume the remaining slots of
/// the head block without loading the producer-hot tail index. The flag
/// travels in the head index word so it is CASed together with the head
/// position.
const HEAD_HAS_NEXT: usize = 1 << (usize::BITS - 2);

/// Mask that keeps an index in `0..HEAD_HAS_NEXT`.
const INDEX_MASK: usize = HEAD_HAS_NEXT - 1;

/// Number of ring positions from `from` to `to`, wrapping at `HEAD_HAS_NEXT`.
#[inline]
fn wrap_distance(from: usize, to: usize) -> usize {
    to.wrapping_sub(from) & INDEX_MASK
}

// The head ring size must be a multiple of `BLOCK_SIZE` so a head wrap lands
// on a block boundary and reuses the normal block-switch handoff.
const _: () = assert!(HEAD_HAS_NEXT >= BLOCK_SIZE);

/// A slot in a block.
struct Slot<T> {
    /// The value.
    value: UnsafeCell<MaybeUninit<T>>,
}

/// a block node contains a bunch of items stored in a array
/// this could make the malloc/free not that frequent, also
/// the array could speed up list operations
#[repr(align(32))]
struct BlockNode<T> {
    data: [Slot<T>; BLOCK_SIZE],
    used: AtomicUsize,
    next: AtomicPtr<BlockNode<T>>,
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
    fn set(&self, index: usize, v: T) {
        debug_assert!(index < BLOCK_SIZE);
        unsafe {
            let data = self.data.get_unchecked(index & BLOCK_MASK);
            data.value.get().write(MaybeUninit::new(v));
        }
    }

    /// read out indexed value
    /// this would make the underlying data dropped when it get out of scope
    #[inline]
    fn get(&self, id: usize) -> T {
        debug_assert!(id < BLOCK_SIZE);
        unsafe {
            let data = self.data.get_unchecked(id);
            data.value.get().read().assume_init()
        }
    }

    /// make a range slots read
    /// if all slots read, then we can safely free the block
    #[inline]
    fn mark_slots_read(&self, size: usize) -> bool {
        // AcqRel so the thread that frees the block sees all the reads from the other threads
        let old = self.used.fetch_sub(size, Ordering::AcqRel);
        old == size
    }

    #[inline]
    fn copy_to_bulk(&self, start: usize, len: usize) -> SmallVec<T, BLOCK_SIZE> {
        let start = start & BLOCK_MASK;
        (start..start + len).map(|id| self.get(id)).collect()
    }
}

/// Consumer position. `index` is a ring counter in `0..HEAD_HAS_NEXT` and is
/// the only field used in the reservation CAS, so pointer reuse cannot cause
/// ABA within a cycle. `block` is a hint pointing to the block containing
/// `index`; it is updated under `HEAD_SWITCH`.
#[derive(Debug)]
struct Head<T> {
    /// Global index of the next pop (top bit is `HEAD_SWITCH` while moving,
    /// the bit below it is `HEAD_HAS_NEXT`).
    index: AtomicUsize,
    /// Block containing the next pop index.
    block: AtomicPtr<BlockNode<T>>,
    /// Adaptive small-batch `bulk_pop` delay hint: `0` when idle, `> 0` while
    /// reusing a recent observation of a concurrently advancing producer.
    delay: AtomicUsize,
}

/// Producer position. Only the single producer reads or writes `block`, and
/// only the producer writes `index`.
#[derive(Debug)]
struct Tail<T> {
    /// Global index of the next push.
    index: AtomicUsize,
    /// Block that receives the next push.
    block: AtomicPtr<BlockNode<T>>,
}

/// spmc unbounded queue
///
/// This is the `ring` feature backend; it uses the ring-index plus block-hint
/// algorithm on all targets. See the [`spmc`](super) module documentation for
/// the theoretical index-wrap ABA caveat.
#[derive(Debug)]
pub struct Queue<T> {
    // ----------------------------------------
    // use for pop
    // Unlike `mpsc::Tail`, whose `index` and `block` each have their own cache
    // line, `Head` keeps both fields in one `CachePadded` region: every pop
    // touches both, and splitting them measured 3-9% slower.
    head: CachePadded<Head<T>>,

    // -----------------------------------------
    // use for push
    // Single producer, but kept on its own line because consumers load
    // `tail.index` on every pop.
    tail: CachePadded<Tail<T>>,

    /// Indicates that dropping a `Queue<T>` may drop values of type `T`.
    _marker: PhantomData<T>,
}

unsafe impl<T: Send> Send for Queue<T> {}
unsafe impl<T: Send> Sync for Queue<T> {}

// The atomic fields contain `UnsafeCell`; `T` is never exposed via `&self`.
impl<T> RefUnwindSafe for Queue<T> {}

impl<T> Queue<T> {
    /// create an spmc queue
    pub const fn new() -> Self {
        Queue {
            head: CachePadded::new(Head {
                index: AtomicUsize::new(0),
                block: AtomicPtr::new(ptr::null_mut()),
                delay: AtomicUsize::new(0),
            }),
            tail: CachePadded::new(Tail {
                index: AtomicUsize::new(0),
                block: AtomicPtr::new(ptr::null_mut()),
            }),
            _marker: PhantomData,
        }
    }

    /// push a value to the back of queue
    ///
    /// # Safety
    ///
    /// This queue is single-producer: callers must guarantee that at most one
    /// thread calls `push` at a time, and that calls made from different
    /// threads are ordered by a happens-before edge (for example by moving the
    /// unique producer handle to the next thread). Concurrent producers race
    /// on the tail position and on the slot being written.
    ///
    /// Safe access is provided through [`Local::push_back`](super::Local::push_back).
    pub unsafe fn push(&self, v: T) {
        // SAFETY: the caller guarantees there is no concurrent producer, and
        // all previous producer mutations happened-before this call.
        let push_index = unsafe { self.tail.index.unsync_load() };
        let mut block_ptr = unsafe { self.tail.block.unsync_load() };
        if block_ptr.is_null() {
            std::hint::cold_path();
            block_ptr = BlockNode::new();
            self.head.block.store(block_ptr, Ordering::Release);
            self.tail.block.store(block_ptr, Ordering::Relaxed);
        }
        let block = unsafe { &*block_ptr };
        let id = push_index & BLOCK_MASK;
        // store the data
        block.set(id, v);

        let new_index = (push_index + 1) & INDEX_MASK;
        if new_index & BLOCK_MASK == 0 {
            // alloc new block node if the tail is full
            let new_block = BlockNode::new();
            // publish the next block before the tail index moves into it
            block.next.store(new_block, Ordering::Release);
            self.tail.block.store(new_block, Ordering::Relaxed);
        }

        // commit the push, this also publishes the stored value
        self.tail.index.store(new_index, Ordering::Release);
    }

    /// pop from the queue, if it's empty return None
    pub fn pop(&self) -> Option<T> {
        self.pop_with_tail(None)
    }

    /// pop from the queue, if it's empty return None
    pub(super) fn local_pop(&self) -> Option<T> {
        // local pop only runs on the producer thread, so the tail is not changed
        let tail_index = unsafe { self.tail.index.unsync_load() };
        self.pop_with_tail(Some(tail_index))
    }

    /// Shared implementation of `pop` and `local_pop`.
    ///
    /// `local_tail` is `Some(tail_index)` only for the single-producer local
    /// path, whose unsynchronized tail snapshot never changes. `None` is the
    /// concurrent path: the tail is loaded lazily (only when the head block is
    /// not marked `HEAD_HAS_NEXT`) and refreshed after contention or a block
    /// handoff.
    fn pop_with_tail(&self, local_tail: Option<usize>) -> Option<T> {
        let backoff = Backoff::new();
        let mut head_index = self.head.index.load(Ordering::Acquire);
        let mut tail_index = local_tail.unwrap_or(0);
        let mut tail_fresh = local_tail.is_some();
        let reload_tail = local_tail.is_none();
        loop {
            if head_index & HEAD_SWITCH != 0 {
                backoff.snooze();
                head_index = self.head.index.load(Ordering::Acquire);
                if reload_tail {
                    tail_fresh = false;
                }
                continue;
            }
            let has_next = head_index & HEAD_HAS_NEXT != 0;
            let index = head_index & INDEX_MASK;
            if !has_next {
                if !tail_fresh {
                    tail_index = self.tail.index.load(Ordering::Acquire);
                    tail_fresh = true;
                }
                if index == tail_index {
                    return None;
                }
            }
            let block_ptr = self.head.block.load(Ordering::Acquire);
            let id = index & BLOCK_MASK;
            let new_index = (index + 1) & INDEX_MASK;
            let target = if id == BLOCK_MASK {
                new_index | HEAD_SWITCH
            } else if has_next {
                new_index | HEAD_HAS_NEXT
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
                        let next = block.next.load(Ordering::Acquire);
                        let next_tail = if reload_tail {
                            self.tail.index.load(Ordering::Acquire)
                        } else {
                            tail_index
                        };
                        let next_has_next = wrap_distance(new_index, next_tail) >= BLOCK_SIZE;
                        self.head.block.store(next, Ordering::Relaxed);
                        let next_head = new_index | if next_has_next { HEAD_HAS_NEXT } else { 0 };
                        self.head.index.store(next_head, Ordering::Release);
                    }
                    let v = block.get(id);
                    if block.mark_slots_read(1) {
                        let _unused_block = unsafe { Box::from_raw(block_ptr) };
                    }
                    return Some(v);
                }
                Err(i) => {
                    head_index = i;
                    backoff.spin();
                    if reload_tail {
                        tail_fresh = false;
                    }
                }
            }
        }
    }

    /// Pop a batch of elements from the queue, or return an empty vec if the
    /// queue is empty. The batch never crosses a block boundary.
    ///
    /// Small partial batches are briefly paused before copying when a
    /// concurrent producer is observed advancing, to avoid bouncing the
    /// producer's slot cache line; work stealing uses an undelayed batch pop
    /// internally.
    ///
    /// The returned `SmallVec` stores up to `BLOCK_SIZE` values inline, so
    /// calling this with a large `T` on a small stack can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack.
    #[inline]
    pub fn bulk_pop(&self) -> SmallVec<T, BLOCK_SIZE> {
        self.bulk_pop_inner::<true>()
    }

    /// Like [`Self::bulk_pop`], but skips the small-batch adaptive delay.
    ///
    /// Used by [`Steal::steal_into`](super::Steal::steal_into): work stealing
    /// usually takes a small batch, and delaying there makes the thief wait
    /// before it can run the stolen task.
    #[inline]
    pub(super) fn bulk_pop_no_delay(&self) -> SmallVec<T, BLOCK_SIZE> {
        self.bulk_pop_inner::<false>()
    }

    #[inline]
    fn bulk_pop_inner<const DELAY: bool>(&self) -> SmallVec<T, BLOCK_SIZE> {
        let backoff = Backoff::new();
        let mut head_index = self.head.index.load(Ordering::Acquire);
        let mut tail_snapshot = 0usize;
        loop {
            if head_index & HEAD_SWITCH != 0 {
                backoff.snooze();
                head_index = self.head.index.load(Ordering::Acquire);
                continue;
            }
            let has_next = head_index & HEAD_HAS_NEXT != 0;
            let index = head_index & INDEX_MASK;
            let start = index & BLOCK_MASK;
            let len = if has_next {
                // The whole block is already pushed; consume the rest of it
                // without loading the tail.
                BLOCK_SIZE - start
            } else {
                let tail_index = self.tail.index.load(Ordering::Acquire);
                tail_snapshot = tail_index;
                if index == tail_index {
                    return SmallVec::new();
                }
                let available = wrap_distance(index, tail_index);
                std::cmp::min(available, BLOCK_SIZE - start)
            };

            let block_ptr = self.head.block.load(Ordering::Acquire);
            let end = (index + len) & INDEX_MASK;
            let crossing = end & BLOCK_MASK == 0;
            let target = if crossing {
                end | HEAD_SWITCH
            } else if has_next {
                end | HEAD_HAS_NEXT
            } else {
                end
            };
            match self.head.index.compare_exchange_weak(
                head_index,
                target,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let block = unsafe { &*block_ptr };
                    let mut crossing_tail = 0usize;
                    if crossing {
                        let next = block.next.load(Ordering::Acquire);
                        let next_tail = self.tail.index.load(Ordering::Acquire);
                        crossing_tail = next_tail;
                        let next_has_next = wrap_distance(end, next_tail) >= BLOCK_SIZE;
                        self.head.block.store(next, Ordering::Relaxed);
                        let next_head = end | if next_has_next { HEAD_HAS_NEXT } else { 0 };
                        self.head.index.store(next_head, Ordering::Release);
                    }
                    if DELAY {
                        crate::delay_small_bulk_batch(len, BLOCK_SIZE, &self.head.delay, || {
                            if has_next {
                                false
                            } else if crossing {
                                crossing_tail != tail_snapshot
                            } else {
                                self.tail.index.load(Ordering::Relaxed) != tail_snapshot
                            }
                        });
                    }
                    let value = block.copy_to_bulk(index, len);
                    if block.mark_slots_read(len) {
                        let _unused_block = unsafe { Box::from_raw(block_ptr) };
                    }
                    return value;
                }
                Err(i) => {
                    head_index = i;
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
    pub fn len(&self) -> usize {
        let head_index = self.head.index.load(Ordering::Acquire) & INDEX_MASK;
        let tail_index = self.tail.index.load(Ordering::Acquire);
        wrap_distance(head_index, tail_index)
    }

    /// Check whether the queue is empty, approximately under concurrency.
    pub fn is_empty(&self) -> bool {
        let head_index = self.head.index.load(Ordering::Acquire) & INDEX_MASK;
        let tail_index = self.tail.index.load(Ordering::Acquire);
        head_index == tail_index
    }
}

impl<T> Drop for Queue<T> {
    fn drop(&mut self) {
        // Drain one item at a time. bulk_pop() returns
        // SmallVec<T, BLOCK_SIZE>, which reserves BLOCK_SIZE payloads
        // INLINE on the dropping stack - for a large T that alone can
        // overflow a small coroutine stack. pop() moves one T at a time.
        while self.pop().is_some() {}
        let head_index = self.head.index.load(Ordering::Acquire) & INDEX_MASK;
        let tail_index = self.tail.index.load(Ordering::Acquire);
        assert_eq!(head_index, tail_index);

        let block = self.head.block.load(Ordering::Relaxed);
        let tail_block = self.tail.block.load(Ordering::Relaxed);
        assert_eq!(block, tail_block);
        if !block.is_null() {
            let _unused_block = unsafe { Box::from_raw(block) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_wrap() {
        let q = Queue::<usize>::new();
        let wrap_start = HEAD_HAS_NEXT - BLOCK_SIZE;
        q.head.index.store(wrap_start, Ordering::Relaxed);
        q.tail.index.store(wrap_start, Ordering::Relaxed);

        let total = BLOCK_SIZE * 2 + 5;
        for i in 0..total {
            // SAFETY: single-threaded test
            unsafe { q.push(i) };
        }
        assert_eq!(q.len(), total);

        let mut got = Vec::new();
        let mut round = 0usize;
        while got.len() < total {
            let v = match round % 3 {
                0 => vec![q.pop().unwrap()],
                1 => {
                    let v = q.bulk_pop();
                    assert!(!v.is_empty());
                    v.to_vec()
                }
                _ => vec![q.local_pop().unwrap()],
            };
            got.extend(v);
            round += 1;
        }
        assert_eq!(got, (0..total).collect::<Vec<_>>());
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
        assert_eq!(q.pop(), None);
    }
}
