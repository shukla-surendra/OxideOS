//! mv — rename or move a file: `mv SOURCE DEST`. DEST may be a directory.
//! Without arguments it prompts for both paths.
#![no_std]
#![no_main]

#[path = "paths.rs"]
mod paths;

use oxide_rt::{exit, open, read, write, close, rename, unlink};
use paths::source_and_dest;

const O_WRONLY: u32 = 1;
const O_CREAT:  u32 = 0x40;
const O_TRUNC:  u32 = 0x200;
const EXDEV:    i64 = -18;

/// Move across filesystems: copy, then delete the source once the copy is
/// complete. Returns 0 on success.
fn copy_and_delete(src: &str, dst: &str) -> i64 {
    let from = open(src, 0);
    if from < 0 { return from as i64; }
    let mut buf = [0u8; 4096];
    // Read before creating the destination: a directory opens but can't be read.
    let mut n = read(from, &mut buf);
    if n < 0 { close(from); return n; }
    let to = open(dst, O_WRONLY | O_CREAT | O_TRUNC);
    if to < 0 { close(from); return to as i64; }
    let r = loop {
        if n <= 0 { break n; }
        if write(to, &buf[..n as usize]) != n { break -5; }
        n = read(from, &mut buf);
    };
    close(from);
    close(to);
    if r < 0 { unlink(dst); return r; }
    unlink(src)
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let mut buf = [0u8; 512];
    let (src, dst) = source_and_dest("mv", &mut buf);
    let mut r = rename(src, dst);
    if r == EXDEV { r = copy_and_delete(src, dst); }
    if r < 0 {
        for s in ["mv: cannot move '", src, "' to '", dst, "'\n"] { write(2, s.as_bytes()); }
        exit(1);
    }
    exit(0);
}
