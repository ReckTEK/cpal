//! Real-time priority for threads on Linux: who has it, a request for one that has none, and stepping down from it.
//!
//! The kernel gives the priority to a user with an `rtprio` limit or the right to set priorities, and a desktop user has
//! neither. For him a service raises the thread: rtkit, over the system's message bus, or the desktop portal, over his own
//! bus, which is the way out of a sandbox. [`raise`] asks them in that order.
//!
//! Whoever raises it, a real-time thread that computes for 200 ms without a sleep ends the program (`RLIMIT_RTTIME`). The
//! services insist on that limit, since such a thread could freeze the computer.

mod bus;
#[cfg(any(feature = "jack", feature = "pipewire", feature = "pulseaudio"))]
mod raiser;

use std::io;

pub use bus::{Service, ask};
#[cfg(any(feature = "jack", feature = "pipewire"))]
pub(crate) use raiser::LIBRARY_RAISES;
#[cfg(any(feature = "jack", feature = "pipewire", feature = "pulseaudio"))]
pub(crate) use raiser::Raiser;

use crate::{Error, ErrorKind};

/// The priority asked of the kernel: what PipeWire gives the sound threads of its clients.
const PRIORITY: libc::c_int = 83;
/// Threads and programs that a real-time thread starts are ordinary ones.
const RESET_ON_FORK: libc::c_int = 0x4000_0000;
/// How long a real-time thread may compute without a sleep, in microseconds: what the services allow.
const RUNAWAY_MICROS: libc::rlim_t = 200_000;

/// The calling thread, as the kernel numbers it. One system call that waits for nothing.
pub fn current_thread() -> i32 {
    // SAFETY: takes no arguments and cannot fail.
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

/// Whether a thread of this process has a real-time priority now. `None` when there is no such thread any more.
pub fn is_real_time(thread: i32) -> Option<bool> {
    // SAFETY: only reads, and every number is a valid question.
    let policy = unsafe { libc::syscall(libc::SYS_sched_getscheduler, thread) } as libc::c_int;
    if policy < 0 {
        return None;
    }
    let policy = policy & !RESET_ON_FORK;
    Some(policy == libc::SCHED_FIFO || policy == libc::SCHED_RR || policy == libc::SCHED_DEADLINE)
}

/// Raises a thread of this process to real-time priority, by the first way that works; the error says what each answered.
///
/// It takes the time of a few messages, and a second for a service that says nothing, so it is not for the thread that plays.
/// From then on the thread must not compute for 200 ms without a sleep: the kernel ends the program.
pub fn raise(thread: i32) -> Result<(), Error> {
    if is_real_time(thread) == Some(true) {
        return Ok(());
    }
    let mut answers = match ask_kernel(thread) {
        Ok(()) => return Ok(()),
        Err(why) => format!("the kernel: {why}"),
    };
    for service in [Service::Rtkit, Service::Portal] {
        match bus::connect(service).and_then(|bus| ask(service, bus, thread)) {
            Ok(()) => return Ok(()),
            Err(why) => answers.push_str(&format!("; {service}: {why}")),
        }
    }
    Err(Error::with_message(
        ErrorKind::RealtimeDenied,
        format!("a sound thread has no real-time priority ({answers})"),
    ))
}

/// Takes the real-time priority from a thread of this process, which goes on at the priority every thread starts with. A
/// user may do that to his own threads from any other, whatever they are doing.
pub fn step_down(thread: i32) -> io::Result<()> {
    set_policy(thread, libc::SCHED_OTHER, 0)
}

fn ask_kernel(thread: i32) -> io::Result<()> {
    set_policy(thread, libc::SCHED_FIFO, PRIORITY).or_else(|refusal| {
        // A user's own limit may be lower.
        match highest_allowed() {
            limit @ 1..PRIORITY => set_policy(thread, libc::SCHED_FIFO, limit),
            _ => Err(refusal),
        }
    })?;
    limit_runaways(false)
}

fn set_policy(thread: i32, policy: libc::c_int, priority: libc::c_int) -> io::Result<()> {
    // SAFETY: a zeroed parameter block is a valid one; it is plain numbers.
    let mut param: libc::sched_param = unsafe { std::mem::zeroed() };
    param.sched_priority = priority;
    // SAFETY: the parameter block is live for the call, and the kernel checks the thread's number.
    let answer = unsafe {
        libc::syscall(
            libc::SYS_sched_setscheduler,
            thread,
            policy | RESET_ON_FORK,
            &raw const param,
        )
    };
    if answer == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The highest real-time priority this user may take; 0 for none.
fn highest_allowed() -> libc::c_int {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the kernel fills the struct, which is live for the call.
    unsafe { libc::getrlimit(libc::RLIMIT_RTPRIO, &raw mut limit) };
    libc::c_int::try_from(limit.rlim_cur).unwrap_or(libc::c_int::MAX)
}

/// Has the kernel end this process when one of its real-time threads computes for [`RUNAWAY_MICROS`] without a sleep; a
/// tighter limit stays. `for_good`: in a way that nobody can take back, which is what the services look at.
fn limit_runaways(for_good: bool) -> io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the kernel fills the struct, which is live for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_RTTIME, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if for_good {
        limit.rlim_max = limit.rlim_max.min(RUNAWAY_MICROS);
    }
    limit.rlim_cur = limit.rlim_cur.min(RUNAWAY_MICROS).min(limit.rlim_max);
    // SAFETY: the kernel reads the struct, which is live for the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_RTTIME, &raw const limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
