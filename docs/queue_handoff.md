# may_queue spmc/mpsc handoff

Date: 2026-12-19
Branch: `master`
Latest queue code commit: `105e42f`

Note: `may_queue/src/lib.rs` uses `#[cfg(all(nightly, test))]` for its
`test_queue` helper module; this change is included in the handoff commit.
Keep it as-is unless the test helper gating is intentionally revisited.

Goal: keep `may_queue` queues sound (Miri-clean, no ABA/UAF) while being faster
than `crossbeam_queue::SegQueue` for the uses `may` makes of them.

Decisions already made by the user:
- Keep `spmc::BLOCK_SHIFT = 5` (`BLOCK_SIZE = 32`). Do not increase it for perf.
- `may_queue` has breaking changes here; next release should be `0.3.0`
  (currently still `0.2.0` in `may_queue/Cargo.toml`, and root `Cargo.toml`
  pins `may_queue = { version = "0.2", path = "may_queue" }`).
  `may` re-exports `may_queue as may::queue`, so consider whether `may` itself
  needs a minor bump / changelog note (`may` is `0.3.53`).

## Commit history for this work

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
The final state is `105e42f`; trust the current code over those intermediate
commits and the cumulative changes.

## Findings and root causes

### spmc (original 0.2.0 code)

1. **Safe multi-producer UB**: `Queue<T>` was public + `Sync` and
   `push(&self)` was safe, but assumed a single producer (`unsync_load` on tail
   + non-atomic slot writes). Safe code could race two `push` calls.
2. **Head pointer ABA**: `head` packed `(block_ptr | id)` and used it as the
   CAS expected value. Blocks were freed as soon as all slots were read, so a
   stalled consumer could match a reused block address + same id. The code also
   had 10 ms `sleep` loops in `pop`/`bulk_pop` to wait out the resulting
   inconsistent state.
3. **`len()` stale tail-block dereference**: reading a `tail.block` snapshot
   and dereferencing `.start` after loading could hit a freed/reused block.
4. **`Steal::steal_into` self-check compared `&Arc` handle addresses** instead
   of the shared `Queue` allocation (`Arc::ptr_eq`).
5. **Pointer packing/bit assumptions**: old code used low pointer bits for
   slot id and bit 63 as a lock, requiring 64-bit targets and 32-byte block
   alignment.
6. Missing stable tests / stale docs / no backoff in `bulk_pop` CAS loop.

### mpsc (original 0.2.0 code)

1. **Tail pointer ABA**: `tail` packed `(block_ptr | id)` and CASed it while
   blocks were freed/reused. A stale producer could operate through a stale
   pointer (provenance/use-after-free even when the address matched a current
   block).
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

## Rejected spmc approaches (and why)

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

## Current spmc design (`may_queue/src/spmc.rs`)

- `Head<T>` = monotonic global `index: AtomicUsize` + `block: AtomicPtr` hint,
  in one `CachePadded<Head<T>>`.
- `Tail<T>` = monotonic global `index: AtomicUsize` + producer-only `block`.
- `HEAD_SWITCH = 1 << (usize::BITS - 1)` (top bit of `usize`; portable).
- Consumer `pop`/`local_pop`/`bulk_pop`:
  - CAS `head.index` from `H` to `H+1` (or range end for bulk). The CAS word has
    no pointer, so block-address reuse cannot ABA.
  - Before CAS, load `head.block` hint only when `head_index & !BLOCK_MASK`
    changes (cached per block). CAS success implies index stayed unchanged, so
    hint matches; the block cannot be freed while its slot is unreclaimed.
  - At the last slot of a block (`id == BLOCK_MASK`): CAS target sets
    `HEAD_SWITCH`; the winner loads `block.next`, stores `head.block`, then
    stores the new index to clear the switch. Other consumers `backoff.snooze()`
    while the switch is set.
  - Last slot value is read after the CAS; `mark_slots_read` frees block when
    `used` reaches zero.
- `len`/`is_empty` read monotonic indices only (safe, approximate under
  concurrency); `len` no longer dereferences any block.
- `Queue::push` is `unsafe` (single producer requirement); `Local::push_back`
  wraps it safely via `&mut self`.
- `Steal::steal_into` uses `Arc::ptr_eq`.
- Stable tests in `spmc::tests`: boundaries, bulk boundaries, drop counts,
  concurrent local/steal stress.

### spmc performance (HEAD with BLOCK_SHIFT=5)

| Bench | Origin (`fa4e4b3`) | Current | Crossbeam `SegQueue` |
|---|---:|---:|---:|
| `single_thread_test` | 10.3 ns | **~10.0 ns** | — |
| `multi_1p1c_test` | 13.8 ms | **~12.5 ms** | ~39.9 ms |
| `multi_1p2c_test` | 22.1 ms | ~29.6 ms | ~57.4 ms |
| `bulk_1p2c_test` | 18.4 ms | **~9.3 ms** | — |

`BLOCK_SHIFT` experiments (source restored; keep 5):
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

- `Tail<T>` has separate `CachePadded<AtomicUsize>` index and
  `CachePadded<AtomicPtr<BlockNode<T>>>` block hint.
- `TAIL_SWITCH = 1 << (usize::BITS - 1)`.
- `Position<T>` still used for `head` (single consumer, unsync head updates).
- `BlockNode<T>` no longer has `start`; fields are `data: [Slot<T>; BLOCK_SIZE]`
  (each slot has `value` + `ready: AtomicUsize`) and `next: AtomicPtr`.
- Producer `push`:
  - CAS `tail.index` (monotonic global push index), top bit `TAIL_SWITCH`
    during block transition.
  - Loads `tail.block` hint only when `tail_index & !BLOCK_MASK` changes
    (cached across CAS retries).
  - Slot 0 producer preallocates the next-next block via `ensure_next_next`
    (CAS `next.next: null -> new_block`); this happens *before* publishing
    slot 0 and outside the boundary switch.
  - Last-slot (id == `BLOCK_MASK`) producer sets `TAIL_SWITCH`, checks/falls
    back with `ensure_next_next`, stores `tail.block = next_block`, clears
    `tail.index` switch, then publishes last slot value (`block.set`) after
    releasing the switch.
- `push_index()` is now just `tail.index.load(Acquire) & !TAIL_SWITCH`, no
  block dereference.
- `pop`/`bulk_pop` are `unsafe fn` requiring single-consumer use; `peek` unsafe
  with the same single-consumer requirement. `len`/`is_empty` remain safe and
  only read atomic indices.
- `Queue::drop` drains via unsafe `pop`; expects head/tail index equal and
  head/tail block equal; frees final block, its next block, and `next.next` if
  non-null (slot-0 preallocation may leave one extra prefetched block), then
  `swap_and_free_old_block(null)`.
- Consumer still delays freeing a consumed block by one block
  (`old_block: AtomicPtr`) to keep producer's `wait_next_block` valid.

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

### mpsc performance (HEAD approx., high variance ±10–20 ms)

| Bench | Origin (`fa4e4b3`) | Current | Crossbeam |
|---|---:|---:|---:|
| `single_thread_test` | 8.41 ns | ~9.2 ns | — |
| `multi_1p1c_test` | 41.8 ms | ~41–46 ms | ~37 ms |
| `multi_2p1c_test` | 55.5 ms | ~49 ms | ~90 ms |
| `bulk_pop_1p1c_bench` | 37.0 ms | ~33–38 ms | — |
| `bulk_2p1c_test` | 34.6 ms | ~36.1 ms | — |

mpsc is ~1.7x faster than crossbeam on 2p1c, ~10–15% slower on 1p1c (same gap
as origin). `bulk_2p1c` was ~41 ms before the slot-0 preallocation commit and is
now ~36 ms, close to origin.

## Open items / next steps

1. **Release/versioning**: bump `may_queue` to `0.3.0` (breaking: `spmc::Queue::push`
   unsafe, `mpsc::Queue::pop`/`bulk_pop` unsafe; `len` now safe), update root
   `Cargo.toml` constraint to `"0.3"`, add a `## v0.3.0` changelog section (or
   move Unreleased entries), decide `may` version (0.4.0 if re-exported breaking
   API counts).
2. **mpsc perf**: `1p1c` is still ~10–15% slower than crossbeam; verify with
   more rounds (machine variance is large). Potential ideas: reduce producer
   slot-0 preallocation cost / `ensure_next_next` CAS, reconsider block table
   vs hint, or reduce boundary handoff cost further. Keep `mpsc` `BLOCK_SHIFT`
   at 6 unless intentionally changing public `BLOCK_SIZE`.
3. **mpsc tests**: existing mpsc tests are under `#[cfg(all(nightly, test))]`;
   consider adding stable tests and Miri stress tests beyond the nightly
   benches (single-producer sanity / concurrent multi-producer).
4. **`mpsc_list.rs` / `mpsc_list_v1.rs`** were not reviewed for ABA/reclamation
   issues in this pass — check them next if in scope.
5. **Full Miri**: `cargo +nightly miri test -p may_queue` still fails on the
   pre-existing `atomic_option::tests::boxed_concurrent_hand_off` Miri issue
   (unrelated). Targeted spmc/mpsc Miri tests pass; see commands below.
6. **spmc**: public concurrent `Queue::pop` (`1p2c`) remains slower than origin;
   internal `may` scheduler uses `local_pop`/`bulk_pop` and benefits. If further
   optimization is desired, focus on boundary handoff / block-pointer transfer
   without reintroducing pointer ABA.

## Verification commands

```powershell
cargo test -p may_queue
cargo +nightly test -p may_queue
cargo check --workspace --all-targets
cargo test --lib sync::mpsc
cargo test --test schedule
cargo +nightly miri test -p may_queue --lib spmc::tests::queue_boundaries
cargo +nightly miri test -p may_queue --lib spmc::tests::bulk_pop_boundaries
cargo +nightly miri test -p may_queue --lib spmc::tests::drop_all_values
cargo +nightly miri test -p may_queue --lib spmc::tests::local_and_steal_stress
cargo +nightly miri test -p may_queue --lib mpsc::test::queue_sanity
cargo +nightly miri test -p may_queue --lib mpsc::test::multi_1p1c_test
cargo +nightly miri test -p may_queue --lib mpsc::test::multi_2p1c_test
cargo +nightly miri test -p may_queue --lib mpsc::test::bulk_2p1c_test
cargo +nightly bench -p may_queue -- spmc::test
cargo +nightly bench -p may_queue -- mpsc::test
```

Note: benchmark numbers fluctuate significantly on this machine; use multiple
alternating rounds / medians and compare crossbeam control rows in the same
binary for noise.
