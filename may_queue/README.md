# may_queue

[![Crates.io](https://img.shields.io/crates/v/may_queue.svg)](https://crates.io/crates/may_queue)
[![Documentation](https://img.shields.io/badge/doc-may_queue-green.svg)](https://docs.rs/may_queue)

Lock-free queues used by [may](https://github.com/Xudong-Huang/may).

`may_queue` provides unbounded block-based queues with split `Sender`/`Receiver`
handles (or a shared `Queue` for MPMC), batch popping, and supporting
synchronization primitives. It has no dependency on `may` itself and can be
used standalone.

## Queue types

| Module | Pattern | Handles | Notes |
|---|---|---|---|
| [`spsc`](src/spsc.rs) | Single producer, single consumer | `Sender`, `Receiver` (not cloneable) | `Receiver::peek`/`peek_with`, `bulk_pop` |
| [`mpsc`](src/mpsc/mod.rs) | Multi-producer, single consumer | Cloneable `Sender`, `!Sync` `Receiver` | `Receiver::peek`/`peek_with`, `bulk_pop` |
| [`spmc`](src/spmc/mod.rs) | Single producer, multi-consumer | `!Sync` `Sender`, cloneable `Receiver` | `bulk_pop`; `Local`/`Steal` work-stealing run queues |
| [`mpmc`](src/mpmc.rs) | Multi-producer, multi-consumer | Shared `Queue` (no split handles) | `push`, `pop`, `bulk_pop`; `Send + Sync` for `T: Send` |
| [`mpsc_list_v1`](src/mpsc_list_v1.rs) | Multi-producer, single consumer | `Sender`, `Receiver`, removable `Entry` | Linked list with `Entry::remove`, `Receiver::pop_if`, `peek_with` |
| [`atomic_option`](src/atomic_option.rs) | — | — | Lock-free `AtomicOption<T>` slot (`some`, `store`, `take`, `swap`, `clear`) |

All queues are unbounded and store values in linked blocks. `Queue::new` is a
`const fn` across `spsc`, `mpsc`, `spmc`, and `mpmc` — blocks are allocated
lazily on the first `push`, so queues can be placed in `static`s with zero
allocation if never pushed to. `bulk_pop` returns a `SmallVec<[T; BLOCK_SIZE]>`
holding up to one block's worth of values inline, so calling it with a large
`T` on a small stack can use significant stack space.

`bulk_pop` briefly pauses before copying a small non-empty partial batch
(`len < BLOCK_SIZE`) to avoid bouncing the current slot cache line with a tight
producer; empty returns and full-block batches are not delayed, and the delay
is shared by all block queues. `mpsc::Queue::bulk_pop_no_delay` exposes the
same batch pop without that pause for latency-sensitive callers (for example a
scheduler draining small batches of tasks); `spmc::Steal::steal_into` uses the
undelayed path internally.

## Quick start

### MPSC channel

```rust
use may_queue::mpsc;

let (tx, rx) = mpsc::channel();

tx.push(1);
tx.push(2);

assert_eq!(rx.pop(), Some(1));
assert_eq!(rx.pop(), Some(2));
assert_eq!(rx.pop(), None);
```

`Sender` is cloneable, `Send`, and `Sync` for `T: Send`, so producers can share
it across threads. `Receiver` is `Send` but `!Sync`, keeping a single consumer.

### SPMC channel

```rust
use may_queue::spmc;

let (tx, rx) = spmc::channel();

tx.push(10);
tx.push(20);

let rx2 = rx.clone();
assert_eq!(rx.pop(), Some(10));
assert_eq!(rx2.pop(), Some(20));
```

`Sender` is `!Sync` to enforce a single producer; `Receiver` is cloneable and
supports concurrent `pop`/`bulk_pop`.

### MPMC queue

```rust
use may_queue::mpmc;

let q = mpmc::Queue::new();

q.push(100);
q.push(200);

assert_eq!(q.pop(), Some(100));
assert_eq!(q.pop(), Some(200));
assert_eq!(q.pop(), None);
```

`Queue` is `Send` and `Sync` for `T: Send`, so producers and consumers can
share it directly across threads (like `crossbeam_queue::SegQueue`), or place
it in a `static` (`static Q: mpmc::Queue<i32> = mpmc::Queue::new();`); there
are no split `Sender`/`Receiver` handles.

### Local run queues for work stealing

```rust
use may_queue::spmc;

let (steal, local) = spmc::local();
let (_steal2, dst) = spmc::local();

local.push_back(1);
local.push_back(2);
local.push_back(3);

assert!(steal.has_tasks());
assert_eq!(local.pop(), Some(1));
assert_eq!(steal.steal_into(&dst), Some(3));
assert_eq!(dst.pop(), Some(2));
```

`Local` is `!Sync` and is owned by one thread at a time; `Steal` can be shared
and used to steal tasks into another `Local`. `steal_into` uses the undelayed
batch pop path, since a thief usually steals a small batch and should not pause
before running the stolen task.

## Safety

For `spsc`/`mpsc`/`spmc`, prefer the split `Sender`/`Receiver` handles for safe
concurrent use. The raw `Queue` types expose some single-producer/single-consumer
operations as `unsafe fn` or keep the queue `!Sync`:

- `spmc::Queue::push` is `unsafe` (single producer); use `Sender::push` or
  `Local::push_back`.
- `mpsc::Queue::pop`/`bulk_pop`/`bulk_pop_no_delay`/`peek` are `unsafe`
  (single consumer); use the `Receiver` methods.
- `spsc::Queue` is `!Sync` and has no split handles of its own; use
  `spsc::channel()`/`Queue::split()`.

`mpmc::Queue::push`/`pop`/`bulk_pop` are safe for concurrent producers and
consumers; unlike `mpsc`/`spmc`, the raw `mpmc::Queue` has no single-producer
or single-consumer restriction.

`len`/`is_empty` are approximate under concurrency. See the crate and module
documentation for the exact contracts.

## Feature flags

- `inner_cache` (default): cache producer-side block pointers in `spsc` queues
  to avoid reloading them on every push.
- `adaptive_bulk_delay` (default): progress-adaptive small-batch pause in
  `bulk_pop` to avoid bouncing slot cache lines with a streaming producer.
- `ring`: use the ring-index plus block-hint `mpsc`/`spmc` backends
  instead of the default packed-pointer `legacy` backends.

By default `mpsc` and `spmc` use the packed-pointer `legacy` backends on all
targets (the fastest measured implementation). They pack a block pointer, slot
id, and switch bit into one atomic word (the `spmc` head also carries a
`has_next` hint on 64-bit targets); the accepted provenance/pointer-ABA
caveats are documented in the crate and module docs. The `ring` feature selects
the ring-index backends for `mpsc`/`spmc`, which only use `usize` atomics and
avoid pointer packing. `mpmc` always uses a hybrid backend: a ring-index plus
block-hint head (avoiding head pointer ABA) and a packed-pointer tail.

## Testing

```sh
cargo test -p may_queue
cargo test -p may_queue --features ring
cargo +nightly miri test -p may_queue --lib
```

## License

Licensed under either of [Apache License, Version 2.0](http://www.apache.org/licenses/LICENSE-2.0)
or [MIT license](http://opensource.org/licenses/MIT) at your option.
