// ── Category modules ──────────────────────────────────────────────────────────
// What is still x86_64 only: windows of programs, the installer, the network
// cards and the entry for system calls of Linux programs (see docs/arm/).
pub mod drivers;  // serial, pic, timer, keyboard (cross-arch), ata, shutdown, net/
pub mod arch;     // cpu facade + per-architecture code (x86_64/, aarch64/)
pub mod mem;      // paging_allocator
pub mod fs;       // ramfs, fat, ext2, mbr, vfs, procfs
pub mod proc;     // scheduler, elf_loader, user_mode, programs, env, tty
pub mod ipc;      // ipc, pipe, shm, stdin
pub mod random;   // getrandom
pub mod sys;      // syscall_core, syscall, syscall_handler
#[cfg(all(target_arch = "x86_64", feature = "gui"))]
pub mod gui;      // compositor, gui_proc

// ── Remaining root files ──────────────────────────────────────────────────────
pub mod loggers;
#[cfg(target_arch = "x86_64")]
pub mod installer;

// ─────────────────────────────────────────────────────────────────────────────
// Re-export every submodule at the old flat path so all existing imports
// (crate::kernel::serial, crate::kernel::scheduler, etc.) keep working.
// ─────────────────────────────────────────────────────────────────────────────

// drivers/
#[cfg(target_arch = "x86_64")]
pub use drivers::serial;
#[cfg(target_arch = "x86_64")]
pub use drivers::pic;
#[cfg(target_arch = "x86_64")]
pub use drivers::timer;
#[cfg(target_arch = "x86_64")]
pub use drivers::rtc;
pub use drivers::keyboard;
#[cfg(target_arch = "x86_64")]
pub use drivers::ata;
pub use drivers::disk_store;
pub use drivers::shutdown;
pub use drivers::net;

// arch/ (portable facade is arch::cpu; the rest is per-architecture)
pub use arch::cpu;
#[cfg(target_arch = "x86_64")]
pub use arch::gdt;
#[cfg(target_arch = "x86_64")]
pub use arch::idt;
#[cfg(target_arch = "x86_64")]
pub use arch::interrupts;
#[cfg(target_arch = "x86_64")]
pub use arch::interrupts_asm;

// ── aarch64 flat-path wiring ─────────────────────────────────────────────────
// Real aarch64 drivers (PL011, generic timer, PL031, PSCI) and API-compatible
// stubs (see stubs.rs) take the same flat names the x86 modules re-export, so
// the GUI layer and shared code compile unchanged.
#[cfg(target_arch = "aarch64")]
pub mod stubs;

#[cfg(target_arch = "aarch64")]
pub use arch::aarch64::serial;
#[cfg(target_arch = "aarch64")]
pub use arch::aarch64::timer;
#[cfg(target_arch = "aarch64")]
pub use arch::aarch64::rtc;
#[cfg(target_arch = "aarch64")]
pub use arch::aarch64::user_mode;

#[cfg(target_arch = "aarch64")]
pub use arch::aarch64::disks as ata;
#[cfg(target_arch = "aarch64")]
pub use stubs::interrupts;
#[cfg(all(target_arch = "aarch64", feature = "gui"))]
pub use stubs::{compositor, gui_proc};

// mem/
pub use mem::paging_allocator;
pub use mem::page_cache;

// fs/ (individual submodules)
pub use fs::fat;
pub use fs::ext2;
pub use fs::mbr;
pub use fs::vfs;
pub use fs::procfs;
pub use fs::diskfs;

// proc/
pub use proc::scheduler;
pub use proc::elf_loader;
#[cfg(target_arch = "x86_64")]
pub use proc::user_mode;
pub use proc::programs;
pub use proc::env;
pub use proc::tty;

// ipc/ (ipc::Message etc. are re-exported at the ipc module level via ipc/mod.rs)
pub use ipc::pipe;
pub use ipc::kobj;
pub use ipc::pty;
pub use ipc::shm;
pub use ipc::stdin;

// sys/
pub use sys::syscall_core;
pub use sys::syscall;
#[cfg(target_arch = "x86_64")]
pub use sys::syscall_handler;

// gui/ (kernel-side)
#[cfg(all(target_arch = "x86_64", feature = "gui"))]
pub use gui::compositor;
#[cfg(all(target_arch = "x86_64", feature = "gui"))]
pub use gui::gui_proc;
