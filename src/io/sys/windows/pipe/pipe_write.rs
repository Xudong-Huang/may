use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use super::super::miow::pipe_write_overlapped;
use super::super::{co_io_result, submit_wait, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};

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
        // This adapter has no `DelayDrop` guard, so keep the io data alive
        // locally in case the waiter frame drops while `submit_wait` runs.
        let io_data = self.io_data.clone();
        submit_wait(
            &io_data,
            co,
            #[cfg(feature = "io_timeout")]
            self.timeout,
            |overlapped| unsafe {
                pipe_write_overlapped(self.pipe, self.buf, overlapped, self.offset).map(|_| ())
            },
        );
    }
}
