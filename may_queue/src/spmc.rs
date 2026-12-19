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

// number of block pointers per block table chunk; kept small under miri so
// the tests exercise chunk allocation and reclamation
#[cfg(not(miri))]
const CHUNK_SHIFT: usize = 8;
#[cfg(miri)]
const CHUNK_SHIFT: usize = 3;
const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
const CHUNK_MASK: usize = CHUNK_SIZE - 1;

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
    fn copy_to_bulk(&self, start: usize, end: usize) -> SmallVec<[T; BLOCK_SIZE]> {
        let len = end - start;
        let start = start & BLOCK_MASK;
        (start..start + len).map(|id| self.get(id)).collect()
    }
}

/// A chunk in the block pointer table. Chunks are allocated by the producer
/// and freed by the consumer that releases the last live block in the chunk.
struct Chunk<T> {
    entries: [AtomicPtr<BlockNode<T>>; CHUNK_SIZE],
    live: AtomicUsize,
}

impl<T> Chunk<T> {
    /// Allocate the chunk directly on the heap without touching the stack.
    fn new() -> *mut Chunk<T> {
        unsafe {
            let layout = std::alloc::Layout::new::<Chunk<T>>();
            let ptr = std::alloc::alloc_zeroed(layout).cast::<Chunk<T>>();
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            ptr::addr_of_mut!((*ptr).live).write(AtomicUsize::new(0));
            ptr
        }
    }
}

/// Root of the block pointer table. It grows by doubling and keeps older
/// roots alive in a chain until the queue is dropped, because readers may
/// still be indexing a previous root.
struct Root<T> {
    older: *mut Root<T>,
    chunks: Vec<AtomicPtr<Chunk<T>>>,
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
    // next pop index
    head: CachePadded<AtomicUsize>,

    // -----------------------------------------
    // use for push
    tail: CachePadded<Tail<T>>,

    // block pointer table indexed by block number
    blocks: CachePadded<AtomicPtr<Root<T>>>,

    /// Indicates that dropping a `Queue<T>` may drop values of type `T`.
    _marker: PhantomData<T>,
}

unsafe impl<T: Send> Send for Queue<T> {}
unsafe impl<T: Send> Sync for Queue<T> {}

impl<T> Queue<T> {
    /// create an spmc queue
    pub fn new() -> Self {
        let init_block = BlockNode::<T>::new();
        let chunk = Chunk::<T>::new();
        unsafe {
            (*chunk).entries[0].store(init_block, Ordering::Relaxed);
            (*chunk).live.store(1, Ordering::Relaxed);
        }
        let root = Box::into_raw(Box::new(Root {
            older: ptr::null_mut(),
            chunks: vec![AtomicPtr::new(chunk)],
        }));
        Queue {
            head: AtomicUsize::new(0).into(),
            tail: Tail {
                index: AtomicUsize::new(0),
                block: AtomicPtr::new(init_block),
            }
            .into(),
            blocks: AtomicPtr::new(root).into(),
            _marker: PhantomData,
        }
    }

    /// Publish a newly allocated block at `block_num`.
    ///
    /// Only the producer calls this, and it must do so before the tail index
    /// is advanced past the block's first slot.
    fn publish_block(&self, block_num: usize, block: *mut BlockNode<T>) {
        let chunk_idx = block_num >> CHUNK_SHIFT;
        let offset = block_num & CHUNK_MASK;
        let mut root_ptr = self.blocks.load(Ordering::Relaxed);
        let mut root = unsafe { &*root_ptr };
        if chunk_idx >= root.chunks.len() {
            let mut new_len = root.chunks.len().max(1);
            while chunk_idx >= new_len {
                new_len *= 2;
            }
            let mut chunks = Vec::with_capacity(new_len);
            for i in 0..new_len {
                let ptr = if i < root.chunks.len() {
                    root.chunks[i].load(Ordering::Relaxed)
                } else {
                    ptr::null_mut()
                };
                chunks.push(AtomicPtr::new(ptr));
            }
            let new_root = Box::into_raw(Box::new(Root {
                older: root_ptr,
                chunks,
            }));
            self.blocks.store(new_root, Ordering::Release);
            root_ptr = new_root;
            root = unsafe { &*root_ptr };
        }

        let mut chunk_ptr = root.chunks[chunk_idx].load(Ordering::Relaxed);
        if chunk_ptr.is_null() {
            chunk_ptr = Chunk::<T>::new();
            root.chunks[chunk_idx].store(chunk_ptr, Ordering::Release);
        }
        let chunk = unsafe { &*chunk_ptr };
        chunk.entries[offset].store(block, Ordering::Release);
        chunk.live.fetch_add(1, Ordering::Release);
    }

    /// Look up the block and chunk containing slot `index`.
    ///
    /// Only valid after `index` has been reserved by advancing the head index,
    /// which keeps the block (and therefore its chunk) alive.
    #[inline]
    fn lookup_block(&self, index: usize) -> (*mut BlockNode<T>, *mut Chunk<T>) {
        let block_num = index >> BLOCK_SHIFT;
        let chunk_idx = block_num >> CHUNK_SHIFT;
        let offset = block_num & CHUNK_MASK;
        let root = self.blocks.load(Ordering::Acquire);
        let root = unsafe { &*root };
        let chunk_ptr = root.chunks[chunk_idx].load(Ordering::Acquire);
        let chunk = unsafe { &*chunk_ptr };
        let block = chunk.entries[offset].load(Ordering::Acquire);
        (block, chunk_ptr)
    }

    /// Release a fully read block and its chunk if this was the last live block.
    #[inline]
    fn release_block(block: *mut BlockNode<T>, chunk: *mut Chunk<T>) {
        unsafe {
            let _unused_block = Box::from_raw(block);
            if (*chunk).live.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _unused_chunk = Box::from_raw(chunk);
            }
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

        let new_index = push_index.wrapping_add(1);
        if new_index & BLOCK_MASK == 0 {
            // alloc new block node if the tail is full
            let new_block = BlockNode::new();
            // publish the new block in the table before the tail index moves
            // into it
            self.publish_block(new_index >> BLOCK_SHIFT, new_block);
            self.tail.block.store(new_block, Ordering::Relaxed);
        }

        // commit the push, this also publishes the stored value
        self.tail.index.store(new_index, Ordering::Release);
    }

    /// pop from the queue, if it's empty return None
    pub fn pop(&self) -> Option<T> {
        let backoff = Backoff::new();
        let mut head_index = self.head.load(Ordering::Acquire);
        let mut tail_index = self.tail.index.load(Ordering::Acquire);
        loop {
            if head_index >= tail_index {
                return None;
            }
            match self.head.compare_exchange_weak(
                head_index,
                head_index + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let (block_ptr, chunk_ptr) = self.lookup_block(head_index);
                    let block = unsafe { &*block_ptr };
                    let v = block.get(head_index & BLOCK_MASK);
                    if block.mark_slots_read(1) {
                        Self::release_block(block_ptr, chunk_ptr);
                    }
                    return Some(v);
                }
                Err(i) => {
                    head_index = i;
                    backoff.spin();
                    tail_index = self.tail.index.load(Ordering::Acquire);
                }
            }
        }
    }

    /// pop from the queue, if it's empty return None
    fn local_pop(&self) -> Option<T> {
        // local pop only runs on the producer thread, so the tail is not changed
        let tail_index = unsafe { self.tail.index.unsync_load() };
        let backoff = Backoff::new();
        let mut head_index = self.head.load(Ordering::Acquire);
        loop {
            if head_index >= tail_index {
                return None;
            }
            match self.head.compare_exchange_weak(
                head_index,
                head_index + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let (block_ptr, chunk_ptr) = self.lookup_block(head_index);
                    let block = unsafe { &*block_ptr };
                    let v = block.get(head_index & BLOCK_MASK);
                    if block.mark_slots_read(1) {
                        Self::release_block(block_ptr, chunk_ptr);
                    }
                    return Some(v);
                }
                Err(i) => {
                    head_index = i;
                    backoff.spin();
                }
            }
        }
    }

    /// Pop a batch of elements from the queue, or return an empty vec if the
    /// queue is empty. The batch never crosses a block boundary.
    pub fn bulk_pop(&self) -> SmallVec<[T; BLOCK_SIZE]> {
        let backoff = Backoff::new();
        let mut head_index = self.head.load(Ordering::Acquire);
        let mut tail_index = self.tail.index.load(Ordering::Acquire);
        loop {
            if head_index >= tail_index {
                return SmallVec::new();
            }

            let block_start = head_index & !BLOCK_MASK;
            let end = std::cmp::min(block_start + BLOCK_SIZE, tail_index);
            let len = end - head_index;
            match self.head.compare_exchange_weak(
                head_index,
                end,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let (block_ptr, chunk_ptr) = self.lookup_block(head_index);
                    let block = unsafe { &*block_ptr };
                    let value = block.copy_to_bulk(head_index, end);
                    if block.mark_slots_read(len) {
                        Self::release_block(block_ptr, chunk_ptr);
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
        let head_index = self.head.load(Ordering::Acquire);
        let tail_index = self.tail.index.load(Ordering::Acquire);
        tail_index.saturating_sub(head_index)
    }

    /// if the queue is empty
    pub fn is_empty(&self) -> bool {
        let head_index = self.head.load(Ordering::Acquire);
        let tail_index = self.tail.index.load(Ordering::Acquire);
        head_index >= tail_index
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
        let head_index = self.head.load(Ordering::Acquire);
        let tail_index = self.tail.index.load(Ordering::Acquire);
        assert_eq!(head_index, tail_index);

        // The last block may still have unpushed slots, so pop never released
        // it. Free it and its chunk here, then release the root chain.
        let block = self.tail.block.load(Ordering::Relaxed);
        let (table_block, chunk) = self.lookup_block(tail_index);
        assert_eq!(block, table_block);
        unsafe {
            let _unused_block = Box::from_raw(block);
            if (*chunk).live.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _unused_chunk = Box::from_raw(chunk);
            }
        }
        let mut root = self.blocks.load(Ordering::Relaxed);
        while !root.is_null() {
            let root_box = unsafe { Box::from_raw(root) };
            let older = root_box.older;
            drop(root_box);
            root = older;
        }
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
        let total = if cfg!(miri) { 500 } else { 50_000 };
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
