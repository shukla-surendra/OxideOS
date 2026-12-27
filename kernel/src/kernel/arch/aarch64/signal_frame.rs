//! Which signal an exception stands for. Handlers for signals are to come.
//! (x86: x86_64/signal_frame.rs)

use crate::kernel::proc::signals::{Action, Fault};
use crate::kernel::scheduler::Task;
use crate::kernel::user_mode::TaskContext;

/// Can programs have handlers? If not, setting one fails, so nothing leads to
/// `enter` and `restore`.
pub const HANDLERS: bool = false;
pub const SIGTRAMP_BYTES: &[u8] = &[];

pub unsafe fn enter(_task: *mut Task, _action: &Action, _fault: Fault, _old_mask: u64) -> bool { false }
pub unsafe fn restore(_c: &TaskContext) -> Option<(TaskContext, u64)> { None }

/// The signal of Linux for a synchronous exception, from its reason.
pub fn fault(esr: u64, address: u64) -> Fault {
    const ALIGNMENT: u64 = 0x21;
    let class = esr >> 26;
    let (signum, code) = match class {
        0x20 | 0x24 | 0x25 if esr & 0x3F == ALIGNMENT => (7, 1), // SIGBUS
        // SIGSEGV, for code or data (0x25: used by the kernel): not allowed, or not there
        0x20 | 0x24 | 0x25 => (11, if esr & 0x3C == 0x0C { 2 } else { 1 }),
        0x22 | 0x26 => (7, 1),                            // SIGBUS: pc or sp is not aligned
        0x2C        => (8, 7),                            // SIGFPE
        0x30..=0x3C => (5, 1),                            // SIGTRAP
        _           => (4, 1),                            // SIGILL
    };
    Fault { signum, code, address, trap: class, error: esr }
}
