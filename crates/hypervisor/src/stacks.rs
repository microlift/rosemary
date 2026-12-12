//! `ROSEMARY_HV_STACKS=<seconds>`: after that long, print every guest
//! thread's pending syscall and frame chain, to find where a guest waits.
//! Off unless set, since it reads registers on every syscall.
//!
//! `ROSEMARY_HV_BACKTRACE=<syscall>`: print the guest's frame chain each time
//! it makes that BSD syscall or Mach trap, to find which caller a divergent call comes
//! from.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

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
        // Most such calls take a path first; show it when it reads as one.
        let first = k.space().read_cstr(k.vcpu.reg(0), 1024).unwrap_or_default();
        let first = String::from_utf8(first).unwrap_or_default();
        eprintln!("[hv] {name}({first:?}) from:{}", k.guest_backtrace());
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

/// Start the watchdog that prints every process's table once the delay has passed.
pub fn start() {
    let Some(secs) = delay() else { return };
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(secs));
        crate::process::all().iter().for_each(|p| print(p));
    });
}

fn print(process: &Process) {
    let table = process.pending.lock().unwrap().clone();
    let threads = process.threads.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "[hv] pid {}: {} of {threads} threads in the kernel",
        process.pid,
        table.len()
    );
    for (tid, p) in table {
        let name = if (p.number as i32) < 0 {
            crate::syscall::names::mach((p.number as i32).unsigned_abs())
        } else {
            crate::syscall::names::bsd(p.number as u32)
        };
        eprintln!("[hv] thread {tid:#x} in {name}");
        let frames = crate::kernel::frame_chain(&mut process.space(), p.fp);
        for ret in [p.pc, p.lr].into_iter().chain(frames) {
            let symbol = crate::kernel::shared_cache_symbol(process, ret).unwrap_or_default();
            eprintln!("    {ret:#018x} {symbol}");
        }
    }
}

/// `ROSEMARY_HV_PROBE=<addr>[,<addr>...]`: print the guest's registers and
/// frame chain once when it reaches each address. Addresses are host shared
/// cache addresses, as LLDB shows them in a native process: the cache sits
/// at the same base in every process until reboot.
#[derive(Default)]
pub struct Probes {
    /// Guest address to the instruction a planted `brk` replaced.
    armed: Mutex<HashMap<u64, u32>>,
    planted: std::sync::atomic::AtomicBool,
}

/// `brk #PROBE_IMM`, the instruction a probe plants.
const PROBE_IMM: u32 = 0x9e0b;
const BRK: u32 = 0xd420_0000;
const BRK_IMM_SHIFT: u32 = 5;

fn probe_addresses() -> &'static [u64] {
    static ADDRESSES: OnceLock<Vec<u64>> = OnceLock::new();
    ADDRESSES.get_or_init(|| {
        let spec = std::env::var("ROSEMARY_HV_PROBE").unwrap_or_default();
        spec.split(',')
            .filter_map(|a| u64::from_str_radix(a.trim().trim_start_matches("0x"), 16).ok())
            .collect()
    })
}

/// Plant the probes once the shared cache is mapped.
pub fn plant_probes(k: &Kernel) {
    use std::sync::atomic::Ordering;
    if probe_addresses().is_empty() || k.process.probes.planted.load(Ordering::Relaxed) {
        return;
    }
    let Some(guest_base) = k.process.shared_region.lock().unwrap().map(|r| r.base) else {
        return;
    };
    unsafe extern "C" {
        fn _dyld_get_shared_cache_range(length: *mut usize) -> *const u8;
    }
    let mut length = 0;
    // SAFETY: valid out-pointer.
    let host_base = unsafe { _dyld_get_shared_cache_range(&mut length) } as u64;
    let mut armed = k.process.probes.armed.lock().unwrap();
    for &host in probe_addresses() {
        let Some(offset) = host.checked_sub(host_base).filter(|&o| o < length as u64) else {
            eprintln!("[hv] probe {host:#x} is not in the shared cache");
            continue;
        };
        let guest = guest_base + offset;
        let mut original = [0u8; 4];
        if k.space().copy_in(guest, &mut original).is_err() {
            eprintln!("[hv] probe {host:#x}: guest {guest:#x} is unmapped");
            continue;
        }
        write_instruction(k, guest, BRK | PROBE_IMM << BRK_IMM_SHIFT);
        armed.insert(guest, u32::from_le_bytes(original));
    }
    k.process.probes.planted.store(true, Ordering::Relaxed);
}

fn write_instruction(k: &Kernel, va: u64, insn: u32) {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *mut core::ffi::c_void, len: usize);
    }
    let mut space = k.space();
    let _ = space.copy_out(va, &insn.to_le_bytes(), crate::space::Access::Load);
    if let Ok(ipa) = space.touch(va, crate::space::Access::Load)
        && let Some(host) = space
            .phys()
            .host_ptr(ipa + (va & (crate::arm::page_size() - 1)))
    {
        // SAFETY: four bytes of a live pool page.
        unsafe { sys_icache_invalidate(host.cast(), 4) };
    }
}

/// Service a guest `brk` if it is a probe: report, restore the instruction
/// and resume there. Returns false for any other `brk`.
pub fn hit_probe(k: &Kernel, imm: u32) -> bool {
    if imm != PROBE_IMM {
        return false;
    }
    let pc = k.vcpu.sys(crate::hvf::sys::ELR_EL1);
    let Some(original) = k.process.probes.armed.lock().unwrap().remove(&pc) else {
        return false;
    };
    let symbol = crate::kernel::shared_cache_symbol(&k.process, pc).unwrap_or_default();
    eprintln!("[hv] probe at {symbol}\n{}", k.describe_state());
    write_instruction(k, pc, original);
    true
}
