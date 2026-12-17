use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use super::super::miow::pipe_write_overlapped;
use super::super::{co_io_result, EventData};
#[cfg(feature = "io_cancel")]
use crate::coroutine_impl::co_cancel_data;
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
#[cfg(feature = "io_cancel")]
use crate::io::cancel::CancelIoData;
use crate::scheduler::get_scheduler;

pub struct PipeWrite<'a> {
    io_data: Arc<EventData>,
    buf: &'a [u8],
    pipe: RawHandle,
    offset: u64,
    #[cfg(feature = "io_timeout")]
    timeout: Option<Duration>,
    pub(crate) is_coroutine: bool,
}

impl<'a> PipeWrite<'a> {
    pub fn new<T: AsRawHandle>(
        s: &T,
        buf: &'a [u8],
        offset: u64,
        #[cfg(feature = "io_timeout")] timeout: Option<Duration>,
    ) -> Self {
        let pipe = s.as_raw_handle();
        PipeWrite {
            io_data: Arc::new(EventData::new(pipe)),
            buf,
            pipe,
            offset,
            #[cfg(feature = "io_timeout")]
            timeout,
            is_coroutine: is_coroutine(),
        }
    }

    pub fn done(self) -> io::Result<usize> {
        co_io_result(&self.io_data, self.is_coroutine)
    }
}

impl EventSource for PipeWrite<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let s = get_scheduler();
        #[cfg(feature = "io_cancel")]
        let cancel = co_cancel_data(&co);
        #[cfg(feature = "io_timeout")]
        if let Some(dur) = self.timeout {
            s.get_selector().add_io_timer(&self.io_data, dur);
        }
        // this adapter has no `DelayDrop` guard, so once the request is
        // submitted the coroutine can resume on another thread and drop this
        // frame before the checks below; keep the io data reachable locally
        #[cfg(any(feature = "io_timeout", feature = "io_cancel"))]
        let io_data = self.io_data.clone();

        // prepare the co first
        self.io_data.co.store(co);
        // call the overlapped write API
        co_try!(s, self.io_data.co.take().expect("can't get co"), unsafe {
            pipe_write_overlapped(
                self.pipe,
                self.buf,
                self.io_data.get_overlapped(),
                self.offset,
            )
        });

        // a timer that fired while the request was being submitted could not
        // cancel it yet, finish the cancellation now that it is pending
        #[cfg(feature = "io_timeout")]
        io_data.cancel_if_timed_out();

        #[cfg(feature = "io_cancel")]
        {
            // register the cancel io data; the frame may already be gone, so
            // use the local Arc instead of `self`
            cancel.set_io(CancelIoData::new(&io_data));
            // re-check the cancel status
            if cancel.is_canceled() {
                cancel.cancel();
            }
        }
    }
}
