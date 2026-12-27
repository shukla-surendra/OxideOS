//! System call layer: definitions, dispatch, and implementations.
pub mod syscall_core;
pub mod syscall;
#[cfg_attr(target_arch = "aarch64", allow(dead_code))] // for Linux programs, which are still to come there
pub mod files;
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
pub mod process;
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
pub mod linux;
#[cfg(target_arch = "x86_64")]
pub mod syscall_handler;
