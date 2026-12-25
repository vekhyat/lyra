//! Runs Android x86-64 libraries inside a Windows process.
//!
//! Android's libraries are ELF files for Linux. Three things keep them from running here, and
//! this crate supplies each:
//!
//! - Windows cannot load ELF files. [`elf`] maps, links and initialises them.
//! - Their C library, Bionic, asks the Linux kernel for files, memory, sockets and locks. Each of
//!   its system calls is one fixed instruction sequence, which the loader redirects to [`sys`].
//! - They find thread data through the `fs` register, which Windows leaves unused and resets.
//!   Those reads are 9-byte instructions, rewritten in place to read a Windows thread-local slot.
//!
//! Threads, `malloc`, the dynamic linker and `abort` are replaced by name ([`hooks`]); the rest
//! of Bionic (strings, stdio, locks, time) runs as it is. Android code uses the System V calling
//! convention, `extern "sysv64"`.
//!
//! Paths cross the boundary as `/C:/Users/...` ([`unix_path`]), because Android code takes a path
//! without a leading slash to be relative.
#![cfg(all(windows, target_arch = "x86_64"))]

mod elf;
mod event;
mod fs;
mod hooks;
mod mem;
mod net;
mod sys;
mod thread;

pub use elf::{Hooks, Library, load};
pub use fs::{random, unix_path};
pub use mem::{calloc, free, malloc};
pub use thread::{guarded, init};

use std::sync::{Mutex, MutexGuard};

/// Locks `m`; a panic while it was held does not make its data unusable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
