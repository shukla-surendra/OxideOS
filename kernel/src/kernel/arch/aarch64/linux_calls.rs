//! System calls of Linux programs on ARM (`svc #0`): from ARM's numbers, order of
//! arguments and flags to those of x86-64, which the shared code has.

use crate::kernel::sys::linux_entry::{self, Call};
use crate::kernel::user_mode::TaskContext;

/// The number on x86-64 for each on ARM. 0: we know none, but for `READ`.
#[rustfmt::skip]
static NUMBERS: [u16; 295] = [
    0, 0, 0, 0, 0, 188, 189, 190, 191, 192, // 0
    193, 194, 195, 196, 197, 198, 199, 79, 0, 290, // 10
    291, 233, 281, 32, 292, 72, 294, 254, 255, 16, // 20
    251, 252, 73, 259, 258, 263, 266, 265, 264, 166, // 30
    165, 155, 0, 137, 138, 76, 77, 285, 269, 80, // 40
    81, 161, 91, 268, 260, 93, 257, 3, 153, 293, // 50
    0, 217, 8, 0, 1, 19, 20, 17, 18, 295, // 60
    296, 40, 270, 271, 289, 278, 275, 276, 267, 262, // 70
    5, 162, 74, 75, 277, 283, 286, 287, 280, 0, // 80
    125, 126, 135, 60, 231, 247, 218, 272, 202, 273, // 90
    274, 35, 36, 38, 0, 0, 0, 222, 224, 225, // 100
    223, 226, 227, 228, 229, 230, 103, 101, 142, 144, // 110
    145, 143, 203, 204, 24, 146, 147, 148, 219, 62, // 120
    200, 234, 131, 130, 13, 14, 127, 128, 129, 15, // 130
    141, 140, 169, 114, 106, 113, 105, 117, 118, 119, // 140
    120, 122, 123, 100, 109, 121, 124, 112, 115, 116, // 150
    63, 170, 171, 97, 160, 98, 95, 157, 309, 96, // 160
    164, 159, 39, 110, 102, 107, 104, 108, 186, 99, // 170
    0, 0, 0, 0, 0, 0, 68, 71, 70, 69, // 180
    64, 66, 220, 65, 29, 31, 30, 67, 41, 53, // 190
    49, 50, 43, 42, 51, 52, 44, 45, 54, 55, // 200
    48, 46, 47, 187, 12, 11, 25, 0, 0, 0, // 210
    56, 59, 9, 221, 0, 0, 10, 26, 149, 150, // 220
    151, 152, 27, 28, 0, 0, 0, 0, 0, 0, // 230
    0, 0, 288, 299, 0, 0, 0, 0, 0, 0, // 240
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 250
    61, 302, 0, 0, 0, 0, 0, 306, 0, 307, // 260
    0, 0, 0, 0, 0, 0, 316, 317, 318, 319, // 270
    0, 322, 0, 324, 325, 326, 327, 328, 0, 0, // 280
    0, 332, 0, 334, 0, // 290
];
const READ: u64 = 63;

/// See `linux_entry::answer_quickly`.
pub unsafe fn answer_quickly(ctx: &TaskContext) -> Option<i64> {
    let number = match ctx.call_number() { READ => 0, n => *NUMBERS.get(n as usize)? as u64 };
    if number == 0 && ctx.call_number() != READ { return None; }
    unsafe { linux_entry::answer_quickly(number, core::array::from_fn(|n| ctx.arg(n))) }
}

pub unsafe fn enter(ctx: TaskContext) -> i64 {
    let given = ctx.call_number();
    let number = match given {
        READ => 0,
        // From here on all processors have the same. Ours are from 1000.
        424.. => given,
        n => match NUMBERS.get(n as usize) {
            Some(&n) if n != 0 => n as u64,
            _ => {
                crate::kernel::serial::SERIAL_PORT.write_fmt(format_args!("[sys] no such Linux call on ARM: {given}\n"));
                return -38; // ENOSYS
            }
        },
    };
    let mut args = core::array::from_fn(|n| ctx.arg(n));
    match number {
        56  => args.swap(3, 4), // clone: the thread pointer comes before the child's id
        257 => args[2] = open_flags(args[2]),
        _   => {}
    }
    unsafe { linux_entry::enter(Call { ctx, number, args }) }
}

/// Four flags of `open` have other bits here.
fn open_flags(arm: u64) -> u64 {
    const DIRECTORY: u64 = 0x4000;
    const NOFOLLOW:  u64 = 0x8000;
    const DIRECT:    u64 = 0x1_0000;
    const LARGEFILE: u64 = 0x2_0000;
    let to = |bit: u64, x86: u64| if arm & bit != 0 { x86 } else { 0 };
    arm & !(DIRECTORY | NOFOLLOW | DIRECT | LARGEFILE)
        | to(DIRECTORY, 0x1_0000) | to(NOFOLLOW, 0x2_0000) | to(DIRECT, 0x4000) | to(LARGEFILE, 0x8000)
}
