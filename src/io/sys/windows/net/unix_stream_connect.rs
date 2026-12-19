use std::io;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;

use super::super::miow::{connect_complete, connect_unix_overlapped};
use super::super::{add_socket, co_io_result, submit_wait, EventData, IoData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use crate::os::windows::net::{SocketAddr, UnixStream};
use crate::sync::delay_drop::DelayDrop;
use socket2::{Domain, SockAddr, SockAddrStorage, Socket, Type};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Networking::WinSock::{AF_UNIX, SOCKADDR_UN};

/// An address used to bind a socket without naming it on the filesystem.
///
/// `ConnectEx` requires the socket to be bound before the connect request is
/// submitted, while a plain Unix `connect` leaves an unbound client socket
/// unnamed automatically.
fn unnamed_sock_addr() -> SockAddr {
    let mut storage = SockAddrStorage::zeroed();
    // SAFETY: `SOCKADDR_UN` fits in `SockAddrStorage` and the address family
    // is the only field needed for an unnamed Unix address.
    unsafe {
        storage.view_as::<SOCKADDR_UN>().sun_family = AF_UNIX;
        SockAddr::new(storage, std::mem::offset_of!(SOCKADDR_UN, sun_path) as _)
    }
}

pub struct UnixStreamConnect {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    io_data: Arc<EventData>,
    stream: Option<Socket>,
    addr: SockAddr,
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
            addr: addr.to_sock_addr(),
            stream: Some(socket),
            can_drop: DelayDrop::new(),
            is_coroutine: is_coroutine(),
        })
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
        let stream = self
            .stream
            .as_ref()
            .expect("connect waiter already finished");
        submit_wait(
            &self.io_data,
            co,
            #[cfg(feature = "io_timeout")]
            None,
            |overlapped| unsafe {
                connect_unix_overlapped(stream.as_raw_socket(), &self.addr, overlapped).map(|_| ())
            },
        );
    }
}
