//! Windows-specific networking functionality
//!
//! Provides Unix domain socket support on Windows, mirroring
//! `std::os::windows::net`.
//!
//! Windows only supports stream Unix domain sockets with pathname addresses:
//! there is no `UnixDatagram`, no `pair()`, and abstract namespace addresses
//! are not supported. It requires Windows 10 version 1803 (build 17063) or
//! later.
//!
//! Each io object belongs to one coroutine. Do not share one across threads or
//! coroutines and wait on it concurrently; see [`crate::io`] for details.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::mem;
use std::net::Shutdown;
use std::os::windows::io::{AsRawSocket, FromRawSocket, IntoRawSocket, RawSocket};
use std::path::Path;
use std::ptr;
#[cfg(feature = "io_timeout")]
use std::time::Duration;

use socket2::{Domain, SockAddr, SockAddrStorage, Socket, Type};
use windows_sys::Win32::Networking::WinSock::{AF_UNIX, SOCKADDR_UN};

use crate::io as io_impl;
use crate::io::split_io::{SplitIo, SplitReader, SplitWriter};
use crate::io::sys::net as net_impl;
#[cfg(feature = "io_timeout")]
use crate::sync::atomic_dur::AtomicDuration;
use crate::yield_now::yield_with_io;

/// Offset of `sun_path` in `SOCKADDR_UN`, the size of the address family field.
const SUN_PATH_OFFSET: usize = mem::offset_of!(SOCKADDR_UN, sun_path);
/// Maximum length of a Unix domain socket path, including the trailing NUL.
const SUN_PATH_LEN: usize = mem::size_of::<SOCKADDR_UN>() - SUN_PATH_OFFSET;

fn invalid_input(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

// TODO: once `std::os::windows::net` is stable (Rust 1.102) and the crate MSRV
// allows it, use the std definitions of `SocketAddr`, `UnixStream`,
// `UnixListener`, and `Incoming` instead of the local types.
/// A Unix domain socket address on Windows.
///
/// Windows uses the same `sockaddr_un` layout as Unix, but only supports
/// pathname addresses.
#[derive(Clone, Copy)]
pub struct SocketAddr {
    pub(crate) addr: SOCKADDR_UN,
    pub(crate) len: u32,
}

impl fmt::Debug for SocketAddr {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.as_pathname() {
            Some(path) => write!(fmt, "{path:?} (pathname)"),
            None => write!(fmt, "(unnamed)"),
        }
    }
}

impl SocketAddr {
    /// Constructs a Unix domain socket address from the provided path.
    ///
    /// # Errors
    ///
    /// Returns an error if the path is not valid UTF-8, contains a NUL byte,
    /// or is longer than `SUN_LEN`.
    ///
    /// # Examples
    ///
    /// ```
    /// use may::os::windows::net::SocketAddr;
    /// use std::path::Path;
    ///
    /// let address = SocketAddr::from_pathname(r"C:\path\to\socket")?;
    /// assert_eq!(address.as_pathname(), Some(Path::new(r"C:\path\to\socket")));
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn from_pathname<P>(path: P) -> io::Result<SocketAddr>
    where
        P: AsRef<Path>,
    {
        let path = path.as_ref();
        let bytes = path
            .to_str()
            .ok_or_else(|| invalid_input("path must be valid UTF-8"))?
            .as_bytes();
        if bytes.len() >= SUN_PATH_LEN {
            return Err(invalid_input("path too long"));
        }
        if bytes.contains(&0) {
            return Err(invalid_input("path must not contain NUL bytes"));
        }

        let mut addr = SOCKADDR_UN {
            sun_family: AF_UNIX,
            ..Default::default()
        };
        // SAFETY: `bytes.len() < SUN_PATH_LEN` and `sun_path` is zeroed, so
        // the path is copied into the buffer and remains NUL terminated.
        unsafe {
            ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                addr.sun_path.as_mut_ptr().cast(),
                bytes.len(),
            );
        }
        let len = (SUN_PATH_OFFSET + bytes.len() + 1) as u32;
        Ok(SocketAddr { addr, len })
    }

    /// Returns the contents of this address if it is a pathname address.
    pub fn as_pathname(&self) -> Option<&Path> {
        self.path_bytes().map(|bytes| {
            // SAFETY: the path bytes came from a valid UTF-8 `str` (or an
            // equivalent NUL-terminated path returned by Windows), so they are
            // valid encoded bytes for an `OsStr`.
            let path = unsafe { OsStr::from_encoded_bytes_unchecked(bytes) };
            Path::new(path)
        })
    }

    /// Returns `true` if the address is unnamed.
    pub fn is_unnamed(&self) -> bool {
        self.path_bytes().is_none()
    }

    fn path_bytes(&self) -> Option<&[u8]> {
        let len = self.len as usize;
        if len <= SUN_PATH_OFFSET || len > mem::size_of::<SOCKADDR_UN>() {
            return None;
        }
        let avail = (len - SUN_PATH_OFFSET).min(SUN_PATH_LEN);
        // SAFETY: `sun_path` is initialized for at least `avail` bytes and
        // `avail <= SUN_PATH_LEN`; `u8` and `i8` have the same layout.
        let raw =
            unsafe { std::slice::from_raw_parts(self.addr.sun_path.as_ptr().cast::<u8>(), avail) };
        // Windows returns the full-sized zeroed `SOCKADDR_UN` for unnamed
        // addresses. Abstract namespace addresses are not supported on
        // Windows, so a leading NUL always means unnamed here.
        if raw.is_empty() || raw[0] == 0 {
            return None;
        }
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        Some(&raw[..end])
    }

    pub(crate) fn from_sock_addr(sa: &SockAddr) -> io::Result<SocketAddr> {
        if sa.family() != AF_UNIX {
            return Err(invalid_input("not a Unix domain socket address"));
        }
        let len = (sa.len() as usize).min(mem::size_of::<SOCKADDR_UN>());
        if len < SUN_PATH_OFFSET {
            return Err(invalid_input("invalid Unix domain socket address length"));
        }
        let mut addr = SOCKADDR_UN::default();
        // SAFETY: `sa` points to `len` initialized bytes of a `sockaddr_un`
        // and `addr` is zeroed and large enough for `len` bytes.
        unsafe {
            ptr::copy_nonoverlapping(
                sa.as_ptr().cast::<u8>(),
                (&mut addr as *mut SOCKADDR_UN).cast::<u8>(),
                len,
            );
        }
        Ok(SocketAddr {
            addr,
            len: len as u32,
        })
    }

    fn to_sock_addr(self) -> SockAddr {
        let mut storage = SockAddrStorage::zeroed();
        // SAFETY: `SOCKADDR_UN` fits in `SockAddrStorage` and all fields of
        // `addr` are initialized; `self.len` does not exceed its size.
        unsafe {
            *storage.view_as::<SOCKADDR_UN>() = self.addr;
            SockAddr::new(storage, self.len as _)
        }
    }
}

/// An address used to bind a socket without naming it on the filesystem.
///
/// `ConnectEx` requires the socket to be bound before the connect request is
/// submitted, while a plain Unix `connect` leaves an unbound client socket
/// unnamed automatically.
pub(crate) fn unnamed_sock_addr() -> SockAddr {
    let mut storage = SockAddrStorage::zeroed();
    // SAFETY: `SOCKADDR_UN` fits in `SockAddrStorage` and the address family
    // is the only field needed for an unnamed Unix address.
    unsafe {
        storage.view_as::<SOCKADDR_UN>().sun_family = AF_UNIX;
        SockAddr::new(storage, SUN_PATH_OFFSET as _)
    }
}

/// A Unix stream socket usable from both coroutines and OS threads.
///
/// I/O on a stream suspends only the calling coroutine while it waits for the
/// socket to become ready. As with other may io objects, a stream belongs to
/// one coroutine: do not share it across threads or coroutines for concurrent
/// waits.
pub struct UnixStream {
    _io: io_impl::IoData,
    sys: Socket,
    #[cfg(feature = "io_timeout")]
    read_timeout: AtomicDuration,
    #[cfg(feature = "io_timeout")]
    write_timeout: AtomicDuration,
}

impl fmt::Debug for UnixStream {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = fmt.debug_struct("UnixStream");
        builder.field("sock", &self.as_raw_socket());
        if let Ok(addr) = self.local_addr() {
            builder.field("local", &addr);
        }
        if let Ok(addr) = self.peer_addr() {
            builder.field("peer", &addr);
        }
        builder.finish()
    }
}

impl UnixStream {
    fn new(stream: Socket) -> io::Result<UnixStream> {
        stream.set_nonblocking(true)?;
        io_impl::add_socket(&stream).map(|io| UnixStream::from_socket(stream, io))
    }

    pub(crate) fn from_socket(stream: Socket, io: io_impl::IoData) -> UnixStream {
        UnixStream {
            _io: io,
            sys: stream,
            #[cfg(feature = "io_timeout")]
            read_timeout: AtomicDuration::new(None),
            #[cfg(feature = "io_timeout")]
            write_timeout: AtomicDuration::new(None),
        }
    }

    /// Connects to the socket named by `path`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use may::os::windows::net::UnixStream;
    ///
    /// let socket = match UnixStream::connect(r"C:\path\to\sock") {
    ///     Ok(sock) => sock,
    ///     Err(e) => {
    ///         println!("Couldn't connect: {e:?}");
    ///         return
    ///     }
    /// };
    /// ```
    pub fn connect<P: AsRef<Path>>(path: P) -> io::Result<UnixStream> {
        let addr = SocketAddr::from_pathname(path)?;
        Self::connect_addr(&addr)
    }

    /// Connects to the socket specified by `addr`.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use may::os::windows::net::{SocketAddr, UnixStream};
    ///
    /// let addr = SocketAddr::from_pathname(r"C:\path\to\sock")?;
    /// let socket = UnixStream::connect_addr(&addr)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn connect_addr(addr: &SocketAddr) -> io::Result<UnixStream> {
        let mut c = net_impl::UnixStreamConnect::new(addr)?;

        if !c.check_connected()? {
            yield_with_io(&c, c.is_coroutine);
        }
        c.done()
    }

    /// Creates a new independently owned handle to the underlying socket.
    ///
    /// The returned `UnixStream` is a reference to the same stream that this
    /// object references. Both handles will read and write the same stream of
    /// data, and options set on one stream will be propagated to the other
    /// stream.
    pub fn try_clone(&self) -> io::Result<UnixStream> {
        // A duplicated socket cannot be associated with another IOCP, but
        // operations submitted on the duplicate still complete on the port of
        // the original socket, so registering it is best-effort.
        let stream = self.sys.try_clone()?;
        stream.set_nonblocking(true)?;
        io_impl::add_socket(&stream).ok();
        Ok(UnixStream {
            _io: io_impl::IoData::new(0),
            sys: stream,
            #[cfg(feature = "io_timeout")]
            read_timeout: AtomicDuration::new(self.read_timeout.get()),
            #[cfg(feature = "io_timeout")]
            write_timeout: AtomicDuration::new(self.write_timeout.get()),
        })
    }

    /// Returns the socket address of the local half of this connection.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        let addr = self.sys.local_addr()?;
        SocketAddr::from_sock_addr(&addr)
    }

    /// Returns the socket address of the remote half of this connection.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        let addr = self.sys.peer_addr()?;
        SocketAddr::from_sock_addr(&addr)
    }

    /// Sets the read timeout for the socket.
    ///
    /// If the provided value is `None`, then `read` calls will block
    /// indefinitely. It is an error to pass the zero `Duration` to this
    /// method.
    #[cfg(feature = "io_timeout")]
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        if timeout == Some(Duration::ZERO) {
            return Err(invalid_input("cannot set a 0 duration timeout"));
        }
        self.read_timeout.store(timeout);
        Ok(())
    }

    /// Sets the write timeout for the socket.
    ///
    /// If the provided value is `None`, then `write` calls will block
    /// indefinitely. It is an error to pass the zero `Duration` to this
    /// method.
    #[cfg(feature = "io_timeout")]
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        if timeout == Some(Duration::ZERO) {
            return Err(invalid_input("cannot set a 0 duration timeout"));
        }
        self.write_timeout.store(timeout);
        Ok(())
    }

    /// Returns the read timeout of this socket.
    #[cfg(feature = "io_timeout")]
    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.read_timeout.get())
    }

    /// Returns the write timeout of this socket.
    #[cfg(feature = "io_timeout")]
    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(self.write_timeout.get())
    }

    /// Receives data on the socket from the remote address to which it is
    /// connected, without removing that data from the queue. On success,
    /// returns the number of bytes peeked.
    pub fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        let reader = net_impl::SocketPeek::new(
            self,
            buf,
            #[cfg(feature = "io_timeout")]
            self.read_timeout.get(),
        );
        yield_with_io(&reader, reader.is_coroutine);
        reader.done()
    }

    /// Returns the value of the `SO_ERROR` option.
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        self.sys.take_error()
    }

    /// Shuts down the read, write, or both halves of this connection.
    ///
    /// This function will cause all pending and future I/O calls on the
    /// specified portions to immediately return with an appropriate value
    /// (see the documentation of libstd `Shutdown`).
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.sys.shutdown(how)
    }
}

impl io::Read for UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let reader = net_impl::SocketRead::new(
            self,
            buf,
            #[cfg(feature = "io_timeout")]
            self.read_timeout.get(),
        );
        yield_with_io(&reader, reader.is_coroutine);
        reader.done()
    }
}

impl io::Write for UnixStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let writer = net_impl::SocketWrite::new(
            self,
            buf,
            #[cfg(feature = "io_timeout")]
            self.write_timeout.get(),
        );
        yield_with_io(&writer, writer.is_coroutine);
        writer.done()
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl AsRawSocket for UnixStream {
    fn as_raw_socket(&self) -> RawSocket {
        self.sys.as_raw_socket()
    }
}

impl FromRawSocket for UnixStream {
    unsafe fn from_raw_socket(socket: RawSocket) -> UnixStream {
        let stream = <Socket as FromRawSocket>::from_raw_socket(socket);
        UnixStream::new(stream)
            .unwrap_or_else(|e| panic!("from_raw_socket for UnixStream, err = {e:?}"))
    }
}

impl IntoRawSocket for UnixStream {
    fn into_raw_socket(self) -> RawSocket {
        self.sys.into_raw_socket()
    }
}

impl SplitIo for UnixStream {
    fn split(self) -> io::Result<(SplitReader<Self>, SplitWriter<Self>)> {
        let writer = self.try_clone()?;
        Ok((SplitReader::new(self), SplitWriter::new(writer)))
    }
}

/// A structure representing a Unix domain socket server.
///
/// # Examples
///
/// ```no_run
/// use std::thread;
/// use may::os::windows::net::{UnixStream, UnixListener};
///
/// fn handle_client(stream: UnixStream) {
///     // ...
/// }
///
/// let listener = UnixListener::bind(r"C:\path\to\the\socket").unwrap();
///
/// for stream in listener.incoming() {
///     match stream {
///         Ok(stream) => {
///             /* connection succeeded */
///             thread::spawn(|| handle_client(stream));
///         }
///         Err(err) => {
///             /* connection failed */
///             break;
///         }
///     }
/// }
/// ```
pub struct UnixListener {
    _io: io_impl::IoData,
    sys: Socket,
}

impl fmt::Debug for UnixListener {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = fmt.debug_struct("UnixListener");
        builder.field("sock", &self.as_raw_socket());
        if let Ok(addr) = self.local_addr() {
            builder.field("local", &addr);
        }
        builder.finish()
    }
}

impl UnixListener {
    fn new(listener: Socket) -> io::Result<UnixListener> {
        listener.set_nonblocking(true)?;
        io_impl::add_socket(&listener).map(|io| UnixListener {
            _io: io,
            sys: listener,
        })
    }

    /// Creates a new `UnixListener` bound to the specified socket.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use may::os::windows::net::UnixListener;
    ///
    /// let listener = match UnixListener::bind(r"C:\path\to\the\socket") {
    ///     Ok(sock) => sock,
    ///     Err(e) => {
    ///         println!("Couldn't connect: {e:?}");
    ///         return
    ///     }
    /// };
    /// ```
    pub fn bind<P: AsRef<Path>>(path: P) -> io::Result<UnixListener> {
        let addr = SocketAddr::from_pathname(path)?;
        Self::bind_addr(&addr)
    }

    /// Creates a new `UnixListener` bound to the specified [`SocketAddr`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use may::os::windows::net::{SocketAddr, UnixListener};
    ///
    /// let addr = SocketAddr::from_pathname(r"C:\path\to\socket")?;
    /// let listener = UnixListener::bind_addr(&addr)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn bind_addr(addr: &SocketAddr) -> io::Result<UnixListener> {
        let listener = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        listener.bind(&addr.to_sock_addr())?;
        listener.listen(128)?;
        UnixListener::new(listener)
    }

    /// Accepts a new incoming connection to this listener.
    ///
    /// This function will block the calling coroutine until a new Unix
    /// connection is established. When established, the corresponding
    /// `UnixStream` and the remote peer's address will be returned.
    pub fn accept(&self) -> io::Result<(UnixStream, SocketAddr)> {
        let mut a = net_impl::UnixListenerAccept::new(self)?;
        yield_with_io(&a, a.is_coroutine);
        a.done()
    }

    /// Creates a new independently owned handle to the underlying socket.
    ///
    /// The returned `UnixListener` is a reference to the same socket that this
    /// object references. Both handles can be used to accept incoming
    /// connections and options set on one listener will affect the other.
    pub fn try_clone(&self) -> io::Result<UnixListener> {
        // A duplicated socket cannot be associated with another IOCP, but
        // operations submitted on the duplicate still complete on the port of
        // the original socket, so registering it is best-effort.
        let listener = self.sys.try_clone()?;
        listener.set_nonblocking(true)?;
        io_impl::add_socket(&listener).ok();
        Ok(UnixListener {
            _io: io_impl::IoData::new(0),
            sys: listener,
        })
    }

    /// Returns the local socket address of this listener.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        let addr = self.sys.local_addr()?;
        SocketAddr::from_sock_addr(&addr)
    }

    /// Returns the value of the `SO_ERROR` option.
    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        self.sys.take_error()
    }

    /// Returns an iterator over incoming connections.
    ///
    /// The iterator will never return `None` and will also not yield the
    /// peer's [`SocketAddr`] structure.
    pub fn incoming(&self) -> Incoming<'_> {
        Incoming { listener: self }
    }
}

impl AsRawSocket for UnixListener {
    fn as_raw_socket(&self) -> RawSocket {
        self.sys.as_raw_socket()
    }
}

impl FromRawSocket for UnixListener {
    unsafe fn from_raw_socket(socket: RawSocket) -> UnixListener {
        let listener = <Socket as FromRawSocket>::from_raw_socket(socket);
        UnixListener::new(listener)
            .unwrap_or_else(|e| panic!("from_raw_socket for UnixListener, err = {e:?}"))
    }
}

impl IntoRawSocket for UnixListener {
    fn into_raw_socket(self) -> RawSocket {
        self.sys.into_raw_socket()
    }
}

impl<'a> IntoIterator for &'a UnixListener {
    type Item = io::Result<UnixStream>;
    type IntoIter = Incoming<'a>;

    fn into_iter(self) -> Incoming<'a> {
        self.incoming()
    }
}

/// An iterator over incoming connections to a [`UnixListener`].
///
/// It will never return `None`.
#[derive(Debug)]
pub struct Incoming<'a> {
    listener: &'a UnixListener,
}

impl Iterator for Incoming<'_> {
    type Item = io::Result<UnixStream>;

    fn next(&mut self) -> Option<io::Result<UnixStream>> {
        Some(self.listener.accept().map(|s| s.0))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (usize::MAX, None)
    }
}

#[cfg(test)]
mod test {
    use std::io::prelude::*;

    use super::*;

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("failed to create TempDir")
    }

    macro_rules! or_panic {
        ($e:expr) => {
            match $e {
                Ok(e) => e,
                Err(e) => panic!("{}", e),
            }
        };
    }

    #[test]
    fn basic() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");
        let msg1 = b"hello";
        let msg2 = b"world!";

        let listener = or_panic!(UnixListener::bind(&socket_path));
        let thread = go!(move || {
            let mut stream = or_panic!(listener.accept()).0;
            let mut buf = [0; 5];
            or_panic!(stream.read_exact(&mut buf));
            assert_eq!(&msg1[..], &buf[..]);
            or_panic!(stream.write_all(msg2));
        });

        let mut stream = or_panic!(UnixStream::connect(&socket_path));
        assert_eq!(
            Some(&*socket_path),
            stream.peer_addr().unwrap().as_pathname()
        );
        or_panic!(stream.write_all(msg1));
        let mut buf = vec![];
        or_panic!(stream.read_to_end(&mut buf));
        assert_eq!(&msg2[..], &buf[..]);
        drop(stream);

        thread.join().unwrap();
    }

    #[test]
    fn try_clone() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");
        let msg1 = b"hello";
        let msg2 = b"world";

        let listener = or_panic!(UnixListener::bind(&socket_path));
        let thread = go!(move || {
            let mut stream = or_panic!(listener.accept()).0;
            or_panic!(stream.write_all(msg1));
            or_panic!(stream.write_all(msg2));
        });

        let mut stream = or_panic!(UnixStream::connect(&socket_path));
        let mut stream2 = or_panic!(stream.try_clone());

        let mut buf = [0; 5];
        or_panic!(stream.read_exact(&mut buf));
        assert_eq!(&msg1[..], &buf[..]);
        or_panic!(stream2.read_exact(&mut buf));
        assert_eq!(&msg2[..], &buf[..]);

        thread.join().unwrap();
    }

    #[test]
    fn bound_client_addr() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");
        let client_path = dir.path().join("client");

        let listener = or_panic!(UnixListener::bind(&socket_path));
        let client = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        let client_addr = SocketAddr::from_pathname(&client_path).unwrap();
        client.bind(&client_addr.to_sock_addr()).unwrap();
        let listener_addr = SocketAddr::from_pathname(&socket_path).unwrap();
        client.connect(&listener_addr.to_sock_addr()).unwrap();
        let (server, peer) = or_panic!(listener.accept());
        assert_eq!(peer.as_pathname(), Some(client_path.as_path()));
        assert!(!peer.is_unnamed());
        assert_eq!(
            server.local_addr().unwrap().as_pathname(),
            Some(socket_path.as_path())
        );
        drop(client);
    }

    #[test]
    fn unnamed_client_addr() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");

        let listener = or_panic!(UnixListener::bind(&socket_path));
        let client = or_panic!(UnixStream::connect(&socket_path));
        let (_server, peer) = or_panic!(listener.accept());

        assert!(peer.is_unnamed());
        assert_eq!(peer.as_pathname(), None);
        assert_eq!(format!("{peer:?}"), "(unnamed)");
        assert!(or_panic!(client.local_addr()).is_unnamed());
    }

    #[test]
    fn iter() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");

        let listener = or_panic!(UnixListener::bind(&socket_path));
        let thread = go!(move || for stream in listener.incoming().take(2) {
            let mut stream = or_panic!(stream);
            let mut buf = [0];
            or_panic!(stream.read_exact(&mut buf));
        });

        for _ in 0..2 {
            let mut stream = or_panic!(UnixStream::connect(&socket_path));
            or_panic!(stream.write_all(&[0]));
        }

        thread.join().unwrap();
    }

    #[test]
    fn long_path() {
        let dir = tmpdir();
        let socket_path = dir.path().join("a".repeat(120));
        match UnixStream::connect(&socket_path) {
            Err(ref e) if e.kind() == io::ErrorKind::InvalidInput => {}
            Err(e) => panic!("unexpected error {e}"),
            Ok(_) => panic!("unexpected success"),
        }

        match UnixListener::bind(&socket_path) {
            Err(ref e) if e.kind() == io::ErrorKind::InvalidInput => {}
            Err(e) => panic!("unexpected error {e}"),
            Ok(_) => panic!("unexpected success"),
        }
    }

    #[test]
    fn connect_missing_path() {
        let dir = tmpdir();
        let socket_path = dir.path().join("missing");
        let err = UnixStream::connect(&socket_path).expect_err("connect must fail");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn connect_addr_and_bind_addr() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");
        let addr = or_panic!(SocketAddr::from_pathname(&socket_path));
        assert_eq!(addr.as_pathname(), Some(socket_path.as_path()));

        let listener = or_panic!(UnixListener::bind_addr(&addr));
        let thread = go!(move || {
            let mut stream = or_panic!(listener.accept()).0;
            let mut buf = [0; 5];
            or_panic!(stream.read_exact(&mut buf));
            or_panic!(stream.write_all(b"world"));
        });

        let mut stream = or_panic!(UnixStream::connect_addr(&addr));
        or_panic!(stream.write_all(b"hello"));
        let mut buf = [0; 5];
        or_panic!(stream.read_exact(&mut buf));
        assert_eq!(&buf, b"world");
        thread.join().unwrap();
    }

    #[test]
    #[cfg(feature = "io_timeout")]
    fn timeouts() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");

        let _listener = or_panic!(UnixListener::bind(&socket_path));

        let stream = or_panic!(UnixStream::connect(&socket_path));
        let dur = Duration::new(15410, 0);

        assert_eq!(None, or_panic!(stream.read_timeout()));

        or_panic!(stream.set_read_timeout(Some(dur)));
        assert_eq!(Some(dur), or_panic!(stream.read_timeout()));

        assert_eq!(None, or_panic!(stream.write_timeout()));

        or_panic!(stream.set_write_timeout(Some(dur)));
        assert_eq!(Some(dur), or_panic!(stream.write_timeout()));

        assert_eq!(
            stream
                .set_read_timeout(Some(Duration::ZERO))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            stream
                .set_write_timeout(Some(Duration::ZERO))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );

        or_panic!(stream.set_read_timeout(None));
        assert_eq!(None, or_panic!(stream.read_timeout()));

        or_panic!(stream.set_write_timeout(None));
        assert_eq!(None, or_panic!(stream.write_timeout()));
    }

    #[test]
    #[cfg(feature = "io_timeout")]
    fn test_read_timeout() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");

        let _listener = or_panic!(UnixListener::bind(&socket_path));

        let mut stream = or_panic!(UnixStream::connect(&socket_path));
        or_panic!(stream.set_read_timeout(Some(Duration::from_millis(1000))));

        let mut buf = [0; 10];
        let kind = stream.read(&mut buf).expect_err("expected error").kind();
        assert!(kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::TimedOut);
    }

    #[test]
    #[cfg(feature = "io_timeout")]
    fn test_read_with_timeout() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");

        let listener = or_panic!(UnixListener::bind(&socket_path));

        let mut stream = or_panic!(UnixStream::connect(&socket_path));
        or_panic!(stream.set_read_timeout(Some(Duration::from_millis(1000))));

        let mut other_end = or_panic!(listener.accept()).0;
        or_panic!(other_end.write_all(b"hello world"));

        let mut buf = [0; 11];
        or_panic!(stream.read_exact(&mut buf));
        assert_eq!(b"hello world", &buf[..]);

        let kind = stream
            .read_exact(&mut buf)
            .expect_err("expected error")
            .kind();
        assert!(kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::TimedOut);
    }

    #[test]
    fn split() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");

        let listener = or_panic!(UnixListener::bind(&socket_path));
        let thread = go!(move || {
            let mut stream = or_panic!(listener.accept()).0;
            let mut buf = [0; 5];
            or_panic!(stream.read_exact(&mut buf));
            or_panic!(stream.write_all(b"world"));
        });

        let stream = or_panic!(UnixStream::connect(&socket_path));
        let (mut reader, mut writer) = or_panic!(stream.split());
        or_panic!(writer.write_all(b"hello"));
        let mut buf = [0; 5];
        or_panic!(reader.read_exact(&mut buf));
        assert_eq!(&buf, b"world");
        thread.join().unwrap();
    }

    #[test]
    fn listener_try_clone() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");

        let listener = or_panic!(UnixListener::bind(&socket_path));
        let clone = or_panic!(listener.try_clone());
        let thread = go!(move || {
            let mut stream = or_panic!(clone.accept()).0;
            let mut buf = [0; 5];
            or_panic!(stream.read_exact(&mut buf));
            or_panic!(stream.write_all(b"world"));
        });

        let mut stream = or_panic!(UnixStream::connect(&socket_path));
        or_panic!(stream.write_all(b"hello"));
        let mut buf = [0; 5];
        or_panic!(stream.read_exact(&mut buf));
        assert_eq!(&buf, b"world");
        thread.join().unwrap();
    }

    #[test]
    fn raw_socket_round_trip() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");
        let addr = SocketAddr::from_pathname(&socket_path).unwrap();
        let sock_addr = addr.to_sock_addr();

        // Build the listener outside may and hand it over as a raw socket.
        let raw_listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        raw_listener.bind(&sock_addr).unwrap();
        raw_listener.listen(128).unwrap();
        let listener = unsafe { UnixListener::from_raw_socket(raw_listener.into_raw_socket()) };

        let thread = go!(move || {
            let mut stream = or_panic!(listener.accept()).0;
            let mut buf = [0; 5];
            or_panic!(stream.read_exact(&mut buf));
            or_panic!(stream.write_all(b"world"));
        });

        // Build the client outside may too.
        let raw_client = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        raw_client.connect(&sock_addr).unwrap();
        let mut stream = unsafe { UnixStream::from_raw_socket(raw_client.into_raw_socket()) };
        or_panic!(stream.write_all(b"hello"));
        let mut buf = [0; 5];
        or_panic!(stream.read_exact(&mut buf));
        assert_eq!(&buf, b"world");
        thread.join().unwrap();
    }

    #[test]
    #[cfg(feature = "io_cancel")]
    fn cancel_pending_accept() {
        use std::sync::mpsc::channel;

        let dir = tmpdir();
        let socket_path = dir.path().join("sock");
        let (tx, rx) = channel();
        let path = socket_path.clone();
        let handle = go!(move || {
            let listener = UnixListener::bind(&path).unwrap();
            tx.send(()).unwrap();
            let _ = listener.accept();
            unreachable!("accept() returned after cancel");
        });
        rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        unsafe { handle.coroutine().cancel() };
        let err = handle
            .join()
            .expect_err("accept() did not observe the cancel");
        assert!(matches!(
            err.downcast_ref::<generator::Error>(),
            Some(generator::Error::Cancel)
        ));
    }

    #[test]
    fn socket_peek() {
        let dir = tmpdir();
        let socket_path = dir.path().join("sock");

        let listener = or_panic!(UnixListener::bind(&socket_path));
        let thread = go!(move || {
            let mut stream = or_panic!(listener.accept()).0;
            or_panic!(stream.write_all(b"hello"));
            let mut buf = [0; 5];
            or_panic!(stream.read_exact(&mut buf));
        });

        let mut stream = or_panic!(UnixStream::connect(&socket_path));
        let mut buf = [0; 5];
        or_panic!(stream.peek(&mut buf));
        assert_eq!(&buf, b"hello");
        buf = [0; 5];
        or_panic!(stream.peek(&mut buf));
        assert_eq!(&buf, b"hello");
        or_panic!(stream.read_exact(&mut buf));
        assert_eq!(&buf, b"hello");
        or_panic!(stream.write_all(b"world"));
        thread.join().unwrap();
    }
}
