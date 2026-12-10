//! `ROSEMARY_HV_STACKS=<seconds>`: after that long, print every guest
//! thread's pending syscall and frame chain, to find where a guest waits.
//! Off unless set, since it reads registers on every syscall.
//!
//! `ROSEMARY_HV_BACKTRACE=<syscall>`: print the guest's frame chain each time
//! it makes that BSD syscall or Mach trap, to find which caller a divergent call comes
//! from.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use crate::kernel::{Kernel, Process};

/// Registers of a guest thread inside a syscall: number, pc, lr, fp.
#[derive(Clone, Copy)]
pub struct Pending {
    number: u64,
    pc: u64,
    lr: u64,
    fp: u64,
}

pub type Table = Mutex<HashMap<u64, Pending>>;

/// The dump delay, if one was asked for.
pub fn delay() -> Option<u64> {
    static DELAY: OnceLock<Option<u64>> = OnceLock::new();
    *DELAY.get_or_init(|| std::env::var("ROSEMARY_HV_STACKS").ok()?.parse().ok())
}

fn host_thread_id() -> u64 {
    let mut tid = 0;
    // SAFETY: valid out-pointer; the current thread.
    unsafe { libc::pthread_threadid_np(0, &mut tid) };
    tid
}

/// The BSD syscall to print backtraces for, if one was asked for.
fn backtrace_name() -> Option<&'static str> {
    static NAME: OnceLock<Option<String>> = OnceLock::new();
    NAME.get_or_init(|| std::env::var("ROSEMARY_HV_BACKTRACE").ok())
        .as_deref()
}

/// Under `ROSEMARY_HV_BACKTRACE`, print where the guest made the syscall or
/// Mach trap `name` names, if it is the one asked for.
pub fn backtrace_if_asked(k: &Kernel, name: impl FnOnce() -> String) {
    let Some(wanted) = backtrace_name() else {
        return;
    };
    let name = name();
    if name == wanted {
        eprintln!("[hv] {name} from:{}", k.guest_backtrace());
    }
}

/// Record this thread entering syscall `number`, or (with `None`) leaving it.
pub fn note(k: &Kernel, number: Option<u64>) {
    if delay().is_none() {
        return;
    }
    let mut table = k.process.pending.lock().unwrap();
    match number {
        Some(number) => {
            let pending = Pending {
                number,
                pc: k.vcpu.sys(crate::hvf::sys::ELR_EL1),
                lr: k.vcpu.reg(30),
                fp: k.vcpu.reg(29),
            };
            table.insert(host_thread_id(), pending);
        }
        None => {
            table.remove(&host_thread_id());
        }
    }
}

/// Start the watchdog that prints the table once the delay has passed.
pub fn start(process: &Arc<Process>) {
    let Some(secs) = delay() else { return };
    let process = Arc::clone(process);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(secs));
        let table = process.pending.lock().unwrap().clone();
        for (tid, p) in table {
            let name = if (p.number as i32) < 0 {
                crate::syscall::names::mach((p.number as i32).unsigned_abs())
            } else {
                crate::syscall::names::bsd(p.number as u32)
            };
            eprintln!("[hv] thread {tid:#x} in {name}");
            let frames = crate::kernel::frame_chain(&mut process.space(), p.fp);
            for ret in [p.pc, p.lr].into_iter().chain(frames) {
                let symbol = crate::kernel::shared_cache_symbol(&process, ret).unwrap_or_default();
                eprintln!("    {ret:#018x} {symbol}");
            }
        }
    });
}
