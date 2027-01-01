//! The system calls of the server: sockets, shared memory, waiting.

use alloc::vec::Vec;
use core::{cell::UnsafeCell, mem::ManuallyDrop};
use oxide_rt::linux_call;

pub const EAGAIN: i64 = -11;
const EINTR: i64 = -4;
const NONBLOCK: u64 = 0o4000;
const CLOEXEC: u64 = 0o2000000;
pub const IN: i16 = 1;
pub const OUT: i16 = 4;

fn call(nr: u64, args: &[u64]) -> i64 {
    let mut all = [0; 6];
    all[..args.len()].copy_from_slice(args);
    // SAFETY: the callers in this file pass pointers to live memory of the
    // length they give, and unmap only what `Map` owns.
    unsafe { linux_call(nr, all) }
}

/// An open file, closed when dropped.
#[derive(Debug)]
pub struct Fd(pub i32);

impl Fd {
    fn from(result: i64) -> Option<Self> { (result >= 0).then_some(Self(result as i32)) }
    pub fn duplicate(&self) -> Option<Self> { Self::from(call(32, &[self.0 as u64])) }
    pub fn set_nonblock(&self) { call(72, &[self.0 as u64, 4, NONBLOCK]); }

    pub fn read(&self, buf: &mut [u8]) -> i64 { call(0, &[self.0 as u64, buf.as_mut_ptr() as u64, buf.len() as u64]) }
    /// Pixels from byte offset `at`. What the file doesn't have becomes 0: its
    /// owner may change and shorten it at any time.
    pub fn read_pixels(&self, at: u64, to: &mut [u32]) {
        // The kernel does nothing else meanwhile, so not a whole screen at once.
        const MOST: usize = 1 << 20;
        let len = to.len() * 4;
        let start = to.as_mut_ptr() as *mut u8;
        let mut done = 0;
        while done < len {
            let n = call(17, &[self.0 as u64, start as u64 + done as u64, (len - done).min(MOST) as u64, at + done as u64]);
            if n <= 0 { break; }
            done += n as usize;
        }
        // SAFETY: the rest of `to`; any bytes are valid pixels.
        unsafe { start.add(done).write_bytes(0, len - done) }
    }

    pub fn write(&self, buf: &[u8]) -> i64 { call(1, &[self.0 as u64, buf.as_ptr() as u64, buf.len() as u64]) }
}

impl Drop for Fd {
    fn drop(&mut self) { call(3, &[self.0 as u64]); }
}

pub fn event_fd() -> Option<Fd> { Fd::from(call(290, &[0, NONBLOCK | CLOEXEC])) }

/// Reading end, writing end.
pub fn pipe() -> Option<(Fd, Fd)> {
    let mut fds = [0i32; 2];
    if call(293, &[fds.as_mut_ptr() as u64, CLOEXEC]) < 0 { return None; }
    Some((Fd(fds[0]), Fd(fds[1])))
}

/// A file in memory that holds `data`.
pub fn memory_file(data: &[u8]) -> Option<Fd> {
    let fd = Fd::from(call(319, &[c"wayland".as_ptr() as u64, 1]))?;
    (fd.write(data) == data.len() as i64).then_some(fd)
}

/// Listen on the Unix socket `path`, replacing what an earlier server left.
pub fn listen(path: &str) -> Option<Fd> {
    let fd = Fd::from(call(41, &[1, 1 | NONBLOCK | CLOEXEC, 0]))?;
    let mut address = [0u8; 110];
    address[0] = 1; // AF_UNIX
    address[2..2 + path.len()].copy_from_slice(path.as_bytes());
    oxide_rt::unlink(path);
    if call(49, &[fd.0 as u64, address.as_ptr() as u64, 3 + path.len() as u64]) < 0 { return None; }
    (call(50, &[fd.0 as u64, 16]) >= 0).then_some(fd)
}

pub fn accept(listener: &Fd) -> Option<Fd> { Fd::from(call(288, &[listener.0 as u64, 0, 0, NONBLOCK | CLOEXEC])) }

/// Descriptors that fit in one message; more than libwayland ever sends.
pub const MAX_FDS: usize = 28;

#[repr(C)]
struct MsgHdr { name: u64, name_len: u64, iov: u64, iov_len: u64, control: u64, control_len: u64, flags: u64 }

#[repr(C, align(8))]
struct Control { len: u64, level: i32, kind: i32, fds: [i32; MAX_FDS] }

/// Receive into `buf`, adding the descriptors that came along to `fds`.
pub fn receive(socket: &Fd, buf: &mut [u8], fds: &mut impl Extend<Fd>) -> i64 {
    let iov = [buf.as_mut_ptr() as u64, buf.len() as u64];
    let mut control = Control { len: 0, level: 0, kind: 0, fds: [0; MAX_FDS] };
    let mut msg = MsgHdr {
        name: 0, name_len: 0, iov: iov.as_ptr() as u64, iov_len: 1,
        control: &mut control as *mut Control as u64, control_len: size_of::<Control>() as u64, flags: 0,
    };
    let n = call(47, &[socket.0 as u64, &mut msg as *mut MsgHdr as u64, 0x4000_0000]); // MSG_CMSG_CLOEXEC
    if n >= 0 && msg.control_len >= 16 && (control.level, control.kind) == (1, 1) {
        let count = ((control.len as usize).saturating_sub(16) / 4).min(MAX_FDS);
        fds.extend(control.fds[..count].iter().map(|&fd| Fd(fd)));
    }
    n
}

/// Send as much of `data` as there is room for, and with it all of `fds`.
pub fn send(socket: &Fd, data: &[u8], fds: &[Fd]) -> i64 {
    let iov = [data.as_ptr() as u64, data.len() as u64];
    let mut control = Control { len: 16 + 4 * fds.len() as u64, level: 1, kind: 1, fds: [0; MAX_FDS] };
    for (to, fd) in control.fds.iter_mut().zip(fds) { *to = fd.0; }
    let msg = MsgHdr {
        name: 0, name_len: 0, iov: iov.as_ptr() as u64, iov_len: 1,
        control: if fds.is_empty() { 0 } else { &control as *const Control as u64 },
        control_len: if fds.is_empty() { 0 } else { (control.len + 7) & !7 }, flags: 0,
    };
    call(46, &[socket.0 as u64, &msg as *const MsgHdr as u64, 0x4000]) // MSG_NOSIGNAL
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Poll { pub fd: i32, pub events: i16, pub ready: i16 }

/// Wait until one of them is ready, or `timeout` ms have passed (-1: forever).
pub fn poll(fds: &mut Vec<Poll>, timeout: i32) {
    let r = call(7, &[fds.as_mut_ptr() as u64, fds.len() as u64, timeout as i64 as u64]);
    if r < 0 {
        for p in fds.iter_mut() { p.ready = 0; }
        if r != EINTR { oxide_rt::sleep_ms(10); }
    }
}

pub fn now_ms() -> u32 {
    let mut t = [0u64; 2];
    call(228, &[1, t.as_mut_ptr() as u64]);
    (t[0] * 1000 + t[1] / 1_000_000) as u32
}

/// Memory from the system, given back when dropped.
struct Map { address: u64, len: usize }

impl Map {
    fn new(len: usize) -> Option<Self> {
        if len == 0 { return None; }
        let address = call(9, &[0, len as u64, 3, 0x22, u64::MAX, 0]);
        (address > 0).then_some(Self { address: address as u64, len })
    }

}

impl Drop for Map {
    fn drop(&mut self) { call(11, &[self.address, self.len as u64]); }
}

/// The last picture that was dropped. A program that draws needs the same size again for
/// the next, and the system would take every page away and clear it once more.
struct Spare(UnsafeCell<Option<Map>>);
// SAFETY: this program has one thread.
unsafe impl Sync for Spare {}
static SPARE: Spare = Spare(UnsafeCell::new(None));

impl Spare {
    // SAFETY of both: no reference outlives the line.
    fn take(&self) -> Option<Map> { unsafe { (*self.0.get()).take() } }
    fn keep(&self, map: Map) { drop(unsafe { (*self.0.get()).replace(map) }); }
}

/// Pixels of our own, given back to the system when dropped.
pub struct Pixels { map: ManuallyDrop<Map>, pub w: i32, pub h: i32, pub opaque: bool }

impl Pixels {
    pub fn new(w: i32, h: i32) -> Option<Self> {
        Some(Self { map: ManuallyDrop::new(Map::new(Self::bytes(w, h)?)?), w, h, opaque: true })
    }

    /// The same for somebody who fills in all of it: what is in there is an old picture.
    pub fn to_fill(w: i32, h: i32) -> Option<Self> {
        let len = Self::bytes(w, h)?;
        match SPARE.take().filter(|m| m.len == len) {
            Some(map) => Some(Self { map: ManuallyDrop::new(map), w, h, opaque: true }),
            None => Self::new(w, h),
        }
    }

    fn bytes(w: i32, h: i32) -> Option<usize> {
        usize::try_from(w).ok()?.checked_mul(usize::try_from(h).ok()?)?.checked_mul(4)
    }

    pub fn get(&self) -> &[u32] {
        // SAFETY: page-aligned, private to this program, and initialised to zeros.
        unsafe { core::slice::from_raw_parts(self.map.address as *const u32, self.map.len / 4) }
    }

    pub fn get_mut(&mut self) -> &mut [u32] {
        // SAFETY: as above, and `self` is borrowed mutably.
        unsafe { core::slice::from_raw_parts_mut(self.map.address as *mut u32, self.map.len / 4) }
    }
}

impl Drop for Pixels {
    // SAFETY: nobody uses `map` after this.
    fn drop(&mut self) { SPARE.keep(unsafe { ManuallyDrop::take(&mut self.map) }); }
}
