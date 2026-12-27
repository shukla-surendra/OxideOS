//! Random bytes for programs (`getrandom`).
//!
//! x86-64: the processor's own generator (RDRAND). ARM: its generator (RNDR), which
//! few have, and otherwise the time that work takes, which is never quite the same.

/// Fill `buf`. False if the processor has no generator (RDRAND) or it fails;
/// there is no other source here that would be safe for cryptography.
#[cfg(target_arch = "x86_64")]
pub fn fill(buf: &mut [u8]) -> bool {
    if core::arch::x86_64::__cpuid(1).ecx & (1 << 30) == 0 { return false; }
    for chunk in buf.chunks_mut(8) {
        let mut word = 0u64;
        // One failure only means the generator is busy.
        let ok = (0..100).any(|_| {
            let (value, good): (u64, u8);
            unsafe { core::arch::asm!("rdrand {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) good) };
            word = value;
            good != 0
        });
        if !ok { return false; }
        chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
    }
    true
}

#[cfg(target_arch = "aarch64")]
pub use pool::fill;

#[cfg(target_arch = "aarch64")]
mod pool {
    use core::arch::asm;
    use crate::kernel::arch::cpu;

    /// A sponge over ChaCha20's permutation. What comes in and goes out touches only
    /// the first half of the state, so nobody can tell the rest from what they got.
    struct Pool { state: [u32; 16], ready: Option<bool> }
    static mut POOL: Pool = Pool { state: [0; 16], ready: None };

    /// How often the time of some work is taken before the first use. Even if only one
    /// in sixteen is worth a bit, that is 256 bits.
    const SAMPLES: usize = 4096;

    fn counter() -> u64 {
        let t: u64;
        unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) t, options(nomem, nostack, preserves_flags)); }
        t
    }

    /// The processor's generator, if it has one.
    fn from_cpu() -> Option<u64> {
        let features: u64;
        unsafe { asm!("mrs {}, id_aa64isar0_el1", out(reg) features, options(nomem, nostack, preserves_flags)); }
        if features >> 60 == 0 { return None; }
        let (value, good): (u64, u64);
        // RNDR
        unsafe { asm!("mrs {}, s3_3_c2_c4_0", "cset {}, ne", out(reg) value, out(reg) good, options(nomem, nostack)); }
        (good != 0).then_some(value)
    }

    impl Pool {
        fn mix(&mut self) {
            let before = self.state;
            let s = &mut self.state;
            for round in 0..20 {
                for n in 0..4 {
                    let d = if round % 2 == 0 { 0 } else { 1 };
                    let [a, b, c, e] = [n, 4 + (n + d) % 4, 8 + (n + 2 * d) % 4, 12 + (n + 3 * d) % 4];
                    s[a] = s[a].wrapping_add(s[b]); s[e] = (s[e] ^ s[a]).rotate_left(16);
                    s[c] = s[c].wrapping_add(s[e]); s[b] = (s[b] ^ s[c]).rotate_left(12);
                    s[a] = s[a].wrapping_add(s[b]); s[e] = (s[e] ^ s[a]).rotate_left(8);
                    s[c] = s[c].wrapping_add(s[e]); s[b] = (s[b] ^ s[c]).rotate_left(7);
                }
            }
            // Not to be run backwards.
            for n in 8..16 { s[n] ^= before[n]; }
        }

        fn absorb(&mut self, value: u64) {
            self.state[0] ^= value as u32;
            self.state[1] ^= (value >> 32) as u32;
            self.mix();
        }

        /// Fill it with noise. False if there seems to be none.
        fn start(&mut self) -> bool {
            let from_cpu = (0..8).filter_map(|_| from_cpu()).map(|v| self.absorb(v)).count();
            // The work: memory in an order that depends on what was found so far.
            let mut memory = [0u32; 1024];
            let (mut last, mut changes) = (0, 0);
            for _ in 0..SAMPLES {
                let begin = counter();
                for n in 0..64 {
                    let at = (self.state[8 + n % 8] as usize).wrapping_add(n * 67) % memory.len();
                    unsafe { (&raw mut memory[at]).write_volatile((&raw const memory[at]).read_volatile().wrapping_mul(5).wrapping_add(n as u32)); }
                }
                self.mix();
                let time = counter() - begin;
                changes += (time != last) as usize;
                last = time;
                self.absorb(time << 32 ^ counter());
            }
            from_cpu == 8 || changes > SAMPLES / 8
        }

        fn give(&mut self, buf: &mut [u8]) -> bool {
            if self.ready.is_none() {
                let good = self.start();
                self.ready = Some(good);
                if !good { unsafe { crate::kernel::serial::SERIAL_PORT.write_str("random: no source of noise\n"); } }
            }
            if self.ready == Some(false) { return false; }
            self.absorb(from_cpu().unwrap_or(0) ^ counter());
            for part in buf.chunks_mut(32) {
                for (to, word) in part.chunks_mut(4).zip(self.state) { to.copy_from_slice(&word.to_le_bytes()[..to.len()]); }
                self.mix();
            }
            self.state[..8].fill(0); // what was given out is not known here any more
            self.mix();
            true
        }
    }

    /// Fill `buf`. False if this machine has nothing that would be safe for
    /// cryptography.
    pub fn fill(buf: &mut [u8]) -> bool {
        let enabled = cpu::irq_save();
        let done = unsafe { (*(&raw mut POOL)).give(buf) };
        cpu::irq_restore(enabled);
        done
    }
}
