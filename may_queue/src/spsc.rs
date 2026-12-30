use crossbeam_utils::CachePadded;
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::Cell;
use std::cell::UnsafeCell;
use std::cmp;
use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Number of slots in each block.
pub const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;
/// Mask for the slot offset within a block.
pub const BLOCK_MASK: usize = BLOCK_SIZE - 1;
/// Log2 of [`BLOCK_SIZE`].
pub const BLOCK_SHIFT: usize = 5;

/// Number of `spin_loop` iterations `pop`/`bulk_pop` wait for the head block's
/// published count to cover the head slot before consulting the producer-hot
/// tail index.
const READY_SPINS: usize = 4;

/// A slot in a block.
struct Slot<T> {
    /// The value.
    value: UnsafeCell<MaybeUninit<T>>,
}

/// a block node contains a bunch of items stored in a array
/// this could make the malloc/free not that frequent, also
/// the array could speed up list operations
struct BlockNode<T> {
    data: [Slot<T>; BLOCK_SIZE],
    /// Number of slots published in this block (`0..=BLOCK_SIZE`), used by
    /// consumers to avoid reading the producer-hot tail index.
    published: AtomicUsize,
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
    fn set(&self, index: usize, v: T) {
        unsafe {
            let data = self.data.get_unchecked(index & BLOCK_MASK);
            data.value.get().write(MaybeUninit::new(v));
        }
    }

    /// Number of slots already published in this block.
    #[inline]
    fn published(&self) -> usize {
        self.published.load(Ordering::Acquire)
    }

    /// Publish slot `index` in this block.
    #[inline]
    fn mark_published(&self, index: usize) {
        debug_assert!(index < BLOCK_SIZE);
        self.published.store(index + 1, Ordering::Release);
    }

    /// Clear the published count before a reused block is linked again.
    #[inline]
    fn clear_published(&self) {
        self.published.store(0, Ordering::Relaxed);
    }

    /// peek the indexed value
    /// not safe if pop out a value when hold the data ref
    #[inline]
    unsafe fn peek(&self, index: usize) -> &T {
        let data = self.data.get_unchecked(index & BLOCK_MASK);
        (*data.value.get()).assume_init_ref()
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

    #[inline]
    fn copy_to_bulk(&self, start: usize, len: usize) -> SmallVec<T, BLOCK_SIZE> {
        let start = start & BLOCK_MASK;
        (start..start + len).map(|id| self.get(id)).collect()
    }
}

/// Return the end index and length of the next bulk within one block.
///
/// Indices are wrapped, so `end` may be numerically smaller than `start`
/// after the queue index wraps around.
#[inline]
fn bulk_range(start: usize, end: usize) -> (usize, usize) {
    let len = end.wrapping_sub(start);
    let block_remaining = BLOCK_SIZE - (start & BLOCK_MASK);
    let len = cmp::min(len, block_remaining);
    (start.wrapping_add(len), len)
}

/// A position in a queue.
#[derive(Debug)]
struct Position<T> {
    /// The index in the queue.
    index: AtomicUsize,

    /// The block in the linked list.
    block: AtomicPtr<BlockNode<T>>,

    /// Adaptive small-batch `bulk_pop` delay hint (consumer head only): `0`
    /// when idle, `> 0` while reusing a recent observation of a concurrently
    /// advancing producer.
    delay: AtomicUsize,
}

impl<T> Position<T> {
    const fn new(block: *mut BlockNode<T>) -> Self {
        Position {
            index: AtomicUsize::new(0),
            block: AtomicPtr::new(block),
            delay: AtomicUsize::new(0),
        }
    }
}

/// spsc unbounded queue
///
/// `Queue` is `Send` but not `Sync`: it can be moved to another thread, but
/// must not be shared between threads while it is in use. Use [`Queue::split`]
/// to obtain a [`Sender`]/[`Receiver`] pair for cross-thread use.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<may_queue::spsc::Queue<i32>>();
/// ```
#[derive(Debug)]
pub struct Queue<T> {
    // -----------------------------------------
    // use for push
    tail: CachePadded<Position<T>>,

    // ----------------------------------------
    // use for pop
    // padded so consumer head updates do not share a cache line with the
    // producer-only inner_cache fields below
    head: CachePadded<Position<T>>,

    // only used to track node, updated by producer
    #[cfg(feature = "inner_cache")]
    first: AtomicPtr<BlockNode<T>>,
    // node between first and head, update by producer
    #[cfg(feature = "inner_cache")]
    last_head: AtomicPtr<BlockNode<T>>,

    /// Indicates that dropping a `Queue<T>` may drop values of type `T`.
    _marker: PhantomData<T>,

    // `Cell<()>` is `Send` but `!Sync`. The producer and consumer sides use
    // unsynchronized loads/stores, so a `Queue` must never be shared.
    _not_sync: PhantomData<Cell<()>>,
}

// The atomic fields contain `UnsafeCell`; `T` is never exposed via `&self`.
impl<T> RefUnwindSafe for Queue<T> {}

impl<T> Queue<T> {
    /// create a spsc queue
    pub const fn new() -> Self {
        Queue {
            head: CachePadded::new(Position::new(ptr::null_mut())),
            tail: CachePadded::new(Position::new(ptr::null_mut())),
            #[cfg(feature = "inner_cache")]
            first: AtomicPtr::new(ptr::null_mut()),
            #[cfg(feature = "inner_cache")]
            last_head: AtomicPtr::new(ptr::null_mut()),

            _marker: PhantomData,
            _not_sync: PhantomData,
        }
    }

    #[inline]
    #[cfg(feature = "inner_cache")]
    fn alloc_node(&self) -> *mut BlockNode<T> {
        let first = unsafe { self.first.unsync_load() };
        let mut last_head = unsafe { self.last_head.unsync_load() };
        if !ptr::eq(first, last_head) {
            let next = unsafe { (*first).next.unsync_load() };
            self.first.store(next, Ordering::Relaxed);
            unsafe { (*first).clear_published() };
            return first;
        }

        // the consumer updates the head concurrently, and has finished reading the blocks before it
        last_head = self.head.block.load(Ordering::Acquire);
        self.last_head.store(last_head, Ordering::Relaxed);

        if !ptr::eq(first, last_head) {
            let next = unsafe { (*first).next.unsync_load() };
            self.first.store(next, Ordering::Relaxed);
            unsafe { (*first).clear_published() };
            first
        } else {
            BlockNode::new()
        }
    }

    /// push a value to the queue
    pub fn push(&self, v: T) {
        let mut tail_ptr = unsafe { self.tail.block.unsync_load() };
        if tail_ptr.is_null() {
            std::hint::cold_path();
            tail_ptr = BlockNode::new();
            self.head.block.store(tail_ptr, Ordering::Release);
            self.tail.block.store(tail_ptr, Ordering::Relaxed);
            #[cfg(feature = "inner_cache")]
            {
                self.first.store(tail_ptr, Ordering::Relaxed);
                self.last_head.store(tail_ptr, Ordering::Relaxed);
            }
        }
        let tail = unsafe { &*tail_ptr };
        let push_index = unsafe { self.tail.index.unsync_load() };
        // store the data
        tail.set(push_index, v);

        // alloc new block node if the tail is full
        let new_index = push_index.wrapping_add(1);
        if new_index & BLOCK_MASK == 0 {
            #[cfg(not(feature = "inner_cache"))]
            let new_tail = BlockNode::new();
            #[cfg(feature = "inner_cache")]
            let new_tail = self.alloc_node();
            tail.next.store(new_tail, Ordering::Relaxed);
            self.tail.block.store(new_tail, Ordering::Relaxed);
        }

        // commit the push, this also publishes the stored value
        self.tail.index.store(new_index, Ordering::Release);
        // publish the slot availability after the tail index so the consumer
        // never advances past the committed tail position
        tail.mark_published(push_index & BLOCK_MASK);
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
        let index = unsafe { self.head.index.unsync_load() };
        let push_index = self.tail.index.load(Ordering::Acquire);
        if index == push_index {
            return None;
        }

        let head = unsafe { &*self.head.block.load(Ordering::Acquire) };
        Some(unsafe { head.peek(index) })
    }

    /// Commit a popped range and advance/free the head block at a boundary.
    #[inline]
    fn commit_head(&self, new_index: usize, head_ptr: *mut BlockNode<T>) {
        if new_index & BLOCK_MASK == 0 {
            let head = unsafe { &*head_ptr };
            let new_head = head.next.load(Ordering::Relaxed);
            // assert!(!new_head.is_null());
            #[cfg(not(feature = "inner_cache"))]
            let _unused_head = unsafe { Box::from_raw(head_ptr) };
            self.head.block.store(new_head, Ordering::Release);
        }

        // commit the pop
        self.head.index.store(new_index, Ordering::Relaxed);
    }

    /// pop from the queue, if it's empty return None
    pub fn pop(&self) -> Option<T> {
        let index = unsafe { self.head.index.unsync_load() };
        let head_ptr = self.head.block.load(Ordering::Acquire);
        if !head_ptr.is_null() {
            let head = unsafe { &*head_ptr };
            let id = index & BLOCK_MASK;
            if head.published() > id {
                let v = head.get(id);
                self.commit_head(index.wrapping_add(1), head_ptr);
                return Some(v);
            }
            // Spin briefly on the slot before reading the producer-hot tail
            // index so a just-published slot resolves without a cross-core
            // tail cache-line transfer.
            for _ in 0..READY_SPINS {
                std::hint::spin_loop();
                if head.published() > id {
                    let v = head.get(id);
                    self.commit_head(index.wrapping_add(1), head_ptr);
                    return Some(v);
                }
            }
        }

        let push_index = self.tail.index.load(Ordering::Acquire);
        if index == push_index {
            return None;
        }

        let head_ptr = if head_ptr.is_null() {
            self.head.block.load(Ordering::Acquire)
        } else {
            head_ptr
        };
        let head = unsafe { &*head_ptr };
        // get the data
        let v = head.get(index & BLOCK_MASK);
        self.commit_head(index.wrapping_add(1), head_ptr);
        Some(v)
    }

    /// Get the size of the queue.
    ///
    /// The result is approximate when the producer and consumer run
    /// concurrently: the head and tail indices are loaded separately.
    #[inline]
    pub fn len(&self) -> usize {
        let pop_index = self.head.index.load(Ordering::Relaxed);
        let push_index = self.tail.index.load(Ordering::Acquire);
        push_index.wrapping_sub(pop_index)
    }

    /// Check if the queue is empty.
    ///
    /// The result is approximate when the producer and consumer run
    /// concurrently.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pop all the currently available values, up to one block's worth.
    ///
    /// The returned `SmallVec` stores up to `BLOCK_SIZE` values inline, so
    /// calling this with a large `T` on a small stack can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack. Use [`Self::pop`] one
    /// item at a time when stack space is tight.
    #[inline]
    pub fn bulk_pop(&self) -> SmallVec<T, BLOCK_SIZE> {
        let index = unsafe { self.head.index.unsync_load() };
        let head_ptr = self.head.block.load(Ordering::Acquire);
        if !head_ptr.is_null() {
            let head = unsafe { &*head_ptr };
            let id = index & BLOCK_MASK;
            let published = head.published();
            if published > id {
                return self.pop_bulk_head(index, head_ptr, published - id);
            }
            for _ in 0..READY_SPINS {
                std::hint::spin_loop();
                let published = head.published();
                if published > id {
                    return self.pop_bulk_head(index, head_ptr, published - id);
                }
            }
        }

        let push_index = self.tail.index.load(Ordering::Acquire);
        if index == push_index {
            return SmallVec::new();
        }

        let head_ptr = if head_ptr.is_null() {
            self.head.block.load(Ordering::Acquire)
        } else {
            head_ptr
        };
        let head = unsafe { &*head_ptr };
        // only pop within a block
        let (new_index, len) = bulk_range(index, push_index);
        crate::delay_small_bulk_batch(len, BLOCK_SIZE, &self.head.delay, || {
            self.tail.index.load(Ordering::Relaxed) != push_index
        });
        let value = head.copy_to_bulk(index, len);
        self.commit_head(new_index, head_ptr);
        value
    }

    #[inline]
    fn pop_bulk_head(
        &self,
        index: usize,
        head_ptr: *mut BlockNode<T>,
        len: usize,
    ) -> SmallVec<T, BLOCK_SIZE> {
        let head = unsafe { &*head_ptr };
        crate::delay_small_bulk_batch(len, BLOCK_SIZE, &self.head.delay, || {
            head.published() > (index & BLOCK_MASK) + len
        });
        let value = head.copy_to_bulk(index, len);
        self.commit_head(index.wrapping_add(len), head_ptr);
        value
    }
}

/// The producer half of a split [`Queue`]. It is `Send` but not `Sync`.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<may_queue::spsc::Sender<i32>>();
/// ```
pub struct Sender<T> {
    queue: Arc<Queue<T>>,
    _not_sync: PhantomData<Cell<()>>,
}

/// The consumer half of a split [`Queue`]. It is `Send` but not `Sync`.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<may_queue::spsc::Receiver<i32>>();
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

// SAFETY: `Sender` is `!Sync` and not cloneable; `push` takes `&self` but uses
// interior mutability, so at most one thread can produce at a time. `T: Send`
// allows pushed values to cross threads.
unsafe impl<T: Send> Send for Sender<T> {}
// SAFETY: `Receiver` is `!Sync` and not cloneable; `pop`/`bulk_pop` take
// `&self` but use interior mutability, and peeking prevents concurrent
// mutation (`peek` requires `&mut self`, `peek_with` sets the peeking flag),
// so at most one thread can consume at a time.
unsafe impl<T: Send> Send for Receiver<T> {}

// Matches `std::sync::mpsc`: `Debug` does not require `T: Debug`.
impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sender {{ .. }}")
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Receiver {{ .. }}")
    }
}

// Both halves only hold a shared reference to the queue; values are moved in
// and out, so they are unwind-safe regardless of `T`.
impl<T> UnwindSafe for Sender<T> {}
impl<T> RefUnwindSafe for Sender<T> {}
impl<T> UnwindSafe for Receiver<T> {}
impl<T> RefUnwindSafe for Receiver<T> {}

impl<T> Sender<T> {
    /// push a value to the queue
    pub fn push(&self, v: T) {
        self.queue.push(v)
    }

    /// the number of elements in the queue
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// check if the queue is empty
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

impl<T> Receiver<T> {
    /// Peek at the head value without popping it.
    ///
    /// The returned reference borrows `self` mutably, so `pop`/`bulk_pop`
    /// cannot run while it is alive. The producer may continue pushing to the
    /// tail.
    ///
    /// ```compile_fail
    /// use may_queue::spsc::channel;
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
        // is alive. The producer only writes tail slots and cannot reclaim the
        // head block while the head index is unchanged.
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
        // writes tail slots and cannot reclaim the head block while the head
        // index is unchanged.
        unsafe { self.queue.peek().map(f) }
    }

    /// pop a value from the queue
    ///
    /// Panics if called while a [`Self::peek_with`] closure is running.
    pub fn pop(&self) -> Option<T> {
        assert!(
            !self.peeking.get(),
            "pop cannot run while peek_with is active"
        );
        self.queue.pop()
    }

    /// Pop all the currently available values, up to one block's worth.
    ///
    /// Like [`Queue::bulk_pop`], up to `BLOCK_SIZE` values are returned inline
    /// in the `SmallVec`, which can use a large amount of stack for a large
    /// `T`.
    ///
    /// Panics if called while a [`Self::peek_with`] closure is running.
    pub fn bulk_pop(&self) -> SmallVec<T, BLOCK_SIZE> {
        assert!(
            !self.peeking.get(),
            "bulk_pop cannot run while peek_with is active"
        );
        self.queue.bulk_pop()
    }

    /// the number of elements in the queue
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// check if the queue is empty
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

impl<T> Queue<T> {
    /// split the queue into a `Sender`/`Receiver` pair, each can be sent to
    /// another thread but can't be shared between threads
    pub fn split(self) -> (Sender<T>, Receiver<T>) {
        let queue = Arc::new(self);
        (
            Sender {
                queue: queue.clone(),
                _not_sync: PhantomData,
            },
            Receiver {
                queue,
                peeking: Cell::new(false),
            },
        )
    }
}

/// create a new spsc channel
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
        // SmallVec<T, BLOCK_SIZE>, which reserves BLOCK_SIZE payloads
        // INLINE on the dropping stack - for a large T that alone can
        // overflow a small coroutine stack. pop() moves one T at a time.
        while self.pop().is_some() {}
        let head = self.head.block.load(Ordering::Relaxed);
        let tail = self.tail.block.load(Ordering::Relaxed);
        assert_eq!(head, tail);
        if head.is_null() {
            return;
        }

        #[cfg(feature = "inner_cache")]
        let mut first = self.first.load(Ordering::Relaxed);
        #[cfg(feature = "inner_cache")]
        while !std::ptr::eq(first, tail) {
            let next = unsafe { &*first }.next.load(Ordering::Relaxed);
            let _ = unsafe { Box::from_raw(first) };
            first = next;
        }

        let _unused_block = unsafe { Box::from_raw(head) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Create a queue whose head and tail are positioned at the last block
    /// boundary before `usize::MAX`, so a few pushes cross the wrap point.
    fn queue_at_wrap() -> Queue<usize> {
        let q = Queue::new();
        let start = usize::MAX - (BLOCK_SIZE - 1);
        assert_eq!(start & BLOCK_MASK, 0);
        assert_eq!(start.wrapping_add(BLOCK_SIZE), 0);
        q.head.index.store(start, Ordering::Relaxed);
        q.tail.index.store(start, Ordering::Relaxed);
        let block = q.head.block.load(Ordering::Relaxed);
        q.tail.block.store(block, Ordering::Relaxed);
        q
    }

    #[test]
    fn split_send_not_sync() {
        fn is_send<S: Send>() {}
        is_send::<Sender<usize>>();
        is_send::<Receiver<usize>>();
        // `T: Send` is enough even when `T` is `!Sync`
        is_send::<Sender<std::cell::Cell<u8>>>();
        is_send::<Receiver<std::cell::Cell<u8>>>();
        let (tx, rx) = Queue::new().split();
        let h = std::thread::spawn(move || {
            for i in 0..1000usize {
                tx.push(i);
            }
        });
        let mut n = 0;
        while n < 1000 {
            if let Some(v) = rx.pop() {
                assert_eq!(v, n);
                n += 1;
            }
        }
        h.join().unwrap();
    }

    #[test]
    fn split_handle_traits() {
        fn is_debug<S: std::fmt::Debug>() {}
        fn is_unwind<S: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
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
    fn receiver_peek() {
        let (tx, mut rx) = Queue::new().split();
        assert_eq!(rx.peek(), None);
        tx.push(7);
        assert_eq!(rx.peek(), Some(&7));
        assert_eq!(rx.peek(), Some(&7));
        assert_eq!(rx.pop(), Some(7));
        assert_eq!(rx.peek(), None);
    }

    #[test]
    fn receiver_peek_with() {
        let (tx, rx) = channel::<usize>();
        assert_eq!(rx.peek_with(|v| *v), None);
        tx.push(7);
        assert_eq!(rx.peek_with(|v| *v), Some(7));
        assert_eq!(rx.peek_with(|v| *v), Some(7));
        assert_eq!(rx.pop(), Some(7));
        assert!(rx.peek_with(|_| ()).is_none());

        // Reentrant pop and closure panics panic/clean up without wedging the
        // receiver.
        tx.push(8);
        let reentrant =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rx.peek_with(|_| rx.pop())));
        assert!(reentrant.is_err());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rx.peek_with(|_| -> () { panic!("boom") })
        }));
        assert!(panicked.is_err());
        assert_eq!(rx.pop(), Some(8));
    }

    #[test]
    fn queue_peek() {
        let q = Queue::<usize>::new();
        // SAFETY: single consumer on this thread
        assert_eq!(unsafe { q.peek() }, None);
        q.push(1);
        // SAFETY: single consumer, no pop while the reference is held
        assert_eq!(unsafe { q.peek() }, Some(&1));
        assert_eq!(q.pop(), Some(1));
        // SAFETY: single consumer on this thread
        assert_eq!(unsafe { q.peek() }, None);
    }

    #[test]
    fn queue_sanity() {
        let q = Queue::<usize>::new();
        assert_eq!(q.len(), 0);
        for i in 0..100 {
            q.push(i);
        }
        assert_eq!(q.len(), 100);
        println!("{q:?}");

        for i in 0..100 {
            assert_eq!(q.pop(), Some(i));
        }
        assert_eq!(q.pop(), None);
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn bulk_pop_test() {
        let q = Queue::<usize>::new();
        let total_size = BLOCK_SIZE + 17;
        for i in 0..total_size {
            q.push(i);
        }
        let vec = q.bulk_pop();
        assert_eq!(vec.len(), BLOCK_SIZE);
        assert_eq!(q.len(), total_size - BLOCK_SIZE);
        let v = q.bulk_pop();
        assert_eq!(v[0], BLOCK_SIZE);
        assert_eq!(v.len(), 17);
        assert_eq!(q.len(), 0);
        println!("{q:?}");

        for (i, item) in vec.iter().enumerate() {
            assert_eq!(*item, i);
        }
    }

    #[test]
    fn index_wrap_bulk_pop() {
        let q = queue_at_wrap();
        let total = BLOCK_SIZE + 3;
        for i in 0..total {
            q.push(i);
        }
        assert_eq!(q.len(), total);

        let vec = q.bulk_pop();
        assert_eq!(vec.len(), BLOCK_SIZE);
        for (i, item) in vec.iter().enumerate() {
            assert_eq!(*item, i);
        }

        let v = q.bulk_pop();
        assert_eq!(
            v.iter().copied().collect::<Vec<_>>(),
            vec![BLOCK_SIZE, BLOCK_SIZE + 1, BLOCK_SIZE + 2]
        );
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn index_wrap_pop() {
        let q = queue_at_wrap();
        let total = BLOCK_SIZE + 3;
        for i in 0..total {
            q.push(i);
        }
        for i in 0..total {
            assert_eq!(q.pop(), Some(i));
        }
        assert_eq!(q.pop(), None);
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn drop_all_values() {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let total = BLOCK_SIZE * 3 + 5;
        let q = Queue::new();
        for _ in 0..total {
            q.push(Counted(dropped.clone()));
        }
        // Pop across a block boundary before dropping so the drop walk has to
        // handle both consumed and unconsumed blocks.
        for _ in 0..(BLOCK_SIZE + 3) {
            assert!(q.pop().is_some());
        }
        drop(q);
        assert_eq!(dropped.load(Ordering::Relaxed), total);
    }
}

#[cfg(all(nightly, test))]
mod bench {
    extern crate test;
    use self::test::Bencher;

    use super::*;
    use std::thread;

    #[bench]
    fn bulk_pop_1p1c_bench(b: &mut Bencher) {
        b.iter(|| {
            let (tx, rx) = Queue::new().split();
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            thread::spawn(move || {
                for i in 0..total_work {
                    tx.push(i);
                }
            });

            let mut size = 0;
            while size < total_work {
                let v = rx.bulk_pop();
                for (start, i) in v.iter().enumerate() {
                    assert_eq!(*i, start + size);
                }
                size += v.len();
            }
        });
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
    fn multi_1p1c_test(b: &mut Bencher) {
        b.iter(|| {
            let (tx, rx) = Queue::new().split();
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            thread::spawn(move || {
                for i in 0..total_work {
                    tx.push(i);
                }
            });

            let backoff = crossbeam_utils::Backoff::new();
            for i in 0..total_work {
                let v = loop {
                    match rx.pop() {
                        Some(v) => {
                            backoff.reset();
                            break v;
                        }
                        None => backoff.snooze(),
                    }
                };
                assert_eq!(i, v);
            }
        });
    }
}
