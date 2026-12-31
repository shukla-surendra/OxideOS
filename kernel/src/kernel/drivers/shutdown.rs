//! Ending the system: programs are asked to end, then the machine is switched
//! off or started again, which is each architecture's `power`.

use crate::kernel::arch::power::{poweroff, reboot};
use crate::kernel::serial::SERIAL_PORT;

/// What was asked for, and how far that is.
struct Ending { restart: bool, until: u64, containers: Option<crate::kernel::scheduler::Pid>, asked: bool }
static mut ENDING: Option<Ending> = None;

pub fn is_ending() -> bool { unsafe { (*(&raw const ENDING)).is_some() } }

/// Switch off, or start again, once programs had the time to save their work:
/// first containers, then all others. Asking a second time does it at once.
/// The main loop goes on meanwhile and calls `poll`.
pub fn request(restart: bool) {
    use crate::kernel::{programs, proc::{container, ids}, scheduler, timer};
    unsafe {
        if is_ending() { finish(restart); }
        SERIAL_PORT.write_str("OxideOS: asking programs to end...\n");
        // `oci` knows how each container wants to be asked, and kills those that
        // take over 10 seconds.
        let containers = if container::any() {
            programs::find("oci").and_then(|code| ids::as_system(|| scheduler::spawn_with(code, "oci", &[b"stop", b"--all"])).ok())
        } else { None };
        ENDING = Some(Ending { restart, until: timer::get_ticks() + 1500, containers, asked: false });
    }
}

/// Look at the power button, and go on with switching off.
pub fn poll() {
    use crate::kernel::{scheduler, timer};
    unsafe {
        #[cfg(target_arch = "x86_64")]
        if crate::kernel::arch::x86_64::acpi::power_button() {
            SERIAL_PORT.write_str("OxideOS: power button\n");
            // EC2 may press it more than once, which must not cut the first short.
            if !is_ending() { request(false); }
        }
        let Some(e) = &mut *(&raw mut ENDING) else { return };
        let late = timer::get_ticks() >= e.until;
        if !e.asked {
            if e.containers.is_some_and(scheduler::is_alive) && !late { return; }
            e.asked = true;
            e.until = timer::get_ticks() + 300;
            scheduler::ask_all_to_end();
        } else if late || !scheduler::any_left() {
            finish(e.restart);
        }
    }
}

fn finish(restart: bool) -> ! { if restart { reboot() } else { poweroff() } }
