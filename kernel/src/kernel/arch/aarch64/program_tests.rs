//! Small programs that show whether running programs works: `make PROGRAM_TESTS=1`.
//! Each is a few instructions, and either passes and exits with the number that
//! is expected, or does something forbidden and must be ended for it.

use alloc::{format, string::String, vec, vec::Vec};
use core::arch::global_asm;

use super::{page_table, serial::SERIAL_PORT};
use super::user_mode::{launch_at, resume_user_context, TaskContext};
use crate::kernel::paging_allocator::{self as pa, PageKind};
use crate::kernel::scheduler::{EXIT_SLEEPING, YIELDED};

const CODE: u64 = 0x40_0000;
const STACK_TOP: u64 = 0x80_0000;
const STACK_PAGES: usize = 2;

/// `(name, expected, code)`. Below 0 is a signal.
macro_rules! programs { ($($name:literal, $expected:literal: $($code:literal)*;)*) => {
    const NAMES: &[(&str, i64)] = &[$(($name, $expected)),*];
    global_asm!(
        ".section .rodata",
        ".arch_extension fp", ".arch_extension simd",
        // The places of the programs first, then they themselves.
        ".balign 8", "test_programs:",
        $(concat!(".quad ", "test_", $name, ", test_", $name, "_end"),)*
        $(concat!(".balign 16\ntest_", $name, ":\n"), $($code,)* concat!("test_", $name, "_end:\n"),)*
        ".arch_extension nosimd", ".arch_extension nofp",
        ".section .text",
        // Never to be run by a program, even if it knows the address.
        "test_kernel_code:", "mov x0, #77", "mov x8, #60", "svc #1",
    );
} }
unsafe extern "C" { static test_programs: [[u64; 2]; NAMES.len()]; fn test_kernel_code(); }

programs! {
    "hello", 42:
        "mov x0, #1\n adr x1, 2f\n mov x2, #28\n mov x8, #1\n svc #1"
        "cmp x0, #28\n mov x0, #42\n cinc x0, x0, ne\n mov x8, #60\n svc #1"
        "2: .ascii \"Hello from a program on ARM\\n\"";

    // A new program finds nothing in its registers. Runs before and after the next.
    "fresh", 0:
        "mrs x9, tpidr_el0\n orr x0, x0, x9"
        ".irp n, 1,2,3,4,5,6,7,8,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30"
        "orr x0, x0, x\\n\n .endr"
        ".irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31"
        "umov x9, v\\n\\().d[0]\n orr x0, x0, x9\n umov x9, v\\n\\().d[1]\n orr x0, x0, x9\n .endr"
        "cmp x0, #0\n cset x0, ne\n mov x8, #60\n svc #1";

    // 50 ms of timer interrupts and system calls leave all registers alone.
    "registers", 0:
        ".irp n, 2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30"
        "mov x\\n, #(0x1100 + \\n)\n .endr"
        ".irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31"
        "movi v\\n\\().16b, #(\\n + 1)\n .endr"
        "msr tpidr_el0, x30\n mrs x0, cntfrq_el0\n mov x1, #20\n udiv x0, x0, x1\n mrs x1, cntvct_el0\n add x1, x1, x0"
        "2: mov x8, #39\n svc #1\n mrs x0, cntvct_el0\n cmp x0, x1\n b.lo 2b"
        "mov x0, #0\n mrs x1, tpidr_el0\n cmp x1, x30\n cinc x0, x0, ne"
        ".irp n, 2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30"
        "mov x1, #(0x1100 + \\n)\n cmp x\\n, x1\n cinc x0, x0, ne\n .endr"
        ".irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31"
        "umov w1, v\\n\\().b[0]\n cmp w1, #(\\n + 1)\n cinc x0, x0, ne"
        "umov w1, v\\n\\().b[15]\n cmp w1, #(\\n + 1)\n cinc x0, x0, ne\n .endr"
        "mov x8, #60\n svc #1";
    "fresh_again", 0:
        "mrs x9, tpidr_el0\n orr x0, x9, x30"
        "umov x9, v31.d[1]\n orr x0, x0, x9\n cmp x0, #0\n cset x0, ne\n mov x8, #60\n svc #1";

    // Calls with bad pointers or numbers fail, and the program goes on.
    "bad_calls", 0:
        "mov x20, #0"
        "mov x0, #1\n movn x1, #0x7fff, lsl #16\n mov x2, #8\n mov x8, #1\n svc #1\n cmn x0, #14\n cinc x20, x20, ne"
        "mov x0, #1\n mov x1, sp\n sub x1, x1, #8\n mov x2, #64\n mov x8, #1\n svc #1\n cmn x0, #14\n cinc x20, x20, ne"
        "mov x0, #1\n mov x1, sp\n mov x2, #-1\n mov x8, #1\n svc #1\n cmn x0, #14\n cinc x20, x20, ne"
        "mov x8, #999\n svc #1\n cmn x0, #38\n cinc x20, x20, ne"
        "mov x8, #64\n svc #0\n cmn x0, #38\n cinc x20, x20, ne"
        "mov x0, x20\n mov x8, #60\n svc #1";
    "other_svc", -4: "svc #7\n mov x0, #0\n mov x8, #60\n svc #1";

    // Memory that is not the program's.
    "read_kernel", -11: "movn x0, #0x7fff, lsl #16\n ldrb w0, [x0]\n mov x8, #60\n svc #1";
    "read_direct", -11: "mov x0, #0x40000000\n movk x0, #0xffff, lsl #48\n ldrb w0, [x0]\n mov x8, #60\n svc #1";
    "read_null", -11: "mov x0, #0\n ldrb w0, [x0]\n mov x8, #60\n svc #1";
    "write_code", -11: "adr x0, .\n str x0, [x0]\n mov x0, #0\n mov x8, #60\n svc #1";
    "run_stack", -11: "sub x0, sp, #16\n br x0";
    "run_kernel", -11: "br x0";
    "deep_stack", -11: "2: str x0, [sp, #-16]!\n b 2b";

    // Instructions that are not for programs, or no instructions.
    "undefined", -4: "udf #0";
    "read_system", -4: "mrs x0, ttbr1_el1\n mov x0, #0\n mov x8, #60\n svc #1";
    "mask_irqs", -4: "msr daifset, #2\n mov x0, #0\n mov x8, #60\n svc #1";
    "breakpoint", -5: "brk #1";
    "bad_sp", -7: "sub sp, sp, #8\n ldr x0, [sp]\n mov x8, #60\n svc #1";
    "bad_pc", -7: "adr x0, .\n add x0, x0, #2\n br x0";

    // Gives way 100 times. Its number is in x0; what it keeps must stay its own.
    "turns", 0:
        "mov x19, x0\n str x19, [sp, #-16]!\n mov x20, #100"
        "2: mov x8, #24\n svc #1\n cbnz x0, 3f\n ldr x1, [sp]\n cmp x1, x19\n b.ne 3f\n subs x20, x20, #1\n b.ne 2b"
        "mov x0, x19\n mov x8, #60\n svc #1"
        "3: mov x0, #99\n mov x8, #60\n svc #1";
}

/// The memory of a program: its code, which it can't write, and a stack.
unsafe fn load(code: &[u8]) -> Result<u64, &'static str> {
    unsafe {
        let root = pa::create_user_page_table().ok_or("no page table")?;
        let frame = pa::alloc_frame().ok_or("no memory")?;
        pa::frame_bytes(frame)[..code.len()].copy_from_slice(code);
        page_table::code_written(frame + page_table::DIRECT_MAP, code.len() as u64);
        if !pa::map_page(root, CODE, frame, PageKind::CopyOnWrite, true) { return Err("no memory"); }
        pa::map_user_region_in(root, STACK_TOP - STACK_PAGES as u64 * 4096, STACK_PAGES, true, false)?;
        Ok(root)
    }
}

fn code(name: &str) -> &'static [u8] {
    let i = NAMES.iter().position(|n| n.0 == name).expect("no such program");
    unsafe {
        let [start, end] = test_programs[i];
        core::slice::from_raw_parts(start as *const u8, (end - start) as usize)
    }
}

unsafe fn run_one(name: &str) -> Result<i64, &'static str> {
    unsafe {
        let root = load(code(name))?;
        let begin = TaskContext { pc: CODE, sp: STACK_TOP, ..TaskContext::zeroed() };
        let result = match name {
            "run_kernel" => {
                let mut ctx = begin;
                ctx.x[0] = test_kernel_code as *const () as u64;
                resume_user_context(&ctx, root)
            }
            // As if it asked to go on as the kernel, without interrupts.
            "read_system" => resume_user_context(&TaskContext { pstate: 0x3C5, ..begin }, root),
            _ => launch_at(CODE, STACK_TOP, root),
        };
        pa::free_user_page_table(root);
        Ok(result)
    }
}

/// Several programs in turns, at the same addresses. Each returns its number.
unsafe fn turns() -> Result<i64, &'static str> {
    let mut running = Vec::new();
    unsafe {
        for n in 1..=5 {
            let mut ctx = TaskContext { pc: CODE, sp: STACK_TOP, ..TaskContext::zeroed() };
            ctx.x[0] = n;
            running.push((n, load(code("turns"))?, ctx));
        }
        let mut wrong = 0;
        while !running.is_empty() {
            running.retain_mut(|(n, root, ctx)| {
                let result = resume_user_context(ctx, *root);
                if result == EXIT_SLEEPING {
                    if let Some(next) = (*(&raw mut YIELDED)).take() { *ctx = next; return true; }
                }
                if result != *n as i64 { wrong += 1; }
                pa::free_user_page_table(*root);
                false
            });
        }
        Ok(wrong)
    }
}

/// One of the CPUs that we let QEMU emulate: Cortex-A72 or A76.
fn emulated() -> bool {
    let id: u64;
    unsafe { core::arch::asm!("mrs {}, midr_el1", out(reg) id, options(nomem, nostack)); }
    matches!(id >> 4 & 0xFFF, 0xD08 | 0xD0B)
}

/// Run them all. Returns the outcome in words, and whether it is a bad one.
pub unsafe fn run() -> (String, bool) {
    let mut failed = vec![];
    for &(name, expected) in NAMES {
        let before = pa::frame_stats().0;
        let result = unsafe { if name == "turns" { turns() } else { run_one(name) } };
        let after = pa::frame_stats().0;
        // QEMU does not emulate this one check of a CPU.
        let good = (result == Ok(expected) || name == "bad_sp" && emulated() && result == Ok(0)) && before == after;
        unsafe {
            SERIAL_PORT.write_fmt(format_args!("{} program {name}: {result:?}, expected {expected}; {} pages lost\n",
                if good { "✓" } else { "✗" }, after as i64 - before as i64));
        }
        if !good { failed.push(name); }
    }
    let text = if failed.is_empty() { format!("All {} behave as they should", NAMES.len()) }
               else { format!("{} of {} fail: {}", failed.len(), NAMES.len(), failed.join(", ")) };
    unsafe { SERIAL_PORT.write_fmt(format_args!("Test programs: {text}\n")); }
    (text, !failed.is_empty())
}
