## Unreleased

* wrap `mpsc`/`spmc` queue indices within the `0..TAIL_SWITCH`/`0..HEAD_SWITCH` ring instead of colliding with the switch bit, use ring-distance checks for empty/len/bulk pops, and add wrap tests
* rename the internal `mpsc` head position type from `Position` to `Head`
* remove the unused `mpsc_list` module
* add `Sender`/`Receiver` split halves and `channel` to `spmc`: the non-cloneable `Sender` pushes through `&mut self`, while the cloneable `Receiver` supports concurrent `pop`/`bulk_pop`
* add `Sender`/`Receiver` split halves and `channel` to `mpsc`: `Sender` is cloneable, `Send`, and `Sync` for `T: Send`, while `Receiver` is `!Sync` and exposes safe `pop`/`bulk_pop`/`peek`
* remove the consumer-only `mpsc::Queue::peek` API and its private block helper
* remove the unsafe `spsc::Queue::peek` and add a safe `spsc::Receiver::peek` method
* add stable `spsc` tests for `Receiver::peek` and for dropping a non-empty queue across blocks
* handle `usize` index wrap in `spsc::Queue::bulk_pop` without overflow or underflow, and add wrap tests for `pop` and `bulk_pop`
* cache-pad the `spsc` head position so consumer head updates do not false-share with the producer-only `inner_cache` fields
* remove the redundant release fence from `spsc` pushes; the release store on `tail.index` already publishes the slot write
* fix the unused `std::ptr` import warning when `may_queue` is built without the `inner_cache` feature
* note that `spsc::Queue::len`/`is_empty` are approximate under concurrency, and warn about the inline `SmallVec` stack cost of `spsc::bulk_pop`
* make `may_queue::spsc::Queue` `!Sync` so safe code cannot run multiple producers or consumers, and implement `Send` for the split `Sender`/`Receiver` halves for any `T: Send`
* optimize the `mpsc` block-boundary handoff by separating the tail index and block hint onto different cache lines, publishing the last slot after releasing the switch, and preallocating the next-next block from the slot-0 producer (with a boundary fallback) so the last-slot producer normally performs no allocation
* fix `mpsc` tail ABA and stale tail-block reads: track the tail with a monotonic index plus a block hint (switch bit at block boundaries), remove the `BlockNode::start` field and tail-block snapshot dereference, and use the top bit of `usize` for portability
* mark `mpsc::Queue::pop`/`bulk_pop` unsafe and document their single-consumer requirement; update internal callers to uphold and document it
* add stable `spmc` tests for block boundaries, bulk popping, value drops, and concurrent local/steal stress; tighten `spmc` docs and add debug assertions/backoff in `bulk_pop`
* fix `spmc::Steal::steal_into` self-steal detection to compare the shared `Queue` allocation with `Arc::ptr_eq` instead of comparing the handle addresses
* make `spmc::Queue::len` safe by reading the monotonic head/tail indices directly, and document that the result is approximate under concurrency
* track the `spmc` head as a monotonic index with a separate block-pointer hint (updated under a rare block-switch flag), eliminating the head pointer ABA race without deferred reclamation, per-pop table lookups, or pointer tagging; use the top bit of `usize` for the switch flag so 32-bit targets compile
* mark `spmc::Queue::push` unsafe and document its single-producer requirement; `Local::push_back` remains the safe entry point
* store the `spmc` tail as a monotonic index atomic plus a producer-only block pointer, removing the torn `tail.index`/`tail.block` snapshots and the 10ms post-CAS sleep loops in `pop`/`bulk_pop`
* simplify the sync `Mutex`/`RwLock` waiter handling by sharing the FIFO wait queue and waiter-side cancel hand-off, and drop the redundant `OnceLock` around the mutex waiter queue (internal cleanup, no API change)
* simplify the `spsc` channel's waiter handling by reusing the shared `sync::Blocker` parker and a unified `recv` wait loop instead of the private tagged-pointer blocker and wait-source event types (internal cleanup, no API change)
* share the waiter submit helpers across the unix, Linux `io_uring` and Windows I/O adapters and simplify the UDS/pipe adapters on top of them (internal cleanup, no API change)
* update `generator` to 0.8.17 to pick up the fix for the Windows stack guard page size
* add `may::os::windows::net::{UnixStream, UnixListener, SocketAddr}` for Windows Unix domain sockets (Windows 10 version 1803 or later), backed by overlapped `ConnectEx`/`AcceptEx` and IOCP with coroutine-aware connect/accept, `io_timeout`, `io_cancel`, `SplitIo`, and `AsRawSocket` conversions; Windows supports only stream sockets with pathname addresses, so there is no `UnixDatagram`, `pair()`, or abstract namespace
* reject Windows `CoIo` regular files opened without `FILE_FLAG_OVERLAPPED` with `InvalidInput` at `CoIo::new` (queried with `NtQueryInformationFile(FileModeInformation)`, since Win32 has no equivalent query), instead of failing later with `ERROR_INVALID_PARAMETER` from the completion port registration
* support regular files in Windows `CoIo`: disk handles are tracked as a sequential offset and each `OVERLAPPED` request carries it (pipes ignore it); end-of-file completions read as zero bytes, and `into_inner` syncs the handle's file pointer to the reached position; add regular-file tests and the `windows_file_read`/`windows_file_copy` examples
* fix a Windows io busy loop when an IOCP completion resumes the coroutine before `subscribe` returns: waiters are no longer moved out of their stack slot in `done` and drop their `DelayDrop` guard first, so the concurrent guard drop is observed instead of spinning in `yield_now`; add a deterministic regression test for the concurrent-resume race
* apply the same waiter-race fix to the Linux `io_uring` adapters (keep waiters in place across `done` and drop `DelayDrop` first), covering cross-shard submissions from the plain-thread/proxy and timer-thread paths; add a matching concurrent-resume regression test
* fold the panic payload slot into `Join`, removing the extra `Arc<AtomicOption<...>>` allocation per spawned coroutine (internal cleanup, no API change)
* make the `JoinHandle` constructor a crate-private `JoinHandle::new` instead of a free `make_join_handle` function (internal cleanup, no API change)
* make `JoinHandle` `Send + Sync` regardless of the result type `T`, matching `std::thread::JoinHandle`; every spawn API still requires `T: Send`
* update `rcu_cell` to 1.3.4 and clear the io_uring active-request slot with its safe `RcuWeak::compare_exchange_raw` (the exact 1.2.5 pin is no longer needed); update `windows-sys` to 0.101
* treat the generator's forced unwind of a dropped suspended coroutine as a coroutine cancellation, so the stack-local guards it drops do not poison the sync primitives (the existing `generator = "0.8.12"` requirement picks up the generator behavior automatically)
* detect a coroutine stack overflow from the `StackErr` the coroutine ended with, so the process always exits with `stack overflow detected`; the stack usage sample alone missed overflows whose frames did not write the bottom of the stack, and the process kept running with an abandoned coroutine
* update `generator` to 0.8.16 and detect stack overflows solely with `Generator::is_overflowed`, dropping the stack usage sample check, so a body that panics with `StackErr` is not mistaken for an overflow; stack usage is now only queried for the debug print, not on every coroutine completion; run the stack-overflow test on Windows as well
* simplify the internal io waiter types: remove the `OptionCell` wrapper, make every waiter's `done` consume `self`, and unify the connect `check_connected` interface across backends (internal cleanup, no API change)
* store `EventSubscriber`'s event source as a thin pointer plus a type-erased subscribe function, removing the `transmute` lifetime erasure from the `yield_with` helpers (internal cleanup, no API change)
* enable `#![deny(missing_docs)]` and document the remaining public API items (documentation only, no API change)

## v0.3.53

This release adds the completion-based `io_uring` I/O backend for Linux and regular-file access through `CoIo`.

* add a completion-based Linux `io_uring` I/O backend behind the opt-in `io_uring` feature: TCP/UDP/Unix-domain sockets, `CoIo`, `SplitIo`, io timeouts, cancellation and `WaitIo`, with one ring per worker, batched same-shard submission and an eventfd wakeup poll (requires Linux 5.11+ and Rust 1.84+ with the feature enabled)
* always submit regular-file and block-device reads/writes to the ring in `CoIo`; these fds ignore `O_NONBLOCK`, so the fast path that sockets and pipes use would block the worker thread
* add `Config::set_io_uring_ring_entries`/`get_io_uring_ring_entries` and the `uring_file_read`/`uring_file_copy` parallel file I/O examples
* add io_uring integration and stress tests and a dedicated Linux CI job; pin `rcu_cell` to 1.2.5 for the `RcuWeak` API the backend uses

## v0.3.52

This release hardens the IO and timer paths and overhauls the synchronization primitives.

* rework the unix reactor: share one dispatch loop between epoll and kqueue, retry selector waits on `EINTR`, and wake the selector that owns a deregistered fd
* use a high-resolution waitable timer on Windows and a libdispatch semaphore parker on macOS; fix IO timer and cancellation races, and saturate timer deadline arithmetic
* deregister an fd from the selector before closing it, and don't deregister an existing fd when epoll `ADD` fails
* fail a concurrent wait on the same IO object with an io error instead of stranding the earlier coroutine
* overhaul `Mutex`, `RwLock`, `Condvar`, `Barrier`, `WaitGroup`, `Semphore`/`Semaphore`, `SyncFlag`, and the `spsc`/`mpsc`/`mpmc` channels: close cancel/hand-off races, fix poison and release-chain recursion, and align the public APIs with `std::sync`
* add `Receiver::recv_timeout` to `spsc`, make channel waits cancellation points, make `mpsc::Receiver` `!Sync`, and fix disconnect/notification races
* make scoped coroutines compatible with `std::thread::scope`; export `Scope` and `ScopedJoinHandle`
* improve the scheduler: exhaustive randomized work stealing (`rand_work_steal` is folded into `work_steal`), coalesced global-queue wakeups, bounded local-queue drains, and out-of-range `Builder::id` rejection
* catch panics in worker and timer threads, publish the scheduler only after startup succeeds, and fix coroutine-local type safety
* raise the default coroutine stack size to 64KB to leave room for cancellation unwinds
* update `may_queue` to 0.2.0, with miri fixes, safer block allocation/teardown, and `AtomicOption`-backed mpsc list nodes
* update `generator` to 0.8.12, `parking_lot` to 0.13, `socket2` to 0.6, `windows-sys` to 0.61, and `nix` to 0.32; improve the sync, IO, and stack-size documentation

## v0.3.51

* version bump only

## v0.3.50

* fix unix read paths for the newer `nix` `AsFd` API
* fix a wrong struct offset on windows
* fix clippy warnings and formatting

## v0.3.49

* log an error instead of panicking when the event loop select fails
* remove the mutex from `CondVar` and use a `VecDeque` for its wait list
* mark `init_scheduler` as cold

## v0.3.48

* remove unsafe code from the epoll, kqueue, and IOCP implementations (#112)
* add `sync::WaitGroup` ported from `crossbeam-utils` (#103)
* add `sync::Barrier` ported from the standard library (#103)
* remove the unsafe `AtomicOption::unsync_store` API
* panic on event loop select errors
* refine the kqueue select implementation
* make the selector and several internal structs crate-private
* add a benchmark comparison against crossbeam queues

## v0.3.47

* add `Config::set_timeout_ns` and `Config::set_worker_pin` options
* add `spawn_unsafe_builder` for scoped coroutines
* rework the work-stealing scheduler, limiting stealing to at most 3 workers
* add the `rand_work_steal` and `crossbeam_queue_steal` features
* fix timer and duration conversions for kqueue and the timeout list
* use `Box<Thread>` in the spsc blocker
* update `windows-sys` to 0.59
* fix an unsoundness in `may_queue` (#110)
* remove the nightly-only `thread_local` implementation
* bump `may_queue` to 0.1.23

## v0.3.46

* refine coroutine cancellation and clear the pending IO cancel when the coroutine is resumed
* store the IO flag as an `AtomicUsize`
* make `AtomicOption` const-constructible
* remove the `?Sized` bound from the `Mutex` `Default` implementation
* update dependencies and fix nightly/no-default-features builds

## v0.3.45

* update `generator` to 0.8
* enable `SO_REUSEPORT` on unix TCP listeners

## v0.3.44

* port the Windows overlapped IO implementation from `miow`, including IOCP, pipes, UDP, accept, connect, and socket read/write/peek
* fix IO cancellation on Windows
* fix the mpsc queue length calculation
* bump `may_queue` to 0.1.22

## v0.3.43

* update `generator` to 0.7.6 and fix `yield_from_gen`
* add the `loop_select!` macro (#102)
* add `peek` for TCP and unix streams (#106)
* refine the unsafe scope of the `select!` macros (#105)
* update `nix` to 0.27
* use stable `likely`/`unlikely`
* document aarch64 macOS support (#104)

## v0.3.42

* allow selecting a scheduler thread with `Builder::id`
* refine `Mutex::try_lock`
* update `socket2` to 0.5
* fix documentation

## v0.3.41

* add the `inner_cache` feature to `may_queue`'s spsc queue
* run IO coroutines directly when work stealing is disabled
* schedule spawned coroutines on the current scheduler
* remove `Clone` from the spsc sender
* fix `io_timeout` for kqueue
* fix the parked coroutine store

## v0.3.40

* use an spsc queue when the `work_steal` feature is disabled

## v0.3.39

* add the `work_steal` feature, enabled by default
* avoid stealing from the current worker's own queue
* refine running of queued tasks

## v0.3.38

* remove unused queue implementations
* use `spin_loop` instead of `backoff`
* use `compare_exchange_weak` for bulk pop
* update `core_affinity` to 0.8
* implement `RefUnwindSafe` for the mpsc queue
* bump `may_queue` to 0.1.19

## v0.3.37

* fix `is_empty` for the unordered mpsc queue
* use delay drop for spsc and update the spsc blocker
* don't keep a minimum number of items when stealing

## v0.3.36

* add an unordered mpsc queue
* add a `clear` API for `AtomicOption`
* implement `AsIoData` for `SplitIo`
* reduce `swap` calls and don't steal all available items
* depend on `crossbeam-utils` instead of `crossbeam`
* bump `may_queue` to 0.1.16

## v0.3.35

* add a fast blocking path and optimize spsc without timeouts
* add fast bulk pop for mpsc
* make `spmc::len()` unsafe
* use safe block index calculations
* add ABA checks for spmc local pop

## v0.3.34

* add an mpsc queue with bulk pop and peek
* use the mpsc queue for the scheduler and remove seg queue usage
* change the default coroutine pool size to 1000
* refine the scheduler and spmc ordering
* bump `may_queue` to 0.1.13

## v0.3.33

* fix ABA problems in the spmc queue
* refine spmc `len`, `drop`, and bulk pop
* enqueue IO tasks through the scheduler
* remove the 64-worker cap from the default worker count
* bump `may_queue` to 0.1.12

## v0.3.32

* add an spmc queue with `Local`/`Steal` and bulk pop
* use spmc `Local`/`Steal` queues for the scheduler
* use `AtomicCell` for `AtomicOption`
* reduce eventfd reads in the epoll event loop
* bump `may_queue` to 0.1.11

## v0.3.31

* refine the spsc queue and its blocking behavior
* bump `may_queue` to 0.1.10

## v0.3.30

* move the queue implementations into `may_queue`
* add more spsc/mpsc queue implementations
* use an mpsc seg queue for the scheduler
* use bulk pop to free unused IO objects
* remove the IO slot

## v0.3.29

* pin worker threads to CPU cores
* refine `wait_io` with `yield_with_io`
* refine epoll deregistration
* refine global queue collection

## v0.3.28

* remove the 64-thread restriction
* keep running when an epoll select fails
* don't set `SO_REUSEPORT` when binding TCP listeners
* don't use `EPOLL_CLOEXEC`

## v0.3.27

* use a tokio-style queue for scheduling
* increase the local queue size to 1024
* limit the IO schedule size
* use a `Cell<usize>` for the worker id

## v0.3.26

* refine the `spawn` implementation
* remove `ParkStatus`
* use crossbeam's `Injector` instead of `SegQueue`

## v0.3.25

* add the `io_cancel` feature gate (#100)
* add the `io_timeout` feature gate for Linux IO timeouts
* enable `wait_io` for threads
* add mutable access to the inner IO object
* remove nonblocking IO support in favor of inner IO handling
* implement `SplitIo` for unix streams and move it to `may::io`
* refine the scheduler, local run queue, and coroutine pool
* refine coroutine prefetch

## v0.3.24

* support splitting IO objects (#97)
* add `WaitIoWaker` and wakeup support for `WaitIo`
* expose `IoData`
* use crossbeam `SegQueue`
* fix the Windows split IO issue

## v0.3.23

* unify thread and coroutine IO handling (#96)
* fix an IO file descriptor leak (#99)
* fix the `yield_with_io` issue
* switch internal blocking primitives to `parking_lot`
* update `miow`
* move wakeup logs to trace level

## v0.3.22

* remove the panic filter now that `generator` handles it
* fix clippy warnings and refine code

## v0.3.21

* avoid triggering a panic while already panicking
* export `atomic_option::PointerType`
* fix typos

## v0.3.20

* fix the timer list bug
* limit the default number of workers to 64
* use `panic_any` for panic propagation
* enable GitHub Actions
* update `nix` to 0.21
* fix Windows compilation

## v0.3.19

* fix the queue send bound (#88)
* update `generator` to 0.7 and support aarch64
* make the generator return type `Send`
* use `min_specialization` instead of `specialization` on nightly
* use the `rustversion` crate
* update dependencies

## v0.3.18

* export `Coroutine`
* add cancellation logic for `wait_io`
* use `AtomicCell` instead of `AtomicOption` in some cases
* clear the cancel bit only on unix
* refine the `cqueue` example

## v0.3.17

* add `WaitIo` support for Linux
* refine mpsc atomic ordering

## v0.3.16

* fix the timer list install issue

## v0.3.15

* wake idle worker threads every second to look for work (#77)
* use a monotonic clock to calculate timeouts
* remove unused code and `extern crate` declarations
* update dependencies

## v0.3.14

* run coroutines directly in the timer thread
* remove the IO event loop schedule policy
* steal from the global queue last
* update the stack size debug output
* bump `may_queue` to 0.1.7

## v0.3.13

* update scheduler, merge io workers and normal workers


## v0.3.5

`MAY` 0.3.5 use crossbeam work stealing deque for scheduler

* remove clippy warnings
* optimize some code
* fix cancel tricky bug
* add syn_flag primitive
* scheduler update support work stealing (#49)

## v0.3.0

`MAY` 0.3.0 improve performance and add some new features

* fix bugs
* add https server example
* add websocket server example
* replace net2 dependency with socket2 (#21)
* improve performance for getting scheduler instance
* support CoIo as a generic wrapper for normal io object (#22)
* support unix socket (#17)


## v0.2.0

`MAY` 0.2.0 focus on changing the `spawn` APIs to unsafe so that apply rust safety rules. And this is a breaking change to `v0.1.0`

* all the `spawn` APs are declared with `unsafe` for `TLS` access and stack exceed limitations 
* add `go!` macro for ease of use 'spawn' APIs to avoid writing `unsafe` block explicitly
* add simple http server example
* remove `unsafe` code for `MAY` configuration
* improve documentation

## v0.1.0

`MAY` 0.1.0 is the first public release.

* This release supports x86_64 Linux/MacOs/Windows platforms.
* Both stable and night rust compilation are supported.
