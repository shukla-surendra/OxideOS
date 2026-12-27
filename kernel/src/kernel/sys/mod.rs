//! System call layer: definitions, dispatch, and implementations.
pub mod syscall_core;
pub mod syscall;
pub mod files;
pub mod process;
pub mod linux;
pub mod linux_entry;
#[cfg(target_arch = "x86_64")]
pub mod syscall_handler;
