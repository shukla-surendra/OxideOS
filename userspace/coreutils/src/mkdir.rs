//! mkdir — create directories
//! Usage: mkdir <path> [path ...]
#![no_std]
#![no_main]

use oxide_rt::{arg, argc, exit, mkdir, write};

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    if argc() < 2 {
        write(2, b"Usage: mkdir <path> [path ...]\n");
        exit(1);
    }
    let mut any_error = false;
    for path in (1..argc()).filter_map(arg) {
        if mkdir(path) < 0 {
            for s in ["mkdir: cannot create directory '", path, "'\n"] { write(2, s.as_bytes()); }
            any_error = true;
        }
    }
    exit(any_error as i32);
}
