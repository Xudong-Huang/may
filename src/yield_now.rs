use crate::cancel::Cancel;
use crate::coroutine_impl::{current_cancel_data, current_cancel_data_from};
use crate::coroutine_impl::{CoroutineImpl, EventResult, EventSource, EventSubscriber};
use crate::likely::{likely, unlikely};
use crate::local::get_co_local_data;
use crate::scheduler::get_scheduler;

use generator::{co_get_yield, co_set_para, co_yield_with};

struct Yield {}

impl EventSource for Yield {
    fn subscribe(&mut self, co: CoroutineImpl) {
        // just re-push the coroutine to the ready list
        get_scheduler().schedule(co);
    }
}

/// Erase the lifetime of `resource` so the subscriber can be sent to another
/// thread while the coroutine is suspended.
#[inline]
fn make_subscriber<T: EventSource>(resource: &T) -> EventSubscriber {
    // SAFETY: every caller either yields or parks right after, so the
    // coroutine stays suspended and `resource` remains alive and untouched
    // until the subscriber is consumed by `EventSubscriber::subscribe`.
    unsafe { EventSubscriber::new(resource) }
}

/// yield internal `EventSource` ref
/// it's ok to return a ref of object on the generator's stack
/// just like return the ref of a struct member
#[cfg_attr(not(feature = "io_cancel"), allow(dead_code))]
#[inline]
pub fn yield_with<T: EventSource>(resource: &T) {
    yield_with_cancel(resource, current_cancel_data());
}

/// Yield with the coroutine's cancel state already resolved, so callers that
/// already looked up the coroutine-local data do not look it up twice.
#[inline]
pub(crate) fn yield_with_cancel<T: EventSource>(resource: &T, cancel: &'static Cancel) {
    // if cancel detected in user space
    // no need to get into kernel any more
    if unlikely(cancel.is_canceled()) {
        co_set_para(std::io::Error::other("Canceled"));
        return resource.yield_back(cancel);
    }

    let es = make_subscriber(resource);
    co_yield_with(es);

    resource.yield_back(cancel);
    cancel.clear();
}

#[inline]
pub fn yield_with_io<T: EventSource>(resource: &T, is_coroutine: bool) {
    if likely(is_coroutine) {
        #[cfg(feature = "io_cancel")]
        yield_with(resource);
        #[cfg(not(feature = "io_cancel"))]
        co_yield_with(make_subscriber(resource));
    } else {
        // for thread is only park the thread
        let es = make_subscriber(resource);
        crate::io::thread::PROXY_CO_SENDER.with(|tx| {
            tx.send(es).unwrap();
        });
        std::thread::park();
    }
}

/// set the coroutine para that passed into it
#[cold]
#[inline]
pub fn set_co_para(co: &mut CoroutineImpl, v: EventResult) {
    co.set_para(v);
}

/// get the coroutine para from the coroutine context
#[inline]
pub fn get_co_para() -> Option<EventResult> {
    co_get_yield::<EventResult>()
}

/// Yield execution to the scheduler.
///
/// When called from a coroutine, yields the current coroutine so other ready
/// coroutines on the same worker can run. When called from a normal OS thread,
/// falls back to [`std::thread::yield_now`].
#[inline]
pub fn yield_now() {
    let Some(local) = get_co_local_data() else {
        return std::thread::yield_now();
    };
    let cancel = current_cancel_data_from(local);
    let y = Yield {};
    // it's safe to use the stack value here
    yield_with_cancel(&y, cancel);
}
