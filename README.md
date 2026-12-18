<div align="center">
    <h1>May</h1>
    <a href="https://github.com/Xudong-Huang/may/actions?query=workflow%3ACI+branch%3Amaster">
        <img src="https://github.com/Xudong-Huang/may/workflows/CI/badge.svg">
    </a>
    <a href="https://crates.io/crates/may">
        <img src="https://img.shields.io/crates/v/may.svg">
    </a>
    <a href="https://docs.rs/may">
        <img src="https://img.shields.io/badge/doc-may-green.svg">
    </a>

May is a high-performance library for programming stackful coroutines with which you can easily develop and maintain massive concurrent programs. It can be thought as the Rust version of the popular [Goroutine][go].
</div>

----------

## Table of contents
* [Features](#features)
* [Usage](#usage)
* [More examples](#more-examples)
  * [The CPU heavy load examples](#the-cpu-heavy-load-examples)
  * [The I/O heavy bound examples](#the-io-heavy-bound-examples)
* [Performance](#performance)
* [Caveat](#caveat)
* [How to tune a stack size](#how-to-tune-a-stack-size)
* [License](#license)

----------

## Features
* The stackful coroutine implementation is based on [generator][generator];
* Support work-stealing scheduling on a configurable number of worker threads for multi-core systems, with optional CPU core pinning;
* Support coroutine version of a local storage ([CLS][cls]);
* Support efficient asynchronous network I/O, including Unix domain sockets on Unix and Windows (stream sockets on Windows, Windows 10 version 1803 or later), with read/write timeouts;
* Support a completion-based `io_uring` I/O backend on Linux (opt-in);
* Support coroutine-aware file and pipe I/O through `CoIo`, including regular files on Windows and under the Linux `io_uring` backend;
* Support efficient timer management;
* Support standard synchronization primitives, semaphores, wait groups, and SPSC/MPSC/MPMC channels;
* Support cancellation of coroutines, including pending I/O operations;
* Support graceful panic handling that will not affect other coroutines;
* Support scoped coroutine creation;
* Support general selection for all the coroutine API;
* Support configurable coroutine stack size and coroutine pool capacity;
* All the coroutine API are compatible with the standard library semantics;
* All the coroutine API can be safely called in multi-threaded context;
* Supported architectures and platforms follow the [generator] crate's platform support (see its README for the current matrix).

----------

## Usage
A naive echo server implemented with May:
```rust
#[macro_use]
extern crate may;

use may::net::TcpListener;
use std::io::{Read, Write};

fn main() {
    let listener = TcpListener::bind("127.0.0.1:8000").unwrap();
    while let Ok((mut stream, _)) = listener.accept() {
        go!(move || {
            let mut buf = vec![0; 1024 * 16]; // alloc in heap!
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                stream.write_all(&buf[0..n]).unwrap();
            }
        });
    }
}

```

----------

## Linux I/O backends

Linux builds can use either the readiness-based epoll backend or the
completion-based io_uring backend:

* **epoll** (default): a plain `cargo build` uses the epoll backend. The
  equivalent explicit feature set is `--no-default-features --features
  "io_cancel io_timeout work_steal"`.
* **io_uring** (opt-in): `cargo build --features io_uring`.

The io_uring backend requires Linux 5.11+ (`IORING_FEAT_EXT_ARG`); the wakeup
poll uses the 5.13+ multishot form when available and falls back to one-shot
re-arming on 5.11–5.12. It also requires Rust 1.84+ while the feature is enabled
(`rcu_cell`). If ring creation is not permitted (old kernel, restricted
container), scheduler initialization fails with a clear error; use the epoll
feature set above instead.

The submission-queue size can be set before the scheduler starts:

```rust
may::config().set_io_uring_ring_entries(2048);
```

With the io_uring backend, `CoIo` can also wrap regular files. Regular files
ignore `O_NONBLOCK`, so their reads and writes are always submitted as
`IORING_OP_READ`/`IORING_OP_WRITE`; a coroutine waiting on storage yields its
worker thread instead of blocking it. See [parallel file
reads][uring_file_read] and [parallel file copy][uring_file_copy].

On Windows, `CoIo` can wrap regular files opened with `FILE_FLAG_OVERLAPPED`
(for example via `std::os::windows::fs::OpenOptionsExt::custom_flags`); `CoIo`
tracks the sequential file offset and supplies it in each overlapped request.
See [parallel file reads on Windows][windows_file_read] and [parallel file copy
on Windows][windows_file_copy].

----------

## More examples

### The CPU heavy load examples
* [The "Quick Sort" algorithm][sort]
* [A prime number generator][prime]

### The I/O heavy bound examples
* [An echo server][echo_server]
* [An echo client][echo_client]
* [A simple HTTP][http_sever]
* [A simple HTTPS][https_sever]
* [WebSockets][websocket]
* [Parallel file reads with io_uring][uring_file_read]
* [Parallel file copy with io_uring][uring_file_copy]
* [Parallel file reads with CoIo on Windows][windows_file_read]
* [Parallel file copy with CoIo on Windows][windows_file_copy]


----------

## Performance
You can refer to https://www.techempower.com/benchmarks/#section=data-r23 to get [may_minihttp][may_minihttp] comparisons with other most popular frameworks.

----------

## Caveat
There is a detailed [document][caveat] that describes May's main restrictions. In general, there are four things you should follow when writing programs that use coroutines:
* Don't call thread-blocking API (It will hurt the performance);
* Carefully use Thread Local Storage (access TLS in coroutine might trigger undefined behavior).

> It's considered **unsafe** with the following pattern:
> ```rust
> set_tls();
> // Or another coroutine API that would cause scheduling:
> coroutine::yield_now();
> use_tls();
> ```
> but it's **safe** if your code is not sensitive about the previous state of TLS. Or there is no coroutines scheduling between **set** TLS and **use** TLS.

* Don't run CPU bound tasks for long time, but it's ok if you don't care about fairness;
* Don't exceed the coroutine stack. There is a guard page for each coroutine stack. When stack overflow occurs, it will trigger segment fault error.

**Note:**
> The first three rules are common when using cooperative asynchronous libraries in Rust. Even using a futures-based system also have these limitations. So what you should really focus on is a coroutine stack size, make sure it's big enough for your applications.

----------

## How to tune a stack size
If you want to tune your coroutine stack size, please check out [this document][stack].

----------

## License
May is licensed under either of the following, at your option:

 * The Apache License v2.0.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0);
 * The MIT License ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT).

<!-- refs -->
[generator]:https://github.com/Xudong-Huang/generator-rs
[sort]:https://github.com/Xudong-Huang/quick_sort
[prime]:https://github.com/Xudong-Huang/prime
[echo_server]:examples/echo.rs
[echo_client]:examples/echo_client.rs
[http_sever]:examples/http.rs
[https_sever]:examples/https.rs
[websocket]:examples/websocket.rs
[uring_file_read]:examples/uring_file_read.rs
[uring_file_copy]:examples/uring_file_copy.rs
[windows_file_read]:examples/windows_file_read.rs
[windows_file_copy]:examples/windows_file_copy.rs
[cls]:docs/CLS_instead_of_TLS.md
[go]:https://tour.golang.org/concurrency/1
[tokio]:https://github.com/tokio-rs/tokio/blob/master/examples/echo.rs
[caveat]:docs/may_caveat.md
[stack]:docs/tune_stack_size.md
[may_minihttp]:https://github.com/Xudong-Huang/may_minihttp
