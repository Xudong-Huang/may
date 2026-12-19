macro_rules! co_try {
    ($s:expr, $co:expr, $e:expr) => {
        match $e {
            Ok(val) => val,
            Err(err) => {
                let mut co = $co;
                crate::yield_now::set_co_para(&mut co, err);
                $s.schedule(co);
                #[allow(clippy::needless_return)]
                return;
            }
        }
    };
}

#[cfg(feature = "io_cancel")]
pub mod cancel;
pub mod co_io;
mod iocp;
mod miow;
pub mod net;
mod pipe;

use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;
use std::{fmt, io};

use super::thread::ASSOCIATED_IO_RET;
#[cfg(feature = "io_cancel")]
use crate::coroutine_impl::co_cancel_data;
use crate::coroutine_impl::CoroutineImpl;
#[cfg(feature = "io_cancel")]
use crate::io::cancel::CancelIoData;
use crate::likely::likely;
use crate::scheduler::get_scheduler;
use crate::yield_now::get_co_para;

pub(crate) use self::iocp::{EventData, Selector, SysEvent};

/// Per-object io data for the Windows IOCP backend.
///
/// Windows tracks each io operation through its own completion packet, so
/// this type carries no per-object state.
pub struct IoData;

impl IoData {
    /// Creates io data for `t`; the argument is unused on this backend.
    pub fn new<T>(t: T) -> Self {
        drop(t); // unused
        IoData
    }

    /// Clears the pending io flag; a no-op on this backend.
    pub fn reset(&self) {}
}

impl fmt::Debug for IoData {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, " IoData = {{ ... }}")
    }
}

unsafe impl Send for IoData {}

// register the socket to the system selector
#[inline]
pub fn add_socket<T: AsRawSocket + ?Sized>(t: &T) -> io::Result<IoData> {
    get_scheduler().get_selector().add_socket(t).map(|_| IoData)
}

// deal with the io result
#[inline]
fn co_io_result(io: &EventData, is_coroutine: bool) -> io::Result<usize> {
    if likely(is_coroutine) {
        match get_co_para() {
            None => Ok(io.get_io_size()),
            Some(err) => Err(err),
        }
    } else {
        let err = ASSOCIATED_IO_RET.with(|io_ret| io_ret.take());
        match err {
            None => Ok(io.get_io_size()),
            Some(err) => Err(err),
        }
    }
}

/// Submit an overlapped IOCP request for `co` and manage its timeout and
/// cancellation.
///
/// `submit` receives the request's `OVERLAPPED` pointer after `co` is stored.
/// On submission failure `co` is resumed with the error. The caller must keep
/// `io_data` alive until this returns: waiters holding a `DelayDrop` guard pass
/// a reference to their field, while the others clone the `Arc` into a local
/// first so a concurrent resume cannot drop it under the post-submit checks.
pub(crate) fn submit_wait(
    io_data: &Arc<EventData>,
    co: CoroutineImpl,
    #[cfg(feature = "io_timeout")] timeout: Option<Duration>,
    submit: impl FnOnce(*mut windows_sys::Win32::System::IO::OVERLAPPED) -> io::Result<()>,
) {
    let s = get_scheduler();
    // prepare the timer before the API: if it fires while the request is still
    // being submitted it is completed by `cancel_if_timed_out`
    #[cfg(feature = "io_timeout")]
    if let Some(dur) = timeout {
        s.get_selector().add_io_timer(io_data, dur);
    }
    #[cfg(feature = "io_cancel")]
    let cancel = co_cancel_data(&co);

    // prepare the co first
    io_data.co.store(co);
    // call the overlapped API
    co_try!(
        s,
        io_data.co.take().expect("can't get co"),
        submit(io_data.get_overlapped())
    );

    // a timer that fired while the request was being submitted could not
    // cancel it yet, finish the cancellation now that it is pending
    #[cfg(feature = "io_timeout")]
    io_data.cancel_if_timed_out();

    #[cfg(feature = "io_cancel")]
    {
        // register the cancel io data
        cancel.set_io(CancelIoData::new(io_data));
        // re-check the cancel status
        if cancel.is_canceled() {
            cancel.cancel();
        }
    }
}
