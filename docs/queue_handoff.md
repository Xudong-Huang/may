# may_queue queue redesign handoff

Date: 2026-12-20
Branch: `queue-redesign`
Latest queue code commit: `5309904`
Latest docs/changelog commit: `6cebffe`

## 2026-12-22 mpmc update

`may_queue/src/mpmc` is split into `mpmc/mod.rs` (constants, `Default`,
shared stable tests and nightly benches) plus two backends selected by the
`ring` feature (`legacy` is the default):

- `mpmc/legacy.rs` (default): ring-index + block-hint head (like the ring
  backend) and packed-pointer tail. The tail packs `(block | id)` with the
  `SWITCH` bit just above the slot id (blocks are 128-byte aligned so that
  bit is free), and `Head`/`Tail` each carry a separate `start` atomic
  tracking the block's global start index so `len`/`is_empty` never
  dereference a block loaded from the tail snapshot or head block hint.
  `Head` CASes a ring `index` (`0..HEAD_HAS_NEXT`, with `HEAD_SWITCH` and
  `HEAD_HAS_NEXT` flags in the top two bits) plus a `block` hint; the
  ring-index head fixes a crash found in the long-running `mpmc_stress`
  example after `93bc370`: a stale packed `(block, id)` head word could
  match a recycled block address and let a `pop`/`bulk_pop` snapshot computed
  against an old tail claim slots past the current tail, so the head
  overtook the tail and crossed into a block whose `next` pointer was not
  installed yet (null dereference) or read slots before producers published
  them. The tail's packed-pointer ABA remains benign on hardware (a matching
  stale tail CAS still claims the current tail position's next push slot),
  with the accepted provenance/Miri caveat. `BlockNode` adds
  `used: AtomicUsize` (initialized to `BLOCK_SIZE`) alongside `data`, `next`,
  `start`, and `spare: AtomicPtr<BlockNode<T>>`. `push` CASes the tail word;
  the slot-0 producer allocates the next-next block into the current block's
  `spare` slot (it never touches the next block), and the last-slot producer
  moves `spare` into `next.next` (allocating a fallback if slot 0 was
  delayed) before publishing the new block start and next block pointer while
  the switch bit is set and marking the last slot ready. Any leftover
  `spare` block is freed with its block. This spare indirection fixes a
  use-after-free found with ASan in the concurrent `bulk_4p4c` bench:
  consumers can claim past a stalled unpublished slot and free the next block
  while a delayed slot-0 producer was still about to write `next.next`. A
  first fix that removed slot-0 preallocation was correct but roughly 1.5-2x
  slower on multi-producer benches because every block boundary allocated
  while holding the tail switch. `pop`/`bulk_pop` wait for any head or
  tail switch bit to clear, then CAS the head index to claim one slot or a
  contiguous range within the head block up to the tail position, move the
  head under the switch bit at the block boundary, wait for the slot `ready`
  flag (`Release`/`Acquire`), and free the block when `mark_slots_read`
  reaches zero. The last-slot consumer owns the head handoff; the consumer
  that reads the last unread slot frees the block. `Drop` drains item-wise
  and frees the remaining block chain from the head block (including any
  leftover `spare` blocks). The head ring wraps at `HEAD_HAS_NEXT` (~2^62
  pushes on 64-bit, ~2^30 on 32-bit), the same theoretical stalled-thread ABA
  window as the ring backend; the accepted tail provenance/pointer-ABA caveat
  remains (see "Findings" and "Rejected approaches").
- `mpmc/ring.rs` (`cfg(feature = "ring")`): ring-index plus block-hint head
  and tail. `Head` is one `CachePadded` region holding `index` (`0..SWITCH`,
  top bit is the block-switch lock), a `block` hint, and a `has_next` hint;
  `Tail` keeps `index` and `block` on separate cache lines like `mpsc::Tail`.
  Masking off the switch bit always yields the logical next position (the
  next block's start during a handoff), so empty checks and bulk range
  claims do not wait for the switch to clear. Blocks use the same `used`
  counter, `next` chain, `spare`-based slot-0 preallocation, ready flags, and
  last-reader frees as the legacy backend. The ring wrap lands on a block
  boundary and reuses the normal switch handoff; the theoretical
  index-wrap ABA window is the same as the other ring backends (~2^31 pushes
  on 32-bit, ~2^63 on 64-bit) and is documented in the module.
- Both backends add a `has_next` head hint: when the head moves into a block,
  the handoff winner records whether the tail is in a later block (all slots
  of the new head block are already claimed). When set, `pop` and `bulk_pop`
  skip loading the contended tail index (and, in legacy, the tail-switch
  wait) until the head crosses the next block boundary. In legacy the hint
  is computed from the underestimating `tail_index()` (conservative) and is
  encoded as a `HEAD_HAS_NEXT` bit in the packed head word (blocks are
  256-byte aligned so the bit is free), so the hint and head position are
  CASed together and a recycled block address cannot pair a stale hint with
  a new block; in ring the hint is `wrap_distance(new_index, tail_index) >=
  BLOCK_SIZE` stored in a `Head` field. The hint is stored before the head
  position store (`Release`), and a consumer that pairs an old head position
  with a newer hint is harmless because the CAS fails and the old block is
  fully claimed. This was the largest single speedup on the multi-threaded
  benchmarks (see "mpmc performance").

Public API: a shared `mpmc::Queue` (`push`, `pop`, `bulk_pop`, `len`,
`is_empty`, all safe for concurrent use, `Send + Sync` for `T: Send`, and
`Default`), like `crossbeam_queue::SegQueue`; there are no split
`Sender`/`Receiver` handles and no `peek`/`peek_with` methods because
producers and consumers share the head and tail directly.

### mpmc performance

Linux host (same host/config as spmc above; 3 alternating rounds of the multi
benchmarks; crossbeam `SegQueue` rows are the same-binary controls; medians):

Legacy backend:

| Bench | Legacy | Crossbeam |
|---|---:|---:|
| `single_thread_test` | 17.2 ns | 23.4 ns |
| `multi_1p1c_test` | 17.87 ms | 55.04 ms |
| `multi_2p1c_test` | 24.45 ms | 50.68 ms |
| `multi_1p2c_test` | 33.08 ms | 49.54 ms |
| `multi_4p4c_test` | 14.25 ms | 31.71 ms |
| `bulk_1p1c_bench` | 32.45 ms | — |
| `bulk_4p4c_test` | 34.68 ms | — |

Ring backend:

| Bench | Ring | Crossbeam |
|---|---:|---:|
| `single_thread_test` | 17.6 ns | 23.2 ns |
| `multi_1p1c_test` | 16.98 ms | 57.54 ms |
| `multi_2p1c_test` | 30.50 ms | 50.39 ms |
| `multi_1p2c_test` | 34.24 ms | 42.61 ms |
| `multi_4p4c_test` | 14.70 ms | 47.93 ms |
| `bulk_1p1c_bench` | 26.47 ms | — |
| `bulk_4p4c_test` | 34.48 ms | — |

The bulk benches and `single_thread_test` were measured in fewer rounds (bulk
single round; single 2 rounds); crossbeam `4p4c` rows have high variance
(±20-34 ms). The `has_next` hint produced the main gains on Linux: single
rounds before it measured legacy 1p1c 36.9 ms, 2p1c 38.9 ms, 4p4c 39.2 ms and
ring 1p1c 34.1 ms, 2p1c 42.3 ms, 4p4c 42.7 ms; `1p2c` stayed roughly flat
(legacy 32.0 -> 33.1 ms, ring 33.1 -> 34.2 ms), where many-consumer head CAS
and block `used` contention dominate. Both backends beat
`crossbeam_queue::SegQueue` on every measured multi-threaded shape. After the
legacy hint moved into the packed head word (256-byte-aligned blocks), a spot
check measured single 17.0 ns, 1p1c 16.4 ms, 2p1c 25.3 ms, 1p2c 29.0 ms, and
4p4c 14.8 ms, still ahead of the crossbeam controls.

## 2026-12-21 update (`queue_refine`)

`may_queue/src/mpsc` is split into `mpsc/mod.rs` (constants, split
`Sender`/`Receiver`/`channel`, shared stable tests and nightly benches) plus
two backends selected by the `ring` feature (`legacy` is the default):

- `mpsc/legacy.rs` (default): the original 0.2.0
  packed-pointer tail algorithm. The next-next block is preallocated via
  `ensure_next_next` at slot 0 (with a last-slot fallback), so the
  block-boundary handoff performs no allocation and `next` is always installed
  before a block is filled or consumed; `wait_next_block` is replaced by a
  non-spinning `next_block` load, the last slot is published after the
  next-next install, completed blocks are freed immediately at block
  boundaries (`old_block` removed), and `Drop` frees the extra prefetched
  block. A separate `Tail::block_start` atomic
  publishes the current tail block's start index (stored after the tail
  pointer store at a block handoff), so `push_index` — and therefore safe
  `len`/`is_empty`/`peek` from any thread — never dereferences a stale
  packed-tail block snapshot. `block_start` is published with a plain store
  before the tail pointer store while the switch bit still blocks other
  producers, so a producer delayed at a handoff cannot regress it; while the
  switch bit is set, `push_index` treats the slot offset as 0 (the next push
  position is the next block's start). The accepted provenance/tail-ABA
  caveats of the original algorithm remain (see the "Findings" and "Rejected
  approaches" sections below).
- `mpsc/ring.rs` (`cfg(feature = "ring")`): the ring-index + block-hint
  algorithm described below, unchanged. Its wrap-specific tests (`index_wrap`,
  `drop_drops_every_value_once_across_wrap`) live under `mpsc::ring::tests`
  and compile with the `ring` feature.

The tail block-start atomic was added because the current public API exposes
safe `len`/`is_empty`; the original `push_index` dereferenced the tail block
from the loaded packed pointer, which is stale-deref-unsafe for non-consumer
callers. Readers load `block_start` before the packed pointer while the
last-slot producer stores the pointer before `block_start`, so a reader can
only observe an accurate or underestimated push index, never one past the
claimed tail.

Note: `may_queue/src/lib.rs` uses `#[cfg(all(nightly, test))]` for its
`test_queue` helper module. Keep it as-is unless the test helper gating is
intentionally revisited.

## 2026-12-21 spmc update (`spmc_legacy`)

`may_queue/src/spmc` is split into `spmc/mod.rs` (constants, split
`Sender`/`Receiver`/`channel`, `Local`/`Steal`, shared stable tests and nightly
benches) plus two backends selected by the `ring` feature (`legacy` is the
default):

- `spmc/legacy.rs` (default): the original 0.2.0
  packed-pointer head algorithm. `Head` packs `(block | id)` into one atomic
  word with the bit just above the slot id (`BLOCK_SHIFT`) as the
  block-switch lock (blocks are aligned to twice `BLOCK_SIZE`), and adds a
  separate `Head::start`
  atomic tracking the current head block's start index. `start` is stored
  (Release) before the packed head store at a block handoff, so `head_index`
  (used by safe `len`/`is_empty`) never dereferences a block loaded from the
  packed head: while the switch bit is set the slot offset is treated as 0
  (the computed pop index is at most the real next pop position, never an
  overestimate), and a reader that pairs an older start with a newer head only
  underestimates the pop index. The accepted provenance/head-ABA caveats of
  the original algorithm remain (see "Findings" and "Rejected approaches").
  Stale `tail_block`/`push_index` snapshots can still speculatively claim
  not-yet-pushed slots in `pop`, `local_pop`, and `bulk_pop`, but all three
  share `Queue::rollback_head`: it returns as soon as
  `tail.index >= ready_at` (producer caught up, caller reads normally),
  otherwise restores `head` with a weak CAS (`AcqRel`/`Relaxed` failure) after
  an Acquire head pre-check and uses `Backoff::snooze` while waiting for other
  speculative claimants ahead to roll back. No block-reuse ABA is possible
  during rollback because the unread claimed slot keeps `used > 0`.
  `bulk_pop` retries the outer loop with fresh snapshots after a rollback;
  switch-bit recovery paths use the same helper. `local_pop` no longer has the
  skip-slot `tail.index += 1` path or its `assert_eq!`. There is no producer
  wait loop left, so speculative claims no longer hang when no producer
  follows; rollback progress depends on speculative claimants ahead resuming
  (or the producer advancing `tail.index`). `Queue::push` remains `unsafe`
  (single producer); `pop`/`bulk_pop` remain safe multi-consumer methods.
- `spmc/ring.rs` (`cfg(feature = "ring")`): the ring-index + block-hint
  algorithm described below, unchanged. Its wrap-specific test (`index_wrap`)
  lives under `spmc::ring::tests` and compiles with the `ring` feature.

Shared stable tests add `len_never_exceeds_pushes` (concurrent safe
`len`/`is_empty` observer while a producer pushes and a consumer pops).

Measured `cargo +nightly bench -p may_queue -- spmc::test` (single round;
Windows i7-12700H; crossbeam rows are the same-binary controls):

| Bench | Legacy (current) | Crossbeam |
|---|---:|---:|
| `single_thread_test` | 11.70 ns | — |
| `multi_1p1c_test` | 14.65 ms | 31.29 ms |
| `multi_1p2c_test` | 23.75 ms | 56.91 ms |
| `bulk_1p2c_test` | 18.13 ms | — |

These are close to the original 0.2.0 Windows rows above (10.3 ns / 13.8 ms /
22.1 ms / 18.4 ms); the extra `Head::start` store happens only at block
handoffs. WSL2 (i7-12700H, 20 logical CPUs) is much noisier: legacy measured
13.8-14.7 ns single, 26.2-26.6 ms 1p1c (crossbeam 24.4-24.9 ms), 25.6-26.3 ms
1p2c (crossbeam 46.3-47.8 ms), and 12.2-13.5 ms bulk; the same WSL2 run of
the ring backend measured 12.6 ns / 25.4 ms / 28.6 ms / 11.4 ms. Root
`cargo +nightly bench --bench lib` smoke benches were noisy and roughly tied
between the two backends in alternating runs.

Goal: keep `may_queue` queues sound (Miri-clean, no ABA/UAF) while being faster
than `crossbeam_queue::SegQueue` for the uses `may` makes of them.

Decisions already made by the user:
- **Performance is the first priority.** The original 0.2.0 `mpsc`
  packed-pointer tail algorithm still works in practice when the queue has a
  single consumer and `len`/`is_empty` are only called by that consumer: the
  tail CAS ABA is benign on hardware because the CAS word fully encodes the
  claimed position (only strict Rust provenance/Miri flags the recycled
  pointer), and `push_index`'s stale dereference needs a non-consumer `len`
  caller. It is faster than the current index+block-hint `mpsc` design on the
  Linux multi-threaded benchmarks (see "mpsc performance"), so treat the
  original algorithm as the performance baseline/target when tuning or
  simplifying the current design.
- **Original 0.2.0 `spmc` algorithm — same practical story, narrower perf
  win.** It had the same pointer-packed head and `start` dereference, but
  `len()` was already `unsafe` (so no safe-API stale deref) and `is_empty()`
  never dereferenced a block; `may`'s `Local`/`Steal` usage kept the
  single-producer `push` assumption. On hardware a successful recycled-address
  `head` CAS still names the current `(block, id)` and post-CAS state is
  re-read, but stale `tail_block`/`push_index` snapshots can claim
  not-yet-pushed slots and hit the 10 ms sleep loop (or hang if no producer
  follows); Rust provenance/Miri also flags the recycled pointer. Perf: origin
  beats current only on concurrent public `pop` (`1p2c`: Linux 19.46 vs
  24.50 ms, Windows 22.1 vs 30.9 ms); current is faster on single and `1p1c`,
  and on Windows `bulk_pop` (18.4 -> 9.4 ms; Linux bulk tied). `may` itself
  uses `local_pop`/`bulk_pop`/steal, not concurrent public `pop`.
- Use `spmc::BLOCK_SHIFT = 6` (`BLOCK_SIZE = 64`, blocks 128-byte aligned for
  the low switch bit). Measured faster than shift 5 on single/1p1c/1p2c/bulk;
  shift 7 was mixed (slightly faster single/1p1c, slower/noisier 1p2c/bulk)
  and doubles the inline `bulk_pop` `SmallVec` stack footprint.
- `may_queue` has breaking changes here; next release should be `0.3.0`
  (currently still `0.2.0` in `may_queue/Cargo.toml`, and root `Cargo.toml`
  pins `may_queue = { version = "0.2", path = "may_queue" }`).
  `may` re-exports `may_queue as may::queue`, so consider whether `may` itself
  needs a minor bump (`0.4.0` for strict semver; currently `0.3.53`).
- spmc/mpsc indices stay `usize` and wrap inside the `0..SWITCH` ring via
  `INDEX_MASK` instead of colliding with the top switch bit. The wrap lands on
  a block boundary and reuses the normal switch handoff, removing the previous
  permanent stall after ~2^31 pushes on 32-bit. The remaining theoretical ABA
  window (a thread stalled across a full cycle; ~2^31 pushes on 32-bit, ~2^63
  on 64-bit) is accepted and documented, like crossbeam's `usize` fallback.
- Cache layout remains asymmetric: mpsc `Tail.index`/`Tail.block` each have
  their own cache line, while spmc `Head.index`/`Head.block` share one
  `CachePadded` region. Benchmarks below show both symmetry alternatives
  regress performance.

## Commit history for this work

Newer commits added after `105e42f`:

```
6cebffe docs(changelog): separate may_queue changelog and use Keep a Changelog format
bd7ecb8 docs(queue): explain mpsc/spmc cache layout asymmetry
5309904 fix(queue): wrap mpsc and spmc indices instead of stalling
0f38f1f chore(queue): remove unused mpsc_list module
dc990e4 feat(queue): add split Sender/Receiver and channel to spmc
5cba7c9 refactor(queue): expose safe spsc Receiver::peek
eebf1d3 feat(queue): add split Sender/Receiver and channel to mpsc
21ea75e refactor(queue): remove mpsc queue peek
1e4279b refactor(queue): keep peek_with on spsc Receiver only
03efb91 refactor(queue): replace spsc queue peek with safe peek_with
0123513 test(queue): add stable spsc peek and drop coverage
c1c606a fix(queue): handle spsc index wrap in bulk_pop
7f99c5f perf(queue): cache-pad spsc head position
c33ad25 perf(queue): remove redundant release fence from spsc push
8de17eb fix(queue): gate spsc inner_cache-only ptr import
ca7c4c4 docs(queue): clarify spsc peek safety and bulk_pop stack cost
948c97b fix(queue): enforce spsc single producer/consumer at the type level
e6a6cb9 cargo fmt
972901b docs: add spmc/mpsc handoff and gate test helper on nightly
```

Earlier commits from the first pass:

```
105e42f perf(queue): preallocate next mpsc block at slot zero
1dc3a51 perf(queue): optimize mpsc block-boundary handoff
3ab7e6c fix(queue): remove mpsc tail ABA and enforce single consumer
51ab2a7 fix(queue): derive spmc head switch bit from usize width
120f5d7 perf(queue): use monotonic head index with block hint for spmc
62d8a83 perf(queue): replace epoch reclamation with indexed spmc head table
2a7b903 test(queue): add stable spmc tests and tidy docs
0231985 chore(queue): assert spmc block alignment and 64-bit assumptions
7b88ec5 fix(queue): use Arc::ptr_eq for spmc self-steal check
da551fd fix(queue): make spmc len safe with pinned snapshots
fee76dd fix(queue): defer spmc block reclamation to avoid head ABA
7ed17dc fix(queue): require single producer for spmc Queue::push
9a2e1c2 refactor(queue): pack spmc tail position into a single atomic
```

`fee76dd`, `da551fd`, `0231985`, and `62d8a83` contain intermediate designs
that were later refined:
- `fee76dd`: crossbeam-epoch reclamation (sound but too slow; later dropped).
- `da551fd`: epoch-pinned `len` (later replaced by direct monotonic index reads).
- `0231985`: compile-time alignment/64-bit assertions for pointer packing
  (later pointer packing was removed entirely).
- `62d8a83`: chunked block-pointer table (later replaced by head block hint).
Trust the current code over those intermediate commits.

## Findings and root causes

### spmc (original 0.2.0 code)

1. **Safe multi-producer UB**: `Queue<T>` was public + `Sync` and
   `push(&self)` was safe, but assumed a single producer (`unsync_load` on tail
   + non-atomic slot writes). Safe code could race two `push` calls.
2. **Head pointer ABA / stale snapshots**: `head` packed `(block_ptr | id)`
   and used it as the CAS expected value. Blocks were freed as soon as all
   slots were read, so a stalled consumer could match a reused block address +
   same id. On hardware a successful CAS still refers to the current
   `(block, id)` and post-CAS fields are re-read, so simple `pop` usually
   behaves correctly; but stale `tail_block`/`push_index` snapshots can claim
   not-yet-pushed slots (the 10 ms `sleep` loops in `pop`/`bulk_pop`, or a hang
   when no producer follows), and Rust provenance/Miri flags the recycled
   pointer.
3. **`len()` stale head-block dereference**: reading a `head` snapshot and
   dereferencing `.start` after loading could hit a freed/reused block. In
   0.2.0 this was already `pub unsafe fn len` with a warning comment, though
   the single-consumer/lifetime contract was vague; `is_empty()` does not
   dereference.
4. **`Steal::steal_into` self-check compared `&Arc` handle addresses** instead
   of the shared `Queue` allocation (`Arc::ptr_eq`).
5. **Pointer packing/bit assumptions**: old code used low pointer bits for
   slot id and bit 63 as a lock, requiring 64-bit targets and 32-byte block
   alignment.
6. Missing stable tests / stale docs / no backoff in `bulk_pop` CAS loop.

### mpsc (original 0.2.0 code)

1. **Tail pointer ABA / provenance**: `tail` packed `(block_ptr | id)` and
   CASed it while blocks were freed/reused. In hardware terms the CAS word
   still fully encodes the claimed `(block, id)`, so the ABA was benign in
   practice (stress tests and production worked for a long time because they
   never called `len`/`is_empty` from a non-consumer thread); the issue is Rust
   provenance/Miri UB when a stale pointer's address matches a recycled block.
2. **`push_index()` dereferenced a stale tail-block snapshot**: it loaded
   `tail`, unpacked `tail_block`, then read `tail_block.start` to compute
   `start + id`. The block could be freed/reused between load and deref.
   Affects `len`, `is_empty`, `peek`, and the empty paths of `pop`/`bulk_pop`.
3. **Single-consumer `pop`/`bulk_pop` were safe `&self` methods on a `Sync`
   queue**: `head` uses `unsync_load`/Relaxed stores. Safe code could call
   them concurrently from multiple threads (UB/duplicate items). `may`'s
   wrapper `Receiver` is `!Sync`, but the raw `may_queue::mpsc::Queue` was not
   protected.
4. Old tail lock hardcoded bit 63 (64-bit only).

### spsc (original 0.2.0 code)

- `Queue` was publicly constructible and `Sync`-compatible enough for safe
  code to call `push`/`pop` from multiple threads despite single-producer /
  single-consumer unsynchronized accesses. It is now `!Sync` (`PhantomData<Cell<()>>`),
  and split `Sender`/`Receiver` are `Send` but `!Sync` and not cloneable.
- `Queue::peek` is `unsafe` (the caller must ensure no `pop`/`bulk_pop` runs
  while the reference is held); `Receiver::peek` is safe and borrow-tied via
  `&mut self` so `pop(&self)` cannot alias it, and `Receiver::peek_with` scopes
  the reference inside a closure while a `Cell<bool>` flag makes reentrant
  `pop`/`bulk_pop`/`peek_with` panic.
- `bulk_pop` did not handle `usize` index wrap without overflow/underflow; it
  now uses wrapping arithmetic and `bulk_range` with wrap tests.
- Head position cache-padded, redundant release fence removed, `inner_cache`
  pointer import gated, docs note approximate `len`/`is_empty` and inline
  `SmallVec` stack cost.

## Rejected approaches (and why)

- **crossbeam-epoch deferred block reclamation**: sound, but pin cost ~8 ns
  per pop; benchmark single 10.3 -> 18.6 ns, 1p1c 13.7 -> 21.2 ms; also hit
  Miri issues inside `crossbeam-epoch` internals and deferred frees could be
  pending at test end. Rejected.
- **Chunked block-pointer table** (monotonic head index + table lookup):
  sound and Miri-clean, but added 2-3 dependent loads per pop; single +15%,
  1p1c +22%, though bulk improved. Replaced by the block-hint design.
- **Head spin lock / 128-bit `AtomicU128` head**: spin lock caused 20-consumer
  convoy (1p2c ~114 ms); portable 128-bit CAS was ~75 ms under contention.
- **Thread-local block cache / inline chunk table**: TLS cost on Windows
  outweighed saved loads; inline chunks only helped the first 1M global indices
  (indices are monotonic, so long-running queues fall through to overflow) and
  added 1 KB per queue. Both reverted.
- **64-bit `Index`/`AtomicIndex` widening**: implemented (using `AtomicU64`
  under `cfg(target_has_atomic = "64")`, `usize` fallback) and then reverted at
  the user's request in favor of ring masking. Crossbeam uses the same
  cfg-gated `AtomicU64` approach; it remains an option if strict 32-bit
  soundness is required (at the cost of wider atomics/type conversions and a
  `usize` fallback on targets without 64-bit atomics).
- **Wrapping to 0 without ring masking / skipped-slot marker**: wrapping the
  raw index without masking collides with the switch bit; a crossbeam-style
  skipped slot was considered but ring masking was chosen to keep all 64 slots
  per block and existing protocol. Skipped slots would still need modular
  comparisons and ABA acceptance.
- **Cache layout symmetry** (measured, 3 alternating rounds, medians):
  - Merging `mpsc::Tail` into one `CachePadded<Tail<T>>`: **14–21% slower** on
    multi-producer benchmarks (single unchanged).
  - Splitting `spmc::Head` into individually padded `index`/`block`: **3–9%
    slower** across spmc benchmarks.
  Keep the asymmetric layout and comments.

## Current spmc design (`may_queue/src/spmc.rs`)

- `Head<T>` = ring `index: AtomicUsize` + `block: AtomicPtr` hint, both inside
  one `CachePadded<Head<T>>` (consumers touch both on every pop; splitting was
  measured slower). `HEAD_SWITCH = 1 << (usize::BITS - 1)` (top bit reserved),
  `INDEX_MASK = HEAD_SWITCH - 1`, and `wrap_distance(from, to) =
  to.wrapping_sub(from) & INDEX_MASK`.
- `Tail<T>` = ring `index: AtomicUsize` + producer-only `block`, wrapped in
  `CachePadded<Tail<T>>` to isolate it from the head line (consumers load
  `tail.index` every pop).
- Indices are kept in `0..HEAD_SWITCH`; since `BLOCK_SIZE` divides
  `HEAD_SWITCH`, wrap to 0 lands on a block boundary (`id == BLOCK_MASK`) and
  reuses the existing handoff.
- Push (`unsafe`, single producer; `Local::push_back` safe wrapper): stores
  slot at `push_index & BLOCK_MASK`, masks `new_index`, allocates/stores the
  next block (and publishes `tail.block`) when `new_index & BLOCK_MASK == 0`,
  then commits `tail.index` with Release.
- Consumer `pop`/`local_pop`:
  - CAS `head_index` from `H` to `(H + 1) & INDEX_MASK` (or `end` for bulk);
    only the scalar index is CASed, never a pointer, so block-address reuse
    cannot ABA within a ring cycle.
  - Empty is `head_index == tail_index` (ring equality, valid while live
    occupancy is below the ring size, guaranteed by memory limits).
  - Last slot (`id == BLOCK_MASK`): CAS target sets `HEAD_SWITCH`; winner
    loads `block.next`, stores `head.block`, stores the masked `new_index`
    with Release (clearing switch); other consumers `backoff.snooze()` while
    switch is set. On wrap the stored `new_index` is 0.
  - Last slot value is read after the CAS; `mark_slots_read` frees block when
    `used` reaches zero.
- `bulk_pop`: `available = wrap_distance(head_index, tail_index)`, `len =
  min(available, BLOCK_SIZE - (head_index & BLOCK_MASK))`, `end = (head_index +
  len) & INDEX_MASK`, `crossing = end & BLOCK_MASK == 0`; `copy_to_bulk`
  takes `(start, len)` and `mark_slots_read(len)`.
- `len` uses `wrap_distance(masked head, tail)`; `is_empty` compares masked
  head and tail for equality. Both are approximate under concurrency.
- `len` no longer dereferences any block. `Queue::push` is unsafe
  (single-producer requirement).
- `Steal::steal_into` uses `Arc::ptr_eq`.
- Split API: `Queue::split`/`channel` return a non-cloneable, `!Sync` `Sender`
  (`push(&self)` through interior mutability) and a cloneable multi-consumer
  `Receiver` (`pop`/`bulk_pop`).
- `Local`/`Steal` handle methods take `&self` (`Local` is `!Sync`;
  `Steal::steal_into` takes `dst: &Local<T>`).
- Stable tests in `spmc::tests`: boundaries, bulk boundaries, drop counts,
  split multi-consumer/bulk, local/steal stress, and `index_wrap` (starts at
  `HEAD_SWITCH - BLOCK_SIZE` and crosses wrap through pop/bulk/local_pop).

### spmc performance (HEAD with BLOCK_SHIFT=5, 3-round medians)

Previous data, measured on Windows:

| Bench | Origin (`fa4e4b3`) | Current | Crossbeam `SegQueue` |
|---|---:|---:|---:|
| `single_thread_test` | 10.3 ns | ~10.1 ns | — |
| `multi_1p1c_test` | 13.8 ms | ~12.4 ms | ~38.0 ms |
| `multi_1p2c_test` | 22.1 ms | ~30.9 ms | ~57.2 ms |
| `bulk_1p2c_test` | 18.4 ms | ~9.4 ms | — |

Linux host (Linux 5.15.0-139-generic x86_64, i7-12700K, 20 logical CPUs,
nightly 1.102.0-nightly (2026-12-13), 3 alternating rounds; origin benchmarked
from a `fa4e4b3` worktree):

| Bench | Origin (`fa4e4b3`) | Current | Crossbeam `SegQueue` |
|---|---:|---:|---:|
| `single_thread_test` | 11.36 ns | 10.09 ns | — |
| `multi_1p1c_test` | 15.05 ms | 14.23 ms | 51.4 ms |
| `multi_1p2c_test` | 19.46 ms | 24.50 ms | 39.6 ms |
| `bulk_1p2c_test` | 9.06 ms | 8.95 ms | — |

Crossbeam values are the current-binary control rows. The origin binary's
identical crossbeam rows measured 58.0 ms (1p1c) and 39.4 ms (1p2c), so
cross-binary noise is ~10-13% on 1p1c. On Linux, current is slightly faster
than origin on single/1p1c, roughly tied on bulk, and ~26% slower on 1p2c
(crossbeam is ~1.6x slower than current there).

`BLOCK_SHIFT` experiments (measured on Windows; source restored; keep 5):
- shift 6: single 10.8 ns, 1p1c 13.15 ms, 1p2c 28.2 ms, bulk 6.27 ms
- shift 7: single 10.7 ns, 1p1c 13.09 ms, 1p2c 26.6 ms, bulk 4.20 ms
Tradeoffs: `BLOCK_SIZE` is public, `bulk_pop` returns `SmallVec<[T; BLOCK_SIZE]>`
on stack, larger blocks waste memory for small queues/large T. User chose keep 5.

Remaining spmc weakness: public `Queue::pop` with many consumers (`1p2c`) is
slower than the old packed-pointer design because block-boundary handoff needs
two stores (`head.block` + `head.index`) and consumers spin on the switch.
Crossbeam has the same boundary handoff issue and is much slower here; `may`
itself uses `bulk_pop`/`local_pop`, not concurrent public `pop`.

## Current mpsc design (`may_queue/src/mpsc.rs`)

- `Tail<T>` has separate `CachePadded<AtomicUsize>` ring index and
  `CachePadded<AtomicPtr<BlockNode<T>>>` block hint (intentionally different
  from spmc's single padded `Head`; see rejected layout experiment above).
- `TAIL_SWITCH = 1 << (usize::BITS - 1)`, `INDEX_MASK = TAIL_SWITCH - 1`;
  indices wrap within `0..TAIL_SWITCH` via `wrap_distance`.
- `Head<T>` (renamed from `Position`) holds the single-consumer next-pop ring
  index and block pointer; atomics exist for interior mutability behind
  `&self` and concurrent `len` reads; unlike `spmc::Head` it is not
  `CachePadded` and has no switch bit.
- `BlockNode<T>` no longer has `start`; fields are `data: [Slot<T>; BLOCK_SIZE]`
  (each slot has `value` + `ready: AtomicUsize`) and `next: AtomicPtr`.
- Producer `push`:
  - CAS `tail.index` on the masked next index (top bit `TAIL_SWITCH` during
    block transition). Wrap to 0 happens at `INDEX_MASK` (last slot of a block,
    `id == BLOCK_MASK`) and reuses the normal switch handoff.
  - Loads `tail.block` hint only when `block_start` changes (cached across CAS
    retries, reset while switch is set).
  - Slot 0 producer preallocates the next-next block via `ensure_next_next`
    (CAS `next.next: null -> new_block`) before publishing slot 0 and outside
    the boundary switch.
  - Last-slot producer sets `TAIL_SWITCH`, checks/falls back with
    `ensure_next_next`, stores `tail.block = next_block`, stores masked
    `new_index` Release to clear switch, then publishes last slot value.
- `push_index()` is `tail.index.load(Acquire) & INDEX_MASK`, no block
  dereference.
- `pop`/`bulk_pop` are `unsafe fn` requiring single-consumer use; `peek` is an
  `unsafe fn` on `Queue` requiring single-consumer access and no pop while the
  reference is held, and is exposed safely as `Receiver::peek` (borrow tied via
  `&mut self`, `Receiver` is `!Sync`) and `Receiver::peek_with` (closure scoped,
  guarded by a `Cell<bool>` reentrancy flag). `len`/`is_empty` remain safe and
  only read atomic indices; `len` is `wrap_distance(head, push_index)` and
  `is_empty` uses equality. Split API: cloneable `Sender` (`Send + Sync` for
  `T: Send`), `!Sync` `Receiver` (`pop`/`bulk_pop` take `&self`), `channel`.
- `bulk_pop`: `fast_bulk_pop` tries ready slots within the current block,
  masks `new_index`, and moves/frees block when `new_index & BLOCK_MASK == 0`;
  fallback combines `wrap_distance(pop_index, push_index)` capped at
  `BLOCK_SIZE - offset` with `copy_to_bulk(pop, len)`. `bulk_end` was removed.
- `Queue::drop` drains via unsafe `pop`; expects equal masked head/tail index
  and block; frees final block, its next block, and `next.next` if non-null
  (slot-0 preallocation may leave one extra prefetched block).
- Consumer frees a completed block immediately at the boundary: it loads
  `head.next`, stores `head.block = next`, then drops the old block. The old
  `old_block` one-block delayed reclamation was removed: producers read
  `block.next` and run `ensure_next_next` before publishing the last slot
  ready, so no producer accesses a block after the consumer can finish it.
- `mpsc_list.rs` was removed; `mpsc_list_v1.rs` remains (used by `timeout_list`).

### mpsc call-site updates for unsafe pop/bulk_pop

Safety comments were added at all callers:
- `src/sync/mpsc.rs`: `Receiver` is `!Sync`; `Receiver` owns the single
  consumer side (`try_recv`, `drop_port`).
- `src/scheduler.rs`: each worker id owns `global_queues[id]`; only that worker
  calls `collect_global(id)`.
- `src/cqueue.rs`: `Cqueue::poll` documented single poller; `ev_queue.pop`.
- `src/timeout_list.rs`: timer thread is sole consumer of `remove_list`.
- `src/io/sys/unix/select_loop.rs`: shard-owning thread drains `free_ev`.
- `may_queue/src/mpsc.rs` tests/benches and
  `may_queue/tests/block_alloc_stack.rs`.

### mpsc performance (3-round medians, high variance)

Previous data, measured on Windows:

| Bench | Origin (`fa4e4b3`) | Current | Crossbeam |
|---|---:|---:|---:|
| `single_thread_test` | 8.41 ns | ~9.4 ns | — |
| `multi_1p1c_test` | 41.8 ms | ~46.6 ms | ~37.3 ms |
| `multi_2p1c_test` | 55.5 ms | ~49.3 ms | ~93.7 ms |
| `bulk_pop_1p1c_bench` | 37.0 ms | ~38.7 ms | — |
| `bulk_2p1c_test` | 34.6 ms | ~37.8 ms | — |

Linux host (same host/config as spmc above; 3 alternating rounds):

| Bench | Origin (`fa4e4b3`) | Current | Crossbeam |
|---|---:|---:|---:|
| `single_thread_test` | 8.74 ns | 8.99 ns | — |
| `multi_1p1c_test` | 23.83 ms | 25.98 ms | 53.1 ms |
| `multi_2p1c_test` | 28.56 ms | 34.31 ms | 50.3 ms |
| `bulk_pop_1p1c_bench` | 20.32 ms | 21.77 ms | — |
| `bulk_2p1c_test` | 23.85 ms | 30.18 ms | — |

Crossbeam values are the current-binary control rows; the origin binary's
crossbeam rows measured 60.1 ms (1p1c) and 53.6 ms (2p1c).

After removing `old_block` (3 rounds on the same host): `multi_1p1c_test`
25.86 ms (rounds 24.92/26.76/25.86; crossbeam control 59.1 ms) and
`multi_2p1c_test` 32.06 ms (rounds 32.06/33.05/31.95; crossbeam control
51.8 ms). Compared with the pre-removal numbers above, 1p1c is unchanged
(within noise) and 2p1c improved ~6.6% (34.31 -> 32.06 ms).

Windows: mpsc is ~1.9x faster than crossbeam on 2p1c, but ~20–25% slower on
1p1c in the latest medians (high variance; run multiple alternating rounds with
crossbeam control rows). Linux: current is ~2.0x faster than crossbeam on 1p1c
and ~1.5x faster on 2p1c, but origin is faster than current on every
multi-threaded bench (1p1c ~9%, 2p1c ~20%, bulk_pop_1p1c ~7%, bulk_2p1c ~27%).
Cross-binary crossbeam controls differed by ~6–12%, so the 2p1c and bulk_2p1c
gaps look real (rounds were fairly consistent); unlike Windows, where current
was ~11% faster than origin on 2p1c. `mpsc` `BLOCK_SHIFT` stays 6 unless
intentionally changing public `BLOCK_SIZE`.

## Open items / next steps

1. **Release/versioning**: `may_queue` bumped to `0.3.0`, root `Cargo.toml`
   constraint updated to `"0.3"`, `may_queue/CHANGES.md` `[Unreleased]`
   promoted to `0.3.0`, root `CHANGES.md` Unreleased entry added, tagged
   `may_queue_0.3.0`. Still decide `may` version when releasing `may`
   (`0.4.0` recommended if re-exported breaking API counts; `0.3.54`
   otherwise). Note `may_queue/CHANGES.md` now uses Keep a Changelog format;
   root `CHANGES.md` was also converted (dates derived from git tags; tag
   `0.3.0` shows `2016-12-29` before `0.2.0`, an existing tag-date anomaly).
2. **mpsc perf**: Linux beats crossbeam on both 1p1c (~2.0x) and 2p1c
   (~1.5x), while Windows 1p1c is still ~20–25% slower than crossbeam; verify
   with more rounds. On Linux, before `old_block` removal current was ~9–27%
   slower than origin on multi-threaded benches; after removal 1p1c is still
   ~8.5% slower than origin, 2p1c ~12% slower (bulk benches not rerun).
   Potential ideas: reduce producer slot-0 preallocation cost /
   `ensure_next_next` CAS, reconsider boundary handoff cost, check
   slot-ready/consumer overhead. Keep `mpsc` `BLOCK_SHIFT` at 6.
   The original 0.2.0 packed-pointer tail algorithm still works under
   consumer-only `len`/`is_empty` and remains the fastest baseline; since
   performance is the first priority, consider restoring it or matching its
   handoff layout to close the gap (accepting the provenance/Miri caveat).
3. **spmc**: public concurrent `Queue::pop` (`1p2c`) remains slower than origin
   on both platforms (Linux 24.50 ms vs 19.46 ms, ~26%; Windows 30.9 ms vs
   22.1 ms, ~40%), though still faster than crossbeam (Linux 39.6 ms). Internal
   `may` scheduler uses `local_pop`/`bulk_pop` and benefits (Linux single/1p1c
   faster than origin, bulk roughly tied). If further optimization is desired,
   focus on boundary handoff / block-pointer transfer without reintroducing
   pointer ABA. The original 0.2.0 packed-pointer head still works under its
   usage constraints (single producer, `len` unsafe) and is faster on public
   `1p2c`; since performance is the first priority, consider recovering its
   head-handoff layout (accepting provenance/Miri and stale-snapshot caveats)
   or matching its `1p2c` speed in the index design.
4. **32-bit soundness**: ring masking removed the deterministic switch-bit
   stall, but indices repeat every ~2^31 pushes on 32-bit. A thread stalled
   across a full cycle could still hit stale-snapshot ABA (theoretical, accepted
   and documented in `TAIL_SWITCH`/`HEAD_SWITCH`). If strict soundness is
   required, revisit 64-bit `Index`/`AtomicIndex` (`AtomicU64` where
   available) or `portable-atomic`; see rejected approaches.
5. **Full Miri**: the boxed `AtomicOption` fallback now stores the boxed value
   behind an `AtomicPtr`, preserving pointer provenance, so the pre-existing
   `atomic_option::tests::boxed_concurrent_hand_off` Miri failure is fixed;
   `cargo +nightly miri test -p may_queue --lib` and
   `cargo +nightly miri test -p may_queue --test block_alloc_stack` pass.
   Targeted mpsc/spmc wrap and stress tests also pass (see commands below).
6. **`mpsc_list_v1.rs`** remains untouched and was not reviewed for
   ABA/reclamation issues in this pass; `mpsc_list.rs` was removed.
7. **Minor docs**: `mpsc::Queue::len` doc could note approximate under
   concurrency like `spmc`/`spsc`; root `docs/` is excluded from published
   crate package.
8. **mpmc**: both backends are implemented and tested (stable tests, Miri on
   the ring backend and key legacy concurrent tests). Open: verify the
   benchmark numbers on Windows; if many-consumer contention shows up,
   consider replacing the shared block-level `used` fetch_sub with per-slot
   read state; consider a `has_next`-aware `is_empty` fast path.

## Verification commands

```powershell
cargo test -p may_queue
cargo test -p may_queue --no-default-features
cargo test -p may_queue --all-features
cargo +nightly test -p may_queue
cargo check --workspace --all-targets
cargo check --no-default-features --all-targets
cargo check --all-features --all-targets
cargo check -p may_queue --target i686-pc-windows-msvc
cargo check -p may_queue --target armv7-unknown-linux-gnueabihf
$env:RUSTDOCFLAGS = "-D warnings"; cargo doc -p may_queue --no-deps
cargo test --lib sync::mpsc
cargo test --test schedule
cargo +nightly miri test -p may_queue --lib mpsc::tests::index_wrap
cargo +nightly miri test -p may_queue --lib spmc::tests::index_wrap
cargo +nightly miri test -p may_queue --lib spmc::tests::local_and_steal_stress
cargo +nightly miri test -p may_queue --lib mpsc::test::multi_2p1c_test
cargo +nightly miri test -p may_queue --lib spmc::tests::queue_boundaries
cargo +nightly miri test -p may_queue --lib spmc::tests::bulk_pop_boundaries
cargo +nightly miri test -p may_queue --lib spmc::tests::drop_all_values
cargo +nightly miri test -p may_queue --lib mpsc::test::queue_sanity
cargo +nightly miri test -p may_queue --lib mpsc::test::multi_1p1c_test
cargo +nightly miri test -p may_queue --lib mpsc::test::bulk_2p1c_test
cargo +nightly bench -p may_queue -- spmc::test
cargo +nightly bench -p may_queue -- mpsc::test
cargo test -p may_queue --lib mpmc
cargo test -p may_queue --lib --features ring mpmc
cargo +nightly miri test -p may_queue --lib mpmc::tests::reuse_after_empty
cargo +nightly miri test -p may_queue --lib mpmc::tests::multi_producer_consumer
cargo +nightly miri test -p may_queue --lib mpmc::tests::multi_consumer_bulk_pop
cargo +nightly miri test -p may_queue --lib --features ring mpmc
cargo +nightly bench -p may_queue -- mpmc::test
cargo +nightly bench -p may_queue --features ring -- mpmc::test
```

Note: benchmark numbers fluctuate significantly on this machine; use multiple
alternating rounds / medians and compare crossbeam control rows in the same
binary for noise.
