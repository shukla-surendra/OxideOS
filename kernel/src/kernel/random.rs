//! Random bytes for programs (`getrandom`), from the processor's own generator.

/// Fill `buf`. False if the processor has no generator (RDRAND) or it fails;
/// there is no other source here that would be safe for cryptography.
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
