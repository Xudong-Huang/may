use std::io;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;

use super::super::miow::{connect_complete, connect_unix_overlapped};
use super::super::{add_socket, co_io_result, EventData, IoData};
#[cfg(feature = "io_cancel")]
use crate::coroutine_impl::co_cancel_data;
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
#[cfg(feature = "io_cancel")]
use crate::io::cancel::CancelIoData;
use crate::os::windows::net::{unnamed_sock_addr, SocketAddr, UnixStream};
use crate::scheduler::get_scheduler;
use crate::sync::delay_drop::DelayDrop;
use socket2::{Domain, Socket, Type};
use windows_sys::Win32::Foundation::*;

pub struct UnixStreamConnect {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    io_data: Arc<EventData>,
    stream: Option<Socket>,
    addr: SocketAddr,
    pub(crate) is_coroutine: bool,
}

impl UnixStreamConnect {
    pub fn new(addr: &SocketAddr) -> io::Result<Self> {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        // `ConnectEx` requires the socket to be bound before the request is
        // submitted. Plain `connect` leaves an unbound Unix client unnamed, so
        // bind to an unnamed address to get the same result.
        socket.bind(&unnamed_sock_addr())?;
        socket.set_nonblocking(true)?;
        add_socket(&socket).map(|_io| UnixStreamConnect {
            io_data: Arc::new(EventData::new(socket.as_raw_socket() as HANDLE)),
            addr: *addr,
            stream: Some(socket),
            can_drop: DelayDrop::new(),
            is_coroutine: is_coroutine(),
        })
    }

    /// The Windows backend submits `ConnectEx`; it must not call `connect`
    /// first.
    #[inline]
    pub fn check_connected(&mut self) -> io::Result<bool> {
        Ok(false)
    }

    // Takes `&mut self` rather than `self`: moving the waiter would move its
    // address-based `DelayDrop`, so a concurrent `subscribe` would reset the
    // old copy while the moved copy spins forever in `DelayDrop::wait`.
    pub fn done(&mut self) -> io::Result<UnixStream> {
        co_io_result(&self.io_data, self.is_coroutine)?;
        let stream = self.stream.take().expect("connect waiter already finished");
        connect_complete(stream.as_raw_socket())?;
        Ok(UnixStream::from_socket(stream, IoData))
    }
}

impl EventSource for UnixStreamConnect {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let _g = self.can_drop.delay_drop();
        let s = get_scheduler();
        #[cfg(feature = "io_cancel")]
        let cancel = co_cancel_data(&co);
        self.io_data.co.store(co);

        let stream = self
            .stream
            .as_ref()
            .expect("connect waiter already finished");
        co_try!(s, self.io_data.co.take().expect("can't get co"), unsafe {
            connect_unix_overlapped(
                stream.as_raw_socket(),
                &self.addr.addr as *const _,
                self.addr.len,
                self.io_data.get_overlapped(),
            )
        });

        #[cfg(feature = "io_cancel")]
        {
            // register the cancel io data
            cancel.set_io(CancelIoData::new(&self.io_data));
            // re-check the cancel status
            if cancel.is_canceled() {
                cancel.cancel();
            }
        }
    }
}
