//! Signals.
//!
//! A fault comes from Windows as an exception, which a vectored handler turns into the
//! signal Linux would send, with the machine's state in Linux's `ucontext_t`. Anything
//! else is sent from inside this process: to the calling thread at once, and to another
//! by moving it onto [`arrive`] if it is running, or by ending its wait if it is in one
//! of this layer's.
//!
//! FIXME (ACCURACY): a thread blocked in a Windows call that is not this layer's takes
//! its signals once it next waits here, and another process can only be terminated.

use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, CONTEXT, CONTEXT_ALL_AMD64, CONTEXT_CONTROL_AMD64,
    EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    GetEnabledXStateFeatures, GetThreadContext, RtlCaptureContext, RtlRestoreContext,
    SetThreadContext,
};
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, ResumeThread, Sleep,
    SuspendThread, TerminateProcess,
};

use super::errno::{Res, check, last, returning, status};
use super::library;
use super::lock::{Deferred, Held, Mutex};
use super::thread::Thread;
use super::*;

/// Linux's highest.
const SIGNALS: usize = 64;

pub const NSIG: c_int = SIGNALS as c_int + 1;

const SEGV_MAPERR: c_int = 1;
const SEGV_ACCERR: c_int = 2;
const BUS_ADRERR: c_int = 2;
const ILL_ILLOPN: c_int = 2;
const FPE_INTDIV: c_int = 1;
const FPE_INTOVF: c_int = 2;
const FPE_FLTDIV: c_int = 3;
const FPE_FLTOVF: c_int = 4;
const FPE_FLTUND: c_int = 5;
const FPE_FLTRES: c_int = 6;
const FPE_FLTINV: c_int = 7;
const TRAP_BRKPT: c_int = 1;
const TRAP_TRACE: c_int = 2;

/// The processor's exception numbers, which Linux reports in `REG_TRAPNO`.
const TRAP_DIVIDE: i64 = 0;
const TRAP_DEBUG: i64 = 1;
const TRAP_BREAKPOINT: i64 = 3;
const TRAP_OPCODE: i64 = 6;
const TRAP_PROTECTION: i64 = 13;
const TRAP_PAGE_FAULT: i64 = 14;
const TRAP_X87: i64 = 16;
const TRAP_SIMD: i64 = 19;

/// The bits of a page fault's error code.
const FAULT_PRESENT: i64 = 1 << 0;
const FAULT_WRITE: i64 = 1 << 1;
const FAULT_USER: i64 = 1 << 2;
const FAULT_FETCH: i64 = 1 << 4;

/// What an exception's first parameter says an access was.
const ACCESS_WRITE: usize = 1;
const ACCESS_FETCH: usize = 8;

fn bit(signo: c_int) -> u64 {
    1 << (signo - 1)
}

fn valid(signo: c_int) -> Res<c_int> {
    match (1..=SIGNALS as c_int).contains(&signo) {
        true => Ok(signo),
        false => Err(EINVAL),
    }
}

/// Neither can be blocked, caught or ignored.
fn unblockable() -> u64 {
    bit(SIGKILL) | bit(SIGSTOP)
}

/// What is done with each signal; null is the default. A replaced one is leaked, since
/// a handler elsewhere may be reading it.
static ACTIONS: [AtomicPtr<sigaction>; SIGNALS] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; SIGNALS];

/// What a signal does until told otherwise.
const DEFAULT: sigaction = sigaction {
    sa_sigaction: SIG_DFL,
    sa_mask: sigset_t { bits: [0; 16] },
    sa_flags: 0,
    sa_restorer: None,
};
static RESET: sigaction = DEFAULT;

fn action_of(signo: c_int) -> sigaction {
    let action = ACTIONS[signo as usize - 1].load(Ordering::Acquire);
    // SAFETY: null, a static or a leaked box.
    match unsafe { action.as_ref() } {
        Some(action) => *action,
        None => sigaction {
            sa_sigaction: match super::process::inherited_signals()[1] & bit(signo) {
                0 => SIG_DFL,
                _ => SIG_IGN,
            },
            ..DEFAULT
        },
    }
}

/// The signals that are ignored, which a child's are too.
pub(crate) fn ignored() -> u64 {
    (1..=SIGNALS as c_int)
        .filter(|&signo| action_of(signo).sa_sigaction == SIG_IGN)
        .fold(0, |set, signo| set | bit(signo))
}

/// Signals sent to the process that no thread would take.
static PROCESS_PENDING: Pending = Pending::new();

/// Signals waiting to be delivered.
struct Pending {
    set: AtomicU64,
    /// What the senders said. Only the first of several sent alike is kept.
    details: Mutex<Vec<siginfo_t>>,
}

// SAFETY: a `siginfo_t` here is only integers.
unsafe impl Sync for Pending {}
unsafe impl Send for Pending {}

impl Pending {
    const fn new() -> Self {
        Pending {
            set: AtomicU64::new(0),
            details: Mutex::new(Vec::new()),
        }
    }

    fn details(&self) -> Held<std::sync::MutexGuard<'_, Vec<siginfo_t>>> {
        self.details.lock()
    }

    fn add(&self, info: siginfo_t) {
        let mut details = self.details();
        if self.set.fetch_or(bit(info.si_signo), Ordering::AcqRel) & bit(info.si_signo) == 0 {
            details.push(info);
        }
    }

    /// Takes one that `mask` does not block.
    fn take(&self, mask: u64) -> Option<siginfo_t> {
        if self.set.load(Ordering::Acquire) & !mask == 0 {
            return None;
        }
        let mut details = self.details();
        let at = details.iter().position(|i| bit(i.si_signo) & mask == 0)?;
        let info = details.remove(at);
        self.set.fetch_and(!bit(info.si_signo), Ordering::AcqRel);
        Some(info)
    }
}

/// A thread's part in signals.
pub(crate) struct ThreadSignals {
    mask: AtomicU64,
    pending: Pending,
    /// How many [`Deferred`]s the thread has.
    deferred: AtomicU32,
    /// Where an interrupted thread was, from when it is stopped to when it runs again.
    /// Preallocated, since it may have been stopped in the allocator.
    interrupted: UnsafeCell<CONTEXT>,
    arriving: AtomicBool,
}

impl ThreadSignals {
    pub fn new(mask: u64) -> Self {
        ThreadSignals {
            mask: AtomicU64::new(mask),
            pending: Pending::new(),
            deferred: AtomicU32::new(0),
            interrupted: UnsafeCell::default(),
            arriving: AtomicBool::new(false),
        }
    }

    pub fn defer(&self) {
        self.deferred.fetch_add(1, Ordering::SeqCst);
    }

    /// Ends one [`Self::defer`], and says whether it was the last. A handler that did
    /// not return but jumped may have ended them all before.
    pub fn resume(&self) -> bool {
        let less = |n: u32| n.checked_sub(1);
        self.deferred
            .try_update(Ordering::SeqCst, Ordering::SeqCst, less)
            .is_ok_and(|before| before == 1)
    }

    pub fn mask(&self) -> u64 {
        self.mask.load(Ordering::Acquire)
    }
}

fn info(signo: c_int, code: c_int) -> siginfo_t {
    // SAFETY: all integers, for which zero is a value.
    let mut info: siginfo_t = unsafe { std::mem::zeroed() };
    info.si_signo = signo;
    info.si_code = code;
    info
}

/// The `siginfo_t` of a signal this process sends.
fn sent(signo: c_int, code: c_int, value: *mut c_void) -> siginfo_t {
    let mut info = info(signo, code);
    // SAFETY: it asks nothing of its caller.
    info.fields[0] = u64::from(std::process::id()) | u64::from(unsafe { getuid() }) << 32;
    info.fields[1] = value as u64;
    info
}

/// The exit code of a process a signal ended. No other process has one like it, so
/// `waitpid` can tell.
pub(crate) const KILLED: u32 = 0x5349_4700;

fn terminate(signo: c_int) -> ! {
    super::process::end(KILLED | signo as u32)
}

/// What delivering signals did to the call that was waiting.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Delivered {
    /// Nothing: no handler ran.
    Nothing,
    /// A handler ran whose signal lets a call start again.
    Restarts,
    /// A handler ran that ends the call with `EINTR`.
    Interrupts,
}

/// Has a signal's handler run, or does whatever else the signal means.
///
/// # Safety
/// `context` must describe the calling thread.
unsafe fn deliver(thread: &Thread, mut info: siginfo_t, context: *mut CONTEXT) -> Delivered {
    let signo = info.si_signo;
    let action = action_of(signo);
    match action.sa_sigaction {
        SIG_IGN => return Delivered::Nothing,
        SIG_DFL => match signo {
            SIGCHLD | SIGCONT | SIGURG | SIGWINCH => return Delivered::Nothing,
            // There is no job control to stop for.
            SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => return Delivered::Nothing,
            _ => terminate(signo),
        },
        _ => {}
    }
    if action.sa_flags & SA_RESETHAND != 0 {
        ACTIONS[signo as usize - 1].store((&raw const RESET).cast_mut(), Ordering::Release);
    }
    let own = match action.sa_flags & SA_NODEFER {
        0 => bit(signo),
        _ => 0,
    };
    let signals = &thread.signals;
    let mask = signals.mask.fetch_or(
        (action.sa_mask.bits[0] | own) & !unblockable(),
        Ordering::AcqRel,
    );
    let errno = errno::get();
    // The handler may itself be interrupted, whatever this thread was doing.
    let deferred = signals.deferred.swap(0, Ordering::SeqCst);
    // SAFETY: a handler installed for this signal, called as its flags say to.
    let after = unsafe {
        if action.sa_flags & SA_SIGINFO != 0 {
            let mut state = to_unix(&mut *context, &info, mask);
            let handler: extern "C" fn(c_int, *mut siginfo_t, *mut c_void) =
                std::mem::transmute(action.sa_sigaction);
            handler(signo, &mut info, (&raw mut state).cast());
            from_unix(&state, &mut *context);
            state.uc_sigmask.bits[0]
        } else {
            let handler: extern "C" fn(c_int) = std::mem::transmute(action.sa_sigaction);
            handler(signo);
            mask
        }
    };
    signals.deferred.store(deferred, Ordering::SeqCst);
    signals
        .mask
        .store(after & !unblockable(), Ordering::Release);
    errno::restore(errno);
    match action.sa_flags & SA_RESTART {
        0 => Delivered::Interrupts,
        _ => Delivered::Restarts,
    }
}

/// `gregs`' order, up to the segment registers.
fn registers(context: &mut CONTEXT) -> [&mut u64; 17] {
    [
        &mut context.R8,
        &mut context.R9,
        &mut context.R10,
        &mut context.R11,
        &mut context.R12,
        &mut context.R13,
        &mut context.R14,
        &mut context.R15,
        &mut context.Rdi,
        &mut context.Rsi,
        &mut context.Rbp,
        &mut context.Rbx,
        &mut context.Rdx,
        &mut context.Rax,
        &mut context.Rcx,
        &mut context.Rsp,
        &mut context.Rip,
    ]
}

fn to_unix(context: &mut CONTEXT, info: &siginfo_t, mask: u64) -> ucontext_t {
    // SAFETY: integers and pointers, for which zero is a value.
    let mut out: ucontext_t = unsafe { std::mem::zeroed() };
    out.uc_stack = ALTERNATE.get();
    out.uc_sigmask.bits[0] = mask;
    let machine = &mut out.uc_mcontext;
    // SAFETY: the `FXSAVE` image, which Windows keeps as the processor wrote it. The
    // handler changes it in place.
    machine.fpregs = (&raw mut context.Anonymous.FltSave).cast();
    machine.gregs[REG_EFL as usize] = greg_t::from(context.EFlags);
    machine.gregs[REG_CSGSFS as usize] = (u64::from(context.SegCs)
        | u64::from(context.SegGs) << 16
        | u64::from(context.SegFs) << 32
        | u64::from(context.SegSs) << 48) as greg_t;
    // `fields[2..]` carries what only the exception knew; see `translate`.
    machine.gregs[REG_TRAPNO as usize] = info.fields[2] as greg_t;
    machine.gregs[REG_ERR as usize] = info.fields[3] as greg_t;
    machine.gregs[REG_CR2 as usize] = info.fields[4] as greg_t;
    for (to, from) in machine.gregs.iter_mut().zip(registers(context)) {
        *to = *from as greg_t;
    }
    out
}

fn from_unix(state: &ucontext_t, context: &mut CONTEXT) {
    for (to, &from) in registers(context).into_iter().zip(&state.uc_mcontext.gregs) {
        *to = from as u64;
    }
    context.EFlags = state.uc_mcontext.gregs[REG_EFL as usize] as u32;
    // SAFETY: the `FXSAVE` image. Windows restores `MXCSR` from this copy of it.
    context.MxCsr = unsafe { context.Anonymous.FltSave.MxCsr };
}

/// The signal Linux would send for an exception, or `None` for one that is not the
/// processor's.
fn translate(pointers: &EXCEPTION_POINTERS) -> Option<siginfo_t> {
    // SAFETY: the record of the exception being handled.
    let record = unsafe { &*pointers.ExceptionRecord };
    let at = record.ExceptionAddress as u64;
    let fault = |signo, code, address: u64, trap: i64, error: i64, cr2: u64| {
        let mut info = info(signo, code);
        info.fields[0] = address;
        info.fields[2] = trap as u64;
        info.fields[3] = error as u64;
        info.fields[4] = cr2;
        Some(info)
    };
    match record.ExceptionCode {
        EXCEPTION_ACCESS_VIOLATION | EXCEPTION_IN_PAGE_ERROR | EXCEPTION_GUARD_PAGE => {
            let [access, address, ..] = record.ExceptionInformation;
            if address == usize::MAX && access == 0 {
                // A non-canonical address, or an instruction that is not allowed.
                return fault(SIGSEGV, SI_KERNEL, 0, TRAP_PROTECTION, 0, 0);
            }
            let kind = match access {
                ACCESS_WRITE => FAULT_WRITE,
                ACCESS_FETCH => FAULT_FETCH,
                _ => 0,
            };
            let mapped = accessible(address);
            let present = if mapped { FAULT_PRESENT } else { 0 };
            let (signo, code) = match record.ExceptionCode {
                EXCEPTION_IN_PAGE_ERROR => (SIGBUS, BUS_ADRERR),
                _ if mapped => (SIGSEGV, SEGV_ACCERR),
                _ => (SIGSEGV, SEGV_MAPERR),
            };
            let address = address as u64;
            let error = kind | present | FAULT_USER;
            fault(signo, code, address, TRAP_PAGE_FAULT, error, address)
        }
        EXCEPTION_STACK_OVERFLOW => {
            let address = record.ExceptionInformation[1] as u64;
            let error = FAULT_WRITE | FAULT_USER;
            fault(
                SIGSEGV,
                SEGV_MAPERR,
                address,
                TRAP_PAGE_FAULT,
                error,
                address,
            )
        }
        EXCEPTION_ILLEGAL_INSTRUCTION => fault(SIGILL, ILL_ILLOPN, at, TRAP_OPCODE, 0, 0),
        EXCEPTION_PRIV_INSTRUCTION => fault(SIGSEGV, SI_KERNEL, 0, TRAP_PROTECTION, 0, 0),
        EXCEPTION_INT_DIVIDE_BY_ZERO => fault(SIGFPE, FPE_INTDIV, at, TRAP_DIVIDE, 0, 0),
        EXCEPTION_INT_OVERFLOW => fault(SIGFPE, FPE_INTOVF, at, TRAP_DIVIDE, 0, 0),
        EXCEPTION_FLT_DIVIDE_BY_ZERO => fault(SIGFPE, FPE_FLTDIV, at, TRAP_X87, 0, 0),
        EXCEPTION_FLT_OVERFLOW => fault(SIGFPE, FPE_FLTOVF, at, TRAP_X87, 0, 0),
        EXCEPTION_FLT_UNDERFLOW => fault(SIGFPE, FPE_FLTUND, at, TRAP_X87, 0, 0),
        EXCEPTION_FLT_INEXACT_RESULT => fault(SIGFPE, FPE_FLTRES, at, TRAP_X87, 0, 0),
        EXCEPTION_FLT_INVALID_OPERATION | EXCEPTION_FLT_STACK_CHECK => {
            fault(SIGFPE, FPE_FLTINV, at, TRAP_X87, 0, 0)
        }
        STATUS_FLOAT_MULTIPLE_FAULTS | STATUS_FLOAT_MULTIPLE_TRAPS => {
            fault(SIGFPE, FPE_FLTINV, at, TRAP_SIMD, 0, 0)
        }
        EXCEPTION_BREAKPOINT => fault(SIGTRAP, TRAP_BRKPT, at, TRAP_BREAKPOINT, 0, 0),
        EXCEPTION_SINGLE_STEP => fault(SIGTRAP, TRAP_TRACE, at, TRAP_DEBUG, 0, 0),
        _ => None,
    }
}

/// Whether a page has memory, protected against an access or not.
fn accessible(address: usize) -> bool {
    is_mapped(address as u64) || super::memory::mapping_access(address).is_some()
}

unsafe extern "system" fn on_exception(pointers: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: what Windows passes a vectored handler.
    unsafe {
        let record = &*(*pointers).ExceptionRecord;
        if record.ExceptionCode == EXCEPTION_ACCESS_VIOLATION {
            let [access, address, ..] = record.ExceptionInformation;
            let wanted = match access {
                ACCESS_WRITE => PROT_WRITE,
                ACCESS_FETCH => PROT_EXEC,
                _ => PROT_READ,
            };
            if super::memory::settle_fault(address, wanted) {
                return EXCEPTION_CONTINUE_EXECUTION;
            }
        }
        if (*(*pointers).ExceptionRecord).ExceptionCode == EXCEPTION_ACCESS_VIOLATION
            && super::copy::resume(&mut *(*pointers).ContextRecord)
        {
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        let Some(info) = translate(&*pointers) else {
            return EXCEPTION_CONTINUE_SEARCH;
        };
        let action = action_of(info.si_signo);
        let thread = super::thread::current();
        // Linux kills for a fault that is blocked or ignored.
        if matches!(action.sa_sigaction, SIG_DFL | SIG_IGN)
            || thread.signals.mask() & bit(info.si_signo) != 0
        {
            let code = (*(*pointers).ExceptionRecord).ExceptionCode;
            // A system library may be ready for its own. No other code here is, and
            // Windows looks for one that is by unwinding frames that generated code
            // does not describe.
            if code == EXCEPTION_STACK_OVERFLOW
                || library::contains((*(*pointers).ContextRecord).Rip)
            {
                return EXCEPTION_CONTINUE_SEARCH;
            }
            terminate(info.si_signo);
        }
        let context = (*pointers).ContextRecord;
        // The program protects its own memory to be told of who touches it, a library
        // included.
        let address = info.fields[4] as usize;
        if (*(*pointers).ExceptionRecord).ExceptionCode == EXCEPTION_ACCESS_VIOLATION
            && library::contains((*context).Rip)
            && !super::memory::may_be_reserved(address)
            && library::is_ready(&*context)
        {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        if (*(*pointers).ExceptionRecord).ExceptionCode == EXCEPTION_BREAKPOINT {
            // The processor reports a breakpoint once past it; Windows steps back.
            (*context).Rip += 1;
        }
        deliver(&thread, info, context);
        // Nobody interrupts a thread for what its handler blocks.
        if thread.signals.deferred.load(Ordering::SeqCst) == 0 {
            deliver_all(&thread, context);
        }
        EXCEPTION_CONTINUE_EXECUTION
    }
}

/// Has [`on_exception`] see this process's exceptions from now on.
pub(crate) fn handle_exceptions() {
    static HANDLER: std::sync::Once = std::sync::Once::new();
    // SAFETY: a handler that lives as long as the process.
    HANDLER.call_once(|| unsafe {
        let wide = GetEnabledXStateFeatures() & u64::from(Wide::PARTS);
        HAS_WIDE.store(wide != 0, Ordering::Relaxed);
        AddVectoredExceptionHandler(1, Some(on_exception));
    });
}

/// Runs `f` with the calling thread's state, and leaves the thread as it was whatever a
/// handler does to that.
fn with_context<R>(f: impl FnOnce(*mut CONTEXT) -> R) -> R {
    let mut context = CONTEXT::default();
    // SAFETY: a writable, aligned structure.
    unsafe { RtlCaptureContext(&mut context) };
    f(&mut context)
}

/// Whether a signal is waiting that the calling thread would take.
pub(crate) fn pending_here() -> bool {
    let Some(thread) = super::thread::existing() else {
        return false;
    };
    let waiting = thread.signals.pending.set.load(Ordering::Acquire)
        | PROCESS_PENDING.set.load(Ordering::Acquire);
    waiting & !thread.signals.mask() != 0
}

unsafe fn deliver_all(thread: &Thread, context: *mut CONTEXT) -> Delivered {
    let mut done = Delivered::Nothing;
    loop {
        let mask = thread.signals.mask();
        let next = thread.signals.pending.take(mask);
        let Some(info) = next.or_else(|| PROCESS_PENDING.take(mask)) else {
            return done;
        };
        // SAFETY: the caller's promise.
        done = done.max(unsafe { deliver(thread, info, context) });
    }
}

/// Delivers what is waiting for the calling thread.
pub(crate) fn deliver_pending() -> Delivered {
    match super::thread::existing() {
        // SAFETY: the calling thread's own state.
        Some(thread) if pending_here() => {
            with_context(|context| unsafe { deliver_all(thread, context) })
        }
        _ => Delivered::Nothing,
    }
}

/// Sends the calling thread `signo`, before returning if it is not blocked.
pub(crate) fn raise_here(signo: c_int) {
    let thread = super::thread::current();
    thread
        .signals
        .pending
        .add(sent(signo, SI_TKILL, std::ptr::null_mut()));
    deliver_pending();
}

/// The registers a `CONTEXT` has no members for, as `xsave` writes them: the upper
/// halves of `YMM`, and AVX-512's.
#[repr(C, align(64))]
struct Wide([u8; Wide::SIZE]);

impl Wide {
    /// Up to the end of `ZMM31`, the last of them.
    const SIZE: usize = 2688;
    /// Where `xsave` says what it wrote, for which it has to find zeros.
    const HEADER: usize = 512;
    /// AVX, and the three parts of AVX-512.
    const PARTS: u32 = 1 << 2 | 0b111 << 5;
}

/// Whether `xsave` may be used, which `arrive` has no register to ask in.
static HAS_WIDE: AtomicBool = AtomicBool::new(false);

/// Where a thread interrupted while running continues: has [`arrived`] called with what
/// `redirect` could not save.
///
/// The state fits in the page below the stack pointer, so no guard page is skipped.
#[unsafe(naked)]
unsafe extern "C" fn arrive() -> ! {
    std::arch::naked_asm!(
        "cld",
        "lea rcx, [rsp - {size}]",
        "and rcx, -64",
        // With what the Win64 ABI has a caller leave for the callee.
        "lea rsp, [rcx - 32]",
        "cmp byte ptr [rip + {has}], 0",
        "je 2f",
        "xor eax, eax",
        "lea rdi, [rcx + {header}]",
        "mov r8, rcx",
        "mov ecx, 8",
        "rep stosq",
        "mov rcx, r8",
        "mov eax, {parts}",
        "xor edx, edx",
        "xsave64 [rcx]",
        "2: call {arrived}",
        "ud2",
        size = const Wide::SIZE,
        header = const Wide::HEADER,
        parts = const Wide::PARTS,
        has = sym HAS_WIDE,
        arrived = sym arrived,
    )
}

/// Delivers an interrupted thread's signals, then goes back to what it was doing.
unsafe extern "C" fn arrived(wide: *const Wide) -> ! {
    // SAFETY: the state `redirect` left, which is this thread's until `arriving` is
    // cleared. After that another signal may interrupt it here too.
    unsafe {
        let Some(thread) = super::thread::existing() else {
            std::process::abort()
        };
        let mut context = *thread.signals.interrupted.get();
        thread.signals.arriving.store(false, Ordering::SeqCst);
        deliver_all(thread, &mut context);
        if HAS_WIDE.load(Ordering::Relaxed) {
            // The last thing, as nothing from here on uses any of them.
            std::arch::asm!(
                "xrstor64 [{}]",
                in(reg) wide,
                in("eax") Wide::PARTS,
                in("edx") 0,
                options(nostack, readonly),
            );
        }
        RtlRestoreContext(&context, std::ptr::null());
        std::process::abort()
    }
}

/// The extent of the module every system call is made from.
fn system_calls() -> std::ops::Range<u64> {
    static RANGE: std::sync::OnceLock<std::ops::Range<u64>> = std::sync::OnceLock::new();
    RANGE
        .get_or_init(|| super::dl::module_range("ntdll.dll").unwrap_or(0..0))
        .clone()
}

/// Whether `pc` is in memory Windows has mapped.
///
/// Wine's own code is not. A thread that is only just entering a call is found in it
/// with the program's stack still, and has not finished saving what it returns to.
fn is_mapped(pc: u64) -> bool {
    let mut page = MEMORY_BASIC_INFORMATION::default();
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: a writable structure of that size; the address is only looked up.
    let known = unsafe { VirtualQuery(pc as *const c_void, &mut page, size) };
    known != 0 && page.State == MEM_COMMIT
}

/// Moves a running thread onto [`arrive`], unless it is somewhere that cannot be left:
/// in a system call, whose result would be lost, or under a [`Deferred`].
fn redirect(thread: &Thread) {
    /// Below a thread's stack pointer, what code of the System V ABI may be using.
    const RED_ZONE: u64 = 128;
    /// What the Win64 ABI has a caller leave for the callee's arguments.
    const HOME: u64 = 32;
    const RETURN_ADDRESS: u64 = 8;
    let calls = system_calls();
    let signals = &thread.signals;
    let mut context = CONTEXT {
        ContextFlags: CONTEXT_CONTROL_AMD64,
        ..Default::default()
    };
    // SAFETY: a live handle. While the thread is stopped nothing here may take a lock
    // or allocate, since it may hold what that needs.
    unsafe {
        if SuspendThread(thread.handle) == u32::MAX {
            return;
        }
        let known = GetThreadContext(thread.handle, &mut context) != 0;
        if known
            && !calls.contains(&context.Rip)
            && is_mapped(context.Rip)
            && signals.deferred.load(Ordering::SeqCst) == 0
            && !signals.arriving.swap(true, Ordering::SeqCst)
        {
            let interrupted = signals.interrupted.get();
            (*interrupted).ContextFlags = CONTEXT_ALL_AMD64;
            // As after a `call`: eight short of a multiple of sixteen.
            context.Rsp = ((context.Rsp - RED_ZONE - HOME) & !0xf) - RETURN_ADDRESS;
            context.Rip = arrive as *const () as u64;
            if GetThreadContext(thread.handle, interrupted) == 0
                || SetThreadContext(thread.handle, &context) == 0
            {
                signals.arriving.store(false, Ordering::SeqCst);
            }
        }
        ResumeThread(thread.handle);
    }
}

/// Whether `thread` has a signal to take that it does not block.
fn is_due(thread: &Thread) -> bool {
    thread.signals.pending.set.load(Ordering::SeqCst) & !thread.signals.mask() != 0
}

/// Gets `thread` to look at its pending signals.
fn interrupt(thread: &Arc<Thread>) {
    /// A thread is seldom in a call that is not a wait of this layer's for longer than
    /// it takes to look again.
    const TRIES: u32 = 8;
    thread.wake.set();
    thread.parker.unpark();
    for attempt in 0..TRIES {
        redirect(thread);
        if !is_due(thread) {
            return;
        }
        // SAFETY: no preconditions. Zero gives way without waiting.
        unsafe { Sleep(u32::from(attempt >= TRIES / 2)) };
    }
    insist(thread);
}

/// Goes on trying to [`redirect`] a thread that was always found in a system call,
/// without keeping the sender.
fn insist(thread: &Arc<Thread>) {
    /// The threads being tried, while something is trying them.
    static LATE: Mutex<Option<Vec<Arc<Thread>>>> = Mutex::new(None);
    const AGAIN_MS: u32 = 10;
    let mut late = LATE.lock();
    if let Some(trying) = &mut *late {
        if !trying.iter().any(|other| Arc::ptr_eq(other, thread)) {
            trying.push(Arc::clone(thread));
        }
        return;
    }
    *late = Some(vec![Arc::clone(thread)]);
    drop(late);
    std::thread::spawn(|| {
        loop {
            // SAFETY: no preconditions.
            unsafe { Sleep(AGAIN_MS) };
            let threads = LATE.lock().clone().unwrap_or_default();
            threads.iter().for_each(|thread| redirect(thread));
            let mut late = LATE.lock();
            if let Some(trying) = &mut *late {
                trying.retain(|thread| is_due(thread) && !thread.ended());
                if trying.is_empty() {
                    *late = None;
                    return;
                }
            }
        }
    });
}

fn send_to(thread: &Arc<Thread>, info: siginfo_t) {
    let blocked = thread.signals.mask() & bit(info.si_signo) != 0;
    thread.signals.pending.add(info);
    // SAFETY: it asks nothing of its caller.
    if thread.id as pid_t == unsafe { gettid() } {
        deliver_pending();
    } else if !blocked {
        interrupt(thread);
    }
}

/// Sends the whole process a signal: any one thread that does not block it takes it.
fn send_to_process(info: siginfo_t) {
    let wanted = bit(info.si_signo);
    if action_of(info.si_signo).sa_sigaction == SIG_IGN {
        return;
    }
    let me = super::thread::current();
    if me.signals.mask() & wanted == 0 {
        return send_to(&me, info);
    }
    let taker = super::thread::all()
        .into_iter()
        .find(|thread| thread.signals.mask() & wanted == 0 && !thread.ended());
    match taker {
        Some(thread) => send_to(&thread, info),
        None => PROCESS_PENDING.add(info),
    }
}

/// [`send_to_process`] from a thread of Windows' own, which should not run handlers.
pub(crate) fn from_outside(signo: c_int, fields: [u64; 2]) {
    let mut info = info(signo, SI_KERNEL);
    info.fields[..2].copy_from_slice(&fields);
    let me = unsafe { super::thread::gettid() } as u32;
    let taker = super::thread::all().into_iter().find(|thread| {
        thread.id != me && thread.signals.mask() & bit(signo) == 0 && !thread.ended()
    });
    match taker {
        Some(thread) => send_to(&thread, info),
        None => PROCESS_PENDING.add(info),
    }
}

unsafe extern "system" fn on_console(event: u32) -> i32 {
    let signo = match event {
        CTRL_C_EVENT => SIGINT,
        CTRL_BREAK_EVENT => SIGQUIT,
        _ => SIGHUP,
    };
    if action_of(signo).sa_sigaction == SIG_DFL {
        terminate(signo);
    }
    from_outside(signo, [0; 2]);
    1
}

pub unsafe extern "C" fn sigaction(
    signo: c_int,
    new: *const sigaction,
    old: *mut sigaction,
) -> c_int {
    static CONSOLE: std::sync::Once = std::sync::Once::new();
    let result = valid(signo).and_then(|signo| {
        // SAFETY: the caller's objects, or null.
        unsafe {
            let before = action_of(signo);
            if let Some(new) = new.as_ref() {
                if bit(signo) & unblockable() != 0 {
                    return Err(EINVAL);
                }
                handle_exceptions();
                CONSOLE.call_once(|| {
                    SetConsoleCtrlHandler(Some(on_console), 1);
                });
                ACTIONS[signo as usize - 1].store(Box::leak(Box::new(*new)), Ordering::Release);
            }
            if let Some(old) = old.as_mut() {
                *old = before;
            }
        }
        Ok(())
    });
    status(result)
}

pub unsafe extern "C" fn signal(signo: c_int, handler: sighandler_t) -> sighandler_t {
    const SIG_ERR: sighandler_t = usize::MAX;
    let new = sigaction {
        sa_sigaction: handler,
        sa_mask: sigset_t { bits: [0; 16] },
        sa_flags: SA_RESTART,
        sa_restorer: None,
    };
    let mut old = new;
    // SAFETY: two local objects.
    match unsafe { sigaction(signo, &new, &mut old) } {
        0 => old.sa_sigaction,
        _ => SIG_ERR,
    }
}

pub unsafe extern "C" fn sigemptyset(set: *mut sigset_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe { (*set).bits = [0; 16] };
    0
}

pub unsafe extern "C" fn sigfillset(set: *mut sigset_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe { (*set).bits = [u64::MAX; 16] };
    0
}

pub unsafe extern "C" fn sigaddset(set: *mut sigset_t, signo: c_int) -> c_int {
    // SAFETY: the caller's object.
    status(valid(signo).map(|signo| unsafe { (*set).bits[0] |= bit(signo) }))
}

pub unsafe extern "C" fn sigdelset(set: *mut sigset_t, signo: c_int) -> c_int {
    // SAFETY: the caller's object.
    status(valid(signo).map(|signo| unsafe { (*set).bits[0] &= !bit(signo) }))
}

pub unsafe extern "C" fn sigismember(set: *const sigset_t, signo: c_int) -> c_int {
    // SAFETY: the caller's object.
    returning(
        valid(signo).map(|signo| c_int::from(unsafe { (*set).bits[0] } & bit(signo) != 0)),
        -1,
    )
}

pub unsafe extern "C" fn pthread_sigmask(
    how: c_int,
    set: *const sigset_t,
    old: *mut sigset_t,
) -> c_int {
    let thread = super::thread::current();
    let before = thread.signals.mask();
    // SAFETY: the caller's objects, or null.
    unsafe {
        if let Some(set) = set.as_ref() {
            let set = set.bits[0];
            let after = match how {
                SIG_BLOCK => before | set,
                SIG_UNBLOCK => before & !set,
                SIG_SETMASK => set,
                _ => return EINVAL,
            };
            thread
                .signals
                .mask
                .store(after & !unblockable(), Ordering::Release);
        }
        if let Some(old) = old.as_mut() {
            old.bits = [0; 16];
            old.bits[0] = before;
        }
    }
    deliver_pending();
    0
}

pub unsafe extern "C" fn sigprocmask(
    how: c_int,
    set: *const sigset_t,
    old: *mut sigset_t,
) -> c_int {
    // SAFETY: the caller's objects.
    match unsafe { pthread_sigmask(how, set, old) } {
        0 => 0,
        errno => status(Err(errno)),
    }
}

/// The mask a call takes for as long as it lasts.
///
/// A signal it lets through ends that call, so none may be taken before the call waits.
pub(crate) struct TemporaryMask(Option<u64>, #[allow(dead_code)] Deferred);

impl TemporaryMask {
    pub fn set(mask: Option<&sigset_t>) -> Self {
        let thread = super::thread::current();
        let deferred = Deferred::new();
        let before = mask.map(|mask| {
            let mask = mask.bits[0] & !unblockable();
            thread.signals.mask.swap(mask, Ordering::AcqRel)
        });
        TemporaryMask(before, deferred)
    }
}

impl Drop for TemporaryMask {
    fn drop(&mut self) {
        if let Some(before) = self.0 {
            let thread = super::thread::current();
            thread.signals.mask.store(before, Ordering::Release);
        }
    }
}

pub unsafe extern "C" fn sigsuspend(mask: *const sigset_t) -> c_int {
    // SAFETY: the caller's object.
    let _mask = TemporaryMask::set(unsafe { mask.as_ref() });
    while super::poll::wait(&[], None, false).is_ok() {}
    status(Err(EINTR))
}

pub unsafe extern "C" fn sigpending(out: *mut sigset_t) -> c_int {
    let thread = super::thread::current();
    // SAFETY: the caller's object.
    unsafe {
        (*out).bits = [0; 16];
        (*out).bits[0] = thread.signals.pending.set.load(Ordering::Acquire)
            | PROCESS_PENDING.set.load(Ordering::Acquire);
    }
    0
}

pub unsafe extern "C" fn raise(signo: c_int) -> c_int {
    status(valid(signo).map(raise_here))
}

pub unsafe extern "C" fn pthread_kill(thread: pthread_t, signo: c_int) -> c_int {
    let result = super::thread::find(thread).and_then(|thread| {
        if signo != 0 {
            send_to(&thread, sent(valid(signo)?, SI_TKILL, std::ptr::null_mut()));
        }
        Ok(())
    });
    result.err().unwrap_or(0)
}

/// `tgkill`: signals thread `thread` of process `process`.
pub fn tgkill(process: pid_t, thread: pid_t, signo: c_int) -> c_int {
    // SAFETY: it asks nothing of its caller.
    match process == unsafe { getpid() } {
        // SAFETY: only integers.
        true => match unsafe { pthread_kill(thread as pthread_t, signo) } {
            0 => 0,
            errno => status(Err(errno)),
        },
        false => status(Err(ESRCH)),
    }
}

fn kill_other(process: u32, signo: c_int) -> Res<()> {
    let access = match signo {
        0 => PROCESS_QUERY_LIMITED_INFORMATION,
        _ => PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
    };
    // SAFETY: a handle this function closes.
    unsafe {
        let handle = OpenProcess(access, 0, process);
        if handle.is_null() {
            return Err(match GetLastError() {
                ERROR_INVALID_PARAMETER => ESRCH,
                _ => match last() {
                    EACCES => EPERM,
                    errno => errno,
                },
            });
        }
        let result = match signo {
            _ if super::process::has_exited(handle) => Err(ESRCH),
            0 | SIGCHLD | SIGCONT | SIGURG | SIGWINCH => Ok(()),
            SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => Err(EPERM),
            _ => check(TerminateProcess(handle, KILLED | signo as u32)),
        };
        CloseHandle(handle);
        result
    }
}

fn kill_with(process: pid_t, info: siginfo_t) -> Res<()> {
    let signo = info.si_signo;
    if signo != 0 {
        valid(signo)?;
    }
    // There are no process groups: one is its leader alone.
    let process = match process {
        // SAFETY: it asks nothing of its caller.
        0 | -1 => unsafe { getpid() },
        process => process.abs(),
    };
    // SAFETY: it asks nothing of its caller.
    if process != unsafe { getpid() } {
        return kill_other(process as u32, signo);
    }
    match signo {
        0 => {}
        SIGKILL => terminate(SIGKILL),
        _ => send_to_process(info),
    }
    Ok(())
}

pub unsafe extern "C" fn kill(process: pid_t, signo: c_int) -> c_int {
    status(kill_with(
        process,
        sent(signo, SI_USER, std::ptr::null_mut()),
    ))
}

pub unsafe extern "C" fn killpg(group: pid_t, signo: c_int) -> c_int {
    unsafe { kill(-group, signo) }
}

pub unsafe extern "C" fn sigqueue(process: pid_t, signo: c_int, value: sigval) -> c_int {
    status(kill_with(process, sent(signo, SI_QUEUE, value.sival_ptr)))
}

thread_local! {
    static ALTERNATE: std::cell::Cell<stack_t> = const {
        std::cell::Cell::new(stack_t {
            ss_sp: std::ptr::null_mut(),
            ss_flags: SS_DISABLE,
            ss_size: 0,
        })
    };
}

/// FIXME (ACCURACY): remembered, and never switched to: Windows runs its handlers on the
/// stack that faulted.
pub unsafe extern "C" fn sigaltstack(new: *const stack_t, old: *mut stack_t) -> c_int {
    let before = ALTERNATE.get();
    // SAFETY: the caller's objects, or null.
    unsafe {
        if let Some(new) = new.as_ref() {
            if new.ss_flags & SS_DISABLE == 0 && new.ss_size < MINSIGSTKSZ {
                return status(Err(ENOMEM));
            }
            ALTERNATE.set(*new);
        }
        if let Some(old) = old.as_mut() {
            *old = before;
        }
    }
    0
}

/// glibc keeps the first two of the kernel's for itself.
pub fn SIGRTMIN() -> c_int {
    34
}

pub fn SIGRTMAX() -> c_int {
    SIGNALS as c_int
}

/// When the process's timer next fires, and how long after that it does again.
#[derive(Clone, Copy, PartialEq)]
struct Timer {
    due: std::time::Instant,
    every: std::time::Duration,
}

/// Sets the timer behind `alarm` and `ITIMER_REAL`, and answers the one before it.
fn set_timer(timer: Option<Timer>) -> Option<Timer> {
    use std::time::Instant;
    static NEXT: Mutex<Option<Timer>> = Mutex::new(None);
    let before = std::mem::replace(&mut *NEXT.lock(), timer);
    if let Some(mut timer) = timer {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(timer.due.saturating_duration_since(Instant::now()));
                let mut next = NEXT.lock();
                // Unless it has been cancelled or replaced since.
                if *next != Some(timer) {
                    return;
                }
                timer.due += timer.every;
                *next = (!timer.every.is_zero()).then_some(timer);
                drop(next);
                from_outside(SIGALRM, [0; 2]);
                if timer.every.is_zero() {
                    return;
                }
            }
        });
    }
    before
}

pub unsafe extern "C" fn alarm(seconds: c_uint) -> c_uint {
    use std::time::{Duration, Instant};
    let before = set_timer((seconds != 0).then(|| Timer {
        due: Instant::now() + Duration::from_secs(u64::from(seconds)),
        every: Duration::ZERO,
    }));
    before.map_or(0, |timer| {
        timer
            .due
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            .ceil() as c_uint
    })
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct itimerval {
    pub it_interval: timeval,
    pub it_value: timeval,
}

pub const ITIMER_REAL: c_int = 0;

/// Only the timer of real time; Windows counts no thread's own.
pub unsafe extern "C" fn setitimer(
    which: c_int,
    new: *const itimerval,
    old: *mut itimerval,
) -> c_int {
    use std::time::{Duration, Instant};
    if which != ITIMER_REAL {
        return status(Err(EINVAL));
    }
    let span = |time: timeval| {
        let micros = u32::try_from(time.tv_usec)
            .ok()
            .filter(|&us| us < 1_000_000)?;
        let seconds = u64::try_from(time.tv_sec).ok()?;
        Some(Duration::new(seconds, micros * 1000))
    };
    // SAFETY: the caller's objects, or null.
    unsafe {
        let Some(new) = new.as_ref() else {
            return status(Err(EFAULT));
        };
        let (Some(value), Some(every)) = (span(new.it_value), span(new.it_interval)) else {
            return status(Err(EINVAL));
        };
        let before = set_timer((!value.is_zero()).then(|| Timer {
            due: Instant::now() + value,
            every,
        }));
        if let Some(old) = old.as_mut() {
            *old = remaining(before);
        }
    }
    0
}

fn remaining(timer: Option<Timer>) -> itimerval {
    use std::time::{Duration, Instant};
    let time = |span: Duration| timeval {
        tv_sec: span.as_secs() as time_t,
        tv_usec: suseconds_t::from(span.subsec_micros()),
    };
    let (value, every) = timer.map_or((Duration::ZERO, Duration::ZERO), |timer| {
        let left = timer.due.saturating_duration_since(Instant::now());
        (left, timer.every)
    });
    itimerval {
        it_interval: time(every),
        it_value: time(value),
    }
}

pub unsafe extern "C" fn pause() -> c_int {
    // SAFETY: this frame's set, which becomes the thread's own mask again.
    unsafe {
        let mut mask = std::mem::zeroed();
        pthread_sigmask(SIG_SETMASK, std::ptr::null(), &mut mask);
        sigsuspend(&mask)
    }
}

/// Linux's short names, without their `SIG`.
pub unsafe extern "C" fn strsignal(signo: c_int) -> *mut c_char {
    let text = match signo {
        SIGHUP => c"Hangup",
        SIGINT => c"Interrupt",
        SIGQUIT => c"Quit",
        SIGILL => c"Illegal instruction",
        SIGTRAP => c"Trace/breakpoint trap",
        SIGABRT => c"Aborted",
        SIGBUS => c"Bus error",
        SIGFPE => c"Floating point exception",
        SIGKILL => c"Killed",
        SIGUSR1 => c"User defined signal 1",
        SIGSEGV => c"Segmentation fault",
        SIGUSR2 => c"User defined signal 2",
        SIGPIPE => c"Broken pipe",
        SIGALRM => c"Alarm clock",
        SIGTERM => c"Terminated",
        SIGCHLD => c"Child exited",
        SIGCONT => c"Continued",
        SIGSTOP => c"Stopped (signal)",
        SIGTSTP => c"Stopped",
        SIGTTIN => c"Stopped (tty input)",
        SIGTTOU => c"Stopped (tty output)",
        SIGURG => c"Urgent I/O condition",
        SIGXCPU => c"CPU time limit exceeded",
        SIGXFSZ => c"File size limit exceeded",
        SIGVTALRM => c"Virtual timer expired",
        SIGPROF => c"Profiling timer expired",
        SIGWINCH => c"Window changed",
        SIGIO => c"I/O possible",
        SIGSYS => c"Bad system call",
        _ => c"Unknown signal",
    };
    text.as_ptr().cast_mut()
}
