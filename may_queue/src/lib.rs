//! Lock-free queues used by `may`.
//!
//! The crate provides unbounded `spsc`, `mpsc`, `spmc`, and `mpmc` queues,
//! split `Sender`/`Receiver` handles for `spsc`/`mpsc`/`spmc`, a shared
//! multi-producer/multi-consumer [`mpmc::Queue`], and supporting primitives
//! such as [`atomic_option`] and [`mpsc_list_v1`].

#![cfg_attr(all(nightly, test), feature(test))]
#![deny(missing_docs)]

mod atomic;

/// A lock-free atomic `Option<T>` slot.
pub mod atomic_option;
/// An unbounded multi-producer, multi-consumer queue.
pub mod mpmc;
/// An unbounded multi-producer, single-consumer queue and channel.
pub mod mpsc;
/// A linked-list multi-producer, single-consumer queue with removable entries.
pub mod mpsc_list_v1;
/// An unbounded single-producer, multi-consumer queue, channel, and local run
/// queue handles.
pub mod spmc;
/// An unbounded single-producer, single-consumer queue and channel.
pub mod spsc;

/// Number of `spin_loop` iterations used to pause small `bulk_pop` batches.
///
/// A tight bulk consumer can otherwise keep the queue at a few slots and
/// bounce the current slot cache line with the producer on every item; a
/// brief pause lets producers fill the line/block first.
#[cfg(feature = "adaptive_bulk_delay")]
pub(crate) const SMALL_BATCH_SPINS: usize = 64;

/// Number of small `bulk_pop` batches that reuse a detected concurrent-producer
/// pause before `progressed()` is polled again.
#[cfg(feature = "adaptive_bulk_delay")]
pub(crate) const SMALL_BATCH_DELAY_REARM: usize = 16;

/// Apply the small-batch `bulk_pop` pause to `delay` (a per-queue hint) when
/// `len < limit`.
///
/// `delay > 0` means a concurrent producer was recently observed advancing
/// while a small batch was claimed; the pause is then reused for the next
/// `SMALL_BATCH_DELAY_REARM` small batches without polling. Once it reaches 0,
/// `progressed()` decides whether the producer is advancing now and re-arms
/// the hint. Sparse/latency-sensitive consumers whose producer is not moving
/// leave the hint at 0 and skip the 64-spin pause.
#[cfg(feature = "adaptive_bulk_delay")]
#[inline]
pub(crate) fn delay_small_bulk_batch(
    len: usize,
    limit: usize,
    delay: &atomic::AtomicUsize,
    progressed: impl FnOnce() -> bool,
) {
    use std::sync::atomic::Ordering;

    if len >= limit {
        return;
    }
    let remaining = delay.load(Ordering::Relaxed);
    if remaining != 0 {
        delay.store(remaining - 1, Ordering::Relaxed);
    } else if progressed() {
        delay.store(SMALL_BATCH_DELAY_REARM - 1, Ordering::Relaxed);
    } else {
        return;
    }
    for _ in 0..SMALL_BATCH_SPINS {
        std::hint::spin_loop();
    }
}

/// No-op version of [`delay_small_bulk_batch`] when `adaptive_bulk_delay` is
/// disabled: small `bulk_pop` batches are neither paused nor checked for
/// producer progress.
#[cfg(not(feature = "adaptive_bulk_delay"))]
#[inline(always)]
pub(crate) fn delay_small_bulk_batch(
    _len: usize,
    _limit: usize,
    _delay: &atomic::AtomicUsize,
    _progressed: impl FnOnce() -> bool,
) {
}

/// Extra `spin_loop` iterations after a failed producer tail CAS.
const CONTENDED_PUSH_SPINS: usize = 16;

/// Back off after a producer push has already failed one tail CAS.
///
/// The first failure uses plain `Backoff::spin`, so an isolated collision pays
/// only the original backoff cost. If the retry also fails, `Backoff::spin`
/// caps at 64 iterations and is fresh on every push, so under many-producer
/// contention retries keep colliding on the shared tail word. Add a fixed
/// pause and yield so the producer that won the CAS can make progress, and so
/// contending producers stay fair.
#[inline]
pub(crate) fn contended_push_backoff(backoff: &crossbeam_utils::Backoff) {
    backoff.spin();
    for _ in 0..CONTENDED_PUSH_SPINS {
        std::hint::spin_loop();
    }
    std::thread::yield_now();
}

#[cfg(all(nightly, test))]
mod test_queue {
    pub trait ScBlockPop<T> {
        fn block_pop(&self) -> T;
    }
}
