//! Programs in the kernel, on ARM: ours are not built for it yet. (x86: programs.rs)

/// Only the built-in notepad works without one.
pub const NAMES: &[&str] = &["notepad"];

pub fn find(_name: &str) -> Option<&'static [u8]> { None }

/// The dynamic linker at `path`, if the kernel brings it.
pub fn linker(_path: &str) -> Option<&'static [u8]> { None }
