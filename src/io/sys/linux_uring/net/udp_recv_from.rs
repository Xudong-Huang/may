use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use io_uring::{opcode, types};

use super::super::event::{co_io_result, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use crate::io::AsIoData;
use crate::net::UdpSocket;
use crate::scheduler::get_scheduler;
use crate::sync::delay_drop::DelayDrop;

pub struct UdpRecvFrom<'a> {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    event_data: Arc<EventData>,
    _buf: &'a mut [u8],
    _socket: &'a std::net::UdpSocket,
    name: libc::sockaddr_storage,
    iov: libc::iovec,
    msg: libc::msghdr,
    #[cfg(feature = "io_timeout")]
    timeout: Option<Duration>,
    pub(crate) is_coroutine: bool,
}

impl<'a> UdpRecvFrom<'a> {
    pub fn new(socket: &'a UdpSocket, buf: &'a mut [u8]) -> Self {
        let iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        };

        UdpRecvFrom {
            event_data: socket.as_io_data().new_request(),
            _buf: buf,
            _socket: socket.inner(),
            name: unsafe { std::mem::zeroed() },
            iov,
            msg: unsafe { std::mem::zeroed() },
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
        let n = co_io_result(&self.event_data, self.is_coroutine)?;
        let addr = super::socket_addr_from_raw(&self.name, self.msg.msg_namelen)?;
        Ok((n, addr))
    }
}

impl EventSource for UdpRecvFrom<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let s = get_scheduler();
        let _g = self.can_drop.delay_drop();

        #[cfg(feature = "io_timeout")]
        if let Some(dur) = self.timeout {
            s.get_selector().add_io_timer(&self.event_data, dur);
        }

        // The msghdr must point at this frame's name/iov storage and stay
        // valid until the CQE; fill the pointers in `subscribe`, not `new`,
        // because the adapter value may still be moved before this call.
        self.msg.msg_name = &mut self.name as *mut libc::sockaddr_storage as *mut libc::c_void;
        self.msg.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        self.msg.msg_iov = &mut self.iov;
        self.msg.msg_iovlen = 1;
        let entry = opcode::RecvMsg::new(
            types::Fd(self.event_data.fd()),
            &mut self.msg as *mut libc::msghdr,
        )
        .build();

        submit_wait!(s, &self.event_data, co, entry);
    }
}
