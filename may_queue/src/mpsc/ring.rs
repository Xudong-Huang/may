//! Index + block-hint mpsc backend, used with the `ring` feature.
//!
//! The tail position is a ring index in `0..TAIL_SWITCH` plus a block hint;
//! only the scalar index is CASed, so a recycled block address cannot cause
//! pointer ABA. The top bit of the index is a switch flag while the tail
//! moves to the next block.

use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::UnsafeCell;
use std::cmp;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::Ordering;

use super::{BLOCK_MASK, BLOCK_SIZE, READY_SPINS};

/// Top bit of the tail index, used while a producer moves the tail block
/// pointer to the next block.
///
/// The index itself is kept in `0..TAIL_SWITCH` and wraps to 0 via
/// `INDEX_MASK`. Since `BLOCK_SIZE` divides `TAIL_SWITCH`, the wrap lands on a
/// block boundary and reuses the same last-slot handoff. This gives ~2^63
/// pushes on 64-bit and ~2^31 on 32-bit before the numeric index repeats; a
/// producer stalled across a full cycle could still revisit a cached block
/// pointer, the same theoretical ABA window crossbeam accepts on its `usize`
/// fallback.
const TAIL_SWITCH: usize = 1 << (usize::BITS - 1);

/// Mask that keeps an index in `0..TAIL_SWITCH`.
const INDEX_MASK: usize = TAIL_SWITCH - 1;

/// Number of ring positions from `from` to `to`, wrapping at `TAIL_SWITCH`.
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

impl<T> std::panic::RefUnwindSafe for Slot<T> {}

/// a block node contains a bunch of items stored in a array
/// this could make the malloc/free not that frequent, also
/// the array could speed up list operations
#[repr(align(64))]
struct BlockNode<T> {
    data: [Slot<T>; BLOCK_SIZE],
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
    fn is_ready(&self, id: usize) -> bool {
        debug_assert!(id < BLOCK_SIZE);
        let data = unsafe { self.data.get_unchecked(id) };
        data.ready.load(Ordering::Acquire) != 0
    }

    #[inline]
    fn try_get(&self, id: usize) -> Option<T> {
        debug_assert!(id < BLOCK_SIZE);
        let data = unsafe { self.data.get_unchecked(id) };
        if data.ready.load(Ordering::Acquire) != 0 {
            Some(unsafe { data.value.get().read().assume_init() })
        } else {
            None
        }
    }

    #[inline]
    fn get(&self, id: usize) -> T {
        debug_assert!(id < BLOCK_SIZE);
        let data = unsafe { self.data.get_unchecked(id) };
        if data.ready.load(Ordering::Acquire) == 0 {
            let backoff = Backoff::new();
            while data.ready.load(Ordering::Acquire) == 0 {
                backoff.snooze();
            }
        }
        unsafe { data.value.get().read().assume_init() }
    }

    /// Read the indexed value from a slot already observed ready.
    ///
    /// # Safety
    ///
    /// Caller must have observed the slot ready with Acquire ordering.
    #[inline]
    unsafe fn get_ready(&self, id: usize) -> T {
        debug_assert!(id < BLOCK_SIZE);
        let data = unsafe { self.data.get_unchecked(id) };
        debug_assert!(data.ready.load(Ordering::Acquire) != 0);
        unsafe { data.value.get().read().assume_init() }
    }

    /// Peek the indexed value.
    ///
    /// # Safety
    ///
    /// Caller must ensure no pop/bulk_pop runs while the returned reference is
    /// held.
    #[inline]
    unsafe fn peek(&self, id: usize) -> &T {
        let data = unsafe { self.data.get_unchecked(id) };
        while data.ready.load(Ordering::Acquire) == 0 {
            std::hint::spin_loop();
        }
        (*data.value.get()).assume_init_ref()
    }

    /// Return the next block. `push` installs `next` before publishing a
    /// block's last slot ready, so a consumer at a block boundary always sees
    /// a non-null pointer.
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

/// Consumer position. Only the single consumer updates it; the atomics exist
/// for interior mutability behind `&self` and for concurrent `len` reads.
/// Unlike `spmc::Head`, it is not `CachePadded` and has no switch bit.
#[derive(Debug)]
struct Head<T> {
    /// Global index of the next pop.
    index: AtomicUsize,

    /// Block containing the next pop index.
    ///
    /// The consumer loads this with `Acquire` (not `unsync_load`): the first
    /// producer stores the initial block here during lazy initialization.
    block: AtomicPtr<BlockNode<T>>,

    /// Adaptive small-batch `bulk_pop` delay hint: `0` when idle, `> 0` while
    /// reusing a recent observation of a concurrently advancing producer.
    delay: AtomicUsize,
}

impl<T> Head<T> {
    const fn new(block: *mut BlockNode<T>) -> Self {
        Head {
            index: AtomicUsize::new(0),
            block: AtomicPtr::new(block),
            delay: AtomicUsize::new(0),
        }
    }
}

/// Multi-producer tail position. `index` is the next-push index in the
/// `0..TAIL_SWITCH` ring (top bit is `TAIL_SWITCH` while moving blocks) and is
/// the only field used in the CAS; `block` is a hint for the current block.
///
/// The two fields get separate cache lines. This is intentionally asymmetric
/// with `spmc::Head`, which keeps both fields in one `CachePadded` region:
/// here every producer CASes `index` while `block` is a separately written
/// boundary hint, and merging them onto one line measured 14-21% slower on
/// the multi-producer benchmarks.
#[derive(Debug)]
struct Tail<T> {
    index: CachePadded<AtomicUsize>,
    block: CachePadded<AtomicPtr<BlockNode<T>>>,
}

/// An unbounded multi-producer, single-consumer queue.
///
/// This is the `ring` feature backend; it uses the ring-index plus block-hint
/// algorithm on all targets. See the [`mpsc`](super) module documentation for
/// the theoretical index-wrap ABA caveat.
#[derive(Debug)]
pub struct Queue<T> {
    // -----------------------------------------
    // use for push
    tail: Tail<T>,

    // ----------------------------------------
    // use for pop
    head: Head<T>,

    /// Indicates that dropping a `Queue<T>` may drop values of type `T`.
    _marker: PhantomData<T>,
}

unsafe impl<T: Send> Send for Queue<T> {}
unsafe impl<T: Send> Sync for Queue<T> {}

// The atomic fields contain `UnsafeCell`; `T` is never exposed via `&self`.
impl<T> std::panic::RefUnwindSafe for Queue<T> {}

impl<T> Queue<T> {
    /// create an mpsc queue
    pub const fn new() -> Self {
        Queue {
            head: Head::new(ptr::null_mut()),
            tail: Tail {
                index: CachePadded::new(AtomicUsize::new(0)),
                block: CachePadded::new(AtomicPtr::new(ptr::null_mut())),
            },
            _marker: PhantomData,
        }
    }

    /// Install the block after `next_block` if it is not there yet.
    fn ensure_next_next(next_block: *mut BlockNode<T>) {
        let next = unsafe { &*next_block };
        if next.next.load(Ordering::Acquire).is_null() {
            let new_block = BlockNode::new();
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
        let mut failed_once = false;
        let mut tail_index = self.tail.index.load(Ordering::Acquire);
        let mut cached_block_start = usize::MAX;
        let mut block_ptr = ptr::null_mut();

        loop {
            if tail_index & TAIL_SWITCH != 0 {
                backoff.snooze();
                tail_index = self.tail.index.load(Ordering::Acquire);
                cached_block_start = usize::MAX;
                continue;
            }

            let block_start = tail_index & !BLOCK_MASK;
            if block_start != cached_block_start {
                block_ptr = self.tail.block.load(Ordering::Acquire);
                cached_block_start = block_start;
            }
            if block_ptr.is_null() {
                std::hint::cold_path();
                let id = tail_index & BLOCK_MASK;
                let new_index = (tail_index + 1) & INDEX_MASK;
                match self.tail.index.compare_exchange_weak(
                    tail_index,
                    tail_index | TAIL_SWITCH,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let init_block = BlockNode::new();
                        let next_block = BlockNode::new();
                        unsafe { &*init_block }
                            .next
                            .store(next_block, Ordering::Relaxed);
                        self.head.block.store(init_block, Ordering::Release);
                        self.tail.block.store(init_block, Ordering::Relaxed);
                        self.tail.index.store(new_index, Ordering::Release);
                        Self::ensure_next_next(next_block);
                        unsafe { &*init_block }.set(id, v);
                        return;
                    }
                    Err(old) => {
                        tail_index = old;
                        cached_block_start = usize::MAX;
                        backoff.spin();
                        continue;
                    }
                }
            }
            let id = tail_index & BLOCK_MASK;
            // Wrap within `0..TAIL_SWITCH`. Because BLOCK_SIZE divides
            // TAIL_SWITCH, the wrap from `TAIL_SWITCH - 1` to 0 happens at the
            // last slot of a block (`id == BLOCK_MASK`) and uses the normal
            // switch handoff with `new_index` already masked to 0.
            let new_index = (tail_index + 1) & INDEX_MASK;
            let target = if id == BLOCK_MASK {
                new_index | TAIL_SWITCH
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
                        let next_block = block.next.load(Ordering::Acquire);
                        debug_assert!(!next_block.is_null());
                        // Fallback for a delayed slot-0 producer. Normally the
                        // next-next block was already installed at slot 0.
                        Self::ensure_next_next(next_block);
                        self.tail.block.store(next_block, Ordering::Relaxed);
                        self.tail.index.store(new_index, Ordering::Release);
                    } else if id == 0 {
                        let next_block = block.next.load(Ordering::Acquire);
                        debug_assert!(!next_block.is_null());
                        // Preallocate the next-next block outside the boundary
                        // handoff, so the last-slot producer does no allocation.
                        Self::ensure_next_next(next_block);
                    }
                    // set the data
                    block.set(id, v);
                    return;
                }
                Err(old) => {
                    tail_index = old;
                    if failed_once {
                        crate::contended_push_backoff(&backoff);
                    } else {
                        failed_once = true;
                        backoff.spin();
                    }
                }
            }
        }
    }

    #[inline]
    fn push_index(&self) -> usize {
        self.tail.index.load(Ordering::Acquire) & INDEX_MASK
    }

    /// pop from the queue, if it's empty return None
    ///
    /// # Safety
    ///
    /// Only one thread may consume items from the queue at a time (this
    /// includes `pop` and `bulk_pop`). The head position is updated with
    /// unsynchronized loads and stores.
    pub unsafe fn pop(&self) -> Option<T> {
        let mut head_ptr = self.head.block.load(Ordering::Acquire);
        let pop_index = unsafe { self.head.index.unsync_load() };
        if head_ptr.is_null() {
            std::hint::cold_path();
            loop {
                let tail_idx = self.tail.index.load(Ordering::Acquire);
                if tail_idx & TAIL_SWITCH == 0 && (tail_idx & INDEX_MASK) == pop_index {
                    return None;
                }
                head_ptr = self.head.block.load(Ordering::Acquire);
                if !head_ptr.is_null() {
                    break;
                }
                std::hint::spin_loop();
            }
        }
        let head = unsafe { &*head_ptr };
        let id = pop_index & BLOCK_MASK;

        // get the data
        let data = match head.try_get(id) {
            Some(v) => v,
            None => {
                // Spin briefly on the slot before reading the tail so a
                // just-claimed slot resolves without touching the producer's
                // hot `tail.index` line; see `READY_SPINS`.
                let mut ready = None;
                for _ in 0..READY_SPINS {
                    std::hint::spin_loop();
                    if let Some(v) = head.try_get(id) {
                        ready = Some(v);
                        break;
                    }
                }
                match ready {
                    Some(v) => v,
                    None => {
                        if pop_index == self.push_index() {
                            return None;
                        } else {
                            head.get(id)
                        }
                    }
                }
            }
        };

        // Release so concurrent `len` loads see this head position only after
        // the matching tail index (and thus the popped slot) is visible.
        self.head
            .index
            .store((pop_index + 1) & INDEX_MASK, Ordering::Release);

        if id == BLOCK_MASK {
            let next_block = head.next_block();
            self.head.block.store(next_block, Ordering::Relaxed);
            drop(unsafe { Box::from_raw(head_ptr) });
        }

        Some(data)
    }

    /// fast pop from the queue, if it's empty return None, or else return `SmallVec<[T; BLOCK_SIZE]>`
    /// don't check the push index, but only the ready flag
    ///
    /// # Safety
    ///
    /// The caller must ensure single-consumer access and pass the current head
    /// block for `index`.
    #[inline]
    unsafe fn fast_bulk_pop<const DELAY: bool>(
        &self,
        index: usize,
        head_ptr: *mut BlockNode<T>,
    ) -> SmallVec<[T; BLOCK_SIZE]> {
        let head = unsafe { &*head_ptr };
        // only pop within a block
        let start = index & BLOCK_MASK;
        let len = BLOCK_SIZE - start;

        let mut ready_end = start;
        while ready_end < start + len && head.is_ready(ready_end) {
            ready_end += 1;
        }
        let count = ready_end - start;
        if count == 0 {
            return SmallVec::new();
        }
        let new_index = (index + count) & INDEX_MASK;
        if DELAY {
            crate::delay_small_bulk_batch(count, BLOCK_SIZE, &self.head.delay, || {
                let tail_index = self.push_index();
                tail_index != new_index
                    && tail_index.wrapping_sub(1) & !BLOCK_MASK == index & !BLOCK_MASK
            });
        }
        let mut value = SmallVec::with_capacity(count);
        for i in start..ready_end {
            value.push(unsafe { head.get_ready(i) });
        }
        // Release pairs with `len`'s acquire load of the head index.
        self.head.index.store(new_index, Ordering::Release);

        // free the old block node
        if new_index & BLOCK_MASK == 0 {
            let next_block = head.next_block();
            self.head.block.store(next_block, Ordering::Relaxed);
            drop(unsafe { Box::from_raw(head_ptr) });
        }

        value
    }

    /// pop from the queue, if it's empty return None, or else return `SmallVec<[T; BLOCK_SIZE]>`
    ///
    /// The returned `SmallVec` stores up to `BLOCK_SIZE` values inline, so
    /// calling this with a large `T` on a small stack can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack.
    ///
    /// If the head slot has not been published yet, this may spin until the
    /// producer(s) that reserved the current block's slots publish them.
    ///
    /// Small partial batches are briefly paused before copying when a
    /// concurrent producer is observed advancing, to avoid bouncing the
    /// producer's slot cache line; use [`Self::bulk_pop_no_delay`] to skip
    /// that pause.
    ///
    /// # Safety
    ///
    /// Only one thread may consume items from the queue at a time (this
    /// includes `pop` and `bulk_pop`). The head position is updated with
    /// unsynchronized loads and stores.
    pub unsafe fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        unsafe { self.bulk_pop_inner::<true>() }
    }

    /// Like [`Self::bulk_pop`], but skips the small-batch adaptive delay.
    ///
    /// Use this from latency-sensitive consumers that drain many small
    /// batches, such as a scheduler moving newly spawned coroutines from a
    /// global queue to a local run queue. The adaptive delay in
    /// [`Self::bulk_pop`] is meant for tight streaming producers/consumers
    /// and can still add a spin pause to small batches.
    ///
    /// # Safety
    ///
    /// Same requirements as [`Self::bulk_pop`].
    pub unsafe fn bulk_pop_no_delay(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        unsafe { self.bulk_pop_inner::<false>() }
    }

    unsafe fn bulk_pop_inner<const DELAY: bool>(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        let pop_index = unsafe { self.head.index.unsync_load() };
        let mut head_ptr = self.head.block.load(Ordering::Acquire);
        if head_ptr.is_null() {
            std::hint::cold_path();
            loop {
                let tail_idx = self.tail.index.load(Ordering::Acquire);
                if tail_idx & TAIL_SWITCH == 0 && (tail_idx & INDEX_MASK) == pop_index {
                    return SmallVec::new();
                }
                head_ptr = self.head.block.load(Ordering::Acquire);
                if !head_ptr.is_null() {
                    break;
                }
                std::hint::spin_loop();
            }
        }
        let v = unsafe { self.fast_bulk_pop::<DELAY>(pop_index, head_ptr) };
        if !v.is_empty() {
            return v;
        }

        let head = unsafe { &*head_ptr };
        let id = pop_index & BLOCK_MASK;
        // See `pop`: spin briefly on the head slot before reading the tail.
        for _ in 0..READY_SPINS {
            std::hint::spin_loop();
            if head.is_ready(id) {
                let v = unsafe { self.fast_bulk_pop::<DELAY>(pop_index, head_ptr) };
                if !v.is_empty() {
                    return v;
                }
            }
        }

        let push_index = self.push_index();
        let available = wrap_distance(pop_index, push_index);
        if available == 0 {
            return SmallVec::new();
        }

        // only pop within a block
        let start = pop_index & BLOCK_MASK;
        let len = cmp::min(available, BLOCK_SIZE - start);
        let end = (pop_index + len) & INDEX_MASK;
        if DELAY {
            crate::delay_small_bulk_batch(len, BLOCK_SIZE, &self.head.delay, || {
                self.push_index() != push_index
            });
        }
        let value = head.copy_to_bulk(pop_index, len);

        let new_index = end;
        // Release pairs with `len`'s acquire load of the head index.
        self.head.index.store(new_index, Ordering::Release);

        // free the old block node
        if new_index & BLOCK_MASK == 0 {
            let next_block = head.next_block();
            self.head.block.store(next_block, Ordering::Relaxed);
            drop(unsafe { Box::from_raw(head_ptr) });
        }

        value
    }

    /// Get an approximate number of elements in the queue.
    ///
    /// The head and tail indices are not snapshotted atomically, so under
    /// concurrent access the returned value may overestimate the length
    /// (e.g. include elements popped between the two loads), but it never
    /// underflows.
    #[inline]
    pub fn len(&self) -> usize {
        let pop_index = self.head.index.load(Ordering::Acquire);
        let push_index = self.push_index();
        wrap_distance(pop_index, push_index)
    }

    /// Check whether the queue is empty, approximately under concurrency.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Peek the head value.
    ///
    /// Returns `None` if the queue is empty. The producer may continue pushing
    /// to the tail while the returned reference is held.
    ///
    /// # Safety
    ///
    /// Caller must ensure single-consumer access and that no pop/bulk_pop runs
    /// while the returned reference is held.
    #[inline]
    pub unsafe fn peek(&self) -> Option<&T> {
        let pop_index = unsafe { self.head.index.unsync_load() };
        let mut head_ptr = self.head.block.load(Ordering::Acquire);
        if head_ptr.is_null() {
            std::hint::cold_path();
            loop {
                let tail_idx = self.tail.index.load(Ordering::Acquire);
                if tail_idx & TAIL_SWITCH == 0 && (tail_idx & INDEX_MASK) == pop_index {
                    return None;
                }
                head_ptr = self.head.block.load(Ordering::Acquire);
                if !head_ptr.is_null() {
                    break;
                }
                std::hint::spin_loop();
            }
        }
        let push_index = self.push_index();
        if pop_index == push_index {
            return None;
        }

        let head = unsafe { &*head_ptr };
        Some(unsafe { head.peek(pop_index & BLOCK_MASK) })
    }
}

impl<T> Drop for Queue<T> {
    fn drop(&mut self) {
        // Drain one item at a time. bulk_pop() returns
        // SmallVec<[T; BLOCK_SIZE]>, which reserves BLOCK_SIZE payloads
        // inline on the dropping stack - for a large T that alone can
        // overflow a small coroutine stack. pop() moves one T at a time.
        while unsafe { self.pop() }.is_some() {}
        let head_index = self.head.index.load(Ordering::Acquire);
        let tail_index = self.tail.index.load(Ordering::Acquire) & INDEX_MASK;
        assert_eq!(head_index, tail_index);

        let head = self.head.block.load(Ordering::Acquire);
        let tail = self.tail.block.load(Ordering::Acquire);
        assert_eq!(tail, head);
        if head.is_null() {
            return;
        }

        let next_block = unsafe { &*head }.next.load(Ordering::Acquire);
        assert!(!next_block.is_null());
        let next_next = unsafe { &*next_block }.next.load(Ordering::Acquire);
        let _unused_block = unsafe { Box::from_raw(head) };
        let _unused_block = unsafe { Box::from_raw(next_block) };
        if !next_next.is_null() {
            let _unused_block = unsafe { Box::from_raw(next_next) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize as StdAtomicUsize;
    use std::sync::Arc;

    struct DropCounter(Arc<StdAtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn drop_drops_every_value_once_across_wrap() {
        let dropped = Arc::new(StdAtomicUsize::new(0));
        let q = Queue::<DropCounter>::new();
        let wrap_start = TAIL_SWITCH - BLOCK_SIZE;
        q.head.index.store(wrap_start, Ordering::Relaxed);
        q.tail.index.store(wrap_start, Ordering::Relaxed);
        let total = BLOCK_SIZE * 2 + 5;
        for _ in 0..total {
            q.push(DropCounter(dropped.clone()));
        }
        let keep = BLOCK_SIZE + 3;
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

    #[test]
    fn index_wrap() {
        let q = Queue::<usize>::new();
        let wrap_start = TAIL_SWITCH - BLOCK_SIZE;
        q.head.index.store(wrap_start, Ordering::Relaxed);
        q.tail.index.store(wrap_start, Ordering::Relaxed);

        let total = BLOCK_SIZE * 2 + 5;
        for i in 0..total {
            q.push(i);
        }
        assert_eq!(q.len(), total);
        // SAFETY: single consumer in this test
        assert_eq!(unsafe { q.pop() }, Some(0));
        assert_eq!(q.len(), total - 1);

        let mut got = vec![0];
        while got.len() < total {
            // SAFETY: single consumer in this test
            let v = unsafe { q.bulk_pop() };
            assert!(!v.is_empty());
            got.extend(v);
        }
        assert_eq!(got, (0..total).collect::<Vec<_>>());
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
        // SAFETY: single consumer in this test
        assert_eq!(unsafe { q.pop() }, None);
    }
}
