//! Sound: the card (`hda.rs`), and mixing what programs play into one stream.
//!
//! Programs play through ALSA's devices (`ipc/pcm.rs`). The timer interrupt calls
//! `tick`, which takes from each what is due and writes it into the card's ring, `LEAD`
//! ahead of the place being played. That much time may pass between two ticks, when the
//! kernel is busy with something long, before there is a gap.
//!
//! Everything is 48 kHz, 16 bits, stereo. Programs convert; ALSA's library does it for
//! those that can't.

pub mod hda;

use core::sync::atomic::{AtomicU32, Ordering};

use crate::kernel::{arch::cpu, ipc::pcm};
use hda::{Hda, RING_FRAMES};

pub const RATE: u64 = 48_000;
const LEAD: u64 = 4800;
/// Go on this long with silence before the card is stopped.
const LINGER: u64 = RATE;

struct Output {
    card:    Hda,
    running: bool,
    /// Where the card was at the last look.
    last:    usize,
    /// Frames since the start: played, and written into the ring.
    played:  u64,
    written: u64,
    /// `written` when a program last had something to play.
    busy:    u64,
}

static mut OUTPUT: Option<Output> = None;

/// How loud everything is, in 1/65536.
static LEVEL: AtomicU32 = AtomicU32::new(65536);

fn output() -> Option<&'static mut Output> { unsafe { (*(&raw mut OUTPUT)).as_mut() } }

pub unsafe fn init() {
    if let Some(card) = unsafe { Hda::find() } {
        unsafe { OUTPUT = Some(Output { card, running: false, last: 0, played: 0, written: 0, busy: 0 }); }
    }
}

/// How often sound broke off: a program was late, or the kernel.
static GAPS: AtomicU32 = AtomicU32::new(0);
pub fn count_gap() { GAPS.fetch_add(1, Ordering::Relaxed); }
#[allow(dead_code)] // the headless build does not show it
pub fn gaps() -> u32 { GAPS.load(Ordering::Relaxed) }

pub fn is_present() -> bool { output().is_some() }

/// 0 to 100. Ears hear steps of the same factor as equal, which a square comes close to.
#[allow(dead_code)] // the headless build has no slider
pub fn set_volume(percent: u32) {
    let p = percent.min(100);
    LEVEL.store(65536 * p * p / 10_000, Ordering::Relaxed);
}

impl Output {
    /// See how far the card has got.
    fn look(&mut self) {
        if !self.running { return; }
        let at = self.card.position();
        self.played += ((at + RING_FRAMES - self.last) % RING_FRAMES) as u64;
        self.last = at;
    }

    fn tick(&mut self) {
        let wanted = pcm::any_running();
        if !self.running && !wanted { return; }
        self.look();
        // Too late: what is in the ring has been played already.
        if self.running && self.written < self.played { count_gap(); }
        self.written = self.written.max(self.played);
        if wanted { self.busy = self.written; }

        let level = LEVEL.load(Ordering::Relaxed) as i64;
        let mut mixed = [0i32; 512];
        while self.written < self.played + LEAD {
            let frames = ((self.played + LEAD - self.written) as usize).min(mixed.len() / 2);
            let part = &mut mixed[..frames * 2];
            part.fill(0);
            pcm::mix(part);
            for (i, f) in part.chunks_exact(2).enumerate() {
                let out = |v: i32| (v as i64 * level >> 16).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                self.card.put((self.written as usize).wrapping_add(i), out(f[0]), out(f[1]));
            }
            self.written += frames as u64;
        }
        if !self.running {
            self.card.run(true);
            self.running = true;
        } else if self.played > self.busy + LEAD + LINGER {
            self.card.run(false);
            self.running = false;
            // It goes on from there. The next one must not hear what is still in the ring.
            self.look_stopped();
        }
    }

    fn look_stopped(&mut self) {
        let at = self.card.position();
        self.played += ((at + RING_FRAMES - self.last) % RING_FRAMES) as u64;
        self.last = at;
        self.written = self.played;
    }
}

/// From the timer interrupt, a hundred times a second.
pub fn tick() {
    if let Some(o) = output() { o.tick(); }
}

/// Frames that were taken from programs and not heard yet.
pub fn latency() -> u64 {
    let on = cpu::irq_save();
    let frames = output().map_or(0, |o| { o.look(); o.written.saturating_sub(o.played) });
    cpu::irq_restore(on);
    frames
}
