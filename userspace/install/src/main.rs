#![no_std]
#![no_main]

use oxide_rt::{print_str, println, getchar, sleep_ms, exit};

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

/// Read a line from stdin (echo chars, handle backspace). Returns length.
fn read_line(buf: &mut [u8]) -> usize {
    let mut len = 0;
    loop {
        let b = getchar_blocking();
        if b == b'\n' || b == b'\r' {
            println!();
            break;
        }
        if b == 8 || b == 127 {
            if len > 0 {
                len -= 1;
                print_str("\x08 \x08");
            }
            continue;
        }
        if len < buf.len() - 1 {
            buf[len] = b;
            len += 1;
            let s = core::str::from_utf8(&buf[len-1..len]).unwrap_or("?");
            print_str(s);
        }
    }
    buf[len] = 0;
    len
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
    let len = read_line(&mut line);

    let update = updatable && &line[..len] == b"UPDATE";
    if !update && &line[..len] != b"YES" {
        println!("Aborted. No changes made.");
        exit(0);
    }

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
