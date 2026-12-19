use std::io;
use std::os::windows::io::{AsRawSocket, RawSocket};
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use super::super::miow::socket_read;
use super::super::{co_io_result, submit_wait, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use crate::sync::delay_drop::DelayDrop;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Networking::WinSock::MSG_PEEK;

pub struct SocketPeek<'a> {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    io_data: Arc<EventData>,
    buf: &'a mut [u8],
    socket: RawSocket,
    #[cfg(feature = "io_timeout")]
    timeout: Option<Duration>,
    pub(crate) is_coroutine: bool,
}

impl<'a> SocketPeek<'a> {
    pub fn new<T: AsRawSocket>(
        s: &T,
        buf: &'a mut [u8],
        #[cfg(feature = "io_timeout")] timeout: Option<Duration>,
    ) -> Self {
        let socket = s.as_raw_socket();
        SocketPeek {
            io_data: Arc::new(EventData::new(socket as HANDLE)),
            buf,
            socket,
            #[cfg(feature = "io_timeout")]
            timeout,
            can_drop: DelayDrop::new(),
            is_coroutine: is_coroutine(),
        }
    }

    // Takes `&self` rather than `self`: moving the waiter would move its
    // address-based `DelayDrop`, so a concurrent `subscribe` would reset the
    // old copy while the moved copy spins forever in `DelayDrop::wait`.
    pub fn done(&self) -> io::Result<usize> {
        co_io_result(&self.io_data, self.is_coroutine)
    }
}

impl EventSource for SocketPeek<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let _g = self.can_drop.delay_drop();
        submit_wait(
            &self.io_data,
            co,
            #[cfg(feature = "io_timeout")]
            self.timeout,
            |overlapped| unsafe {
                socket_read(self.socket, self.buf, MSG_PEEK, overlapped).map(|_| ())
            },
        );
    }
}
