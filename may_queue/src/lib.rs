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

#[cfg(all(nightly, test))]
mod test_queue {
    pub trait ScBlockPop<T> {
        fn block_pop(&self) -> T;
    }
}
