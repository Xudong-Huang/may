use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::{Cell, UnsafeCell};
use std::cmp;
use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Number of slots in each block.
pub const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;
/// Mask for the slot offset within a block.
pub const BLOCK_MASK: usize = BLOCK_SIZE - 1;
/// Log2 of [`BLOCK_SIZE`].
pub const BLOCK_SHIFT: usize = 6;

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
    fn new_box() -> *mut BlockNode<T> {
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
        while data.ready.load(Ordering::Acquire) == 0 {
            std::hint::spin_loop();
        }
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
    block: AtomicPtr<BlockNode<T>>,
}

impl<T> Head<T> {
    fn new(block: *mut BlockNode<T>) -> Self {
        Head {
            index: AtomicUsize::new(0),
            block: AtomicPtr::new(block),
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

/// mpsc unbounded queue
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
    pub fn new() -> Self {
        let init_block = BlockNode::new_box();
        let next_block = BlockNode::new_box();
        unsafe { &*init_block }
            .next
            .store(next_block, Ordering::Relaxed);
        Queue {
            head: Head::new(init_block),
            tail: Tail {
                index: AtomicUsize::new(0).into(),
                block: AtomicPtr::new(init_block).into(),
            },
            _marker: PhantomData,
        }
    }

    /// Install the block after `next_block` if it is not there yet.
    fn ensure_next_next(next_block: *mut BlockNode<T>) {
        let next = unsafe { &*next_block };
        if next.next.load(Ordering::Acquire).is_null() {
            let new_block = BlockNode::new_box();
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
            if tail_index & TAIL_SWITCH != 0 {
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
                    backoff.spin();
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
        let head_ptr = unsafe { self.head.block.unsync_load() };
        let head = unsafe { &*head_ptr };
        let pop_index = unsafe { self.head.index.unsync_load() };
        let id = pop_index & BLOCK_MASK;

        // get the data
        let data = match head.try_get(id) {
            Some(v) => v,
            None => {
                if pop_index == self.push_index() {
                    return None;
                } else {
                    head.get(id)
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
    unsafe fn fast_bulk_pop(
        &self,
        index: usize,
        head_ptr: *mut BlockNode<T>,
    ) -> SmallVec<[T; BLOCK_SIZE]> {
        let head = unsafe { &*head_ptr };
        // only pop within a block
        let start = index & BLOCK_MASK;
        let len = BLOCK_SIZE - start;

        let mut value = SmallVec::new();
        for i in start..start + len {
            match head.try_get(i) {
                Some(v) => value.push(v),
                None => break,
            }
        }

        if value.is_empty() {
            return value;
        }

        let new_index = (index + value.len()) & INDEX_MASK;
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
    /// # Safety
    ///
    /// Only one thread may consume items from the queue at a time (this
    /// includes `pop` and `bulk_pop`). The head position is updated with
    /// unsynchronized loads and stores.
    pub unsafe fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        let pop_index = unsafe { self.head.index.unsync_load() };
        let head_ptr = unsafe { self.head.block.unsync_load() };
        let v = unsafe { self.fast_bulk_pop(pop_index, head_ptr) };
        if !v.is_empty() {
            return v;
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
        let head = unsafe { &*head_ptr };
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
        let push_index = self.push_index();
        if pop_index == push_index {
            return None;
        }

        let head = unsafe { &*self.head.block.unsync_load() };
        Some(unsafe { head.peek(pop_index & BLOCK_MASK) })
    }
}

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

        // Same checks while the indices wrap at TAIL_SWITCH.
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

#[cfg(all(nightly, test))]
mod test {
    extern crate test;
    use self::test::Bencher;
    use super::*;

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
    fn multi_2p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            let mut total = 0;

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
                        total += q.block_pop();
                    }
                });
            });
            assert!(q.is_empty());
            assert_eq!(total, (0..total_work).sum::<usize>());
        });
    }

    #[bench]
    fn multi_crossbeam_2p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(crossbeam_queue::SegQueue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            let mut total = 0;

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
                        total += q.block_pop();
                    }
                });
            });
            assert!(q.is_empty());
            assert_eq!(total, (0..total_work).sum::<usize>());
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
    fn bulk_2p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            let mut total = 0;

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
                            total += data;
                        }
                    }
                });
            });
            assert!(q.is_empty());
            assert_eq!(total, (0..total_work).sum::<usize>());
        });
    }
}
