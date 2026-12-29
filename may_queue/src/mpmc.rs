//! An unbounded multi-producer, multi-consumer queue.
//!
//! The queue uses a hybrid algorithm: the head is a ring index plus a block
//! hint (only the scalar index is CASed, so a recycled block address cannot
//! let the head overtake the tail), while the tail packs a block pointer, slot
//! id, and switch bit into one atomic word. The tail's packed-pointer ABA is
//! benign on hardware because a matching stale tail CAS still claims the
//! current tail position's next push slot; strict provenance tools such as
//! Miri may report the recycled pointer. `len`/`is_empty` use separate
//! block-start atomics and never dereference a block loaded from the packed
//! tail or the head block hint.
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

//! The tail and head layouts are as follows.
//!
//! The tail is a single atomic word packing the block address in the upper
//! bits, the slot id in the low `BLOCK_SHIFT` bits, and a
//! switch lock in the bit just above the slot id (`BlockNode` is 128-byte
//! aligned so that bit is free on every target). The tail switch is held while
//! the last-slot producer moves the tail to the next block. A recycled block
//! address can make a stalled producer's tail CAS match a reused address plus
//! the same slot id, but that CAS still claims the current tail position's
//! next push slot, so it is benign on hardware; strict Rust provenance (Miri)
//! flags the pointer dance after block reuse.
//!
//! The head is a ring index (kept in `0..HEAD_HAS_NEXT`) plus a block hint.
//! Only the scalar index is CASed, so a recycled block address cannot make a
//! stalled consumer's CAS match a newer block and let the head overtake the
//! tail (which could move the head across a block boundary before that block's
//! `next` pointer is installed). The index wraps at `HEAD_HAS_NEXT` (~2^62
//! pushes on 64-bit, ~2^30 on 32-bit), the same theoretical stalled-thread ABA
//! window as the other ring-index backends. The head word also carries a has-next flag, set
//! when the head block is known to be fully claimed by producers. The head
//! switch is held while the last-slot consumer moves the head to the next
//! block.
//!
//! `len`/`is_empty` use separate block-start atomics and never dereference a
//! block pointer loaded from the packed tail or the head block hint.

/// Number of slots in each block.
const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;
/// Mask for the slot offset within a block.
const BLOCK_MASK: usize = BLOCK_SIZE - 1;
/// Log2 of [`BLOCK_SIZE`].
const BLOCK_SHIFT: usize = 6;
use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::panic::RefUnwindSafe;
use std::ptr;
use std::sync::atomic::Ordering;

/// Bit just above the slot id in the packed tail, used as the block-switch
/// lock while the last-slot producer installs the next block.
const SWITCH: usize = 1usize << BLOCK_SHIFT;
/// Top bit of the head index word, held while the last-slot consumer moves the
/// head to the next block.
const HEAD_SWITCH: usize = 1usize << (usize::BITS - 1);
/// Bit below `HEAD_SWITCH`, set when the current head block is known to be
/// fully claimed by producers (the tail is in a later block). It travels in
/// the head index word so it is CASed together with the head position.
const HEAD_HAS_NEXT: usize = 1usize << (usize::BITS - 2);
/// Mask for the ring index stored in the low bits of the head word.
const HEAD_INDEX_MASK: usize = HEAD_HAS_NEXT - 1;

// `BlockNode` must be aligned enough for the low slot-id bits and the switch
// bit of a packed tail block pointer to be free, and the switch bit must not
// overlap the slot id.
const _: () = assert!(BLOCK_SIZE <= std::mem::align_of::<BlockNode<()>>());
const _: () = assert!(SWITCH > BLOCK_MASK);
const _: () = assert!(SWITCH < std::mem::align_of::<BlockNode<()>>());
// The head ring size must be a multiple of `BLOCK_SIZE` so a head wrap lands
// on a block boundary and reuses the normal block-switch handoff.
const _: () = assert!(HEAD_HAS_NEXT >= BLOCK_SIZE);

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
#[repr(align(128))]
struct BlockNode<T> {
    data: [Slot<T>; BLOCK_SIZE],
    /// Number of slots in this block that have not been read yet.
    used: AtomicUsize,
    next: AtomicPtr<BlockNode<T>>,
    /// Global index of slot 0 in this block, immutable after creation.
    start: usize,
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
    fn new(start: usize) -> *mut BlockNode<T> {
        unsafe {
            let layout = std::alloc::Layout::new::<BlockNode<T>>();
            let ptr = std::alloc::alloc_zeroed(layout).cast::<BlockNode<T>>();
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            ptr::addr_of_mut!((*ptr).used).write(AtomicUsize::new(BLOCK_SIZE));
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
        let mut out = SmallVec::<[T; BLOCK_SIZE]>::with_capacity(len);
        unsafe {
            // Fill in reverse order to preserve FIFO order while reading the
            // most recently claimed slots first (measured faster than forward
            // reads on the bulk benchmarks).
            let base = out.as_mut_ptr();
            for offset in (0..len).rev() {
                base.add(offset).write(self.get(start + offset));
            }
            out.set_len(len);
        }
        out
    }
}

#[inline]
fn unpack<T>(ptr: *mut BlockNode<T>) -> (*mut BlockNode<T>, usize) {
    let index = ptr.addr() & BLOCK_MASK;
    (ptr.map_addr(|a| a & !(BLOCK_MASK | SWITCH)), index)
}

#[inline]
fn pack<T>(ptr: *const BlockNode<T>, index: usize) -> *mut BlockNode<T> {
    ptr.cast_mut().map_addr(|a| a | index)
}

/// Consumer position. `index` is a ring counter in `0..HEAD_HAS_NEXT` with
/// `HEAD_SWITCH` set while a consumer moves to the next block and
/// `HEAD_HAS_NEXT` set when the head block is fully claimed by producers;
/// `block` is a hint pointing to the block containing `index`, updated under
/// the switch bit; `start` tracks the global start index of the head block so
/// `len`/`is_empty` can compute the pop index without dereferencing a block.
#[derive(Debug)]
struct Head<T> {
    /// Ring index of the next pop (top bits are the switch and has-next flags).
    index: AtomicUsize,

    /// Block containing the next pop.
    block: AtomicPtr<BlockNode<T>>,

    /// Global index of slot 0 in the head block.
    start: AtomicUsize,

    /// Adaptive small-batch `bulk_pop` delay hint: `0` when idle, `> 0` while
    /// reusing a recent observation of a concurrently advancing producer.
    delay: AtomicUsize,
}

/// Producer position. `ptr` is the packed `(block | id)` word with `SWITCH`
/// set while a producer moves to the next block; `start` tracks the global
/// start index of the tail block so `len`/`is_empty` can compute the push index
/// without dereferencing a block snapshot.
#[derive(Debug)]
struct Tail<T> {
    /// Global index of the next push, packed with the block pointer.
    ptr: AtomicPtr<BlockNode<T>>,

    /// Global index of slot 0 in the tail block.
    start: AtomicUsize,
}

/// An unbounded multi-producer, multi-consumer queue.
///
/// By default this uses the packed-pointer algorithm; see the
/// [`mpmc`](crate::mpmc) module documentation for the accepted provenance/ABA
/// caveats.
#[derive(Debug)]
pub struct Queue<T> {
    // ----------------------------------------
    // use for pop
    head: CachePadded<Head<T>>,

    // -----------------------------------------
    // use for push
    tail: CachePadded<Tail<T>>,

    /// Indicates that dropping a `Queue<T>` may drop values of type `T`.
    _marker: PhantomData<T>,
}

unsafe impl<T: Send> Send for Queue<T> {}
unsafe impl<T: Send> Sync for Queue<T> {}

// The atomic fields contain `UnsafeCell`; `T` is never exposed via `&self`.
impl<T> RefUnwindSafe for Queue<T> {}

impl<T> Queue<T> {
    /// create an mpmc queue
    pub const fn new() -> Self {
        Queue {
            head: CachePadded::new(Head {
                index: AtomicUsize::new(0),
                block: AtomicPtr::new(ptr::null_mut()),
                start: AtomicUsize::new(0),
                delay: AtomicUsize::new(0),
            }),
            tail: CachePadded::new(Tail {
                ptr: AtomicPtr::new(ptr::null_mut()),
                start: AtomicUsize::new(0),
            }),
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
    ///
    /// Only the last-slot producer of `block` calls this, and only once per
    /// block, so `next.next` has no competing writer and can be a plain
    /// release store.
    fn install_next_next(block: &BlockNode<T>, next_block: *mut BlockNode<T>) {
        let next = unsafe { &*next_block };
        debug_assert!(next.next.load(Ordering::Relaxed).is_null());
        let spare = block.spare.swap(ptr::null_mut(), Ordering::AcqRel);
        let new_block = if spare.is_null() {
            BlockNode::new(block.start + 2 * BLOCK_SIZE)
        } else {
            spare
        };
        next.next.store(new_block, Ordering::Release);
    }

    /// push a value to the back of queue
    pub fn push(&self, v: T) {
        let backoff = Backoff::new();
        let mut failed_once = false;
        let mut tail = self.tail.ptr.load(Ordering::Acquire);

        loop {
            if tail.addr() & SWITCH != 0 {
                backoff.snooze();
                tail = self.tail.ptr.load(Ordering::Acquire);
                continue;
            }

            if tail.is_null() {
                std::hint::cold_path();
                let init_lock = ptr::without_provenance_mut(SWITCH);
                match self.tail.ptr.compare_exchange_weak(
                    ptr::null_mut(),
                    init_lock,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let init_block = BlockNode::new(0);
                        let next_block = BlockNode::new(BLOCK_SIZE);
                        unsafe {
                            (&*init_block).next.store(next_block, Ordering::Relaxed);
                        }
                        self.head.block.store(init_block, Ordering::Release);
                        // Claim slot 0 immediately before releasing the init lock.
                        self.tail.ptr.store(pack(init_block, 1), Ordering::Release);
                        let block = unsafe { &*init_block };
                        let spare = BlockNode::new(2 * BLOCK_SIZE);
                        debug_assert!(block.spare.load(Ordering::Relaxed).is_null());
                        block.spare.store(spare, Ordering::Release);
                        block.set(0, v);
                        return;
                    }
                    Err(old) => {
                        tail = old;
                        backoff.spin();
                        continue;
                    }
                }
            }

            let (block_ptr, id) = unpack(tail);
            let new_tail = if id < BLOCK_MASK {
                pack(block_ptr, id + 1)
            } else {
                tail.map_addr(|a| a | SWITCH)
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
                    if id == BLOCK_MASK {
                        let next_block = block.next_block();
                        // Fallback for a delayed slot-0 producer. Normally the
                        // next-next block was already preallocated into
                        // `block.spare` at slot 0.
                        Self::install_next_next(block, next_block);
                        // Publish the new block start while the switch bit is
                        // still set: other producers spin on the switch, so no
                        // one can fill `next_block` and publish a newer start
                        // until the pointer store below releases them.
                        self.tail
                            .start
                            .store(block.start + BLOCK_SIZE, Ordering::Release);
                        self.tail.ptr.store(next_block, Ordering::Release);
                    } else if id == 0 {
                        // Preallocate the next-next block outside the boundary
                        // handoff, so the last-slot producer does no allocation.
                        // It is stored in this block rather than linked into
                        // the next block: consumers can free the next block
                        // while a delayed slot-0 producer is still running.
                        let spare = BlockNode::new(block.start + 2 * BLOCK_SIZE);
                        debug_assert!(block.spare.load(Ordering::Relaxed).is_null());
                        block.spare.store(spare, Ordering::Release);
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

    /// pop from the queue, if it's empty return None
    #[inline]
    pub fn pop(&self) -> Option<T> {
        let backoff = Backoff::new();
        let mut head = self.head.index.load(Ordering::Acquire);

        loop {
            if head & HEAD_SWITCH != 0 {
                // Another consumer is moving the head to the next block.
                backoff.snooze();
                head = self.head.index.load(Ordering::Acquire);
                continue;
            }
            let mut flags = head & HEAD_HAS_NEXT;
            let head_index = head & HEAD_INDEX_MASK;
            let id = head_index & BLOCK_MASK;
            let block_ptr = self.head.block.load(Ordering::Acquire);
            if block_ptr.is_null() {
                std::hint::cold_path();
                let tail = self.tail.ptr.load(Ordering::Acquire);
                if tail.is_null() {
                    return None;
                }
                backoff.snooze();
                head = self.head.index.load(Ordering::Acquire);
                continue;
            }
            if flags == 0 {
                let tail = self.tail.ptr.load(Ordering::Acquire);
                if tail.addr() & SWITCH != 0 {
                    // A producer has claimed the last slot of the tail block
                    // and is moving the tail to the next block; wait until the
                    // tail position is exact.
                    backoff.snooze();
                    head = self.head.index.load(Ordering::Acquire);
                    continue;
                }
                if pack(block_ptr, id) == tail {
                    return None;
                }
                // The tail already moved into a later block, so every slot of
                // the current head block is claimed; upgrade the head hint for
                // the following pops in this block.
                let (tail_block, _) = unpack(tail);
                if !ptr::eq(block_ptr, tail_block) {
                    flags = HEAD_HAS_NEXT;
                }
            }

            let new_index = (head_index + 1) & HEAD_INDEX_MASK;
            let new_head = if id < BLOCK_MASK {
                new_index | flags
            } else {
                new_index | HEAD_SWITCH
            };

            // Only the scalar ring index is CASed, so a recycled block address
            // cannot make a stale snapshot match a newer block.
            match self.head.index.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let block = unsafe { &*block_ptr };
                    if id == BLOCK_MASK {
                        let next_block = block.next_block();
                        let next_start = block.start + BLOCK_SIZE;
                        let tail_index = self.tail_index();
                        let next_has_next = tail_index >= next_start + BLOCK_SIZE;
                        self.head.start.store(next_start, Ordering::Release);
                        self.head.block.store(next_block, Ordering::Relaxed);
                        let next_head = (next_start & HEAD_INDEX_MASK)
                            | if next_has_next { HEAD_HAS_NEXT } else { 0 };
                        self.head.index.store(next_head, Ordering::Release);
                    }
                    // Wait for the producer to publish the value, then read it.
                    let v = block.get(id);
                    if block.mark_slots_read(1) {
                        Self::free_block(block_ptr);
                    }
                    return Some(v);
                }
                Err(old) => {
                    head = old;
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
    #[inline]
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        let backoff = Backoff::new();
        let mut head = self.head.index.load(Ordering::Acquire);

        loop {
            if head & HEAD_SWITCH != 0 {
                backoff.snooze();
                head = self.head.index.load(Ordering::Acquire);
                continue;
            }

            let flags = head & HEAD_HAS_NEXT;
            let head_index = head & HEAD_INDEX_MASK;
            let id = head_index & BLOCK_MASK;
            let head_block_ptr = self.head.block.load(Ordering::Acquire);
            if head_block_ptr.is_null() {
                std::hint::cold_path();
                let tail = self.tail.ptr.load(Ordering::Acquire);
                if tail.is_null() {
                    return SmallVec::new();
                }
                backoff.snooze();
                head = self.head.index.load(Ordering::Acquire);
                continue;
            }
            let mut tail_before = None;
            let end_id = if flags != 0 {
                BLOCK_SIZE
            } else {
                let tail = self.tail.ptr.load(Ordering::Acquire);
                if tail.addr() & SWITCH != 0 {
                    backoff.snooze();
                    head = self.head.index.load(Ordering::Acquire);
                    continue;
                }
                tail_before = Some(tail);
                let (tail_block_ptr, tail_id) = unpack(tail);
                if ptr::eq(head_block_ptr, tail_block_ptr) {
                    if id >= tail_id {
                        return SmallVec::new();
                    }
                    tail_id
                } else {
                    BLOCK_SIZE
                }
            };

            let len = end_id - id;
            let crossing = end_id == BLOCK_SIZE;
            let new_index = (head_index + len) & HEAD_INDEX_MASK;
            let new_head = if crossing {
                new_index | HEAD_SWITCH
            } else {
                new_index | flags
            };

            // Only the scalar ring index is CASed, so a recycled block address
            // cannot make a stale snapshot match a newer block.
            match self.head.index.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let block = unsafe { &*head_block_ptr };
                    if crossing {
                        let next_block = block.next_block();
                        let next_start = block.start + BLOCK_SIZE;
                        let tail_index = self.tail_index();
                        let next_has_next = tail_index >= next_start + BLOCK_SIZE;
                        self.head.start.store(next_start, Ordering::Release);
                        self.head.block.store(next_block, Ordering::Relaxed);
                        let next_head = (next_start & HEAD_INDEX_MASK)
                            | if next_has_next { HEAD_HAS_NEXT } else { 0 };
                        self.head.index.store(next_head, Ordering::Release);
                    }
                    crate::delay_small_bulk_batch(len, BLOCK_SIZE, &self.head.delay, || {
                        tail_before
                            .is_some_and(|tail| self.tail.ptr.load(Ordering::Relaxed) != tail)
                    });
                    let value = block.copy_to_bulk(id, len);
                    if block.mark_slots_read(len) {
                        Self::free_block(head_block_ptr);
                    }
                    return value;
                }
                Err(old) => {
                    head = old;
                    backoff.spin();
                }
            }
        }
    }

    /// Compute the global pop index without dereferencing a block.
    ///
    /// Used only by the approximate `len`/`is_empty`, so the loads are
    /// `Relaxed`; the reader may pair a newer `start` with an older head slot
    /// id (an overestimate of at most `BLOCK_MASK`).
    #[inline]
    fn head_index(&self) -> usize {
        let start = self.head.start.load(Ordering::Relaxed);
        let head = self.head.index.load(Ordering::Relaxed);
        // While the switch bit is set a consumer has claimed the rest of the
        // block; the next pop position is the next block's start, already in
        // `start` (an older `start` snapshot just underestimates).
        let id = if head & HEAD_SWITCH != 0 {
            0
        } else {
            head & BLOCK_MASK
        };
        start + id
    }

    /// Compute the global push index without dereferencing a block loaded from
    /// the packed tail.
    #[inline]
    fn tail_index(&self) -> usize {
        let start = self.tail.start.load(Ordering::Acquire);
        let tail = self.tail.ptr.load(Ordering::Acquire);
        let addr = tail.addr();
        let id = if addr & SWITCH != 0 {
            0
        } else {
            addr & BLOCK_MASK
        };
        start + id
    }

    /// Get an approximate number of elements in the queue.
    ///
    /// The head and tail indices are not snapshotted atomically, so under
    /// concurrent access the returned value may over- or underestimate the
    /// queue length, but it never underflows.
    #[inline]
    pub fn len(&self) -> usize {
        let pop_index = self.head_index();
        let push_index = self.tail_index();
        push_index.saturating_sub(pop_index)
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

        let head = self.head.index.load(Ordering::Acquire);
        let head_block = self.head.block.load(Ordering::Acquire);
        let tail = self.tail.ptr.load(Ordering::Acquire);
        let (tail_block, tail_id) = unpack(tail);
        assert_eq!(head & HEAD_SWITCH, 0);
        assert_eq!(tail.addr() & SWITCH, 0);
        assert_eq!(head & BLOCK_MASK, tail_id);
        assert!(ptr::eq(head_block, tail_block));

        let mut block = head_block;
        while !block.is_null() {
            let next = unsafe { (*block).next.load(Ordering::Acquire) };
            Self::free_block(block);
            block = next;
        }
    }
}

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
    fn const_new_and_empty_ops() {
        static STATIC_Q: Queue<usize> = Queue::new();
        assert!(STATIC_Q.is_empty());
        assert_eq!(STATIC_Q.len(), 0);
        assert_eq!(STATIC_Q.pop(), None);
        assert!(STATIC_Q.bulk_pop().is_empty());

        STATIC_Q.push(42);
        assert_eq!(STATIC_Q.len(), 1);
        assert!(!STATIC_Q.is_empty());
        assert_eq!(STATIC_Q.pop(), Some(42));
        assert!(STATIC_Q.is_empty());

        let q = const { Queue::<usize>::new() };
        assert_eq!(q.pop(), None);
        assert!(q.bulk_pop().is_empty());
        drop(q);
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
