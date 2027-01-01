//! cat — concatenate and print files
//! Usage: cat [file...]; without one, or for `-`, it reads its input
#![no_std]
#![no_main]

use oxide_rt::{exit, open, close, read, write, arg, argc};

const O_RDONLY: u32 = 0;
const STDOUT: i32 = 1;

fn cat_fd(fd: i32) {
    let mut buf = [0u8; 512];
    loop {
        let n = read(fd, &mut buf);
        if n <= 0 { break; }
        write(STDOUT, &buf[..n as usize]);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    if argc() < 2 { cat_fd(0); exit(0); }

    let mut any_error = false;
    for i in 1..argc() {
        let path = match arg(i) {
            Some(p) => p,
            None    => continue,
        };
        if path == "-" { cat_fd(0); continue; }
        let fd = open(path, O_RDONLY);
        if fd < 0 {
            for part in ["cat: ", path, ": not found\n"] { write(2, part.as_bytes()); }
            any_error = true;
            continue;
        }
        cat_fd(fd);
        close(fd);
    }

    exit(if any_error { 1 } else { 0 });
}
