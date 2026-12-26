use std::cell::Cell;
use std::io;
#[cfg(feature = "io_cancel")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

#[cfg(feature = "io_cancel")]
use crate::io::cancel::CancelIoImpl;
use crate::likely::unlikely;
use crate::scheduler::get_scheduler;
use crate::sync::{AtomicOption, WaitCo};
use crate::yield_now::{get_co_para, set_co_para};
use generator::Error;

// a cancel panic is in flight on this thread: a coroutine's unwind from a
// Cancel panic can be suspended (a Drop that parks), during which
// `thread::panicking()` stays true for the whole thread while other
// coroutines keep running on it. The flag distinguishes that window from a
// real (non-cancel) panic so that:
// - `poison::done` does not spuriously poison locks whose guards are
//   dropped by other coroutines during the window
// - the unwinding coroutine's own drops never re-trigger the cancel panic
//
// The flag is also set around a generator-initiated forced unwind when a
// suspended coroutine is dropped (see `CancelUnwindGuard` and
// `CoroutineImpl::drop`); that unwind raises `generator::Error::Cancel`
// directly and never goes through `trigger_cancel_panic`.
thread_local! {
    static CANCEL_PANICKING: Cell<bool> = const { Cell::new(false) };
}

/// true if a Cancel-panic unwind is currently in flight on this thread
#[inline]
pub(crate) fn cancel_panic_in_flight() -> bool {
    CANCEL_PANICKING.with(|f| f.get())
}

/// mark that a Cancel-panic unwind started on this thread
/// called by `trigger_cancel_panic`, cleared when the coroutine completes
/// in `run_coroutine`
#[inline]
fn set_cancel_panic_flag() {
    CANCEL_PANICKING.with(|f| f.set(true));
}

/// clear the Cancel-panic flag once the unwind has completed
/// idempotent, called from `run_coroutine` on every coroutine completion
#[inline]
pub(crate) fn clear_cancel_panic_flag() {
    CANCEL_PANICKING.with(|f| f.set(false));
}

/// RAII guard that marks a thread as running a forced cancel unwind and
/// restores the previous flag value when dropped.
///
/// The generator force-unwinds a suspended coroutine on drop by raising its
/// own `Error::Cancel` panic at the yield point. That bypasses
/// `trigger_cancel_panic`, so the coroutine's cancel bit is never set; the
/// guard supplies the thread-local half of the cancel window instead. It
/// saves and restores the previous value because a forced drop can itself
/// occur inside another cancel window.
pub(crate) struct CancelUnwindGuard {
    prev: bool,
}

impl CancelUnwindGuard {
    #[inline]
    pub(crate) fn new() -> Self {
        let prev = CANCEL_PANICKING.with(|f| f.replace(true));
        CancelUnwindGuard { prev }
    }
}

impl Drop for CancelUnwindGuard {
    #[inline]
    fn drop(&mut self) {
        CANCEL_PANICKING.with(|f| f.set(self.prev));
    }
}

/// Trigger the panic used to cancel the current coroutine.
///
/// This unwinds the calling coroutine with the internal cancellation
/// payload and is normally invoked by the cancellation machinery rather than
/// by user code.
///
/// # Panics
///
/// Always panics.
#[cold]
#[inline]
pub fn trigger_cancel_panic() -> ! {
    // if thread::panicking() {
    //     eprintln!("trigger another panic while panicking");
    // }
    if crate::coroutine_impl::is_coroutine() {
        set_cancel_panic_flag();
    }

    // should we clear the cancel flag to let other API continue?
    // so that we can avoid the re-panic problem?
    // currently this is not used in any drop implementation
    // current_cancel_data().state.store(0, Ordering::Release);
    std::panic::panic_any(Error::Cancel);
}

pub trait CancelIo {
    type Data;
    fn new() -> Self;
    // set the io data; only the `io_cancel` io adapters publish it
    #[cfg(feature = "io_cancel")]
    fn set(&self, io_data: Self::Data);
    // clear the io data
    fn clear(&self);
    // return true if co is grabbed by cancel successfully
    fn cancel(&self) -> bool;
}

#[cfg(not(feature = "io_cancel"))]
pub struct CancelIoImpl;

#[cfg(not(feature = "io_cancel"))]
impl CancelIo for CancelIoImpl {
    type Data = ();
    fn new() -> Self {
        CancelIoImpl
    }
    fn clear(&self) {}
    fn cancel(&self) -> bool {
        false
    }
}

// each coroutine has it's own Cancel data
pub struct CancelImpl<T: CancelIo> {
    // first bit is used when need to cancel the coroutine
    // higher bits are used to disable the cancel
    state: AtomicUsize,
    // the io data when the coroutine is suspended
    io: T,
    // whether `set_io` registered io data that `clear` still needs to clear;
    // most waits (plain yields, park) never touch the io slot, so `clear` can
    // skip its atomic exchange when this is false
    #[cfg(feature = "io_cancel")]
    io_registered: AtomicBool,
    // other suspended type would register the co itself
    // can't set io and co at the same time!
    // most of the time this is park based API
    co: AtomicOption<WaitCo>,
}

impl<T: CancelIo> Default for CancelImpl<T> {
    fn default() -> Self {
        Self::new()
    }
}

// real io cancel impl is in io module
impl<T: CancelIo> CancelImpl<T> {
    pub fn new() -> Self {
        CancelImpl {
            state: AtomicUsize::new(0),
            io: T::new(),
            #[cfg(feature = "io_cancel")]
            io_registered: AtomicBool::new(false),
            co: AtomicOption::none(),
        }
    }

    // judge if the coroutine cancel flag is set
    pub fn is_canceled(&self) -> bool {
        self.state.load(Ordering::Acquire) == 1
    }

    // return if the coroutine cancel is disabled
    #[allow(dead_code)]
    pub fn is_disabled(&self) -> bool {
        self.state.load(Ordering::Acquire) >= 2
    }

    // disable the cancel bit
    pub fn disable_cancel(&self) {
        self.state.fetch_add(2, Ordering::Release);
    }

    // enable the cancel bit again
    pub fn enable_cancel(&self) {
        self.state.fetch_sub(2, Ordering::Release);
    }

    // panic if cancel was set
    pub fn check_cancel(&self) {
        if unlikely(self.is_canceled()) {
            // before panic clear the last coroutine error
            // this would affect future new coroutine that reuse the instance
            get_co_para();
            // when in panic we use the stack unwind to clear resources
            if !thread::panicking() {
                trigger_cancel_panic();
            }
        }
    }

    // async cancel for a coroutine
    #[cold]
    pub fn cancel(&self) {
        self.state.fetch_or(1, Ordering::Release);
        // The canceller half of the register-then-check handshake whose
        // waiter half is the fence in `set_io`/`set_co`. The waiter stores
        // its registration and then reads the cancel bit; with only a
        // release store and an acquire load on each side, store buffering
        // lets the waiter miss the bit while this take misses the
        // registration, dropping the cancellation and leaving the coroutine
        // parked.
        std::sync::atomic::fence(Ordering::SeqCst);

        if self.io.cancel() {
            // successfully canceled
            return;
        }

        if let Some(co) = self.co.take() {
            if let Some(mut co) = co.take() {
                // this is not safe, the kernel may still need to use the overlapped
                // set the cancel result for the coroutine
                set_co_para(&mut co, io::Error::other("Canceled"));
                get_scheduler().schedule(co);
            }
        }
    }

    // set the cancel io data
    // should be called after register io request
    #[cfg(feature = "io_cancel")]
    pub fn set_io(&self, io: T::Data) {
        self.io.set(io);
        self.io_registered.store(true, Ordering::Release);
        // pair with the fence in `cancel`: the registration must be ordered
        // before the `is_canceled` load that the caller does next
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    // set the cancel co data
    // can't both set_io and set_co
    pub fn set_co(&self, co: WaitCo) {
        self.co.store(co);
        // pair with the fence in `cancel`, as in `set_io`
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    // clear the cancel io data
    // should be called after io completion
    pub fn clear(&self) {
        #[cfg(feature = "io_cancel")]
        {
            if !self.io_registered.load(Ordering::Acquire) {
                return;
            }
            self.io.clear();
            self.io_registered.store(false, Ordering::Release);
        }
        #[cfg(not(feature = "io_cancel"))]
        self.io.clear();
    }
}

pub type Cancel = CancelImpl<CancelIoImpl>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_unwind_guard_nests_and_restores() {
        assert!(!cancel_panic_in_flight());
        let outer = CancelUnwindGuard::new();
        assert!(cancel_panic_in_flight());
        {
            let _inner = CancelUnwindGuard::new();
            assert!(cancel_panic_in_flight());
        }
        // the inner guard restores the outer window, not the default
        assert!(cancel_panic_in_flight());
        drop(outer);
        assert!(!cancel_panic_in_flight());
    }
}
