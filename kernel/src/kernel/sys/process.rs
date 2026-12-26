//! What Linux programs ask and set about themselves: user ids, names,
//! priorities, processors. There is one user and one processor, so much of it
//! has a fixed answer.

use super::linux::{bytes, put};
use crate::kernel::fs::EINVAL;
use crate::kernel::scheduler::{CURRENT_TASK_IDX, SCHED};
use crate::kernel::user_mode::TaskContext;

const EFAULT: i64 = -14;

/// What `getuid` and `getgid` say, too.
const USER: u32 = 1000;

/// Make the call `c` asks for. `None`: it is not one of these.
pub unsafe fn call(c: &TaskContext) -> Option<i64> {
    let (a, b, d) = (c.rdi, c.rsi, c.rdx);
    let store = |r: Result<(), i64>| r.err().unwrap_or(0);
    Some(unsafe { match c.rax {
        // getresuid, getresgid: real, effective, saved
        118 | 120 => store([a, b, d].into_iter().try_for_each(|p| put(p, USER))),
        157 => control(a, b),
        247 => super::syscall::linux_waitid(a, b as i32, d, c.r10),
        // clock_getres: time comes in ticks of the timer
        229 => if b == 0 { 0 } else { store(put(b, [0i64, 10_000_000])) },
        // readahead, fadvise, mlock and its relatives, ioprio_set, ioprio_get
        187 | 221 | 149..=152 | 325 | 251 | 252 => 0,
        // Nice values are accepted; a raw getpriority of 20 means nice 0.
        140 => 20,
        141 => 0,
        // sched_setparam, sched_getparam, sched_setscheduler, sched_getscheduler
        142 | 144 | 145 => 0,
        143 => store(put(b, 0u32)),
        // sched_get_priority_max and _min; real-time policies have a range
        146 => if matches!(a, 1 | 2) { 99 } else { 0 },
        147 => if matches!(a, 1 | 2) { 1 } else { 0 },
        // sched_setaffinity, sched_getaffinity: the first processor
        203 => 0,
        204 if b < 8 || b % 8 != 0 => EINVAL,
        204 => put(d, 1u64).err().unwrap_or(8),
        // getcpu
        309 => store([a, b].into_iter().filter(|&p| p != 0).try_for_each(|p| put(p, 0u32))),
        _ => return None,
    } })
}

/// `prctl`.
unsafe fn control(option: u64, arg: u64) -> i64 {
    unsafe {
        let task = &raw mut (*(&raw mut SCHED)).tasks[CURRENT_TASK_IDX];
        match option {
            // Signal when the parent ends (not sent), dumpable, timer slack,
            // no new privileges, may be traced by
            1 | 4 | 29 | 38 | 0x5961_6d61 => 0,
            3 | 39 => 1,
            30 => 50_000,
            // The name of the thread.
            15 => {
                let Some(name) = super::syscall::user_string(arg) else { return EFAULT };
                let name = &name[..name.len().min(15)];
                (*task).name = [0; 16];
                (&mut (*task).name)[..name.len()].copy_from_slice(name);
                (*task).name_len = name.len();
                0
            }
            16 => match bytes(arg, 16) {
                Ok(to) => { to.copy_from_slice(&(*task).name); to[15] = 0; 0 }
                Err(e) => e,
            },
            21 => 0, // seccomp is off
            _ => EINVAL,
        }
    }
}
