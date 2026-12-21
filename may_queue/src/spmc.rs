use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::{Cell, UnsafeCell};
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

/// High bit of `Head::index` used while a consumer moves the head pointer to
/// the next block. It prevents other consumers from reserving slots until the
/// block pointer is updated.
///
/// The index itself is kept in `0..HEAD_SWITCH` and wraps to 0 via
/// `INDEX_MASK`. Since `BLOCK_SIZE` divides `HEAD_SWITCH`, the wrap lands on a
/// block boundary and reuses the same last-slot handoff. This gives ~2^63
/// pushes on 64-bit and ~2^31 on 32-bit before the numeric index repeats; a
/// thread stalled across a full cycle could still revisit a cached block
/// pointer, the same theoretical ABA window crossbeam accepts on its `usize`
/// fallback.
const HEAD_SWITCH: usize = 1 << (usize::BITS - 1);

/// Mask that keeps an index in `0..HEAD_SWITCH`.
const INDEX_MASK: usize = HEAD_SWITCH - 1;

/// Number of ring positions from `from` to `to`, wrapping at `HEAD_SWITCH`.
#[inline]
fn wrap_distance(from: usize, to: usize) -> usize {
    to.wrapping_sub(from) & INDEX_MASK
}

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
    fn copy_to_bulk(&self, start: usize, len: usize) -> SmallVec<[T; BLOCK_SIZE]> {
        let start = start & BLOCK_MASK;
        (start..start + len).map(|id| self.get(id)).collect()
    }
}

/// Consumer position. `index` is a ring counter in `0..HEAD_SWITCH` and is the
/// only field used in the reservation CAS, so pointer reuse cannot cause ABA
/// within a cycle. `block` is a hint pointing to the block containing `index`;
/// it is updated under `HEAD_SWITCH`.
#[derive(Debug)]
struct Head<T> {
    /// Global index of the next pop (top bit is `HEAD_SWITCH` while moving).
    index: AtomicUsize,
    /// Block containing the next pop index.
    block: AtomicPtr<BlockNode<T>>,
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
    pub fn new() -> Self {
        let init_block = BlockNode::<T>::new();
        Queue {
            head: Head {
                index: AtomicUsize::new(0),
                block: AtomicPtr::new(init_block),
            }
            .into(),
            tail: Tail {
                index: AtomicUsize::new(0),
                block: AtomicPtr::new(init_block),
            }
            .into(),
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
    /// Safe access is provided through [`Local::push_back`].
    pub unsafe fn push(&self, v: T) {
        // SAFETY: the caller guarantees there is no concurrent producer, and
        // all previous producer mutations happened-before this call.
        let push_index = unsafe { self.tail.index.unsync_load() };
        let block_ptr = unsafe { self.tail.block.unsync_load() };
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
    fn local_pop(&self) -> Option<T> {
        // local pop only runs on the producer thread, so the tail is not changed
        let tail_index = unsafe { self.tail.index.unsync_load() };
        self.pop_with_tail(Some(tail_index))
    }

    /// Shared implementation of `pop` and `local_pop`.
    ///
    /// `local_tail` is `Some(tail_index)` only for the single-producer local
    /// path, whose unsynchronized tail snapshot never changes. `None` is the
    /// concurrent path: the tail is loaded after the head and refreshed after
    /// contention or a block handoff.
    fn pop_with_tail(&self, local_tail: Option<usize>) -> Option<T> {
        let backoff = Backoff::new();
        let mut head_index = self.head.index.load(Ordering::Acquire);
        let mut tail_index = match local_tail {
            Some(tail_index) => tail_index,
            None => self.tail.index.load(Ordering::Acquire),
        };
        let reload_tail = local_tail.is_none();
        loop {
            if head_index & HEAD_SWITCH != 0 {
                backoff.snooze();
                head_index = self.head.index.load(Ordering::Acquire);
                if reload_tail {
                    tail_index = self.tail.index.load(Ordering::Acquire);
                }
                continue;
            }
            if head_index == tail_index {
                return None;
            }
            let block_ptr = self.head.block.load(Ordering::Acquire);
            let id = head_index & BLOCK_MASK;
            let new_index = (head_index + 1) & INDEX_MASK;
            let target = if id == BLOCK_MASK {
                new_index | HEAD_SWITCH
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
                        self.head.block.store(next, Ordering::Relaxed);
                        self.head.index.store(new_index, Ordering::Release);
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
                        tail_index = self.tail.index.load(Ordering::Acquire);
                    }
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
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        let backoff = Backoff::new();
        let mut head_index = self.head.index.load(Ordering::Acquire);
        let mut tail_index = self.tail.index.load(Ordering::Acquire);
        loop {
            if head_index & HEAD_SWITCH != 0 {
                backoff.snooze();
                head_index = self.head.index.load(Ordering::Acquire);
                tail_index = self.tail.index.load(Ordering::Acquire);
                continue;
            }
            if head_index == tail_index {
                return SmallVec::new();
            }

            let block_ptr = self.head.block.load(Ordering::Acquire);
            let start = head_index & BLOCK_MASK;
            let available = wrap_distance(head_index, tail_index);
            let len = std::cmp::min(available, BLOCK_SIZE - start);
            let end = (head_index + len) & INDEX_MASK;
            let crossing = end & BLOCK_MASK == 0;
            let target = if crossing { end | HEAD_SWITCH } else { end };
            match self.head.index.compare_exchange_weak(
                head_index,
                target,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let block = unsafe { &*block_ptr };
                    if crossing {
                        let next = block.next.load(Ordering::Acquire);
                        self.head.block.store(next, Ordering::Relaxed);
                        self.head.index.store(end, Ordering::Release);
                    }
                    let value = block.copy_to_bulk(head_index, len);
                    if block.mark_slots_read(len) {
                        let _unused_block = unsafe { Box::from_raw(block_ptr) };
                    }
                    return value;
                }
                Err(i) => {
                    head_index = i;
                    backoff.spin();
                    tail_index = self.tail.index.load(Ordering::Acquire);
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

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Queue::new()
    }
}

impl<T> Drop for Queue<T> {
    fn drop(&mut self) {
        // Drain one item at a time. bulk_pop() returns
        // SmallVec<[T; BLOCK_SIZE]>, which reserves BLOCK_SIZE payloads
        // INLINE on the dropping stack - for a large T that alone can
        // overflow a small coroutine stack. pop() moves one T at a time.
        while self.pop().is_some() {}
        let head_index = self.head.index.load(Ordering::Acquire) & INDEX_MASK;
        let tail_index = self.tail.index.load(Ordering::Acquire);
        assert_eq!(head_index, tail_index);

        let block = self.head.block.load(Ordering::Relaxed);
        let tail_block = self.tail.block.load(Ordering::Relaxed);
        assert_eq!(block, tail_block);
        let _unused_block = unsafe { Box::from_raw(block) };
    }
}

/// The producing half of a split [`Queue`]. It is `Send` for `T: Send`, but
/// not cloneable and not `Sync`: `push` takes `&self` and uses interior
/// mutability (like [`Cell`]), so it can be moved between threads but only
/// one thread at a time can push.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<may_queue::spmc::Sender<i32>>();
/// ```
pub struct Sender<T> {
    queue: Arc<Queue<T>>,
    // `Cell<()>` is `Send` but `!Sync`. `push` performs unsynchronized
    // producer-side access, so the handle must never be shared between threads.
    _not_sync: PhantomData<Cell<()>>,
}

/// The consuming half of a split [`Queue`]. It is cloneable and may be used
/// from many threads concurrently.
///
/// Unlike the single-consumer `spsc`/`mpsc` receivers, it has no `peek` /
/// `peek_with` methods: a shared head cannot be pinned safely without a
/// reservation protocol against other consumers.
pub struct Receiver<T> {
    queue: Arc<Queue<T>>,
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        Receiver {
            queue: self.queue.clone(),
        }
    }
}

// Matches `std::sync::mpsc`: `Debug` is unconditional and does not print the
// queue contents, so `T` does not need to be `Debug`.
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
    /// Push a value to the queue.
    pub fn push(&self, v: T) {
        // SAFETY: `Sender` is not cloneable and `!Sync`, so at most one thread
        // can call `push` at a time; `push` does not call user code, so calls
        // on a thread cannot overlap either.
        unsafe { self.queue.push(v) }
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
    pub fn pop(&self) -> Option<T> {
        self.queue.pop()
    }

    /// Pop all the currently available values, up to one block's worth.
    ///
    /// The returned `SmallVec` stores up to `BLOCK_SIZE` values inline, so
    /// calling this with a large `T` on a small stack can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack.
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        self.queue.bulk_pop()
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
    /// Split the queue into a single-producer [`Sender`] and a cloneable
    /// multi-consumer [`Receiver`].
    pub fn split(self) -> (Sender<T>, Receiver<T>) {
        let queue = Arc::new(self);
        (
            Sender {
                queue: queue.clone(),
                _not_sync: PhantomData,
            },
            Receiver { queue },
        )
    }
}

/// Create a new single-producer, multi-consumer channel.
pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
    Queue::new().split()
}

/// Create a new local run-queue
pub fn local<T: 'static>() -> (Steal<T>, Local<T>) {
    let inner = Arc::new(Queue::new());

    let local = Local(inner.clone(), PhantomData);

    let remote = Steal(inner);

    (remote, local)
}

/// Producer handle. May only be used from a single thread.
///
/// `push_back`/`pop` take `&self` and use interior mutability (like [`Cell`]),
/// so the handle is `!Sync` and cannot be shared between threads.
///
/// Dropping a `Local` does not drain the queue: entries that remain stay in
/// the shared queue and can still be stolen through [`Steal`], or are dropped
/// when the queue is dropped.
///
/// ```compile_fail,E0277
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<may_queue::spmc::Local<i32>>();
/// ```
pub struct Local<T: 'static>(Arc<Queue<T>>, PhantomData<Cell<()>>);

/// Consumer handle. May be used from many threads.
///
/// Like [`Receiver`], it has no peek methods because consumers share the head.
pub struct Steal<T: 'static>(Arc<Queue<T>>);

impl<T> fmt::Debug for Local<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Local {{ .. }}")
    }
}

impl<T> fmt::Debug for Steal<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Steal {{ .. }}")
    }
}

// Matching the split handles, `Debug` and unwind safety are unconditional; the
// `Cell<()>` marker on `Local` only keeps it `!Sync`.
impl<T> UnwindSafe for Local<T> {}
impl<T> RefUnwindSafe for Local<T> {}
impl<T> UnwindSafe for Steal<T> {}
impl<T> RefUnwindSafe for Steal<T> {}

impl<T> Local<T> {
    /// Returns true if there are any entries in the queue.
    ///
    /// Approximate under concurrency; see [`Queue::is_empty`].
    #[inline]
    pub fn has_tasks(&self) -> bool {
        !self.0.is_empty()
    }

    /// Pushes a task to the back of the local queue
    #[inline]
    pub fn push_back(&self, task: T) {
        // SAFETY: `Local` is the unique producer handle for the queue and is
        // `!Sync`, so at most one thread can call `push_back` at a time;
        // `push_back` does not call user code, so calls cannot overlap.
        unsafe { self.0.push(task) }
    }

    /// Pops a task from the local queue.
    #[inline]
    pub fn pop(&self) -> Option<T> {
        self.0.local_pop()
    }
}

impl<T> Steal<T> {
    /// Returns true if there are any entries in the queue.
    ///
    /// Approximate under concurrency; see [`Queue::is_empty`].
    #[inline]
    pub fn has_tasks(&self) -> bool {
        !self.0.is_empty()
    }

    /// Steals a batch of tasks from `self` and places all but one into `dst`.
    ///
    /// Steals up to one block's worth of the oldest tasks and returns the
    /// newest task within that stolen batch, or `None` if the queue is empty.
    /// The remaining tasks are pushed into `dst` in FIFO order.
    ///
    /// If `self` and `dst` refer to the same queue, this is a no-op returning
    /// `None`.
    ///
    /// Because the batch is held inline in a `SmallVec`, this can use
    /// `size_of::<T>() * BLOCK_SIZE` bytes of stack.
    #[inline]
    pub fn steal_into(&self, dst: &Local<T>) -> Option<T> {
        if Arc::ptr_eq(&self.0, &dst.0) {
            return None;
        }
        let mut v = self.0.bulk_pop();
        let ret = v.pop();
        for t in v {
            dst.push_back(t);
        }
        ret
    }
}

impl<T> Clone for Steal<T> {
    fn clone(&self) -> Steal<T> {
        Steal(self.0.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;
    use std::thread;

    #[test]
    fn queue_boundaries() {
        for total in [0usize, 1, 2, 31, 32, 33, 63, 64, 65, 100] {
            let q = Queue::new();
            for i in 0..total {
                // SAFETY: single-threaded test
                unsafe { q.push(i) };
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
    fn bulk_pop_boundaries() {
        let q = Queue::new();
        for i in 0..100 {
            // SAFETY: single-threaded test
            unsafe { q.push(i) };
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

    #[test]
    fn index_wrap() {
        let q = Queue::<usize>::new();
        let wrap_start = HEAD_SWITCH - BLOCK_SIZE;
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

    #[test]
    fn drop_all_values() {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let q = Queue::new();
        for _ in 0..100 {
            // SAFETY: single-threaded test
            unsafe { q.push(Counted(dropped.clone())) };
        }
        let batch = q.bulk_pop();
        assert_eq!(batch.len(), BLOCK_SIZE);
        drop(batch);
        assert_eq!(dropped.load(Ordering::Relaxed), BLOCK_SIZE);
        drop(q);
        assert_eq!(dropped.load(Ordering::Relaxed), 100);
    }

    #[test]
    fn split_traits() {
        fn is_send<S: Send>() {}
        fn is_sync<S: Sync>() {}
        fn is_clone<S: Clone>() {}
        fn is_debug<S: std::fmt::Debug>() {}
        fn is_unwind<S: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        is_send::<Sender<usize>>();
        is_clone::<Receiver<usize>>();
        is_send::<Receiver<usize>>();
        is_sync::<Receiver<usize>>();
        // `T: Send` is enough even when `T` is `!Sync`
        is_send::<Sender<std::cell::Cell<u8>>>();
        is_clone::<Receiver<std::cell::Cell<u8>>>();
        is_send::<Receiver<std::cell::Cell<u8>>>();
        is_sync::<Receiver<std::cell::Cell<u8>>>();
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
    fn local_traits() {
        fn is_send<S: Send>() {}
        fn is_sync<S: Sync>() {}
        fn is_clone<S: Clone>() {}
        fn is_debug<S: std::fmt::Debug>() {}
        fn is_unwind<S: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        is_send::<Local<usize>>();
        is_clone::<Steal<usize>>();
        is_send::<Steal<usize>>();
        is_sync::<Steal<usize>>();
        is_debug::<Local<*mut ()>>();
        is_debug::<Steal<*mut ()>>();
        is_unwind::<Local<*mut ()>>();
        is_unwind::<Steal<*mut ()>>();
        is_unwind::<Local<&'static mut ()>>();
        is_unwind::<Steal<&'static mut ()>>();

        let (steal, local) = local::<*mut ()>();
        assert_eq!(format!("{local:?}"), "Local { .. }");
        assert_eq!(format!("{steal:?}"), "Steal { .. }");
    }

    #[test]
    fn local_drop_keeps_queued_tasks() {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let (steal, local) = super::local::<Counted>();
        local.push_back(Counted(dropped.clone()));

        // Dropping a non-empty Local does not panic or pop an entry; the
        // queued task stays available to stealers.
        drop(local);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        assert!(steal.has_tasks());

        let (_other_steal, dst) = super::local::<Counted>();
        let stolen = steal.steal_into(&dst);
        assert!(stolen.is_some());
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        drop(stolen);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);

        // If no stealer takes the remaining entry, dropping the queue releases it.
        let (steal, local) = super::local::<Counted>();
        local.push_back(Counted(dropped.clone()));
        drop(local);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        drop(steal);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn queue_sanity() {
        let q = Queue::<usize>::new();
        assert!(q.is_empty());
        for i in 0..100 {
            // SAFETY: single-threaded test
            unsafe { q.push(i) };
        }
        assert_eq!(q.len(), 100);
        println!("{q:?}");

        for i in 0..100 {
            assert_eq!(q.pop(), Some(i));
        }
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn same_queue_steal_is_noop() {
        let (steal, local) = local();
        local.push_back(1);
        assert!(steal.steal_into(&local).is_none());
        assert_eq!(local.pop(), Some(1));
        assert!(local.pop().is_none());
        assert!(!steal.has_tasks());
    }

    #[test]
    fn steal_into_order() {
        let (steal, src) = local::<usize>();
        let (_dst_steal, dst) = local::<usize>();
        let total = BLOCK_SIZE * 2 + 5;
        for i in 0..total {
            src.push_back(i);
        }

        assert_eq!(steal.steal_into(&dst), Some(BLOCK_SIZE - 1));
        let mut stolen = Vec::new();
        while let Some(v) = dst.pop() {
            stolen.push(v);
        }
        assert_eq!(stolen, (0..BLOCK_SIZE - 1).collect::<Vec<_>>());

        let mut remaining = Vec::new();
        while let Some(v) = src.pop() {
            remaining.push(v);
        }
        assert_eq!(remaining, (BLOCK_SIZE..total).collect::<Vec<_>>());
        assert!(!steal.has_tasks());
    }

    #[test]
    fn split_bulk_pop() {
        let (tx, rx) = channel::<usize>();
        for i in 0..100 {
            tx.push(i);
        }
        let mut got = Vec::new();
        loop {
            let v = rx.bulk_pop();
            if v.is_empty() {
                break;
            }
            assert!(v.len() <= BLOCK_SIZE);
            got.extend(v);
        }
        assert_eq!(got, (0..100).collect::<Vec<_>>());
        assert!(rx.is_empty());
        assert_eq!(rx.len(), 0);
    }

    #[test]
    fn split_multi_consumer() {
        let (tx, rx) = channel::<usize>();
        let total = if cfg!(miri) { 200 } else { 10_000 };
        for i in 0..total {
            tx.push(i);
        }

        let mut handles = Vec::new();
        for _ in 0..4 {
            let rx = rx.clone();
            handles.push(thread::spawn(move || {
                let mut sum = 0usize;
                while let Some(v) = rx.pop() {
                    sum += v;
                }
                sum
            }));
        }

        let mut sum = 0usize;
        for h in handles {
            sum += h.join().unwrap();
        }
        assert_eq!(sum, (0..total).sum::<usize>());
        assert!(rx.is_empty());
    }

    #[test]
    fn local_and_steal_stress() {
        let (steal, owner) = super::local::<usize>();
        let total = if cfg!(miri) { 500 } else { 50_000 };
        let done = Arc::new(AtomicBool::new(false));
        let collected = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();

        for _ in 0..4 {
            let stealer = steal.clone();
            let done = done.clone();
            let collected = collected.clone();
            handles.push(thread::spawn(move || {
                let (_unused, dst) = super::local::<usize>();
                let mut values = Vec::new();
                loop {
                    if let Some(v) = stealer.steal_into(&dst) {
                        values.push(v);
                    }
                    while let Some(v) = dst.pop() {
                        values.push(v);
                    }
                    if done.load(Ordering::Acquire) && !stealer.has_tasks() {
                        break;
                    }
                    thread::yield_now();
                }
                collected.lock().unwrap().extend(values);
            }));
        }

        let mut values = Vec::new();
        for i in 0..total {
            owner.push_back(i);
            if i % 7 == 0 {
                if let Some(v) = owner.pop() {
                    values.push(v);
                }
            }
        }
        while let Some(v) = owner.pop() {
            values.push(v);
        }
        done.store(true, Ordering::Release);

        for h in handles {
            h.join().unwrap();
        }
        values.extend(collected.lock().unwrap().iter().copied());
        values.sort_unstable();
        assert_eq!(values, (0..total).collect::<Vec<_>>());
        assert!(!steal.has_tasks());
    }
}

#[cfg(all(nightly, test))]
mod test {
    extern crate test;
    use self::test::Bencher;
    use super::*;

    use std::sync::atomic::AtomicU64;
    use std::thread;

    use crate::test_queue::ScBlockPop;

    impl<T> ScBlockPop<T> for super::Queue<T> {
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

    #[bench]
    fn single_thread_test(b: &mut Bencher) {
        let q = Queue::new();
        let mut i = 0;
        b.iter(|| {
            // SAFETY: single-threaded benchmark
            unsafe { q.push(i) };
            assert_eq!(q.pop(), Some(i));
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
                    // SAFETY: this is the only producer of the queue
                    unsafe { _q.push(i) };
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
    fn multi_1p2c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            for i in 0..total_work {
                // SAFETY: single producer before the consumers start
                unsafe { q.push(i) };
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
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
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
    fn bulk_1p2c_test(b: &mut Bencher) {
        b.iter(|| {
            let q = Arc::new(Queue::new());
            let total_work: usize = if cfg!(miri) { 200 } else { 1_000_000 };
            // create worker threads that generate mono increasing index
            // in other thread the value should be still 100
            for i in 0..total_work {
                // SAFETY: single producer before the consumers start
                unsafe { q.push(i) };
            }

            let total = Arc::new(AtomicUsize::new(0));

            thread::scope(|s| {
                let threads = 20;
                for _ in 0..threads {
                    let q = q.clone();
                    let total = total.clone();
                    s.spawn(move || {
                        while !q.is_empty() {
                            let v = q.bulk_pop();
                            if !v.is_empty() {
                                total.fetch_add(v.len(), Ordering::AcqRel);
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
