//! cp — copy a file: `cp SOURCE DEST`. DEST may be a directory.
//! Without arguments it prompts for both paths.
#![no_std]
#![no_main]

#[path = "paths.rs"]
mod paths;

use oxide_rt::{exit, open, close, read, write, unlink};
use paths::{same_file, source_and_dest};

const O_WRONLY: u32 = 1;
const O_CREAT:  u32 = 0x40;
const O_TRUNC:  u32 = 0x200;

fn fail(msg: &str) -> ! {
    write(2, b"cp: ");
    write(2, msg.as_bytes());
    write(2, b"\n");
    exit(1);
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let mut buf = [0u8; 512];
    let (src, dst) = source_and_dest("cp", &mut buf);
    // Opening the destination empties it, so this would lose the file.
    if same_file(src, dst) { fail("source and destination are the same file"); }

    let from = open(src, 0);
    if from < 0 { fail("cannot open source"); }
    let mut chunk = [0u8; 4096];
    // Read before creating the destination: a directory opens but can't be read.
    let mut n = read(from, &mut chunk);
    if n < 0 { fail("cannot read source (is it a directory?)"); }

    let to = open(dst, O_WRONLY | O_CREAT | O_TRUNC);
    if to < 0 { fail("cannot create destination"); }
    while n > 0 {
        if write(to, &chunk[..n as usize]) != n {
            close(to);
            unlink(dst);
            fail("write failed (disk full?)");
        }
        n = read(from, &mut chunk);
    }
    if n < 0 { close(to); unlink(dst); fail("read failed"); }
    close(from);
    close(to);
    exit(0);
}
