//! What `smp` needs from this processor: telling cores apart, waking them, starting them.
//!
//! In the kernel the register GS points to the core's own data. A program has a GS of its
//! own, so the way in and the way out exchange the two (`swapgs`).

use core::arch::asm;
use limine::mp::Cpu;

use super::{apic, fpu, gdt, idt, page_table};
use crate::kernel::smp::{self, Core};
use crate::kernel::syscall_handler;

const GS_BASE: u32 = 0xC000_0101;
const STACK_SIZE: usize = 128 * 1024;

#[inline(always)]
pub fn this() -> *mut Core {
    let core;
    unsafe { asm!("mov {}, gs:[0]", out(reg) core, options(nostack, preserves_flags, readonly)); }
    core
}

pub unsafe fn set_this(core: *mut Core) {
    let at = core as u64;
    unsafe { asm!("wrmsr", in("ecx") GS_BASE, in("eax") at as u32, in("edx") (at >> 32) as u32, options(nostack, preserves_flags)); }
}

/// The kernel's own page table, which has nothing of any program.
pub fn no_program() -> u64 { page_table::kernel_table() }

/// Let interrupts come until there was one. They are masked before and after.
pub fn rest() { unsafe { asm!("sti", "hlt", "cli", options(nostack)); } }

pub unsafe fn interrupt(core: &Core) { unsafe { apic::interrupt(core.address as u32) } }

/// CR0, CR4 and how memory is cached (PAT), as the first core has them.
static mut CONTROL: [u64; 3] = [0; 3];
const PAT: u32 = 0x277;

pub unsafe fn prepare() -> bool {
    unsafe {
        let (cr0, cr4): (u64, u64);
        let (lo, hi): (u32, u32);
        asm!("mov {}, cr0", "mov {}, cr4", out(reg) cr0, out(reg) cr4, options(nostack, preserves_flags));
        asm!("rdmsr", in("ecx") PAT, out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
        CONTROL = [cr0, cr4, (hi as u64) << 32 | lo as u64];
        apic::prepare()
    }
}

unsafe fn be_like_the_first() {
    unsafe {
        let [cr0, cr4, pat] = CONTROL;
        asm!("mov cr0, {}", "mov cr4, {}", in(reg) cr0, in(reg) cr4, options(nostack, preserves_flags));
        asm!("wrmsr", in("ecx") PAT, in("eax") pat as u32, in("edx") (pat >> 32) as u32, options(nostack, preserves_flags));
        page_table::switch(page_table::kernel_table());
    }
}

pub fn is_this(cpu: &Cpu) -> bool { apic::id() == cpu.lapic_id }

pub unsafe fn set_up(core: &mut Core, cpu: &Cpu) {
    core.address = cpu.lapic_id as u64;
    core.kernel_sp = unsafe { syscall_handler::guard_stack(new_stack()) };
}

fn new_stack() -> &'static mut [u8] {
    let words = alloc::vec![0u128; STACK_SIZE / 16].leak();
    unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr() as *mut u8, STACK_SIZE) }
}

pub const START: unsafe extern "C" fn(&Cpu) -> ! = start;

/// On the stack that the boot loader gave this core, as large as the first one's.
unsafe extern "C" fn start(cpu: &Cpu) -> ! {
    unsafe {
        asm!("cli", options(nostack));
        set_this(cpu.extra.load(core::sync::atomic::Ordering::Acquire) as *mut Core);
        smp::work(|core| {
            gdt::init_core(core.id, new_stack().as_ptr_range().end as u64);
            set_this(&raw const *core as *mut Core); // loading GS cleared it
            idt::load();
            page_table::allow_no_execute();
            syscall_handler::init_core();
            be_like_the_first();
            fpu::init();
            apic::init_core();
        })
    }
}
