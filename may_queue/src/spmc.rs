use crossbeam_epoch::{self as epoch, Shared};
use crossbeam_utils::{Backoff, CachePadded};
use smallvec::SmallVec;

use crate::atomic::{AtomicPtr, AtomicUsize};

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

// size for block_node
pub const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;
// block mask
pub const BLOCK_MASK: usize = BLOCK_SIZE - 1;
// block shift
pub const BLOCK_SHIFT: usize = 5;

/// A slot in a block.
struct Slot<T> {
    /// The value.
    value: UnsafeCell<MaybeUninit<T>>,
}

/// a block node contains a bunch of items stored in a array
/// this could make the malloc/free not that frequent, also
/// the array could speed up list operations
///
/// The alignment must be at least `BLOCK_SIZE` because `BlockPtr` packs the
/// slot index into the low `BLOCK_SHIFT` bits of the block pointer. The
/// compile-time assertions below enforce this relation.
#[repr(align(32))]
struct BlockNode<T> {
    data: [Slot<T>; BLOCK_SIZE],
    used: AtomicUsize,
    next: AtomicPtr<BlockNode<T>>,
    start: AtomicUsize, // start index of the block
}

const _: () = assert!(
    std::mem::align_of::<BlockNode<()>>() >= BLOCK_SIZE,
    "BlockNode alignment must cover the packed block index bits"
);
const _: () = assert!(
    usize::BITS >= 64,
    "spmc head packing uses bit 63 as the block-crossing lock"
);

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
            ptr::addr_of_mut!((*ptr).start).write(AtomicUsize::new(index));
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
    fn copy_to_bulk(&self, start: usize, end: usize) -> SmallVec<[T; BLOCK_SIZE]> {
        let len = end - start;
        let start = start & BLOCK_MASK;
        (start..start + len).map(|id| self.get(id)).collect()
    }
}

/// A packed position in the queue: block pointer plus slot index.
///
/// The block pointer is guaranteed to be aligned to `BLOCK_SIZE`, so the low
/// `BLOCK_SHIFT` bits are free to store the index within the block. Bit 63 is
/// reserved as a lock bit in `head`, which assumes 64-bit user-space pointers
/// with bit 63 clear.
#[derive(Debug)]
struct BlockPtr<T>(AtomicPtr<BlockNode<T>>);

impl<T> BlockPtr<T> {
    #[inline]
    fn new(block: *mut BlockNode<T>) -> Self {
        BlockPtr(AtomicPtr::new(block))
    }

    #[inline]
    fn unpack(ptr: *mut BlockNode<T>) -> (*mut BlockNode<T>, usize) {
        let index = ptr.addr() & BLOCK_MASK;
        (ptr.map_addr(|a| a & !BLOCK_MASK), index)
    }

    #[inline]
    fn pack(ptr: *const BlockNode<T>, index: usize) -> *mut BlockNode<T> {
        debug_assert!(index <= BLOCK_MASK);
        ptr.cast_mut().map_addr(|a| a | index)
    }
}

/// spmc unbounded queue
#[derive(Debug)]
pub struct Queue<T> {
    // ----------------------------------------
    // use for pop
    head: CachePadded<BlockPtr<T>>,

    // -----------------------------------------
    // use for push
    tail: CachePadded<BlockPtr<T>>,

    /// Indicates that dropping a `Queue<T>` may drop values of type `T`.
    _marker: PhantomData<T>,
}

unsafe impl<T: Send> Send for Queue<T> {}
unsafe impl<T: Send> Sync for Queue<T> {}

impl<T> Queue<T> {
    /// create an spmc queue
    pub fn new() -> Self {
        let init_block = BlockNode::<T>::new(0);
        Queue {
            head: BlockPtr::new(init_block).into(),
            tail: BlockPtr::new(init_block).into(),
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
        let tail = unsafe { self.tail.0.unsync_load() };
        let (block_ptr, id) = BlockPtr::unpack(tail);
        let block = unsafe { &*block_ptr };
        // store the data
        block.set(id, v);

        let new_tail = if id == BLOCK_MASK {
            // alloc new block node if the tail is full
            let new_index = block.start.load(Ordering::Relaxed) + BLOCK_SIZE;
            let new_block = BlockNode::new(new_index);
            // publish the next block before the tail moves into it
            block.next.store(new_block, Ordering::Release);
            BlockPtr::pack(new_block, 0)
        } else {
            BlockPtr::pack(block_ptr, id + 1)
        };

        // commit the push, this also publishes the stored value
        self.tail.0.store(new_tail, Ordering::Release);
    }

    /// pop from the queue, if it's empty return None
    pub fn pop(&self) -> Option<T> {
        // keep blocks reachable from our snapshot alive until we are done
        let guard = epoch::pin();
        let backoff = Backoff::new();
        let mut head = self.head.0.load(Ordering::Acquire);
        let mut tail = self.tail.0.load(Ordering::Acquire);

        loop {
            head = head.map_addr(|a| a & !(1 << 63));
            let (block, id) = BlockPtr::unpack(head);
            let (tail_block, tail_id) = BlockPtr::unpack(tail);
            if std::ptr::eq(block, tail_block) && id >= tail_id {
                return None;
            }

            let new_head = if id != BLOCK_MASK {
                BlockPtr::pack(block, id + 1)
            } else {
                head.map_addr(|a| a | (1 << 63))
            };

            // commit the pop
            match self.head.0.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // the block may be stale before the CAS, only deref it after success
                    let block_ptr = block;
                    let block = unsafe { &*block_ptr };
                    if id == BLOCK_MASK {
                        // the tail is in a later block, so this block is full
                        // and its next block has already been published
                        let next = block.next.load(Ordering::Acquire);
                        self.head.0.store(next, Ordering::Release);
                    }
                    // get the data
                    let v = block.get(id);

                    if block.mark_slots_read(1) {
                        // SAFETY: all slots are read; other threads that may
                        // still hold a snapshot pointer to this block are
                        // pinned, so defer the free until they unpin
                        unsafe {
                            guard.defer_destroy(Shared::from(block_ptr as *const _));
                        }
                    }
                    return Some(v);
                }
                Err(i) => {
                    head = i;
                    backoff.spin();
                    tail = self.tail.0.load(Ordering::Acquire);
                }
            }
        }
    }

    /// pop from the queue, if it's empty return None
    fn local_pop(&self) -> Option<T> {
        // keep blocks reachable from our snapshot alive until we are done
        let guard = epoch::pin();
        let backoff = Backoff::new();
        let mut head = self.head.0.load(Ordering::Acquire);
        // local pop only runs on the producer thread, so the tail is not changed
        let tail = unsafe { self.tail.0.unsync_load() };
        let (tail_block, tail_id) = BlockPtr::unpack(tail);

        loop {
            head = head.map_addr(|a| a & !(1 << 63));
            let (block, id) = BlockPtr::unpack(head);
            if std::ptr::eq(block, tail_block) && id >= tail_id {
                return None;
            }

            let new_head = if id != BLOCK_MASK {
                BlockPtr::pack(block, id + 1)
            } else {
                head.map_addr(|a| a | (1 << 63))
            };

            // commit the pop
            match self.head.0.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // the block may be stale before the CAS, only deref it after success
                    let block_ptr = block;
                    let block = unsafe { &*block_ptr };
                    if id == BLOCK_MASK {
                        // the tail is in a later block, so this block is full
                        // and its next block has already been published
                        let next = block.next.load(Ordering::Acquire);
                        self.head.0.store(next, Ordering::Release);
                    }

                    // get the data
                    let v = block.get(id);

                    if block.mark_slots_read(1) {
                        // SAFETY: all slots are read; other threads that may
                        // still hold a snapshot pointer to this block are
                        // pinned, so defer the free until they unpin
                        unsafe {
                            guard.defer_destroy(Shared::from(block_ptr as *const _));
                        }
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
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        // keep blocks reachable from our snapshot alive until we are done
        let guard = epoch::pin();
        let backoff = Backoff::new();
        let mut head = self.head.0.load(Ordering::Acquire);
        let mut tail = self.tail.0.load(Ordering::Acquire);

        loop {
            head = head.map_addr(|a| a & !(1 << 63));
            let (block, id) = BlockPtr::unpack(head);
            let (tail_block, tail_id) = BlockPtr::unpack(tail);
            let same_block = std::ptr::eq(block, tail_block);
            if same_block && id >= tail_id {
                return SmallVec::new();
            }

            let (new_head, end_id) = if same_block {
                (BlockPtr::pack(block, tail_id), tail_id)
            } else {
                (head.map_addr(|a| a | (1 << 63)), BLOCK_SIZE)
            };

            // only pop within a block
            match self.head.0.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // the block may be stale before the CAS, only deref it after success
                    let block_ptr = block;
                    let block = unsafe { &*block_ptr };
                    let block_start = block.start.load(Ordering::Relaxed);
                    let pop_index = block_start + id;
                    let len = end_id - id;

                    if !same_block {
                        // the tail is in a later block, so this block is full
                        // and its next block has already been published
                        let next = block.next.load(Ordering::Acquire);
                        self.head.0.store(next, Ordering::Release);
                    }

                    // get the data
                    let value = block.copy_to_bulk(pop_index, pop_index + len);

                    if block.mark_slots_read(len) {
                        // SAFETY: all slots are read; other threads that may
                        // still hold a snapshot pointer to this block are
                        // pinned, so defer the free until they unpin
                        unsafe {
                            guard.defer_destroy(Shared::from(block_ptr as *const _));
                        }
                    }
                    return value;
                }
                Err(i) => {
                    head = i;
                    backoff.spin();
                    tail = self.tail.0.load(Ordering::Acquire);
                }
            }
        }
    }

    /// Get an approximate number of elements in the queue.
    ///
    /// The head and tail snapshots are not taken atomically, so under
    /// concurrent access the returned value may overestimate the length
    /// (e.g. include elements popped between the two loads), but it never
    /// underflows. Both snapshot blocks are kept alive by a pinned epoch
    /// guard while their start indices are read.
    pub fn len(&self) -> usize {
        // keep both snapshot blocks alive until both are dereferenced
        let _guard = epoch::pin();
        let head = self.head.0.load(Ordering::Acquire);
        let head = head.map_addr(|a| a & !(1 << 63));
        let (block, id) = BlockPtr::unpack(head);
        let block = unsafe { &*block };
        let block_start = block.start.load(Ordering::Relaxed);
        let pop_index = block_start + id;

        let tail = self.tail.0.load(Ordering::Acquire);
        let (tail_block, tail_id) = BlockPtr::unpack(tail);
        let tail_block = unsafe { &*tail_block };
        let push_index = tail_block.start.load(Ordering::Relaxed) + tail_id;
        push_index.saturating_sub(pop_index)
    }

    /// if the queue is empty
    pub fn is_empty(&self) -> bool {
        let head = self.head.0.load(Ordering::Acquire);
        let head = head.map_addr(|a| a & !(1 << 63));
        let (block, id) = BlockPtr::unpack(head);

        let tail = self.tail.0.load(Ordering::Acquire);
        let (tail_block, tail_id) = BlockPtr::unpack(tail);

        std::ptr::eq(block, tail_block) && id >= tail_id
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
        let head = self.head.0.load(Ordering::Acquire);
        let (block, _id) = BlockPtr::unpack(head);
        let tail = self.tail.0.load(Ordering::Acquire);
        let (tail_block, _id) = BlockPtr::unpack(tail);
        assert_eq!(block, tail_block);

        let _unused_block = unsafe { Box::from_raw(block) };
    }
}

/// Create a new local run-queue
pub fn local<T: 'static>() -> (Steal<T>, Local<T>) {
    let inner = Arc::new(Queue::new());

    let local = Local(inner.clone());

    let remote = Steal(inner);

    (remote, local)
}

/// Producer handle. May only be used from a single thread.
pub struct Local<T: 'static>(Arc<Queue<T>>);

/// Consumer handle. May be used from many threads.
pub struct Steal<T: 'static>(Arc<Queue<T>>);

impl<T> Local<T> {
    /// Returns true if the queue has entries that can be stolen.
    #[inline]
    pub fn is_stealable(&self) -> bool {
        !self.0.is_empty()
    }

    /// Returns false if there are any entries in the queue
    ///
    /// Separate to is_stealable so that refactors of is_stealable to "protect"
    /// some tasks from stealing won't affect this
    #[inline]
    pub fn has_tasks(&self) -> bool {
        !self.0.is_empty()
    }

    /// Pushes a task to the back of the local queue
    #[inline]
    pub fn push_back(&mut self, task: T) {
        // SAFETY: `Local` is the unique producer handle for the queue and
        // `&mut self` guarantees no concurrent call can be in progress.
        unsafe { self.0.push(task) }
    }

    /// Pops a task from the local queue.
    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        self.0.local_pop()
    }
}

impl<T> Steal<T> {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Steals a batch of tasks from `self` and places all but one into `dst`.
    ///
    /// Returns the last task of the stolen batch (the most recently pushed
    /// one), or `None` if the queue is empty. The remaining tasks are pushed
    /// into `dst` in FIFO order.
    #[inline]
    pub fn steal_into(&self, dst: &mut Local<T>) -> Option<T> {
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

impl<T> Drop for Local<T> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(self.pop().is_none(), "queue not empty");
        }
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
    fn local_and_steal_stress() {
        let (steal, mut owner) = super::local::<usize>();
        let total = 50_000usize;
        let done = Arc::new(AtomicBool::new(false));
        let collected = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();

        for _ in 0..4 {
            let stealer = steal.clone();
            let done = done.clone();
            let collected = collected.clone();
            handles.push(thread::spawn(move || {
                let (_unused, mut dst) = super::local::<usize>();
                let mut values = Vec::new();
                loop {
                    if let Some(v) = stealer.steal_into(&mut dst) {
                        values.push(v);
                    }
                    while let Some(v) = dst.pop() {
                        values.push(v);
                    }
                    if done.load(Ordering::Acquire) && stealer.is_empty() {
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
        assert!(steal.is_empty());
    }
}

#[cfg(all(nightly, test))]
mod test {
    extern crate test;
    use self::test::Bencher;
    use super::*;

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
        let (steal, mut local) = crate::spmc::local();
        local.push_back(1);
        assert!(steal.steal_into(&mut local).is_none());
        assert_eq!(local.pop(), Some(1));
        assert!(local.pop().is_none());
        assert!(steal.is_empty());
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

            let sum = AtomicUsize::new(0);
            let threads = 20;
            thread::scope(|s| {
                (0..threads).for_each(|_| {
                    s.spawn(|| {
                        let mut total = 0;
                        for _i in 0..total_work / threads {
                            total += q.block_pop();
                        }
                        sum.fetch_add(total, Ordering::Relaxed);
                    });
                });
            });
            assert!(q.is_empty());
            assert_eq!(sum.load(Ordering::Relaxed), (0..total_work).sum());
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

            let sum = AtomicUsize::new(0);
            let threads = 20;
            thread::scope(|s| {
                (0..threads).for_each(|_| {
                    s.spawn(|| {
                        let mut total = 0;
                        for _i in 0..total_work / threads {
                            total += q.block_pop();
                        }
                        sum.fetch_add(total, Ordering::Relaxed);
                    });
                });
            });
            assert!(q.is_empty());
            assert_eq!(sum.load(Ordering::Relaxed), (0..total_work).sum());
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
