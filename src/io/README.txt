I/O event loop implementations

Linux:
  - epoll: readiness based (sys/unix, selected without the io_uring feature)
  - io_uring: completion based (sys/linux_uring, selected with the opt-in
    io_uring feature)
    `CoIo` keeps the non-blocking fast path for sockets and pipes; regular
    files and block devices ignore `O_NONBLOCK`, so their reads and writes are
    always submitted to the ring instead of blocking the worker thread.

macOS/BSD: kqueue (sys/unix)
Windows: IOCP (sys/windows)
