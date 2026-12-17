//! `thread_suspend`, `thread_resume`, `thread_get_state`, `thread_set_state`
//! and `thread_info`'s identifiers, on the guest's own threads, and the signals
//! sent to them.
//!
//! A guest thread's port names the host thread running it, so the host kernel
//! would stop the companion wherever it is, holding whatever lock it holds,
//! and report the companion's registers. Here, as in xnu, a held thread runs
//! no more guest code: it parks before its next return to EL0. One blocked in
//! a syscall stays blocked, and its user state is the one it published on
//! entering the kernel, since only a vCPU's own thread can read it.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once};
use std::time::Duration;

use crate::arm::spsr;
use crate::hvf::{self, HV_REG_FPCR, HV_REG_FPSR, HV_SIMD_FP_REGS, sys};
use crate::kernel::Kernel;
use crate::numbers::{bsd, mach};
use crate::pool::Seat;
use crate::signal::{NSIG, sigmask};
use crate::vcpu::Vcpu;

/// `thread_act` MIG routines answered here.
const THREAD_GET_STATE: u32 = 3603;
const THREAD_SET_STATE: u32 = 3604;
const THREAD_SUSPEND: u32 = 3605;
const THREAD_RESUME: u32 = 3606;
const THREAD_INFO: u32 = 3612;

const KERN_SUCCESS: u32 = 0;
const KERN_INVALID_ARGUMENT: u32 = 4;
const KERN_FAILURE: u32 = 5;

/// Flavors from `<mach/arm/thread_status.h>`, and their sizes in words.
const ARM_THREAD_STATE: u32 = 1;
const ARM_THREAD_STATE64: u32 = 6;
const ARM_NEON_STATE64: u32 = 17;
const ARM_THREAD_STATE64_COUNT: u32 = 68;
const ARM_UNIFIED_THREAD_STATE_COUNT: u32 = 70;
const ARM_NEON_STATE64_COUNT: u32 = 132;
/// From `<mach/thread_info.h>`: the flavor, and its size in words.
const THREAD_IDENTIFIER_INFO: u32 = 4;
const THREAD_IDENTIFIER_INFO_COUNT: u32 = 6;
/// `arm_unified_thread_state`: a flavor and count header before the state.
const UNIFIED_HEADER: usize = 8;
/// `__DARWIN_ARM_THREAD_STATE64_FLAGS_NO_PTRAUTH`.
const THREAD_STATE64_NO_PTRAUTH: u32 = 0x1;

/// `arm_thread_state64_t`: x0-x28, fp, lr, sp, pc, cpsr, flags.
const TS_SP: usize = 31 * 8;
const TS_PC: usize = TS_SP + 8;
const TS_CPSR: usize = TS_PC + 8;
const TS_FLAGS: usize = TS_CPSR + 4;
/// `arm_neon_state64_t`: q0-q31, fpsr, fpcr.
const NS_FPSR: usize = 32 * 16;
const NS_FPCR: usize = NS_FPSR + 4;

/// Request offsets past the header and NDR record: flavor, then a count.
const REQ_FLAVOR: usize = 32;
const REQ_COUNT: usize = 36;
const REQ_STATE: usize = 40;

/// How often a waiter asks a vCPU still in guest code to exit again, in
/// case the request reached it just before it entered.
const KICK_PERIOD: Duration = Duration::from_millis(1);

/// Where a thread is, as its holders see it.
const IN_KERNEL: u8 = 0;
const IN_GUEST: u8 = 1;
const PARKED: u8 = 2;

/// A thread's EL0 register state.
#[derive(Clone)]
pub struct UserState {
    x: [u64; 31],
    sp: u64,
    pc: u64,
    cpsr: u64,
    q: [u128; HV_SIMD_FP_REGS as usize],
    fpsr: u64,
    fpcr: u64,
    /// `TPIDRRO_EL0`, which only the thread itself sets: never restored.
    tsd_base: u64,
}

impl UserState {
    /// Read from the calling thread's own vCPU, outside guest code.
    pub(crate) fn capture(v: &Vcpu) -> Self {
        UserState {
            x: core::array::from_fn(|r| v.reg(r as u32)),
            sp: v.sys(sys::SP_EL0),
            pc: v.sys(sys::ELR_EL1),
            cpsr: v.sys(sys::SPSR_EL1),
            q: core::array::from_fn(|r| v.simd(r as u32)),
            fpsr: v.reg(HV_REG_FPSR),
            fpcr: v.reg(HV_REG_FPCR),
            tsd_base: v.sys(sys::TPIDRRO_EL0),
        }
    }

    pub(crate) fn restore(&self, v: &Vcpu) {
        for (r, &value) in self.x.iter().enumerate() {
            v.set_reg(r as u32, value);
        }
        v.set_sys(sys::SP_EL0, self.sp);
        v.set_sys(sys::ELR_EL1, self.pc);
        v.set_sys(sys::SPSR_EL1, (self.cpsr & spsr::NZCV) | spsr::MODE_EL0T);
        for (r, &value) in self.q.iter().enumerate() {
            v.set_simd(r as u32, value);
        }
        v.set_reg(HV_REG_FPSR, self.fpsr);
        v.set_reg(HV_REG_FPCR, self.fpcr);
    }

    fn thread_state64(&self) -> Vec<u8> {
        let mut b = vec![0u8; ARM_THREAD_STATE64_COUNT as usize * 4];
        for (r, value) in self.x.iter().enumerate() {
            b[r * 8..r * 8 + 8].copy_from_slice(&value.to_le_bytes());
        }
        b[TS_SP..TS_SP + 8].copy_from_slice(&self.sp.to_le_bytes());
        b[TS_PC..TS_PC + 8].copy_from_slice(&self.pc.to_le_bytes());
        b[TS_CPSR..TS_CPSR + 4].copy_from_slice(&(self.cpsr as u32).to_le_bytes());
        b[TS_FLAGS..TS_FLAGS + 4].copy_from_slice(&THREAD_STATE64_NO_PTRAUTH.to_le_bytes());
        b
    }

    fn set_thread_state64(&mut self, b: &[u8]) {
        let u64_at = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        for r in 0..self.x.len() {
            self.x[r] = u64_at(r * 8);
        }
        self.sp = u64_at(TS_SP);
        self.pc = u64_at(TS_PC);
        // Only the flags are the guest's to set; the mode stays EL0.
        let cpsr = u32::from_le_bytes(b[TS_CPSR..TS_CPSR + 4].try_into().unwrap());
        self.cpsr = u64::from(cpsr) & spsr::NZCV;
    }

    fn neon_state64(&self) -> Vec<u8> {
        let mut b = vec![0u8; ARM_NEON_STATE64_COUNT as usize * 4];
        for (r, value) in self.q.iter().enumerate() {
            b[r * 16..r * 16 + 16].copy_from_slice(&value.to_le_bytes());
        }
        b[NS_FPSR..NS_FPSR + 4].copy_from_slice(&(self.fpsr as u32).to_le_bytes());
        b[NS_FPCR..NS_FPCR + 4].copy_from_slice(&(self.fpcr as u32).to_le_bytes());
        b
    }

    fn set_neon_state64(&mut self, b: &[u8]) {
        for r in 0..self.q.len() {
            self.q[r] = u128::from_le_bytes(b[r * 16..r * 16 + 16].try_into().unwrap());
        }
        self.fpsr = u64::from(u32::from_le_bytes(
            b[NS_FPSR..NS_FPSR + 4].try_into().unwrap(),
        ));
        self.fpcr = u64::from(u32::from_le_bytes(
            b[NS_FPCR..NS_FPCR + 4].try_into().unwrap(),
        ));
    }
}

/// Sender of each process-directed signal blocked by every thread.
pub(crate) type PendingSignals = Arc<Mutex<[Option<i32>; NSIG]>>;

/// What the holders of one guest thread share with it.
pub struct Control {
    seat: Arc<Seat>,
    /// The guest process the thread belongs to.
    pid: i32,
    /// Its process's exit flag: once set, the thread runs no guest code.
    exiting: Arc<AtomicBool>,
    /// Set when another thread of its process replaced the image, which ends this one.
    ended: AtomicBool,
    /// The host thread's port, to interrupt a host call it waits in.
    host_port: u32,
    /// Suspensions plus the brief holds of state readers; nonzero parks it.
    holds: AtomicU32,
    phase: AtomicU8,
    /// `inner.state` is its user state as of entering the kernel.
    published: AtomicBool,
    /// `inner.state` was changed by a holder and must be loaded on resuming.
    pending: AtomicBool,
    inner: Mutex<Inner>,
    changed: Condvar,
    /// Signals sent to the thread and not taken yet, as a `sigset_t`.
    signals: AtomicU32,
    process_signals: PendingSignals,
    /// The signals it blocks, as of entering the kernel.
    blocked: AtomicU32,
    /// Who sent each pending signal, by its number.
    senders: [AtomicI32; NSIG],
}

#[derive(Default)]
struct Inner {
    /// `thread_suspend`s not yet resumed.
    suspends: u32,
    state: Option<UserState>,
}

/// `struct thread_identifier_info`.
#[repr(C)]
#[derive(Default)]
struct ThreadIdentifierInfo {
    thread_id: u64,
    thread_handle: u64,
    dispatch_qaddr: u64,
}

/// The guest's threads, by the port name the guest knows each by.
static THREADS: Mutex<Vec<(u32, Arc<Control>)>> = Mutex::new(Vec::new());

unsafe extern "C" {
    fn thread_abort_safely(thread: u32) -> i32;
    fn thread_info(
        thread: u32,
        flavor: u32,
        info: *mut ThreadIdentifierInfo,
        count: *mut u32,
    ) -> u32;
    fn __pthread_kill(thread: u32, signo: i32) -> i32;
}

/// Sent to a host thread to fail its BSD wait with `EINTR`: an abort alone
/// only makes such a wait start over. Harmless if it arrives at no wait.
const INTERRUPT_SIGNAL: i32 = libc::SIGURG;

/// Make [`INTERRUPT_SIGNAL`] interrupt host calls and do nothing else.
pub fn install_interrupt_signal() {
    extern "C" fn nothing(_: i32) {}
    // SAFETY: an all-zero `sigaction` is valid: no flags, so no SA_RESTART.
    let mut action: libc::sigaction = unsafe { core::mem::zeroed() };
    action.sa_sigaction = nothing as *const () as libc::sighandler_t;
    // SAFETY: `action` is initialized and its handler is async-signal-safe.
    let r = unsafe { libc::sigaction(INTERRUPT_SIGNAL, &action, core::ptr::null_mut()) };
    assert_eq!(r, 0, "SIGURG can be caught");
}

impl Control {
    /// Register the calling host thread, which runs `vcpu`, as a thread of `process`.
    pub fn register(vcpu: &Vcpu, process: &crate::kernel::Process) -> Arc<Self> {
        let control = Arc::new(Control {
            seat: vcpu.seat().clone(),
            pid: process.pid,
            exiting: process.exiting.clone(),
            ended: AtomicBool::new(false),
            host_port: own_port(),
            holds: AtomicU32::new(0),
            phase: AtomicU8::new(IN_KERNEL),
            published: AtomicBool::new(false),
            pending: AtomicBool::new(false),
            inner: Mutex::new(Inner::default()),
            changed: Condvar::new(),
            signals: AtomicU32::new(0),
            process_signals: process.pending_signals.clone(),
            // The inherited mask is published when the thread starts.
            blocked: AtomicU32::new(u32::MAX),
            senders: [const { AtomicI32::new(0) }; NSIG],
        });
        THREADS.lock().unwrap().push((own_port(), control.clone()));
        control
    }

    /// Forget the calling host thread, which is leaving the guest.
    pub fn unregister(self: &Arc<Self>) {
        THREADS
            .lock()
            .unwrap()
            .retain(|(_, c)| !Arc::ptr_eq(c, self));
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    /// Whether the thread must run no more guest code.
    pub fn is_ending(&self) -> bool {
        self.exiting.load(Ordering::SeqCst) || self.ended.load(Ordering::SeqCst)
    }

    /// Called by the thread itself just before running guest code: parks
    /// while held, and loads any state a holder set. Returns false if the
    /// thread is ending, when it must run no guest code.
    pub fn enter_guest(&self, v: &Vcpu) -> bool {
        self.phase.store(IN_GUEST, Ordering::SeqCst);
        // Read after the phase is published: an exit sets the flag first,
        // then waits for every thread to be out of guest code.
        if self.is_ending() {
            return false;
        }
        if self.holds.load(Ordering::SeqCst) != 0 || self.pending.load(Ordering::Acquire) {
            self.park(v);
            if self.is_ending() {
                return false;
            }
        }
        if self.published.load(Ordering::Relaxed) {
            self.published.store(false, Ordering::Relaxed);
        }
        true
    }

    fn park(&self, v: &Vcpu) {
        let mut inner = self.lock();
        self.phase.store(PARKED, Ordering::SeqCst);
        loop {
            if self.is_ending() {
                break;
            }
            if self.pending.swap(false, Ordering::AcqRel) {
                // FIXME (ACCURACY): state set while the thread was in a
                // syscall replaces that syscall's results too, where xnu
                // writes the results over it.
                inner.state.as_ref().unwrap().restore(v);
            }
            if self.holds.load(Ordering::SeqCst) == 0 {
                break;
            }
            inner.state = Some(UserState::capture(v));
            // A suspension can last as long as the guest likes.
            if crate::pool::contended() {
                v.detach();
            }
            self.changed.notify_all();
            inner = self.changed.wait(inner).unwrap();
        }
        self.phase.store(IN_GUEST, Ordering::SeqCst);
    }

    /// Called by the thread itself on every exit from guest code.
    pub fn leave_guest(&self) {
        self.phase.store(IN_KERNEL, Ordering::SeqCst);
        if self.holds.load(Ordering::SeqCst) != 0 {
            let _inner = self.lock();
            self.changed.notify_all();
        }
    }

    /// Called by the thread itself entering a syscall that may block, so
    /// holders can read its user state while it waits.
    pub fn publish(&self, v: &Vcpu) {
        let state = UserState::capture(v);
        let mut inner = self.lock();
        inner.state = Some(state);
        self.published.store(true, Ordering::Release);
        if self.holds.load(Ordering::SeqCst) != 0 {
            self.changed.notify_all();
        }
    }

    /// Hold the thread and wait until it runs no guest code, and with
    /// `state`, until its user state is readable.
    fn hold(&self, state: bool) -> MutexGuard<'_, Inner> {
        self.holds.fetch_add(1, Ordering::SeqCst);
        let mut inner = self.lock();
        loop {
            match self.phase.load(Ordering::SeqCst) {
                PARKED => return inner,
                IN_KERNEL if !state || self.published.load(Ordering::Acquire) => return inner,
                IN_GUEST => {
                    if let Some(vcpu) = self.seat.vcpu() {
                        // SAFETY: any thread may ask a vCPU to exit; one
                        // given back since only fails the call.
                        unsafe { hvf::hv_vcpus_exit(&vcpu, 1) };
                    }
                }
                _ => {}
            }
            inner = self.changed.wait_timeout(inner, KICK_PERIOD).unwrap().0;
        }
    }

    /// Called by the thread itself: stop before it next runs guest code, until a
    /// `thread_resume`.
    pub fn suspend_self(&self) {
        self.holds.fetch_add(1, Ordering::SeqCst);
        self.lock().suspends += 1;
    }

    fn release(&self, _inner: MutexGuard<'_, Inner>) {
        self.holds.fetch_sub(1, Ordering::SeqCst);
        self.changed.notify_all();
    }

    /// Leave signal `signo` from process `sender` for the thread to take on its
    /// way back to guest code. One already pending absorbs it.
    pub fn post_signal(&self, signo: usize, sender: i32) {
        if self.signals.load(Ordering::SeqCst) & sigmask(signo) == 0 {
            self.senders[signo].store(sender, Ordering::SeqCst);
            self.signals.fetch_or(sigmask(signo), Ordering::SeqCst);
        }
        // The thread itself takes it on its way out of the kernel.
        if self.host_port != own_port() && self.has_signal() {
            self.hurry();
            signal_waits();
        }
    }

    /// The pending signals the thread does not block.
    fn unblocked(&self) -> u32 {
        self.signals.load(Ordering::SeqCst) & !self.blocked.load(Ordering::SeqCst)
    }

    /// Whether a signal waits for the thread to take it.
    pub fn has_signal(&self) -> bool {
        self.unblocked() != 0
    }

    /// Called by the thread itself when its signal mask may have changed.
    pub fn set_blocked(&self, mask: u32) {
        let unblocked = self.blocked.swap(mask, Ordering::SeqCst) & !mask;
        if unblocked == 0 {
            return;
        }
        // Serialize with thread selection so a concurrent post cannot miss us.
        let mut pending = self.process_signals.lock().unwrap();
        for (signo, sender) in pending.iter_mut().enumerate().skip(1) {
            if unblocked & sigmask(signo) != 0
                && let Some(pid) = sender.take()
            {
                self.post_signal(signo, pid);
            }
        }
    }

    /// Called by the thread itself: the next signal to act on and its sender.
    pub fn take_signal(&self) -> Option<(usize, i32)> {
        let signo = match self.unblocked() {
            0 => return None,
            set => set.trailing_zeros() as usize + 1,
        };
        let sender = self.senders[signo].load(Ordering::SeqCst);
        self.signals.fetch_and(!sigmask(signo), Ordering::SeqCst);
        Some((signo, sender))
    }

    /// The lowest signal [`take_signal`](Self::take_signal) would take.
    pub fn next_signal(&self) -> Option<usize> {
        match self.unblocked() {
            0 => None,
            set => Some(set.trailing_zeros() as usize + 1),
        }
    }

    /// Called by the thread itself: wait for a signal it does not block.
    pub fn wait_for_signal(&self) {
        let mut inner = self.lock();
        while !self.has_signal() && !self.is_ending() {
            inner = self.changed.wait(inner).unwrap();
        }
    }

    /// Get the thread to where it takes its signals: out of guest code, or out
    /// of the host call it waits in.
    fn hurry(&self) {
        if self.phase.load(Ordering::SeqCst) == IN_GUEST {
            if let Some(vcpu) = self.seat.vcpu() {
                // SAFETY: as in `hold`.
                unsafe { hvf::hv_vcpus_exit(&vcpu, 1) };
            }
            return;
        }
        self.interrupt();
    }

    /// Wake the thread from whatever it waits in, so it notices that its
    /// process has exited: a park, or a host call (which then fails EINTR).
    fn interrupt(&self) {
        {
            let _inner = self.lock();
            self.changed.notify_all();
        }
        if let Some(vcpu) = self.seat.vcpu() {
            // SAFETY: as in `hold`.
            unsafe { hvf::hv_vcpus_exit(&vcpu, 1) };
        }
        // The calling thread notices on its own, and is in no wait.
        if self.host_port != own_port() {
            // SAFETY: aborts only an interruptible wait of one of our own
            // threads, and sends it a signal whose handler does nothing.
            unsafe {
                thread_abort_safely(self.host_port);
                __pthread_kill(self.host_port, INTERRUPT_SIGNAL);
            }
        }
    }
}

/// Set while [`hurry_signalled`] has threads to see to.
static SIGNALS_WAIT: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Longest pause between two attempts at getting a thread to take a signal.
const HURRY_PERIOD_CAP: Duration = Duration::from_millis(64);

/// Have [`hurry_signalled`] watch over the signals just posted: a thread about
/// to wait when it was interrupted waits all the same.
fn signal_waits() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        std::thread::Builder::new()
            .name("hv-signals".into())
            .spawn(hurry_signalled)
            .expect("a thread for signals");
    });
    *SIGNALS_WAIT.0.lock().unwrap() = true;
    SIGNALS_WAIT.1.notify_one();
}

/// Interrupt every thread that has a signal to take until none has.
fn hurry_signalled() {
    let (wanted, changed) = &SIGNALS_WAIT;
    loop {
        let mut waiting = wanted.lock().unwrap();
        while !*waiting {
            waiting = changed.wait(waiting).unwrap();
        }
        *waiting = false;
        drop(waiting);
        let mut period = KICK_PERIOD;
        loop {
            std::thread::sleep(period);
            let threads: Vec<Arc<Control>> = THREADS
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, c)| c.has_signal() && !c.is_ending())
                .map(|(_, c)| c.clone())
                .collect();
            if threads.is_empty() {
                break;
            }
            threads.iter().for_each(|c| c.hurry());
            period = (period * 2).min(HURRY_PERIOD_CAP);
        }
    }
}

/// Prefer the sender for self-signals. If all threads block the signal,
/// the first one to unblock it takes it in `set_blocked`.
pub fn post_process_signal(
    target: &crate::kernel::Process,
    own: Option<&Arc<Control>>,
    signo: usize,
    sender: i32,
) {
    let mut pending = target.pending_signals.lock().unwrap();
    let accepts = |c: &&Arc<Control>| {
        c.pid == target.pid
            && !c.is_ending()
            && c.blocked.load(Ordering::SeqCst) & sigmask(signo) == 0
    };
    let thread = own.filter(accepts).cloned().or_else(|| {
        THREADS
            .lock()
            .unwrap()
            .iter()
            .map(|(_, c)| c)
            .find(accepts)
            .cloned()
    });
    if let Some(thread) = thread {
        drop(pending);
        thread.post_signal(signo, sender);
    } else {
        pending[signo].get_or_insert(sender);
    }
}

/// `__pthread_kill(thread_port, signo)`: the thread may be another process's.
pub fn pthread_kill(k: &mut Kernel, port: u32, signo: i32) -> Result<(u64, u64), i32> {
    if !(0..NSIG as i32).contains(&signo) {
        return Err(libc::EINVAL);
    }
    let target = lookup(port).ok_or(libc::ESRCH)?;
    if signo != 0 {
        // The mask the caller set since it entered the kernel counts.
        k.control.set_blocked(k.signals.mask());
        target.post_signal(signo as usize, k.process.pid);
    }
    Ok((0, 0))
}

/// The threads of process `pid` other than `except`, held out of guest code
/// until the value is dropped, as fork needs while it copies the space.
pub struct HeldThreads(Vec<Arc<Control>>);

impl HeldThreads {
    pub fn hold(pid: i32, except: &Arc<Control>) -> Self {
        let others: Vec<Arc<Control>> = THREADS
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, c)| c.pid == pid && !Arc::ptr_eq(c, except))
            .map(|(_, c)| c.clone())
            .collect();
        for control in &others {
            drop(control.hold(false));
        }
        HeldThreads(others)
    }
}

impl Drop for HeldThreads {
    fn drop(&mut self) {
        for control in &self.0 {
            let inner = control.lock();
            control.release(inner);
        }
    }
}

/// `task_suspend`: stop the threads of process `pid`, another one than the caller's.
///
/// FIXME (ACCURACY): a thread it starts from a held call of its own, or one the
/// host starts for it, is not stopped.
pub fn suspend_all(k: &mut Kernel, pid: i32) {
    for target in threads_of(pid) {
        k.wait(|_| target.hold(false)).suspends += 1;
    }
}

/// `task_resume`: undo one [`suspend_all`].
pub fn resume_all(pid: i32) -> Result<(), u32> {
    let mut resumed = false;
    for target in threads_of(pid) {
        let mut inner = target.lock();
        if inner.suspends != 0 {
            inner.suspends -= 1;
            target.release(inner);
            resumed = true;
        }
    }
    if resumed { Ok(()) } else { Err(KERN_FAILURE) }
}

fn threads_of(pid: i32) -> Vec<Arc<Control>> {
    let threads = THREADS.lock().unwrap();
    threads
        .iter()
        .filter(|(_, c)| c.pid == pid)
        .map(|(_, c)| c.clone())
        .collect()
}

/// Wake every thread of process `pid` but `except` from what it waits in.
pub fn interrupt_all(pid: i32, except: Option<&Arc<Control>>) {
    let threads = THREADS.lock().unwrap();
    for (_, control) in threads.iter() {
        if control.pid == pid && except.is_none_or(|e| !Arc::ptr_eq(control, e)) {
            control.interrupt();
        }
    }
}

/// End every thread of process `pid` but `except`: each runs no more guest
/// code, and is woken from what it waits in to find that out.
pub fn end_others(pid: i32, except: &Arc<Control>) {
    let threads = THREADS.lock().unwrap();
    for (_, control) in threads.iter() {
        if control.pid == pid && !Arc::ptr_eq(control, except) {
            control.ended.store(true, Ordering::SeqCst);
            control.interrupt();
        }
    }
}

fn own_port() -> u32 {
    // SAFETY: reads this thread's port name without taking a reference.
    unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) }
}

fn lookup(port: u32) -> Option<Arc<Control>> {
    THREADS
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _)| *p == port)
        .map(|(_, c)| c.clone())
}

/// Whether a syscall can wait indefinitely, so its caller must publish its
/// user state first. Only frequent calls that never wait are listed.
pub fn may_block(number: u64) -> bool {
    let signed = number as i32;
    if signed < 0 {
        return !matches!(
            signed.unsigned_abs(),
            mach::semaphore_signal_trap
                | mach::semaphore_signal_all_trap
                | mach::mach_reply_port
                | mach::thread_self_trap
                | mach::task_self_trap
                | mach::host_self_trap
                | mach::_kernelrpc_mach_vm_allocate_trap
                | mach::_kernelrpc_mach_vm_deallocate_trap
                | mach::_kernelrpc_mach_vm_protect_trap
                | mach::_kernelrpc_mach_port_deallocate_trap
                | mach::_kernelrpc_mach_port_mod_refs_trap
        );
    }
    !matches!(
        signed as u32,
        bsd::SYS_madvise
            | bsd::SYS_mprotect
            | bsd::SYS_mmap
            | bsd::SYS_munmap
            | bsd::SYS_sigreturn
            | bsd::SYS_sigprocmask
            | bsd::SYS_getpid
            | bsd::SYS_gettimeofday
            | bsd::SYS_psynch_cvsignal
            | bsd::SYS_psynch_cvbroad
            | bsd::SYS_psynch_mutexdrop
            | bsd::SYS_ulock_wake
            | bsd::SYS_getattrlist
            | bsd::SYS_sysctl
            | bsd::SYS_sysctlbyname
            | bsd::SYS_msync
            | bsd::SYS_msync_nocancel
            | bsd::SYS_bsdthread_ctl
    )
}

/// Whether [`routine`] may answer a request with this id.
pub fn answers(id: u32) -> bool {
    (THREAD_GET_STATE..=THREAD_RESUME).contains(&id) || id == THREAD_INFO
}

/// Answer a `thread_act` request addressed to a guest thread's port,
/// returning the reply's code and out arguments. `None` leaves it to the host.
pub fn routine(k: &mut Kernel, port: u32, id: u32, req: &[u8]) -> Option<(u32, Vec<u8>)> {
    if !answers(id) {
        return None;
    }
    if id == THREAD_INFO && field(req, REQ_FLAVOR) != Some(THREAD_IDENTIFIER_INFO) {
        return None;
    }
    let target = lookup(port)?;
    let own = Arc::ptr_eq(&target, &k.control);
    Some(match id {
        THREAD_SUSPEND => {
            if own {
                // It stops on its way back to EL0, after this reply.
                target.suspend_self();
            } else {
                let mut inner = k.wait(|_| target.hold(false));
                inner.suspends += 1;
                // The hold taken is the suspension's own.
            }
            (KERN_SUCCESS, Vec::new())
        }
        THREAD_RESUME => {
            let mut inner = target.lock();
            if inner.suspends == 0 {
                return Some((KERN_FAILURE, Vec::new()));
            }
            inner.suspends -= 1;
            target.release(inner);
            (KERN_SUCCESS, Vec::new())
        }
        THREAD_GET_STATE | THREAD_SET_STATE => {
            let (Some(flavor), Some(count)) = (field(req, REQ_FLAVOR), field(req, REQ_COUNT))
            else {
                return Some((KERN_INVALID_ARGUMENT, Vec::new()));
            };
            if own {
                let mut state = UserState::capture(&k.vcpu);
                let result = access(&mut state, id, flavor, count, req);
                if id == THREAD_SET_STATE && result.0 == KERN_SUCCESS {
                    state.restore(&k.vcpu);
                }
                result
            } else {
                let mut inner = k.wait(|_| target.hold(true));
                let state = inner.state.as_mut().unwrap();
                let result = access(state, id, flavor, count, req);
                if id == THREAD_SET_STATE && result.0 == KERN_SUCCESS {
                    target.pending.store(true, Ordering::Release);
                }
                target.release(inner);
                result
            }
        }
        THREAD_INFO => {
            let tsd_base = if own {
                k.vcpu.sys(sys::TPIDRRO_EL0)
            } else {
                let inner = k.wait(|_| target.hold(true));
                let tsd_base = inner.state.as_ref().unwrap().tsd_base;
                target.release(inner);
                tsd_base
            };
            identifiers(port, tsd_base, field(req, REQ_COUNT).unwrap_or(0))
        }
        _ => unreachable!(),
    })
}

/// `THREAD_IDENTIFIER_INFO` of the guest thread behind `port`: its handle is
/// its own TSD base, where the host would report the companion's.
fn identifiers(port: u32, tsd_base: u64, count: u32) -> (u32, Vec<u8>) {
    if count < THREAD_IDENTIFIER_INFO_COUNT {
        return (KERN_INVALID_ARGUMENT, Vec::new());
    }
    let mut host = ThreadIdentifierInfo::default();
    let mut host_count = THREAD_IDENTIFIER_INFO_COUNT;
    // SAFETY: an out-structure of `host_count` words.
    let kr = unsafe { thread_info(port, THREAD_IDENTIFIER_INFO, &mut host, &mut host_count) };
    if kr != KERN_SUCCESS {
        return (kr, Vec::new());
    }
    // Guest and companion run the same libpthread, so the queue's slot is as
    // far from the handle in both.
    let dispatch_qaddr = match tsd_base {
        0 => 0,
        _ => tsd_base.wrapping_add(host.dispatch_qaddr.wrapping_sub(host.thread_handle)),
    };
    let mut reply = THREAD_IDENTIFIER_INFO_COUNT.to_le_bytes().to_vec();
    for value in [host.thread_id, tsd_base, dispatch_qaddr] {
        reply.extend(value.to_le_bytes());
    }
    (KERN_SUCCESS, reply)
}

fn field(req: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(req.get(at..at + 4)?.try_into().ok()?))
}

/// Read or write one flavor of `state`; a get's reply is the count, then the state.
fn access(state: &mut UserState, id: u32, flavor: u32, count: u32, req: &[u8]) -> (u32, Vec<u8>) {
    let want = match flavor {
        ARM_THREAD_STATE64 => ARM_THREAD_STATE64_COUNT,
        ARM_THREAD_STATE => ARM_UNIFIED_THREAD_STATE_COUNT,
        ARM_NEON_STATE64 => ARM_NEON_STATE64_COUNT,
        _ => return (KERN_INVALID_ARGUMENT, Vec::new()),
    };
    if count < want {
        return (KERN_INVALID_ARGUMENT, Vec::new());
    }
    if id == THREAD_GET_STATE {
        let bytes = match flavor {
            ARM_THREAD_STATE64 => state.thread_state64(),
            ARM_THREAD_STATE => {
                let mut b = Vec::with_capacity(want as usize * 4);
                b.extend(ARM_THREAD_STATE64.to_le_bytes());
                b.extend(ARM_THREAD_STATE64_COUNT.to_le_bytes());
                b.extend(state.thread_state64());
                b
            }
            _ => state.neon_state64(),
        };
        let mut reply = want.to_le_bytes().to_vec();
        reply.extend(bytes);
        return (KERN_SUCCESS, reply);
    }
    let Some(new) = req.get(REQ_STATE..REQ_STATE + want as usize * 4) else {
        return (KERN_INVALID_ARGUMENT, Vec::new());
    };
    match flavor {
        ARM_THREAD_STATE64 => state.set_thread_state64(new),
        ARM_THREAD_STATE => {
            if field(new, 0) != Some(ARM_THREAD_STATE64) {
                return (KERN_INVALID_ARGUMENT, Vec::new());
            }
            state.set_thread_state64(&new[UNIFIED_HEADER..]);
        }
        _ => state.set_neon_state64(new),
    }
    (KERN_SUCCESS, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> UserState {
        UserState {
            x: core::array::from_fn(|r| r as u64 * 3 + 1),
            sp: 0x7000,
            pc: 0x1_0000,
            cpsr: spsr::NZCV,
            q: core::array::from_fn(|r| r as u128 * 5 + 2),
            fpsr: 0x10,
            fpcr: 0x400_0000,
            tsd_base: 0x9000,
        }
    }

    #[test]
    fn thread_state_round_trips_through_unified_flavor() {
        let mut state = sample();
        let (kr, reply) = access(&mut state, THREAD_GET_STATE, ARM_THREAD_STATE, 70, &[]);
        assert_eq!(kr, KERN_SUCCESS);
        assert_eq!(field(&reply, 0), Some(ARM_UNIFIED_THREAD_STATE_COUNT));
        assert_eq!(field(&reply, 4), Some(ARM_THREAD_STATE64));
        assert_eq!(field(&reply, 8), Some(ARM_THREAD_STATE64_COUNT));

        let mut req = vec![0u8; REQ_STATE];
        req.extend(&reply[4..]);
        let mut other = sample();
        other.x = [0; 31];
        other.pc = 0;
        assert_eq!(
            access(&mut other, THREAD_SET_STATE, ARM_THREAD_STATE, 70, &req).0,
            KERN_SUCCESS
        );
        assert_eq!(other.x, state.x);
        assert_eq!((other.sp, other.pc), (state.sp, state.pc));
    }

    #[test]
    fn rejects_short_count_and_unknown_flavor() {
        let mut state = sample();
        let short = access(&mut state, THREAD_GET_STATE, ARM_NEON_STATE64, 130, &[]);
        assert_eq!(short.0, KERN_INVALID_ARGUMENT);
        let unknown = access(&mut state, THREAD_GET_STATE, 7, 1296, &[]);
        assert_eq!(unknown.0, KERN_INVALID_ARGUMENT);
    }
}
