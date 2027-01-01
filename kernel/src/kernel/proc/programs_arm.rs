//! Programs in the kernel, on ARM: those in Rust. (x86: programs.rs)

macro_rules! programs { ($($name:literal: $file:literal),* $(,)?) => {
    /// What there is (shown by `run` with no arguments).
    pub const NAMES: &[&str] = &[$($name),*];

    pub fn find(name: &str) -> Option<&'static [u8]> {
        match name {
            $($name => Some(include_bytes!(concat!("../../../../userspace/bin/aarch64/", $file, ".elf"))),)*
            #[cfg(feature = "program-tests")]
            _ => crate::kernel::arch::aarch64::program_tests::find(name),
            #[cfg(not(feature = "program-tests"))]
            _ => None,
        }
    }
} }

programs! {
    "hello_rust": "hello_rust", "sh": "sh",
    "ls": "ls", "cat": "cat", "ps": "ps", "cp": "cp", "mkdir": "mkdir", "pwd": "pwd", "wget": "wget",
    "edit": "edit", "nc": "nc", "rm": "rm", "mv": "mv", "filemanager": "filemanager",
    "echo": "echo", "grep": "grep", "wc": "wc", "head": "head", "tail": "tail", "sort": "sort",
    "sleep": "sleep", "kill": "kill", "touch": "touch", "true": "true", "false": "false", "forktest": "forktest",
    "login": "login", "passwd": "passwd", "adduser": "adduser", "deluser": "deluser", "usermod": "usermod",
    "hostname": "hostname", "whoami": "whoami", "uname": "uname", "date": "date", "oxfetch": "oxfetch", "su": "su", "calltest": "calltest",
    "pkg": "pkg", "oci": "oci", "wayland": "wayland", "sysmon": "sysmon", "calculator": "calculator", "photos": "photos",
    "browser": "browser", "textbrowser": "browser",
}

/// The dynamic linker at `path`, if the kernel brings it. Not here: `pkg` installs it
/// with the first program that needs it.
pub fn linker(_path: &str) -> Option<&'static [u8]> { None }
