use std::io;
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use io_uring::{opcode, types};

use super::super::event::{co_io_result, EventData};
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
use crate::io::AsIoData;
use crate::scheduler::get_scheduler;
use crate::sync::delay_drop::DelayDrop;

/// Test-only hook called after a read request has been submitted, before the
/// subscribe guard is released. Used to hold the submitting worker open while
/// another worker resumes the coroutine for the concurrent-resume race test.
#[cfg(test)]
type AfterSubmitHook = Box<dyn FnOnce(usize) + Send>;

#[cfg(test)]
pub(crate) static AFTER_SUBMIT_HOOK: std::sync::Mutex<Option<AfterSubmitHook>> =
    std::sync::Mutex::new(None);

pub struct SocketRead<'a> {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    event_data: Arc<EventData>,
    buf: &'a mut [u8],
    #[cfg(feature = "io_timeout")]
    timeout: Option<Duration>,
    pub(crate) is_coroutine: bool,
}

impl<'a> SocketRead<'a> {
    pub fn new<T: AsIoData>(
        s: &'a T,
        buf: &'a mut [u8],
        #[cfg(feature = "io_timeout")] timeout: Option<Duration>,
    ) -> Self {
        SocketRead {
            event_data: s.as_io_data().new_request(),
            buf,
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
        co_io_result(&self.event_data, self.is_coroutine)
    }
}

impl EventSource for SocketRead<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let s = get_scheduler();
        let _g = self.can_drop.delay_drop();

        // The timer is armed before submission so a zero-duration timeout
        // cannot be lost; `Selector::submit` completes the cancellation after
        // the SQE is live if the timer fired first.
        #[cfg(feature = "io_timeout")]
        if let Some(dur) = self.timeout {
            s.get_selector().add_io_timer(&self.event_data, dur);
        }

        // `offset(-1)` means "use the current file position", which is the
        // `read(2)` behaviour CoIo relies on; sockets and pipes accept it too.
        let entry = opcode::Read::new(
            types::Fd(self.event_data.fd()),
            self.buf.as_mut_ptr(),
            self.buf.len() as u32,
        )
        .offset(u64::MAX)
        .build();

        submit_wait!(s, &self.event_data, co, entry);

        #[cfg(test)]
        {
            // Keep the `DelayDrop` guard alive while another worker resumes
            // the coroutine, to exercise the concurrent-resume wait path.
            let hook = AFTER_SUBMIT_HOOK
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(hook) = hook {
                hook(&self.can_drop as *const _ as usize);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::CoIo;
    use crate::scheduler::get_scheduler;
    use crate::sync::delay_drop::test_probe;
    use crate::yield_now::yield_with_io;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Regression test for the concurrent-resume race.
    ///
    /// Force a request onto another worker's ring shard so its completion is
    /// handled concurrently with `subscribe`; the resumed coroutine must wait
    /// in `DelayDrop::wait` for the guard on the waiter's original address.
    #[test]
    fn concurrent_resume_waits_for_subscribe_guard() {
        if crate::io::Selector::new(1).is_err() {
            eprintln!("skipping concurrent resume test: io_uring ring unavailable");
            return;
        }
        let workers = get_scheduler().workers;
        if workers < 2 {
            eprintln!("skipping concurrent resume test: need at least 2 workers");
            return;
        }

        let (sock, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"test").unwrap();

        test_probe::WATCH_ADDR.store(0, Ordering::Release);
        test_probe::WAIT_OBSERVED.store(0, Ordering::Release);

        let (addr_tx, addr_rx) = mpsc::channel::<usize>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let hook: AfterSubmitHook = Box::new(move |addr: usize| {
            test_probe::WATCH_ADDR.store(addr, Ordering::Release);
            let _ = addr_tx.send(addr);
            let _ = release_rx.recv();
        });
        *AFTER_SUBMIT_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);

        let (result_tx, result_rx) = mpsc::channel();
        // Run `subscribe` on a dedicated thread instead of a scheduler worker.
        // `Builder::id` is only a placement hint: with work stealing the
        // coroutine can end up on the shard worker, where the blocking hook
        // would keep that worker from processing the completion. `spawn_local`
        // runs the first resume (and therefore `subscribe`) on this thread and
        // leaves the coroutine suspended for the shard worker to resume on
        // completion.
        let submitter = std::thread::spawn(move || {
            let handle = unsafe {
                crate::coroutine::Builder::new().spawn_local(move || {
                    let io = CoIo::new(sock).unwrap();
                    let mut buf = [0u8; 4];
                    let res = {
                        let mut reader = SocketRead::new(
                            &io,
                            &mut buf,
                            #[cfg(feature = "io_timeout")]
                            None,
                        );
                        // Put the request on worker 1's ring so the shard
                        // owner is not the thread running `subscribe`.
                        Arc::get_mut(&mut reader.event_data)
                            .expect("unique request")
                            .shard = 1;
                        yield_with_io(&reader, reader.is_coroutine);
                        reader.done()
                    };
                    let _ = result_tx.send(res.map(|n| (n, buf)));
                })
            }
            .unwrap();
            handle.join().unwrap();
        });

        let addr = addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("subscribe did not reach the post-submit hook");

        // Wait until the shard worker resumes the coroutine and reaches
        // `DelayDrop::wait` while the subscribe guard is still active.
        let deadline = Instant::now() + Duration::from_secs(5);
        while test_probe::WAIT_OBSERVED.load(Ordering::Acquire) != addr && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        let observed = test_probe::WAIT_OBSERVED.load(Ordering::Acquire);

        // Release the submitting thread so its guard can drop.
        let _ = release_tx.send(());
        test_probe::WATCH_ADDR.store(0, Ordering::Release);
        assert_eq!(
            observed, addr,
            "resumed waiter did not wait on the original DelayDrop address"
        );

        let res = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("read did not finish after the subscribe guard was released");
        let (n, buf) = res.unwrap();
        assert_eq!(n, 4);
        assert_eq!(&buf[..n], b"test");
        test_probe::WAIT_OBSERVED.store(0, Ordering::Release);
        submitter.join().unwrap();
        drop(peer);
    }
}
