//! How a program and the sound device agree on formats and sizes: `struct
//! snd_pcm_hw_params` of Linux's <sound/asound.h>.
//!
//! The program says for each property which values it would take, as a set of flags or
//! an interval. The device takes away what it can't do, and what doesn't go together:
//! a buffer has so many periods, and at a fixed rate a length in frames is a length in
//! time. That is repeated until nothing changes any more.
//!
//! The device does one format only, so everything about a frame is fixed.

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
pub const FRAME: u32 = 4; // bytes
/// In frames.
pub const PERIOD: (u32, u32) = (256, 8192);
pub const PERIODS: (u32, u32) = (2, 32);
pub const BUFFER: (u32, u32) = (512, 32768);

// Sets of flags, by number
const ACCESS: usize = 0;
const FORMAT: usize = 1;
const SUBFORMAT: usize = 2;
/// Interleaved: mapped, or with calls.
const ACCESSES: u32 = 1 << 0 | 1 << 3;
/// 16 bits, signed, the low byte first.
const FORMATS: u32 = 1 << 2;

// Intervals; their numbers begin at 8.
const SAMPLE_BITS: usize = 0;
const FRAME_BITS: usize = 1;
const CHANNEL_COUNT: usize = 2;
const RATE_HZ: usize = 3;
const PERIOD_TIME: usize = 4; // microseconds
const PERIOD_SIZE: usize = 5; // frames
const PERIOD_BYTES: usize = 6;
const PERIOD_COUNT: usize = 7;
const BUFFER_TIME: usize = 8;
const BUFFER_SIZE: usize = 9;
const BUFFER_BYTES: usize = 10;

/// It can be mapped, also the way `write` fills it; interleaved; pause.
const INFO: u32 = 0x1 | 0x2 | 0x100 | 0x8_0000;

/// From `min` to `max`, without the ends that are open.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Interval { pub min: u32, pub max: u32, flags: u32 }

const OPEN_MIN: u32 = 1;
const OPEN_MAX: u32 = 2;
const INTEGER: u32 = 4;

impl Interval {
    pub const fn new(min: u32, max: u32) -> Self { Self { min, max, flags: INTEGER } }

    /// Leave what is in `o`, too. False if that is nothing.
    fn limit(&mut self, o: Interval) -> bool {
        if o.min > self.min { self.min = o.min; self.flags = self.flags & !OPEN_MIN | o.flags & OPEN_MIN; }
        else if o.min == self.min { self.flags |= o.flags & OPEN_MIN; }
        if o.max < self.max { self.max = o.max; self.flags = self.flags & !OPEN_MAX | o.flags & OPEN_MAX; }
        else if o.max == self.max { self.flags |= o.flags & OPEN_MAX; }
        self.flags |= o.flags & INTEGER;
        if self.flags & INTEGER != 0 {
            // Whole numbers only: there is no need for open ends.
            if self.flags & OPEN_MIN != 0 { self.min = self.min.saturating_add(1); }
            if self.flags & OPEN_MAX != 0 { self.max = self.max.saturating_sub(1); }
            self.flags &= !(OPEN_MIN | OPEN_MAX);
        }
        self.min < self.max || self.min == self.max && self.flags & (OPEN_MIN | OPEN_MAX) == 0
    }

    /// Smallest and largest value of `a` times `by.0`, over `by.1`. Ends that don't come
    /// out even lie between two whole numbers, which is said with an open end.
    fn made(low: (u64, u64), high: (u64, u64), open: u32) -> Self {
        let whole = |v: u64| v.min(u32::MAX as u64) as u32;
        let min = low.0 / low.1.max(1);
        let max = if high.1 == 0 { u32::MAX as u64 } else { high.0.div_ceil(high.1) };
        let mut flags = open;
        if low.0 % low.1.max(1) != 0 { flags |= OPEN_MIN; }
        if high.1 != 0 && high.0 % high.1 != 0 { flags |= OPEN_MAX; }
        Self { min: whole(min), max: whole(max), flags }
    }

    fn scaled(self, times: u64, over: u64) -> Self {
        Self::made((self.min as u64 * times, over), (self.max as u64 * times, over), self.flags & (OPEN_MIN | OPEN_MAX))
    }

    fn times(self, o: Self) -> Self {
        Self::made((self.min as u64 * o.min as u64, 1), (self.max as u64 * o.max as u64, 1), (self.flags | o.flags) & (OPEN_MIN | OPEN_MAX))
    }

    fn over(self, o: Self) -> Self {
        let open_min = (self.flags & OPEN_MIN != 0 || o.flags & OPEN_MAX != 0) as u32 * OPEN_MIN;
        let open_max = (self.flags & OPEN_MAX != 0 || o.flags & OPEN_MIN != 0) as u32 * OPEN_MAX;
        Self::made((self.min as u64, o.max as u64), (self.max as u64, o.min as u64), open_min | open_max)
    }
}

/// `struct snd_pcm_hw_params`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HwParams {
    flags:     u32,
    masks:     [[u32; 8]; 3],
    _masks:    [[u32; 8]; 5],
    intervals: [Interval; 12],
    _intervals: [Interval; 9],
    /// Which were asked about, and which changed.
    asked:     u32,
    changed:   u32,
    info:      u32,
    msbits:    u32,
    rate_num:  u32,
    rate_den:  u32,
    fifo_size: u64,
    _reserved: [u8; 64],
}
const _: () = assert!(size_of::<HwParams>() == 608);

impl HwParams {
    /// Everything the program would take that the device can do. `Err`: nothing.
    pub fn refine(&mut self) -> Result<(), ()> {
        let before = (self.masks, self.intervals);
        for (n, can) in [(ACCESS, ACCESSES), (FORMAT, FORMATS), (SUBFORMAT, 1)] {
            self.masks[n][0] &= can;
            self.masks[n][1..].fill(0);
            if self.masks[n][0] == 0 { return Err(()); }
        }
        let fixed = |v| Interval::new(v, v);
        let bytes = |(a, b): (u32, u32)| Interval::new(a * FRAME, b * FRAME);
        for (n, can) in [
            (SAMPLE_BITS, fixed(16)), (FRAME_BITS, fixed(FRAME * 8)), (CHANNEL_COUNT, fixed(CHANNELS)), (RATE_HZ, fixed(RATE)),
            (PERIOD_SIZE, Interval::new(PERIOD.0, PERIOD.1)), (PERIOD_BYTES, bytes(PERIOD)), (PERIOD_COUNT, Interval::new(PERIODS.0, PERIODS.1)),
            (BUFFER_SIZE, Interval::new(BUFFER.0, BUFFER.1)), (BUFFER_BYTES, bytes(BUFFER)),
        ] { self.limit(n, can)?; }

        const SECOND: u64 = 1_000_000;
        loop {
            let last = self.intervals;
            for (size, bytes, time) in [(PERIOD_SIZE, PERIOD_BYTES, PERIOD_TIME), (BUFFER_SIZE, BUFFER_BYTES, BUFFER_TIME)] {
                self.limit(size, self.intervals[bytes].scaled(1, FRAME as u64))?;
                self.limit(size, self.intervals[time].scaled(RATE as u64, SECOND))?;
                self.limit(bytes, self.intervals[size].scaled(FRAME as u64, 1))?;
                self.limit(time, self.intervals[size].scaled(SECOND, RATE as u64))?;
            }
            let [period, count, buffer] = [PERIOD_SIZE, PERIOD_COUNT, BUFFER_SIZE].map(|n| self.intervals[n]);
            self.limit(PERIOD_COUNT, buffer.over(period))?;
            self.limit(PERIOD_SIZE, buffer.over(count))?;
            self.limit(BUFFER_SIZE, period.times(count))?;
            if self.intervals == last { break; }
        }

        self.changed = 0;
        for n in 0..3 { if self.masks[n] != before.0[n] { self.changed |= 1 << n; } }
        for n in 0..12 { if self.intervals[n] != before.1[n] { self.changed |= 1 << (n + 8); } }
        self.asked = 0;
        self.info = INFO;
        self.msbits = 16;
        (self.rate_num, self.rate_den, self.fifo_size) = (RATE, 1, 0);
        Ok(())
    }

    fn limit(&mut self, n: usize, to: Interval) -> Result<(), ()> {
        if self.intervals[n].limit(to) { Ok(()) } else { Err(()) }
    }

    /// Settle on one value for each, and return the sizes of a period and of the buffer:
    /// short periods, and as many as there may be.
    pub fn choose(&mut self) -> Result<(u32, u32), ()> {
        self.refine()?;
        let access = &mut self.masks[ACCESS][0];
        *access &= access.wrapping_neg();
        self.pick(PERIOD_SIZE, false)?;
        self.pick(BUFFER_SIZE, true)?;
        Ok((self.intervals[PERIOD_SIZE].min, self.intervals[BUFFER_SIZE].min))
    }

    /// Take the smallest value, or the largest, that everything else goes together with.
    fn pick(&mut self, n: usize, largest: bool) -> Result<(), ()> {
        loop {
            let i = self.intervals[n];
            let v = if largest { i.max } else { i.min };
            let mut attempt = *self;
            attempt.intervals[n] = Interval::new(v, v);
            if attempt.refine().is_ok() { *self = attempt; return Ok(()); }
            if i.min == i.max { return Err(()); }
            // Not this one
            if largest { self.intervals[n].max -= 1 } else { self.intervals[n].min += 1 }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As `snd_pcm_hw_params_any` in alsa-lib.
    fn any() -> HwParams {
        let all = Interval { min: 0, max: u32::MAX, flags: 0 };
        HwParams {
            flags: 0, masks: [[!0; 8]; 3], _masks: [[0; 8]; 5], intervals: [all; 12], _intervals: [all; 9],
            asked: !0, changed: 0, info: !0, msbits: 0, rate_num: 0, rate_den: 0, fifo_size: 0, _reserved: [0; 64],
        }
    }

    #[test]
    fn anything_becomes_what_the_device_can_do() {
        let mut p = any();
        p.refine().unwrap();
        assert_eq!(p.intervals[RATE_HZ], Interval::new(48000, 48000));
        assert_eq!((p.intervals[PERIOD_SIZE].min, p.intervals[PERIOD_SIZE].max), PERIOD);
        assert_eq!((p.intervals[BUFFER_SIZE].min, p.intervals[BUFFER_SIZE].max), BUFFER);
        // 256 frames are 5333.3 microseconds
        assert_eq!((p.intervals[PERIOD_TIME].min, p.intervals[PERIOD_TIME].flags & OPEN_MIN), (5333, OPEN_MIN));
        assert_eq!(p.masks[ACCESS][0], ACCESSES);
        let again = p;
        p.refine().unwrap();
        assert!(p.intervals == again.intervals && p.changed == 0);
    }

    #[test]
    fn choices_fit_together() {
        let mut p = any();
        p.intervals[BUFFER_TIME] = Interval { min: 0, max: 100_000, flags: 0 };
        let (period, buffer) = p.choose().unwrap();
        assert!(period >= PERIOD.0 && buffer <= 4800 && buffer % period == 0, "{period} {buffer}");
        assert_eq!(p.intervals[PERIOD_COUNT].min * period, buffer);
        assert_eq!(p.masks[ACCESS][0], 1);

        for (want_period, want_buffer) in [(480, 1920), (1024, 4096), (441, 882), (8192, 32768)] {
            let mut p = any();
            p.intervals[PERIOD_SIZE] = Interval::new(want_period, want_period);
            p.intervals[BUFFER_SIZE] = Interval::new(want_buffer, want_buffer);
            assert_eq!(p.choose(), Ok((want_period, want_buffer)));
        }
    }

    #[test]
    fn what_does_not_exist_is_refused() {
        let mut p = any();
        p.intervals[RATE_HZ] = Interval::new(44100, 44100);
        assert!(p.refine().is_err());
        let mut p = any();
        p.masks[FORMAT] = [1 << 14, 0, 0, 0, 0, 0, 0, 0]; // floating point
        assert!(p.refine().is_err());
        let mut p = any();
        p.intervals[PERIOD_SIZE] = Interval::new(1000, 1000);
        p.intervals[BUFFER_SIZE] = Interval::new(2500, 2500);
        assert!(p.choose().is_err());
    }
}
