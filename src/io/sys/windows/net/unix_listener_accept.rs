use std::io;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;

use super::super::miow::{accept_complete_raw, accept_overlapped_raw, AcceptAddrsBuf};
use super::super::{add_socket, co_io_result, EventData};
#[cfg(feature = "io_cancel")]
use crate::coroutine_impl::co_cancel_data;
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
#[cfg(feature = "io_cancel")]
use crate::io::cancel::CancelIoData;
use crate::os::windows::net::{SocketAddr, UnixListener, UnixStream};
use crate::scheduler::get_scheduler;
use crate::sync::delay_drop::DelayDrop;
use socket2::{Domain, Socket, Type};
use windows_sys::Win32::Foundation::*;

pub struct UnixListenerAccept<'a> {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    io_data: Arc<EventData>,
    socket: &'a UnixListener,
    ret: Option<Socket>,
    addr: AcceptAddrsBuf,
    pub(crate) is_coroutine: bool,
}

impl<'a> UnixListenerAccept<'a> {
    pub fn new(socket: &'a UnixListener) -> io::Result<Self> {
        let stream = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        Ok(UnixListenerAccept {
            io_data: Arc::new(EventData::new(socket.as_raw_socket() as HANDLE)),
            socket,
            ret: Some(stream),
            addr: AcceptAddrsBuf::new(),
            can_drop: DelayDrop::new(),
            is_coroutine: is_coroutine(),
        })
    }

    // Takes `&mut self` rather than `self`: moving the waiter would move its
    // address-based `DelayDrop`, so a concurrent `subscribe` would reset the
    // old copy while the moved copy spins forever in `DelayDrop::wait`.
    pub fn done(&mut self) -> io::Result<(UnixStream, SocketAddr)> {
        co_io_result(&self.io_data, self.is_coroutine)?;
        let accept_socket = self.ret.take().expect("accept waiter already finished");
        accept_complete_raw(self.socket.as_raw_socket(), accept_socket.as_raw_socket())?;
        accept_socket.set_nonblocking(true)?;
        let io = add_socket(&accept_socket)?;
        let stream = UnixStream::from_socket(accept_socket, io);
        let addr = stream.peer_addr()?;
        Ok((stream, addr))
    }
}

impl EventSource for UnixListenerAccept<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let _g = self.can_drop.delay_drop();
        let s = get_scheduler();
        #[cfg(feature = "io_cancel")]
        let cancel = co_cancel_data(&co);
        // we don't need to register the timeout here,
        // prepare the co first
        self.io_data.co.store(co);

        // call the overlapped accept API
        co_try!(s, self.io_data.co.take().expect("can't get co"), unsafe {
            accept_overlapped_raw(
                self.socket.as_raw_socket(),
                self.ret
                    .as_ref()
                    .expect("accept waiter already finished")
                    .as_raw_socket(),
                &mut self.addr,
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
