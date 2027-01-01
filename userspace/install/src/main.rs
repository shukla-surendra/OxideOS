#![no_std]
#![no_main]

use oxide_rt::{account, print_str, println, getchar, sleep_ms, exit, write};

const SYS_INSTALL_QUERY: u64 = 433;
const SYS_INSTALL_BEGIN: u64 = 434;
const EBUSY: i64 = -16;
const MIN_MB: i64 = 145;

fn install_query() -> i64 {
    unsafe { oxide_rt::raw::syscall1(SYS_INSTALL_QUERY, 0) }
}

/// True if the target already holds an OxideOS install we can update.
fn can_update() -> bool {
    unsafe { oxide_rt::raw::syscall1(SYS_INSTALL_QUERY, 1) == 1 }
}

fn install_begin(keep_files: bool) -> i64 {
    unsafe { oxide_rt::raw::syscall1(SYS_INSTALL_BEGIN, keep_files as u64) }
}

/// Blocking read of one character.
fn getchar_blocking() -> u8 {
    loop {
        if let Some(c) = getchar() { return c; }
        sleep_ms(10);
    }
}

/// Read a line from stdin (echo chars if `show`, handle backspace). Returns length.
fn read_line(buf: &mut [u8], show: bool) -> usize {
    let mut len = 0;
    loop {
        let b = getchar_blocking();
        if b == b'\n' || b == b'\r' {
            println!();
            break;
        }
        if b == 8 || b == 127 {
            if len > 0 {
                // All bytes of a character that has several
                len -= 1;
                while len > 0 && buf[len] & 0xC0 == 0x80 { len -= 1; }
                if show { print_str("\x08 \x08"); }
            }
            continue;
        }
        if len < buf.len() - 1 {
            buf[len] = b;
            len += 1;
            if show { write(1, &[b]); }
        }
    }
    buf[len] = 0;
    len
}

/// Ask a question; the answer is in `buf`.
fn ask<'a>(question: &str, buf: &'a mut [u8], show: bool) -> &'a str {
    print_str(question);
    let len = read_line(buf, show);
    core::str::from_utf8(&buf[..len]).unwrap_or("").trim()
}

/// Who the new system will belong to. The kernel notes it, and writes it to the new disk.
fn ask_owner() {
    /// See `accounts::call` in the kernel.
    const PLAN: u64 = 11;
    const EEXIST: i64 = -17;
    let (mut a, mut b, mut c, mut d, mut e) = ([0u8; 32], [0u8; 101], [0u8; 257], [0u8; 257], [0u8; 64]);
    println!();
    println!("Who will use this computer? With no name, just Enter, the new");
    println!("system belongs to 'oxide' and starts without a password.");
    loop {
        println!();
        let name = ask("Name to log in with (small letters): ", &mut a, true);
        if name.is_empty() { account(PLAN, &[""]); return; }
        let full = ask("Your full name, or nothing: ", &mut b, true);
        // Not through `ask`: blanks at the ends are part of a password.
        let len = loop {
            print_str("Password, or nothing to start without one: ");
            let len = read_line(&mut c, false);
            if len == 0 { break 0; }
            print_str("The same again: ");
            if read_line(&mut d, false) == len && c[..len] == d[..len] { break len; }
            println!("They are not the same.");
        };
        let Ok(password) = core::str::from_utf8(&c[..len]) else { continue };
        let host = match ask("Name of this computer [oxideos]: ", &mut e, true) { "" => "oxideos", host => host };
        match account(PLAN, &[name, full, password, host]) {
            0 => return,
            EEXIST => println!("That name is taken by the system."),
            _ => {
                println!("That is not possible. The name to log in with has small letters, digits,");
                println!("- and _, and begins with a letter; the computer's has letters, digits and -.");
            }
        }
    }
}

fn fmt_mb(sectors: i64) -> (i64, i64) {
    let mb = sectors / 2048;
    (mb, sectors)
}

#[no_mangle]
pub extern "C" fn oxide_main() {
    println!();
    println!("+-------------------------------------------+");
    println!("|          OxideOS Installer  v0.1          |");
    println!("+-------------------------------------------+");
    println!();

    // Query the secondary disk
    let sectors = install_query();
    if sectors == EBUSY {
        println!("ERROR: The second disk holds the files of the system");
        println!("you are running now, so it can't be erased.");
        println!();
        println!("To install, attach a different disk in its place and");
        println!("start from the ISO again.");
        exit(1);
    }
    if sectors <= 0 {
        println!("ERROR: No secondary disk detected.");
        println!();
        println!("In VirtualBox/QEMU, attach a blank HDD as the");
        println!("second IDE disk (IDE secondary slave) and");
        println!("reboot, then run /bin/install again.");
        exit(1);
    }

    let (mb, _) = fmt_mb(sectors);
    println!("Target disk: {} MB  ({} sectors)", mb, sectors);
    if mb < MIN_MB {
        println!("ERROR: The disk is too small. {} MB is the minimum.", MIN_MB);
        exit(1);
    }
    println!();
    let updatable = can_update();
    if updatable {
        println!("OxideOS is already installed on this disk.");
        println!("Type UPDATE to replace the system and keep your files.");
        println!();
        println!("Or type YES to erase everything and start over:");
    } else {
        println!("This will write OxideOS to the second disk:");
    }
    println!("  Partition 1  (64 MB, FAT32) - boot partition");
    println!("  Partition 2  (64 MB, FAT16) - data partition (/disk)");
    println!("  Partition 3  (the rest, ext2) - your files (/)");
    println!();
    println!("WARNING: ALL existing data on the target disk");
    println!("         will be permanently erased!");
    println!();
    print_str(if updatable {
        "Type UPDATE or YES, anything else to abort: "
    } else {
        "Type YES to continue, anything else to abort: "
    });

    let mut line = [0u8; 16];
    let len = read_line(&mut line, true);

    let update = updatable && &line[..len] == b"UPDATE";
    if !update && &line[..len] != b"YES" {
        println!("Aborted. No changes made.");
        exit(0);
    }

    if !update { ask_owner(); }

    println!();
    println!("{}", if update { "Updating OxideOS..." } else { "Installing OxideOS..." });
    let result = install_begin(update);

    if result < 0 {
        println!();
        println!("INSTALLATION FAILED  (error code: {})", result);
        println!();
        println!("The disk may be in an incomplete state.");
        println!("Do NOT boot from it. Try again or check");
        println!("the serial log for details.");
        if update { println!("Your files were not touched."); }
        exit(1);
    }

    println!("  Boot partition written (Limine + kernel)");
    if !update { println!("  /disk and / created (FAT16, ext2)"); }
    println!("  Partition table + BIOS boot code written");
    println!();
    println!("+-------------------------------------------+");
    println!("|     Done! OxideOS is on the disk.         |");
    println!("+-------------------------------------------+");
    println!();
    println!("Next steps:");
    println!("  1. Shut down this VM");
    println!("  2. Remove the OxideOS ISO/CD from the VM settings");
    println!("  3. Ensure the target disk is set as the primary boot device");
    println!("  4. Start the VM - OxideOS will boot from disk");
    println!();

    exit(0);
}
