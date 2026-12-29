# may_queue queue redesign handoff

Date: 2026-12-29
Branch: `master` (HEAD `984ea3d`)
Latest queue library commit: `d31f93b` (contended producer push backoff in
`mpsc` legacy/ring and `mpmc`; prior queue commits `f8fc6c0` full-Miri lazy
head-block init data-race fix and `98ebb85` `adaptive_bulk_delay` gate)
Latest may commit: `984ea3d` (remove unused code)
Latest queue benchmark/example commit: `816312d` (`spsc` bench `Backoff`
reset and `mpmc_stress` consumer backoff fix)
Latest queue test commit: `ededa62`
Latest queue docs/changelog commit: `16a6c09` (pre-`f8fc6c0` handoff/changelog
entries; `f8fc6c0` also updated `may_queue/CHANGES.md`)
Working tree (uncommitted): remove `mpsc::Queue::bulk_pop_no_delay` (both
backends) and its const-generic `DELAY` plumbing/tests/benches; switch the
`may` scheduler `collect_global` and unix `drain_free_ev` callers to the
adaptive `bulk_pop`; README/CHANGES/handoff updates (see "2026-12-29 remove
mpsc `bulk_pop_no_delay`").

## 2026-12-25 master state

- `may_queue` is `0.3.1` (tag `may_queue_0.3.1` at `b6853b0`); the `may`
  crate is still `0.3.54` (tag `0.3.54` at `72d3b6a`). Master carries
  unreleased post-`0.3.54` queue/scheduler work; root `CHANGES.md` currently
  has no `[Unreleased]` section and its `0.3.54` entry was edited to include
  the `may_queue` 0.3.1/mpmc bullet.
- Queue crate layout: `may_queue/src/` contains `spsc.rs`,
  `mpsc/{mod,legacy,ring}.rs`, `spmc/{mod,legacy,ring}.rs`, `mpmc.rs`,
  `mpsc_list_v1.rs`, `atomic.rs`, `atomic_option.rs`, and `lib.rs`. Default
  features are `inner_cache`; default `mpsc`/`spmc` backends are `legacy` on
  all targets, and the `ring` feature selects the ring-index backends for
  `mpsc`/`spmc` only. `mpmc` always uses the hybrid backend.
- `may` now uses `may_queue::mpmc::Queue` (`420de42`): `CoroutinePool`,
  `WaitQueue`, `Condvar`, `Semaphore`, `SyncFlag`, and `sync::mpmc` replace
  `crossbeam::queue::SegQueue`; the umbrella `crossbeam` dependency is dropped
  in favor of `crossbeam-utils` plus optional `crossbeam-deque` (behind
  `crossbeam_queue_steal`). `Barrier::new`, `Semaphore::new`, and
  `SyncFlag::new` are now `const fn`. Root `Cargo.toml` pins
  `may_queue = { version = "0.3.1", path = "may_queue" }` (`7d67f9b` added
  the workspace `path`).
- Scheduler/yield follow-ups (`bde88a3`, `d0c001a`, `1410cf3`): after the
  mpmc refactor perturbed LTO inlining, `run_coroutine` is force-inlined in
  the worker loop; per-yield hot paths avoid a second coroutine-local lookup,
  skip the cancel-slot clear when no io cancel was registered, and avoid
  cloning the `Coroutine` handle in park/park_timeout.
- `spmc::legacy::Queue::push` is `#[inline(always)]` (`7d67f9b`) so the
  scheduler's local run queue push inlines into the schedule callback instead
  of a tail call on every yield.
- `mpsc` `READY_SPINS = 4` (`527ae5e`): legacy and ring `pop`/`bulk_pop` spin
  briefly on the head slot's `ready` flag before consulting the tail index,
  avoiding a producer-hot tail cache-line transfer per push in the 1p1c case.
- `mpmc` follow-ups (`c454691`, `5d79887`): `spare` links use `Release`
  stores, `head_index`/`len` loads use `Relaxed`, and `copy_to_bulk` fills the
  `SmallVec` in reverse order to preserve FIFO while reading the most recently
  claimed slots first. The `mpmc_stress` example (`6a90b99`) gained
  `--backend crossbeam` (`4099330`), `--max-len` backpressure (`73a92ae`),
  tuned 4-producer/4-consumer 60 s defaults (`331261f`), and spin-then-sleep
  `wait_backoff` (`336009d`: 64 spins then 50 µs sleep) so waiting threads stop
  hammering `len()`.
- Verified on this checkout: `cargo test -p may_queue` (81 unit + 4
  integration + 8 doc tests) and `cargo test -p may_queue --all-features`
  (84 unit + 4 + 8) pass; Miri spmc/mpmc targeted tests (`queue_boundaries`,
  `bulk_pop_boundaries`, `has_next_full_blocks`, `spmc::ring::tests::index_wrap`,
  `mpmc::tests::reuse_after_empty`, `mpmc::tests::multi_consumer_bulk_pop`)
  pass.
- Later 2026-12-26 commits on `master` (all pushed): `47df108` switches the
  `spmc` legacy `HEAD_HAS_NEXT` tag to top-bit (bit 63) tagging with 128-byte
  blocks; `be3683f` inlines `mpmc` `pop`/`bulk_pop` and upgrades
  `HEAD_HAS_NEXT` mid-block; `af741a8` adds the small-batch adaptive delay to
  `mpmc::bulk_pop`; `7856d63` adds the same delay to both `spmc` `bulk_pop`
  backends. See "2026-12-26 mpmc/spmc bulk adaptive delay and hint tweaks"
  below.

## 2026-12-22 mpmc update

`may_queue/src/mpmc.rs` holds the single hybrid backend: ring-index +
block-hint head and packed-pointer tail (the separate `mpmc/ring.rs` backend
was removed once the head became ring-index based). The tail packs `(block | id)` with the
  `SWITCH` bit just above the slot id (blocks are 128-byte aligned so that
  bit is free), and `Head`/`Tail` each carry a separate `start` atomic
  tracking the block's global start index so `len`/`is_empty` never
  dereference a block loaded from the tail snapshot or head block hint.
  `Head` CASes a ring `index` (`0..HEAD_HAS_NEXT`, with `HEAD_SWITCH` and
  `HEAD_HAS_NEXT` flags in the top two bits) plus a `block` hint; the
  ring-index head fixes a crash found in the long-running `mpmc_stress`
  example after `a839046` (the `93bc370` UAF fix on the old branch): a stale
  packed `(block, id)` head word could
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
  window as the other ring-index backends; the accepted tail
  provenance/pointer-ABA caveat remains (see "Findings" and "Rejected approaches").
- The `has_next` head hint: when the head moves into a block, the handoff
  winner records whether the tail is in a later block (all slots of the new
  head block are already claimed). When set, `pop` and `bulk_pop` skip
  loading the contended tail index (and the tail-switch wait) until the head
  crosses the next block boundary. The hint is computed from the
  underestimating `tail_index()` (conservative) and is encoded as a
  `HEAD_HAS_NEXT` bit in the ring-index head word, so it is CASed together
  with the head position. This was the largest single speedup on the
  multi-threaded benchmarks (see "mpmc performance").
- Later 2026-12-23 changes on master (`c454691`, `5d79887`): `spare` links use
  `Release` stores (`install_next_next` and `spare.store`), `head_index`/`len`
  loads use `Relaxed`, and `copy_to_bulk` fills the `SmallVec` in reverse
  order so FIFO order is preserved while the most recently claimed slots are
  read first. The `mpmc_stress` example (`6a90b99`) covers long-running
  concurrent stress with `--backend may|crossbeam`, `--max-len` backpressure,
  and spin-then-sleep `wait_backoff` (64 spins then 50 µs sleep, `336009d`).

Public API: a shared `mpmc::Queue` (`push`, `pop`, `bulk_pop`, `len`,
`is_empty`, all safe for concurrent use, `Send + Sync` for `T: Send`, and
`Default`), like `crossbeam_queue::SegQueue`; there are no split
`Sender`/`Receiver` handles and no `peek`/`peek_with` methods because
producers and consumers share the head and tail directly.

### mpmc performance

Measured 2026-12-22, before the 2026-12-23 `c454691`/`5d79887` changes; no
updated multi-round numbers are recorded on master.

Linux host (same host/config as spmc above; 3 alternating rounds of the multi
benchmarks; crossbeam `SegQueue` rows are the same-binary controls; medians):

Current backend (hybrid):

| Bench | Hybrid | Crossbeam |
|---|---:|---:|
| `single_thread_test` | 17.2 ns | 23.4 ns |
| `multi_1p1c_test` | 17.87 ms | 55.04 ms |
| `multi_2p1c_test` | 24.45 ms | 50.68 ms |
| `multi_1p2c_test` | 33.08 ms | 49.54 ms |
| `multi_4p4c_test` | 14.25 ms | 31.71 ms |
| `bulk_1p1c_bench` | 32.45 ms | — |
| `bulk_4p4c_test` | 34.68 ms | — |

Historical ring backend (removed):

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
rounds before it measured 1p1c 36.9 ms, 2p1c 38.9 ms, 4p4c 39.2 ms; `1p2c`
stayed roughly flat (32.0 -> 33.1 ms), where many-consumer head CAS and block
`used` contention dominate. The hybrid backend beats
`crossbeam_queue::SegQueue` on every measured multi-threaded shape. After the
hint moved into the ring-index head word, a spot check measured single
17.0 ns, 1p1c 16.4 ms, 2p1c 25.3 ms, 1p2c 29.0 ms, and 4p4c 14.8 ms, still
ahead of the crossbeam controls.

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
  publishes the current tail block's start index (stored before the tail
  pointer store at a block handoff), so `push_index` — and therefore safe
  `len`/`is_empty`/`peek` from any thread — never dereferences a stale
  packed-tail block snapshot. `block_start` is published with a plain store
  before the tail pointer store while the switch bit still blocks other
  producers, so a producer delayed at a handoff cannot regress it; while the
  switch bit is set, `push_index` treats the slot offset as 0 (the next push
  position is the next block's start). `READY_SPINS = 4` (`527ae5e`, shared
  by both backends) makes `pop`/`bulk_pop` spin briefly on the head slot's
  ready flag before reading the tail index to decide empty/claimed, avoiding
  a cross-core transfer of the producer-hot tail cache line on every push in
  the 1p1c case. The accepted provenance/tail-ABA caveats of the original
  algorithm remain (see the "Findings" and "Rejected approaches" sections
  below).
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
  atomic tracking the current head block's start index (the block's own
  `start` is a plain immutable `usize`, `20801e6`). `start` is stored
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
  (single producer) and is `#[inline(always)]` (`7d67f9b`) so the scheduler's
  local run queue push inlines into the schedule callback; `pop`/`bulk_pop`
  remain safe multi-consumer methods.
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
  follows; the current legacy backend rolls these claims back with
  `rollback_head` instead); Rust provenance/Miri also flags the recycled
  pointer. Perf: origin
  beats current only on concurrent public `pop` (`1p2c`: Linux 19.46 vs
  24.50 ms, Windows 22.1 vs 30.9 ms); current is faster on single and `1p1c`,
  and on Windows `bulk_pop` (18.4 -> 9.4 ms; Linux bulk tied). `may` itself
  uses `local_pop`/`bulk_pop`/steal, not concurrent public `pop`.
- Use `spmc::BLOCK_SHIFT = 6` (`BLOCK_SIZE = 64`, blocks 128-byte aligned for
  the low switch bit). Measured faster than shift 5 on single/1p1c/1p2c/bulk;
  shift 7 was mixed (slightly faster single/1p1c, slower/noisier 1p2c/bulk)
  and doubles the inline `bulk_pop` `SmallVec` stack footprint.
- `may_queue` is now `0.3.1` (tag `may_queue_0.3.1` at `b6853b0`) and root
  `Cargo.toml` pins `may_queue = { version = "0.3.1", path = "may_queue" }`.
  `may` re-exports `may_queue as may::queue`, so decide the `may` release
  version when the post-`0.3.54` queue work is released (`0.4.0` for strict
  semver if re-exported breaking API counts; `0.3.55` otherwise). `may` is
  still `0.3.54` (`72d3b6a` tag) while master carries the unreleased queue
  work.
- The `ring` backends keep spmc/mpsc indices as `usize` in the `0..SWITCH`
  ring via `INDEX_MASK` instead of colliding with the top switch bit. The
  wrap lands on a block boundary and reuses the normal switch handoff,
  removing the previous permanent stall after ~2^31 pushes on 32-bit. The
  remaining theoretical ABA window (a thread stalled across a full cycle;
  ~2^31 pushes on 32-bit, ~2^63 on 64-bit) is accepted and documented, like
  crossbeam's `usize` fallback. The default `legacy` backends instead pack
  `(block | id)` with `SWITCH = 1 << BLOCK_SHIFT` above the slot id and align
  blocks to 128 bytes, so they build on 32-bit too; their accepted
  provenance/pointer-ABA caveat is documented in the module docs.
- For the `ring` backends, cache layout remains asymmetric: mpsc
  `Tail.index`/`Tail.block` each have their own cache line, while spmc
  `Head.index`/`Head.block` share one `CachePadded` region. Benchmarks below
  show both symmetry alternatives regress performance. The legacy backends
  have their own layouts (see the "Current ... design" sections).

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

Commits on master after `6cebffe` (queue/docs changes through `336009d`):

```
336009d perf(test): back off with sleep in mpmc_stress poll loops
7d67f9b perf(queue): inline spmc legacy push and use local may_queue
b6853b0 docs(queue): release may_queue 0.3.1 and update handoff notes
3216652 feat(queue): make Queue::new a const fn across spsc/mpsc/spmc/mpmc
527ae5e perf(queue): avoid producer tail reads in mpsc pop/bulk_pop
331261f test(queue): tune mpmc_stress default thread counts and durations
a56e32a test(queue): use single pop for crossbeam bulk_pop backend
73a92ae feat(queue): add --max-len backpressure to mpmc_stress
5d79887 perf(queue): fill mpmc bulk batches in reverse order
c454691 perf(queue): use Release stores for spare links and Relaxed head_index loads
4099330 test(queue): add crossbeam backend option to mpmc_stress
fd4ba78 refactor(queue): drop mpmc ring backend and flatten mpmc module
6a90b99 test(queue): add mpmc stress example
8bc8297 fix(queue): avoid mpmc legacy head pointer ABA
a839046 fix(queue): fix mpmc block preallocation use-after-free
5576331 feat(queue): add mpmc queue with legacy and ring backends
6e52630 docs(queue): add may_queue README
01c9119 may_queue: bump version to 0.3.1
5eb5aed :pencil: cargo fmt
e7b66e8 refactor(queue): hoist legacy spmc rollback check before handoff
832989c feat(queue): default to legacy backends and gate ring behind feature
a7629c7 perf(queue): preallocate legacy mpsc next-next block at slot zero
20801e6 refactor(queue): store legacy spmc block start as plain usize
0e826b9 fix(queue): roll back speculative spmc claims instead of waiting
bc16eb5 perf(queue): replace legacy spmc sleep waits with backoff
b8021a0 docs(queue): note legacy spmc wait is rare ABA case
4c798cc docs(queue): explain benign head ABA in legacy spmc
bfe4cff perf(queue): use original packed-pointer spmc on 64-bit
a9c0c7f refactor(queue): remove spmc Local drop emptiness check
0b353d6 docs(changelog): fold post-review fixes into may_queue 0.3.0
77b574a fix(queue): address 0.3.0 review findings
eeb3c03 docs(changelog): finalize may_queue 0.3.0 entry
83d6d8e perf(queue): avoid tail block_start RMW in legacy mpsc
03164ea fix(queue): keep legacy mpsc tail block_start monotonic
f213d91 docs(queue): explain benign tail ABA in legacy mpsc CAS
2eecab6 perf(queue): use original packed-pointer mpsc on 64-bit
425a380 docs(queue): note spmc original algorithm, caveats, and perf tradeoffs
ab32188 docs(queue): note performance priority and original mpsc baseline
e2398fc docs(queue): finalize may_queue 0.3.0 changelog
140068a fix(queue): clarify spmc contracts, dedupe pop, and expand tests
a58b531 fix(queue): harden mpsc ordering, docs, and drop/len tests
28d0b16 docs(queue): enforce missing_docs and document public items
b598ab6 refactor(queue): rename spmc Steal::is_empty to has_tasks
220234c refactor(queue): drop duplicate spmc Local::is_stealable
0e5bb81 feat(queue): publish unsafe Queue::peek in spsc and mpsc
16bc4ee feat(queue): add peek_with to spsc and mpsc receivers
821efc6 refactor(queue): take &self in handle APIs
ab1753a feat(queue): implement Debug and unwind safety for split handles
98e7b48 may_queue: bump version to 0.3.0
708e1e0 refactor(queue): replace mpsc wait_next_block with asserted next_block
034f089 docs(queue): record Linux perf results and old_block removal
3f976cf perf(queue): remove mpsc delayed old-block reclamation
8225e1c docs(queue): update handoff for queue-redesign
```

Root `may` commits after `b6853b0` (other than the queue commits above):

```
420de42 refactor: drop umbrella crossbeam dep in favor of may_queue::mpmc::Queue
bde88a3 perf(scheduler): force-inline run_coroutine in worker loop
d0c001a perf(scheduler): cut per-yield hot-path overhead
1410cf3 perf(scheduler): avoid cloning Coroutine handle in park_timeout_impl
```

Note: `93bc370` mentioned in older notes is not on master (it was on the old
queue-redesign branch); its master equivalent is `a839046`.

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

## Current spmc design (`may_queue/src/spmc/`)

`spmc/mod.rs` holds the public split handles (`Sender`/`Receiver`), `channel`,
`Local`/`Steal`, `Queue::split`, shared constants, stable tests, and nightly
benches. Backend selection is compile-time:

- `spmc/legacy.rs` (default, `cfg(not(feature = "ring"))`): the original
  0.2.0 packed-pointer head algorithm. `Head` = `CachePadded` with
  `ptr: AtomicPtr<BlockNode<T>>` packing `(block | id)`, a switch bit
  `HEAD_SWITCH = 1 << BLOCK_SHIFT` (bit 6, just above the 6-bit slot id), and
  on 64-bit targets a top-bit `HEAD_HAS_NEXT` tag (`BlockNode` stays
  `#[repr(align(128))]`), plus
  `start: AtomicUsize` tracking
  the head block's global start. `Tail` = `CachePadded` with `index` and
  producer-only `block`; `BlockNode` has `data: [Slot<T>; BLOCK_SIZE]`, `used:
  AtomicUsize`, `next`, and a plain `start: usize` (immutable after creation,
  `20801e6`). `BLOCK_SHIFT = 6`, `BLOCK_SIZE = 64`, `BLOCK_MASK = 63` are
  private in `spmc/mod.rs`.
- `spmc/ring.rs` (`cfg(feature = "ring")`): the ring-index + block-hint
  algorithm. `Head` = `CachePadded` with ring `index` + `block` hint,
  `HEAD_SWITCH = 1 << (usize::BITS - 1)`, `INDEX_MASK = HEAD_SWITCH - 1`, and
  `wrap_distance(from, to) = to.wrapping_sub(from) & INDEX_MASK`. `Tail` =
  `CachePadded` with ring `index` + producer-only `block`; `BlockNode` has
  `data`, `used`, and `next` (no `start`). Its wrap test lives under
  `spmc::ring::tests::index_wrap`.

Legacy `Queue` behavior on master:

- `Queue::new` is a `const fn` with null block pointers (`3216652`). The first
  `push` allocates block 0, stores `head.ptr` Release, then stores
  `tail.block` Relaxed. `BlockNode::new` uses `alloc_zeroed` so a large block
  never materializes on the caller's stack; `Drop` drains item-wise and returns
  early when no block was allocated.
- `Queue::push` is `unsafe` (single producer) and `#[inline(always)]`
  (`7d67f9b`): uses `unsync_load` on the producer-only tail fields, writes the
  slot, issues a `Release` fence, allocates/stores the next block when
  `new_index & BLOCK_MASK == 0`, and commits `tail.index` with `Release`.
- `pop`/`local_pop`/`bulk_pop` CAS the packed `head.ptr`. On the last slot
  (`id == BLOCK_MASK`) the CAS target sets `HEAD_SWITCH`; the winner installs
  `block.next` into `head.ptr`, storing `head.start` (`Release`) before the
  packed head store, then clears the switch. `mark_slots_read` frees the block
  when `used` reaches zero. A stale `tail_block`/`push_index` snapshot can
  claim not-yet-pushed slots; `rollback_head` restores the head with a weak
  CAS (`AcqRel`/`Relaxed` failure) after an Acquire pre-check, using
  `Backoff::snooze` while other speculative claimants ahead roll back. No
  block-reuse ABA occurs during rollback because the unread claimed slot keeps
  `used > 0`.
- `bulk_pop` retries the outer loop with fresh snapshots after a rollback and
  returns up to one block's worth via `copy_to_bulk`. `local_pop` no longer has
  the skip-slot `tail.index += 1` path or its `assert_eq!`.
- `len`/`is_empty` compute `head_index` from `head.start` + masked head slot
  (switch bit treated as slot 0) and compare with the tail index; they never
  dereference a block loaded from the packed head. `head.start` is stored
  Release before the packed head store at a handoff, so readers only
  underestimate.
- The packed head carries the `HEAD_HAS_NEXT` hint (top bit tagging on 64-bit
  targets, 128-byte aligned blocks; disabled on 32-bit): when the head block is known to be fully pushed, consumers
  skip tail snapshot loads and rollback until the next block handoff; see
  "2026-12-25 spmc `has_next` optimization" below. `pop`/`local_pop`/`bulk_pop`
  are marked `#[inline]` in this backend.
- `Steal::steal_into` compares the shared `Queue` allocation with
  `Arc::ptr_eq`; `Sender` is non-cloneable `!Sync` and pushes through `&self`;
  `Receiver` is cloneable and supports concurrent `pop`/`bulk_pop`; `Local` is
  `!Sync` and dropping it leaves queued entries in the queue.
- Stable tests in `spmc::tests`: boundaries, bulk boundaries, `has_next_full_blocks`,
  drop counts, split multi-consumer/bulk, local/steal stress, and `len_never_exceeds_pushes`.

Ring `Queue` behavior (same public API): push (`unsafe`, single producer)
stores the slot at `push_index & BLOCK_MASK`, masks `new_index`,
allocates/stores the next block (and publishes `tail.block`) when
`new_index & BLOCK_MASK == 0`, then commits `tail.index` Release. `pop`/
`local_pop` CAS only the scalar `head_index` from `H` to `(H + 1) & INDEX_MASK`
(or `end` for bulk), so block-address reuse cannot ABA within a ring cycle;
empty is ring equality of `head_index` and `tail_index`. On the last slot the
CAS target sets `HEAD_SWITCH`; the winner loads `block.next`, stores
`head.block`, stores the masked `new_index` Release (clearing the switch),
and other consumers `backoff.snooze()` while it is set; wrap lands on a block
boundary and stores `new_index = 0`. `bulk_pop` uses `available =
wrap_distance(head_index, tail_index)`, `len = min(available, BLOCK_SIZE -
(head_index & BLOCK_MASK))`, `end = (head_index + len) & INDEX_MASK`,
`crossing = end & BLOCK_MASK == 0`; `copy_to_bulk` takes `(start, len)` and
`mark_slots_read(len)`. `len` uses `wrap_distance(masked head, tail)`;
`is_empty` compares masked head and tail for equality. Both are approximate
under concurrency and never dereference a block. The ring head index also
carries `HEAD_HAS_NEXT` below `HEAD_SWITCH`, and `INDEX_MASK = HEAD_HAS_NEXT -
1` (wrap ~2^62 on 64-bit / ~2^30 on 32-bit); `pop_with_tail`/`bulk_pop` lazily
load the tail only when the hint is clear (see "2026-12-25 spmc `has_next`
optimization").

### spmc performance (HEAD with BLOCK_SHIFT=5, 3-round medians)

The "Current" columns below are from the ring-index backend that was default
at measurement time (with `BLOCK_SHIFT = 5`); master now defaults to legacy
with `BLOCK_SHIFT = 6` (see the 2026-12-21 spmc update table above for legacy
numbers).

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
on stack, larger blocks waste memory for small queues/large T. The user kept 5
at the time; the 2026-12-21 spmc update later settled on `BLOCK_SHIFT = 6`
(current on master).

Remaining spmc weakness (ring backend only): public `Queue::pop` with many
consumers (`1p2c`) is slower than the old packed-pointer design because
block-boundary handoff needs two stores (`head.block` + `head.index`) and
consumers spin on the switch. Crossbeam has the same boundary handoff issue
and is much slower here; `may` itself uses `bulk_pop`/`local_pop`, not
concurrent public `pop`. The default legacy backend restores the original
packed-pointer `1p2c` performance (see the 2026-12-21 spmc update table).

## Current mpsc design (`may_queue/src/mpsc/`)

`mpsc/mod.rs` holds the public split handles (`Sender`/`Receiver`), `channel`,
shared constants (`BLOCK_SHIFT = 6`, `BLOCK_SIZE = 64`, `BLOCK_MASK = 63`,
`READY_SPINS = 4`), stable tests, and nightly benches. Backend selection is
compile-time:

- `mpsc/legacy.rs` (default, `cfg(not(feature = "ring"))`): the original 0.2.0
  packed-pointer tail algorithm. `Tail` = `CachePadded` with
  `ptr: AtomicPtr<BlockNode<T>>` packing `(block | id)` and
  `TAIL_SWITCH = 1 << BLOCK_SHIFT` (bit 6), plus `block_start: AtomicUsize`;
  `Head` is unpadded with `index: AtomicUsize` + `block: AtomicPtr`;
  `BlockNode` is `#[repr(align(128))]` with `data: [Slot<T>; BLOCK_SIZE]`
  (`value` + `ready: AtomicUsize`), `next`, and `start: usize`.
- `mpsc/ring.rs` (`cfg(feature = "ring")`): the ring-index + block-hint
  algorithm. `Tail` has separate `CachePadded<AtomicUsize>` `index` and
  `CachePadded<AtomicPtr<BlockNode<T>>>` `block` hint (intentionally different
  from spmc's single padded `Head`; see rejected layout experiment above);
  `TAIL_SWITCH = 1 << (usize::BITS - 1)`, `INDEX_MASK = TAIL_SWITCH - 1`,
  `wrap_distance`. `Head` is unpadded (`index` + `block`) and has no switch
  bit. `BlockNode` has `data`, `next`, and no `start`. Its wrap tests live
  under `mpsc::ring::tests` (`index_wrap`,
  `drop_drops_every_value_once_across_wrap`).

Legacy `Queue` behavior on master:

- `Queue::new` is a `const fn` with null pointers (`3216652`). The first
  `push` claims `TAIL_SWITCH` as an initialization lock on the null tail,
  allocates block 0 and block 1, links `init.next = next` Relaxed, stores
  `head.block` Release, stores `tail.ptr = pack(init_block, 1)` Release
  (claiming slot 0), preallocates the next-next block via `ensure_next_next`,
  then publishes slot 0. `BlockNode::new` uses `alloc_zeroed` to avoid
  materializing a block on the stack; `Drop` drains item-wise via unsafe
  `pop`, returns early when no block was allocated, and otherwise frees the
  final block, its next block, and `next.next` if non-null (slot-0
  preallocation may leave one extra prefetched block).
- Producer `push` CASes `tail.ptr`: if `id < BLOCK_MASK` the new tail is
  `pack(block, id + 1)`, otherwise the target sets `TAIL_SWITCH`. The slot-0
  producer preallocates the next-next block via `ensure_next_next(block.next)`
  (CAS `next.next: null -> new_block`) outside the boundary switch. The
  last-slot producer sets the switch, runs the `ensure_next_next` fallback,
  stores `block_start = block.start + BLOCK_SIZE` Release, stores
  `tail.ptr = next_block` Release (clearing the switch), then publishes the
  last slot value (`block.set` writes the value then stores `ready` Release).
  `block_start` is always stored before `tail.ptr`, keeping it monotonic while
  the switch blocks other producers.
- `push_index()` loads `block_start` Acquire and `tail.ptr` Acquire, treating
  the slot offset as 0 while the switch bit is set; it never dereferences a
  block snapshot.
- `pop`/`bulk_pop` are `unsafe fn` requiring single-consumer use. `pop` uses
  `unsync_load` on `head.index`/`head.block`; if the head slot is not ready it
  spins `READY_SPINS = 4` iterations on the slot's `ready` flag before
  consulting `push_index()` (returning `None` if `pop_index >= push_index`,
  otherwise spinning in `get` until the producer publishes). It then stores
  `head.index = pop_index + 1` Release. At a block boundary it loads
  `head.next`, stores `head.block = next` Relaxed, and frees the old block
  immediately; producers install `next` and run `ensure_next_next` before
  publishing the last slot ready, so no producer can still access the old
  block (the old `old_block` one-block-delayed reclamation was removed).
  `bulk_pop`'s `fast_bulk_pop` tries ready slots within the current block,
  masks `new_index`, and moves/frees the block when `new_index & BLOCK_MASK ==
  0`; the fallback combines `bulk_end(pop_index, push_index)` capped at the
  block boundary with `copy_to_bulk`.
- `len`/`is_empty` are safe and approximate: `push_index().saturating_sub(
  head.index.load(Acquire))`; `is_empty` is `len() == 0`.
- `peek` is an `unsafe fn` on `Queue` requiring single-consumer access and no
  pop while the reference is held, and is exposed safely as `Receiver::peek`
  (borrow tied via `&mut self`, `Receiver` is `!Sync`) and
  `Receiver::peek_with` (closure scoped, guarded by a `Cell<bool>` reentrancy
  flag; `pop`/`bulk_pop` panic inside it). Split API: cloneable `Sender`
  (`Send + Sync` for `T: Send`), `!Sync` `Receiver` (`pop`/`bulk_pop` take
  `&self`), `channel`.
- `mpsc_list.rs` was removed; `mpsc_list_v1.rs` remains (used by `timeout_list`).

Ring `Queue` behavior (same public API): `push` CASes `tail.index` on the
masked next index (top bit `TAIL_SWITCH` during a block transition); wrap to 0
happens at `INDEX_MASK` (last slot of a block, `id == BLOCK_MASK`) and reuses
the normal switch handoff. It loads the `tail.block` hint only when
`block_start` changes (cached across CAS retries, reset while switch is set);
the slot-0 producer preallocates the next-next block via `ensure_next_next`
before publishing slot 0, and the last-slot producer sets `TAIL_SWITCH`,
runs the `ensure_next_next` fallback, stores `tail.block = next_block`,
stores the masked `new_index` Release to clear the switch, then publishes the
last slot value. `push_index()` is `tail.index.load(Acquire) & INDEX_MASK`
with no block dereference. `pop`/`bulk_pop` use the same `READY_SPINS = 4`
slot-ready spin before consulting `push_index()`; `len` is
`wrap_distance(head, push_index)` and `is_empty` uses equality. The ring
backend has the same `Drop` block cleanup (final block, next block, and
`next.next` if non-null) and caps its bulk fallback at `BLOCK_SIZE - offset`
before `copy_to_bulk(pop, len)` (no `bulk_end` helper).

### mpsc call-site updates for unsafe pop/bulk_pop

Safety comments were added at all callers:
- `src/sync/mpsc.rs`: `Receiver` is `!Sync`; `Receiver` owns the single
  consumer side (`try_recv`, `drop_port`).
- `src/scheduler.rs`: each worker id owns `global_queues[id]`; only that worker
  calls `collect_global(id)`.
- `src/cqueue.rs`: `Cqueue::poll` documented single poller; `ev_queue.pop`.
- `src/timeout_list.rs`: timer thread is sole consumer of `remove_list`.
- `src/io/sys/unix/select_loop.rs`: shard-owning thread drains `free_ev`.
- `may_queue/src/mpsc/{mod,legacy,ring}.rs` tests/benches and
  `may_queue/tests/block_alloc_stack.rs`.

### mpsc performance (3-round medians, high variance)

The "Current" columns below are from the ring-index backend that was default
at measurement time; master now defaults to legacy (the original 0.2.0
packed-pointer algorithm plus `block_start`, `ensure_next_next`, and
`READY_SPINS`), so the `Origin` column is the closest historical baseline for
current `mpsc` performance. No fresh multi-round legacy numbers are recorded
on master yet.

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

Windows (ring backend): mpsc is ~1.9x faster than crossbeam on 2p1c, but
~20–25% slower on 1p1c in the latest medians (high variance; run multiple
alternating rounds with crossbeam control rows). Linux (ring backend):
current was ~2.0x faster than crossbeam on 1p1c and ~1.5x faster on 2p1c, but
origin was faster than the ring backend on every multi-threaded bench (1p1c
~9%, 2p1c ~20%, bulk_pop_1p1c ~7%, bulk_2p1c ~27%). Cross-binary crossbeam
controls differed by ~6–12%, so the 2p1c and bulk_2p1c gaps look real (rounds
were fairly consistent); unlike Windows, where the ring backend was ~11%
faster than origin on 2p1c. Master now defaults to legacy; re-benchmark
legacy against origin/crossbeam before citing these ring rows. `mpsc`
`BLOCK_SHIFT` stays 6 unless intentionally changing public `BLOCK_SIZE`.

## Open items / next steps

1. **Release/versioning**: `may_queue` 0.3.1 is released and tagged
   `may_queue_0.3.1` (`b6853b0`); root `Cargo.toml` pins
   `may_queue = { version = "0.3.1", path = "may_queue" }`. Root `may` is still
   `0.3.54` (tag `0.3.54` at `72d3b6a`); master has unreleased post-tag commits
   (`420de42`, `bde88a3`, `7d67f9b`, `d0c001a`, `1410cf3`, `336009d`). Root
   `CHANGES.md` has no `[Unreleased]` section at the top and its `0.3.54`
   entry was edited to include the `may_queue` 0.3.1/mpmc bullet; decide
   whether to release `may` 0.4.0 (strict semver if the re-exported breaking
   API counts) or `0.3.55`, and consider adding an `[Unreleased]` section for
   post-tag commits. `may_queue/CHANGES.md` `[Unreleased]` now records the
   spmc/mpmc `has_next`, inline/mid-block upgrade, and adaptive bulk delay
   changes.
2. **mpsc perf**: master now defaults to `legacy` (original packed-pointer tail
   + `block_start` + `ensure_next_next` + `READY_SPINS`), so the earlier ring
   backend gap vs origin no longer applies directly. Fresh Linux alternating
   rounds of `legacy` vs crossbeam controls were recorded in the 2026-12-28
   section below; Windows rounds (especially 1p1c) are still pending. The
   `ring` backend stays behind the `ring` feature; its measured rows remain in
   "mpsc performance". Keep `mpsc` `BLOCK_SHIFT` at 6. The small-batch
   `bulk_pop` adaptive delay for both mpsc backends is committed
   (`668277f`/`9f49cd1`/`d038ab0`, feature-gated in `98ebb85`).
3. **spmc**: master now defaults to `legacy`, recovering the original public
   `pop` `1p2c` performance (see the 2026-12-21 spmc update table: Windows
   23.75 ms vs crossbeam 56.91 ms; WSL2 25.6-26.3 ms vs crossbeam 46.3-47.8
   ms). `spmc::legacy::Queue::push` is `#[inline(always)]` (`7d67f9b`) for the
   scheduler local-queue yield path. The `ring` backend stays behind the `ring`
   feature and retains the old `1p2c` weakness on partial blocks; the
   2026-12-25/26 `has_next` and small-batch `bulk_pop` delay optimizations are
   implemented in both backends (committed in `34014b3`/`47df108`/`7856d63`,
   see the sections below) and give a large `pop`/streaming-bulk win when the
   producer is ahead. Fresh Linux alternating rounds of legacy on master are
   recorded in the 2026-12-28 section below; Windows rounds are still worth
   recording.
4. **32-bit soundness**: the `ring` backends mask indices into the
   `0..SWITCH` ring, so indices repeat every ~2^31 pushes (`mpsc` ring) or
   ~2^30 pushes (`spmc` ring and `mpmc`) on 32-bit; a thread stalled across a
   full cycle could hit stale-snapshot ABA (theoretical, accepted and
   documented). The default `legacy` backends use the switch bit at
   `1 << BLOCK_SHIFT` (bit 6) and 128-byte block alignment on all targets
   (`spmc` uses the top pointer bit as `HEAD_HAS_NEXT` on 64-bit, disabled on
   32-bit), so they build on 32-bit too, with the accepted provenance/pointer-ABA
   caveat. `mpmc`'s head
   ring wraps at `HEAD_HAS_NEXT` (~2^30 on 32-bit) and its tail keeps the
   packed-pointer provenance caveat. If strict soundness is required, revisit
   64-bit `Index`/`AtomicIndex` (`AtomicU64` where available) or
   `portable-atomic`; see rejected approaches.
5. **Full Miri**: the boxed `AtomicOption` fallback stores the boxed value
   behind an `AtomicPtr`, preserving pointer provenance, so the pre-existing
   `atomic_option::tests::boxed_concurrent_hand_off` Miri failure is fixed.
   Re-verified 2026-12-28: full Miri found a data race in `mpsc` (legacy and
   ring) and `spsc::Queue::peek` between the consumer's `head.block`
   `unsync_load` and the first producer's lazy-init `head.block` `Release`
   store; the consumer now uses an atomic `Acquire` load (fixed in the
   working tree, see the 2026-12-28 section below). After the fix,
   `cargo +nightly miri test -p may_queue --lib` (86 passed),
   `cargo +nightly miri test -p may_queue --test block_alloc_stack` (4 passed),
   the ring wrap tests (`mpsc::ring::tests::index_wrap`,
   `mpsc::ring::tests::drop_drops_every_value_once_across_wrap`,
   `spmc::ring::tests::index_wrap`), and ring `mpsc::test::bulk_2p1c_test`
   pass. The default legacy packed-pointer backends carry the accepted
   provenance/ABA caveat documented in their module docs.
6. **`mpsc_list_v1.rs`**: reviewed in the 2026-12-28 pass (no code change):
   nodes are refcounted (handle + list), the consumer-only `advance` clears the
   link bit and frees the old tail only after observing `next` with `Acquire`,
   `push` only dereferences `prev` returned by the head swap (which cannot be
   retired until its `next` link is published), and `Entry::remove` claims
   values with an `AtomicOption` swap while concurrent `pop`/`peek_with` wait
   or retire tombstones. Producer `tail` loads are `Relaxed` but only compared,
   never dereferenced. `remove_races_with_pop` passes under full Miri.
   `mpsc_list.rs` was removed.
7. **Minor docs**: resolved in the 2026-12-28 pass: `mpsc/legacy.rs`,
   `mpsc/ring.rs`, `spmc/legacy.rs`, and `spmc/ring.rs` `Queue` docs now
   describe the `ring`-feature backend selection on all targets instead of
   "On 64-bit/non-64-bit targets" wording. Root `docs/` is excluded from the
   published crate package.
8. **mpmc**: the single hybrid backend is implemented and tested (stable tests,
   `mpmc_stress`, and Miri on key concurrent tests). The `mpmc` ring backend
   was removed (`fd4ba78`); `c454691` and `5d79887` added Release spare links,
   Relaxed `head_index` loads, and reverse-order bulk fill. `mpmc_stress`
   supports `--backend may|crossbeam`, `--max-len` backpressure, default
   4p/4c/60 s, and spin-then-sleep `wait_backoff`. Open: if many-consumer
   contention shows up, consider replacing the shared block-level `used`
   fetch_sub with per-slot read state (prototyped; per-slot/contiguous layouts
   fixed the pop-only imbalance but regressed 4p4c/bulk benchmarks, so
   reverted); consider a `has_next`-aware `is_empty` fast path. `be3683f`
   added `#[inline]` + mid-block `HEAD_HAS_NEXT` upgrade to `mpmc` `pop`, and
   `af741a8` added the small-batch adaptive delay to `mpmc::bulk_pop` (now
   progress-gated, see the 2026-12-28 section; `SMALL_BATCH_SPINS` and
   `SMALL_BATCH_DELAY_REARM` tune pause length and reuse). Fresh Linux
   alternating rounds after the 2026-12-23 and 2026-12-26 changes are recorded
   in the 2026-12-28 section below.

## 2026-12-25 mpsc `has_next` experiment (no code change)

Question: `mpmc`'s `HEAD_HAS_NEXT` hint gave a large win there; the consumer
was suspected to be slower than producers in `mpsc`, so could the same trick
speed up `mpsc` (single consumer)? Experiments on Windows i7-12700H (release
builds of `mpsc_probe`, alternating baseline HEAD vs patched binaries, 1M
`usize` items, medians of 5 rounds):

- **Producer vs consumer single-thread throughput**: producer-only push took
  ~9.5-11.7 ms (~10-12 ns/item); consumer-only pop on a prefilled queue took
  ~4.1-4.5 ms on the same thread and ~4.8-5.0 ms from another thread
  (~4-5 ns/item). In 1p1c probes the sampled max queue length stayed ~500-800
  items out of 1M, and total time matched producer throughput: the single
  consumer is not slower than a producer for trivial work. Multi-producer
  push does not scale past one producer either (producer-only: 1p 9.5 ms,
  4p 9.5 ms, 8p 10.5 ms, 16p 13 ms), so the contended tail CAS is the
  bottleneck. A consumer that looks slower is usually doing extra per-item
  work or is tight-polling an empty queue; `bulk_pop` was only ~5-8% faster
  than `pop` at 1-8 producers in these probes and tied at 16 producers.
- **Variant A — producer marks `BlockNode::full`**: the last-slot producer
  stores `full = 1`; `pop`/`bulk_pop` check it on the slow (not-ready) path to
  skip `READY_SPINS`/`push_index()` and wait on the slot ready flag. Tests
  passed on both backends, but A/B probes showed ~10-20% slower at 4-16
  producers for both `pop` and `bulk_pop` (probably because the consumer's
  `full` loads share the block header cache line with `next`/`start` that
  producers touch at block boundaries). Rejected.
- **Variant B — consumer-local `Head::has_next`**: `has_next` is set lazily
  from `push_index()` on the slow path (`push_index >= block_start +
  BLOCK_SIZE`, or ring `wrap_distance(pop_index, push_index) >= BLOCK_SIZE -
  id`), reset when the head crosses a block boundary, and skips `READY_SPINS` +
  tail load when set. Tests passed on both backends (including ring wrap
  tests), but A/B medians were within noise / slightly worse overall (no
  consistent win, ~+5% at 1p, mixed at 4-8p, +17% at 16p pop_backoff).
  Rejected.

Why `has_next` helps `mpmc` far more than `mpsc`: `mpmc` has multiple
consumers and its `bulk_pop` must load `tail` to compute the available batch
length on every call; `mpsc` has one consumer, its ready-slot fast path never
reads the tail, and `mpsc::bulk_pop` already scans slot ready flags
(`fast_bulk_pop`) without touching the tail. In `mpsc` the tail load is only
needed on the empty/claimed slow path, and the hint saved too little there to
pay for the extra check/reset. The probe and patches were not kept; source is
unchanged from HEAD. Note for benchmarks on this machine: 20 producer threads
+ 1 consumer oversubscribes 20 logical CPUs and produces large outliers; use
<=16 producers or many alternating rounds.

## 2026-12-25 spmc `has_next` optimization

Unlike `mpsc` (where a single consumer is faster than the producer and a
`has_next`/`full` hint did not pay off), `spmc`'s consumer side was the
bottleneck. On Windows, 1M `usize` probe medians: producer-only push ~4.2-4.5
ms (~4 ns/item), single consumer `pop` on a prefilled queue ~13-15 ms (~13-15
ns/item), `bulk_pop` ~7.5-8.5 ms; streaming 1p1c `pop` ~14-15 ms (with 2-4
consumers ~15-20 ms), while 1p1c `bulk_pop` streaming ~4.3 ms. Causes: every `pop`
loaded `tail.index` + `tail.block` (producer-hot line) and `rollback_head`
loaded `tail.index` again; `bulk_pop` loaded the tail snapshots on every call;
`used.fetch_sub` per pop adds block-level contention.

Implemented the `has_next` hint in both `spmc` backends (committed in
`34014b3`, with the legacy top-bit tagging refined in `47df108`; the
small-batch `bulk_pop` delay from `7856d63` is described in the next
section):

- **`spmc/legacy.rs` (default)**: `HEAD_HAS_NEXT = 1 << (BITS - 1)` is the top
  bit (bit 63) of the packed head word on 64-bit targets, using the standard
  top-bit pointer tagging convention (user-space addresses leave bit 63 free;
  `BlockNode` stays 128-byte aligned); on 32-bit the flag is 0 and the original
  tail-snapshot path is used. `pack_next`/`head_has_next`
  set/test the bit; `unpack` masks it. When a consumer crosses into the next
  block it computes `tail_index >= next_start + BLOCK_SIZE` from a fresh
  `tail.index` load and encodes that in the new head word. While the hint is
  set, `pop`/`local_pop`/`bulk_pop` lazily skip the `tail.index`/`tail.block`
  snapshots, empty check and rollback check, and consume the rest of the block
  (bulk claims the whole remainder with `HEAD_SWITCH`); the tail is read once
  per block at the next handoff. `pop` also skips `rollback_head` when its
  `push_index` snapshot already shows `pop_index < push_index`, and
  `pop`/`local_pop`/`bulk_pop` are marked `#[inline]` (without `#[inline]` the
  larger `pop`/`bulk_pop` stopped inlining into small callers and the
  `single_thread_test`/streaming bulk probes regressed).
- **`spmc/ring.rs` (`feature = "ring"`)**: `HEAD_HAS_NEXT = 1 << (BITS - 2)`
  sits below `HEAD_SWITCH` in the ring head index; `INDEX_MASK = HEAD_HAS_NEXT
  - 1` so the ring wraps at ~2^62 on 64-bit / ~2^30 on 32-bit (same as
  `mpmc`; `index_wrap` test now starts at `HEAD_HAS_NEXT - BLOCK_SIZE`).
  `pop_with_tail`/`bulk_pop` lazily load the tail only when the hint is clear;
  at a block handoff the winner computes `wrap_distance(next_start,
  tail_index) >= BLOCK_SIZE` and stores the new head index with the flag. The
  ring backend keeps its lazy tail load on every non-hint path and recomputes
  the hint once per block.

Measurements (Windows i7-12700H; `cargo +nightly bench -p may_queue --
spmc::test`, two alternating rounds vs clean HEAD; medians/values):

| Bench | Baseline | Patched |
|---|---:|---:|
| `multi_1p1c_test` | 13.88 / 14.40 ms | 5.40 / 5.47 ms |
| `multi_1p2c_test` | 11.64 / 12.47 ms | 12.53 / 12.99 ms (tie/noise) |
| `bulk_1p2c_test` | 8.47 / 9.40 ms | 8.19 / 8.20 ms |
| `single_thread_test` | 4.47 / 4.48 ns | 4.63-4.93 ns (after `#[inline]`; was ~5.9 without) |
| crossbeam 1p1c control | 8.02 / 8.06 ms | 8.02 / 8.08 ms |
| crossbeam 1p2c control | 32.1 / 32.4 ms | 32.1 / 32.4 ms |

Pinned streaming probes (alternating rounds, 1M items, `pop` unless noted):
`stream_pop` c=1/2/4 was ~45-50% faster than baseline on legacy and ~37-45%
faster on ring; `prefill_pop`/`prefill_bulk` were roughly tied (+/- a few
percent, small regressions on some runs); streaming `bulk_pop` was neutral
within noise (and sometimes noisy +/- due to thread scheduling) because
`bulk_pop` in spmc already consumes ready blocks in batches. The legacy probe
also checked the producer `pushed_all` time: with `has_next` the consumer no
longer stalls the producer on the contended tail line. `single_thread_test`
is the only measured regression (a few percent after `#[inline]`), from the
extra flag branch on the non-full path.

Correctness checks: `cargo test -p may_queue` (80+4+8 pass),
`cargo test -p may_queue --all-features` (83+4+8 pass), and Miri
`spmc::tests::queue_boundaries`, `spmc::tests::bulk_pop_boundaries`, and
`spmc::ring::tests::index_wrap` pass. The legacy packed-pointer
provenance/ABA caveat is unchanged; `HEAD_HAS_NEXT` uses top-bit pointer
tagging via `map_addr` (masked before any dereference, like the existing low
slot/switch bits) and blocks remain 128-byte aligned. 32-bit
targets compile with the hint disabled in legacy and enabled (bit below
`HEAD_SWITCH`) in ring; no 32-bit target toolchain is installed on this
machine to run that check locally.

## 2026-12-26 mpmc/spmc bulk adaptive delay and hint tweaks

Commits on `master` (pushed): `47df108`, `be3683f`, `af741a8`, `7856d63`.

### `mpmc` hint/inline follow-ups (`be3683f`)

- Marked `mpmc::Queue::pop`/`bulk_pop` `#[inline]`.
- `pop` now upgrades `HEAD_HAS_NEXT` mid-block: when the hint is clear and its
  existing tail load sees the tail in a later block than `head.block`, the
  `new_head` CAS target carries `HEAD_HAS_NEXT`, so subsequent pops in the
  same block skip tail loads. Probe medians (pinned, alternating): small
  gains ~0–7% (`stream_pop` 4p1c ~-7%, prefill pop/bulk ~-1–-3%); official
  `single_thread_test` 9.43 -> 7.40 ns (mostly the `#[inline]` effect),
  `multi_1p2c` 23.84 -> 22.97 ms, `4p4c` tied; high variance on
  `2p1c`/`bulk_1p1c`.
- Tried encoding `HEAD_HAS_NEXT` in the top bit of the `Head::block` pointer
  (64-bit only, `HEAD_SWITCH`-only index mask) instead of the head index word:
  rejected. It was neutral on prefill/bulk but ~+23% slower on spin
  `stream_pop` 1p1c (extra untag mask on every pop), lost the mid-block
  upgrade (plain `head.block` store races with handoff), and lost 32-bit
  `has_next`. Reverted before release.

### `mpmc` bulk streaming bottleneck and adaptive delay (`af741a8`)

Investigation of the slow `bulk_1p1c_bench`/`bulk_4p4c_test` (~42/48 ms vs
~8 ms for pop streaming):

- A tight bulk consumer keeps the queue at ~4–10 items (probe max queue
  depth) and calls `bulk_pop` ~300k–600k times per 1M items (~2–3 items per
  batch). Producer `pushed_all` was ~28–32 ms vs ~7–10 ms alone: consumers
  reading the first item(s) from a 64-byte slot cache line while the producer
  is still writing the other 3 slots on that line bounce the line between
  cores once per item instead of once per line.
- Ruled out: copy order (forward vs reverse ~same), slot cache-line padding
  (still ~28 ms, hurts pop), and pure tail-line reads (300k `len()` polls
  alongside pushes stayed ~9.5 ms). Adding a small consumer pause after each
  batch let the producer get ahead: delay sweep external 0/1/4/16/64/256
  spins -> 26.5/18.8/8.9/7.3/20.3/69.8 ms, with calls dropping from 308k to
  16k (full blocks) and max queue depth rising.
- Added `SMALL_BATCH_LIMIT = BLOCK_SIZE` and `SMALL_BATCH_SPINS = 32` in
  `mpmc.rs` (`7856d63` later tuned spins to 64; see tuning notes in the
  `spmc` subsection). After the head CAS/handoff and before `copy_to_bulk`, if
  `len < BLOCK_SIZE`, run `SMALL_BATCH_SPINS` `spin_loop()` iterations (claimed slots stay
  held, `used > 0`, so the block is alive during the pause). Empty returns
  and full-block batches are not delayed. Delay-before-copy measured slightly
  better than after copy: `bulk_1p1c_bench` ~41.8 -> 6.82 ms,
  `bulk_4p4c_test` ~48.2 -> 12.17 ms; prefill bulk unchanged. Sparse
  single-item `bulk_pop` pays the 32-spin pause (probe ~0.1–0.6 us depending
  on run); the constants are local and tunable.
- Tried the same delay on `mpmc::pop` (only when `HEAD_HAS_NEXT` is clear):
  rejected. `pop` returns one item per call, so every sparse/single-thread
  pop pays it: `single_thread_test` 6.96 -> 507 ns (~73x); streaming pop
  already builds a backlog so it has no lockstep bounce to amortize.
- Note `bulk_pop` still spins in `BlockNode::get` if a claimed slot has not
  been published; the delay before copy lets producers publish in-flight
  slots first, reducing that spin overlap too.

### `spmc` bulk adaptive delay (`7856d63`)

- Moved the delay pattern into `spmc/mod.rs` as shared
  `SMALL_BATCH_LIMIT = BLOCK_SIZE` / `SMALL_BATCH_SPINS = 32` (tuned to 64 in
  the working tree), and applied it
  before `copy_to_bulk` in both `spmc/legacy.rs` (`end - pop_index <
  SMALL_BATCH_LIMIT`) and `spmc/ring.rs` (`len < SMALL_BATCH_LIMIT`).
- Tuning sweep (limit in {2,4,8,16,32,64}; spins in {16,24,32,48,64}, 1M
  pinned probes): `SMALL_BATCH_LIMIT` must stay `BLOCK_SIZE` (64); lower
  limits stop the feedback at partial batches and regress mpmc streaming
  (`stream_bulk` 4p4c ~26 ms at limit<=32 vs ~12 ms at 64; spmc legacy c4
  ~12-14 ms vs ~5.8 ms). There is no benefit to delaying full-block batches
  (`len == BLOCK_SIZE`), so 64 is the maximum useful threshold.
  `SMALL_BATCH_SPINS = 64` was chosen for throughput: mpmc probe `stream_bulk`
  1p1c/4p4c ~6.58/10.24 ms (vs ~7.25/11.97 ms at 32), official
  `bulk_1p1c_bench` 6.62 ms / `bulk_4p4c_test` 10.09 ms (vs 7.00/13.61 ms at
  32); spmc legacy c2/c4 ~3.78/4.69 ms (vs 4.15/5.52 ms at 32), ring c2/c4
  ~4.15/4.98 ms (vs 4.35/5.14 ms). Cost: sparse single-item `bulk_pop`
  latency rises to ~1.1 us per call at 64 spins (vs ~0.55 us at 32, ~0.28 us
  at 16; pause cost varies with SMT/background load). The delay helper and
  spin count now live in the crate root (`lib.rs`:
  `SMALL_BATCH_SPINS = 64`, `delay_small_bulk_batch(len, limit)`), with
  mpmc/spmc/mpsc passing `BLOCK_SIZE` as the limit; still local/tunable.
- Pinned probe medians (6 alternating pairs, 1M items):

| Shape | Legacy old | Legacy new | Ring old | Ring new |
|---|---:|---:|---:|---:|
| `stream_bulk` c=1 spin0 | 8.89 ms | 3.57 ms (-60%) | 6.57 ms | 3.81 ms (-42%) |
| `stream_bulk` c=1 spin16 | 4.96 ms | 3.47 ms (-30%) | 3.73 ms | 3.64 ms (-2%) |
| `stream_bulk` c=2 | 15.03 ms | 4.05 ms (-73%) | 5.84 ms | 4.29 ms (-27%) |
| `stream_bulk` c=4 | 19.74 ms | 6.24 ms (-68%) | 9.72 ms | 5.86 ms (-40%) |
| `prefill_bulk` c=1 | 4.23 ms | 3.94 ms (-7%) | 2.90 ms | 2.81 ms (-3%) |
| `sparse` (1 item/iter) | 2.55 ns | 115 ns | 4.72 ns | 114 ns |

  `spmc::test::bulk_1p2c_test` (prefilled, high variance) stayed ~9.25 ms
  ±6.5 ms.
- Tried the same mid-block `HEAD_HAS_NEXT` upgrade on `spmc` `pop`/
  `local_pop` (legacy used `push_index >= head.start + BLOCK_SIZE`; ring used
  `wrap_distance(index, tail_index) >= BLOCK_SIZE - id`): rejected. Legacy
  probe was within noise (-3% to +2%); ring showed a ~+7% regression on
  `stream_pop` c=2 spin from the extra per-call check. `bulk_pop` did not
  need it (it already crosses/recomputes at block boundaries when a block is
  full).

### `mpsc` bulk adaptive delay (working tree)

- mpsc has a single consumer and its streaming `bulk_pop` already batches
  better than mpmc (`fast_bulk_pop` scans ready slots and returns a prefix),
  but tight streaming still showed lockstep cache-line bouncing (stream
  `bulk_pop` 8.4-11.3 ms vs prefill 5.2-5.7 ms).
- The delay helper and spin count are shared in the crate root
  (`lib.rs`: `SMALL_BATCH_SPINS = 64`, `delay_small_bulk_batch(len, limit)`);
  mpmc/spmc/mpsc all pass `BLOCK_SIZE` as the limit.
- Both `mpsc/legacy.rs` and `mpsc/ring.rs` now delay before copying in both
  paths: `fast_bulk_pop` first scans the contiguous ready prefix with
  `BlockNode::is_ready`, delays on `count < BLOCK_SIZE`, then copies the
  ready values with `BlockNode::get_ready` (an unsafe read valid because the
  ready flag was observed with Acquire and producers never clear it); the
  tail-fallback path delays before `copy_to_bulk`. This matches the
  delay-before-copy placement in mpmc/spmc.
- Probe medians (6 alternating pairs, 1M items, 1 producer + 1 consumer):

| Shape | Legacy old | Legacy new | Ring old | Ring new |
|---|---:|---:|---:|---:|
| `stream_bulk` 1p spin0 | 8.45 ms | **6.32 ms (-25%)** | 9.33 ms | **6.47 ms (-31%)** |
| `stream_bulk` 1p spin16 | 8.59 ms | **6.28 ms (-27%)** | 9.27 ms | **6.38 ms (-31%)** |
| `stream_bulk` 4p | 10.17 ms | **6.96 ms (-32%)** | 11.32 ms | **7.74 ms (-32%)** |
| `prefill_bulk` | 5.65 ms | 5.48 ms (-3%) | 5.19 ms | 4.90 ms (-6%) |
| `sparse` (1 item/iter) | 25.8 ns | 1110 ns | 33.6 ns | 1137 ns |

  `stream_pop` results moved within noise (-5% legacy / +7% ring); pop code
  is unchanged. After moving the delay before `fast_bulk_pop`'s copy,
  `mpsc::test::bulk_pop_1p1c_bench` measured 5.94 ms (vs ~8.2 ms before the
  delay). `cargo test -p may_queue --lib mpsc` (20 pass) and `--features ring`
  (22 pass); full `cargo test -p may_queue` and `--all-features` pass
  (81/84 + 4 + 8).

### `spsc` published count, `READY_SPINS`, and HAS_NEXT (working tree)

- First tried per-slot ready tokens (`Slot { value, ready: AtomicUsize }`,
  `ready_token = index << 1 | 1`) with `READY_SPINS = 4` in `pop`. This cut
  `multi_1p1c_test` from 5.80 to ~2.31 ms, but doubled `Slot` size and
  regressed `single_thread_test` (1.64 -> 2.13 ns) and
  `bulk_pop_1p1c_bench` (21.79 -> ~27.4 ms). A dense value array plus a
  separate `[AtomicU8; BLOCK_SIZE]` ready array was worse (`multi_1p1c`
  8.6 ms). One ordering lesson: the ready flag must be published **after**
  `tail.index`, otherwise the consumer can pop a just-published slot and
  advance `head.index` to `tail + 1`, breaking the `index == push_index`
  empty check in the fallback path.
- Final best design: per-block `published: AtomicUsize` (`0..=BLOCK_SIZE`) on
  `BlockNode`, no `Slot` size increase. Producer: writes value, links the next
  block at a boundary, stores `tail.index = new_index` (Release), then stores
  `block.published = local_id + 1` (Release); `inner_cache` clears `published`
  before reusing a block. Consumer `pop`: checks `block.published() > id` to
  read the head slot without touching the producer-hot `tail.index`; retries
  `READY_SPINS = 4` times before the tail-index fallback. `bulk_pop`: if
  `published > id`, takes `published - id` values without a tail-index load;
  `published == BLOCK_SIZE` is effectively the HAS_NEXT full-block hint (take
  the rest of the block and cross to the next block), and small batches use
  the shared `crate::delay_small_bulk_batch(len, BLOCK_SIZE)`.
- Official `cargo +nightly bench -p may_queue -- spsc::bench`:

| Bench | Baseline (`bbee478`) | Published count + READY_SPINS + delay |
|---|---:|---:|
| `single_thread_test` | 1.64 ns | 1.88 ns (+15%) |
| `multi_1p1c_test` | 5.80 ms | **2.08 ms (-64%)** |
| `bulk_pop_1p1c_bench` | 21.79 ms | **2.01 ms (-91%)** |

  Without the small-batch delay `bulk_pop_1p1c` was 2.06 ms (`multi_1p1c`
  noisy ~2.11 ms); `READY_SPINS = 0` gave `multi_1p1c` ~2.16 ms and
  `READY_SPINS = 8` ~2.08 ms, so 4 is kept. Tests: `cargo test -p may_queue`
  (81+4+8), `--all-features` (84+4+8), `--no-default-features --lib spsc`
  (13) pass; Miri `spsc::tests::split_send_not_sync` passes.

### `may` bench regression fix: undelayed `bulk_pop` paths (2026-12-26)

- `cargo +nightly bench --bench lib` on `may` regressed after `1410cf3` once the
  queue work landed. Alternating medians of saved bench binaries showed two
  unrelated causes:
  - `yield_bench` (19.6 -> 31.8 ms) and `smoke_bench` (2.40 -> 3.62 ms): fat
    LTO stopped inlining `generator`'s `GeneratorImpl::resume` in the worker
    loop after `be3683f`/`9f49cd1` (it flipped back at `7856d63`). The
    out-of-line `resume` symbol is present in every slow binary and absent in
    every fast one. Fixed by `generator-rs` master `5e6ed5c` (force-inline the
    resume hot path); `may` now pins that generator rev.
  - `smoke_bench_1` (6.05 -> 7.32 ms) and `spawn_bench` (0.92 -> ~1.5-1.8 ms):
    the new small-batch delay in `mpsc::bulk_pop` (`668277f`, adjusted in
    `9f49cd1`) pauses every small batch drained by `Scheduler::collect_global`,
    and the `spmc::bulk_pop` delay (`7856d63`, raised to 64 spins in `358d68c`)
    pauses `Steal::steal_into` batches. Each small batch paid 64 `spin_loop`
    (`pause`) iterations on the scheduler path.
- Fix: keep the delayed `bulk_pop` for tight streaming bulk consumers, but add
  undelayed paths for scheduler-style callers:
  - `mpsc::Queue::bulk_pop_no_delay` in both backends, using a const-generic
    `DELAY` on `bulk_pop_inner`/`fast_bulk_pop`; `Scheduler::collect_global`
    and the selector `free_ev` drain call it.
  - `spmc::Steal::steal_into` calls the crate-private undelayed
    `bulk_pop_no_delay` (`spmc` legacy/ring `bulk_pop_inner::<false>`); the
    public `Queue::bulk_pop` / `Receiver::bulk_pop` stay delayed.
- Verification: `cargo test -p may_queue` (default/ring/all-features) and
  `may` `cargo test --lib` pass; alternating medians with the fixed tree are
  `yield_bench` 20.3 ms, `smoke_bench` 2.45 ms, `smoke_bench_1` 6.02 ms,
  `spawn_bench` 0.92 ms (matching `1410cf3`: 19.6 / 2.40 / 6.05 / 0.92 ms).

### Windows `may` bench gap (2026-12-26)

- On Windows the same HEAD measured `yield_bench` ~216 ms and `smoke_bench`
  ~23.4 ms (vs ~20 / ~2.5 ms on Linux): still ~10x. `smoke_bench_1` and
  `spawn_bench*` were already close (no continuous yield loop).
- Cause: `LOCAL_TASK_BUDGET = 64` (`daa36eb`) makes a continuously yielding
  worker return to the event loop and call `select` with a zero timeout every
  64 coroutine resumes. On Windows that is a `GetQueuedCompletionStatusEx(0)`
  IOCP syscall (~1.2 us single-threaded, much more under 16 pinned workers),
  paid ~156k times by `yield_bench`'s 10M yields. A probe that skipped that
  syscall for zero-timeout polls dropped `yield_bench` from ~216 to ~48 ms;
  raising the budget to 256/1024/4096 gave ~52/48/46 ms (no budget ~43 ms).
  The extra ~2x over Linux remaining after removing the syscalls is the
  Windows context switch (TEB stack bookkeeping save/restore) and win64
  callee-saved spills around the `sysv64` `clobber_abi` switch.
- Fix: raise `LOCAL_TASK_BUDGET` to 1024 (cross-platform; also slightly
  reduced Linux yields, verifying the round-trip cost mattered there too).
  Windows medians: `yield_bench` 216 -> 47.4 ms, `smoke_bench` 23.4 ->
  5.05 ms, `smoke_bench_1` 6.30 -> 5.76 ms, `smoke_bench_2` 4.75 -> 3.64 ms,
  `smoke_bench_3` 3.75 -> 2.72 ms, `spawn_bench_1` 0.87 -> 0.69 ms.
  Verified `cargo test --lib` (306 pass), `--test schedule`,
  `--test io_timeout_windows`, and `--test co_io_windows`.

## 2026-12-28 adaptive small-batch `bulk_pop` delay

The unconditional 64-spin small-batch delay added a large latency to sparse
`bulk_pop` calls (one item per call). It is now progress-gated in all four
queues (committed in `d038ab0`):

- Shared helper in `lib.rs`: `delay_small_bulk_batch(len, limit, delay_hint,
  progressed)` takes a per-queue `AtomicUsize` hint stored in the head cache
  line (`mpmc::Head`, `spmc::Head` legacy/ring, `mpsc::Head` legacy/ring,
  `spsc::Position` head; initialized to `0` in `Queue::new`).
  - `len >= limit` (full block) returns immediately without touching the hint.
  - `hint > 0`: decrement the hint (plain Relaxed load/store; lost updates
    between consumers are benign) and spin `SMALL_BATCH_SPINS = 64` loop
    iterations.
  - `hint == 0`: call the lazy `progressed()` check (no producer-hot load on
    the full-batch path); if it observed producer progress while claiming this
    small batch, arm the hint to `SMALL_BATCH_DELAY_REARM - 1 = 15` and pause,
    otherwise return without pausing.
  - Once the hint reaches 0 it is re-checked on the next small batch; full
    batches do not decrement it. Empty returns do not reset it (lockstep
    streaming sees frequent empty returns while catching up, and resetting
    there prevented the hint from staying armed).
- Progress detection per backend:
  - `mpmc`: `flags == 0` path records the pre-claim packed `tail.ptr` snapshot
    and compares it with a Relaxed post-claim load; `flags != 0`
    (`HEAD_HAS_NEXT`) has no tail snapshot, so it only reuses an already-armed
    hint.
  - `spmc` legacy: tail index snapshot from before the head CAS compared with
    the fresh `push_index` already loaded in the `new_id == 0` branch, or a
    Relaxed load in the `new_id != 0` branch; `has_next` blocks do not poll.
  - `spmc` ring: tail index snapshot vs the fresh `next_tail` already loaded
    on crossing, or a Relaxed load otherwise; `has_next` blocks do not poll.
  - `mpsc` legacy/ring: `fast_bulk_pop` loads `push_index()` only when the
    hint is 0 and requires the tail to be ahead of the claimed batch in the
    same block; the tail fallback compares a fresh `push_index()` with its
    pre-claim snapshot.
  - `spsc`: head path re-reads `block.published()` and checks it advanced past
    the claimed end; the tail fallback compares `tail.index` with its
    snapshot.
  - `bulk_pop_no_delay` paths are unchanged and ignore/do not arm the hint.
- Measurements (Windows i7-12700H, temporary 1M-item probe since removed;
  fixed-delay `52ef96d` vs adaptive):

| Queue | Sparse fixed (ns/iter) | Sparse adaptive (ns/iter) | Stream bulk fixed (ms) | Stream bulk adaptive (ms) |
|---|---:|---:|---:|---:|
| `spsc` | ~2468 | 16.7 | 2.31 | 2.33 |
| `mpsc` | ~2447 | 34.3 | 12.40 | 12.0-12.6 (2 runs) |
| `spmc` | ~2216 | 25.1 | 3.30 | 2.88-3.10 (2 runs) |
| `mpmc` | ~2451 | 23.9 | 12.84 | 12.85-12.97 (2 runs) |

  Sparse numbers are single-threaded push + `bulk_pop`; fixed delay is
  dominated by the 64-spin pause (this host's `pause` cost is higher than the
  earlier handoff probes). Ring-feature adaptive sparse probes were ~24-36 ns
  and streaming ~2.4 / 13.1 / 3.1 / 12.3 ms. Official bulk benches (`cargo
  +nightly bench -p may_queue`) were near the fixed-delay baseline within
  noise (mpmc `bulk_1p1c` 13.77 vs 12.10 ms, `bulk_4p4c` 18.65 vs 17.56 ms,
  mpsc `bulk_pop_1p1c` 12.46 vs 12.12 ms, spmc `bulk_1p2c` 10.68 vs
  10.60 ms, spsc `bulk_pop_1p1c` 2.58 vs 2.34 ms; high variance).
- Verification: `cargo test -p may_queue` (86 pass), `--features ring` (89),
  `--all-features` (89), `--no-default-features --lib` (86), `cargo check -p
  may_queue --all-targets --all-features`, and `RUSTDOCFLAGS = "-D warnings"
  cargo doc -p may_queue --no-deps` pass. `may_queue/CHANGES.md` `[Unreleased]`
  and this handoff section are the doc updates.
- Feature gate (committed in `98ebb85`): the adaptive delay is behind the
  default-enabled `adaptive_bulk_delay` feature (`default = ["inner_cache",
  "adaptive_bulk_delay"]`). When disabled, `delay_small_bulk_batch` compiles
  to an `#[inline(always)]` no-op so `bulk_pop` skips the pause and never
  invokes the producer-progress closures; the per-queue `delay` hint fields
  stay in the (padded) head positions unused. Verified `cargo test -p
  may_queue` (86+4+8), `--no-default-features` (disables both `inner_cache`
  and `adaptive_bulk_delay`), `--no-default-features --features inner_cache`,
  `--features ring` (89+4+8), `--all-features` (89+4+8), and nightly
  `--lib spsc` with the feature on and off.

## 2026-12-28 spsc 1p1c benchmark placement and `Backoff` fix

Investigating why `spsc::bench::multi_1p1c_test` looks slower on WSL2 than on
the native Windows host showed the gap is thread placement (shared-core vs
separate-core cache-line transfer), not queue code, and uncovered a
benchmark-only `Backoff` reuse bug:

- Measurements (1M items, default features): Windows i7-12700H (6 P-cores with
  SMT + 8 E-cores), WSL2 on the same host, and the native Linux i7-12700K host
  (8 P-cores with SMT + 4 E-cores, Linux 5.15.0-139-generic, 20 logical CPUs):

| Case | Windows | WSL2 | Linux host |
|---|---:|---:|---:|
| `multi_1p1c_test` unpinned | 4.65-5.04 ms | 6.13-6.75 ms | 9.57-13.44 ms |
| `bulk_pop_1p1c_bench` unpinned | 2.37 ms | 2.08 ms | 3.99-4.48 ms |
| `single_thread_test` | 1.54 ns | 1.39 ns | 1.23-1.26 ns |
| `multi_1p1c_test` pinned SMT siblings | 1.5-2.2 ms (probe), 2.58-2.78 ms (bench) | 7.7-7.9 ms (guest `0,1`) | 1.55-1.58 ms |
| `multi_1p1c_test` pinned E-core pair | 2.5-4.2 ms (`12,13`) | — | 2.28 ms (`16,17`) |
| `multi_1p1c_test` pinned different P cores | 4.5-16 ms (median ~10) | ~6.4-7.9 ms (any 2 vCPUs) | 9.7-15.8 ms |
| `multi_1p1c_test` pinned one CPU | 4.6-5.0 ms | 4.0 ms | 11.8 ms |
| `bulk_pop_1p1c_bench` pinned siblings | — | — | 1.18 ms |

- Cause: the per-item cross-thread `published`/data cache-line traffic is
  ~5-10x cheaper when both threads share L1/L2 (SMT siblings on a P-core, or
  two E-cores sharing the cluster L2) than when they run on separate cores.
  Windows 11's scheduler (Thread Director / hybrid aware, active migration)
  averages ~4.7 ms unpinned; Linux 5.15 spreads the two runnable threads onto
  different P-cores (probe: consumer CPU 0/8, producer 2/3/6/12) so it is the
  slowest unpinned. WSL2 sees a synthetic 10-core x 2-thread topology that
  does not reflect the host's 6 P-core + 8 E-core layout, and guest affinity
  cannot create host SMT sharing (`taskset -c 0,1` is no faster than other
  2-vCPU masks). Pinned to SMT siblings the Linux host matches Windows
  (1.55 ms; `single_thread_test` 1.26 vs 1.54 ns), so the queue
  implementation is not slower.
- Benchmark bug fixed: `multi_1p1c_test` created one `Backoff` before the 1M
  loop and never called `reset()` on success, so after 6 empty polls every
  `None` called `yield_now()`/`sched_yield()`; when both threads time-slice
  on one CPU the Linux host paid ~58k yields per iteration (~3 ms snooze time
  and ~11.8 ms total vs 4.0 ms on WSL). The benchmark now calls
  `backoff.reset()` after each successful pop, matching the fresh
  backoff-per-pop behavior of the other queues' `block_pop` helpers.
- Recommendation: treat unpinned 1p1c numbers as scheduler-placement
  measurements; for apples-to-apples comparisons pin both threads to SMT
  siblings (`taskset -c 0,1` on Linux, process affinity mask `0x3` on Windows)
  or compare single-thread/bulk paths.
- Benchmark/example backoff audit: all other queue benches pop via
  `ScBlockPop::block_pop()`, which creates a fresh `Backoff` per call (no
  persistent state), the bulk benches do not use `Backoff`, and the root `may`
  benches do not use `Backoff`. A separate `mpmc_stress` example bug was fixed
  too: the consumer's `empty_streak` only advanced after `producers_done`, so
  `wait_backoff` never reached `SPIN_LIMIT` and never slept during normal
  operation; it now advances on every empty poll, with a separate
  `done_empty_streak` for the 4-empty shutdown break.

## 2026-12-28 full Miri race fix and docs/clippy cleanup

### Miri-found lazy-init data race

Full Miri (`cargo +nightly miri test -p may_queue --lib`) failed on
`mpsc::test::bulk_2p1c_test` with a data race: the first producer's lazy
initialization stored the initial block into `head.block` with `Release` while
the consumer read `head.block` with `unsync_load` (a non-atomic read) in
`pop`, `bulk_pop_inner`, and `peek`. The same pattern existed in
`mpsc/ring.rs` and `spsc::Queue::peek`. The consumer now loads `head.block`
with `Ordering::Acquire` since the first producer publishes it; the
consumer-owned `head.index` still uses `unsync_load`. Added a `Head::block`
comment documenting the cross-thread initialization store.

Verification after the fix: full Miri default-feature lib (86 passed, 666.89s),
`cargo +nightly miri test -p may_queue --test block_alloc_stack` (4 passed),
ring wrap tests (`mpsc::ring::tests::index_wrap`,
`mpsc::ring::tests::drop_drops_every_value_once_across_wrap`,
`spmc::ring::tests::index_wrap`) and ring `mpsc::test::bulk_2p1c_test` under
Miri passed. `cargo test -p may_queue` passes with default, `ring`,
`--all-features`, `--no-default-features`, and each single default feature
(86/89 + 4 + 8); `cargo test --lib` (311 passed) also passes.

### Docs and clippy cleanup

- Replaced stale "On 64-bit/non-64-bit targets..." backend docs in
  `mpsc/{legacy,ring}.rs` and `spmc/{legacy,ring}.rs` with `ring`-feature
  selection wording on all targets.
- Fixed all-features clippy warnings in `spmc/ring.rs` (`needless_late_init`)
  and `mpmc_stress.rs` (`is_multiple_of`); `cargo clippy -p may_queue
  --all-targets --all-features -- -D warnings` is clean.
- Reviewed `mpsc_list_v1.rs`; no ABA/reclamation issues found (open item 6).

### Fresh Linux benchmarks (default features)

Host: Linux 5.15.0-139-generic x86_64, AMD Ryzen 9 5900X (12 cores / 24
threads), rustc 1.102.0-nightly (59cbdee2e 2026-11-17). `cargo +nightly bench
-p may_queue` with default features (legacy `mpsc`/`spmc`, hybrid `mpmc`),
3 alternating rounds, medians. Crossbeam values are same-binary controls
(`*_crossbeam_*` benches). The host is noisy and unpinned, so 1p1c numbers are
scheduler-placement sensitive.

| Queue | Bench | May | Crossbeam |
|---|---|---:|---:|
| `spsc` | `single_thread_test` | 1.70 ns | — |
| `spsc` | `multi_1p1c_test` | 4.52 ms | — |
| `spsc` | `bulk_pop_1p1c_bench` | 4.09 ms | — |
| `mpsc` | `single_thread_test` | 4.42 ns | — |
| `mpsc` | `single_thread_bulk_pop_test` | 28.68 ns | — |
| `mpsc` | `single_thread_bulk_pop_no_delay_test` | 29.02 ns | — |
| `mpsc` | `multi_1p1c_test` | 19.32 ms | 24.23 ms |
| `mpsc` | `multi_2p1c_test` | 95.16 ms | 76.84 ms |
| `mpsc` | `bulk_pop_1p1c_bench` | 20.01 ms | — |
| `mpsc` | `bulk_pop_no_delay_1p1c_bench` | 19.98 ms | — |
| `mpsc` | `bulk_2p1c_test` | 60.95 ms | — |
| `mpsc` | `bulk_pop_no_delay_2p1c_test` | 81.63 ms | — |
| `spmc` | `single_thread_test` | 4.43 ns | — |
| `spmc` | `multi_1p1c_test` | 17.47 ms | 24.30 ms |
| `spmc` | `multi_1p2c_test` | 14.66 ms | 84.96 ms |
| `spmc` | `bulk_1p2c_test` | 11.43 ms | — |
| `mpmc` | `single_thread_test` | 7.05 ns | 10.40 ns |
| `mpmc` | `multi_1p1c_test` | 24.61 ms | 24.28 ms |
| `mpmc` | `multi_2p1c_test` | 100.15 ms | 78.96 ms |
| `mpmc` | `multi_1p2c_test` | 51.34 ms | 87.70 ms |
| `mpmc` | `multi_4p4c_test` | 46.47 ms | 64.36 ms |
| `mpmc` | `bulk_1p1c_bench` | 21.81 ms | — |
| `mpmc` | `bulk_4p4c_test` | 61.21 ms | — |

Unlike the earlier i7-12700K rows, on this AMD host `mpsc` and `mpmc`
`multi_2p1c_test` trail crossbeam (95 vs 77 ms and 100 vs 79 ms) and `mpmc`
`multi_1p1c_test` is roughly tied; overall times are higher and noisier than
the i7 host. Treat these as host-specific until re-checked on the i7 host.
(These rows predate the 2026-12-29 producer contention backoff below.)

## 2026-12-29 2p1c producer contention backoff

Investigation of why `mpsc`/`mpmc` `multi_2p1c_test` trailed crossbeam on the
AMD host (Ryzen 9 5900X, 24 logical CPUs, Linux 5.15, nightly 1.102), then
re-checked on the Intel host (i7-12700K, 20 logical CPUs, Linux 5.15):

- A temporary 20-producer probe (since removed) measured push-only, pop-only,
  1p1c, and 20p1c per queue on AMD: `mpsc` push-only ~65 ms, 20p1c ~85-95 ms;
  `mpmc` push-only ~71 ms, 20p1c ~95-100 ms; crossbeam push-only ~60 ms,
  20p1c ~70-80 ms. Consumer completion matched producer completion; the
  consumer was not the bottleneck, but its presence slowed producers by ~30%.
- Backoff root cause: `Queue::push` creates a fresh `Backoff` per call and
  `Backoff::spin` caps at 64 `spin_loop` iterations, so with 20 producers on
  the same tail CAS a failed producer retries quickly and keeps re-colliding;
  crossbeam's slightly heavier failure/pop path spaces retries naturally.
  Sweeps adding a fixed pause after failed CAS (32..384 `spin_loop`) dropped
  the AMD 20p1c time monotonically toward the single-thread bound (~14-18 ms),
  but paid that fixed latency on the first collision too (and even more on
  Intel, where `PAUSE` is slower).
- Adaptive change: the first failed tail CAS in a push keeps plain
  `Backoff::spin` (so an isolated collision pays the original latency, and the
  uncontended fast path never enters backoff). If the retry also fails, the
  push calls shared `contended_push_backoff` in `lib.rs` (`Backoff::spin`, 16
  extra `spin_loop` iterations, `yield_now`), pacing sustained retry storms
  while keeping contended producers fair. Applies to `mpsc` (`legacy`/`ring`)
  and `mpmc` push; block-switch waits in those backends use `Backoff::snooze`;
  `BlockNode::get` in `mpsc` (`legacy`/`ring`) and `mpmc` uses `Backoff::snooze`
  on the wait path.
- 3-round medians, same-session crossbeam controls:

| Host | Bench | Before | Adaptive | Crossbeam |
|---|---|---:|---:|---:|
| AMD | `mpsc::test::multi_2p1c_test` | 95.16 ms | 62.88 ms | 80.37 ms |
| AMD | `mpmc::test::multi_2p1c_test` | 100.15 ms | 65.55 ms | 80.22 ms |
| Intel | `mpsc::test::multi_2p1c_test` | 24.60 ms | 25.85 ms | 50.39 ms |
| Intel | `mpmc::test::multi_2p1c_test` | 25.94 ms | 25.82 ms | 56.13 ms |

  For comparison, an always-escalated variant (fixed 32 `spin_loop` +
  `yield_now` on every failed CAS) measured Intel `mpsc` 24.54 ms / `mpmc`
  20.21 ms and AMD `mpsc` 35.31 ms / `mpmc` 32.63 ms; adaptive was chosen to
  avoid adding first-collision latency. On Intel the baseline was already
  ~2x faster than crossbeam; adaptive stays within ~5% of baseline (within
  host noise) and remains ~2x faster than crossbeam.
- Verification: `cargo test -p may_queue` default/ring/all-features/no-default
  (86/89 + 4 + 8) and `cargo test --lib` (311) pass; affected Miri tests
  (`mpsc::test::multi_2p1c_test`, `mpsc::test::bulk_2p1c_test`, ring
  `mpsc::test::multi_2p1c_test`, `mpmc::tests::multi_producer_consumer`,
  `mpmc::tests::multi_consumer_bulk_pop`) pass; clippy all-targets
  all-features, fmt, and rustdoc `-D warnings` are clean.

## 2026-12-29 remove mpsc `bulk_pop_no_delay`

- The 2026-12-26 `mpsc::Queue::bulk_pop_no_delay` workaround existed because
  the fixed 64-spin small-batch delay paused scheduler drains. Since the delay
  became progress-gated (2026-12-28), using the normal delayed `bulk_pop` in
  `Scheduler::collect_global` measured at parity with the undelayed method on
  the AMD host (3 alternating rounds of saved `cargo +nightly bench --bench
  lib` binaries, only `collect_global` switched):
  - `smoke_bench_1`: no-delay 9.82 / 9.82 ms (round 1 outlier 11.55 ms) vs
    `bulk_pop` 9.74 / 9.71 / 9.87 ms
  - `spawn_bench`: no-delay 2.14 / 2.13 ms (round 1 outlier 18.1 ms) vs
    `bulk_pop` 2.13 / 2.11 / 2.13 ms
  - `spawn_bench_1`: no-delay 1.73 / 1.78 / 1.78 ms vs `bulk_pop` 1.73 / 1.73 /
    1.76 ms
- Removed `mpsc::Queue::bulk_pop_no_delay` from both `legacy` and `ring`
  backends and removed the const-generic `DELAY` parameter on
  `bulk_pop_inner`/`fast_bulk_pop` (they always call the adaptive delay
  helper, which compiles to a no-op when `adaptive_bulk_delay` is disabled).
  Removed its unit test (replaced by a `bulk_pop` multi-block test) and the
  `single_thread_bulk_pop_no_delay_test`, `bulk_pop_no_delay_1p1c_bench`, and
  `bulk_pop_no_delay_2p1c_test` benches.
- `may` callers updated: `Scheduler::collect_global` (`src/scheduler.rs`) and
  the unix selector's `drain_free_ev` (`src/io/sys/unix/select_loop.rs`) now
  call `bulk_pop`. `spmc::Steal::steal_into` keeps its crate-private undelayed
  `bulk_pop_no_delay` path (not part of the public API).
- Verification: `cargo test -p may_queue` default (83 + 4 + 8), `--features
  ring` (86 + 4 + 8), `--all-features` (86 + 4 + 8), `--no-default-features`
  (83 + 4 + 8); `cargo test --lib` (311) and `cargo test --test schedule` (5);
  `cargo clippy -p may_queue --all-targets --all-features -- -D warnings` and
  `cargo clippy --all-targets -- -D warnings` clean; `cargo fmt` clean.

## Verification commands

```powershell
cargo test -p may_queue
cargo test -p may_queue --features ring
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
cargo +nightly miri test -p may_queue --lib --features ring mpsc::ring::tests::index_wrap
cargo +nightly miri test -p may_queue --lib --features ring spmc::ring::tests::index_wrap
cargo +nightly miri test -p may_queue --lib --features ring drop_drops_every_value_once_across_wrap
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
cargo test -p may_queue --all-features --lib mpmc
cargo +nightly miri test -p may_queue --lib mpmc::tests::reuse_after_empty
cargo +nightly miri test -p may_queue --lib mpmc::tests::multi_producer_consumer
cargo +nightly miri test -p may_queue --lib mpmc::tests::multi_consumer_bulk_pop
cargo +nightly bench -p may_queue -- mpmc::test
cargo run --release -p may_queue --example mpmc_stress -- --seconds 60
cargo run --release -p may_queue --example mpmc_stress -- --backend crossbeam --seconds 60
```

Note: benchmark numbers fluctuate significantly on this machine; use multiple
alternating rounds / medians and compare crossbeam control rows in the same
binary for noise.

## 2026-12-25 `const fn new()` & `0.3.1` release

- Made `Queue::new` a `const fn` across `spsc`, `mpsc` (`legacy` and `ring`),
  `spmc` (`legacy` and `ring`), and `mpmc`, initializing head/tail block
  pointers to `ptr::null_mut()` and deferring initial block allocation to the
  first `push` (with `std::hint::cold_path()` hints on the null-check paths).
- Multi-producer `push` (`mpmc`, `mpsc/legacy`, `mpsc/ring`) claims the switch
  bit as an initialization lock (`TAIL_SWITCH` / `SWITCH`) so only one producer
  allocates the initial block(s) and claims slot `0`; single-producer `push`
  (`spsc`, `spmc/legacy`, `spmc/ring`) allocates lazily without a lock and
  publishes `head.block` before advancing the tail index.
- `Drop` on all five queue implementations returns early without freeing when
  no blocks were allocated.
- `may_queue` `0.3.1` released and tagged `may_queue_0.3.1` (includes `mpmc`,
  `mpsc` `READY_SPINS` slot-ready spin optimization, and `const fn new()`).
