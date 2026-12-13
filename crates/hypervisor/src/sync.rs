//! Waits and wakes keyed by a guest address (`ulock`, `psynch`), forwarded to
//! the host kernel on the host address of the guest word.
//!
//! Guest pages are host memory, so every guest thread naming a word reaches
//! the same host address while it stays mapped, and the host kernel's queues,
//! timeouts and priority inheritance (guest thread ports are host thread
//! ports) apply unchanged.

use crate::kernel::Kernel;
use crate::numbers::{bsd, mach};
use crate::space::{Access, Fault, GuestSpace};
use crate::syscall::{Args, SysResult};

/// Which arguments of each wait or wake call are guest addresses.
const fn address_args(number: u32) -> &'static [usize] {
    match number {
        bsd::SYS_ulock_wait | bsd::SYS_ulock_wait2 | bsd::SYS_ulock_wake => &[1],
        // (cv, cvlsgen, cvugen, mutex, ...)
        bsd::SYS_psynch_cvwait => &[0, 3],
        // (cv, cvlsgen, cvugen, flags | thread port, mutex, ...)
        bsd::SYS_psynch_cvbroad | bsd::SYS_psynch_cvsignal => &[0, 4],
        bsd::SYS_psynch_mutexwait
        | bsd::SYS_psynch_mutexdrop
        | bsd::SYS_psynch_cvclrprepost
        | bsd::SYS_psynch_rw_rdlock
        | bsd::SYS_psynch_rw_wrlock
        | bsd::SYS_psynch_rw_unlock
        | bsd::SYS_psynch_rw_longrdlock
        | bsd::SYS_psynch_rw_yieldwrlock
        | bsd::SYS_psynch_rw_upgrade
        | bsd::SYS_psynch_rw_downgrade
        | bsd::SYS_psynch_rw_unlock2 => &[0],
        _ => &[],
    }
}

/// Waits that take only scalars and port names, which forward unchanged.
const fn scalar_wait(number: u32) -> bool {
    matches!(
        number,
        bsd::SYS___semwait_signal | bsd::SYS___semwait_signal_nocancel
    )
}

/// Whether `number` waits, as opposed to waking or dropping a lock.
pub fn waits(number: u32) -> bool {
    scalar_wait(number)
        || !matches!(
            number,
            bsd::SYS_ulock_wake
                | bsd::SYS_psynch_mutexdrop
                | bsd::SYS_psynch_cvbroad
                | bsd::SYS_psynch_cvsignal
                | bsd::SYS_psynch_cvclrprepost
                | bsd::SYS_psynch_rw_unlock
                | bsd::SYS_psynch_rw_unlock2
        ) && !address_args(number).is_empty()
}

/// Forward a wait or wake call, or `None` if `number` is not one.
pub fn forward(k: &Kernel, number: u32, a: &Args) -> Option<SysResult> {
    let addresses = address_args(number);
    if addresses.is_empty() && !scalar_wait(number) {
        return None;
    }
    let mut args = a.x;
    // A waiter's words stay on their pages until it returns.
    let pin = waits(number);
    if !addresses.is_empty() {
        let mut space = k.space();
        for (n, &i) in addresses.iter().enumerate() {
            let va = a.x[i];
            if va == 0 {
                // psynch passes no mutex for some condition variable operations.
                continue;
            }
            match resolve_address(&mut space, va, pin) {
                Ok(host) => args[i] = host,
                Err(_) => {
                    if pin {
                        unpin_addresses(&mut space, a, &addresses[..n]);
                    }
                    // A private wake hashes the address without touching memory.
                    return Some(Err(if number == bsd::SYS_ulock_wake {
                        libc::ENOENT
                    } else {
                        libc::EFAULT
                    }));
                }
            }
        }
    }
    // SAFETY: every address argument now points at live host memory backing
    // the guest's word; the rest are scalars.
    let result = unsafe { host_syscall(number, &args) }.map(|x0| (x0, 0));
    if pin && !addresses.is_empty() {
        unpin_addresses(&mut k.space(), a, addresses);
    }
    Some(result)
}

fn unpin_addresses(space: &mut GuestSpace, args: &Args, addresses: &[usize]) {
    for &i in addresses {
        if args.x[i] != 0 {
            space.unpin(args.x[i]);
        }
    }
}

/// Mach traps that take only scalars and port names, which the guest
/// shares with the host process, so they forward unchanged. The flag says
/// whether the trap can block.
fn scalar_mach_trap(trap: u32) -> Option<bool> {
    match trap {
        mach::semaphore_signal_trap
        | mach::semaphore_signal_all_trap
        | mach::semaphore_signal_thread_trap
        | mach::swtch_pri
        | mach::swtch => Some(false),
        mach::semaphore_wait_trap
        | mach::semaphore_wait_signal_trap
        | mach::semaphore_timedwait_trap
        | mach::semaphore_timedwait_signal_trap
        | mach::thread_switch
        | mach::mach_wait_until_trap => Some(true),
        _ => None,
    }
}

/// Forward a scalar Mach trap, or `None` if `trap` is not one.
pub fn forward_mach(k: &mut Kernel, trap: u32, a: &Args) -> Option<u64> {
    let blocks = scalar_mach_trap(trap)?;
    // SAFETY: the trap's arguments are scalars and port names only.
    let call = |_: &mut Kernel| unsafe { host_mach_trap(trap, &a.x) };
    Some(if blocks {
        crate::workq::blocking(k, call)
    } else {
        call(k)
    })
}

/// Make Mach trap `trap` on the host, returning its `kern_return_t`.
///
/// # Safety
/// Pointer arguments must be valid for what the trap does with them.
pub(crate) unsafe fn host_mach_trap(trap: u32, args: &[u64; 8]) -> u64 {
    let x0: u64;
    // SAFETY: Mach traps are `svc #0x80` with a negative x16; the caller
    // vouches for the arguments.
    unsafe {
        core::arch::asm!(
            "svc #0x80",
            inlateout("x0") args[0] => x0,
            in("x1") args[1],
            in("x2") args[2],
            in("x3") args[3],
            in("x4") args[4],
            in("x5") args[5],
            in("x6") args[6],
            in("x7") args[7],
            in("x16") -i64::from(trap),
            clobber_abi("C"),
        );
    }
    x0
}

/// Resolve a guest word, optionally pinning it until the caller unpins it.
fn resolve_address(space: &mut GuestSpace, va: u64, pin: bool) -> Result<u64, Fault> {
    let page = if pin {
        space.pin(va)?
    } else {
        space.touch(va, Access::Read)?
    };
    let host = space.phys().host_ptr(page).ok_or(Fault::Unmapped(va));
    if pin && host.is_err() {
        space.unpin(va);
    }
    Ok(host? as u64 + (va & (crate::arm::page_size() - 1)))
}

/// The host address of guest `va`, populating its page if needed.
pub(crate) fn host_address(k: &Kernel, va: u64) -> Result<u64, Fault> {
    resolve_address(&mut k.space(), va, false)
}

/// Make BSD syscall `number` on the host exactly as the guest made it,
/// returning x0 or the errno the carry flag reported. Going around libc
/// keeps `ULF_NO_ERRNO`'s negative results apart from carry-flag errors.
///
/// # Safety
/// Pointer arguments must be valid for what the call does with them.
pub(crate) unsafe fn host_syscall(number: u32, args: &[u64; 8]) -> Result<u64, i32> {
    let (x0, carry): (u64, u64);
    // SAFETY: `svc #0x80` with x16 is the Darwin syscall ABI; the caller vouches
    // for the arguments. Everything the C ABI may clobber is declared so.
    unsafe {
        core::arch::asm!(
            "svc #0x80",
            "cset x9, cs",
            lateout("x9") carry,
            inlateout("x0") args[0] => x0,
            in("x1") args[1],
            in("x2") args[2],
            in("x3") args[3],
            in("x4") args[4],
            in("x5") args[5],
            in("x6") args[6],
            in("x7") args[7],
            in("x16") u64::from(number),
            clobber_abi("C"),
        );
    }
    if carry != 0 { Err(x0 as i32) } else { Ok(x0) }
}
