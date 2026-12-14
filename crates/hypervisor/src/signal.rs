//! Signals, delivered as xnu's arm64 `sendsig` does: a frame on the guest's
//! stack and a jump to the trampoline its `sigaction` registered, undone by
//! `sigreturn`. One a thread did not raise itself waits in its
//! [`Control`](crate::suspend::Control) until it is next about to run guest code.

use std::sync::Mutex;

use crate::arm::spsr;
use crate::hvf::{HV_REG_FPCR, HV_REG_FPSR, HV_SIMD_FP_REGS, sys};
use crate::kernel::Kernel;
use crate::space::{Access, Fault};
use crate::syscall::{Args, EJUSTRETURN, SysResult, copy_in, copy_out};

/// Signal numbers are 1 to `NSIG - 1`.
pub const NSIG: usize = 32;
const SIGKILL: usize = 9;
const SIGSTOP: usize = 17;

pub(crate) const TRAP_BRKPT: i32 = 1;
pub(crate) const ILL_ILLOPC: i32 = 1;

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

const SA_ONSTACK: i32 = 0x1;
const SA_RESETHAND: i32 = 0x4;
const SA_RESTART: i32 = 0x2;
const SA_NODEFER: i32 = 0x10;
const SA_SIGINFO: i32 = 0x40;
/// `SA_VALIDATE_SIGRETURN_FROM_SIGTRAMP`, which libc adds to every `sigaction` and
/// xnu does not report back.
const SA_VALIDATE_SIGRETURN: i32 = 0x400;
const SA_NOCLDWAIT: i32 = 0x20;
const SIGCHLD: usize = 20;
/// `si_code` of a signal `kill` sent.
const SI_USER: i32 = 0x10001;
const SIGINFO_PID: usize = 12;
const SIGINFO_UID: usize = 16;

const SIG_BLOCK: i32 = 1;
const SIG_UNBLOCK: i32 = 2;
const SIG_SETMASK: i32 = 3;

const SS_ONSTACK: i32 = 0x1;
const SS_DISABLE: i32 = 0x4;
const MINSIGSTKSZ: u64 = 32768;

/// `sigtramp` styles: handler(sig), or handler(sig, info, uctx).
const UC_TRAD: u64 = 1;
const UC_FLAVOR: u64 = 30;
/// `sigreturn` styles that only tell the kernel the thread left its
/// alternate stack; the stack in use is worked out from `sp` here instead.
const UC_SET_ALT_STACK: i32 = 0x4000_0000;
const UC_RESET_ALT_STACK: i32 = 0x8000_0000_u32 as i32;

const SEGV_MAPERR: i32 = 1;
const BUS_ADRERR: i32 = 2;
/// Mach `EXC_BAD_ACCESS`, recorded in the exception state.
const EXC_BAD_ACCESS: u32 = 1;
/// `__DARWIN_ARM_THREAD_STATE64_FLAGS_NO_PTRAUTH`: pc and lr are unsigned,
/// as they are with pointer authentication disabled.
const THREAD_STATE64_NO_PTRAUTH: u32 = 0x1;

/// The arm64 ABI's red zone below `sp`, which a frame must not overwrite.
const RED_ZONE: u64 = 128;

/// `struct __sigaction` as `sigaction` reads it, and `struct sigaction` as
/// it writes the old action back.
const USER_SIGACTION_SIZE: usize = 24;
const SIGACTION_SIZE: usize = 16;
/// `struct user64_sigaltstack`.
const SIGALTSTACK_SIZE: usize = 24;

/// `user64_siginfo_t`: signo, errno, code, pid, uid, status, then `si_addr`.
const SIGINFO_SIZE: usize = 104;
const SIGINFO_ADDR: usize = 24;
/// `struct user_ucontext64`.
const UCONTEXT_SIZE: usize = 56;
const UC_ONSTACK: usize = 0;
const UC_SIGMASK: usize = 4;
const UC_STACK: usize = 8;
const UC_MCSIZE: usize = 40;
const UC_MCONTEXT: usize = 48;
/// `struct __darwin_mcontext64`: exception state (16 bytes), thread state
/// (x0-x28, fp, lr, sp, pc, cpsr, flags) and NEON state (q0-q31, fpsr, fpcr).
const MCONTEXT_SIZE: usize = 816;
const MC_FAR: usize = 0;
const MC_ESR: usize = 8;
const MC_EXCEPTION: usize = 12;
const MC_X: usize = 16;
const MC_SP: usize = MC_X + 31 * 8;
const MC_PC: usize = MC_SP + 8;
const MC_CPSR: usize = MC_PC + 8;
const MC_FLAGS: usize = MC_CPSR + 4;
const MC_Q: usize = 288;
const MC_FPSR: usize = MC_Q + 32 * 16;
const MC_FPCR: usize = MC_FPSR + 4;

/// The frame pushed for a handler: a frame record (the interrupted fp and
/// pc, so backtraces cross the handler), siginfo, ucontext and mcontext,
/// each 16-byte aligned.
const FRAME_SIGINFO: usize = 16;
const FRAME_UCONTEXT: usize = FRAME_SIGINFO + SIGINFO_SIZE.next_multiple_of(16);
const FRAME_MCONTEXT: usize = FRAME_UCONTEXT + UCONTEXT_SIZE.next_multiple_of(16);
const FRAME_SIZE: usize = FRAME_MCONTEXT + MCONTEXT_SIZE;

pub(crate) fn sigmask(signo: usize) -> u32 {
    1 << (signo - 1)
}

/// Signals no mask may hold.
fn cantmask() -> u32 {
    sigmask(SIGKILL) | sigmask(SIGSTOP)
}

#[derive(Clone, Copy, Default)]
struct Action {
    handler: u64,
    tramp: u64,
    mask: u32,
    flags: i32,
}

/// Dispositions, shared by every thread of the process.
#[derive(Default)]
pub struct Actions(Mutex<[Action; NSIG]>);

/// What a signal does to a process when it arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Default,
    Ignore,
    Catch,
}

impl Actions {
    /// A forked child's: the same dispositions.
    pub fn copy(&self) -> Self {
        Actions(Mutex::new(*self.0.lock().unwrap()))
    }

    /// A spawned child's: exec's reset of this process's dispositions, and
    /// the signals in `defaults` (a `sigset_t`) set back to their default.
    pub fn for_spawn(&self, defaults: u32) -> Self {
        let actions = self.copy();
        actions.reset_caught();
        actions.set_default(defaults);
        actions
    }

    /// Set the signals in `signals` (a `sigset_t`) back to their default.
    pub fn set_default(&self, signals: u32) {
        for (signo, action) in self.0.lock().unwrap().iter_mut().enumerate().skip(1) {
            if signals & sigmask(signo) != 0 {
                *action = Action::default();
            }
        }
    }

    pub fn disposition(&self, signo: usize) -> Disposition {
        match self.0.lock().unwrap()[signo].handler {
            SIG_DFL => Disposition::Default,
            SIG_IGN => Disposition::Ignore,
            _ => Disposition::Catch,
        }
    }

    /// Whether children's exits leave no status to wait for: `SIGCHLD`
    /// ignored, or caught with `SA_NOCLDWAIT`.
    pub fn reaps_children(&self) -> bool {
        let action = self.0.lock().unwrap()[SIGCHLD];
        action.handler == SIG_IGN || action.flags & SA_NOCLDWAIT != 0
    }

    /// exec's reset: caught signals go back to their defaults; ignored ones stay.
    pub fn reset_caught(&self) {
        for action in self.0.lock().unwrap().iter_mut() {
            if action.handler != SIG_IGN {
                *action = Action::default();
            }
        }
    }
}

#[derive(Clone, Copy)]
struct AltStack {
    sp: u64,
    size: u64,
    flags: i32,
}

impl Default for AltStack {
    fn default() -> Self {
        AltStack {
            sp: 0,
            size: 0,
            flags: SS_DISABLE,
        }
    }
}

impl AltStack {
    fn contains(&self, sp: u64) -> bool {
        self.flags & SS_DISABLE == 0 && sp.wrapping_sub(self.sp) < self.size
    }
}

/// One thread's signal state.
#[derive(Clone, Copy, Default)]
pub struct ThreadSignals {
    mask: u32,
    altstack: AltStack,
    /// The mask `sigsuspend` replaced, to be back after the handler it waits for.
    suspended: Option<u32>,
}

impl ThreadSignals {
    /// What a thread created by this one starts with: xnu copies the mask,
    /// never the alternate stack.
    pub fn inherited(&self) -> Self {
        ThreadSignals {
            mask: self.mask,
            ..Default::default()
        }
    }

    /// exec keeps the mask and drops the alternate stack.
    pub fn reset_for_exec(&mut self) {
        self.altstack = AltStack::default();
    }

    /// The main thread of a spawned process: `mask` blocked, no alternate stack.
    pub fn with_mask(mask: u32) -> Self {
        ThreadSignals {
            mask: mask & !cantmask(),
            ..Default::default()
        }
    }

    pub fn mask(&self) -> u32 {
        self.mask
    }
}

/// Act on the signals sent to the calling thread, which is about to return to EL0.
pub fn deliver(k: &mut Kernel) {
    while let Some((signo, sender)) = k.control.take_signal() {
        match k.process.signals.disposition(signo) {
            Disposition::Ignore => {}
            Disposition::Catch => {
                if !enter_handler(k, signo, sender) {
                    // No room for the frame: xnu ends the process here too.
                    crate::process::request_exit(
                        &k.process,
                        crate::process::signaled(libc::SIGILL),
                    );
                    return;
                }
                k.control.set_blocked(k.signals.mask);
            }
            Disposition::Default => {
                crate::process::default_action(&k.process, signo as i32);
            }
        }
    }
    // A `sigsuspend` whose signal ran no handler.
    if let Some(mask) = k.signals.suspended.take() {
        k.signals.mask = mask;
    }
}

/// Whether call `number`, interrupted by the signal the calling thread is to take
/// next, is made again after its handler: what xnu's `ERESTART` means.
pub fn restarts(k: &Kernel, number: u32) -> bool {
    use crate::numbers::bsd;
    let restartable = matches!(
        number,
        bsd::SYS_read
            | bsd::SYS_read_nocancel
            | bsd::SYS_readv
            | bsd::SYS_readv_nocancel
            | bsd::SYS_pread
            | bsd::SYS_pread_nocancel
            | bsd::SYS_write
            | bsd::SYS_write_nocancel
            | bsd::SYS_writev
            | bsd::SYS_writev_nocancel
            | bsd::SYS_pwrite
            | bsd::SYS_pwrite_nocancel
            | bsd::SYS_recvfrom
            | bsd::SYS_recvfrom_nocancel
            | bsd::SYS_recvmsg
            | bsd::SYS_recvmsg_nocancel
            | bsd::SYS_sendto
            | bsd::SYS_sendto_nocancel
            | bsd::SYS_sendmsg
            | bsd::SYS_sendmsg_nocancel
            | bsd::SYS_accept
            | bsd::SYS_accept_nocancel
            | bsd::SYS_wait4
            | bsd::SYS_wait4_nocancel
            | bsd::SYS_waitid
            | bsd::SYS_waitid_nocancel
            | bsd::SYS_open
            | bsd::SYS_open_nocancel
            | bsd::SYS_flock
            | bsd::SYS_fcntl
            | bsd::SYS_fcntl_nocancel
            | bsd::SYS_ioctl
    );
    restartable
        && k.control
            .next_signal()
            .is_some_and(|signo| k.process.signals.0.lock().unwrap()[signo].flags & SA_RESTART != 0)
}

/// `sigsuspend(mask)`: wait for a signal with `mask` blocked instead.
pub fn sigsuspend(k: &mut Kernel, a: &Args) -> SysResult {
    let mask = a.x[0] as u32 & !cantmask();
    k.signals.suspended = Some(k.signals.mask);
    k.signals.mask = mask;
    k.control.set_blocked(mask);
    let control = k.control.clone();
    k.wait(|_| control.wait_for_signal());
    Err(libc::EINTR)
}

/// Enter the handler of caught signal `signo`, which process `sender` sent.
fn enter_handler(k: &mut Kernel, signo: usize, sender: i32) -> bool {
    let mut info = [0u8; SIGINFO_SIZE];
    put32(&mut info, 0, signo as u32);
    put32(&mut info, 8, SI_USER as u32);
    put32(&mut info, SIGINFO_PID, sender as u32);
    // SAFETY: no arguments.
    put32(&mut info, SIGINFO_UID, unsafe { libc::getuid() });
    send(k, signo, &info, 0, 0)
}

fn signo(a: &Args) -> Result<usize, i32> {
    match usize::try_from(a.int(0)) {
        Ok(n @ 1..NSIG) => Ok(n),
        _ => Err(libc::EINVAL),
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// `sigaction(signo, const struct __sigaction *nsa, struct sigaction *osa)`.
pub fn sigaction(k: &mut Kernel, a: &Args) -> SysResult {
    let signo = signo(a)?;
    let (nsa, osa) = (a.x[1], a.x[2]);
    let new = if nsa != 0 {
        if signo == SIGKILL || signo == SIGSTOP {
            return Err(libc::EINVAL);
        }
        let b = copy_in(k, nsa, USER_SIGACTION_SIZE)?;
        Some(Action {
            handler: u64_at(&b, 0),
            tramp: u64_at(&b, 8),
            mask: u32_at(&b, 16) & !cantmask(),
            flags: u32_at(&b, 20) as i32,
        })
    } else {
        None
    };
    let old = {
        let mut actions = k.process.signals.0.lock().unwrap();
        let old = actions[signo];
        if let Some(new) = new {
            actions[signo] = new;
            if new.handler == SIG_IGN {
                k.process.pending_signals.lock().unwrap()[signo] = None;
            }
        }
        old
    };
    if osa != 0 {
        let mut b = [0u8; SIGACTION_SIZE];
        put64(&mut b, 0, old.handler);
        put32(&mut b, 8, old.mask);
        put32(&mut b, 12, (old.flags & !SA_VALIDATE_SIGRETURN) as u32);
        copy_out(k, osa, &b)?;
    }
    Ok((0, 0))
}

/// `sigprocmask(how, const sigset_t *set, sigset_t *oset)`, and
/// `__pthread_sigmask`, which is the same call: xnu's masks are per thread.
pub fn sigprocmask(k: &mut Kernel, a: &Args) -> SysResult {
    let (how, set, oset) = (a.int(0), a.x[1], a.x[2]);
    let old = k.signals.mask;
    if set != 0 {
        let set = u32_at(&copy_in(k, set, 4)?, 0) & !cantmask();
        k.signals.mask = match how {
            SIG_BLOCK => old | set,
            SIG_UNBLOCK => old & !set,
            SIG_SETMASK => set,
            _ => return Err(libc::EINVAL),
        };
    }
    if oset != 0 {
        copy_out(k, oset, &old.to_le_bytes())?;
    }
    Ok((0, 0))
}

/// `sigaltstack(const stack_t *ss, stack_t *oss)`.
pub fn sigaltstack(k: &mut Kernel, a: &Args) -> SysResult {
    let (ss, oss) = (a.x[0], a.x[1]);
    let old = k.signals.altstack;
    let on_it = old.contains(k.vcpu.sys(sys::SP_EL0));
    if ss != 0 {
        let b = copy_in(k, ss, SIGALTSTACK_SIZE)?;
        let new = AltStack {
            sp: u64_at(&b, 0),
            size: u64_at(&b, 8),
            flags: u32_at(&b, 16) as i32,
        };
        if on_it {
            return Err(libc::EPERM);
        }
        if new.flags & !SS_DISABLE != 0 {
            return Err(libc::EINVAL);
        }
        k.signals.altstack = if new.flags & SS_DISABLE != 0 {
            AltStack::default()
        } else if new.size < MINSIGSTKSZ {
            return Err(libc::ENOMEM);
        } else {
            new
        };
    }
    if oss != 0 {
        let mut b = [0u8; SIGALTSTACK_SIZE];
        put64(&mut b, 0, old.sp);
        put64(&mut b, 8, old.size);
        let flags = if on_it { SS_ONSTACK } else { old.flags };
        put32(&mut b, 16, flags as u32);
        copy_out(k, oss, &b)?;
    }
    Ok((0, 0))
}

/// Raise the signal a guest fault maps to, as xnu's `ux_exception` would:
/// an unmapped address is `SIGSEGV`, a forbidden access `SIGBUS`.
/// Only internal failures are left to the caller.
pub fn raise_fault(k: &mut Kernel, fault: Fault, access: Access, far: u64, esr: u64) -> bool {
    let (signo, code) = match fault {
        Fault::Unmapped(_) => (libc::SIGSEGV, SEGV_MAPERR),
        Fault::Protection(_) => (libc::SIGBUS, BUS_ADRERR),
        Fault::OutOfMemory | Fault::Io(_) => return false,
    };
    if !synchronous(k, signo as usize, code, far, esr) {
        eprintln!(
            "rosemary-hv: pid {}: guest {access:?} fault: {fault:?} (ESR {esr:#x})\n{}",
            k.process.pid,
            k.describe_state()
        );
        crate::process::request_exit(&k.process, crate::process::signaled(signo));
    }
    true
}

/// Enter a synchronous trap handler or terminate with the signal's wait status.
pub(crate) fn raise_trap(k: &mut Kernel, signo: i32, code: i32, addr: u64, esr: u64) {
    if !synchronous(k, signo as usize, code, addr, esr) {
        crate::process::request_exit(&k.process, crate::process::signaled(signo));
    }
}

fn synchronous(k: &mut Kernel, signo: usize, code: i32, far: u64, esr: u64) -> bool {
    let mut info = [0u8; SIGINFO_SIZE];
    put32(&mut info, 0, signo as u32);
    put32(&mut info, 8, code as u32);
    put64(&mut info, SIGINFO_ADDR, far);
    send(k, signo, &info, far, esr as u32)
}

/// Push a signal frame and enter the handler for `signo`, or return false
/// if it is blocked or not caught: a fault cannot be ignored or deferred
/// without retrying the instruction forever.
fn send(k: &mut Kernel, signo: usize, info: &[u8; SIGINFO_SIZE], far: u64, esr: u32) -> bool {
    let action = k.process.signals.0.lock().unwrap()[signo];
    if matches!(action.handler, SIG_DFL | SIG_IGN) || k.signals.mask & sigmask(signo) != 0 {
        return false;
    }
    let v = &k.vcpu;
    let (sp, pc, cpsr) = (
        v.sys(sys::SP_EL0),
        v.sys(sys::ELR_EL1),
        v.sys(sys::SPSR_EL1),
    );
    let altstack = k.signals.altstack;
    let was_on_alt = altstack.contains(sp);
    let onto_alt =
        !was_on_alt && action.flags & SA_ONSTACK != 0 && altstack.flags & SS_DISABLE == 0;
    let top = if onto_alt {
        altstack.sp.checked_add(altstack.size)
    } else {
        sp.checked_sub(RED_ZONE)
    };
    let Some(frame) = top.and_then(|top| top.checked_sub(FRAME_SIZE as u64)) else {
        return false;
    };
    let frame = frame & !15;

    let mut b = vec![0u8; FRAME_SIZE];
    put64(&mut b, 0, v.reg(29));
    put64(&mut b, 8, pc);
    b[FRAME_SIGINFO..FRAME_SIGINFO + SIGINFO_SIZE].copy_from_slice(info);

    let uc = FRAME_UCONTEXT;
    put32(&mut b, uc + UC_ONSTACK, u32::from(was_on_alt || onto_alt));
    let returns_to = k.signals.suspended.take().unwrap_or(k.signals.mask);
    put32(&mut b, uc + UC_SIGMASK, returns_to);
    put64(&mut b, uc + UC_STACK, altstack.sp);
    put64(&mut b, uc + UC_STACK + 8, altstack.size);
    let stack_flags = if was_on_alt || onto_alt {
        SS_ONSTACK
    } else {
        altstack.flags
    };
    put32(&mut b, uc + UC_STACK + 16, stack_flags as u32);
    put64(&mut b, uc + UC_MCSIZE, MCONTEXT_SIZE as u64);
    put64(&mut b, uc + UC_MCONTEXT, frame + FRAME_MCONTEXT as u64);

    let mc = FRAME_MCONTEXT;
    put64(&mut b, mc + MC_FAR, far);
    put32(&mut b, mc + MC_ESR, esr);
    put32(&mut b, mc + MC_EXCEPTION, EXC_BAD_ACCESS);
    for r in 0..31 {
        put64(&mut b, mc + MC_X + r as usize * 8, v.reg(r));
    }
    put64(&mut b, mc + MC_SP, sp);
    put64(&mut b, mc + MC_PC, pc);
    put32(&mut b, mc + MC_CPSR, cpsr as u32);
    put32(&mut b, mc + MC_FLAGS, THREAD_STATE64_NO_PTRAUTH);
    for q in 0..HV_SIMD_FP_REGS {
        let at = mc + MC_Q + q as usize * 16;
        b[at..at + 16].copy_from_slice(&v.simd(q).to_le_bytes());
    }
    put32(&mut b, mc + MC_FPSR, v.reg(HV_REG_FPSR) as u32);
    put32(&mut b, mc + MC_FPCR, v.reg(HV_REG_FPCR) as u32);

    if k.space().copy_out(frame, &b, Access::Write).is_err() {
        // No room for the frame: xnu kills the process here too.
        return false;
    }

    let style = if action.flags & SA_SIGINFO != 0 {
        UC_FLAVOR
    } else {
        UC_TRAD
    };
    let uctx = frame + FRAME_UCONTEXT as u64;
    let args = [
        action.handler,
        style,
        signo as u64,
        frame + FRAME_SIGINFO as u64,
        uctx,
        // The sigreturn token, which only this kernel checks, and it doesn't.
        0,
    ];
    for (r, &value) in args.iter().enumerate() {
        v.set_reg(r as u32, value);
    }
    v.set_reg(29, frame);
    v.set_sys(sys::SP_EL0, frame);
    v.set_sys(sys::ELR_EL1, action.tramp);
    v.set_sys(sys::SPSR_EL1, spsr::MODE_EL0T);

    if action.flags & SA_NODEFER == 0 {
        k.signals.mask |= sigmask(signo);
    }
    k.signals.mask = (k.signals.mask | action.mask) & !cantmask();
    if action.flags & SA_RESETHAND != 0 {
        k.process.signals.0.lock().unwrap()[signo] = Action::default();
    }
    true
}

/// `sigreturn(ucontext, infostyle, token)`: resume the context a handler
/// was entered from, with its signal mask.
pub fn sigreturn(k: &mut Kernel, a: &Args) -> SysResult {
    let (uctx, style) = (a.x[0], a.int(1));
    if matches!(style, UC_SET_ALT_STACK | UC_RESET_ALT_STACK) {
        return Ok((0, 0));
    }
    let uc = copy_in(k, uctx, UCONTEXT_SIZE)?;
    if u64_at(&uc, UC_MCSIZE) != MCONTEXT_SIZE as u64 {
        return Err(libc::EINVAL);
    }
    let mc = copy_in(k, u64_at(&uc, UC_MCONTEXT), MCONTEXT_SIZE)?;
    let v = &k.vcpu;
    for r in 0..31 {
        v.set_reg(r, u64_at(&mc, MC_X + r as usize * 8));
    }
    v.set_sys(sys::SP_EL0, u64_at(&mc, MC_SP));
    v.set_sys(sys::ELR_EL1, u64_at(&mc, MC_PC));
    let cpsr = u64::from(u32_at(&mc, MC_CPSR));
    v.set_sys(sys::SPSR_EL1, (cpsr & spsr::NZCV) | spsr::MODE_EL0T);
    for q in 0..HV_SIMD_FP_REGS {
        let at = MC_Q + q as usize * 16;
        v.set_simd(q, u128::from_le_bytes(mc[at..at + 16].try_into().unwrap()));
    }
    v.set_reg(HV_REG_FPSR, u64::from(u32_at(&mc, MC_FPSR)));
    v.set_reg(HV_REG_FPCR, u64::from(u32_at(&mc, MC_FPCR)));
    k.signals.mask = u32_at(&uc, UC_SIGMASK) & !cantmask();
    Err(EJUSTRETURN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout_matches_xnu_structures() {
        assert_eq!(MC_SP, 264);
        assert_eq!(MC_FLAGS + 4, MC_Q);
        assert_eq!(MC_FPCR + 4 + 8, MCONTEXT_SIZE);
        assert_eq!(FRAME_MCONTEXT % 16, 0);
    }
}
