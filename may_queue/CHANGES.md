# Changelog

All notable changes to `may_queue` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Add the default-enabled `adaptive_bulk_delay` feature gating the progress-adaptive small-batch `bulk_pop` delay across `spsc`, `mpsc`/`spmc` (`legacy`/`ring`), and `mpmc`; disabling it compiles the delay helper into a no-op so `bulk_pop` skips the pause and its producer-progress checks

### Changed

- Add a `HEAD_HAS_NEXT` hint to `spmc` (`legacy` packed head top bit on 64-bit, `ring` head index word) so once a head block is known to be fully pushed by the producer, `pop`/`local_pop`/`bulk_pop` skip producer-hot tail snapshot loads and rollback checks until the head crosses into the next block; `legacy` `BlockNode` stays 128-byte aligned, and `pop`/`local_pop`/`bulk_pop` are marked `#[inline]`
- Skip `spmc` `pop`'s rollback check when its tail snapshot already observed the claimed slot
- Mark `mpmc` `pop`/`bulk_pop` `#[inline]`, and when an `mpmc` `pop` with the `HEAD_HAS_NEXT` hint clear already observes the tail in a later block, carry `HEAD_HAS_NEXT` in the new head CAS target for the remaining pops in the current head block
- In `mpmc` `bulk_pop` and `spmc` `bulk_pop` (legacy and ring backends), pause small batches (`len < BLOCK_SIZE`) with 64 `spin_loop` iterations before copying so a tight consumer does not bounce the current slot cache line with the producer on every item; full-block batches are not delayed. The delay constants and helper are shared in the crate root (`SMALL_BATCH_SPINS = 64`, `delay_small_bulk_batch(len, BLOCK_SIZE, delay_hint, progressed)`)
- Apply the same shared small-batch adaptive delay to `mpsc` `bulk_pop` in both `legacy` and `ring` backends, before copying in both the `fast_bulk_pop` ready-prefix path (two-pass ready scan, then delay, then `get_ready` copy) and the tail fallback; improves streaming `bulk_pop` throughput by ~25-32%
- Make the small-batch `bulk_pop` delay progress-gated across `spsc`, `mpsc`/`spmc` `legacy`/`ring`, and `mpmc`: the pause only runs after observing a concurrently advancing producer (tail/published progress while claiming a small batch), with a per-queue countdown hint (`SMALL_BATCH_DELAY_REARM = 16`) that reuses the pause briefly before re-checking progress. Sparse single-item `bulk_pop` calls skip the 64-spin pause
- Add a per-block `published` count to `spsc` so `pop`/`bulk_pop` read the head block's published slot count instead of the producer-hot tail index; `READY_SPINS = 4` retries a just-published slot before the tail fallback, `published == BLOCK_SIZE` acts as a full-block (`HAS_NEXT`) hint for `bulk_pop`, and small bulk batches use the shared adaptive delay. Producer stores `tail.index` before `published` so the consumer cannot advance past the committed tail, and `inner_cache` clears the count before reusing a block
- Add `mpsc::Queue::bulk_pop_no_delay` (both backends) and use it from the scheduler's global-queue drain and `free_ev` cleanup; `spmc::Steal::steal_into` now uses the undelayed `bulk_pop` path too. The small-batch adaptive delay is intended for tight streaming bulk consumers and otherwise penalises latency-sensitive small-batch drains and work stealing
- Tune multi-producer contention in `mpsc` (`legacy`/`ring`) and `mpmc` `push`: a push's first failed tail CAS keeps the original `Backoff::spin`; if the retry also fails, it calls `contended_push_backoff` (`Backoff::spin`, 16 additional `spin_loop` iterations, and `yield_now`) so sustained retry storms do not collide on the shared tail word, while isolated collisions keep their original latency. Wait with `Backoff::snooze` in `BlockNode::get` and while waiting for an `mpsc`/`mpmc` block switch. Improves the 20-producer `multi_2p1c_test` above crossbeam on both AMD and Intel hosts

### Fixed

- Fix a data race found by Miri in `mpsc` (`legacy` and `ring` backends) and `spsc::Queue::peek`: the consumer read the head block pointer with `unsync_load` while the first producer published the initial block into it; the consumer now uses an atomic `Acquire` load of the head block
- Reset the `Backoff` after each successful pop in the `spsc` `multi_1p1c_test` benchmark so empty-poll bursts do not leave it calling `yield_now()` on every miss (matching the fresh backoff per pop used by the other queue benchmarks)
- Fix the `mpmc_stress` example's consumer empty-poll backoff: advance `empty_streak` on every empty poll so the spin-then-sleep ladder actually sleeps after `SPIN_LIMIT` spins, and use a separate streak for the 4-empty shutdown check after producers finish

## [0.3.1] - 2026-12-25

Performance, `const` initialization, and robustness release. Adds `mpmc`, makes
`Queue::new` a `const fn` across all block queues, defaults `mpsc`/`spmc` to
the packed-pointer legacy backends, rolls back speculative `spmc` claims
instead of waiting, and preallocates the next-next `mpsc` block.

### Added

- Add an `mpmc` module: an unbounded multi-producer, multi-consumer block queue exposed as a shared `Queue` (`Send + Sync` for `T: Send`, no split handles, like `crossbeam_queue::SegQueue`) with `push`, `pop`, `bulk_pop`, and approximate `len`/`is_empty`; slots carry a ready flag so consumers wait for claimed values, and blocks are freed by the consumer that reads their last slot
- Add an `mpmc` backend using a ring-index plus block-hint head (with the has-next flag encoded in the head word) and a packed-pointer tail word with a switch bit, plus separate block-start atomics so `len`/`is_empty` never dereference a block snapshot, with the documented tail provenance/ABA caveat
- Add a `has_next` head hint to `mpmc` so `pop`/`bulk_pop` skip loading the contended tail index when the head block is known to be fully claimed by producers; it is encoded in the ring-index head word so it cannot be paired with a stale block address
- Preallocate the `mpmc` next-next block in a per-block `spare` slot consumed by the last-slot producer, avoiding a use-after-free when consumers free the next block while a delayed slot-0 producer is still installing it
- Fix an `mpmc` head ABA: a stale packed `(block, id)` head word could match a recycled block address and let `pop`/`bulk_pop` claim slots past the tail, moving the head into a block whose `next` pointer was not installed yet; the head now CASes a ring index with a block hint instead of a packed pointer
- Remove the separate `mpmc` ring backend; `mpmc` always uses the hybrid ring-index head plus packed-pointer tail backend (the `ring` feature still selects the ring-index `mpsc`/`spmc` backends)
- Add stable `mpmc` tests for boundaries, interleaved push/pop, reuse after empty, bulk popping, drop accounting, multi-producer/multi-consumer stress, concurrent bulk pop, `const`/`static` construction, and `len` bounds, plus nightly `mpmc` benchmarks with crossbeam `SegQueue` controls and an `mpmc` small-stack block allocation regression test
- Add an `spmc` concurrent `len`/`is_empty` test while a producer pushes and a consumer pops
- Add a `ring` feature to select the ring-index `mpsc`/`spmc` backends; the packed-pointer `legacy` backends are now used by default on all targets

### Changed

- Make `Queue::new` a `const fn` across `spsc`, `mpsc` (legacy and ring), `spmc` (legacy and ring), and `mpmc`, deferring block allocation until the first `push` (with `std::hint::cold_path()` hints on the lazy-init branches) so queues can be constructed in `const`/`static` items with zero allocation if unused
- In `mpsc` `pop`/`bulk_pop` (legacy and ring backends), spin briefly on the head slot's ready flag before consulting the tail index so a just-claimed slot resolves without loading the producer's hot tail cache line; this removes a cross-core transfer per push when the consumer chases the producer (1p1c)

- Use the original packed-pointer `spmc` head algorithm by default (the fastest measured implementation), with the ring-index plus block-hint implementation available behind the `ring` feature; both backends expose the same public API, and safe `len`/`is_empty` read a separate head block-start atomic so they never dereference a stale head block snapshot
- Roll back speculative `spmc` claims of not-yet-pushed slots with a CAS in `pop`/`local_pop`/`bulk_pop` (shared `Queue::rollback_head` helper) instead of waiting for a producer, so a missing producer no longer hangs; `bulk_pop` retries with fresh snapshots, and `local_pop` no longer skips a slot by advancing `tail.index` or asserts on the stale-snapshot/ABA race
- On the packed-pointer `mpsc` backend, preallocate the next-next block from the slot-0 producer via `ensure_next_next` (with a last-slot fallback), publish the slot value after the next-next install, replace the consumer's `wait_next_block` spin loop with a non-spinning `next_block` load, free completed blocks immediately at block boundaries (removing `old_block`), and free the extra prefetched block in `Drop`
- Store the packed-pointer `spmc` `BlockNode::start` as a plain `usize` instead of an atomic, since it is immutable after creation and only read after a successful head CAS
- Use the bit just above the slot id as the packed-pointer `mpsc`/`spmc` switch flag and align blocks to twice `BLOCK_SIZE`, replacing the 64-bit-only top bit so the legacy backends also build on 32-bit targets
- Increase the `spmc` block size to 64 (`BLOCK_SHIFT = 6`) and make the `mpsc`/`spmc` block-size constants (`BLOCK_SIZE`, `BLOCK_MASK`, `BLOCK_SHIFT`) private

## [0.3.0] - 2026-12-21

Breaking release. Redesigns `mpsc`/`spmc` for ABA-free safety, adds split
`Sender`/`Receiver` APIs, and tightens queue safety and tests.

### Added

- Add `Sender`/`Receiver` split halves and `channel` to `spmc`: the non-cloneable `!Sync` `Sender` pushes through `&self` (interior mutability), while the cloneable `Receiver` supports concurrent `pop`/`bulk_pop`
- Add `Sender`/`Receiver` split halves and `channel` to `mpsc`: `Sender` is cloneable, `Send`, and `Sync` for `T: Send`, while `Receiver` is `!Sync` and exposes safe `&self` `pop`/`bulk_pop`/`peek_with` and `&mut self` `peek`
- Add `Receiver::peek_with(&self, f)` to `spsc` and `mpsc` for inspecting the head value without a mutable receiver; a `Cell<bool>` peeking flag makes `pop`/`bulk_pop` panic if called from inside `f`, and reentrant `peek_with` panics
- Expose `mpsc::Queue::peek` and `spsc::Queue::peek` as `unsafe` methods for raw queue consumers; the caller must ensure single-consumer access and that no `pop`/`bulk_pop` runs while the returned reference is held
- Implement unconditional `Debug` (opaque, `Sender { .. }`/`Receiver { .. }`/`Local { .. }`/`Steal { .. }`), `UnwindSafe`, and `RefUnwindSafe` for the split `Sender`/`Receiver` handles of `spsc`, `mpsc`, and `spmc` and for `spmc::Local`/`Steal`, matching `std::sync::mpsc`; also implement `RefUnwindSafe` for `spsc::Queue` and `spmc::Queue`
- Add stable `spsc` tests for `Receiver::peek` and for dropping a non-empty queue across blocks
- Add stable `spmc` tests for block boundaries, bulk popping, value drops, and concurrent local/steal stress; tighten `spmc` docs and add debug assertions/backoff in `bulk_pop`
- Expose `mpsc::BLOCK_MASK` and `mpsc::BLOCK_SHIFT` alongside `BLOCK_SIZE`, matching `spsc`/`spmc`
- Add `mpsc` tests for value-drop accounting across block boundaries and index wrap, concurrent `len` bounds, and reentrant `peek_with`/`bulk_pop` panics; the whole-ring wrap tests run on the non-64-bit `mpsc` backend
- Add an `spmc` small-stack regression test and directed `Steal::steal_into` ordering coverage; move `spmc` `queue_sanity` and `same_queue_steal_is_noop` out of the nightly-only test module so they run on stable

### Changed

- Use the original packed-pointer `mpsc` tail algorithm on 64-bit targets (the fastest measured implementation), keeping the ring-index plus block-hint implementation on other targets; both backends expose the same public API, and safe `len`/`is_empty`/`peek` read a separate tail block-start atomic so they never dereference a stale tail block snapshot
- Change handle operations to take `&self` instead of `&mut self` (`Sender::push`, `Receiver::pop`/`bulk_pop`, `Local::push_back`/`pop`); `Steal::steal_into` now takes `dst: &Local<T>`, `Receiver::peek` now takes `&mut self` so the returned reference cannot alias `pop`, and `spmc::Sender`/`Local` are `!Sync` to keep a single producer
- Rename the internal `mpsc` head position type from `Position` to `Head`
- Add a safe `spsc::Receiver::peek` method alongside the unsafe `spsc::Queue::peek`
- Cache-pad the `spsc` head position so consumer head updates do not false-share with the producer-only `inner_cache` fields
- Remove the redundant release fence from `spsc` pushes; the release store on `tail.index` already publishes the slot write
- Note that `spsc::Queue::len`/`is_empty` are approximate under concurrency, and warn about the inline `SmallVec` stack cost of `spsc::bulk_pop`
- Make `may_queue::spsc::Queue` `!Sync` so safe code cannot run multiple producers or consumers, and implement `Send` for the split `Sender`/`Receiver` halves for any `T: Send`
- On the non-64-bit (ring-index) `mpsc` backend, optimize the block-boundary handoff by separating the tail index and block hint onto different cache lines, publishing the last slot after releasing the switch, and preallocating the next-next block from the slot-0 producer (with a boundary fallback) so the last-slot producer normally performs no allocation
- On the non-64-bit `mpsc` backend, free completed blocks immediately at block boundaries instead of delaying reclamation by one block through `old_block`; producers install `block.next` before publishing the last slot ready, so no producer can still access the old block
- On the non-64-bit `mpsc` backend, replace the consumer's `wait_next_block` spin loop with a plain Acquire load and debug assertion (`next_block`), since `push` always installs `next` before a block's last slot becomes visible
- Mark `mpsc::Queue::pop`/`bulk_pop` unsafe and document their single-consumer requirement; update internal callers to uphold and document it
- Make `spmc::Queue::len` safe by reading the monotonic head/tail indices directly, and document that the result is approximate under concurrency
- Mark `spmc::Queue::push` unsafe and document its single-producer requirement; `Local::push_back` remains the safe entry point
- Remove the unused `spmc::Local::is_stealable` method, which duplicated `Local::has_tasks`, and rename `spmc::Steal::is_empty` to `has_tasks` for consistency
- Enable `#![deny(missing_docs)]` and document the crate, modules, block-size constants, and `mpsc_list_v1::Entry`
- Remove the redundant release fence from `mpsc` slot publication; the `Release` store on the ready flag already publishes the slot value
- Document `mpsc` `len`/`is_empty` approximate semantics, `bulk_pop` stack and producer-wait behavior, and the item-wise `Drop` drain rationale; also document `spmc` `bulk_pop`/`Steal::steal_into` inline `SmallVec` stack cost, approximate `len`/`has_tasks` semantics, clarify `steal_into` batch/ordering and same-queue no-op semantics, document that dropping `Local` leaves remaining entries in the shared queue, and note why `spmc` receivers have no peek APIs
- Share the reservation and block-handoff loop between `spmc::Queue::pop` and `local_pop`
- Clarify the `mpsc` module and backend docs on the 64-bit packed-pointer provenance/ABA caveat and the non-64-bit theoretical index-wrap ABA window
- Fix the `mpsc_list_v1` reference/link-bit comment and name the link-bit and reference-count mask constants explicitly
- Remove the `spmc::Local` drop assertion on a non-empty queue; dropping a `Local` no longer pops, drops, or panics on remaining entries, which stay in the shared queue for `Steal` or `Queue::drop`

### Removed

- Remove the unused `mpsc_list` module
- Remove the safe consumer-only `mpsc::Queue::peek` API and its private block helper; `mpsc::Queue::peek` is now `unsafe`

### Fixed

- Wrap `mpsc`/`spmc` queue indices within the `0..TAIL_SWITCH`/`0..HEAD_SWITCH` ring instead of colliding with the switch bit, use ring-distance checks for empty/len/bulk pops, and add wrap tests
- Handle `usize` index wrap in `spsc::Queue::bulk_pop` without overflow or underflow, and add wrap tests for `pop` and `bulk_pop`
- Fix the unused `std::ptr` import warning when `may_queue` is built without the `inner_cache` feature
- Fix `mpsc` tail ABA and stale tail-block reads on non-64-bit targets: track the tail with a monotonic index plus a block hint (switch bit at block boundaries), remove the `BlockNode::start` field and tail-block snapshot dereference, and use the top bit of `usize` for portability; 64-bit targets keep the original packed-pointer tail algorithm
- Fix `spmc::Steal::steal_into` self-steal detection to compare the shared `Queue` allocation with `Arc::ptr_eq` instead of comparing the handle addresses
- Track the `spmc` head as a monotonic index with a separate block-pointer hint (updated under a rare block-switch flag), eliminating the head pointer ABA race without deferred reclamation, per-pop table lookups, or pointer tagging; use the top bit of `usize` for the switch flag so 32-bit targets compile
- Store the `spmc` tail as a monotonic index atomic plus a producer-only block pointer, removing the torn `tail.index`/`tail.block` snapshots and the 10ms post-CAS sleep loops in `pop`/`bulk_pop`
- Use `Release` stores for `mpsc` head-index updates so concurrent `len`/`is_empty` loads cannot observe a stale tail index and wrap
- Use an `AtomicPtr` for `AtomicOption`'s boxed fallback instead of `AtomicCell<Option<Box<T>>>`, preserving pointer provenance so the concurrent hand-off passes under strict-provenance Miri while remaining lock-free, and drop any boxed value in `AtomicOption::drop`
- Accumulate popped values in `u64` in the `mpsc`/`spmc` nightly bench tests so they do not overflow `usize` on 32-bit targets
