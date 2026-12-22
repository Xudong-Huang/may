//! Original packed-pointer mpmc backend, used by default.
//!
//! Both the head and the tail are single atomic words packing the block
//! address in the upper bits, the slot id in the low
//! [`BLOCK_SHIFT`](super::BLOCK_SHIFT) bits, and a switch lock in the bit just
//! above the slot id (`BlockNode` is 256-byte aligned so that bit and the
//! head's has-next bit are free on every target). The tail switch is held
//! while the last-slot producer moves the tail to the next block; the head
//! switch is held while the last-slot consumer moves the head to the next
//! block. The head word also carries a has-next flag, set when the head block
//! is known to be fully claimed by producers.
//!
//! This is the fastest measured implementation (performance is the first
//! priority), with the caveats documented in `docs/queue_handoff.md`:
//!
//! * A recycled block address can make a stalled thread's CAS match a reused
//!   address plus the same slot id. Hardware still CASes the full packed
//!   `(block, id)` word, but strict Rust provenance (Miri) flags the pointer
//!   dance after block reuse.
//! * `len`/`is_empty` use separate block-start atomics and never dereference a
//!   block pointer loaded from the packed positions.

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

/// Bit just above the slot id in a packed position, used as the block-switch
/// lock while the last-slot thread installs the next block.
const SWITCH: usize = 1usize << BLOCK_SHIFT;
/// Bit above `SWITCH` in the packed head, set when the current head block is
/// known to be fully claimed by producers (the tail is in a later block). It
/// travels in the packed head word so it cannot be paired with a recycled
/// block address.
const HEAD_HAS_NEXT: usize = 1usize << (BLOCK_SHIFT + 1);

// `BlockNode` must be aligned enough for the low slot-id bits, the switch bit,
// and the has-next bit of a block pointer to be free, and the switch bit must
// not overlap the slot id.
const _: () = assert!(BLOCK_SIZE <= std::mem::align_of::<BlockNode<()>>());
const _: () = assert!(SWITCH > BLOCK_MASK);
const _: () = assert!(HEAD_HAS_NEXT > SWITCH);
const _: () = assert!(HEAD_HAS_NEXT < std::mem::align_of::<BlockNode<()>>());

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
#[repr(align(256))]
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

#[inline]
fn unpack<T>(ptr: *mut BlockNode<T>) -> (*mut BlockNode<T>, usize) {
    let index = ptr.addr() & BLOCK_MASK;
    (
        ptr.map_addr(|a| a & !(BLOCK_MASK | SWITCH | HEAD_HAS_NEXT)),
        index,
    )
}

#[inline]
fn pack<T>(ptr: *const BlockNode<T>, index: usize) -> *mut BlockNode<T> {
    ptr.cast_mut().map_addr(|a| a | index)
}

/// Add the packed head flags (`HEAD_HAS_NEXT`) to a freshly packed position.
#[inline]
fn with_head_flags<T>(ptr: *mut BlockNode<T>, flags: usize) -> *mut BlockNode<T> {
    ptr.map_addr(|a| a | (flags & HEAD_HAS_NEXT))
}

/// Consumer position. `ptr` is the packed `(block | id)` word with `SWITCH`
/// set while a consumer moves to the next block and `HEAD_HAS_NEXT` set when
/// the head block is fully claimed by producers; `start` tracks the global
/// start index of the head block so `len`/`is_empty` can compute the pop index
/// without dereferencing a block snapshot.
#[derive(Debug)]
struct Head<T> {
    /// Global index of the next pop, packed with the block pointer.
    ptr: AtomicPtr<BlockNode<T>>,

    /// Global index of slot 0 in the head block.
    start: AtomicUsize,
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
/// [`mpmc`](super) module documentation for the accepted provenance/ABA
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
    pub fn new() -> Self {
        let init_block = BlockNode::new(0);
        let next_block = BlockNode::new(BLOCK_SIZE);
        unsafe {
            (&*init_block).next.store(next_block, Ordering::Relaxed);
        }
        Queue {
            head: CachePadded::new(Head {
                ptr: AtomicPtr::new(pack(init_block, 0)),
                start: AtomicUsize::new(0),
            }),
            tail: CachePadded::new(Tail {
                ptr: AtomicPtr::new(pack(init_block, 0)),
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
    fn install_next_next(block: &BlockNode<T>, next_block: *mut BlockNode<T>) {
        let next = unsafe { &*next_block };
        if next.next.load(Ordering::Acquire).is_null() {
            let spare = block.spare.swap(ptr::null_mut(), Ordering::AcqRel);
            let new_block = if spare.is_null() {
                BlockNode::new(block.start + 2 * BLOCK_SIZE)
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
        let mut tail = self.tail.ptr.load(Ordering::Acquire);

        loop {
            if tail.addr() & SWITCH != 0 {
                backoff.spin();
                tail = self.tail.ptr.load(Ordering::Acquire);
                continue;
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
                    tail = old;
                    backoff.spin();
                }
            }
        }
    }

    /// pop from the queue, if it's empty return None
    pub fn pop(&self) -> Option<T> {
        let backoff = Backoff::new();
        let mut head = self.head.ptr.load(Ordering::Acquire);

        loop {
            if head.addr() & SWITCH != 0 {
                // Another consumer is moving the head to the next block.
                backoff.snooze();
                head = self.head.ptr.load(Ordering::Acquire);
                continue;
            }
            let flags = head.addr() & HEAD_HAS_NEXT;
            if flags == 0 {
                let tail = self.tail.ptr.load(Ordering::Acquire);
                if tail.addr() & SWITCH != 0 {
                    // A producer has claimed the last slot of the tail block
                    // and is moving the tail to the next block; wait until the
                    // tail position is exact.
                    backoff.snooze();
                    head = self.head.ptr.load(Ordering::Acquire);
                    continue;
                }
                if head == tail {
                    return None;
                }
            }

            let (block_ptr, id) = unpack(head);
            let new_head = if id < BLOCK_MASK {
                with_head_flags(pack(block_ptr, id + 1), flags)
            } else {
                head.map_addr(|a| a | SWITCH)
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
                    let block = unsafe { &*block_ptr };
                    if id == BLOCK_MASK {
                        let next_block = block.next_block();
                        let next_start = block.start + BLOCK_SIZE;
                        let tail_index = self.tail_index();
                        let next_has_next = tail_index >= next_start + BLOCK_SIZE;
                        self.head.start.store(next_start, Ordering::Release);
                        let next_head = with_head_flags(
                            next_block,
                            if next_has_next { HEAD_HAS_NEXT } else { 0 },
                        );
                        self.head.ptr.store(next_head, Ordering::Release);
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
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        let backoff = Backoff::new();
        let mut head = self.head.ptr.load(Ordering::Acquire);

        loop {
            if head.addr() & SWITCH != 0 {
                backoff.snooze();
                head = self.head.ptr.load(Ordering::Acquire);
                continue;
            }

            let flags = head.addr() & HEAD_HAS_NEXT;
            let (head_block_ptr, id) = unpack(head);
            let end_id = if flags != 0 {
                BLOCK_SIZE
            } else {
                let tail = self.tail.ptr.load(Ordering::Acquire);
                if tail.addr() & SWITCH != 0 {
                    backoff.snooze();
                    head = self.head.ptr.load(Ordering::Acquire);
                    continue;
                }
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
            let new_head = if crossing {
                head.map_addr(|a| a | SWITCH)
            } else {
                with_head_flags(pack(head_block_ptr, end_id), flags)
            };

            // Even if ABA happens because a freed block's address is reused
            // for a later block at the same slot id, the CAS is still safe:
            // the packed word fully encodes the claimed (block address, slot
            // id), so a successful CAS moves the head from that exact position
            // to the next one and `head_block_ptr`/`id` still name the current
            // head block and slot. Strict provenance tools (Miri) may still
            // flag the recycled pointer; see the module docs.
            match self.head.ptr.compare_exchange_weak(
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
                        let next_head = with_head_flags(
                            next_block,
                            if next_has_next { HEAD_HAS_NEXT } else { 0 },
                        );
                        self.head.ptr.store(next_head, Ordering::Release);
                    }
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
        let id = if addr & SWITCH != 0 {
            0
        } else {
            addr & BLOCK_MASK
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

        let head = self.head.ptr.load(Ordering::Acquire);
        let tail = self.tail.ptr.load(Ordering::Acquire);
        assert_eq!(head, tail);

        let (block, _id) = unpack(head);
        let mut block = block;
        while !block.is_null() {
            let next = unsafe { (*block).next.load(Ordering::Acquire) };
            Self::free_block(block);
            block = next;
        }
    }
}
