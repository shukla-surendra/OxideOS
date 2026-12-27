//! Small programs that show whether running programs works: `make PROGRAM_TESTS=1`.
//! Each is a few instructions, and either passes and exits with the number that
//! is expected, or does something forbidden and must be ended for it. They run as
//! all programs do: the scheduler starts them and gives them their turns.

use alloc::{format, string::String, vec, vec::Vec};
use core::arch::global_asm;

use super::{page_table, serial::SERIAL_PORT, user_mode::TaskContext};
use crate::kernel::arch::cpu;
use crate::kernel::fs::rootfs;
use crate::kernel::paging_allocator::{self as pa, PageKind};
use crate::kernel::scheduler::{self, Pid, SCHED, SIGKILL};
use crate::kernel::timer::get_ticks;

const CODE: u64 = 0x40_0000;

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
        "mov x0, #1\n movn x1, #0x7fff, lsl #16\n mov x2, #8\n mov x8, #1\n svc #1\n cmp x0, #0\n cinc x20, x20, ge"
        "mov x0, #1\n mov x1, sp\n mov x2, #0x100000\n mov x8, #1\n svc #1\n cmp x0, #0\n cinc x20, x20, ge"
        "mov x0, #1\n mov x1, sp\n mov x2, #-1\n mov x8, #1\n svc #1\n cmp x0, #0\n cinc x20, x20, ge"
        "mov x8, #999\n svc #1\n cmp x0, #0\n cinc x20, x20, ge"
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

    // The kernel writes to the program's code for it, which it may not.
    "read_into_code", -11: "adr x0, .\n add x1, sp, #-16\n mov x8, #22\n svc #1\n mov x0, #0\n mov x8, #60\n svc #1";

    // From here on several run at a time; x0 is the number of each, from 1.
    // Gives way 100 times. What it keeps must stay its own.
    "turns", 0:
        "mov x19, x0\n str x19, [sp, #-16]!\n mov x20, #100"
        "2: mov x8, #24\n svc #1\n cbnz x0, 3f\n ldr x1, [sp]\n cmp x1, x19\n b.ne 3f\n subs x20, x20, #1\n b.ne 2b"
        "mov x0, #0\n mov x8, #60\n svc #1"
        "3: mov x0, #99\n mov x8, #60\n svc #1";

    // Never gives way: 300 ms of looking at registers that all the others have
    // other values in.
    "busy", 0:
        "mov x19, x0"
        ".irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31"
        "add x1, x19, #(\\n * 16)\n dup v\\n\\().2d, x1\n .endr"
        "lsl x20, x19, #32\n msr tpidr_el0, x20\n and x22, x19, #3\n lsl x22, x22, #22\n msr fpcr, x22"
        "mrs x0, cntfrq_el0\n mov x1, #3\n mul x0, x0, x1\n mov x1, #10\n udiv x0, x0, x1\n mrs x21, cntvct_el0\n add x21, x21, x0"
        "2:"
        ".irp n, 0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31"
        "add x2, x19, #(\\n * 16)\n umov x1, v\\n\\().d[0]\n cmp x1, x2\n b.ne 3f\n umov x1, v\\n\\().d[1]\n cmp x1, x2\n b.ne 3f\n .endr"
        "mrs x1, tpidr_el0\n cmp x1, x20\n b.ne 3f\n mrs x1, fpcr\n cmp x1, x22\n b.ne 3f"
        "mrs x0, cntvct_el0\n cmp x0, x21\n b.lo 2b"
        "mov x0, #0\n mov x8, #60\n svc #1"
        "3: mov x0, #1\n mov x8, #60\n svc #1";
    // Has to be ended from outside.
    "forever", 137: "b .";

    // System calls that need more than an answer.
    "sleep", 0:
        "mov x1, #0xF080\n movk x1, #0x2FA, lsl #16\n stp xzr, x1, [sp, #-16]!" // 50 ms
        "mrs x19, cntvct_el0\n mov x0, sp\n mov x8, #440\n svc #1\n cbnz x0, 3f"
        "mrs x1, cntvct_el0\n sub x1, x1, x19\n mrs x2, cntfrq_el0\n mov x3, #20\n udiv x2, x2, x3\n cmp x1, x2\n cset x0, lo"
        "3: mov x8, #60\n svc #1";
    "files", 0:
        "sub sp, sp, #32\n mov x20, #1\n adr x0, 5f\n mov x1, #0x242\n mov x2, #0\n mov x8, #2\n svc #1\n tbnz x0, #63, 3f\n mov x19, x0"
        "mov x20, #2\n adr x1, 5f\n mov x2, #8\n mov x8, #1\n svc #1\n cmp x0, #8\n b.ne 3f"
        "mov x20, #3\n mov x0, x19\n mov x1, #0\n mov x2, #0\n mov x8, #8\n svc #1\n cbnz x0, 3f"
        "mov x20, #4\n mov x0, x19\n mov x1, sp\n mov x2, #32\n mov x8, #0\n svc #1\n cmp x0, #8\n b.ne 3f"
        "mov x20, #5\n ldr x1, [sp]\n adr x2, 5f\n ldr x2, [x2]\n cmp x1, x2\n b.ne 3f"
        "mov x20, #6\n mov x0, x19\n mov x8, #3\n svc #1\n cbnz x0, 3f"
        "mov x20, #7\n adr x0, 5f\n mov x8, #87\n svc #1\n cbnz x0, 3f\n mov x20, #0"
        "3: mov x0, x20\n mov x8, #60\n svc #1\n 5: .asciz \"/tmp/arm-files\"\n .balign 4";
    "pipe", 0:
        "sub sp, sp, #32\n mov x20, #1\n mov x0, sp\n add x1, sp, #4\n mov x8, #22\n svc #1\n tbnz x0, #63, 3f"
        "mov x20, #2\n str x30, [sp, #8]\n mov x3, #1234\n str x3, [sp, #8]\n ldr w0, [sp, #4]\n add x1, sp, #8\n mov x2, #8\n mov x8, #1\n svc #1\n cmp x0, #8\n b.ne 3f"
        "mov x20, #3\n ldr w0, [sp]\n add x1, sp, #16\n mov x2, #8\n mov x8, #0\n svc #1\n cmp x0, #8\n b.ne 3f"
        "mov x20, #4\n ldr x1, [sp, #16]\n cmp x1, #1234\n b.ne 3f\n mov x20, #0"
        "3: mov x0, x20\n mov x8, #60\n svc #1";
    // A thread with a thread pointer of its own, in the same memory.
    "thread", 0:
        "sub sp, sp, #4096\n mov x19, sp\n mov w1, #1\n str w1, [x19]\n str xzr, [x19, #8]\n mov x20, #77\n msr tpidr_el0, x20"
        "mov x0, #0x0F00\n movk x0, #0x29, lsl #16\n add x1, x19, #2048\n mov x2, #0\n mov x3, x19\n mov x4, #0x1234\n mov x8, #56\n svc #1\n cbz x0, 6f\n tbnz x0, #63, 3f"
        "4: ldr w2, [x19]\n cbz w2, 5f\n mov x0, x19\n mov x1, #0\n mov x3, #0\n mov x8, #202\n svc #1\n b 4b"
        "5: ldr x1, [x19, #8]\n mov x2, #0x1234\n cmp x1, x2\n b.ne 3f\n mrs x1, tpidr_el0\n cmp x1, x20\n b.ne 3f\n mov x0, #0\n mov x8, #60\n svc #1"
        "6: mrs x1, tpidr_el0\n str x1, [x19, #8]\n mov x0, #0\n mov x8, #60\n svc #1"
        "3: mov x0, #1\n mov x8, #60\n svc #1";
    // Parent and child only read their memory: writing is for later.
    "fork", 43:
        "mov x8, #57\n svc #1\n cbz x0, 2f\n tbnz x0, #63, 3f\n mov x8, #61\n svc #1\n 3: mov x8, #60\n svc #1"
        "2: mov x0, #43\n mov x8, #60\n svc #1";
    // It can't handle signals yet, and is told so; SIGTERM ends it.
    "signal", 143:
        "mov x0, #15\n adr x1, 2f\n mov x2, #0\n mov x8, #13\n svc #1\n cmn x0, #38\n b.ne 2f"
        "mov x8, #39\n svc #1\n mov x1, #15\n mov x8, #62\n svc #1"
        "2: mov x0, #1\n mov x8, #60\n svc #1";
    // The first waits for a message of the second.
    "message", 0:
        "sub sp, sp, #4096\n cmp x0, #1\n b.ne 4f"
        "mov x0, #777\n mov x8, #415\n svc #1\n mov x0, #777\n mov x1, sp\n mov x8, #419\n svc #1\n cbnz x0, 3f"
        "mov x0, #2\n ldr w1, [sp]\n cmp w1, #5\n b.ne 3f\n mov x0, #3\n ldr w1, [sp, #4]\n cmp w1, #8\n b.ne 3f\n mov x0, #4\n ldr x1, [sp, #8]\n cmp x1, #99\n b.ne 3f"
        "mov x0, #777\n mov x8, #418\n svc #1\n mov x0, #0\n mov x8, #60\n svc #1"
        "4: mov x20, #10\n 5: mov x8, #24\n svc #1\n subs x20, x20, #1\n b.ne 5b"
        "mov x1, #99\n str x1, [sp]\n mov x0, #777\n mov x1, #5\n mov x2, sp\n mov x3, #8\n mov x8, #416\n svc #1\n mov x8, #60\n svc #1"
        "3: mov x8, #60\n svc #1";

    // Becomes the program in a file, which is `elf_body` with some data. That one
    // must find nothing of this one in the registers.
    "exec", 0:
        "mov x0, #7\n dup v8.2d, x0\n msr tpidr_el0, x0\n adr x0, 2f\n mov x1, #12\n mov x8, #59\n svc #1\n mov x0, #85\n mov x8, #60\n svc #1"
        "2: .asciz \"/tmp/arm-elf\"\n .balign 4";
    "exec_anywhere", 0:
        "mov x0, #7\n dup v8.2d, x0\n msr tpidr_el0, x0\n adr x0, 2f\n mov x1, #12\n mov x8, #59\n svc #1\n mov x0, #85\n mov x8, #60\n svc #1"
        "2: .asciz \"/tmp/arm-elf\"\n .balign 4";
    // One for x86.
    "exec_other", 85:
        "adr x0, 2f\n mov x1, #12\n mov x8, #59\n svc #1\n mov x0, #85\n mov x8, #60\n svc #1"
        "2: .asciz \"/tmp/arm-elf\"\n .balign 4";
    "elf_body", 0:
        "mov x19, #0\n mov x1, sp\n tst x1, #15\n cinc x19, x19, ne"
        "ldr x1, [sp]\n cmp x1, #1\n cinc x19, x19, ne\n ldr x1, [sp, #8]\n ldrb w1, [x1]\n cmp w1, #97\n cinc x19, x19, ne"
        "adr x2, .\n and x2, x2, #0xFFFFFFFFFFFFF000\n add x2, x2, #0x10, lsl #12"
        "ldr x1, [x2]\n cmp x1, #42\n cinc x19, x19, ne\n ldr x1, [x2, #0x2000]\n cmp x1, #0\n cinc x19, x19, ne\n str x2, [x2, #0x2000]\n add x2, x2, #0x10, lsl #12\n ldr x1, [x2]\n cmp x1, #0\n cinc x19, x19, ne"
        "umov x1, v8.d[0]\n cmp x1, #0\n cinc x19, x19, ne\n mrs x1, tpidr_el0\n cmp x1, #0\n cinc x19, x19, ne"
        "mov x0, x19\n mov x8, #60\n svc #1";
}

/// An ELF file with `elf_body` at 0x100000 and data 64 KB behind it: 8 bytes that
/// are in the file, and 12 KB that are not. Then a page that has nothing in the file.
fn elf(kind: u16, machine: u16) -> Vec<u8> {
    const BASE: u64 = 0x10_0000;
    let body = code("elf_body");
    let mut file = vec![0u8; 0x2008];
    let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"\x7fELF\x02\x01\x01");
    put(16, &kind.to_le_bytes());
    put(18, &machine.to_le_bytes());
    put(24, &BASE.to_le_bytes()); // entry
    put(32, &64u64.to_le_bytes()); // headers of the segments: 3 of 56 bytes
    put(54, &56u16.to_le_bytes());
    put(56, &3u16.to_le_bytes());
    for (i, (rights, at, addr, in_file, size)) in
        [(5u32, 0x1000u64, BASE, body.len() as u64, body.len() as u64), (6, 0x2000, BASE + 0x1_0000, 8, 0x3008), (6, 0xFFF0, BASE + 0x2_0000, 0, 0x30)].into_iter().enumerate()
    {
        let header = 64 + i * 56;
        put(header, &1u32.to_le_bytes());
        put(header + 4, &rights.to_le_bytes());
        for (j, value) in [at, addr, addr, in_file, size, 4096].into_iter().enumerate() {
            put(header + 8 + j * 8, &value.to_le_bytes());
        }
    }
    put(0x1000, body);
    put(0x2000, &42u64.to_le_bytes());
    file
}

fn code(name: &str) -> &'static [u8] {
    let i = NAMES.iter().position(|n| n.0 == name).expect("no such program");
    unsafe {
        let [start, end] = test_programs[i];
        core::slice::from_raw_parts(start as *const u8, (end - start) as usize)
    }
}

/// Give the scheduler the program `name`, as the `number`th of that name.
unsafe fn start(name: &str, number: u64) -> Result<Pid, &'static str> {
    unsafe {
        let pid = scheduler::spawn(code(name), name)?;
        let task = &mut (*(&raw mut SCHED)).tasks[pid as usize - 1];
        if number > 0 || name == "run_kernel" || name == "read_system" {
            task.first_run = false;
            task.ctx = TaskContext { pc: task.entry, sp: task.initial_rsp, ..TaskContext::zeroed() };
            task.ctx.x[0] = number;
        }
        match name {
            "run_kernel" => task.ctx.x[0] = test_kernel_code as *const () as u64,
            // As if it asked to go on as the kernel, without interrupts.
            "read_system" => task.ctx.pstate = 0x3C5,
            // Code that can't be written. The scheduler has only one kind.
            "write_code" | "read_into_code" => {
                pa::unmap_range(task.cr3, CODE, CODE + 4096);
                let frame = pa::alloc_frame().ok_or("no memory")?;
                pa::frame_bytes(frame)[..code(name).len()].copy_from_slice(code(name));
                page_table::code_written(frame + page_table::DIRECT_MAP, code(name).len() as u64);
                if !pa::map_page(task.cr3, CODE, frame, PageKind::CopyOnWrite, true) { return Err("no memory"); }
            }
            _ => {}
        }
        Ok(pid)
    }
}

/// Run `count` programs of that name at the same time. Returns the exit code, if
/// all have the same.
unsafe fn run_together(name: &str, count: u64) -> Result<i64, &'static str> {
    let mut running: Vec<Pid> = vec![];
    let mut result = None;
    unsafe {
        let begin = get_ticks();
        for n in 1..=count { running.push(start(name, if count > 1 { n } else { 0 })?); }
        let mut killed = false;
        while !running.is_empty() {
            let passed = get_ticks() - begin;
            if !killed && passed >= if name == "forever" { 10 } else { 1000 } {
                killed = true;
                for &pid in &running { scheduler::send_signal(pid, SIGKILL); }
            }
            if let Some((pid, code)) = scheduler::tick() {
                if !running.contains(&pid) { continue; } // a child
                running.retain(|&p| p != pid);
                if result.is_some_and(|r| r != code) { killed = true; result = Some(-1000); continue; }
                result = Some(code);
            } else if !scheduler::has_more_to_run() { cpu::wait_for_interrupt(); }
        }
        // They must have had turns, not one after the other. In ticks of 10 ms.
        let passed = get_ticks() - begin;
        match name {
            "busy" if passed >= 30 * count * 3 / 4 => return Err("one after the other"),
            "sleep" if passed >= 5 * count => return Err("one after the other"),
            _ => {}
        }
    }
    result.ok_or("no result")
}

unsafe fn run_one(name: &str) -> Result<i64, &'static str> {
    let file = match name {
        "exec"          => Some(elf(2, 183)),
        "exec_anywhere" => Some(elf(3, 183)),
        "exec_other"    => Some(elf(2, 62)),
        _ => None,
    };
    const PATH: &str = "/tmp/arm-elf";
    if let Some(file) = &file { rootfs::write(PATH, file).map_err(|_| "cannot write the file")?; }
    let result = unsafe {
        match name {
            "turns" | "sleep" => run_together(name, 5),
            "busy"            => run_together(name, 4),
            "forever" | "message" => run_together(name, 2),
            _                 => run_together(name, 1),
        }
    };
    if file.is_some() { rootfs::remove(PATH).map_err(|_| "cannot remove the file")?; }
    result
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
    let tests: Vec<_> = NAMES.iter().filter(|n| n.0 != "elf_body").collect(); // that is only a part of a file
    for &&(name, expected) in &tests {
        // What the kernel keeps for itself, such as a larger heap, is not lost. It
        // does not grow again when the same is done twice.
        let (mut result, mut lost) = (Ok(0), 0);
        for _ in 0..2 {
            let before = pa::frame_stats().0;
            result = unsafe { run_one(name) };
            lost = pa::frame_stats().0 as i64 - before as i64;
            if lost == 0 { break; }
        }
        // QEMU does not emulate this one check of a CPU.
        let good = (result == Ok(expected) || name == "bad_sp" && emulated() && result == Ok(0)) && lost == 0;
        unsafe {
            SERIAL_PORT.write_fmt(format_args!("{} program {name}: {result:?}, expected {expected}; {lost} pages lost\n",
                if good { "✓" } else { "✗" }));
        }
        if !good { failed.push(name); }
    }
    let text = if failed.is_empty() { format!("All {} behave as they should", tests.len()) }
               else { format!("{} of {} fail: {}", failed.len(), tests.len(), failed.join(", ")) };
    unsafe { SERIAL_PORT.write_fmt(format_args!("Test programs: {text}\n")); }
    (text, !failed.is_empty())
}
