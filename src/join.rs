use std::any::Any;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::Result;

use crate::coroutine_impl::Coroutine;
use crate::sync::{AtomicOption, Blocker};
use generator::Error;

pub struct Join {
    // the coroutine that waiting for this join handler
    to_wake: AtomicOption<Arc<Blocker>>,
    // the flag indicate if the host coroutine is not finished
    // when set to false, the coroutine is done
    state: AtomicBool,

    // use to set the panic err
    // this is the only place that could set the panic Error
    // we use to communicate with JoinHandle so that can return the panic info
    // this must be ready before the trigger
    panic: AtomicOption<Box<dyn Any + Send>>,
}

// this is the join resource type
impl Join {
    pub fn new() -> Self {
        Join {
            to_wake: AtomicOption::none(),
            state: AtomicBool::new(true),
            panic: AtomicOption::none(),
        }
    }

    // the the panic for the coroutine
    pub fn set_panic_data(&self, panic: Box<dyn Any + Send>) {
        self.panic.store(panic);
    }

    // take the panic data out, leaving the slot empty
    pub fn take_panic_data(&self) -> Option<Box<dyn Any + Send>> {
        self.panic.take()
    }

    pub fn trigger(&self) {
        self.state.store(false, Ordering::Release);
        if let Some(w) = self.to_wake.take() {
            w.unpark();
        }
    }

    fn wait(&self) {
        if self.state.load(Ordering::Acquire) {
            let cur = Blocker::current();
            // register the blocker first
            self.to_wake.store(cur.clone());
            // re-check the state
            if self.state.load(Ordering::Acquire) {
                // successfully register the blocker
                cur.park(None).ok();
            } else {
                self.to_wake.take();
            }
        }
    }
}

/// A join handle to a coroutine
pub struct JoinHandle<T> {
    co: Coroutine,
    join: Arc<Join>,
    packet: Arc<AtomicOption<T>>,
}

// SAFETY: every constructor requires `T: Send + 'static` (see `spawn_impl`,
// and `make_join_handle` is crate-private), so the packet never holds a
// non-`Send` value that `join(self)` could hand to another thread. The handle
// never exposes `T` through `&self`, so `Sync` is independent of `T`.
unsafe impl<T> Send for JoinHandle<T> {}
unsafe impl<T> Sync for JoinHandle<T> {}

/// create a JoinHandle
pub fn make_join_handle<T>(
    co: Coroutine,
    join: Arc<Join>,
    packet: Arc<AtomicOption<T>>,
) -> JoinHandle<T> {
    JoinHandle { co, join, packet }
}

impl<T> JoinHandle<T> {
    /// Extracts a handle to the underlying coroutine
    pub fn coroutine(&self) -> &Coroutine {
        &self.co
    }

    /// Returns `true` if the coroutine has finished running its main function.
    ///
    /// This is `true` when the coroutine has finished or has been terminated.
    /// It returns `false` while the coroutine is still running.
    ///
    /// This may return `true` even if the handle has not been
    /// [joined](JoinHandle::join); joining will not block in that case.
    pub fn is_finished(&self) -> bool {
        !self.join.state.load(Ordering::Acquire)
    }

    /// return true if the coroutine is finished
    ///
    /// Equivalent to `is_finished`.
    #[deprecated(since = "0.3.53", note = "use `is_finished` instead")]
    pub fn is_done(&self) -> bool {
        self.is_finished()
    }

    /// block until the coroutine is done
    pub fn wait(&self) {
        self.join.wait();
    }

    /// Join the coroutine, returning the result it produced.
    pub fn join(self) -> Result<T> {
        self.join.wait();

        // take the result
        self.packet.take().ok_or_else(|| {
            self.join
                .take_panic_data()
                .unwrap_or_else(|| Box::new(Error::Cancel))
        })
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.pad("JoinHandle { .. }")
    }
}
