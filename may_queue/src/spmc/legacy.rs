//! Original packed-pointer spmc backend, used by default.
//!
//! The head is a single atomic word packing the block address, the slot id in
//! the low [`BLOCK_SHIFT`](super::BLOCK_SHIFT) bits, and a switch lock in the
//! bit just above the slot id (`BlockNode` is 128-byte aligned so those bits
//! are free). On 64-bit targets the top bit (bit 63) is an additional
//! `HEAD_HAS_NEXT` hint, since user-space pointers leave that bit free; on
//! 32-bit targets the hint is disabled. The switch lock is held while a
//! consumer moves the head to the next block.
//!
//! `HEAD_HAS_NEXT` marks a head block that is known to be completely pushed by
//! the producer (the same hint `mpmc` uses). Consumers then skip the
//! producer-hot tail snapshots and the rollback check while consuming that
//! block, only refreshing the tail when the head crosses into the next block.
//!
//! This is the fastest measured implementation (performance is the first
//! priority), with the caveats documented in `docs/queue_handoff.md`:
//!
//! * A recycled block address can make a stalled consumer's CAS match a
//!   reused address plus the same slot id. Hardware still CASes the full
//!   packed `(block, id)` word, but strict Rust provenance (Miri) flags the
//!   pointer dance after block reuse.
//! * Stale `tail_block`/`push_index` snapshots can speculatively claim
//!   not-yet-pushed slots; the claim is rolled back with a CAS before
//!   returning `None`, so no producer is required to make progress.
//! * `len`/`is_empty` use a separate head block-start atomic and never
//!   dereference a block pointer loaded from the packed head.

use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::panic::RefUnwindSafe;
use std::ptr;
use std::sync::atomic::Ordering;

use super::{BLOCK_MASK, BLOCK_SHIFT, BLOCK_SIZE};

/// Bit just above the slot id in the packed head, used as the block-switch
/// lock while the last-slot consumer installs the next block.
const HEAD_SWITCH: usize = 1usize << BLOCK_SHIFT;

/// Top bit of the packed head, set when the current head block is known to be
/// completely pushed by the producer (the `has_next` hint from `mpmc`).
///
/// When set, `pop`/`local_pop`/`bulk_pop` can consume the remaining slots of
/// the head block without loading the producer-hot tail index or running the
/// rollback check. The flag travels in the packed head word so it is CASed
/// together with the head position. It is only used on 64-bit targets, where
/// user-space addresses leave the top bit free; on 32-bit targets the flag is
/// disabled and the original tail-snapshot path is always used.
const HEAD_HAS_NEXT: usize = if usize::BITS >= 64 {
    1usize << (usize::BITS - 1)
} else {
    0
};

// `BlockNode` must be aligned enough for the low slot-id bits and the switch
// bit of a block pointer to be free, and the switch bit must not overlap the
// slot id.
const _: () = assert!(BLOCK_SIZE <= std::mem::align_of::<BlockNode<()>>());
const _: () = assert!(HEAD_SWITCH > BLOCK_MASK);
const _: () = assert!(HEAD_SWITCH < std::mem::align_of::<BlockNode<()>>());

/// A slot in a block.
struct Slot<T> {
    /// The value.
    value: UnsafeCell<MaybeUninit<T>>,
}

/// a block node contains a bunch of items stored in a array
/// this could make the malloc/free not that frequent, also
/// the array could speed up list operations
#[repr(align(128))]
struct BlockNode<T> {
    data: [Slot<T>; BLOCK_SIZE],
    used: AtomicUsize,
    next: AtomicPtr<BlockNode<T>>,
    start: usize, // start index of the block, immutable after creation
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
    fn new(index: usize) -> *mut BlockNode<T> {
        unsafe {
            let layout = std::alloc::Layout::new::<BlockNode<T>>();
            let ptr = std::alloc::alloc_zeroed(layout).cast::<BlockNode<T>>();
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            ptr::addr_of_mut!((*ptr).used).write(AtomicUsize::new(BLOCK_SIZE));
            ptr::addr_of_mut!((*ptr).start).write(index);
            ptr
        }
    }

    /// write index with data
    #[inline]
    fn set(&self, index: usize, v: T) {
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
    fn copy_to_bulk(&self, start: usize, end: usize) -> SmallVec<[T; BLOCK_SIZE]> {
        let len = end - start;
        let start = start & BLOCK_MASK;
        (start..start + len).map(|id| self.get(id)).collect()
    }
}

#[inline]
fn unpack<T>(ptr: *mut BlockNode<T>) -> (*mut BlockNode<T>, usize) {
    let index = ptr.addr() & BLOCK_MASK;
    (
        ptr.map_addr(|a| a & !(BLOCK_MASK | HEAD_SWITCH | HEAD_HAS_NEXT)),
        index,
    )
}

#[inline]
fn pack<T>(ptr: *const BlockNode<T>, index: usize) -> *mut BlockNode<T> {
    ptr.cast_mut().map_addr(|a| a | index)
}

/// Whether the packed head word carries the `HEAD_HAS_NEXT` hint.
#[inline]
fn head_has_next<T>(head: *mut BlockNode<T>) -> bool {
    head.addr() & HEAD_HAS_NEXT != 0
}

/// Build the packed head for a next block, setting `HEAD_HAS_NEXT` when the
/// block is already fully pushed by the producer.
#[inline]
fn pack_next<T>(ptr: *mut BlockNode<T>, has_next: bool) -> *mut BlockNode<T> {
    let flag = if has_next { HEAD_HAS_NEXT } else { 0 };
    ptr.map_addr(|a| a | flag)
}

/// Consumer position. `ptr` is the packed `(block | id)` word with
/// `HEAD_SWITCH` set while a consumer moves to the next block; `start` tracks
/// the global start index of the head block and is updated during the handoff
/// so `len`/`is_empty` can compute the pop index without dereferencing a block
/// snapshot.
#[derive(Debug)]
struct Head<T> {
    /// Global index of the next pop, packed with the block pointer.
    ptr: AtomicPtr<BlockNode<T>>,

    /// Global index of slot 0 in the head block.
    start: AtomicUsize,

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
/// This is the default backend (selected when the `ring` feature is
/// disabled); it uses the original packed-pointer head algorithm on all
/// targets. See the [`spmc`](super) module documentation for the accepted
/// provenance/ABA caveats.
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
    /// create an spmc queue
    pub const fn new() -> Self {
        Queue {
            head: CachePadded::new(Head {
                ptr: AtomicPtr::new(ptr::null_mut()),
                start: AtomicUsize::new(0),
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
    // This is called via the scheduler's local run queue on every yield; keep
    // it inlined into the schedule callback instead of a tail call.
    #[inline(always)]
    pub unsafe fn push(&self, v: T) {
        // SAFETY: the caller guarantees there is no concurrent producer, and
        // all previous producer mutations happened-before this call.
        let mut tail_ptr = unsafe { self.tail.block.unsync_load() };
        if tail_ptr.is_null() {
            std::hint::cold_path();
            tail_ptr = BlockNode::new(0);
            self.head.ptr.store(pack(tail_ptr, 0), Ordering::Release);
            self.tail.block.store(tail_ptr, Ordering::Relaxed);
        }
        let tail = unsafe { &*tail_ptr };
        let push_index = unsafe { self.tail.index.unsync_load() };
        // store the data
        tail.set(push_index, v);
        // need this to make sure the data is stored before the index is updated
        std::sync::atomic::fence(Ordering::Release);

        // alloc new block node if the tail is full
        let new_index = push_index.wrapping_add(1);
        if new_index & BLOCK_MASK == 0 {
            let new_tail = BlockNode::new(new_index);
            // when other thread access next, we already Acquire the container node
            tail.next.store(new_tail, Ordering::Release);
            self.tail.block.store(new_tail, Ordering::Relaxed);
        }

        // commit the push
        self.tail.index.store(new_index, Ordering::Release);
    }

    /// Roll back a speculative head claim from `new_head` to `head` unless the
    /// producer has already pushed everything up to `ready_at`.
    ///
    /// Returns `true` if the head was restored to `head`, or `false` once
    /// `tail.index >= ready_at` (the claimed slots are now pushed and the
    /// caller should read them normally).
    ///
    /// No block-reuse ABA is possible here: the caller's claimed slot(s) are
    /// still unread (`used` has not been decremented), so the block cannot be
    /// freed or reallocated at the same address. A matching `new_head` can
    /// only come from speculative claimants ahead of us rolling back within
    /// the same live block. The CAS only fails while another consumer has
    /// speculatively claimed past us; that consumer rolls back through this
    /// same path (or the producer advances `tail.index`, exiting via the
    /// check above), so rollbacks cascade back to us.
    #[inline]
    fn rollback_head(
        &self,
        head: *mut BlockNode<T>,
        new_head: *mut BlockNode<T>,
        ready_at: usize,
    ) -> bool {
        let backoff = Backoff::new();
        while ready_at > self.tail.index.load(Ordering::Acquire) {
            // Avoid taking the head cache line exclusively when another
            // consumer has already moved it.
            if std::ptr::eq(self.head.ptr.load(Ordering::Acquire), new_head)
                && self
                    .head
                    .ptr
                    .compare_exchange_weak(new_head, head, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                return true;
            }
            backoff.snooze();
        }
        false
    }

    /// pop from the queue, if it's empty return None
    #[inline]
    pub fn pop(&self) -> Option<T> {
        let backoff = Backoff::new();
        let mut head = self.head.ptr.load(Ordering::Acquire);

        loop {
            head = head.map_addr(|a| a & !HEAD_SWITCH);
            let has_next = head_has_next(head);
            let (block, id) = unpack(head);
            if block.is_null() {
                std::hint::cold_path();
                if self.tail.index.load(Ordering::Acquire) == 0 {
                    return None;
                }
                backoff.snooze();
                head = self.head.ptr.load(Ordering::Acquire);
                continue;
            }
            let push_index = if has_next {
                0
            } else {
                // Tail snapshots are only needed when the head block is not
                // known to be fully pushed; a `HEAD_HAS_NEXT` block skips the
                // producer-hot tail line entirely.
                let push_index = self.tail.index.load(Ordering::Acquire);
                let tail_block = self.tail.block.load(Ordering::Acquire);
                if std::ptr::eq(block, tail_block) && id >= (push_index & BLOCK_MASK) {
                    return None;
                }
                push_index
            };

            let flag = if has_next { HEAD_HAS_NEXT } else { 0 };
            let new_head = if id != BLOCK_MASK {
                pack(block, (id + 1) | flag)
            } else {
                head.map_addr(|a| a | HEAD_SWITCH)
            };

            // Even if ABA happens because a freed block's address is reused
            // for a later block at the same slot id, the CAS is still safe:
            // the packed word fully encodes the claimed (block address, slot
            // id), so a successful CAS moves the head from that exact position
            // to the next one and `block_ptr`/`id` still name the current head
            // block and slot. Strict provenance tools (Miri) may still flag
            // the recycled pointer; see the module docs.
            match self.head.ptr.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // the block may be stale before the CAS, only deref it after success
                    let block_ptr = block;
                    let block = unsafe { &*block_ptr };
                    let block_start = block.start;
                    let pop_index = block_start + id;
                    // If the claimed slot has not been pushed yet (stale
                    // tail snapshot or ABA), roll the claim back and report
                    // empty; if the producer pushed it meanwhile, read it
                    // below. A block marked `HEAD_HAS_NEXT` is already fully
                    // pushed, and `pop_index < push_index` means the snapshot
                    // already observed the push, so neither needs a tail load.
                    if !has_next
                        && pop_index >= push_index
                        && self.rollback_head(head, new_head, pop_index + 1)
                    {
                        return None;
                    }
                    if id == BLOCK_MASK {
                        let next = block.next.load(Ordering::Acquire);
                        let next_start = block_start + BLOCK_SIZE;
                        let tail_index = self.tail.index.load(Ordering::Acquire);
                        let next_has_next =
                            HEAD_HAS_NEXT != 0 && tail_index >= next_start + BLOCK_SIZE;
                        self.head.start.store(next_start, Ordering::Release);
                        self.head
                            .ptr
                            .store(pack_next(next, next_has_next), Ordering::Release);
                    }
                    // get the data
                    let v = block.get(id);

                    if block.mark_slots_read(1) {
                        // we need to free the old block
                        let _unused_block = unsafe { Box::from_raw(block_ptr) };
                    }
                    return Some(v);
                }
                Err(i) => {
                    head = i;
                    backoff.spin();
                }
            }
        }
    }

    /// pop from the queue on the producer thread
    #[inline]
    pub(super) fn local_pop(&self) -> Option<T> {
        let backoff = Backoff::new();
        let mut head = self.head.ptr.load(Ordering::Acquire);
        // this is used for local pop, we can sure that push_index is not changed
        let push_index = unsafe { self.tail.index.unsync_load() };
        let tail_block = unsafe { self.tail.block.unsync_load() };

        loop {
            head = head.map_addr(|a| a & !HEAD_SWITCH);
            let has_next = head_has_next(head);
            let (block, id) = unpack(head);
            if !has_next && std::ptr::eq(block, tail_block) && id >= (push_index & BLOCK_MASK) {
                return None;
            }

            let flag = if has_next { HEAD_HAS_NEXT } else { 0 };
            let new_head = if id != BLOCK_MASK {
                pack(block, (id + 1) | flag)
            } else {
                head.map_addr(|a| a | HEAD_SWITCH)
            };

            // Even if ABA happens because a freed block's address is reused
            // for a later block at the same slot id, the CAS is still safe:
            // the packed word fully encodes the claimed (block address, slot
            // id), so a successful CAS moves the head from that exact position
            // to the next one and `block_ptr`/`id` still name the current head
            // block and slot. Strict provenance tools (Miri) may still flag
            // the recycled pointer; see the module docs.
            match self.head.ptr.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // the block may be stale before the CAS, only deref it after success
                    let block_ptr = block;
                    let block = unsafe { &*block_ptr };
                    let block_start = block.start;
                    let pop_index = block_start + id;
                    // ABA/stale-snapshot race: roll back the speculative
                    // claim (or read the slot below if the producer caught up
                    // meanwhile). The `pop_index >= push_index` guard is a
                    // fast path: when the slot is already pushed,
                    // `rollback_head` would return `false` immediately.
                    // `HEAD_HAS_NEXT` means the whole block is already pushed.
                    if !has_next
                        && pop_index >= push_index
                        && self.rollback_head(head, new_head, pop_index + 1)
                    {
                        return None;
                    }
                    if id == BLOCK_MASK {
                        let next = block.next.load(Ordering::Acquire);
                        let next_start = block_start + BLOCK_SIZE;
                        let next_has_next =
                            HEAD_HAS_NEXT != 0 && push_index >= next_start + BLOCK_SIZE;
                        self.head.start.store(next_start, Ordering::Release);
                        self.head
                            .ptr
                            .store(pack_next(next, next_has_next), Ordering::Release);
                    }

                    // get the data
                    let v = block.get(id);

                    if block.mark_slots_read(1) {
                        // we need to free the old block
                        let _unused_block = unsafe { Box::from_raw(block_ptr) };
                    }
                    return Some(v);
                }
                Err(i) => {
                    head = i;
                    backoff.spin();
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
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        self.bulk_pop_inner::<true>()
    }

    /// Like [`Self::bulk_pop`], but skips the small-batch adaptive delay.
    ///
    /// Used by [`Steal::steal_into`](super::Steal::steal_into): work stealing
    /// usually takes a small batch, and delaying there makes the thief wait
    /// before it can run the stolen task.
    #[inline]
    pub(super) fn bulk_pop_no_delay(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        self.bulk_pop_inner::<false>()
    }

    #[inline]
    fn bulk_pop_inner<const DELAY: bool>(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        let mut head = self.head.ptr.load(Ordering::Acquire);
        let mut tail_snapshot = 0usize;

        'outer: loop {
            head = head.map_addr(|a| a & !HEAD_SWITCH);
            let has_next = head_has_next(head);
            let (block, id) = unpack(head);
            if block.is_null() {
                std::hint::cold_path();
                if self.tail.index.load(Ordering::Acquire) == 0 {
                    return SmallVec::new();
                }
                head = self.head.ptr.load(Ordering::Acquire);
                continue 'outer;
            }

            let new_id = if has_next {
                // The whole block is already pushed; claim the rest of it and
                // switch the head to the next block without touching the tail.
                0
            } else {
                let push_index = self.tail.index.load(Ordering::Acquire);
                tail_snapshot = push_index;
                let tail_block = self.tail.block.load(Ordering::Acquire);
                let push_id = push_index & BLOCK_MASK;
                // empty: the head is in the tail block and has caught up with
                // the push index
                if std::ptr::eq(block, tail_block) && id >= push_id {
                    return SmallVec::new();
                }
                if !std::ptr::eq(block, tail_block) {
                    0
                } else {
                    push_id
                }
            };

            let new_head = if new_id == 0 {
                head.map_addr(|a| a | HEAD_SWITCH)
            } else {
                pack(block, new_id)
            };

            // Even if ABA happens because a freed block's address is reused
            // for a later block at the same slot id, the CAS is still safe:
            // the packed word fully encodes the claimed (block address, slot
            // id), so a successful CAS moves the head from that exact position
            // to the next one and `block_ptr`/`id` still name the current head
            // block and slot. Strict provenance tools (Miri) may still flag
            // the recycled pointer; see the module docs.
            match self.head.ptr.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // the block may be stale before the CAS, only deref it after success
                    let block_ptr = block;
                    let block = unsafe { &*block_ptr };
                    let block_start = block.start;
                    let pop_index = block_start + id;

                    let end;
                    let mut fresh_tail = 0usize;
                    if has_next {
                        // Fully pushed: no rollback check, and copy the rest of
                        // the block.
                        let block_end = block_start + BLOCK_SIZE;
                        end = block_end;
                        let next = block.next.load(Ordering::Acquire);
                        let tail_index = self.tail.index.load(Ordering::Acquire);
                        let next_has_next =
                            HEAD_HAS_NEXT != 0 && tail_index >= block_end + BLOCK_SIZE;
                        self.head.start.store(block_end, Ordering::Release);
                        self.head
                            .ptr
                            .store(pack_next(next, next_has_next), Ordering::Release);
                    } else if new_id == 0 {
                        let mut push_index = self.tail.index.load(Ordering::Acquire);
                        if pop_index >= push_index {
                            // If the slot is still unpushed, roll back and
                            // return empty; otherwise refresh and copy below.
                            if self.rollback_head(head, new_head, pop_index + 1) {
                                return SmallVec::new();
                            }
                            push_index = self.tail.index.load(Ordering::Acquire);
                        }
                        fresh_tail = push_index;
                        end = std::cmp::min(block_start + BLOCK_SIZE, push_index);
                        let end_id = end & BLOCK_MASK;
                        if end_id == 0 {
                            let next = block.next.load(Ordering::Acquire);
                            let next_start = block_start + BLOCK_SIZE;
                            // `push_index` was loaded after the CAS above, so
                            // it is a fresh tail snapshot for the next flag.
                            let next_has_next =
                                HEAD_HAS_NEXT != 0 && push_index >= next_start + BLOCK_SIZE;
                            self.head.start.store(next_start, Ordering::Release);
                            self.head
                                .ptr
                                .store(pack_next(next, next_has_next), Ordering::Release);
                        } else {
                            let new_head = pack(block, end_id);
                            self.head.ptr.store(new_head, Ordering::Release);
                        }
                    } else {
                        end = block_start + new_id;
                        // Normally `end <= tail.index` because `new_id` came
                        // from a tail snapshot. If the ABA/stale-snapshot race
                        // extended the claimed range past the tail, roll back
                        // and retry with fresh snapshots; if the producer
                        // caught up, copy the now-pushed range below.
                        if self.rollback_head(head, new_head, end) {
                            continue 'outer;
                        }
                    }

                    if DELAY {
                        crate::delay_small_bulk_batch(
                            end - pop_index,
                            BLOCK_SIZE,
                            &self.head.delay,
                            || {
                                if has_next {
                                    false
                                } else if new_id == 0 {
                                    fresh_tail != tail_snapshot
                                } else {
                                    self.tail.index.load(Ordering::Relaxed) != tail_snapshot
                                }
                            },
                        );
                    }
                    // get the data
                    let value = block.copy_to_bulk(pop_index, end);

                    if block.mark_slots_read(end - pop_index) {
                        // we need to free the old block
                        let _unused_block = unsafe { Box::from_raw(block_ptr) };
                    }
                    return value;
                }
                Err(i) => {
                    head = i;
                }
            }
        }
    }

    /// Compute the global pop index without dereferencing a block loaded from
    /// the packed head.
    ///
    /// `start` is loaded before the packed head. A block handoff stores the
    /// next block's start before publishing the new head, so a reader can only
    /// pair an older start with a newer head (an underestimate) or the next
    /// start with the switch bit set (the next pop position).
    #[inline]
    fn head_index(&self) -> usize {
        let start = self.head.start.load(Ordering::Acquire);
        let head = self.head.ptr.load(Ordering::Acquire);
        let addr = head.addr();
        // While the switch bit is set a consumer has claimed the rest of the
        // block; the next pop position is the next block's start, already in
        // `start` (an older `start` snapshot just underestimates).
        let id = if addr & HEAD_SWITCH != 0 {
            0
        } else {
            addr & BLOCK_MASK
        };
        start + id
    }

    /// Get an approximate number of elements in the queue.
    ///
    /// The head and tail indices are not snapshotted atomically, so under
    /// concurrent access the returned value may overestimate the length, but
    /// it never underflows.
    #[inline]
    pub fn len(&self) -> usize {
        let pop_index = self.head_index();
        let push_index = self.tail.index.load(Ordering::Acquire);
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
        // INLINE on the dropping stack - for a large T that alone can
        // overflow a small coroutine stack. pop() moves one T at a time.
        while self.pop().is_some() {}
        let head = self.head.ptr.load(Ordering::Acquire);
        let (block, id) = unpack(head);
        let push_index = self.tail.index.load(Ordering::Acquire);
        assert_eq!(self.head.start.load(Ordering::Relaxed) + id, push_index);

        let tail = self.tail.block.load(Ordering::Acquire);
        assert_eq!(block, tail);
        if !block.is_null() {
            let _unused_block = unsafe { Box::from_raw(block) };
        }
    }
}
