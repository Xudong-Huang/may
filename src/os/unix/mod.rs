#![cfg(unix)]

//! Unix-specific extensions.
//!
//! Provides networking types in [`net`] that mirror `std::os::unix::net` and
//! can be used from both coroutines and OS threads.

pub mod net;
