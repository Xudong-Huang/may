# Changelog

All notable changes to `may` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- update `smallvec` to 2.0.0 (migrating to the `SmallVec<T, N>` form) and raise `rust-version` to 1.100
- update `generator` to git rev `6ad5305` (after 0.8.17): coroutines are `StaticGenerator`s created with `Gn::new_coroutine`, and local data is coroutine-only with `set_local_data` now `unsafe` on `StaticGenerator`
- use the generator's flag-based coroutine lookup in `is_coroutine()`, which stays O(1) for a running may coroutine and requires may's local data to be attached, so a user-created `Gn::new_coroutine` generator without local data is not treated as a may coroutine

### Fixed

- fix `coroutine_local!` trusting the local data pointer of any generator (#135): only contexts created with `Gn::new_coroutine` are treated as coroutines, and safe code can no longer set generator local data

## [0.3.54] - 2026-12-25

This release adds Windows Unix domain sockets and regular-file `CoIo` support, drops `cfg-if` and `num_cpus` in favor of `std` APIs (setting MSRV to Rust 1.95), enables `#![deny(missing_docs)]`, and fixes several I/O, timer, and synchronization races.

### Added

- add `may::os::windows::net::{UnixStream, UnixListener, SocketAddr}` for Windows Unix domain sockets (Windows 10 version 1803 or later), backed by overlapped `ConnectEx`/`AcceptEx` and IOCP with coroutine-aware connect/accept, `io_timeout`, `io_cancel`, `SplitIo`, and `AsRawSocket` conversions; Windows supports only stream sockets with pathname addresses, so there is no `UnixDatagram`, `pair()`, or abstract namespace
- support regular files in Windows `CoIo`: disk handles are tracked as a sequential offset and each `OVERLAPPED` request carries it (pipes ignore it); end-of-file completions read as zero bytes, and `into_inner` syncs the handle's file pointer to the reached position; add regular-file tests and the `windows_file_read`/`windows_file_copy` examples
- add an unbounded multi-producer, multi-consumer `mpmc` queue to `may_queue` (re-exported as `may::queue::mpmc`), with the default packed-pointer `legacy` backend and the `ring`-feature ring-index backend, a shared `Send + Sync` `Queue` (no split handles, like `crossbeam_queue::SegQueue`), `bulk_pop`, and approximate `len`/`is_empty`

### Changed

- use `std::thread::available_parallelism` for the default worker count (falling back to 1 on error) and drop the `num_cpus` dependency
- replace `cfg-if` with `std::cfg_select` and set `rust-version = "1.95"`
- simplify the sync `Mutex`/`RwLock` waiter handling by sharing the FIFO wait queue and waiter-side cancel hand-off, and drop the redundant `OnceLock` around the mutex waiter queue (internal cleanup, no API change)
- simplify the `spsc` channel's waiter handling by reusing the shared `sync::Blocker` parker and a unified `recv` wait loop instead of the private tagged-pointer blocker and wait-source event types (internal cleanup, no API change)
- share the waiter submit helpers across the unix, Linux `io_uring` and Windows I/O adapters and simplify the UDS/pipe adapters on top of them (internal cleanup, no API change)
- update `generator` to 0.8.17 to pick up the fix for the Windows stack guard page size
- reject Windows `CoIo` regular files opened without `FILE_FLAG_OVERLAPPED` with `InvalidInput` at `CoIo::new` (queried with `NtQueryInformationFile(FileModeInformation)`, since Win32 has no equivalent query), instead of failing later with `ERROR_INVALID_PARAMETER` from the completion port registration
- fold the panic payload slot into `Join`, removing the extra `Arc<AtomicOption<...>>` allocation per spawned coroutine (internal cleanup, no API change)
- make the `JoinHandle` constructor a crate-private `JoinHandle::new` instead of a free `make_join_handle` function (internal cleanup, no API change)
- make `JoinHandle` `Send + Sync` regardless of the result type `T`, matching `std::thread::JoinHandle`; every spawn API still requires `T: Send`
- update `rcu_cell` to 1.3.4 and clear the io_uring active-request slot with its safe `RcuWeak::compare_exchange_raw` (the exact 1.2.5 pin is no longer needed); update `windows-sys` to 0.101
- simplify the internal io waiter types: remove the `OptionCell` wrapper, make every waiter's `done` consume `self`, and unify the connect `check_connected` interface across backends (internal cleanup, no API change)
- store `EventSubscriber`'s event source as a thin pointer plus a type-erased subscribe function, removing the `transmute` lifetime erasure from the `yield_with` helpers (internal cleanup, no API change)
- enable `#![deny(missing_docs)]` and document the remaining public API items (documentation only, no API change)
- update `may_queue` to 0.3.1 (with `const fn Queue::new` across all block queues and the `mpmc` module), replace `crossbeam::queue::SegQueue` in `CoroutinePool`, `WaitQueue`, `Condvar`, `Semaphore`, `SyncFlag`, and `sync::mpmc` with `may_queue::mpmc::Queue`, drop the umbrella `crossbeam` dependency in favor of `crossbeam-utils` and optional `crossbeam-deque` (behind `crossbeam_queue_steal`), and make `Barrier::new`, `Semaphore::new`, and `SyncFlag::new` `const fn`
- update `may_queue` to 0.3.0 with the queue redesign for ABA-free safety and split `Sender`/`Receiver` APIs; this includes breaking `may::queue` API changes (`mpsc::Queue::pop`/`bulk_pop`, `spmc::Queue::push` and `spsc::Queue::peek`/`mpsc::Queue::peek` are now unsafe, `spsc::Queue` is `!Sync`, `spmc::Sender`/`Local` are `!Sync`, handle operations take `&self`, and `Receiver::peek`/`peek_with` provide safe peeking)
- simplify the `mpsc` channel's internal queue access and waiter wakeup: centralize the single-consumer pop behind one helper, share a `wake_waiter` helper between `send` and `drop_chan`, and rely on auto-derived `Send` for `Sender`/`Receiver` (internal cleanup, no API change)

### Fixed

- normalize and check `TcpStreamConnect` errors across backends: check `SO_ERROR` first on unix and `io_uring`, and map Windows `ConnectEx` Win32 error codes to Winsock equivalents for consistent `io::ErrorKind` values
- fence the `Park::subscribe` / `unpark` register-then-check handshake with `SeqCst` fences to prevent missed wakeups under store buffering
- drain released waiters when a timed wait or cancellation ends on `Semaphore`, `SyncFlag`, and `Condvar`, preventing unbounded waiter-queue growth in polling loops
- fix a Windows io busy loop when an IOCP completion resumes the coroutine before `subscribe` returns: waiters are no longer moved out of their stack slot in `done` and drop their `DelayDrop` guard first, so the concurrent guard drop is observed instead of spinning in `yield_now`; add a deterministic regression test for the concurrent-resume race
- apply the same waiter-race fix to the Linux `io_uring` adapters (keep waiters in place across `done` and drop `DelayDrop` first), covering cross-shard submissions from the plain-thread/proxy and timer-thread paths; add a matching concurrent-resume regression test
- fix the Windows and Linux `io_uring` concurrent-resume regression tests to run `subscribe` on a dedicated thread, since `Builder::id` is only a placement hint and work stealing could move the coroutine onto the shard worker, where the blocking test hook kept the completion from being processed
- treat the generator's forced unwind of a dropped suspended coroutine as a coroutine cancellation, so the stack-local guards it drops do not poison the sync primitives (the existing `generator = "0.8.12"` requirement picks up the generator behavior automatically)
- detect a coroutine stack overflow from the `StackErr` the coroutine ended with, so the process always exits with `stack overflow detected`; the stack usage sample alone missed overflows whose frames did not write the bottom of the stack, and the process kept running with an abandoned coroutine
- update `generator` to 0.8.17 and detect stack overflows solely with `Generator::is_overflowed`, dropping the stack usage sample check, so a body that panics with `StackErr` is not mistaken for an overflow; stack usage is now only queried for the debug print, not on every coroutine completion; run the stack-overflow test on Windows as well
- fix `may_queue`'s `AtomicOption` boxed fallback to store the boxed value behind an `AtomicPtr` instead of `AtomicCell<Option<Box<T>>>`, preserving pointer provenance for strict-provenance Miri while staying lock-free, and remove the `spmc::Local` drop assertion on a non-empty queue; also fix 32-bit overflow in `may_queue`'s nightly bench tests

## [0.3.53] - 2026-12-02

This release adds the completion-based `io_uring` I/O backend for Linux and regular-file access through `CoIo`.

### Added

- add a completion-based Linux `io_uring` I/O backend behind the opt-in `io_uring` feature: TCP/UDP/Unix-domain sockets, `CoIo`, `SplitIo`, io timeouts, cancellation and `WaitIo`, with one ring per worker, batched same-shard submission and an eventfd wakeup poll (requires Linux 5.11+ and Rust 1.84+ with the feature enabled)
- add `Config::set_io_uring_ring_entries`/`get_io_uring_ring_entries` and the `uring_file_read`/`uring_file_copy` parallel file I/O examples
- add io_uring integration and stress tests and a dedicated Linux CI job; pin `rcu_cell` to 1.2.5 for the `RcuWeak` API the backend uses

### Changed

- always submit regular-file and block-device reads/writes to the ring in `CoIo`; these fds ignore `O_NONBLOCK`, so the fast path that sockets and pipes use would block the worker thread

## [0.3.52] - 2026-11-17

This release hardens the IO and timer paths and overhauls the synchronization primitives.

### Added

- add `Receiver::recv_timeout` to `spsc`, make channel waits cancellation points, make `mpsc::Receiver` `!Sync`, and fix disconnect/notification races

### Changed

- rework the unix reactor: share one dispatch loop between epoll and kqueue, retry selector waits on `EINTR`, and wake the selector that owns a deregistered fd
- use a high-resolution waitable timer on Windows and a libdispatch semaphore parker on macOS; fix IO timer and cancellation races, and saturate timer deadline arithmetic
- overhaul `Mutex`, `RwLock`, `Condvar`, `Barrier`, `WaitGroup`, `Semphore`/`Semaphore`, `SyncFlag`, and the `spsc`/`mpsc`/`mpmc` channels: close cancel/hand-off races, fix poison and release-chain recursion, and align the public APIs with `std::sync`
- make scoped coroutines compatible with `std::thread::scope`; export `Scope` and `ScopedJoinHandle`
- improve the scheduler: exhaustive randomized work stealing (`rand_work_steal` is folded into `work_steal`), coalesced global-queue wakeups, bounded local-queue drains, and out-of-range `Builder::id` rejection
- raise the default coroutine stack size to 64KB to leave room for cancellation unwinds
- update `may_queue` to 0.2.0, with miri fixes, safer block allocation/teardown, and `AtomicOption`-backed mpsc list nodes
- update `generator` to 0.8.12, `parking_lot` to 0.13, `socket2` to 0.6, `windows-sys` to 0.61, and `nix` to 0.32; improve the sync, IO, and stack-size documentation

### Fixed

- deregister an fd from the selector before closing it, and don't deregister an existing fd when epoll `ADD` fails
- fail a concurrent wait on the same IO object with an io error instead of stranding the earlier coroutine
- catch panics in worker and timer threads, publish the scheduler only after startup succeeds, and fix coroutine-local type safety

## [0.3.51] - 2025-05-13

### Changed

- version bump only

## [0.3.50] - 2025-05-13

### Fixed

- fix unix read paths for the newer `nix` `AsFd` API
- fix a wrong struct offset on windows
- fix clippy warnings and formatting

## [0.3.49] - 2025-01-15

### Changed

- log an error instead of panicking when the event loop select fails
- remove the mutex from `CondVar` and use a `VecDeque` for its wait list
- mark `init_scheduler` as cold

## [0.3.48] - 2024-12-24

### Added

- add `sync::WaitGroup` ported from `crossbeam-utils` (#103)
- add `sync::Barrier` ported from the standard library (#103)
- add a benchmark comparison against crossbeam queues

### Changed

- remove unsafe code from the epoll, kqueue, and IOCP implementations (#112)
- panic on event loop select errors
- refine the kqueue select implementation
- make the selector and several internal structs crate-private

### Removed

- remove the unsafe `AtomicOption::unsync_store` API

## [0.3.47] - 2024-10-26

### Added

- add `Config::set_timeout_ns` and `Config::set_worker_pin` options
- add `spawn_unsafe_builder` for scoped coroutines
- add the `rand_work_steal` and `crossbeam_queue_steal` features

### Changed

- rework the work-stealing scheduler, limiting stealing to at most 3 workers
- use `Box<Thread>` in the spsc blocker
- update `windows-sys` to 0.59
- bump `may_queue` to 0.1.23

### Removed

- remove the nightly-only `thread_local` implementation

### Fixed

- fix timer and duration conversions for kqueue and the timeout list
- fix an unsoundness in `may_queue` (#110)

## [0.3.46] - 2024-07-25

### Changed

- store the IO flag as an `AtomicUsize`
- make `AtomicOption` const-constructible
- remove the `?Sized` bound from the `Mutex` `Default` implementation
- update dependencies and fix nightly/no-default-features builds

### Fixed

- refine coroutine cancellation and clear the pending IO cancel when the coroutine is resumed

## [0.3.45] - 2024-03-04

### Changed

- update `generator` to 0.8
- enable `SO_REUSEPORT` on unix TCP listeners

## [0.3.44] - 2024-03-04

### Added

- port the Windows overlapped IO implementation from `miow`, including IOCP, pipes, UDP, accept, connect, and socket read/write/peek

### Changed

- bump `may_queue` to 0.1.22

### Fixed

- fix IO cancellation on Windows
- fix the mpsc queue length calculation

## [0.3.43] - 2024-02-28

### Added

- add the `loop_select!` macro (#102)
- add `peek` for TCP and unix streams (#106)

### Changed

- update `generator` to 0.7.6 and fix `yield_from_gen`
- refine the unsafe scope of the `select!` macros (#105)
- update `nix` to 0.27
- use stable `likely`/`unlikely`
- document aarch64 macOS support (#104)

## [0.3.42] - 2023-03-07

### Added

- allow selecting a scheduler thread with `Builder::id`

### Changed

- refine `Mutex::try_lock`
- update `socket2` to 0.5

### Fixed

- fix documentation

## [0.3.41] - 2023-02-23

### Added

- add the `inner_cache` feature to `may_queue`'s spsc queue

### Changed

- run IO coroutines directly when work stealing is disabled
- schedule spawned coroutines on the current scheduler

### Removed

- remove `Clone` from the spsc sender

### Fixed

- fix `io_timeout` for kqueue
- fix the parked coroutine store

## [0.3.40] - 2023-02-15

### Changed

- use an spsc queue when the `work_steal` feature is disabled

## [0.3.39] - 2023-02-15

### Added

- add the `work_steal` feature, enabled by default

### Changed

- avoid stealing from the current worker's own queue
- refine running of queued tasks

## [0.3.38] - 2023-02-13

### Added

- implement `RefUnwindSafe` for the mpsc queue

### Changed

- use `spin_loop` instead of `backoff`
- use `compare_exchange_weak` for bulk pop
- update `core_affinity` to 0.8
- bump `may_queue` to 0.1.19

### Removed

- remove unused queue implementations

## [0.3.37] - 2023-02-06

### Changed

- use delay drop for spsc and update the spsc blocker
- don't keep a minimum number of items when stealing

### Fixed

- fix `is_empty` for the unordered mpsc queue

## [0.3.36] - 2023-01-31

### Added

- add an unordered mpsc queue
- add a `clear` API for `AtomicOption`
- implement `AsIoData` for `SplitIo`

### Changed

- reduce `swap` calls and don't steal all available items
- depend on `crossbeam-utils` instead of `crossbeam`
- bump `may_queue` to 0.1.16

## [0.3.35] - 2023-01-20

### Changed

- add a fast blocking path and optimize spsc without timeouts
- add fast bulk pop for mpsc
- make `spmc::len()` unsafe
- use safe block index calculations

### Fixed

- add ABA checks for spmc local pop

## [0.3.34] - 2023-01-16

### Added

- add an mpsc queue with bulk pop and peek

### Changed

- use the mpsc queue for the scheduler and remove seg queue usage
- change the default coroutine pool size to 1000
- refine the scheduler and spmc ordering
- bump `may_queue` to 0.1.13

## [0.3.33] - 2023-01-08

### Changed

- refine spmc `len`, `drop`, and bulk pop
- enqueue IO tasks through the scheduler
- remove the 64-worker cap from the default worker count
- bump `may_queue` to 0.1.12

### Fixed

- fix ABA problems in the spmc queue

## [0.3.32] - 2023-01-05

### Added

- add an spmc queue with `Local`/`Steal` and bulk pop

### Changed

- use spmc `Local`/`Steal` queues for the scheduler
- use `AtomicCell` for `AtomicOption`
- reduce eventfd reads in the epoll event loop
- bump `may_queue` to 0.1.11

## [0.3.31] - 2022-12-30

### Changed

- refine the spsc queue and its blocking behavior
- bump `may_queue` to 0.1.10

## [0.3.30] - 2022-12-29

### Added

- add more spsc/mpsc queue implementations

### Changed

- move the queue implementations into `may_queue`
- use an mpsc seg queue for the scheduler
- use bulk pop to free unused IO objects

### Removed

- remove the IO slot

## [0.3.29] - 2022-12-27

### Changed

- pin worker threads to CPU cores
- refine `wait_io` with `yield_with_io`
- refine epoll deregistration
- refine global queue collection

## [0.3.28] - 2022-12-22

### Changed

- remove the 64-thread restriction
- keep running when an epoll select fails

### Fixed

- don't set `SO_REUSEPORT` when binding TCP listeners
- don't use `EPOLL_CLOEXEC`

## [0.3.27] - 2022-12-15

### Changed

- use a tokio-style queue for scheduling
- increase the local queue size to 1024
- limit the IO schedule size
- use a `Cell<usize>` for the worker id

## [0.3.26] - 2022-12-11

### Changed

- refine the `spawn` implementation
- use crossbeam's `Injector` instead of `SegQueue`

### Removed

- remove `ParkStatus`

## [0.3.25] - 2022-12-08

### Added

- add the `io_cancel` feature gate (#100)
- add the `io_timeout` feature gate for Linux IO timeouts
- add mutable access to the inner IO object
- implement `SplitIo` for unix streams and move it to `may::io`

### Changed

- enable `wait_io` for threads
- refine the scheduler, local run queue, and coroutine pool
- refine coroutine prefetch

### Removed

- remove nonblocking IO support in favor of inner IO handling

## [0.3.24] - 2022-11-25

### Added

- support splitting IO objects (#97)
- add `WaitIoWaker` and wakeup support for `WaitIo`
- expose `IoData`

### Changed

- use crossbeam `SegQueue`

### Fixed

- fix the Windows split IO issue

## [0.3.23] - 2022-11-17

### Changed

- unify thread and coroutine IO handling (#96)
- switch internal blocking primitives to `parking_lot`
- update `miow`
- move wakeup logs to trace level

### Fixed

- fix an IO file descriptor leak (#99)
- fix the `yield_with_io` issue

## [0.3.22] - 2022-07-17

### Removed

- remove the panic filter now that `generator` handles it

### Fixed

- fix clippy warnings and refine code

## [0.3.21] - 2022-03-30

### Added

- export `atomic_option::PointerType`

### Fixed

- avoid triggering a panic while already panicking
- fix typos

## [0.3.20] - 2022-01-28

### Changed

- limit the default number of workers to 64
- use `panic_any` for panic propagation
- enable GitHub Actions
- update `nix` to 0.21

### Fixed

- fix the timer list bug
- fix Windows compilation

## [0.3.19] - 2021-04-01

### Changed

- update `generator` to 0.7 and support aarch64
- make the generator return type `Send`
- use `min_specialization` instead of `specialization` on nightly
- use the `rustversion` crate
- update dependencies

### Fixed

- fix the queue send bound (#88)

## [0.3.18] - 2020-06-19

### Added

- export `Coroutine`
- add cancellation logic for `wait_io`

### Changed

- use `AtomicCell` instead of `AtomicOption` in some cases
- refine the `cqueue` example

### Fixed

- clear the cancel bit only on unix

## [0.3.17] - 2020-02-16

### Added

- add `WaitIo` support for Linux

### Changed

- refine mpsc atomic ordering

## [0.3.16] - 2020-02-07

### Fixed

- fix the timer list install issue

## [0.3.15] - 2020-02-04

### Changed

- wake idle worker threads every second to look for work (#77)
- use a monotonic clock to calculate timeouts
- update dependencies

### Removed

- remove unused code and `extern crate` declarations

## [0.3.14] - 2019-10-24

### Changed

- run coroutines directly in the timer thread
- steal from the global queue last
- update the stack size debug output
- bump `may_queue` to 0.1.7

### Removed

- remove the IO event loop schedule policy

## [0.3.13] - 2019-10-22

### Changed

- update scheduler, merge io workers and normal workers

## [0.3.5] - 2019-02-15

`MAY` 0.3.5 use crossbeam work stealing deque for scheduler

### Added

- add syn_flag primitive

### Changed

- optimize some code
- scheduler update support work stealing (#49)

### Fixed

- remove clippy warnings
- fix cancel tricky bug

## [0.3.0] - 2016-12-29

`MAY` 0.3.0 improve performance and add some new features

### Added

- add https server example
- add websocket server example
- support CoIo as a generic wrapper for normal io object (#22)
- support unix socket (#17)

### Changed

- replace net2 dependency with socket2 (#21)
- improve performance for getting scheduler instance

### Fixed

- fix bugs

## [0.2.0] - 2017-12-29

`MAY` 0.2.0 focus on changing the `spawn` APIs to unsafe so that apply rust safety rules. And this is a breaking change to `v0.1.0`

### Added

- add `go!` macro for ease of use 'spawn' APIs to avoid writing `unsafe` block explicitly
- add simple http server example

### Changed

- all the `spawn` APs are declared with `unsafe` for `TLS` access and stack exceed limitations 
- improve documentation

### Removed

- remove `unsafe` code for `MAY` configuration

## [0.1.0] - 2017-12-22

`MAY` 0.1.0 is the first public release.

### Added

- This release supports x86_64 Linux/MacOs/Windows platforms.
- Both stable and night rust compilation are supported.
