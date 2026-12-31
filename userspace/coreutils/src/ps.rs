//! ps — list the running programs, as `/proc` tells of them.
#![no_std]
#![no_main]

extern crate alloc;
use alloc::{format, string::String, vec, vec::Vec};
use oxide_rt::{close, exit, open, print_str, read, readdir};

fn file(path: &str) -> Option<String> {
    let fd = open(path, 0);
    if fd < 0 { return None; }
    let (mut data, mut buf) = (Vec::new(), [0u8; 512]);
    loop {
        let n = read(fd, &mut buf);
        if n <= 0 { break; }
        data.extend_from_slice(&buf[..n as usize]);
    }
    close(fd);
    Some(String::from_utf8_lossy(&data).into_owned())
}

/// The line for one program, or nothing if it has ended meanwhile.
fn line(pid: u32) -> Option<String> {
    let stat = file(&format!("/proc/{pid}/stat"))?;
    // The name is in brackets, and may have brackets and spaces itself.
    let (name, rest) = (stat.get(stat.find('(')? + 1..stat.rfind(')')?)?, stat.get(stat.rfind(')')? + 2..)?);
    let fields: Vec<&str> = rest.split(' ').collect();
    let number = |i: usize| fields.get(i).and_then(|f| f.parse::<u64>().ok()).unwrap_or(0);
    let (seconds, memory) = (number(11) / 100, number(21) * 4);
    let args = file(&format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let args = args.trim_end_matches('\0').replace('\0', " ");
    let command = if args.is_empty() { format!("[{name}]") } else { args };
    Some(format!("{pid:5} {:5} {:4} {:4}:{:02} {memory:8}K {command}\n", number(1), fields[0], seconds / 60, seconds % 60))
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    let mut names = vec![0u8; 32 * 1024];
    let n = readdir("/proc", &mut names).max(0) as usize;
    let mut pids: Vec<u32> = String::from_utf8_lossy(&names[..n]).lines().filter_map(|l| l.trim_end_matches('/').parse().ok()).collect();
    pids.sort_unstable();
    print_str("  PID  PPID STAT   TIME   MEMORY COMMAND\n");
    for line in pids.into_iter().filter_map(line) { print_str(&line); }
    exit(0);
}
