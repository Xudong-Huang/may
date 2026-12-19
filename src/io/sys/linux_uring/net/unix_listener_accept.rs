use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::io::FromRawFd;
use std::os::unix::net::{self, SocketAddr};
use std::sync::Arc;

use io_uring::{opcode, types};

use super::super::event::{co_io_result, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use crate::io::{AsIoData, CoIo};
use crate::os::unix::net::{UnixListener, UnixStream};
use crate::scheduler::get_scheduler;
use crate::sync::delay_drop::DelayDrop;

pub struct UnixListenerAccept<'a> {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    event_data: Arc<EventData>,
    socket: &'a net::UnixListener,
    pub(crate) is_coroutine: bool,
}

impl<'a> UnixListenerAccept<'a> {
    pub fn new(socket: &'a UnixListener) -> io::Result<Self> {
        Ok(UnixListenerAccept {
            event_data: socket.0.as_io_data().new_request(),
            socket: socket.0.inner(),
            can_drop: DelayDrop::new(),
            is_coroutine: is_coroutine(),
        })
    }

    // Takes `&self` rather than `self`: moving the waiter would move its
    // address-based `DelayDrop`, so a concurrent `subscribe` would reset the
    // old copy while the moved copy spins forever in `DelayDrop::wait`.
    pub fn done(&self) -> io::Result<(UnixStream, SocketAddr)> {
        let fd = co_io_result(&self.event_data, self.is_coroutine)? as libc::c_int;
        // Accept returns the new socket; SOCK_NONBLOCK | SOCK_CLOEXEC were
        // passed with the Accept SQE.
        let stream = unsafe { net::UnixStream::from_raw_fd(fd) };
        let addr = stream.peer_addr()?;
        let io = super::super::add_socket(&stream)?;
        Ok((UnixStream::from_coio(CoIo::from_raw(stream, io)), addr))
    }
}

impl EventSource for UnixListenerAccept<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let s = get_scheduler();
        let _g = self.can_drop.delay_drop();

        let no_addr: *mut libc::sockaddr = std::ptr::null_mut();
        let no_len: *mut libc::socklen_t = std::ptr::null_mut();
        let entry = opcode::Accept::new(types::Fd(self.socket.as_raw_fd()), no_addr, no_len)
            .flags(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC)
            .build();

        submit_wait!(s, &self.event_data, co, entry);
    }
}
