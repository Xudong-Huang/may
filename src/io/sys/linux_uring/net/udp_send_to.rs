use std::io;
use std::net::ToSocketAddrs;
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use io_uring::{opcode, types};
use socket2::SockAddr;

use super::super::event::{co_io_result, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use crate::io::AsIoData;
use crate::net::UdpSocket;
use crate::scheduler::get_scheduler;

pub struct UdpSendTo<'a> {
    event_data: Arc<EventData>,
    _buf: &'a [u8],
    addr: SockAddr,
    iov: libc::iovec,
    msg: libc::msghdr,
    #[cfg(feature = "io_timeout")]
    timeout: Option<Duration>,
    pub(crate) is_coroutine: bool,
}

impl<'a> UdpSendTo<'a> {
    pub fn new<A: ToSocketAddrs>(
        socket: &'a UdpSocket,
        buf: &'a [u8],
        addr: A,
    ) -> io::Result<Self> {
        let addr = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::other("no socket addresses resolved"))?;

        Ok(UdpSendTo {
            event_data: socket.as_io_data().new_request(),
            _buf: buf,
            addr: addr.into(),
            iov: libc::iovec {
                iov_base: buf.as_ptr() as *mut libc::c_void,
                iov_len: buf.len(),
            },
            msg: unsafe { std::mem::zeroed() },
            #[cfg(feature = "io_timeout")]
            timeout: socket.write_timeout().unwrap(),
            is_coroutine: is_coroutine(),
        })
    }

    pub fn done(self) -> io::Result<usize> {
        co_io_result(&self.event_data, self.is_coroutine)
    }
}

impl EventSource for UdpSendTo<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let s = get_scheduler();

        #[cfg(feature = "io_timeout")]
        if let Some(dur) = self.timeout {
            s.get_selector().add_io_timer(&self.event_data, dur);
        }

        self.msg.msg_name = self.addr.as_ptr() as *mut libc::c_void;
        self.msg.msg_namelen = self.addr.len();
        self.msg.msg_iov = &mut self.iov as *mut libc::iovec;
        self.msg.msg_iovlen = 1;
        let entry = opcode::SendMsg::new(
            types::Fd(self.event_data.fd()),
            &self.msg as *const libc::msghdr,
        )
        .build();

        submit_wait!(s, &self.event_data, co, entry);
    }
}
