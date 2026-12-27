//! ALSA, the way Linux programs play sound: `/dev/snd/controlC0`, which tells about the
//! card, and `/dev/snd/pcmC0D0p`, which plays. Programs use them through the library
//! `alsa-lib`; what a call and its data look like is in Linux's <sound/asound.h>.
//!
//! Who opens the second gets a buffer of its own, a ring of frames. The program writes at
//! `written`, with a call or because it has the memory mapped; the mixer
//! (`drivers/sound`) takes at `taken` and is called from the timer interrupt. Both only
//! ever grow. System calls run with interrupts off, so they are never interrupted by it;
//! what the desktop's loop calls (`close`) turns them off itself.

extern crate alloc;
use alloc::{boxed::Box, vec::Vec};

use super::kobj::{self, Id, EAGAIN, EBADF, EINVAL, ENOTTY};
use super::pcm_params::{HwParams, CHANNELS, FRAME};
use crate::kernel::arch::cpu;
use crate::kernel::drivers::sound;
use crate::kernel::paging_allocator as pa;
use crate::kernel::sys::linux::{bytes, get, put};
use crate::kernel::timer;

const EPIPE: i64 = -32;
const EBADFD: i64 = -77;
const EBUSY: i64 = -16;
const ENOMEM: i64 = -12;
const ENXIO: i64 = -6;

/// So many can play at the same time.
const MAX: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
enum State { Open = 0, Setup = 1, Prepared = 2, Running = 3, Xrun = 4, Draining = 5, Paused = 6 }

/// `struct snd_pcm_sw_params`
#[repr(C)]
#[derive(Clone, Copy)]
struct SwParams {
    tstamp_mode: i32, period_step: u32, sleep_min: u32, _pad: u32,
    avail_min: u64, xfer_align: u64, start_threshold: u64, stop_threshold: u64,
    silence_threshold: u64, silence_size: u64, boundary: u64,
    proto: u32, tstamp_type: u32, _reserved: [u8; 56],
}
const _: () = assert!(size_of::<SwParams>() == 136);

type Time = [i64; 2];
fn now() -> Time { let ns = timer::nanos(); [(ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as i64] }

struct Pcm {
    state:     State,
    /// The buffer: a file in memory, so that programs can map it, and its pages.
    memory:    Option<Id>,
    pages:     Vec<u64>,
    /// In frames.
    period:    u64,
    buffer:    u64,
    written:   u64,
    taken:     u64,
    avail_min: u64,
    start_at:  u64,
    stop_at:   u64,
    boundary:  u64,
    /// When it started or stopped last.
    trigger:   Time,
}

static mut PCMS: [Option<Box<Pcm>>; MAX] = [const { None }; MAX];

fn all() -> &'static mut [Option<Box<Pcm>>; MAX] { unsafe { &mut *(&raw mut PCMS) } }
fn pcm(n: usize) -> Option<&'static mut Pcm> { all().get_mut(n)?.as_deref_mut() }

pub fn open() -> Result<usize, i64> {
    let n = all().iter().position(|p| p.is_none()).ok_or(EBUSY)?;
    all()[n] = Some(Box::new(Pcm {
        state: State::Open, memory: None, pages: Vec::new(), period: 0, buffer: 0, written: 0, taken: 0,
        avail_min: 1, start_at: 1, stop_at: 0, boundary: 0, trigger: [0; 2],
    }));
    Ok(n)
}

pub fn close(n: usize) {
    let on = cpu::irq_save();
    let gone = all()[n].take();
    cpu::irq_restore(on);
    if let Some(memory) = gone.and_then(|p| p.memory) { kobj::release(memory); }
}

/// What stands for the buffer in `mmap`.
pub fn memory(n: usize) -> Option<Id> { pcm(n)?.memory }

// ── For the mixer, in the timer interrupt ───────────────────────────────────

pub fn any_running() -> bool { all().iter().flatten().any(|p| matches!(p.state, State::Running | State::Draining)) }

/// Add what everybody plays next to `out`, pairs of left and right.
pub fn mix(out: &mut [i32]) {
    for p in all().iter_mut().flatten() {
        if matches!(p.state, State::Running | State::Draining) { p.take(out); }
    }
}

impl Pcm {
    fn take(&mut self, out: &mut [i32]) {
        let frames = out.len() / 2;
        let n = (frames as u64).min(self.queued()) as usize;
        let mut done = 0;
        while done < n {
            let (page, start, len) = self.place(self.taken + done as u64, n - done);
            let from = &pa::frame_bytes(self.pages[page])[start..start + len * FRAME as usize];
            for (o, s) in out[done * 2..].iter_mut().zip(from.as_chunks::<2>().0) { *o += i16::from_le_bytes(*s) as i32; }
            done += len;
        }
        self.taken += n as u64;
        if n == frames { return; }
        if self.state == State::Draining {
            self.stop(State::Setup);
        } else if self.stop_at <= self.buffer {
            sound::count_gap();
            self.stop(State::Xrun);
        } else {
            if n > 0 { sound::count_gap(); }
            // It wants to go on although there is nothing.
            self.taken += (frames - n) as u64;
        }
    }

    /// Frames written and not taken yet.
    fn queued(&self) -> u64 { self.written.saturating_sub(self.taken) }
    /// Room for more.
    fn room(&self) -> u64 { (self.taken + self.buffer).saturating_sub(self.written) }

    /// Where a frame is: page and byte, and how many of `most` follow in one piece.
    fn place(&self, frame: u64, most: usize) -> (usize, usize, usize) {
        let at = frame % self.buffer;
        let byte = at as usize * FRAME as usize;
        (byte / 4096, byte % 4096, most.min((self.buffer - at) as usize).min((4096 - byte % 4096) / FRAME as usize))
    }

    fn start(&mut self) { self.state = State::Running; self.trigger = now(); }
    fn stop(&mut self, state: State) { self.state = state; self.trigger = now(); }

    /// Start if the program wanted that at this fill.
    fn start_if_due(&mut self) {
        if self.state == State::Prepared && self.queued() > 0 && self.queued() >= self.start_at { self.start(); }
    }

    /// Time until a frame written now is heard.
    fn delay(&self) -> u64 { self.queued() + if self.state == State::Running || self.state == State::Draining { sound::latency() } else { 0 } }

    fn set_up(&mut self, period: u32, buffer: u32) -> Result<(), i64> {
        self.free();
        let size = (buffer * FRAME) as u64;
        let id = kobj::memory_file(false)?;
        let pages: Option<Vec<u64>> = if kobj::resize(id, size) < 0 { None } else {
            (0..size.div_ceil(4096)).map(|i| kobj::page_frame(id, i).ok().flatten()).collect()
        };
        let Some(pages) = pages else { kobj::release(id); return Err(ENOMEM) };
        (self.memory, self.pages) = (Some(id), pages);
        (self.period, self.buffer) = (period as u64, buffer as u64);
        (self.avail_min, self.start_at, self.stop_at) = (self.period, 1, self.buffer);
        // Where the program's counters begin again at 0: the largest multiple of the
        // buffer. Its library works it out the same way.
        self.boundary = self.buffer;
        while self.boundary * 2 <= i64::MAX as u64 - self.buffer { self.boundary *= 2; }
        (self.written, self.taken) = (0, 0);
        self.state = State::Setup;
        Ok(())
    }

    fn free(&mut self) {
        self.state = State::Open;
        self.pages = Vec::new();
        (self.written, self.taken, self.buffer) = (0, 0, 0);
        if let Some(id) = self.memory.take() { kobj::release(id); }
    }

    /// What stands in the way of using it: no buffer yet, or it ran dry.
    fn check(&self) -> Result<(), i64> {
        match self.state {
            State::Open | State::Setup => Err(EBADFD),
            State::Xrun => Err(EPIPE),
            _ => Ok(()),
        }
    }

    /// The program says how far it has written.
    fn set_written(&mut self, to: u64) -> Result<(), i64> {
        if to > self.taken + self.buffer || to > self.boundary { return Err(EINVAL); }
        self.written = to;
        Ok(())
    }
}

/// For `poll`: what can be done, something that changes with the state, and whether
/// time alone changes it.
pub fn readiness(n: usize) -> (u32, u32, bool) {
    let Some(p) = pcm(n) else { return (kobj::NVAL, 0, false) };
    let bits = match p.state {
        State::Prepared | State::Running if p.room() >= p.avail_min => kobj::OUT,
        State::Prepared | State::Running | State::Paused | State::Draining => 0,
        _ => kobj::OUT | kobj::ERR,
    };
    (bits, p.taken as u32, matches!(p.state, State::Running | State::Draining))
}

// ── The calls ───────────────────────────────────────────────────────────────

/// Text in a field of fixed size.
fn text<const N: usize>(s: &str) -> [u8; N] {
    let mut field = [0; N];
    field[..s.len()].copy_from_slice(s.as_bytes());
    field
}

const CARD: &str = "OxideOS";

/// `struct snd_pcm_info`
#[repr(C)]
#[derive(Clone, Copy)]
struct Info {
    device: u32, subdevice: u32, stream: i32, card: i32, id: [u8; 64], name: [u8; 80], subname: [u8; 32],
    class: i32, subclass: i32, count: u32, free: u32, _rest: [u8; 80],
}
const _: () = assert!(size_of::<Info>() == 288);

fn info(n: u32) -> Info {
    Info {
        device: 0, subdevice: n, stream: 0, card: 0, id: text("HD Audio"), name: text("HD Audio"), subname: text("playback"),
        class: 0, subclass: 0, count: MAX as u32, free: all().iter().filter(|p| p.is_none()).count() as u32, _rest: [0; 80],
    }
}

/// `struct snd_pcm_status`
#[repr(C)]
#[derive(Clone, Copy)]
struct Status {
    state: i32, _pad: i32, trigger: Time, time: Time, appl_ptr: u64, hw_ptr: u64, delay: i64, avail: u64, avail_max: u64,
    overrange: u64, suspended: i32, audio_data: u32, audio_time: Time, driver_time: Time, accuracy: u32, _reserved: [u8; 20],
}
const _: () = assert!(size_of::<Status>() == 152);

/// `struct snd_pcm_sync_ptr`: a page of the kernel's and one of the program's on Linux,
/// for programs that have them not mapped.
#[repr(C)]
#[derive(Clone, Copy)]
struct Sync {
    flags: u32, _pad: u32,
    state: i32, _pad2: i32, hw_ptr: u64, time: Time, suspended: i32, _pad3: i32, audio_time: Time, _rest: [u64; 1],
    appl_ptr: u64, avail_min: u64, _rest2: [u64; 6],
}
const _: () = assert!(size_of::<Sync>() == 136);

/// Why a call has no answer yet.
pub enum Later {
    Error(i64),
    /// Make it again when something has changed; so much of it is done.
    Wait(usize),
}
impl From<i64> for Later { fn from(e: i64) -> Self { Later::Error(e) } }

/// A call about the open device `n`. `done` is from an earlier attempt that had to wait.
pub unsafe fn ioctl(n: usize, nonblock: bool, request: u32, arg: u64, done: usize) -> Result<i64, Later> {
    if request >> 8 & 0xFF != b'A' as u32 { return Err(ENOTTY.into()); }
    let p = pcm(n).ok_or(EBADF)?;
    unsafe {
        match request & 0xFF {
            0x00 => put(arg, 0x2_0009u32)?, // version 2.0.9 of these calls
            0x01 => put(arg, info(n as u32))?,
            0x02..=0x04 => {} // kinds of time stamps; there is one
            0x10 => {
                let mut params: HwParams = get(arg)?;
                params.refine().map_err(|_| EINVAL)?;
                put(arg, params)?;
            }
            0x11 => {
                if !matches!(p.state, State::Open | State::Setup | State::Prepared) { return Err(EBADFD.into()); }
                let mut params: HwParams = get(arg)?;
                let (period, buffer) = params.choose().map_err(|_| EINVAL)?;
                p.set_up(period, buffer)?;
                put(arg, params)?;
            }
            0x12 => match p.state {
                State::Open | State::Setup | State::Prepared | State::Xrun => p.free(),
                _ => return Err(EBADFD.into()),
            },
            0x13 => {
                if p.state == State::Open { return Err(EBADFD.into()); }
                let mut params: SwParams = get(arg)?;
                if params.avail_min == 0 { return Err(EINVAL.into()); }
                (p.avail_min, p.start_at, p.stop_at) = (params.avail_min, params.start_threshold, params.stop_threshold);
                params.boundary = p.boundary;
                put(arg, params)?;
                p.start_if_due();
            }
            0x20 | 0x24 => put(arg, Status {
                state: p.state as i32, _pad: 0, trigger: p.trigger, time: now(), appl_ptr: p.written, hw_ptr: p.taken,
                delay: p.delay() as i64, avail: p.room(), avail_max: p.room(), overrange: 0, suspended: 0, audio_data: 0,
                audio_time: [0; 2], driver_time: now(), accuracy: 0, _reserved: [0; 20],
            })?,
            0x21 => { p.check()?; put(arg, p.delay() as i64)?; }
            0x22 => p.check()?,
            0x23 => {
                const NEWS: u32 = 1; // look how far the card is
                const TELL_APPL: u32 = 2; // otherwise the program sets it
                const TELL_MIN: u32 = 4;
                // The library makes this call before there is a buffer, too.
                let mut s: Sync = get(arg)?;
                if s.flags & NEWS != 0 { p.check()?; }
                if s.flags & TELL_APPL != 0 { s.appl_ptr = p.written; } else { p.set_written(s.appl_ptr)?; }
                if s.flags & TELL_MIN != 0 { s.avail_min = p.avail_min; } else { p.avail_min = s.avail_min.max(1); }
                (s.state, s.hw_ptr, s.time, s.suspended, s.audio_time) = (p.state as i32, p.taken, now(), 0, [0; 2]);
                put(arg, s)?;
            }
            0x32 => { // where a channel's samples are: in bits, `CHANNELS` of them one after the other
                let [channel, _]: [u32; 2] = get(arg)?;
                if channel >= CHANNELS { return Err(EINVAL.into()); }
                put(arg + 8, 0u64)?;
                put(arg + 16, [channel * 16, FRAME * 8])?;
            }
            0x40 => match p.state {
                State::Open => return Err(EBADFD.into()),
                State::Running | State::Draining => return Err(EBUSY.into()),
                _ => { (p.written, p.taken) = (0, 0); p.state = State::Prepared; }
            },
            0x41 => { p.check()?; p.taken = p.written; } // forget what is in it
            0x42 => match p.state {
                State::Prepared if p.queued() > 0 => p.start(),
                State::Prepared => return Err(EPIPE.into()),
                _ => return Err(EBADFD.into()),
            },
            0x43 => { // stop now
                if p.state == State::Open { return Err(EBADFD.into()); }
                p.stop(State::Setup);
            }
            0x44 => { // stop when everything was played
                match p.state {
                    State::Open => return Err(EBADFD.into()),
                    State::Setup => return Ok(0),
                    State::Prepared if p.queued() == 0 => p.stop(State::Setup),
                    State::Xrun => p.stop(State::Setup),
                    State::Prepared | State::Running | State::Paused => p.stop(State::Draining),
                    State::Draining => {}
                }
                if p.state == State::Draining { return Err(if nonblock { EAGAIN.into() } else { Later::Wait(0) }); }
            }
            0x45 => match (p.state, arg as u32 != 0) {
                (State::Running, true) => p.stop(State::Paused),
                (State::Paused, false) => p.start(),
                _ => return Err(EBADFD.into()),
            },
            0x46 | 0x49 => { // take back, or skip
                p.check()?;
                let frames: u64 = get(arg)?;
                let frames = frames.min(if request & 0xFF == 0x46 { p.queued() } else { p.room() });
                if request & 0xFF == 0x46 { p.written -= frames } else { p.written += frames }
                put(arg, frames)?;
                return Ok(0);
            }
            0x47 => return Err((-38i64).into()), // ENOSYS: it never sleeps
            0x48 => if p.state == State::Running { p.stop(State::Xrun) },
            0x50 => return write(p, nonblock, arg, done),
            _ => return Err(ENOTTY.into()),
        }
    }
    Ok(0)
}

/// `arg` is `struct snd_xferi`: how many were taken, address, how many there are.
unsafe fn write(p: &mut Pcm, nonblock: bool, arg: u64, done: usize) -> Result<i64, Later> {
    let [_, from, frames]: [u64; 3] = unsafe { get(arg)? };
    // More than fits into any buffer is no problem, but it must be a real size.
    if frames > i32::MAX as u64 { return Err(EINVAL.into()); }
    let mut done = done as u64;
    // What was taken before something went wrong counts.
    let finish = |done: u64, error: i64| if done > 0 { unsafe { put(arg, done)?; } Ok(0) } else { Err(Later::Error(error)) };
    while done < frames {
        if let Err(e) = p.check() { return finish(done, e); }
        let now = (frames - done).min(p.room());
        if now == 0 {
            if nonblock || p.state == State::Paused { return finish(done, EAGAIN); }
            // Nothing else would ever make room.
            if p.state == State::Prepared { p.start(); }
            return Err(Later::Wait(done as usize));
        }
        let mut copied = 0;
        while copied < now {
            let (page, start, len) = p.place(p.written + copied, (now - copied) as usize);
            let size = len * FRAME as usize;
            let data = unsafe { bytes(from + (done + copied) * FRAME as u64, size as u64)? };
            pa::frame_bytes(p.pages[page])[start..start + size].copy_from_slice(data);
            copied += len as u64;
        }
        p.written += now;
        done += now;
        p.start_if_due();
    }
    unsafe { put(arg, done)?; }
    Ok(0)
}

/// `struct snd_ctl_card_info`
#[repr(C)]
#[derive(Clone, Copy)]
struct CardInfo {
    card: i32, _pad: i32, id: [u8; 16], driver: [u8; 16], name: [u8; 32], long: [u8; 80], _reserved: [u8; 16],
    mixer: [u8; 80], components: [u8; 128],
}
const _: () = assert!(size_of::<CardInfo>() == 376);

/// A call about the card. It has no knobs: the desktop sets how loud it is.
pub unsafe fn control(request: u32, arg: u64) -> i64 {
    if request >> 8 & 0xFF != b'U' as u32 { return ENOTTY; }
    let answer = || -> Result<(), i64> {
        unsafe {
            match request & 0xFF {
                0x00 => put(arg, 0x2_0008u32),
                0x01 => put(arg, CardInfo {
                    card: 0, _pad: 0, id: text(CARD), driver: text(CARD), name: text(CARD), long: text("OxideOS HD Audio"),
                    _reserved: [0; 16], mixer: text(CARD), components: [0; 128],
                }),
                0x10 => put(arg + 8, [0u32; 2]), // the list of knobs: none
                0x16 => Ok(()), // tell when one is turned
                // The number of the next device after this one
                0x20 | 0x40 => put(arg, -1i32),
                0x30 => { let last: i32 = get(arg)?; put(arg, if last < 0 { 0i32 } else { -1 }) }
                0x31 => {
                    let [device, subdevice, stream]: [u32; 3] = get(arg)?;
                    if device != 0 || stream != 0 { return Err(kobj::ENOENT); }
                    if subdevice >= MAX as u32 { return Err(ENXIO); }
                    put(arg, info(subdevice))
                }
                0x32 => Ok(()), // which subdevice it would like
                0x11..=0x15 | 0x17..=0x1C => Err(kobj::ENOENT),
                _ => Err(ENOTTY),
            }
        }
    };
    answer().err().unwrap_or(0)
}
