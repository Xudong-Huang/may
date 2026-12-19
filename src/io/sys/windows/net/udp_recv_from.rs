use std::io;
use std::net::SocketAddr;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use super::super::miow::{recv_from_overlapped, SocketAddrBuf};
use super::super::{co_io_result, submit_wait, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use crate::net::UdpSocket;
use crate::sync::delay_drop::DelayDrop;
use windows_sys::Win32::Foundation::*;

pub struct UdpRecvFrom<'a> {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    io_data: Arc<EventData>,
    buf: &'a mut [u8],
    socket: &'a ::std::net::UdpSocket,
    addr: SocketAddrBuf,
    #[cfg(feature = "io_timeout")]
    timeout: Option<Duration>,
    pub(crate) is_coroutine: bool,
}

impl<'a> UdpRecvFrom<'a> {
    pub fn new(socket: &'a UdpSocket, buf: &'a mut [u8]) -> Self {
        UdpRecvFrom {
            io_data: Arc::new(EventData::new(socket.as_raw_socket() as HANDLE)),
            buf,
            socket: socket.inner(),
            addr: SocketAddrBuf::new(),
            #[cfg(feature = "io_timeout")]
            timeout: socket.read_timeout().unwrap(),
            can_drop: DelayDrop::new(),
            is_coroutine: is_coroutine(),
        }
    }

    // Takes `&self` rather than `self`: moving the waiter would move its
    // address-based `DelayDrop`, so a concurrent `subscribe` would reset the
    // old copy while the moved copy spins forever in `DelayDrop::wait`.
    pub fn done(&self) -> io::Result<(usize, SocketAddr)> {
        let size = co_io_result(&self.io_data, self.is_coroutine)?;
        let addr = self
            .addr
            .get_socket_addr()
            .ok_or_else(|| io::Error::other("could not obtain remote address"))?;
        Ok((size, addr))
    }
}

impl EventSource for UdpRecvFrom<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let _g = self.can_drop.delay_drop();
        submit_wait(
            &self.io_data,
            co,
            #[cfg(feature = "io_timeout")]
            self.timeout,
            |overlapped| unsafe {
                recv_from_overlapped(
                    self.socket.as_raw_socket(),
                    self.buf,
                    &mut self.addr,
                    overlapped,
                )
                .map(|_| ())
            },
        );
    }
}
