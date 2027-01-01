//! Source and destination handling shared by `cp` and `mv`.

use oxide_rt::{arg, argc, exit, getchar, sleep_ms, stat, write, FileStat};

const PATH_MAX: usize = 256;

fn read_line(buf: &mut [u8]) -> usize {
    let mut len = 0;
    loop {
        let c = loop {
            if let Some(c) = getchar() { break c; }
            sleep_ms(5);
        };
        match c {
            b'\n' | b'\r' => return len,
            8 | 127 => len = len.saturating_sub(1),
            _ if len < buf.len() => { buf[len] = c; len += 1; }
            _ => {}
        }
    }
}

fn die(cmd: &str, msg: &str) -> ! {
    for s in [cmd, ": ", msg, "\n"] { write(2, s.as_bytes()); }
    exit(1);
}

fn is_dir(path: &str) -> bool {
    let mut st = FileStat::zeroed();
    stat(path, &mut st) == 0 && st.is_dir()
}

/// True if both paths lead to the same existing file.
#[allow(dead_code)] // each program includes this module; only `cp` calls this
pub fn same_file(a: &str, b: &str) -> bool {
    let (mut x, mut y) = (FileStat::zeroed(), FileStat::zeroed());
    stat(a, &mut x) == 0 && stat(b, &mut y) == 0 && (x.dev, x.ino) == (y.dev, y.ino)
}

/// The two paths for `cmd`: from the command line, or prompted for if there
/// are no arguments. A destination that is a directory gets the source's file
/// name appended. Exits with a message if there is nothing usable.
pub fn source_and_dest<'a>(cmd: &str, buf: &'a mut [u8; 2 * PATH_MAX]) -> (&'a str, &'a str) {
    let (src_buf, dst_buf) = buf.split_at_mut(PATH_MAX);
    let mut lens = [0usize; 2];
    // Both always replace a file without asking, which is what `-f` wants.
    let skip = (arg(1) == Some("-f")) as usize;
    if argc() <= 1 {
        for (i, prompt) in [": source: ", ": destination: "].iter().enumerate() {
            write(1, cmd.as_bytes());
            write(1, prompt.as_bytes());
            lens[i] = read_line(if i == 0 { &mut *src_buf } else { &mut *dst_buf });
        }
    } else if argc() == 3 + skip {
        for i in 0..2 {
            let Some(path) = arg(i + 1 + skip) else { die(cmd, "path is not valid text") };
            if path.len() > PATH_MAX { die(cmd, "path too long"); }
            let into = if i == 0 { &mut *src_buf } else { &mut *dst_buf };
            into[..path.len()].copy_from_slice(path.as_bytes());
            lens[i] = path.len();
        }
    } else {
        die(cmd, "usage: SOURCE DEST");
    }
    let [src_len, mut dst_len] = lens;
    if src_len == 0 || dst_len == 0 { die(cmd, "missing path"); }

    let Ok(src) = core::str::from_utf8(&src_buf[..src_len]) else { die(cmd, "path is not valid text") };
    let into_dir = core::str::from_utf8(&dst_buf[..dst_len]).is_ok_and(is_dir);
    if into_dir {
        let name = src.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if name.is_empty() { die(cmd, "source has no file name"); }
        if dst_len + 1 + name.len() > PATH_MAX { die(cmd, "path too long"); }
        dst_buf[dst_len] = b'/';
        dst_buf[dst_len + 1..dst_len + 1 + name.len()].copy_from_slice(name.as_bytes());
        dst_len += 1 + name.len();
    }
    let Ok(dst) = core::str::from_utf8(&dst_buf[..dst_len]) else { die(cmd, "path is not valid text") };
    (src, dst)
}
