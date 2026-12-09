//! Waits and wakes keyed by a guest address (`ulock`, `psynch`), forwarded to
//! the host kernel on the host address of the guest word.
//!
//! Guest pages are host memory, so every guest thread naming a word reaches
//! the same host address while it stays mapped, and the host kernel's queues,
//! timeouts and priority inheritance (guest thread ports are host thread
//! ports) apply unchanged.

use crate::kernel::Kernel;
use crate::numbers::bsd;
use crate::space::{Access, Fault};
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

/// Forward a wait or wake call, or `None` if `number` is not one.
pub fn forward(k: &Kernel, number: u32, a: &Args) -> Option<SysResult> {
    let addresses = address_args(number);
    if addresses.is_empty() {
        return None;
    }
    let mut args = a.x;
    for &i in addresses {
        if args[i] == 0 {
            // psynch passes no mutex for some condition variable operations.
            continue;
        }
        match host_address(k, args[i]) {
            Ok(host) => args[i] = host,
            // A private wake hashes the address without touching memory, so
            // an unmapped word just has no waiters.
            Err(_) if number == bsd::SYS_ulock_wake => return Some(Err(libc::ENOENT)),
            Err(_) => return Some(Err(libc::EFAULT)),
        }
    }
    // SAFETY: every address argument now points at live host memory backing
    // the guest's word; the rest are scalars.
    Some(unsafe { host_syscall(number, &args) }.map(|x0| (x0, 0)))
}

/// The host address of guest `va`, populating its page if needed.
pub(crate) fn host_address(k: &Kernel, va: u64) -> Result<u64, Fault> {
    let mut space = k.space();
    let page = space.touch(va, Access::Read)?;
    let host = space.phys.host_ptr(page).ok_or(Fault::Unmapped(va))?;
    Ok(host as u64 + (va & (crate::arm::PAGE_SIZE - 1)))
}

/// Make BSD syscall `number` on the host exactly as the guest made it,
/// returning x0 or the errno the carry flag reported. Going around libc
/// keeps `ULF_NO_ERRNO`'s negative results apart from carry-flag errors.
///
/// # Safety
/// Pointer arguments must be valid for what the call does with them.
unsafe fn host_syscall(number: u32, args: &[u64; 8]) -> Result<u64, i32> {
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
