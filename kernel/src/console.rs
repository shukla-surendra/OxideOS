//! Headless serial console — the no-GUI counterpart of `gui_loop`.
//!
//! Built when the kernel is compiled without the `gui` feature (`make GUI=0`).
//! Runs the userspace shell with the serial port as its terminal:
//!   input   serial RX → stdin ring (the PS/2 keyboard IRQ also feeds it, so
//!           typing into a QEMU window works too)
//!   output  the Write syscall already mirrors every user byte to serial
//!           (`write_console`), so the per-task capture buffers are only
//!           drained here to keep them from filling up
//!   Ctrl+C  SIGINT to every task except the shell
//! The shell is started again whenever it exits. If people have to log in, that is
//! `login`, which turns into their shell.

use crate::kernel::serial::SERIAL_PORT;
use crate::kernel::scheduler::{self, Pid, TaskState};
use crate::kernel::{accounts, cpu, keyboard, net, programs, stdin};

const CTRL_C: u8 = 0x03;

pub unsafe fn run() -> ! {
    unsafe {
        SERIAL_PORT.write_str("\n=== OxideOS headless console (GUI disabled) ===\n");
        SERIAL_PORT.write_str("Type 'help' for shell commands. Ctrl+C interrupts the running program.\n\n");
    }

    accounts::set_up();
    let mut shell_pid = unsafe { spawn_shell() };
    crate::kernel::proc::container::start_at_boot();
    // On EC2: the SSH key and the user data.
    if crate::kernel::fs::rootfs::stat("/etc/cloud").is_some() && let Some(code) = programs::find("cloud") {
        let _ = unsafe { scheduler::spawn(code, "cloud") };
    }

    // Somebody logged out: until when what they started may take to end.
    let mut leaving: Option<u64> = None;
    loop {
        unsafe { keyboard::poll(); }

        while let Some(byte) = unsafe { SERIAL_PORT.read_byte() } {
            match byte {
                // Host terminals send CR for Enter and DEL for Backspace;
                // the shell and the PS/2 path expect LF and BS.
                b'\r' => stdin::typed(b'\n'),
                0x7F  => stdin::typed(8),
                CTRL_C => {
                    stdin::push(CTRL_C);
                    unsafe { interrupt_foreground(shell_pid); }
                }
                b => stdin::typed(b),
            }
        }

        if let Some((pid, _exit_code)) = unsafe { scheduler::tick() } {
            if Some(pid) == shell_pid && !crate::kernel::shutdown::is_ending() {
                shell_pid = None;
                // It could read the next one's password.
                if accounts::needed() { scheduler::signal_seat(scheduler::SIGHUP); }
                else { unsafe { SERIAL_PORT.write_str("\n[console] shell exited — restarting\n"); } }
                leaving = Some(unsafe { crate::kernel::timer::get_ticks() } + 100);
            }
        }
        if let Some(until) = leaving {
            let late = unsafe { crate::kernel::timer::get_ticks() } >= until;
            if !accounts::needed() || !scheduler::signal_seat(if late { 9 } else { 0 }) {
                leaving = None;
                stdin::clear();
                shell_pid = unsafe { spawn_shell() };
            }
        }

        scheduler::output_drain(|_| {});
        crate::kernel::ext2::tick();
        crate::kernel::shutdown::poll();

        unsafe { net::poll(); }
        if !scheduler::has_more_to_run() { cpu::wait_for_interrupt(); }
    }
}

unsafe fn spawn_shell() -> Option<Pid> {
    let name = if accounts::needed() { "login" } else { "sh" };
    let result = match programs::find(name) {
        Some(code) => unsafe { scheduler::spawn_at_console(code, name) },
        None       => Err("not embedded in this build"),
    };
    match result {
        Ok(pid) => Some(pid),
        Err(e) => {
            unsafe {
                SERIAL_PORT.write_str("[console] cannot start shell: ");
                SERIAL_PORT.write_str(e);
                SERIAL_PORT.write_str("\n");
            }
            None
        }
    }
}

/// Ctrl+C interrupts what was started here, but not the shell, nor what has a
/// session of its own: containers in the background, logins over the network.
unsafe fn interrupt_foreground(shell_pid: Option<Pid>) {
    // The shell says what is in front. Jobs in the background go on.
    if let Some(group) = crate::kernel::tty::foreground() {
        unsafe { scheduler::signal_group(group, scheduler::SIGINT); }
        return;
    }
    for task in scheduler::task_infos().iter() {
        let alive = !matches!(task.state, TaskState::Empty | TaskState::Dead(_));
        if alive && task.pid != 0 && Some(task.pid) != shell_pid && scheduler::session(task.pid) == 0 {
            unsafe { scheduler::send_signal(task.pid, scheduler::SIGINT); }
        }
    }
}
