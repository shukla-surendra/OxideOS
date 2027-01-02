// src/kernel/interrupts.rs - Complete 64-bit interrupt handling with mouse support
use core::arch::asm;
use super::signal_frame;
use crate::kernel::cpu;
use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::pic;
use crate::kernel::syscall;
use crate::kernel::paging_allocator;
use crate::kernel::drivers::mouse::{PS2Mouse, MouseCursor};
use crate::kernel::keyboard::handle_keyboard_interrupt;
use crate::kernel::scheduler;
use crate::kernel::smp::{self, Entered};
use crate::kernel::user_mode::TaskContext;

// ============================================================================
// GLOBAL STATE
// ============================================================================

pub static mut TIMER_TICKS: u64 = 0;
pub static mut MOUSE_CONTROLLER: Option<PS2Mouse> = None;
pub static mut MOUSE_CURSOR: Option<MouseCursor> = None;
pub static mut SCREEN_DIMENSIONS: (u64, u64) = (0, 0);

static mut MOUSE_INTERRUPT_COUNT: u64 = 0;
const MOUSE_DEBUG_LOGGING: bool = false;

// ============================================================================
// 64-BIT INTERRUPT FRAME STRUCTURE
// ============================================================================

#[repr(C)]
#[derive(Debug)]
pub struct InterruptFrame {
    // Saved by our assembly stub (pushed in reverse order, so r15 is first)
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,

    // Pushed by our stub before calling handler
    pub int_no: u64,
    pub err_code: u64,

    // Pushed by CPU during interrupt (always present in 64-bit)
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,    // User stack pointer (if privilege change)
    pub ss: u64,     // User stack segment (if privilege change)
}

// ============================================================================
// MAIN INTERRUPT HANDLER - 64-bit version
// ============================================================================

/// Main interrupt dispatcher for 64-bit mode
/// Called from assembly stub with pointer to interrupt frame
#[unsafe(no_mangle)]
pub extern "C" fn isr_common_handler(frame: *mut InterruptFrame) {
    unsafe {
        if frame.is_null() {
            SERIAL_PORT.write_str("ERROR: Null interrupt frame!\n");
            halt_system();
        }

        let from_program = (*frame).cs & 3 == 3;
        if from_program && (*frame).int_no == 14 {
            let cr2: u64;
            asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
            let (there, write) = ((*frame).err_code & 1 != 0, (*frame).err_code & 2 != 0);
            if (!there || write) && crate::kernel::proc::vm::fault_quickly(cr2, there).is_some() { return; }
        }
        let entered = smp::enter();
        if entered == Entered::Evicted {
            // The program is gone, but the interrupt controller still has to be told.
            if (32..64).contains(&(*frame).int_no) { handle(frame); }
            smp::give_up();
        }
        handle(frame);
        smp::leave(entered, from_program);
    }
}

unsafe fn handle(frame: *mut InterruptFrame) {
    unsafe {
        let int_no = (*frame).int_no;
        let err_code = (*frame).err_code;

        // Validate interrupt number
        if int_no > 255 {
            SERIAL_PORT.write_str("FATAL: Invalid 64-bit interrupt number: ");
            SERIAL_PORT.write_decimal(int_no as u32);
            SERIAL_PORT.write_str("\n");
            halt_system();
        }

        // Debug output for early interrupts (reduced spam)
        if (int_no != 32 && TIMER_TICKS < 5) || (int_no == 32 && TIMER_TICKS < 3) {
            SERIAL_PORT.write_str("[64-INT:");
            SERIAL_PORT.write_decimal(int_no as u32);
            if err_code != 0 {
                SERIAL_PORT.write_str(" ERR:");
                SERIAL_PORT.write_hex(err_code as u32);
            }
            SERIAL_PORT.write_str("] ");
        }

        // Dispatch to specific handlers
        match int_no {
            0..=31 => {
                // The first use of a page: it gets its memory now. That can be
                // the kernel's doing, too.
                if int_no == 14 && err_code & 1 == 0 {
                    let cr2: u64;
                    asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
                    if crate::kernel::proc::vm::fault_in(cr2) { end_if_told(frame); return; }
                }
                // Page fault (#PF) on a write to a present page may be a
                // copy-on-write fault from fork(). Resolve it and retry the
                // faulting instruction instead of killing the task. The write
                // can also come from the kernel, when a syscall fills a buffer
                // the program still shares with its parent or child.
                if int_no == 14 && err_code & 0x3 == 0x3 {
                    let cr2: u64;
                    asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
                    const USER_SPACE_END: u64 = 0x0000_8000_0000_0000;
                    if cr2 < USER_SPACE_END && paging_allocator::try_resolve_cow_fault(cr2, err_code & 4 == 0) {
                        end_if_told(frame);
                        return; // retry the faulting instruction
                    }
                }
                // CPU exceptions
                handle_cpu_exception_64(int_no, err_code, frame);
            },
            32 => {
                // Timer interrupt (IRQ0)
                // If the task's time is up, this tells the PIC itself and does not
                // return.
                handle_timer_interrupt(frame);
                end_of_timer_interrupt();
            },
            33 => {
                // Keyboard interrupt (IRQ1)
                handle_keyboard_interrupt();
                pic::send_eoi(1);
            },
            34..=43 => {
                // Other hardware IRQs (IRQ2-11) - EXCLUDE IRQ12
                handle_hardware_irq(int_no);
                pic::send_eoi((int_no - 32) as u8);
            },
            44 => {
                // PS/2 Mouse interrupt (IRQ12) - ONLY HANDLE HERE
                handle_mouse_interrupt();
                pic::send_eoi(12);
            },
            45..=47 => {
                // Hardware IRQs 13-15
                handle_hardware_irq(int_no);
                pic::send_eoi((int_no - 32) as u8);
            },
            48 | 49 => {
                super::apic::end_of_interrupt();
                if int_no == 48 { crate::kernel::proc::due::timer_came(); }
                if scheduler::interrupted((*frame).cs & 3 == 3) {
                    scheduler::preempt(frame_to_ctx(&*frame));
                }
            },
            63 => {} // spurious: it must not be answered
            50..=127 => {
                // Reserved/unused
                SERIAL_PORT.write_str("WARN: Reserved interrupt ");
                SERIAL_PORT.write_decimal(int_no as u32);
                SERIAL_PORT.write_str("\n");
            },
            128 => {
                // System call interrupt (int 0x80)
                handle_system_call(frame);
            },
            129..=255 => {
                // Software interrupts or spurious
                SERIAL_PORT.write_str("SW-INT:");
                SERIAL_PORT.write_decimal(int_no as u32);
                SERIAL_PORT.write_str(" ");
            },
            256..=u64::MAX => {
                // Invalid interrupt numbers - should never happen due to earlier validation
                SERIAL_PORT.write_str("FATAL: Invalid interrupt number beyond 255: ");
                SERIAL_PORT.write_decimal(int_no as u32);
                SERIAL_PORT.write_str("\n");
                halt_system();
            }
        }
    }
}

// ============================================================================
// SPECIFIC INTERRUPT HANDLERS
// ============================================================================

/// There was no memory for the page that a program touched, and it is this one
/// that has to go.
unsafe fn end_if_told(frame: *const InterruptFrame) {
    use crate::kernel::scheduler::{SCHED, SIGKILL};
    use crate::kernel::smp::current_proc;
    if (*frame).cs & 3 != 3 || !crate::kernel::proc::limits::ending() { return; }
    (*(&raw mut SCHED)).tasks[current_proc()].killed_by = SIGKILL;
    *crate::kernel::smp::syscall_ctx() = None;
    crate::kernel::user_mode::exit_to_kernel(128 + SIGKILL as i64);
}

/// Handle timer interrupt (IRQ0).
///
/// If a user task is currently running (cs & 3 == 3) and the time slice
/// has expired, saves context and calls scheduler::preempt() which never
/// returns, so the PIC is told before.
unsafe fn handle_timer_interrupt(frame: *mut InterruptFrame) {
    use crate::kernel::proc::due::{self, TICK_NS};
    let (passed, over) = super::acpi::ticks_passed();
    TIMER_TICKS += passed;
    // Without a clock that tells how late this is, time must not run ahead of the ticks.
    crate::kernel::timer::mark(TIMER_TICKS * TICK_NS + over, if super::acpi::counts_ticks() { 10 * TICK_NS } else { TICK_NS - 1 });
    due::timer_came();

    // Minimal early-boot logging; suppress noisy per-tick serial spam.
    if TIMER_TICKS <= 5 {
        SERIAL_PORT.write_str("T:");
        SERIAL_PORT.write_decimal(TIMER_TICKS as u32);
        SERIAL_PORT.write_str(" ");
    }

    crate::kernel::drivers::sound::tick();

    // Preempt user-mode task when the slice runs out.
    if crate::kernel::scheduler::interrupted((*frame).cs & 3 == 3) {
        end_of_timer_interrupt();
        crate::kernel::scheduler::preempt(frame_to_ctx(&*frame));
        // ^^^ noreturn — jumps back to scheduler::tick() via RETURN_CONTEXT
    }
}

unsafe fn end_of_timer_interrupt() {
    unsafe { pic::send_eoi(0); }
    super::apic::end_of_timer_interrupt();
}

/// Convert an interrupt frame to a TaskContext for the scheduler.
fn frame_to_ctx(f: &InterruptFrame) -> TaskContext {
    TaskContext {
        r15: f.r15, r14: f.r14, r13: f.r13, r12: f.r12,
        r11: f.r11, r10: f.r10, r9:  f.r9,  r8:  f.r8,
        rdi: f.rdi, rsi: f.rsi, rbp: f.rbp, rdx: f.rdx,
        rcx: f.rcx, rbx: f.rbx, rax: f.rax,
        rip: f.rip, cs:  f.cs,  rflags: f.rflags, rsp: f.rsp, ss: f.ss,
    }
}


// Also add this getter function:
pub unsafe fn get_mouse_interrupt_count() -> u64 {
    MOUSE_INTERRUPT_COUNT
}
/// Handle mouse interrupt (IRQ12) - FIXED VERSION
/// Handle mouse interrupt (IRQ12) - DEBUG VERSION
unsafe fn handle_mouse_interrupt() {
    MOUSE_INTERRUPT_COUNT += 1;

    // Check if mouse data is actually available
    let status: u8;
    asm!("in al, 0x64", out("al") status, options(nostack, nomem));

    if MOUSE_DEBUG_LOGGING {
        SERIAL_PORT.write_str("MOUSE_INT #");
        SERIAL_PORT.write_decimal(MOUSE_INTERRUPT_COUNT as u32);
        SERIAL_PORT.write_str(" fired!\n");
        SERIAL_PORT.write_str("  Status: ");
        SERIAL_PORT.write_hex(status as u32);
        if (status & 0x20) != 0 {
            SERIAL_PORT.write_str(" (mouse data)");
        } else {
            SERIAL_PORT.write_str(" (keyboard data)");
        }
        SERIAL_PORT.write_str("\n");
    }

    // Only proceed if it's actually mouse data
    if (status & 0x01) != 0 && (status & 0x20) != 0 {
        // Use addr_of_mut! to avoid creating intermediate references
        let mouse_ptr = core::ptr::addr_of_mut!(MOUSE_CONTROLLER);
        let cursor_ptr = core::ptr::addr_of_mut!(MOUSE_CURSOR);

        if let (Some(ref mut mouse), Some(ref mut cursor)) =
            ((*mouse_ptr).as_mut(), (*cursor_ptr).as_mut()) {
            let (width, height) = SCREEN_DIMENSIONS;
            mouse.handle_interrupt(cursor, width, height);
        } else {
            // Only read and discard if no handler is available
            let _data: u8;
            asm!("in al, 0x60", out("al") _data, options(nostack, nomem));
            if MOUSE_DEBUG_LOGGING {
                SERIAL_PORT.write_str("  Mouse interrupt but no handler initialized\n");
            }
        }
    } else if MOUSE_DEBUG_LOGGING {
        // The main loop's poll already took the byte. One waiting now is the
        // keyboard's: leave it to that handler.
        SERIAL_PORT.write_str("  Mouse interrupt but no mouse data available!\n");
    }
}

/// Polling fallback for PS/2 mouse data, called from the GUI loop each frame.
///
/// Each iteration runs with interrupts masked so IRQ12 (or IRQ1) cannot take
/// the byte between the status check and the data read, which would feed a
/// stale byte into the packet decoder and desynchronise it.
pub unsafe fn poll_mouse_data() -> bool {
    if crate::kernel::keyboard::is_absent() { return false; }
    let mut processed = false;

    loop {
        let irq = cpu::irq_save();
        let status: u8;
        asm!("in al, 0x64", out("al") status, options(nostack, nomem));

        if (status & 0x01) == 0 || (status & 0x20) == 0 {
            cpu::irq_restore(irq);
            break;
        }

        let mouse_ptr = core::ptr::addr_of_mut!(MOUSE_CONTROLLER);
        let cursor_ptr = core::ptr::addr_of_mut!(MOUSE_CURSOR);

        if let (Some(ref mut mouse), Some(ref mut cursor)) =
            ((*mouse_ptr).as_mut(), (*cursor_ptr).as_mut()) {
            let (width, height) = SCREEN_DIMENSIONS;
            mouse.handle_interrupt(cursor, width, height);
        } else {
            let _data: u8;
            asm!("in al, 0x60", out("al") _data, options(nostack, nomem));
        }

        cpu::irq_restore(irq);
        processed = true;
    }

    processed
}

/// Handle other hardware IRQs
unsafe fn handle_hardware_irq(int_no: u64) {
    let irq_num = int_no - 32;
    SERIAL_PORT.write_str("HW-IRQ:");
    SERIAL_PORT.write_decimal(irq_num as u32);
    SERIAL_PORT.write_str(" ");

    // Handle specific IRQs if needed
    match irq_num {
        2 => { /* Cascade - should never happen */ }
        3 => { /* COM2 */ }
        4 => { /* COM1 */ }
        5 => { /* LPT2 */ }
        6 => { /* Floppy */ }
        7 => { /* LPT1 */ }
        8 => { /* RTC */ }
        // REMOVE THIS CASE - IRQ12 is handled separately at interrupt 44
        // 12 => { handle_mouse_interrupt(); }
        14 => { /* Primary ATA */ }
        15 => { /* Secondary ATA */ }
        _ => { /* Other IRQ */ }
    }
}

/// Handle system call (int 0x80).
unsafe fn handle_system_call(frame: *mut InterruptFrame) {
    scheduler::signals_first(frame_to_ctx(&*frame));
    // Make the caller's full register state available to syscalls that need
    // to yield (e.g. sleep). Cleared by exit_to_kernel or after dispatch.
    *crate::kernel::smp::syscall_ctx() = Some(frame_to_ctx(&*frame));

    // The calls of native programs know nothing of containers.
    if crate::kernel::proc::container::confined((*frame).rax) {
        (*frame).rax = -38i64 as u64; // ENOSYS
        return;
    }

    let result = syscall::handle_syscall(
        (*frame).rax,
        (*frame).rdi,
        (*frame).rsi,
        (*frame).rdx,
        (*frame).r10,
        (*frame).r8,
    );

    // Clear context after normal (non-yielding) dispatch.
    *crate::kernel::smp::syscall_ctx() = None;
    (*frame).rax = result.value as u64;
    if crate::kernel::user_mode::is_active() {
        crate::kernel::proc::signals::after_call(&frame_to_ctx(&*frame), result.value);
    }
}

// ============================================================================
// MOUSE SYSTEM INITIALIZATION
// ============================================================================

/// Initialize mouse system - called after framebuffer is set up
pub unsafe fn init_mouse_system(screen_width: u64, screen_height: u64) {
    SERIAL_PORT.write_str("Initializing mouse system...\n");

    SCREEN_DIMENSIONS = (screen_width, screen_height);

    // Use addr_of_mut! for safe static access
    let controller_ptr = core::ptr::addr_of_mut!(MOUSE_CONTROLLER);
    let cursor_ptr = core::ptr::addr_of_mut!(MOUSE_CURSOR);

    *controller_ptr = Some(PS2Mouse::new());
    *cursor_ptr = Some(MouseCursor::new());

    // Without that controller, the mouse is on USB.
    if crate::kernel::keyboard::is_absent() { return; }

    // Initialize the PS/2 mouse hardware
    if let Some(ref mut mouse) = (*controller_ptr).as_mut() {
        mouse.init();
    }

    // Enable mouse interrupt (IRQ12)
    pic::unmask_irq(12);
    // TODO Test
    // verify_pic_mouse_state();

    SERIAL_PORT.write_str("Mouse system initialized - IRQ12 enabled\n");
    SERIAL_PORT.write_str("Screen dimensions: ");
    SERIAL_PORT.write_decimal(screen_width as u32);
    SERIAL_PORT.write_str("x");
    SERIAL_PORT.write_decimal(screen_height as u32);
    SERIAL_PORT.write_str("\n");
}
// ============================================================================
// CPU EXCEPTION HANDLER - 64-bit version
// ============================================================================

/// Handle CPU exceptions with detailed 64-bit information
fn handle_cpu_exception_64(int_no: u64, err_code: u64, frame: *mut InterruptFrame) -> ! {
    unsafe {
        // ── User-space exception: kill the offending task, resume scheduler ──
        if (*frame).cs & 3 == 3 && crate::kernel::user_mode::is_active() {
            use crate::kernel::scheduler::SCHED;
            use crate::kernel::smp::current_task;

            let fault_addr: u64 = if int_no == 14 {
                let a; asm!("mov {}, cr2", out(reg) a, options(nomem, nostack)); a
            } else { 0 };

            // Unless it handles that itself.
            crate::kernel::proc::signals::on_fault(frame_to_ctx(&*frame), signal_frame::fault(int_no, err_code, fault_addr));

            let sched = &raw mut SCHED;
            let idx   = current_task();
            let pid   = (*sched).tasks[idx].pid;

            SERIAL_PORT.write_str("user fault #");
            SERIAL_PORT.write_decimal(int_no as u32);
            SERIAL_PORT.write_str(" pid=");
            SERIAL_PORT.write_decimal(pid as u32);
            SERIAL_PORT.write_str(" rip=");
            SERIAL_PORT.write_hex64((*frame).rip as u64);
            SERIAL_PORT.write_str(" cr2=");
            SERIAL_PORT.write_hex64(fault_addr as u64);
            SERIAL_PORT.write_str("\n");

            // Dump registers and stack for diagnosis
            let user_rsp = (*frame).rsp;
            SERIAL_PORT.write_str("  rsp=");
            SERIAL_PORT.write_hex64(user_rsp as u64);
            SERIAL_PORT.write_str(" rax=");
            SERIAL_PORT.write_hex64((*frame).rax as u64);
            SERIAL_PORT.write_str(" rbx=");
            SERIAL_PORT.write_hex64((*frame).rbx as u64);
            SERIAL_PORT.write_str("\n");
            SERIAL_PORT.write_str("  rdi=");
            SERIAL_PORT.write_hex64((*frame).rdi as u64);
            SERIAL_PORT.write_str(" rsi=");
            SERIAL_PORT.write_hex64((*frame).rsi as u64);
            SERIAL_PORT.write_str(" rdx=");
            SERIAL_PORT.write_hex64((*frame).rdx as u64);
            SERIAL_PORT.write_str("\n");

            // Dump [rsp+0..+48] to see what argv/envp look like
            if user_rsp >= 0x1000 && user_rsp < 0x800000 {
                SERIAL_PORT.write_str("  stack dump [rsp+0..+48]:\n");
                let base = user_rsp as *const u64;
                for i in 0..6usize {
                    let val = core::ptr::read_unaligned(base.add(i));
                    SERIAL_PORT.write_str("    [rsp+");
                    SERIAL_PORT.write_decimal((i * 8) as u32);
                    SERIAL_PORT.write_str("]=");
                    SERIAL_PORT.write_hex64(val as u64);
                    SERIAL_PORT.write_str("\n");
                }
            }
            SERIAL_PORT.write_str("  — killed\n");

            // exit_to_kernel(-signal) triggers the normal Dead path in tick()
            let sig: i64 = match int_no {
                0 | 16 | 19 => -8,  // SIGFPE
                11 | 12     => -11, // SIGSEGV (stack fault)
                _           => -11, // SIGSEGV (default)
            };
            {
                use crate::kernel::scheduler::SCHED;
                use crate::kernel::smp::current_proc;
                (*(&raw mut SCHED)).tasks[current_proc()].killed_by = -sig as u8;
            }
            *crate::kernel::smp::syscall_ctx() = None;
            crate::kernel::user_mode::exit_to_kernel(sig);
        }

        // The kernel used an address of the program that it can't use. System calls
        // check addresses, so this is a mistake there, but no reason to stop all.
        if int_no == 14 && crate::kernel::user_mode::is_active() {
            use crate::kernel::{proc::signals::SIGSEGV, scheduler::{SCHED}};
            use crate::kernel::smp::current_proc;
            let address: u64;
            asm!("mov {}, cr2", out(reg) address, options(nomem, nostack));
            if address < paging_allocator::USER_END {
                SERIAL_PORT.write_fmt(format_args!(
                    "[program] ended: the kernel used its bad address {address:#x} at {:#x}\n", (*frame).rip));
                (*(&raw mut SCHED)).tasks[current_proc()].killed_by = SIGSEGV;
                *crate::kernel::smp::syscall_ctx() = None;
                crate::kernel::user_mode::exit_to_kernel(-(SIGSEGV as i64));
            }
        }

        SERIAL_PORT.write_str("\n=== 64-BIT CPU EXCEPTION ===\n");
        SERIAL_PORT.write_str("Exception #");
        SERIAL_PORT.write_decimal(int_no as u32);

        let name = match int_no {
            0 => " (Divide by Zero)",
            1 => " (Debug)",
            2 => " (Non-Maskable Interrupt)",
            3 => " (Breakpoint)",
            4 => " (Overflow)",
            5 => " (Bound Range Exceeded)",
            6 => " (Invalid Opcode)",
            7 => " (Device Not Available)",
            8 => " (Double Fault)",
            9 => " (Coprocessor Segment Overrun)",
            10 => " (Invalid TSS)",
            11 => " (Segment Not Present)",
            12 => " (Stack Segment Fault)",
            13 => " (General Protection Fault)",
            14 => " (Page Fault)",
            15 => " (Reserved)",
            16 => " (x87 FPU Error)",
            17 => " (Alignment Check)",
            18 => " (Machine Check)",
            19 => " (SIMD Floating-Point Exception)",
            20 => " (Virtualization Exception)",
            21 => " (Control Protection Exception)",
            _ => " (Reserved/Unknown)",
        };

        SERIAL_PORT.write_str(name);
        SERIAL_PORT.write_str("\n");

        // Error code
        SERIAL_PORT.write_str("Error Code: ");
        SERIAL_PORT.write_hex64(err_code as u64);
        SERIAL_PORT.write_str("\n");

        // Register dump
        SERIAL_PORT.write_str("RIP: ");
        SERIAL_PORT.write_hex64((*frame).rip as u64);
        SERIAL_PORT.write_str("\n");

        SERIAL_PORT.write_str("RSP: ");
        SERIAL_PORT.write_hex64((*frame).rsp as u64);
        SERIAL_PORT.write_str("\n");

        SERIAL_PORT.write_str("RBP: ");
        SERIAL_PORT.write_hex64((*frame).rbp as u64);
        SERIAL_PORT.write_str("\n");

        SERIAL_PORT.write_str("RAX: ");
        SERIAL_PORT.write_hex64((*frame).rax as u64);
        SERIAL_PORT.write_str("\n");

        SERIAL_PORT.write_str("CS: ");
        SERIAL_PORT.write_hex((*frame).cs as u32);
        SERIAL_PORT.write_str(" RFLAGS: ");
        SERIAL_PORT.write_hex64((*frame).rflags as u64);
        SERIAL_PORT.write_str("\n");

        // Special handling for specific exceptions
        match int_no {
            14 => {
                // Page fault - read CR2 for fault address
                let fault_addr: u64;
                asm!("mov {}, cr2", out(reg) fault_addr, options(nomem, nostack, preserves_flags));
                SERIAL_PORT.write_str("Page Fault Address: ");
                SERIAL_PORT.write_hex64(fault_addr as u64);
                SERIAL_PORT.write_str("\n");

                // Decode error code for page fault
                SERIAL_PORT.write_str("Fault Type: ");
                if err_code & 1 != 0 { SERIAL_PORT.write_str("Protection "); } else { SERIAL_PORT.write_str("Non-present "); }
                if err_code & 2 != 0 { SERIAL_PORT.write_str("Write "); } else { SERIAL_PORT.write_str("Read "); }
                if err_code & 4 != 0 { SERIAL_PORT.write_str("User "); } else { SERIAL_PORT.write_str("Supervisor "); }
                SERIAL_PORT.write_str("\n");
            },
            13 => {
                // General Protection Fault
                if err_code != 0 {
                    SERIAL_PORT.write_str("Selector: ");
                    SERIAL_PORT.write_hex(err_code as u32);
                    SERIAL_PORT.write_str("\n");
                }
            },
            _ => {}
        }

        SERIAL_PORT.write_str("=== SYSTEM HALTED ===\n");
    }

    halt_system();
}

// ============================================================================
// UTILITY FUNCTIONS
// ============================================================================

/// Get current timer ticks (thread-safe read)
pub unsafe fn get_timer_ticks() -> u64 {
    TIMER_TICKS
}

/// Halt the system permanently
#[inline(never)]
fn halt_system() -> ! {
    unsafe {
        asm!("cli");  // Disable interrupts
        loop {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

/// Verify that ISR handlers are at valid addresses for 64-bit
pub fn verify_handlers() {
    unsafe {
        SERIAL_PORT.write_str("Verifying 64-bit ISR addresses:\n");

        // Check key handlers
        let addrs = [
            ("isr0 (Divide by Zero)", isr0 as usize as u64),
            ("isr3 (Breakpoint)", isr3 as usize as u64),
            ("isr13 (GPF)", isr13 as usize as u64),
            ("isr14 (Page Fault)", isr14 as usize as u64),
            ("isr32 (Timer)", isr32 as usize as u64),
            ("isr33 (Keyboard)", isr33 as usize as u64),
            ("isr44 (Mouse)", isr44 as usize as u64),
        ];

        for (name, addr) in addrs.iter() {
            SERIAL_PORT.write_str("  ");
            SERIAL_PORT.write_str(name);
            SERIAL_PORT.write_str(" at: ");
            SERIAL_PORT.write_hex((addr >> 32) as u32);
            SERIAL_PORT.write_hex(*addr as u32);
            SERIAL_PORT.write_str("\n");
        }

        // Verify addresses are in reasonable range for 64-bit kernel
        let first_addr = addrs[0].1;
        if first_addr < 0x100000 || first_addr >= 0x8000_0000_0000_0000 {
            SERIAL_PORT.write_str("  WARNING: 64-bit ISR addresses may be invalid!\n");
        } else {
            SERIAL_PORT.write_str("  64-bit ISR addresses look valid\n");
        }
    }
}

// ============================================================================
// ISR FUNCTION DECLARATIONS - External assembly functions
// ============================================================================

unsafe extern "C" {
    // CPU Exceptions (0-31)
    pub unsafe fn isr0();   pub unsafe fn isr1();   pub unsafe fn isr2();   pub unsafe fn isr3();
    pub unsafe fn isr4();   pub unsafe fn isr5();   pub unsafe fn isr6();   pub unsafe fn isr7();
    pub unsafe fn isr8();   pub unsafe fn isr9();   pub unsafe fn isr10();  pub unsafe fn isr11();
    pub unsafe fn isr12();  pub unsafe fn isr13();  pub unsafe fn isr14();  pub unsafe fn isr15();
    pub unsafe fn isr16();  pub unsafe fn isr17();  pub unsafe fn isr18();  pub unsafe fn isr19();
    pub unsafe fn isr20();  pub unsafe fn isr21();  pub unsafe fn isr22();  pub unsafe fn isr23();
    pub unsafe fn isr24();  pub unsafe fn isr25();  pub unsafe fn isr26();  pub unsafe fn isr27();
    pub unsafe fn isr28();  pub unsafe fn isr29();  pub unsafe fn isr30();  pub unsafe fn isr31();

    // Hardware IRQs (32-47)
    pub unsafe fn isr32();  pub unsafe fn isr33();  pub unsafe fn isr34();  pub unsafe fn isr35();
    pub unsafe fn isr36();  pub unsafe fn isr37();  pub unsafe fn isr38();  pub unsafe fn isr39();
    pub unsafe fn isr40();  pub unsafe fn isr41();  pub unsafe fn isr42();  pub unsafe fn isr43();
    pub unsafe fn isr44();  pub unsafe fn isr45();  pub unsafe fn isr46();  pub unsafe fn isr47();

    // Additional utility functions from assembly
    pub unsafe fn get_rsp() -> u64;
    pub unsafe fn get_rbp() -> u64;
    pub unsafe fn read_cr2() -> u64;
    pub unsafe fn read_cr3() -> u64;
}


// Add this function to interrupts.rs file to verify PIC state
pub unsafe fn verify_pic_mouse_state() {
    SERIAL_PORT.write_str("=== VERIFYING PIC STATE FOR MOUSE ===\n");

    // Read current PIC masks
    let master_mask: u8;
    let slave_mask: u8;

    asm!("in al, 0x21", out("al") master_mask, options(nostack, nomem));
    asm!("in al, 0xA1", out("al") slave_mask, options(nostack, nomem));

    SERIAL_PORT.write_str("Current PIC masks:\n");
    SERIAL_PORT.write_str("  Master (0x21): ");
    SERIAL_PORT.write_hex(master_mask as u32);
    SERIAL_PORT.write_str("\n");
    SERIAL_PORT.write_str("  Slave (0xA1): ");
    SERIAL_PORT.write_hex(slave_mask as u32);
    SERIAL_PORT.write_str("\n");

    // Check specific IRQs
    SERIAL_PORT.write_str("IRQ Status:\n");
    SERIAL_PORT.write_str("  IRQ0 (Timer): ");
    if (master_mask & 0x01) == 0 { SERIAL_PORT.write_str("ENABLED"); } else { SERIAL_PORT.write_str("MASKED"); }
    SERIAL_PORT.write_str("\n");

    SERIAL_PORT.write_str("  IRQ1 (Keyboard): ");
    if (master_mask & 0x02) == 0 { SERIAL_PORT.write_str("ENABLED"); } else { SERIAL_PORT.write_str("MASKED"); }
    SERIAL_PORT.write_str("\n");

    SERIAL_PORT.write_str("  IRQ2 (Cascade): ");
    if (master_mask & 0x04) == 0 { SERIAL_PORT.write_str("ENABLED"); } else { SERIAL_PORT.write_str("MASKED"); }
    SERIAL_PORT.write_str("\n");

    SERIAL_PORT.write_str("  IRQ12 (Mouse): ");
    if (slave_mask & 0x10) == 0 { SERIAL_PORT.write_str("ENABLED"); } else { SERIAL_PORT.write_str("MASKED"); }
    SERIAL_PORT.write_str("\n");

    // Force unmask IRQ12 again
    SERIAL_PORT.write_str("Force unmasking IRQ12...\n");
    let new_slave_mask = slave_mask & !0x10; // Clear bit 4 (IRQ12)
    asm!("out 0xA1, al", in("al") new_slave_mask, options(nostack, nomem));

    // Also ensure cascade is enabled
    let new_master_mask = master_mask & !0x04; // Clear bit 2 (cascade)
    asm!("out 0x21, al", in("al") new_master_mask, options(nostack, nomem));

    SERIAL_PORT.write_str("=== PIC VERIFICATION COMPLETE ===\n");
}
