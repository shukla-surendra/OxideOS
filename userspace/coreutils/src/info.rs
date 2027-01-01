//! What the small programs about this computer have in common.

use oxide_rt::alloc_prelude::*;
use oxide_rt::{close, getenv_bytes, open, read};

pub fn file(path: &str) -> String {
    let fd = open(path, 0);
    let (mut text, mut part) = (Vec::new(), [0u8; 4096]);
    while fd >= 0 {
        let n = read(fd, &mut part);
        if n <= 0 { break; }
        text.extend_from_slice(&part[..n as usize]);
    }
    if fd >= 0 { close(fd); }
    String::from_utf8_lossy(&text).into_owned()
}

pub fn variable(name: &str) -> String {
    let mut buf = [0u8; 256];
    let n = getenv_bytes(name, &mut buf).max(0) as usize;
    String::from_utf8_lossy(&buf[..n.min(256)]).into_owned()
}

/// The names of the system, this computer, the release, its version and the processor.
pub fn system() -> [String; 5] {
    let mut buf = [0u8; 390];
    unsafe { oxide_rt::linux_call(63, [buf.as_mut_ptr() as u64, 0, 0, 0, 0, 0]); }
    core::array::from_fn(|i| {
        let field = &buf[i * 65..][..65];
        String::from_utf8_lossy(field.split(|b| *b == 0).next().unwrap_or(&[])).into_owned()
    })
}
