use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::sync::Arc;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use super::super::miow::pipe_read_overlapped;
use super::super::{co_io_result, EventData};
#[cfg(feature = "io_cancel")]
use crate::coroutine_impl::co_cancel_data;
use crate::coroutine_impl::{is_coroutine, CoroutineImpl, EventSource};
#[cfg(feature = "io_cancel")]
use crate::io::cancel::CancelIoData;
use crate::scheduler::get_scheduler;
use crate::sync::delay_drop::DelayDrop;
use windows_sys::Win32::Foundation::*;

/// Test-only hook called after a read request has been submitted, before the
/// subscribe guard is released. Used to hold the submitting worker open while
/// another worker resumes the coroutine for the concurrent-resume race test.
#[cfg(test)]
type AfterSubmitHook = Box<dyn FnOnce(usize) + Send>;

#[cfg(test)]
pub(crate) static AFTER_SUBMIT_HOOK: std::sync::Mutex<Option<AfterSubmitHook>> =
    std::sync::Mutex::new(None);

pub struct PipeRead<'a> {
    // Must be dropped first: it waits for a possibly still-running subscribe
    // before the other fields it accesses are torn down.
    can_drop: DelayDrop,
    io_data: Arc<EventData>,
    buf: &'a mut [u8],
    pipe: RawHandle,
    offset: u64,
    #[cfg(feature = "io_timeout")]
    timeout: Option<Duration>,
    pub(crate) is_coroutine: bool,
}

impl<'a> PipeRead<'a> {
    pub fn new<T: AsRawHandle>(
        s: &T,
        buf: &'a mut [u8],
        offset: u64,
        #[cfg(feature = "io_timeout")] timeout: Option<Duration>,
    ) -> Self {
        let pipe = s.as_raw_handle();
        PipeRead {
            io_data: Arc::new(EventData::new(pipe)),
            buf,
            pipe,
            offset,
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
        match co_io_result(&self.io_data, self.is_coroutine) {
            // we should treat the broken pipe as read to end
            Err(ref e) if Some(ERROR_BROKEN_PIPE as i32) == e.raw_os_error() => Ok(0),
            // reaching the end of a regular file is not an error either
            Err(ref e) if Some(ERROR_HANDLE_EOF as i32) == e.raw_os_error() => Ok(0),
            ret => ret,
        }
    }
}

impl EventSource for PipeRead<'_> {
    fn subscribe(&mut self, co: CoroutineImpl) {
        let s = get_scheduler();
        #[cfg(feature = "io_cancel")]
        let cancel = co_cancel_data(&co);
        let _g = self.can_drop.delay_drop();
        // prepare the timer before the API: if it fires while the request is
        // still being submitted it is completed by `cancel_if_timed_out`
        #[cfg(feature = "io_timeout")]
        if let Some(dur) = self.timeout {
            s.get_selector().add_io_timer(&self.io_data, dur);
        }
        // prepare the co first
        self.io_data.co.store(co);

        // call the overlapped read API
        co_try!(s, self.io_data.co.take().expect("can't get co"), unsafe {
            pipe_read_overlapped(
                self.pipe,
                self.buf,
                self.io_data.get_overlapped(),
                self.offset,
            )
        });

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

        // a timer that fired while the request was being submitted could not
        // cancel it yet, finish the cancellation now that it is pending; the
        // `can_drop` guard keeps this frame alive until `subscribe` returns
        #[cfg(feature = "io_timeout")]
        self.io_data.cancel_if_timed_out();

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::CoIo;
    use crate::scheduler::get_scheduler;
    use crate::sync::delay_drop::test_probe;
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

    /// Regression test for the concurrent-resume race.
    ///
    /// An IOCP completion is handled by the handle's shard worker, which may
    /// resume the coroutine while the submitting worker is still inside
    /// `subscribe`. The resumed coroutine must wait in `DelayDrop::wait` for
    /// the guard on the waiter's original address, not on a moved copy.
    #[test]
    fn concurrent_resume_waits_for_subscribe_guard() {
        let workers = get_scheduler().workers;
        if workers < 2 {
            eprintln!("skipping concurrent resume test: need at least 2 workers");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("race.bin");
        std::fs::write(&path, b"test").unwrap();

        // Pick a file handle whose IOCP shard is not worker 0, so the
        // completion is processed by a different worker than the one that
        // runs `subscribe`.
        let mut chosen = None;
        for _ in 0..16 {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OVERLAPPED)
                .open(&path)
                .unwrap();
            let raw = file.as_raw_handle() as usize;
            if !(raw >> 2).is_multiple_of(workers) {
                chosen = Some(file);
                break;
            }
        }
        let file = chosen.expect("could not get a file handle on a non-zero shard");

        test_probe::WATCH_ADDR.store(0, Ordering::Release);
        test_probe::WAIT_OBSERVED.store(0, Ordering::Release);

        let (addr_tx, addr_rx) = mpsc::channel::<usize>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let hook: Box<dyn FnOnce(usize) + Send> = Box::new(move |addr: usize| {
            test_probe::WATCH_ADDR.store(addr, Ordering::Release);
            addr_tx.send(addr).unwrap();
            let _ = release_rx.recv();
        });
        *AFTER_SUBMIT_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);

        let (result_tx, result_rx) = mpsc::channel();
        let handle = unsafe {
            crate::coroutine::Builder::new().id(0).spawn(move || {
                let mut io = CoIo::new(file).unwrap();
                let mut buf = [0u8; 4];
                let res = io.read(&mut buf).map(|n| (n, buf));
                let _ = result_tx.send(res);
            })
        }
        .unwrap();

        let addr = addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("subscribe did not reach the post-submit hook");

        // Wait until the completion worker resumes the coroutine and reaches
        // `DelayDrop::wait` while the subscribe guard is still active.
        let deadline = Instant::now() + Duration::from_secs(5);
        while test_probe::WAIT_OBSERVED.load(Ordering::Acquire) != addr && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        let observed = test_probe::WAIT_OBSERVED.load(Ordering::Acquire);

        // Release the submitting worker so its guard can drop.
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
        handle.join().unwrap();
    }
}
