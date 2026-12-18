//! # Generic Wrapper for IO object
//! `CoIo` is a generic wrapper type that can be used in coroutine
//! context with non blocking operations
//!

use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, IntoRawHandle, RawHandle};
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use self::io_impl::co_io_err::Error;
use super::miow::check_overlapped;
use super::pipe::{PipeRead, PipeWrite};
use crate::io as io_impl;
#[cfg(feature = "io_timeout")]
use crate::sync::atomic_dur::AtomicDuration;
use crate::yield_now::yield_with_io;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileType, SetFilePointerEx, FILE_BEGIN, FILE_CURRENT, FILE_TYPE_DISK,
};

/// Query the current file position if `handle` refers to a disk file.
///
/// Pipes, consoles and sockets have no byte offset and ignore the
/// `Offset`/`OffsetHigh` members of `OVERLAPPED`, so `None` is returned for
/// them. A disk file handle that was not opened with `FILE_FLAG_OVERLAPPED`
/// is rejected with [`io::ErrorKind::InvalidInput`]. Overlapped reads and
/// writes on a disk handle use the offset in `OVERLAPPED` instead of the
/// handle's file pointer and do not advance the file pointer, so [`CoIo`]
/// tracks the position itself.
fn query_file_offset(handle: RawHandle) -> io::Result<Option<u64>> {
    // SAFETY: `handle` is an open handle owned by the caller.
    if unsafe { GetFileType(handle as HANDLE) } != FILE_TYPE_DISK {
        return Ok(None);
    }
    check_overlapped(handle)?;
    let mut pos: i64 = 0;
    // A zero-distance move from FILE_CURRENT only queries the file pointer.
    // SAFETY: `handle` is valid and `pos` is a valid out pointer.
    if unsafe { SetFilePointerEx(handle as HANDLE, 0, &mut pos, FILE_CURRENT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    match u64::try_from(pos) {
        Ok(pos) => Ok(Some(pos)),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "negative file offset",
        )),
    }
}

/// Generic wrapper for any type that can be converted to raw `fd/HANDLE`
/// this type can be used in coroutine context without blocking the thread
///
/// On Windows `Read`/`Write` go through `ReadFile`/`WriteFile`, which do not
/// work on socket handles. Use the [`crate::net`] types for sockets; this
/// wrapper is for files and pipes.
///
/// A regular file handle must be opened with `FILE_FLAG_OVERLAPPED` (for
/// example with [`std::os::windows::fs::OpenOptionsExt::custom_flags`]) so it
/// can be registered with the I/O completion port; [`CoIo::new`] rejects a
/// disk handle opened without it with [`io::ErrorKind::InvalidInput`]. `CoIo`
/// keeps track of the file offset for disk handles and fills it into each
/// request; the offset of pipes is ignored by the system.
#[derive(Debug)]
pub struct CoIo<T: AsRawHandle> {
    inner: T,
    io: io_impl::IoData,
    /// Current sequential offset of a disk file handle, `None` for pipes and
    /// other handles without a byte offset.
    file_offset: Option<u64>,
    #[cfg(feature = "io_timeout")]
    read_timeout: AtomicDuration,
    #[cfg(feature = "io_timeout")]
    write_timeout: AtomicDuration,
}

impl<T: AsRawHandle> AsRawHandle for CoIo<T> {
    fn as_raw_handle(&self) -> RawHandle {
        self.inner.as_raw_handle()
    }
}

impl<T: AsRawHandle + IntoRawHandle> IntoRawHandle for CoIo<T> {
    fn into_raw_handle(self) -> RawHandle {
        self.inner.into_raw_handle()
    }
}

impl<T: AsRawHandle> CoIo<T> {
    /// create `CoIo` instance from `T`
    pub fn new(io: T) -> Result<Self, Error<T>> {
        use std::os::windows::io::{AsRawSocket, RawSocket};
        struct CoHandle(RawHandle);
        impl AsRawSocket for CoHandle {
            fn as_raw_socket(&self) -> RawSocket {
                self.0 as RawSocket
            }
        }

        let raw_handle = io.as_raw_handle();
        let file_offset = match query_file_offset(raw_handle) {
            Ok(offset) => offset,
            Err(e) => return Err(Error::new(e, io)),
        };
        let handle = CoHandle(raw_handle);
        match io_impl::add_socket(&handle) {
            Ok(io_data) => Ok(CoIo {
                inner: io,
                io: io_data,
                file_offset,
                #[cfg(feature = "io_timeout")]
                read_timeout: AtomicDuration::new(None),
                #[cfg(feature = "io_timeout")]
                write_timeout: AtomicDuration::new(None),
            }),
            Err(e) => Err(Error::new(e, io)),
        }
    }

    // /// reset internal io data
    // pub(crate) fn io_reset(&self) {
    //     self.io.reset()
    // }

    /// get inner ref
    #[inline]
    pub fn inner(&self) -> &T {
        &self.inner
    }

    /// get inner mut ref
    #[inline]
    pub fn inner_mut(&mut self) -> &T {
        &mut self.inner
    }

    /// convert back to original type
    pub fn into_inner(self) -> T {
        // Overlapped operations used the offset in OVERLAPPED and left the
        // handle's file pointer untouched; move it to the position `CoIo`
        // reached before handing the handle back.
        if let Some(pos) = self.file_offset {
            if let Ok(dist) = i64::try_from(pos) {
                // SAFETY: `self.inner` owns a valid handle and the pointer
                // argument may be null when only setting the position.
                unsafe {
                    SetFilePointerEx(
                        self.inner.as_raw_handle() as HANDLE,
                        dist,
                        std::ptr::null_mut(),
                        FILE_BEGIN,
                    );
                }
            }
        }
        self.inner
    }

    /// get read timeout
    #[cfg(feature = "io_timeout")]
    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.read_timeout.get())
    }

    /// get write timeout
    #[cfg(feature = "io_timeout")]
    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.write_timeout.get())
    }

    /// set read timeout
    #[cfg(feature = "io_timeout")]
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.read_timeout.store(dur);
        Ok(())
    }

    /// set write timeout
    #[cfg(feature = "io_timeout")]
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.write_timeout.store(dur);
        Ok(())
    }
}

impl<T: AsRawHandle + Read> Read for CoIo<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.io.reset();
        let offset = self.file_offset.unwrap_or(0);
        let reader = PipeRead::new(
            self,
            buf,
            offset,
            #[cfg(feature = "io_timeout")]
            self.read_timeout.get(),
        );
        yield_with_io(&reader, reader.is_coroutine);
        let n = reader.done()?;
        if let Some(pos) = self.file_offset.as_mut() {
            *pos += n as u64;
        }
        Ok(n)
    }
}

impl<T: AsRawHandle + Write> Write for CoIo<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.io.reset();
        let offset = self.file_offset.unwrap_or(0);
        let writer = PipeWrite::new(
            self,
            buf,
            offset,
            #[cfg(feature = "io_timeout")]
            self.write_timeout.get(),
        );
        yield_with_io(&writer, writer.is_coroutine);
        let n = writer.done()?;
        if let Some(pos) = self.file_offset.as_mut() {
            *pos += n as u64;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// impl<'a, T: AsRawHandle + Read> Read for &'a CoIo<T> {
//     fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
//         let s = unsafe { &mut *(*self as *const _ as *mut _) };
//         CoIo::<T>::read(s, buf)
//     }
// }

// impl<'a, T: AsRawHandle + Write> Write for &'a CoIo<T> {
//     fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
//         let s = unsafe { &mut *(*self as *const _ as *mut _) };
//         CoIo::<T>::write(s, buf)
//     }

//     fn flush(&mut self) -> io::Result<()> {
//         let s = unsafe { &mut *(*self as *const _ as *mut _) };
//         CoIo::<T>::flush(s)
//     }
// }

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(dead_code)]
    fn compile_co_io() {
        #[derive(Debug)]
        struct Hd;

        impl AsRawHandle for Hd {
            fn as_raw_handle(&self) -> RawHandle {
                // this is a fake handle, can't run!
                0 as _
            }
        }

        impl Read for Hd {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Ok(0)
            }
        }

        let a = Hd;
        let mut io = CoIo::new(a).unwrap();
        let mut buf = [0u8; 100];
        io.read_exact(&mut buf).unwrap();
    }
}
