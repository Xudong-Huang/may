//! # A library for programming stackful coroutines in Rust.
//!
//! May is a high-performant library for programming stackful coroutines with which
//! you can easily develop and maintain massive concurrent programs. It can be thought
//! as the Rust version of the popular Goroutine.
//!
//! ## Features
//! * The stackful coroutine's implementation is based on [generator];
//! * Support work-stealing scheduling on a configurable number of worker
//!   threads for multi-core systems, with optional CPU core pinning;
//! * Support coroutine's version of a local storage ([CLS][cls]);
//! * Support efficient asynchronous network I/O, including Unix domain sockets
//!   on Unix and Windows (stream sockets on Windows, which requires Windows 10
//!   version 1803 or later), with read/write timeouts;
//! * Support a completion-based `io_uring` I/O backend on Linux (opt-in);
//! * Support coroutine-aware file and pipe I/O through `CoIo`, including
//!   regular files on Windows and under the Linux `io_uring` backend;
//! * Support efficient timer management;
//! * Support standard synchronization primitives, semaphores, wait groups, and
//!   SPSC/MPSC/MPMC channels;
//! * Support cancellation of coroutines, including pending I/O operations;
//! * Support graceful panic handling that will not affect other coroutines;
//! * Support scoped coroutine creation;
//! * Support general selection for all the coroutine's API;
//! * Support configurable coroutine stack size and coroutine pool capacity;
//! * All the coroutine's API are compatible with the standard library semantics;
//! * All the coroutine's API can be safely called in multi-threaded context;
//! * Supported architectures and platforms follow the [generator] crate's
//!   platform support (see its README for the current matrix);
//!
//! [generator]: https://github.com/Xudong-Huang/generator-rs
//! [cls]: https://github.com/Xudong-Huang/may/blob/master/docs/CLS_instead_of_TLS.md

#![deny(missing_docs)]

#[macro_use]
extern crate log;

mod cancel;
mod config;
mod join;
mod likely;
mod local;
mod park;
mod pool;
mod sleep;
#[macro_use]
mod macros;
mod coroutine_impl;
mod scheduler;
mod scoped;
mod timeout_list;
mod timer_parker;
mod yield_now;

#[cfg(feature = "crossbeam_queue_steal")]
mod crossbeam_queue_shim;

pub mod coroutine;
pub mod cqueue;
pub mod io;
pub mod net;
pub mod os;
pub mod sync;
pub use crate::config::{config, Config};
pub use crate::local::LocalKey;
// re-export may_queue
pub use may_queue as queue;
