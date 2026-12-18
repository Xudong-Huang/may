#![cfg(windows)]

//! Windows-specific extensions.
//!
//! Provides networking types in [`net`] that mirror `std::os::windows::net`
//! and can be used from both coroutines and OS threads.

pub mod net;
