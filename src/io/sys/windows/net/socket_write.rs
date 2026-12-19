use std::io;
use std::os::windows::io::{AsRawSocket, RawSocket};
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use super::super::miow::socket_write;
use super::super::{co_io_result, submit_wait, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use windows_sys::Win32::Foundation::*;

pub struct SocketWrite<'a> {
    io_data: Arc<EventData>,
    buf: &'a [u8],
    socket: RawSocket,
    #[cfg(feature = "io_timeout")]
    timeout: Option<Duration>,
    pub(crate) is_coroutine: bool,
}

impl<'a> SocketWrite<'a> {
    pub fn new<T: AsRawSocket>(
        s: &T,
        buf: &'a [u8],
        #[cfg(feature = "io_timeout")] timeout: Option<Duration>,
    ) -> Self {
        let socket = s.as_raw_socket();
        SocketWrite {
            io_data: Arc::new(EventData::new(socket as HANDLE)),
            buf,
            socket,
            #[cfg(feature = "io_timeout")]
            timeout,
            is_coroutine: is_coroutine(),
        }
    }

    pub fn done(self) -> io::Result<usize> {
        co_io_result(&self.io_data, self.is_coroutine)
    }
}

impl EventSource for SocketWrite<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        // This adapter has no `DelayDrop` guard, so keep the io data alive
        // locally in case the waiter frame drops while `submit_wait` runs.
        let io_data = self.io_data.clone();
        submit_wait(
            &io_data,
            co,
            #[cfg(feature = "io_timeout")]
            self.timeout,
            |overlapped| unsafe { socket_write(self.socket, self.buf, overlapped).map(|_| ()) },
        );
    }
}
