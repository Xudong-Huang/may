use std::io;
use std::net::SocketAddr;
use std::os::windows::io::AsRawSocket;
use std::sync::Arc;

use super::super::miow::{accept_complete, accept_overlapped, AcceptAddrsBuf};
use super::super::{add_socket, co_io_result, submit_wait, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use crate::net::{TcpListener, TcpStream};
use crate::sync::delay_drop::DelayDrop;
use windows_sys::Win32::Foundation::*;

pub struct TcpListenerAccept<'a> {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    io_data: Arc<EventData>,
    socket: &'a ::std::net::TcpListener,
    ret: Option<::std::net::TcpStream>,
    addr: AcceptAddrsBuf,
    pub(crate) is_coroutine: bool,
}

impl<'a> TcpListenerAccept<'a> {
    pub fn new(socket: &'a TcpListener) -> io::Result<Self> {
        use socket2::{Domain, Socket, Type};

        let local_addr = socket.local_addr()?;
        let stream = match local_addr {
            SocketAddr::V4(..) => Socket::new(Domain::IPV4, Type::STREAM, None)?,
            SocketAddr::V6(..) => Socket::new(Domain::IPV6, Type::STREAM, None)?,
        };
        let stream = stream.into();

        Ok(TcpListenerAccept {
            io_data: Arc::new(EventData::new(socket.as_raw_socket() as HANDLE)),
            socket: socket.inner(),
            ret: Some(stream),
            addr: AcceptAddrsBuf::new(),
            can_drop: DelayDrop::new(),
            is_coroutine: is_coroutine(),
        })
    }

    // Takes `&mut self` rather than `self`: moving the waiter would move its
    // address-based `DelayDrop`, so a concurrent `subscribe` would reset the
    // old copy while the moved copy spins forever in `DelayDrop::wait`.
    pub fn done(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        co_io_result(&self.io_data, self.is_coroutine)?;
        let socket = &self.socket;
        let ss = self.ret.take().expect("accept waiter already finished");
        let s = accept_complete(socket.as_raw_socket(), &ss).and_then(|_| {
            ss.set_nonblocking(true)?;
            add_socket(&ss).map(|io| TcpStream::from_stream(ss, io))
        })?;

        let addr = self.addr.parse(self.socket).and_then(|a| {
            a.remote()
                .ok_or_else(|| io::Error::other("could not obtain remote address"))
        })?;

        Ok((s, addr))
    }
}

impl EventSource for TcpListenerAccept<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let _g = self.can_drop.delay_drop();
        // accept waits have no timeout
        submit_wait(
            &self.io_data,
            co,
            #[cfg(feature = "io_timeout")]
            None,
            |overlapped| unsafe {
                accept_overlapped(
                    self.socket.as_raw_socket(),
                    self.ret.as_ref().expect("accept waiter already finished"),
                    &mut self.addr,
                    overlapped,
                )
                .map(|_| ())
            },
        );
    }
}
