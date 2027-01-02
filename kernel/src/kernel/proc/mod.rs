//! Process management: scheduling, ELF loading, user mode, env, TTY.
pub mod scheduler;
pub mod binary;
pub mod elf_loader;
pub mod image;
#[cfg(target_arch = "x86_64")]
pub mod user_mode;
pub mod signals;
pub mod timers;
pub mod due;
pub mod zone;
#[cfg(target_arch = "aarch64")]
pub mod vdso;
pub mod mmap;
pub mod vm;
#[cfg_attr(target_arch = "aarch64", path = "programs_arm.rs")]
pub mod programs;
pub mod env;
pub mod container;
pub mod ids;
pub mod accounts;
pub mod hostname;
mod sha512;
pub mod limits;
pub mod tty;
