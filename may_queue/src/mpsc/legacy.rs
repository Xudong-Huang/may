//! Original packed-pointer mpsc backend, used by default.
//!
//! The tail is a single atomic word packing the block address in the upper
//! bits, the slot id in the low [`BLOCK_SHIFT`](super::BLOCK_SHIFT) bits, and
//! a switch lock in the bit just above the slot id (`BlockNode` is
//! 128-byte aligned so that bit is free on every target). The switch lock is
//! held while the last-slot producer moves the tail to the next block.
//!
//! This is the fastest measured implementation (performance is the first
//! priority), with the caveats documented in `docs/queue_handoff.md`:
//!
//! * A recycled block address can make a stalled producer's CAS match a
//!   reused address plus the same slot id. Hardware still CASes the full
//!   packed `(block, id)` word, but strict Rust provenance (Miri) flags the
//!   pointer dance after block reuse.
//! * `push_index` must not dereference a stale tail-block snapshot from a
//!   non-consumer thread. A separate `block_start` atomic is kept for the
//!   current tail block, so safe `len`/`is_empty`/`peek` reads never touch a
//!   block pointer loaded from the packed tail.

use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::UnsafeCell;
use std::cmp;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::Ordering;

use super::{BLOCK_MASK, BLOCK_SHIFT, BLOCK_SIZE, READY_SPINS};

/// Bit just above the slot id in the packed tail, used as the block-switch
/// lock while the last-slot producer installs the next block.
const TAIL_SWITCH: usize = 1usize << BLOCK_SHIFT;

// `BlockNode` must be aligned enough for the low slot-id bits and the switch
// bit of a block pointer to be free, and the switch bit must not overlap the
// slot id.
const _: () = assert!(BLOCK_SIZE <= std::mem::align_of::<BlockNode<()>>());
const _: () = assert!(TAIL_SWITCH > BLOCK_MASK);
const _: () = assert!(TAIL_SWITCH < std::mem::align_of::<BlockNode<()>>());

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
#[repr(align(128))]
struct BlockNode<T> {
    data: [Slot<T>; BLOCK_SIZE],
    next: AtomicPtr<BlockNode<T>>,
    /// Global index of slot 0 in this block.
    start: usize,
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
    fn new(start: usize) -> *mut BlockNode<T> {
        unsafe {
            let layout = std::alloc::Layout::new::<BlockNode<T>>();
            let ptr = std::alloc::alloc_zeroed(layout).cast::<BlockNode<T>>();
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            ptr::addr_of_mut!((*ptr).start).write(start);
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

    /// Return the next block. `push` installs `next` before a block can be
    /// filled or consumed, so the pointer is always non-null.
    #[inline]
    fn next_block(&self) -> *mut BlockNode<T> {
        let next = self.next.load(Ordering::Acquire);
        debug_assert!(!next.is_null());
        next
    }

    #[inline]
    fn copy_to_bulk(&self, start: usize, end: usize) -> SmallVec<[T; BLOCK_SIZE]> {
        let len = end - start;
        let start = start & BLOCK_MASK;
        SmallVec::from_iter((start..start + len).map(|i| self.get(i)))
    }
}

/// return the bulk end with in the block
#[inline]
fn bulk_end(start: usize, end: usize) -> usize {
    let block_end = (start + BLOCK_SIZE) & !BLOCK_MASK;
    cmp::min(end, block_end)
}

#[inline]
fn unpack<T>(ptr: *mut BlockNode<T>) -> (*mut BlockNode<T>, usize) {
    let index = ptr.addr() & BLOCK_MASK;
    (ptr.map_addr(|a| a & !(BLOCK_MASK | TAIL_SWITCH)), index)
}

#[inline]
fn pack<T>(ptr: *const BlockNode<T>, index: usize) -> *mut BlockNode<T> {
    ptr.cast_mut().map_addr(|a| a | index)
}

/// Consumer position. Only the single consumer updates it; the atomics exist
/// for interior mutability behind `&self` and for concurrent `len` reads.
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

/// Multi-producer tail position. `ptr` is the packed `(block | id)` word with
/// `TAIL_SWITCH` set while the last-slot producer moves to the next block.
/// `block_start` tracks the current tail block's start index and is updated
/// while the switch blocks other producers, so `push_index` can be computed
/// without dereferencing a block snapshot.
#[derive(Debug)]
struct Tail<T> {
    ptr: AtomicPtr<BlockNode<T>>,
    block_start: AtomicUsize,
}

/// An unbounded multi-producer, single-consumer queue.
///
/// This is the default backend (selected when the `ring` feature is
/// disabled); it uses the original packed-pointer tail algorithm on all
/// targets. See the [`mpsc`](super) module documentation for the accepted
/// provenance/ABA caveats.
#[derive(Debug)]
pub struct Queue<T> {
    // -----------------------------------------
    // use for push
    tail: CachePadded<Tail<T>>,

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
            tail: CachePadded::new(Tail {
                ptr: AtomicPtr::new(ptr::null_mut()),
                block_start: AtomicUsize::new(0),
            }),
            _marker: PhantomData,
        }
    }

    /// Install the block after `next_block` if it is not there yet.
    fn ensure_next_next(next_block: *mut BlockNode<T>) {
        let next = unsafe { &*next_block };
        if next.next.load(Ordering::Acquire).is_null() {
            let new_block = BlockNode::new(next.start + BLOCK_SIZE);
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
        let mut tail = self.tail.ptr.load(Ordering::Acquire);

        loop {
            if tail.addr() & TAIL_SWITCH != 0 {
                backoff.snooze();
                tail = self.tail.ptr.load(Ordering::Acquire);
                continue;
            }
            if tail.is_null() {
                std::hint::cold_path();
                let init_lock = ptr::without_provenance_mut(TAIL_SWITCH);
                match self.tail.ptr.compare_exchange_weak(
                    ptr::null_mut(),
                    init_lock,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let init_block = BlockNode::new(0);
                        let next_block = BlockNode::new(BLOCK_SIZE);
                        unsafe { &*init_block }
                            .next
                            .store(next_block, Ordering::Relaxed);
                        self.head.block.store(init_block, Ordering::Release);
                        self.tail.ptr.store(pack(init_block, 1), Ordering::Release);
                        Self::ensure_next_next(next_block);
                        unsafe { &*init_block }.set(0, v);
                        return;
                    }
                    Err(old) => {
                        tail = old;
                        backoff.spin();
                        continue;
                    }
                }
            }
            // the block may be stale, only dereference it after the CAS succeeds
            let (block_ptr, id) = unpack(tail);

            let new_tail = if id < BLOCK_MASK {
                pack(block_ptr, id + 1)
            } else {
                tail.map_addr(|a| a | TAIL_SWITCH)
            };

            // Even if ABA happens because a freed block's address is reused
            // for a later block at the same slot id, the CAS is still safe:
            // the packed word fully encodes the claimed (block address, slot
            // id), so a successful CAS moves the tail from that exact position
            // to the next one and `block_ptr`/`id` still name the current tail
            // block and slot. Strict provenance tools (Miri) may still flag
            // the recycled pointer; see the module docs.
            match self.tail.ptr.compare_exchange_weak(
                tail,
                new_tail,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let block = unsafe { &*block_ptr };
                    // Capture the next block's start before publishing the
                    // slot: the consumer may advance past this block as soon
                    // as the last slot is visible.
                    let next_start = block.start + BLOCK_SIZE;
                    // The next-next block must be installed before this slot
                    // is published, so a consumer that advances to the next
                    // block cannot free it while this producer still reads it.
                    if id == BLOCK_MASK {
                        let next_block = block.next_block();
                        // Fallback for a delayed slot-0 producer. Normally the
                        // next-next block was already installed at slot 0.
                        Self::ensure_next_next(next_block);
                        // Publish the new block start while the switch bit is
                        // still set: other producers spin on the switch, so no
                        // one can fill `next_block` and publish a newer start
                        // until the pointer store below releases them. This
                        // keeps `block_start` monotonic with a plain store
                        // instead of an RMW on the hot tail cache line.
                        self.tail.block_start.store(next_start, Ordering::Release);
                        self.tail.ptr.store(next_block, Ordering::Release);
                    } else if id == 0 {
                        // Preallocate the next-next block outside the boundary
                        // handoff, so the last-slot producer does no allocation.
                        Self::ensure_next_next(block.next_block());
                    }
                    // set the data
                    block.set(id, v);
                    return;
                }
                Err(old) => {
                    tail = old;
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
        let block_start = self.tail.block_start.load(Ordering::Acquire);
        let tail = self.tail.ptr.load(Ordering::Acquire);
        let addr = tail.addr();
        // While the switch bit is set the last slot has been claimed and the
        // next push position is the next block's start, which is already in
        // `block_start` (an older `block_start` snapshot just underestimates).
        let id = if addr & TAIL_SWITCH != 0 {
            0
        } else {
            addr & BLOCK_MASK
        };
        block_start + id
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
        if head_ptr.is_null() {
            std::hint::cold_path();
            loop {
                if self.tail.ptr.load(Ordering::Acquire).is_null() {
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
        let pop_index = unsafe { self.head.index.unsync_load() };
        let id = pop_index & BLOCK_MASK;

        // get the data
        let data = match head.try_get(id) {
            Some(v) => v,
            None => {
                // Spin briefly on the slot before reading the tail so a
                // just-claimed slot resolves without touching the producer's
                // hot `tail.ptr` line; see `READY_SPINS`.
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
                        if pop_index >= self.push_index() {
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
        self.head.index.store(pop_index + 1, Ordering::Release);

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
        let block_end = (index + BLOCK_SIZE) & !BLOCK_MASK;
        let len = block_end - index;

        let start = index & BLOCK_MASK;
        let mut ready_end = start;
        while ready_end < start + len && head.is_ready(ready_end) {
            ready_end += 1;
        }
        let count = ready_end - start;
        if count == 0 {
            return SmallVec::new();
        }
        let new_index = index + count;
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
                if self.tail.ptr.load(Ordering::Acquire).is_null() {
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
        if pop_index >= push_index {
            return SmallVec::new();
        }

        // only pop within a block
        let end = bulk_end(pop_index, push_index);
        if DELAY {
            crate::delay_small_bulk_batch(end - pop_index, BLOCK_SIZE, &self.head.delay, || {
                self.push_index() != push_index
            });
        }
        let value = head.copy_to_bulk(pop_index, end);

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
    /// concurrent access the returned value may over- or underestimate the
    /// queue length, but it never underflows.
    #[inline]
    pub fn len(&self) -> usize {
        let pop_index = self.head.index.load(Ordering::Acquire);
        let push_index = self.push_index();
        push_index.saturating_sub(pop_index)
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
        let mut head_ptr = self.head.block.load(Ordering::Acquire);
        if head_ptr.is_null() {
            std::hint::cold_path();
            loop {
                if self.tail.ptr.load(Ordering::Acquire).is_null() {
                    return None;
                }
                head_ptr = self.head.block.load(Ordering::Acquire);
                if !head_ptr.is_null() {
                    break;
                }
                std::hint::spin_loop();
            }
        }
        let pop_index = unsafe { self.head.index.unsync_load() };
        let push_index = self.push_index();
        if pop_index >= push_index {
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
        assert_eq!(head_index, self.push_index());

        let head = self.head.block.load(Ordering::Acquire);
        let tail = self.tail.ptr.load(Ordering::Acquire);
        let (block, _id) = unpack(tail);
        assert_eq!(block, head);
        if block.is_null() {
            return;
        }

        let next_block = unsafe { &*block }.next.load(Ordering::Acquire);
        assert!(!next_block.is_null());
        let next_next = unsafe { &*next_block }.next.load(Ordering::Acquire);
        let _unused_block = unsafe { Box::from_raw(block) };
        let _unused_block = unsafe { Box::from_raw(next_block) };
        if !next_next.is_null() {
            let _unused_block = unsafe { Box::from_raw(next_next) };
        }
    }
}
