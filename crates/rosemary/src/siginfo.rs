//! `SA_SIGINFO` handlers, entered with Darwin's x86-64 structures.
//!
//! Such a handler reads the registers of the code it interrupted and may change
//! them. This runtime can state them only where the thread is out of translated
//! code: inside an import, or between two regions. A signal that finds the thread
//! anywhere else waits for the next such point, which the thread is hurried to.
//!
//! An instruction that raises a signal by leaving translated code has stated its
//! registers on the way out, so [`trap`] enters its handler at once.
//!
//! FIXME (ACCURACY): a loop that neither calls an import nor leaves its linked
//! regions never gets there, so its signals wait until it does.

use std::cell::{Cell, UnsafeCell};
use std::mem::{MaybeUninit, offset_of};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, compiler_fence};

use darwin::signal::{Code, Disposition, Siginfo, Ucontext, flag, signum};
use microlift::arch::x86_64::context::{MXCSR_MASK, RegisterContext};
use microlift::core::exit::ExitReason;

use crate::thread::ThreadState;
use crate::vm::Vm;

/// `#DE`, `#BP` and `#UD`, as `__trapno` reports them.
const T_DIVIDE_ERROR: u16 = 0;
const T_INT3: u16 = 3;
const T_INVALID_OPCODE: u16 = 6;
/// `#PF`, and the bits of its error code.
const T_PAGE_FAULT: u16 = 14;
const PF_WRITE: u32 = 1 << 1;
const PF_USER: u32 = 1 << 2;

/// The length of `int3`, which is a trap: it reports the address after itself.
const INT3_LENGTH: u64 = 1;

/// Darwin's signals are 1 to `NSIG - 1`.
const NSIG: usize = 32;

/// What the x86-64 ABI lets a leaf function use below `rsp`.
const RED_ZONE: u64 = 128;

const SIG_IGN: u64 = 1;
const SS_ONSTACK: i32 = 0x1;
const SS_DISABLE: i32 = 0x4;

/// Signals an instruction raises.
///
/// FIXME (ACCURACY): their handlers are recorded and run only by [`trap`] and, for a
/// fault in translated code, [`fault`]. One of these sent by `raise` cannot be told
/// from a host library's own trap.
const SYNCHRONOUS: [i32; 5] = [
    signum::SIGILL,
    signum::SIGTRAP,
    signum::SIGFPE,
    signum::SIGBUS,
    signum::SIGSEGV,
];

pub(crate) fn deliverable(signum: i32) -> bool {
    !SYNCHRONOUS.contains(&signum)
}

/// `stack_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AltStack {
    pub sp: u64,
    pub size: u64,
    pub flags: i32,
}

impl AltStack {
    pub const DISABLED: AltStack = AltStack {
        sp: 0,
        size: 0,
        flags: SS_DISABLE,
    };

    fn holds(&self, rsp: u64) -> bool {
        self.flags & SS_DISABLE == 0 && rsp.wrapping_sub(self.sp) < self.size
    }
}

/// `ucontext_t`.
#[repr(C)]
struct GuestUcontext {
    onstack: i32,
    sigmask: u32,
    stack: AltStack,
    link: u64,
    mcsize: u64,
    mcontext: u64,
}

/// `struct __darwin_x86_exception_state64`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ExceptionState {
    trapno: u16,
    cpu: u16,
    err: u32,
    faultvaddr: u64,
}

const FXSAVE_AREA: usize = 512;

fn flags(ctx: &RegisterContext) -> u64 {
    const ONE: u64 = 1 << 1;
    const IF: u64 = 1 << 9;
    let bits = [
        (ctx.cf != 0, 1 << 0),
        (ctx.pf(), 1 << 2),
        (ctx.af(), 1 << 4),
        (ctx.zf != 0, 1 << 6),
        (ctx.sf != 0, 1 << 7),
        (ctx.df != 0, 1 << 10),
        (ctx.of != 0, 1 << 11),
    ];
    bits.into_iter()
        .filter(|(set, _)| *set)
        .fold(ONE | IF, |image, (_, bit)| image | bit)
}

fn set_flags(ctx: &mut RegisterContext, rflags: u64) {
    let bit = |mask: u64| u8::from(rflags & mask != 0);
    ctx.cf = bit(1 << 0);
    ctx.set_pf(rflags & (1 << 2) != 0);
    ctx.set_af(rflags & (1 << 4) != 0);
    ctx.zf = bit(1 << 6);
    ctx.sf = bit(1 << 7);
    ctx.df = bit(1 << 10);
    ctx.of = bit(1 << 11);
}

fn fxsave_image(ctx: &RegisterContext) -> [u8; FXSAVE_AREA] {
    const FSW_TOP_SHIFT: u16 = 11;
    const FSW_TOP: u16 = 0b111 << FSW_TOP_SHIFT;
    const FCW: usize = 0;
    const FSW: usize = 2;
    const FTW: usize = 4;
    const MXCSR: usize = 24;
    const MXCSR_MASK_AT: usize = 28;
    const ST0: usize = 32;
    const XMM0: usize = 160;
    const SLOT: usize = 16;
    let mut area = [0u8; FXSAVE_AREA];
    let sw = (ctx.fpu_sw & !FSW_TOP) | ((ctx.fpu_top & 0b111) << FSW_TOP_SHIFT);
    area[FCW..FCW + 2].copy_from_slice(&ctx.fpu_cw.to_le_bytes());
    area[FSW..FSW + 2].copy_from_slice(&sw.to_le_bytes());
    area[FTW] = ctx.fpu_tag as u8;
    area[MXCSR..MXCSR + 4].copy_from_slice(&ctx.mxcsr.to_le_bytes());
    area[MXCSR_MASK_AT..MXCSR_MASK_AT + 4].copy_from_slice(&MXCSR_MASK.to_le_bytes());
    for i in 0..8 {
        let [mantissa, sign_exp] = ctx.fpr[(usize::from(ctx.fpu_top) + i) & 7];
        let at = ST0 + i * SLOT;
        area[at..at + 8].copy_from_slice(&mantissa.to_le_bytes());
        area[at + 8..at + 10].copy_from_slice(&(sign_exp as u16).to_le_bytes());
    }
    for (i, [lo, hi]) in ctx.xmm.iter().enumerate() {
        let at = XMM0 + i * SLOT;
        area[at..at + 8].copy_from_slice(&lo.to_le_bytes());
        area[at + 8..at + 16].copy_from_slice(&hi.to_le_bytes());
    }
    area
}

fn fxsave_restore(ctx: &mut RegisterContext, area: &[u8; FXSAVE_AREA]) -> Result<(), &'static str> {
    const FSW_TOP_SHIFT: u16 = 11;
    const FSW_TOP: u16 = 0b111 << FSW_TOP_SHIFT;
    const FCW: usize = 0;
    const FSW: usize = 2;
    const FTW: usize = 4;
    const MXCSR: usize = 24;
    const ST0: usize = 32;
    const XMM0: usize = 160;
    const SLOT: usize = 16;
    let word = |at: usize| u16::from_le_bytes([area[at], area[at + 1]]);
    let mxcsr = u32::from_le_bytes(area[MXCSR..MXCSR + 4].try_into().unwrap());
    if mxcsr & !MXCSR_MASK != 0 {
        return Err("reserved MXCSR bits set, which is a #GP");
    }
    ctx.fpu_cw = word(FCW);
    let sw = word(FSW);
    ctx.fpu_sw = sw & !FSW_TOP;
    ctx.fpu_top = (sw & FSW_TOP) >> FSW_TOP_SHIFT;
    ctx.fpu_tag = u16::from(area[FTW]);
    ctx.mxcsr = mxcsr;
    for i in 0..8 {
        let at = ST0 + i * SLOT;
        let mantissa = u64::from_le_bytes(area[at..at + 8].try_into().unwrap());
        let sign_exp = u64::from(word(at + 8));
        ctx.fpr[(usize::from(ctx.fpu_top) + i) & 7] = [mantissa, sign_exp];
    }
    for (i, xmm) in ctx.xmm.iter_mut().enumerate() {
        let at = XMM0 + i * SLOT;
        *xmm = [
            u64::from_le_bytes(area[at..at + 8].try_into().unwrap()),
            u64::from_le_bytes(area[at + 8..at + 16].try_into().unwrap()),
        ];
    }
    Ok(())
}

/// `struct __darwin_x86_thread_state64`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Registers {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rdi: u64,
    rsi: u64,
    rbp: u64,
    rsp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rip: u64,
    rflags: u64,
    cs: u64,
    fs: u64,
    gs: u64,
}

impl Registers {
    fn of(ctx: &RegisterContext) -> Self {
        Registers {
            rax: ctx.rax,
            rbx: ctx.rbx,
            rcx: ctx.rcx,
            rdx: ctx.rdx,
            rdi: ctx.rdi,
            rsi: ctx.rsi,
            rbp: ctx.rbp,
            rsp: ctx.rsp,
            r8: ctx.r8,
            r9: ctx.r9,
            r10: ctx.r10,
            r11: ctx.r11,
            r12: ctx.r12,
            r13: ctx.r13,
            r14: ctx.r14,
            r15: ctx.r15,
            rip: ctx.rip,
            rflags: flags(ctx),
            cs: ctx.cs.into(),
            fs: ctx.fs.into(),
            gs: ctx.gs.into(),
        }
    }

    /// Everything but the selectors, which `sigreturn` does not load either.
    fn load(&self, ctx: &mut RegisterContext) {
        ctx.rax = self.rax;
        ctx.rbx = self.rbx;
        ctx.rcx = self.rcx;
        ctx.rdx = self.rdx;
        ctx.rdi = self.rdi;
        ctx.rsi = self.rsi;
        ctx.rbp = self.rbp;
        ctx.rsp = self.rsp;
        ctx.r8 = self.r8;
        ctx.r9 = self.r9;
        ctx.r10 = self.r10;
        ctx.r11 = self.r11;
        ctx.r12 = self.r12;
        ctx.r13 = self.r13;
        ctx.r14 = self.r14;
        ctx.r15 = self.r15;
        ctx.rip = self.rip;
        set_flags(ctx, self.rflags);
    }
}

/// `struct __darwin_x86_float_state64`.
#[repr(C)]
struct FloatState {
    reserved: [i32; 2],
    fxsave: [u8; FXSAVE_AREA],
    reserved1: i32,
}

/// `struct __darwin_mcontext64`.
#[repr(C)]
struct Mcontext {
    es: ExceptionState,
    ss: Registers,
    fs: FloatState,
}

/// What is pushed for a handler to point into.
#[repr(C, align(16))]
struct Frame {
    mcontext: Mcontext,
    ucontext: GuestUcontext,
    siginfo: Siginfo,
}

const _: () = {
    assert!(size_of::<AltStack>() == 24);
    assert!(size_of::<GuestUcontext>() == 56);
    assert!(size_of::<Mcontext>() == 712);
    assert!(offset_of!(Mcontext, fs) == 184);
};

/// What the guest installed, with its own address for the handler. Read by a
/// signal handler, so no lock.
struct Action {
    handler: AtomicU64,
    mask: AtomicU32,
    flags: AtomicU32,
}

static ACTIONS: [Action; NSIG] = [const {
    Action {
        handler: AtomicU64::new(0),
        mask: AtomicU32::new(0),
        flags: AtomicU32::new(0),
    }
}; NSIG];

impl Action {
    fn get(&self) -> Disposition {
        Disposition {
            handler: self.handler.load(Ordering::Acquire),
            mask: self.mask.load(Ordering::Relaxed),
            flags: self.flags.load(Ordering::Relaxed),
        }
    }

    fn set(&self, action: Disposition) {
        self.mask.store(action.mask, Ordering::Relaxed);
        self.flags.store(action.flags, Ordering::Relaxed);
        self.handler.store(action.handler, Ordering::Release);
    }
}

/// Record the guest's `action` for `signum`, answering with what to give the host
/// in its place.
pub(crate) fn install(signum: i32, action: Disposition) -> Disposition {
    ACTIONS[signum as usize].set(action);
    Disposition {
        handler: arrived as *const () as u64,
        mask: action.mask,
        // The alternate stack is the guest's. It holds the guest's frames, and
        // not this runtime's.
        flags: action.flags & !flag::SA_ONSTACK,
    }
}

/// What the guest last installed for `signum`.
pub(crate) fn installed(signum: i32) -> Disposition {
    ACTIONS[signum as usize].get()
}

/// Whether the host's `handler` is the one [`install`] answers with.
pub(crate) fn is_ours(handler: u64) -> bool {
    handler == arrived as *const () as u64
}

/// Allow immediate delivery while a guest's host call waits or raises a signal.
#[inline(always)]
pub(crate) fn during_host_call<R>(call: impl FnOnce() -> R) -> R {
    match crate::thread::current().filter(|state| state.context_ptr().is_some()) {
        Some(state) => state.signals().during(state, call),
        None => call(),
    }
}

/// One thread's part in this.
pub(crate) struct ThreadSignals {
    /// The thread is in a host call the guest made, so its published context is
    /// the guest's registers.
    in_host: Cell<bool>,
    /// Signals waiting for the registers to be known, a bit each.
    waiting: AtomicU32,
    infos: UnsafeCell<[MaybeUninit<Siginfo>; NSIG]>,
    altstack: Cell<AltStack>,
}

impl ThreadSignals {
    pub const fn new() -> Self {
        ThreadSignals {
            in_host: Cell::new(false),
            waiting: AtomicU32::new(0),
            infos: UnsafeCell::new([const { MaybeUninit::uninit() }; NSIG]),
            altstack: Cell::new(AltStack::DISABLED),
        }
    }

    /// Whether a signal waits. One load, for the run loop.
    #[inline(always)]
    pub fn waiting(&self) -> bool {
        self.waiting.load(Ordering::Relaxed) != 0
    }

    /// The guest is about to run on this thread. Answers with what to
    /// [`resume`](Self::resume) once it has.
    pub fn enter_guest(&self) -> bool {
        let was = self.in_host.replace(false);
        compiler_fence(Ordering::SeqCst);
        was
    }

    /// Run `call`, a host call the guest whose registers are `ctx` made. A signal
    /// it waits through reaches its handler without it returning.
    #[inline(always)]
    fn during<R>(&self, state: &ThreadState, call: impl FnOnce() -> R) -> R {
        let was_in_host = self.in_host.get();
        self.resume(state, true);
        let result = call();
        self.in_host.set(was_in_host);
        compiler_fence(Ordering::SeqCst);
        result
    }

    /// Undo [`enter_guest`](Self::enter_guest), which answered `in_host`.
    pub fn resume(&self, state: &ThreadState, in_host: bool) {
        self.in_host.set(in_host);
        compiler_fence(Ordering::SeqCst);
        // One that arrived before the line above is not coming again.
        if in_host && self.waiting() {
            self.deliver(state);
        }
    }

    /// Run the handlers of the signals that wait, where the published context is
    /// the guest's registers.
    #[cold]
    pub fn deliver(&self, state: &ThreadState) {
        let _errno = darwin::errno::Held::now();
        let (Some(vm), Some(ctx)) = (crate::thunk::current(), state.context_ptr()) else {
            return;
        };
        let before = darwin::signal::block(0);
        let mut mask = before;
        loop {
            let ready = self.waiting.load(Ordering::Relaxed) & !mask;
            if ready == 0 {
                break;
            }
            let signum = ready.trailing_zeros() as i32 + 1;
            let action = installed(signum);
            // Blocked first, so that this one can be neither posted again while it
            // is taken nor interrupt its own handler.
            darwin::signal::set_mask(mask | handler_mask(signum, &action));
            // SAFETY: the bit says it was written, and it cannot be written now.
            let info = unsafe { (*self.infos.get())[signum as usize].assume_init() };
            self.waiting.fetch_and(!bit(signum), Ordering::Relaxed);
            mask = run(vm, state, ctx, signum, &action, &info, mask);
            darwin::signal::set_mask(mask);
        }
    }

    /// Keep `info` until the thread's registers are known. A signal already
    /// waiting absorbs it, as a pending one does.
    fn post(&self, signum: i32, info: &Siginfo) {
        if self.waiting.load(Ordering::Relaxed) & bit(signum) != 0 {
            return;
        }
        // SAFETY: only this thread writes it, with the signal blocked.
        unsafe { (*self.infos.get())[signum as usize].write(*info) };
        self.waiting.fetch_or(bit(signum), Ordering::Release);
    }

    /// `sigaltstack`: what was set before, on a thread whose stack pointer is `rsp`.
    /// An error is an `errno`.
    pub fn set_altstack(&self, rsp: u64, new: Option<AltStack>) -> Result<AltStack, i32> {
        /// `MINSIGSTKSZ`.
        const MINIMUM: u64 = 32768;

        let mut old = self.altstack.get();
        let on_it = old.holds(rsp);
        if let Some(new) = new {
            if on_it {
                return Err(libc::EPERM);
            }
            if new.flags & !SS_DISABLE != 0 {
                return Err(libc::EINVAL);
            }
            let disable = new.flags & SS_DISABLE != 0;
            if !disable && new.size < MINIMUM {
                return Err(libc::ENOMEM);
            }
            self.altstack.set(match disable {
                true => AltStack::DISABLED,
                false => new,
            });
        }
        if on_it {
            old.flags |= SS_ONSTACK;
        }
        Ok(old)
    }
}

fn bit(signum: i32) -> u32 {
    1 << (signum - 1)
}

/// What is blocked while the handler of `action` runs, besides what already was.
fn handler_mask(signum: i32, action: &Disposition) -> u32 {
    match action.flags & flag::SA_NODEFER != 0 {
        true => action.mask,
        false => action.mask | bit(signum),
    }
}

/// The host's handler for every signal [`install`] was given.
extern "C" fn arrived(signum: i32, info: *mut Siginfo, ucontext: *mut Ucontext) {
    let _errno = darwin::errno::Held::now();
    // SAFETY: `darwin::signal` enters a handler with its own live structures.
    let (info, ucontext) = unsafe { (&*info, ucontext.as_mut()) };
    let Some(state) = crate::thread::current() else {
        // FIXME (ACCURACY): the host picked a thread of this runtime's own for a
        // signal sent to the process, and who sent it is lost on the way.
        crate::thread::forward_signal(signum);
        return;
    };
    let signals = state.signals();
    if signals.in_host.get()
        && let (Some(vm), Some(ctx), Some(ucontext)) =
            (crate::thunk::current(), state.context_ptr(), ucontext)
    {
        let mask = ucontext.sigmask();
        let action = installed(signum);
        ucontext.set_sigmask(run(vm, state, ctx, signum, &action, info, mask));
        return;
    }
    signals.post(signum, info);
    crate::thread::break_links();
}

/// Run the guest's handler for `signum` over the registers in `ctx`, and load what
/// it leaves in them. `mask` is the mask it interrupted; answers with the one to
/// return to.
fn run(
    vm: &Vm,
    state: &ThreadState,
    ctx: *mut RegisterContext,
    signum: i32,
    action: &Disposition,
    info: &Siginfo,
    mask: u32,
) -> u32 {
    let in_host = state.signals().in_host.get();
    // SAFETY: this thread's own published context. Nothing else runs on the thread
    // until this returns, and a host call has read its arguments already.
    let interrupted = unsafe { &*ctx };
    let before = Registers::of(interrupted);
    let fxsave = fxsave_image(interrupted);
    let es = ExceptionState::default();
    let at = push(state, interrupted, es, action, info, mask);
    let rsp = push_return(at, 0);

    let mut args = RegisterContext::new();
    set_arguments(&mut args, signum, at);
    if let Err(err) = vm.jump_to(action.handler, args, rsp) {
        vm.set_pending(err);
        return mask;
    }

    // SAFETY: the frame is still the handler's to have changed, and `ctx` is as above.
    let (frame, ctx) = unsafe { (&*(at as usize as *const Frame), &mut *ctx) };
    let mut after = frame.mcontext.ss;
    if in_host {
        // FIXME (ACCURACY): a handler that redirects a thread blocked in a call has
        // the call finish first, and then return where it was going to.
        after.rip = before.rip;
        after.rsp = before.rsp;
    }
    if after != before {
        after.load(ctx);
    }
    if frame.mcontext.fs.fxsave != fxsave {
        load_fxsave(ctx, &frame.mcontext.fs.fxsave);
    }
    frame.ucontext.sigmask
}

fn load_fxsave(ctx: &mut RegisterContext, area: &[u8; FXSAVE_AREA]) {
    if let Err(reason) = fxsave_restore(ctx, area) {
        eprintln!("rosemary: a signal handler left a bad FPU state: {reason}");
    }
}

/// Write the [`Frame`] for a handler of `action` over the registers in `ctx`, on the
/// stack the handler runs on, and answer with its address.
fn push(
    state: &ThreadState,
    ctx: &RegisterContext,
    es: ExceptionState,
    action: &Disposition,
    info: &Siginfo,
    mask: u32,
) -> u64 {
    let altstack = state.signals().altstack.get();
    let before = Registers::of(ctx);
    let on_it = altstack.holds(before.rsp);
    let onto_it =
        !on_it && action.flags & flag::SA_ONSTACK != 0 && altstack.flags & SS_DISABLE == 0;
    let top = match onto_it {
        true => altstack.sp + altstack.size,
        false => before.rsp - RED_ZONE,
    };
    let at = (top - size_of::<Frame>() as u64) & !(align_of::<Frame>() as u64 - 1);
    let frame = at as usize as *mut Frame;
    // SAFETY: the guest's stack, which the kernel would write to just the same.
    unsafe {
        frame.write(Frame {
            mcontext: Mcontext {
                es,
                ss: before,
                fs: FloatState {
                    reserved: [0; 2],
                    fxsave: fxsave_image(ctx),
                    reserved1: 0,
                },
            },
            ucontext: GuestUcontext {
                onstack: i32::from(on_it || onto_it),
                sigmask: mask,
                stack: AltStack {
                    flags: match on_it || onto_it {
                        true => SS_ONSTACK,
                        false => altstack.flags,
                    },
                    ..altstack
                },
                link: 0,
                mcsize: size_of::<Mcontext>() as u64,
                mcontext: at + offset_of!(Frame, mcontext) as u64,
            },
            siginfo: *info,
        })
    };
    at
}

/// Push the address the handler of the frame at `at` returns to, answering with the
/// stack pointer it is entered with.
fn push_return(at: u64, address: u64) -> u64 {
    let rsp = at - size_of::<u64>() as u64;
    // SAFETY: below the frame, on the guest's stack.
    unsafe { (rsp as usize as *mut u64).write(address) };
    rsp
}

/// The arguments of a handler whose frame is at `at`.
fn set_arguments(ctx: &mut RegisterContext, signum: i32, at: u64) {
    ctx.rdi = signum as u64;
    ctx.rsi = at + offset_of!(Frame, siginfo) as u64;
    ctx.rdx = at + offset_of!(Frame, ucontext) as u64;
}

/// What an exit means as a signal: its number and code, the trap number, and how far
/// past the instruction the thread stops.
fn raised_by(exit: ExitReason) -> Option<(i32, Code, u16, u64)> {
    Some(match exit {
        ExitReason::Ud2 | ExitReason::InvalidInstruction => {
            (signum::SIGILL, Code::IllegalOpcode, T_INVALID_OPCODE, 0)
        }
        ExitReason::Breakpoint => (signum::SIGTRAP, Code::Breakpoint, T_INT3, INT3_LENGTH),
        ExitReason::DivideError => (signum::SIGFPE, Code::IntegerDivide, T_DIVIDE_ERROR, 0),
        _ => return None,
    })
}

/// Continue the guest in its handler for the signal the instruction at `ctx.rip`
/// raised, answering whether there is anything to continue.
///
/// The handler runs in the same entry as the code it interrupts, so it can leave with
/// `siglongjmp`. Returning takes it to [`sigreturn`].
pub(crate) fn trap(
    vm: &Vm,
    state: &ThreadState,
    ctx: &mut RegisterContext,
    exit: ExitReason,
) -> bool {
    let Some((signum, code, trapno, length)) = raised_by(exit) else {
        return false;
    };
    let mask = darwin::signal::block(0);
    let action = crate::signal::disposition(signum, vm);
    if action.handler == SIG_IGN {
        // As on macOS, an ignored fault is taken again, forever.
        ctx.rip += length;
        return true;
    }
    if !vm.program.is_guest_address(action.handler) {
        return false;
    }
    if mask & bit(signum) != 0 {
        // A blocked fault is taken again forever, too. A blocked trap is left pending,
        // which this cannot do, so it is refused.
        return length == 0;
    }
    crate::signal::reset_if_one_shot(signum, &action);

    ctx.rip += length;
    let info = Siginfo::raised(signum, code, ctx.rip);
    let es = ExceptionState {
        trapno,
        ..Default::default()
    };
    enter_handler(state, ctx, signum, &action, &info, es, mask);
    true
}

/// Point `ctx` at the handler of `action`, over a frame describing the registers it
/// holds now. `mask` is the one the handler returns to.
fn enter_handler(
    state: &ThreadState,
    ctx: &mut RegisterContext,
    signum: i32,
    action: &Disposition,
    info: &Siginfo,
    es: ExceptionState,
    mask: u32,
) {
    let at = push(state, ctx, es, action, info, mask);
    set_arguments(ctx, signum, at);
    ctx.df = 0;
    ctx.rip = action.handler;
    ctx.rsp = push_return(at, 0);
    state.rsp.set(ctx.rsp);
    darwin::signal::set_mask(mask | handler_mask(signum, action));
}

/// Continue from what a handler [`trap`] entered left in its frame, which its return
/// put on top of the stack.
pub(crate) fn sigreturn(state: &ThreadState, ctx: &mut RegisterContext) {
    // SAFETY: only `trap` hands out the address this is reached through.
    let frame = unsafe { &*(ctx.rsp as usize as *const Frame) };
    let mask = frame.ucontext.sigmask;
    load_fxsave(ctx, &frame.mcontext.fs.fxsave);
    frame.mcontext.ss.load(ctx);
    state.rsp.set(ctx.rsp);
    darwin::signal::set_mask(mask);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_survive_the_round_trip() {
        let mut ctx = RegisterContext::new();
        (ctx.rax, ctx.rbx, ctx.r15, ctx.rip, ctx.zf) = (1, 2, 3, 4, 1);
        let state = Registers::of(&ctx);
        let mut loaded = RegisterContext::new();
        state.load(&mut loaded);
        assert_eq!(Registers::of(&loaded), state);
        assert_eq!((loaded.rbx, loaded.zf), (2, 1));
    }

    #[test]
    fn an_alternate_stack_in_use_cannot_be_replaced() {
        let signals = ThreadSignals::new();
        let stack = AltStack {
            sp: 0x10000,
            size: 0x10000,
            flags: 0,
        };
        assert_eq!(signals.set_altstack(0, Some(stack)), Ok(AltStack::DISABLED));
        assert_eq!(signals.set_altstack(0x18000, Some(stack)), Err(libc::EPERM));
        let in_use = signals.set_altstack(0x18000, None).unwrap();
        assert_eq!(in_use.flags, SS_ONSTACK);
        assert_eq!(signals.set_altstack(0, None), Ok(stack));
    }

    #[test]
    fn a_small_alternate_stack_is_refused() {
        let small = AltStack {
            sp: 0x10000,
            size: 1024,
            flags: 0,
        };
        assert_eq!(
            ThreadSignals::new().set_altstack(0, Some(small)),
            Err(libc::ENOMEM)
        );
    }
}
