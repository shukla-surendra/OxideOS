//! calltest — makes every system call with addresses that a program must not use: the
//! kernel's, those with nothing there, a shared page that it may only read, crooked ones,
//! and the last bytes before a gap. The kernel has to go on, refuse, and leave its own
//! memory and the file alone.
//! Not for the computer's owner, who may restart it or write to its disks.
//! Usage: calltest [first last]
#![no_std]
#![no_main]

use oxide_rt::{arg, exit, fork, linux_call, mmap_anon, open, println, raw, sleep_ms};

const PAGE: usize = 4096;
const NOWHERE: u64 = 0x5000_0000_0000;
/// Calls that end, copy or stop programs.
const LEAVE_OUT: [u64; 14] = [15, 34, 56, 57, 58, 60, 61, 62, 130, 169, 200, 231, 234, 435];

/// Linux calls that use their second address for sure: descriptor, address, length.
const MUST_FAIL: [(&str, u64, [u64; 3]); 12] = [
    ("read", 0, [0, 1, 0]), ("write", 1, [0, 1, 0]), ("stat", 4, [1, 1, 0]), ("fstat", 5, [0, 1, 0]), ("poll", 7, [1, 0, 0]),
    ("pipe", 22, [1, 0, 0]), ("uname", 63, [1, 0, 0]), ("getcwd", 79, [1, 0, 0]), ("sysinfo", 99, [1, 0, 0]),
    ("execve", 59, [1, 1, 1]), ("open", 2, [1, 0, 0]), ("getrandom", 318, [1, 0, 0]),
];

fn child(native: bool, nr: u64, a: u64, fd: u64) {
    let patterns: [[u64; 6]; 8] = [
        [a; 6], [a, 64, a, 64, a, 64], [fd, a, 64, a, 64, a], [fd, a, 1, 0, 0, 0],
        [0, a, a, 8, a, 8], [1, 2, a, a, 8, 0], [a, u64::MAX, a, u64::MAX, a, u64::MAX], [fd, a, u64::MAX - a, 0, a, 8],
    ];
    for p in patterns {
        unsafe {
            if native { raw::syscall5(nr, p[0], p[1], p[2], p[3], p[4]); } else { linux_call(nr, p); }
        }
    }
    exit(0);
}

/// Wait up to half a second: some calls wait for something that never comes.
fn finish(pid: i64) {
    let mut status = 0i32;
    let mut wait = |options: u64| unsafe { linux_call(61, [pid as u64, &mut status as *mut i32 as u64, options, 0, 0, 0]) };
    for _ in 0..50 {
        if wait(1) != 0 { return; }
        sleep_ms(10);
    }
    unsafe { linux_call(62, [pid as u64, 9, 0, 0, 0, 0]); }
    wait(0);
}

#[unsafe(no_mangle)]
pub extern "C" fn oxide_main() {
    if unsafe { linux_call(102, [0; 6]) } == 1000 {
        println!("calltest: run it as another user: su NAME -c calltest");
        exit(2);
    }
    let number = |n| arg(n).and_then(|t| t.parse::<u64>().ok());
    let (first, last) = (number(1).unwrap_or(0), number(2).unwrap_or(460));

    let two = mmap_anon(2 * PAGE);
    if two.is_null() { println!("calltest: no memory"); exit(1); }
    unsafe { two.write(1); linux_call(11, [two as u64 + PAGE as u64, PAGE as u64, 0, 0, 0, 0]); }
    // A file in memory that the program may only read here (`mmap`: read, shared).
    let file = unsafe { linux_call(319, [c"calltest".as_ptr() as u64, 0, 0, 0, 0, 0]) } as u64;
    let content = [0x5Au8; PAGE];
    let code = unsafe {
        linux_call(1, [file, content.as_ptr() as u64, PAGE as u64, 0, 0, 0]);
        linux_call(9, [0, PAGE as u64, 1, 1, file, 0])
    } as u64;
    if code as i64 <= 0 { println!("calltest: can't map a file: {}\ncalltest: 0 calls, FAILED", code as i64); exit(1); }
    let head = |fd: u64| { let mut b = [0u8; 512]; unsafe { linux_call(17, [fd, b.as_mut_ptr() as u64, 512, 0, 0, 0]); } b };
    let before = head(file);
    let direct = if cfg!(target_arch = "x86_64") { 0xFFFF_8000_0010_0000 } else { 0xFFFF_0000_4010_0000 };
    let bad = [0, 8, NOWHERE, two as u64 + 1, direct, 0xFFFF_FFFF_8000_0000, u64::MAX - 7, 1 << 47, two as u64 + PAGE as u64 - 4];

    let fd = open("/etc/passwd", 0) as u64;
    let mut wrong = 0;
    for (name, nr, [x, y, z]) in MUST_FAIL {
        for a in [NOWHERE, direct, 0xFFFF_FFFF_8000_0000, 1 << 47] {
            let f = |is_address: u64, other: u64| if is_address == 1 { a } else { other };
            let r = unsafe { linux_call(nr, [f(x, fd), f(y, 64), f(z, 64), 0, 0, 0]) };
            if r >= 0 { println!("calltest: {name} accepts {a:#x}: {r}"); wrong += 1; }
        }
    }

    let mut calls = 0;
    for native in [false, true] {
        // OxideOS's own begin at 1400 for Linux programs.
        for nr in (first..=last).chain(if native { 0..0 } else { 1400..1450 }) {
            if LEAVE_OUT.contains(&nr) { continue; }
            for a in bad.into_iter().chain([code]) {
                match fork() {
                    0 => child(native, nr, a, fd),
                    pid if pid > 0 => finish(pid),
                    _ => { println!("calltest: no more programs can be started\ncalltest: {calls} calls, FAILED"); exit(1); }
                }
                calls += 8;
            }
        }
    }
    if head(file) != before { println!("calltest: shared memory was changed that it can only read"); wrong += 1; }
    println!("calltest: {calls} calls, {}", if wrong == 0 { "ALL OK" } else { "FAILED" });
    exit((wrong != 0) as i32);
}
