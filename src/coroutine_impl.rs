use std::fmt;
use std::io;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use crate::cancel::Cancel;
use crate::config::config;
use crate::join::{Join, JoinHandle};
use crate::likely::unlikely;
use crate::local::get_co_local_data;
use crate::local::CoroutineLocal;
use crate::park::Park;
use crate::scheduler::get_scheduler;
use crate::sync::AtomicOption;
use generator::{Gn, StaticGenerator};

////////////////////////////////////////////////////////////////////////////////
// Coroutine framework types
////////////////////////////////////////////////////////////////////////////////

pub type EventResult = io::Error;

pub struct EventSubscriber {
    resource: *mut (),
    subscribe: unsafe fn(*mut (), CoroutineImpl),
}

// the EventSource is usually a heap obj that resides within the
// generator, it should be safe to send between threads.
unsafe impl Send for EventSubscriber {}

impl EventSubscriber {
    /// Erase the lifetime of a borrowed `EventSource` so the subscriber can
    /// be sent to another thread while the coroutine is suspended.
    ///
    /// # Safety
    ///
    /// The returned subscriber must be consumed exactly once, before
    /// `resource` is dropped or accessed again. The caller is normally a
    /// coroutine that suspends immediately after creating the subscriber, so
    /// `resource` (often a stack local) stays untouched until `subscribe`
    /// runs.
    #[inline]
    pub unsafe fn new<T: EventSource>(resource: &T) -> Self {
        unsafe fn subscribe<T: EventSource>(resource: *mut (), co: CoroutineImpl) {
            // SAFETY: `EventSubscriber::new` guarantees the pointer is valid
            // and exclusively available until the subscriber is consumed.
            unsafe { (&mut *(resource as *mut T)).subscribe(co) };
        }
        EventSubscriber {
            resource: resource as *const T as *mut (),
            subscribe: subscribe::<T>,
        }
    }

    #[inline]
    pub fn subscribe(self, c: CoroutineImpl) {
        // SAFETY: `self.resource` is valid for this call; see
        // `EventSubscriber::new`.
        unsafe { (self.subscribe)(self.resource, c) };
    }
}

pub trait EventSource {
    /// kernel handler of the event
    fn subscribe(&mut self, _c: CoroutineImpl);
    /// after yield back process
    fn yield_back(&self, cancel: &'static Cancel) {
        // after return back we should re-check the panic and clear it
        cancel.check_cancel();
    }
}

////////////////////////////////////////////////////////////////////////////////
// Coroutine destruction
////////////////////////////////////////////////////////////////////////////////

pub struct Done;

impl Done {
    /// `overflowed` is set when the coroutine overflowed its stack, i.e. it
    /// ran into its stack guard page.
    fn drop_coroutine(co: CoroutineImpl, overflowed: bool) {
        // assert!(co.is_done(), "unfinished coroutine detected");
        // just consume the coroutine
        // destroy the local storage
        let local = unsafe { Box::from_raw(get_co_local(&co)) };
        let stack_size = local.get_co().stack_size();
        if unlikely(overflowed) {
            eprintln!("stack overflow detected, size={stack_size}");
            ::std::process::exit(1);
        }
        // show the actual used stack size in debug log
        if stack_size & 1 == 1 {
            let name = local.get_co().name();
            let (size, used) = co.stack_usage();
            println!("coroutine name = {name:?}, stack size = {size},  used size = {used}");
        }

        // recycle the coroutine
        if stack_size == config().get_stack_size() {
            get_scheduler().pool.put(co);
        }
    }
}

impl EventSource for Done {
    fn subscribe(&mut self, co: CoroutineImpl) {
        Self::drop_coroutine(co, false);
    }
}

/// Coroutines are `StaticGenerator`s: the para type is EventResult and the
/// result type is EventSubscriber.
///
/// This is a wrapper rather than a plain alias so that dropping a suspended
/// coroutine can mark the generator's forced unwind as a cancel window; see
/// the `Drop` impl. It must stay a single pointer-sized field: the scheduler
/// and the sync primitives store it in `AtomicOption` and rely on that slot
/// taking the lock-free inline path.
pub struct CoroutineImpl(ManuallyDrop<StaticGenerator<EventResult, EventSubscriber>>);

// The generator is a single pointer, and the wrapper must not add a field:
// `AtomicOption<CoroutineImpl>` must keep its lock-free inline path.
const _: () = assert!(std::mem::size_of::<CoroutineImpl>() == std::mem::size_of::<usize>());

impl CoroutineImpl {
    #[inline]
    pub(crate) fn new(gen: StaticGenerator<EventResult, EventSubscriber>) -> Self {
        CoroutineImpl(ManuallyDrop::new(gen))
    }
}

impl Deref for CoroutineImpl {
    type Target = StaticGenerator<EventResult, EventSubscriber>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for CoroutineImpl {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl fmt::Debug for CoroutineImpl {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl Drop for CoroutineImpl {
    fn drop(&mut self) {
        // A generator that is not done is force-unwound when dropped: it
        // re-raises `generator::Error::Cancel` at the yield point and unwinds
        // the coroutine's stack, also while the dropping thread is already
        // unwinding another panic. That panic bypasses may's
        // `trigger_cancel_panic`, so without this window the guards dropped
        // by the body would poison their sync primitives, unlike a normal
        // may cancellation. Done generators (including pooled ones) skip it.
        let _cancel_window = if self.0.is_done() {
            None
        } else {
            Some(crate::cancel::CancelUnwindGuard::new())
        };
        // SAFETY: the inner generator is dropped exactly once, here. The
        // wrapper never hands ownership out: `Deref` only exposes references,
        // so the by-value `StaticGenerator::into_raw` cannot be reached
        // through it.
        unsafe { ManuallyDrop::drop(&mut self.0) };
    }
}

#[inline]
fn get_co_local(co: &CoroutineImpl) -> *mut CoroutineLocal {
    co.get_local_data().cast()
}

////////////////////////////////////////////////////////////////////////////////
// Coroutine
////////////////////////////////////////////////////////////////////////////////

/// The internal representation of a `Coroutine` handle
struct Inner {
    name: Option<String>,
    stack_size: usize,
    park: Park,
    cancel: Cancel,
}

#[derive(Clone)]
/// A handle to a coroutine.
pub struct Coroutine {
    inner: Arc<Inner>,
}

impl Coroutine {
    // Used only internally to construct a coroutine object without spawning
    fn new(name: Option<String>, stack_size: usize) -> Coroutine {
        Coroutine {
            inner: Arc::new(Inner {
                name,
                stack_size,
                park: Park::new(),
                cancel: Cancel::new(),
            }),
        }
    }

    /// Gets the coroutine stack size.
    pub fn stack_size(&self) -> usize {
        self.inner.stack_size
    }

    /// Atomically makes the handle's token available if it is not already.
    pub fn unpark(&self) {
        self.inner.park.unpark();
    }

    /// Cancels the coroutine.
    ///
    /// This forces the coroutine to unwind when it is next scheduled, dropping
    /// all the resources it currently holds. As with a panic, this may have
    /// unexpected side effects if the coroutine is not cancellation-safe.
    ///
    /// # Safety
    ///
    /// Calling this function can cause the coroutine to unwind at any point.
    /// It has the same safety concerns as calling `panic!` inside a coroutine.
    /// Just be careful when calling this function, and you are fully aware of
    /// the potential side effects.
    pub unsafe fn cancel(&self) {
        self.inner.cancel.cancel();
    }

    /// Gets the coroutine name.
    pub fn name(&self) -> Option<&str> {
        self.inner.name.as_deref()
    }
}

impl fmt::Debug for Coroutine {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(&self.name(), f)
    }
}

////////////////////////////////////////////////////////////////////////////////
// Builder
////////////////////////////////////////////////////////////////////////////////

/// Coroutine factory, which can be used in order to configure the properties of
/// a new coroutine.
///
/// Methods can be chained on it in order to configure it.
///
/// The configurations available are:
///
/// - [`name`]: specifies an [associated name for the coroutine][naming-coroutines]
/// - [`stack_size`]: specifies the [desired stack size for the coroutine][stack-size]
/// - [`id`]: selects the worker that first runs the coroutine
///
/// The [`spawn`] method will take ownership of the builder and create an
/// `io::Result` to the coroutine handle with the given configuration.
///
/// The [`coroutine::spawn`] free function uses a `Builder` with default
/// configuration and `unwrap`s its return value.
///
/// You may want to use [`spawn`] instead of [`coroutine::spawn`], when you want
/// to recover from a failure to launch a coroutine, indeed the free function will
/// panics where the `Builder` method will return a `io::Result`.
///
/// # Examples
///
/// ```
/// use may::coroutine;
///
/// let builder = coroutine::Builder::new();
/// let code = || {
///     // coroutine code
/// };
///
/// let handler = unsafe { builder.spawn(code).unwrap() };
///
/// handler.join().unwrap();
/// ```
///
/// [`coroutine::spawn`]: ./fn.spawn.html
/// [`stack_size`]: ./struct.Builder.html#method.stack_size
/// [`name`]: ./struct.Builder.html#method.name
/// [`id`]: ./struct.Builder.html#method.id
/// [`spawn`]: ./struct.Builder.html#method.spawn
/// [naming-coroutines]: ./index.html#naming-coroutine
/// [stack-size]: ./index.html#stack-siz
#[derive(Default)]
pub struct Builder {
    // A name for the coroutine-to-be, for identification in panic messages
    name: Option<String>,
    // The size of the stack for the spawned coroutine
    stack_size: Option<usize>,
    // The worker this coroutine is initially placed on; not a pin
    id: Option<usize>,
}

impl Builder {
    /// Generates the base configuration for spawning a coroutine, from which
    /// configuration methods can be chained.
    pub fn new() -> Builder {
        Builder {
            name: None,
            stack_size: None,
            id: None,
        }
    }

    /// Names the thread-to-be. Currently the name is used for identification
    /// only in panic messages.
    pub fn name(mut self, name: String) -> Builder {
        self.name = Some(name);
        self
    }

    /// Sets the size of the stack for the new coroutine.
    pub fn stack_size(mut self, size: usize) -> Builder {
        self.stack_size = Some(size);
        self
    }

    /// Selects the worker that should first run the coroutine.
    ///
    /// The coroutine is initially queued for worker `id`, which normally runs
    /// it first. This is a placement hint, not a pin: work stealing can pick
    /// it up before that, and once it yields or blocks the normal scheduling
    /// rules apply. A wakeup delivered on another worker or an io completion
    /// on the selector that owns the file descriptor can also resume it on a
    /// different worker.
    ///
    /// `id` must be less than the configured worker count; [`spawn`] returns
    /// an [`InvalidInput`] error otherwise. [`spawn_local`] ignores this
    /// setting because the coroutine first runs on the calling thread.
    ///
    /// [`spawn`]: ./struct.Builder.html#method.spawn
    /// [`spawn_local`]: ./struct.Builder.html#method.spawn_local
    /// [`InvalidInput`]: https://doc.rust-lang.org/std/io/enum.ErrorKind.html#variant.InvalidInput
    pub fn id(mut self, id: usize) -> Builder {
        self.id = Some(id);
        self
    }

    /// Spawns a new coroutine, and returns a join handle for it.
    /// The join handle can be used to block on
    /// termination of the child coroutine, including recovering its panics.
    fn spawn_impl<F, T>(self, f: F) -> io::Result<(CoroutineImpl, JoinHandle<T>)>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        static DONE: Done = Done {};

        let sched = get_scheduler();
        let name = self.name;
        let stack_size = self.stack_size.unwrap_or_else(|| config().get_stack_size());

        // create a join resource, shared by waited coroutine and *this* coroutine
        let join = Arc::new(Join::new());
        let packet = Arc::new(AtomicOption::none());
        let their_join = join.clone();
        let their_packet = packet.clone();

        // SAFETY: `DONE` has static lifetime and outlives every subscriber.
        let subscriber = unsafe { EventSubscriber::new(&DONE) };

        let closure = move || {
            // trigger the JoinHandler
            // we must declare the variable before calling f so that stack is prepared
            // to unwind these local data. for the panic err we would set it in the
            // coroutine local data so that can return from the packet variable

            let result = f();

            // if the coroutine was canceled but the cancel panic never fired
            // (the cancel was delivered while another unwind was suspended on
            // this thread, or landed just before completion), report the
            // cancellation from `join` instead of silently returning `Ok`
            if crate::coroutine_impl::is_coroutine()
                && crate::coroutine_impl::current_cancel_data().is_canceled()
            {
                their_join.trigger();
                return subscriber;
            }

            // set the return packet
            their_packet.store(result);

            their_join.trigger();
            subscriber
        };

        let mut co = if stack_size == config().get_stack_size() {
            let mut co = sched.pool.get();
            co.init_code(closure);
            co
        } else {
            CoroutineImpl::new(Gn::new_coroutine(stack_size, closure))
        };

        let handle = Coroutine::new(name, stack_size);
        // create the local storage
        let local = CoroutineLocal::new(handle.clone(), join.clone());
        // attache the local storage to the coroutine
        // SAFETY: the pointer comes from `Box::into_raw` and is reclaimed
        // exactly once in `Done::drop_coroutine`; it stays valid while the
        // coroutine is alive.
        unsafe { co.set_local_data(Box::into_raw(local) as *mut u8) };

        Ok((co, JoinHandle::new(handle, join, packet)))
    }

    /// Spawns a new coroutine by taking ownership of the `Builder`, and returns an
    /// `io::Result` to its `JoinHandle`.
    ///
    /// The spawned coroutine may outlive the caller. The join handle can be used
    /// to block on termination of the child thread, including recovering its panics.
    ///
    /// # Errors
    ///
    /// Unlike the [`spawn`] free function, this method yields an
    /// `io::Result` to capture any failure to create the thread at
    /// the OS level.
    ///
    /// # Safety
    ///
    ///  - Access [`TLS`] in coroutine may trigger undefined behavior.
    ///  - If the coroutine exceed the stack during execution, this would trigger
    ///    memory segment fault
    ///
    /// If you find it annoying to wrap every thing in the unsafe block, you can
    /// use the [`go!`] macro instead.
    ///
    /// # Examples
    ///
    /// ```
    /// use may::coroutine;
    ///
    /// let builder = coroutine::Builder::new();
    ///
    /// let handler = unsafe {
    ///     builder.spawn(|| {
    ///         // thread code
    ///     }).unwrap()
    /// };
    ///
    /// handler.join().unwrap();
    /// ```
    ///
    /// [`TLS`]: ./index.html#TLS
    /// [`go!`]: ../macro.go.html
    /// [`spawn`]: ./fn.spawn.html
    pub unsafe fn spawn<F, T>(self, f: F) -> io::Result<JoinHandle<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        // we will still get optimizations in spawn_impl
        let id = self.id;
        let s = get_scheduler();
        if let Some(id) = id {
            // Reject an id that does not name a worker instead of silently
            // aliasing it modulo the worker count.
            if id >= s.workers {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "coroutine worker id {id} is out of range for {} workers",
                        s.workers
                    ),
                ));
            }
        }
        let (co, handle) = self.spawn_impl(f)?;

        match id {
            None => {
                // When spawning from inside a coroutine the child can go to
                // the local queue, which needs no wakeup syscall at all.
                // With work stealing enabled idle workers can still take it.
                #[cfg(feature = "work_steal")]
                s.schedule(co);
                // Without stealing a local push would pin every child to the
                // spawning worker, so keep the round-robin global spread.
                #[cfg(not(feature = "work_steal"))]
                s.schedule_global(co);
            }
            Some(id) => s.schedule_global_with_id(co, id),
        }

        Ok(handle)
    }

    /// first run the coroutine in current thread, you should always use
    /// `spawn` instead of this API.
    ///
    /// The [`Builder::id`] setting is ignored: the coroutine starts on the
    /// calling thread, and its later scheduling follows the normal rules.
    ///
    /// # Safety
    ///
    /// Cancel would drop all the resource of the coroutine.
    /// Normally this is safe but for some cases you should
    /// take care of the side effect
    pub unsafe fn spawn_local<F, T>(self, f: F) -> io::Result<JoinHandle<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        // we will still get optimizations in spawn_impl
        let (co, handle) = self.spawn_impl(f)?;
        // first run the coroutine in current thread
        run_coroutine(co);
        Ok(handle)
    }
}

////////////////////////////////////////////////////////////////////////////////
// Free functions
////////////////////////////////////////////////////////////////////////////////

/// Spawns a new coroutine, returning a [`JoinHandle`] for it.
///
/// The join handle will implicitly *detach* the child coroutine upon being
/// dropped. In this case, the child coroutine may outlive the parent.
/// Additionally, the join handle provides a [`join`] method that can be used
/// to join the child coroutine. If the child coroutine panics, [`join`] will
/// return an `Err` containing the argument given to `panic`.
///
/// This will create a coroutine using default parameters of [`Builder`], if you
/// want to specify the stack size or the name of the coroutine, use this API
/// instead.
///
/// This API has the same semantic as the `std::thread::spawn` API, except that
/// it is an unsafe method.
///
/// # Safety
///
///  - Access [`TLS`] in coroutine may trigger undefined behavior.
///  - If the coroutine exceed the stack during execution, this would trigger
///    memory segment fault
///
/// If you find it annoying to wrap every thing in the unsafe block, you can
/// use the [`go!`] macro instead.
///
/// # Examples
///
/// Creating a coroutine.
///
/// ```
/// use may::coroutine;
///
/// let handler = unsafe {
///     coroutine::spawn(|| {
///         // coroutine code
///     })
/// };
///
/// handler.join().unwrap();
/// ```
///
/// [`TLS`]: ./index.html#TLS
/// [`go!`]: ../macro.go.html
/// [`JoinHandle`]: struct.JoinHandle.html
/// [`join`]: struct.JoinHandle.html#method.join
/// [`Builder::spawn`]: struct.Builder.html#method.spawn
/// [`Builder`]: struct.Builder.html
pub unsafe fn spawn<F, T>(f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    spawn_builder(f, Builder::new())
}

pub unsafe fn spawn_builder<F, T>(f: F, builder: Builder) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    builder.spawn(f).unwrap()
}

/// Gets a handle to the coroutine that invokes it.
/// it will panic if you call it in a thread context
#[inline]
pub fn current() -> Coroutine {
    match get_co_local_data() {
        Some(local) => unsafe { local.as_ref() }.get_co().clone(),
        None => panic!("no current coroutine, did you call `current()` in thread context?"),
    }
}

/// if current context is coroutine
#[inline]
pub fn is_coroutine() -> bool {
    // A may coroutine always has its `CoroutineLocal` attached. `get_local_data`
    // finds the coroutine context through the generator's flag, so this stays
    // O(1) for a running coroutine while returning false for a user-created
    // `Gn::new_coroutine` generator without may local data.
    get_co_local_data().is_some()
}

/// get current coroutine cancel registration
/// panic in a thread context
#[inline]
pub(crate) fn current_cancel_data() -> &'static Cancel {
    match get_co_local_data() {
        Some(local) => current_cancel_data_from(local),
        None => panic!("no cancel data, did you call `current_cancel_data()` in thread context?"),
    }
}

/// Borrow the cancel state for a coroutine-local pointer already looked up.
#[inline]
pub(crate) fn current_cancel_data_from(
    local: std::ptr::NonNull<crate::local::CoroutineLocal>,
) -> &'static Cancel {
    &(unsafe { &*local.as_ptr() }.get_co().inner.cancel)
}

/// Owned access to a coroutine's cancel state.
///
/// It holds a `Coroutine` handle, an `Arc<Inner>` clone, so the `Cancel`
/// stays valid for as long as the guard. A caller may keep using it after
/// moving `co` into the wait and after the coroutine has been resumed and
/// completed on another thread; that is when the coroutine's local data
/// (the last owner of `Inner`) can be dropped.
pub(crate) struct CoCancel(Coroutine);

impl std::ops::Deref for CoCancel {
    type Target = Cancel;

    #[inline]
    fn deref(&self) -> &Cancel {
        &self.0.inner.cancel
    }
}

/// Borrow the cancel state of the given coroutine.
///
/// The returned guard keeps the coroutine's shared state alive, so it can be
/// used after `co` has been moved into the wait and the coroutine may have
/// completed on another thread.
#[inline]
pub(crate) fn co_cancel_data(co: &CoroutineImpl) -> CoCancel {
    let local = unsafe { &*get_co_local(co) };
    CoCancel(local.get_co().clone())
}

/// timeout block the current coroutine until it's get unparked
#[inline]
fn park_timeout_impl(dur: Option<Duration>) {
    let Some(local) = get_co_local_data() else {
        // in thread context we do nothing
        return;
    };

    let cancel = current_cancel_data_from(local);
    let local = unsafe { &*local.as_ptr() };
    local
        .get_co()
        .inner
        .park
        .park_timeout_with_cancel(dur, cancel)
        .ok();
}

/// block the current coroutine until it's get unparked
#[inline]
pub fn park() {
    park_timeout_impl(None);
}

/// timeout block the current coroutine until it's get unparked
#[inline]
pub fn park_timeout(dur: Duration) {
    park_timeout_impl(Some(dur));
}

/// run the coroutine
// This is called for every resumed coroutine from the scheduler worker loop;
// keep it inlined even when LTO's inline heuristics would prefer otherwise.
#[inline(always)]
pub(crate) fn run_coroutine(mut co: CoroutineImpl) {
    match co.resume() {
        Some(ev) => ev.subscribe(co),
        None => {
            // panic happened here
            let local = unsafe { &mut *get_co_local(&co) };
            let join = local.get_join();
            // set the panic data
            let overflowed = co.is_overflowed();
            if let Some(panic) = co.get_panic_data() {
                join.set_panic_data(panic);
            }
            // trigger the join here
            join.trigger();
            // if this coroutine was unwinding from a Cancel panic, the
            // unwind has now completed at the generator boundary and the
            // thread's panic count has been reset; only then may the flag
            // be cleared. A normal completion while another coroutine's
            // unwind is still suspended must keep the flag set.
            if !std::thread::panicking() {
                crate::cancel::clear_cancel_panic_flag();
            }
            Done::drop_coroutine(co, overflowed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coroutine;
    use crate::sync::Mutex as CoMutex;
    use crate::yield_now::yield_with;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Instant;

    /// Event source that publishes the suspended coroutine to the test thread,
    /// which then drops it (and thus causes the generator's forced unwind).
    struct Capture(Arc<StdMutex<Option<CoroutineImpl>>>);

    impl EventSource for Capture {
        fn subscribe(&mut self, co: CoroutineImpl) {
            *self.0.lock().unwrap() = Some(co);
        }
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn wait_for_suspended(slot: &StdMutex<Option<CoroutineImpl>>) -> CoroutineImpl {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(co) = slot.lock().unwrap().take() {
                return co;
            }
            assert!(
                Instant::now() < deadline,
                "coroutine did not suspend in time"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A suspended coroutine that is dropped force-unwinds its body with a
    /// generator `Cancel` panic. Its stack-local drops must be treated as a
    /// cancellation, not a panic: a `Mutex` guard it held must not poison the
    /// mutex.
    ///
    /// The assertions that require the forced unwind only run when the
    /// `generator` dependency actually performs one (generator >= 0.8.14);
    /// older versions leave the suspended stack untouched and run no
    /// destructor, so the `DropFlag` check skips them.
    #[test]
    fn suspended_drop_unwinds_without_poisoning() {
        let slot = Arc::new(StdMutex::new(None));
        let mutex = Arc::new(CoMutex::new(0u32));
        let dropped = Arc::new(AtomicBool::new(false));

        let m = mutex.clone();
        let d = dropped.clone();
        let s = slot.clone();
        unsafe {
            coroutine::spawn(move || {
                let _guard = m.lock().unwrap();
                let _flag = DropFlag(d);
                let source = Capture(s);
                yield_with(&source);
            })
        };

        let co = wait_for_suspended(&slot);
        drop(co);

        if dropped.load(Ordering::SeqCst) {
            // the generator force-unwound the body and its destructors ran
            assert!(!mutex.is_poisoned());
            // the Cancel panic is caught at the generator root
            assert!(!std::thread::panicking());
        }
    }

    /// A forced drop nested in an unrelated user panic must restore the
    /// cancel window before the outer unwind drops its own guards: the user
    /// panic, unlike the coroutine's forced unwind, poisons the mutex.
    #[test]
    fn suspended_drop_during_unrelated_panic_restores_the_cancel_window() {
        let slot = Arc::new(StdMutex::new(None));
        let dropped = Arc::new(AtomicBool::new(false));

        let d = dropped.clone();
        let s = slot.clone();
        unsafe {
            coroutine::spawn(move || {
                let _flag = DropFlag(d);
                let source = Capture(s);
                yield_with(&source);
            })
        };

        let co = wait_for_suspended(&slot);
        let mutex = CoMutex::new(0u32);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock().unwrap();
            // dropped first during the unwind, while the user panic is in
            // flight; its cancel window must not cover `_guard`'s drop
            let _co = co;
            panic!("user panic");
        }));

        assert!(result.is_err());
        assert!(!std::thread::panicking());
        assert!(mutex.is_poisoned());
    }
}
