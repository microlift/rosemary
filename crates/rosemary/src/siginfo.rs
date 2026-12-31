//! Emulated signal handlers, entered with Darwin's structures.
//!
//! Even a one-argument handler must not re-enter a busy compiler or code cache.
//! An `SA_SIGINFO` handler can also change the registers it interrupted.
//! This runtime can state them only where the thread is out of translated
//! code: inside an import, or between two regions. A signal that finds the thread
//! anywhere else waits for the next such point, which the thread is hurried to: without
//! its link table, translated code leaves at its next exit or turn of a loop.
//!
//! An instruction that raises a signal by leaving translated code has stated its
//! registers on the way out, so [`trap`] enters its handler at once.

use std::cell::{Cell, UnsafeCell};
use std::mem::{MaybeUninit, offset_of};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, compiler_fence};

use darwin::signal::{Disposition, Siginfo, Ucontext, flag, signum};
use microlift::core::exit::ExitReason;

use crate::guest::{Guest, GuestContext, with_guest};
use crate::mcontext::{MachineContext, Raised, Trap};
use crate::thread::ThreadState;
use crate::vm::Vm;

/// Darwin's signals are 1 to `NSIG - 1`.
const NSIG: usize = 32;

/// What either ABI lets a leaf function use below its stack pointer.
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

/// What is pushed for a handler to point into.
#[repr(C, align(16))]
struct Frame<M> {
    mcontext: M,
    ucontext: GuestUcontext,
    siginfo: Siginfo,
}

const _: () = {
    assert!(size_of::<AltStack>() == 24);
    assert!(size_of::<GuestUcontext>() == 56);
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
        flags: (action.flags & !flag::SA_ONSTACK) | flag::SA_SIGINFO,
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
    during_host_call_on(crate::thread::current(), call)
}

/// [`during_host_call`] on the thread whose state is already in hand.
#[inline(always)]
pub(crate) fn during_host_call_on<R>(state: Option<&ThreadState>, call: impl FnOnce() -> R) -> R {
    match state.filter(|state| state.context_ptr().is_some()) {
        Some(state) => state.signals().during(state, call),
        None => call(),
    }
}

/// Run `call`, which takes the runtime's locks, as itself and not as part of the host
/// call it may be under: a handler that ran then could need the same ones.
pub(crate) fn outside_host_call<R>(call: impl FnOnce() -> R) -> R {
    let Some(state) = crate::thread::current() else {
        return call();
    };
    let in_host = state.signals().enter_guest();
    let result = call();
    state.signals().resume(state, in_host);
    result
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

    /// Whether a signal waits that the thread does not block.
    #[inline(always)]
    pub fn ready(&self) -> bool {
        self.waiting() && self.waiting.load(Ordering::Relaxed) & !darwin::signal::block(0) != 0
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
        if self.waiting() {
            match in_host {
                true => self.deliver(state),
                // It may have broken the links of an entry that is over by now.
                false => crate::thread::break_links(),
            }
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
            // SAFETY: this thread's own published context. Nothing else runs on the thread
            // until the handler returns, and a host call has read its arguments already.
            let ctx = unsafe { &mut *ctx };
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
        // SAFETY: as in `ThreadSignals::deliver`.
        let ctx = unsafe { &mut *ctx };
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
    ctx: &mut dyn GuestContext,
    signum: i32,
    action: &Disposition,
    info: &Siginfo,
    mask: u32,
) -> u32 {
    with_guest!(C => run_on::<C>(vm, state, C::of_mut(ctx), signum, action, info, mask))
}

fn run_on<C: Guest>(
    vm: &Vm,
    state: &ThreadState,
    ctx: &mut C,
    signum: i32,
    action: &Disposition,
    info: &Siginfo,
    mask: u32,
) -> u32 {
    let in_host = state.signals().in_host.get();
    let before = C::Machine::of(ctx, Trap::None);
    let at = push(state, ctx, Trap::None, action, info, mask);

    let mut args = C::new();
    if action.flags & flag::SA_SIGINFO != 0 {
        set_arguments(&mut args, signum, at);
    } else {
        args.set_arg(0, signum as u64);
    }
    if let Err(err) = vm.jump_with_return(action.handler, args, at) {
        vm.set_pending(err);
        return mask;
    }

    // SAFETY: the frame is still the handler's to have changed.
    let frame = unsafe { &mut *(at as usize as *mut Frame<C::Machine>) };
    if in_host {
        // FIXME (ACCURACY): a handler that redirects a thread blocked in a call has
        // the call finish first, and then return where it was going to.
        frame.mcontext.stay_at(&before);
    }
    frame.mcontext.load_changes(&before, ctx);
    frame.ucontext.sigmask
}

/// Write the [`Frame`] for a handler of `action` over the registers in `ctx`, on the
/// stack the handler runs on, and answer with its address.
fn push<C: Guest>(
    state: &ThreadState,
    ctx: &C,
    trap: Trap,
    action: &Disposition,
    info: &Siginfo,
    mask: u32,
) -> u64 {
    type Pushed<C> = Frame<<C as Guest>::Machine>;

    let altstack = state.signals().altstack.get();
    let on_it = altstack.holds(ctx.sp());
    let onto_it =
        !on_it && action.flags & flag::SA_ONSTACK != 0 && altstack.flags & SS_DISABLE == 0;
    let top = match onto_it {
        true => altstack.sp + altstack.size,
        false => ctx.sp() - RED_ZONE,
    };
    let at = (top - size_of::<Pushed<C>>() as u64) & !(align_of::<Pushed<C>>() as u64 - 1);
    let frame = at as usize as *mut Pushed<C>;
    // SAFETY: the guest's stack, which the kernel would write to just the same.
    unsafe {
        frame.write(Frame {
            mcontext: C::Machine::of(ctx, trap),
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
                mcsize: size_of::<C::Machine>() as u64,
                mcontext: at + offset_of!(Pushed<C>, mcontext) as u64,
            },
            siginfo: *info,
        })
    };
    at
}

/// The arguments of a handler whose frame is at `at`.
fn set_arguments<C: Guest>(ctx: &mut C, signum: i32, at: u64) {
    ctx.set_arg(0, signum as u64);
    ctx.set_arg(1, at + offset_of!(Frame<C::Machine>, siginfo) as u64);
    ctx.set_arg(2, at + offset_of!(Frame<C::Machine>, ucontext) as u64);
}

/// Continue the guest in its handler for the signal the instruction at the context's PC
/// raised, answering whether there is anything to continue.
///
/// The handler runs in the same entry as the code it interrupts, so it can leave with
/// `siglongjmp`. Returning takes it to [`sigreturn`].
pub(crate) fn trap<C: Guest>(vm: &Vm, state: &ThreadState, ctx: &mut C, exit: ExitReason) -> bool {
    let Some(Raised {
        signum,
        code,
        length,
    }) = crate::mcontext::raised_by(ctx.arch(), exit)
    else {
        return false;
    };
    let mask = darwin::signal::block(0);
    let action = crate::signal::disposition(signum, vm);
    let stopped = ctx.pc() + length;
    if action.handler == SIG_IGN {
        // As on macOS, an ignored fault is taken again, forever.
        ctx.set_pc(stopped);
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

    ctx.set_pc(stopped);
    let info = Siginfo::raised(signum, code, stopped);
    enter_handler(state, ctx, signum, &action, &info, Trap::Exit(exit), mask);
    true
}

/// Continue the guest in its handler for the memory fault the instruction at the
/// context's PC took, with `ctx` the registers from before it. Answers whether there is
/// a handler to continue in.
pub(crate) fn fault<C: Guest>(
    vm: &Vm,
    state: &ThreadState,
    ctx: &mut C,
    fault: &crate::recover::Fault,
) -> bool {
    let signum = fault.signum;
    let mask = darwin::signal::block(0);
    let action = crate::signal::disposition(signum, vm);
    // An ignored or blocked fault is taken again forever on macOS; refused here,
    // as one with no handler is.
    if !vm.program.is_guest_address(action.handler) || mask & bit(signum) != 0 {
        return false;
    }
    crate::signal::reset_if_one_shot(signum, &action);

    let info = Siginfo::raised(signum, fault.code, fault.addr);
    let trap = Trap::Memory {
        address: fault.addr,
        // FIXME (ACCURACY): a host that does not say whether the access was a store
        // reports a load.
        write: fault.write == Some(true),
    };
    enter_handler(state, ctx, signum, &action, &info, trap, mask);
    true
}

/// Point `ctx` at the handler of `action`, over a frame describing the registers it
/// holds now. `mask` is the one the handler returns to.
fn enter_handler<C: Guest>(
    state: &ThreadState,
    ctx: &mut C,
    signum: i32,
    action: &Disposition,
    info: &Siginfo,
    trap: Trap,
    mask: u32,
) {
    let at = push(state, ctx, trap, action, info, mask);
    set_arguments(ctx, signum, at);
    if let Some(ctx) = ctx.x86_64_mut() {
        ctx.df = 0;
    }
    ctx.set_pc(action.handler);
    ctx.set_sp(at);
    let returns_to = crate::retstub::sigreturn();
    if let Some(slot) = ctx.begin_call(returns_to) {
        // SAFETY: below the frame, on the guest's stack.
        unsafe { (slot as usize as *mut u64).write(returns_to) };
    }
    state.rsp.set(ctx.sp());
    darwin::signal::set_mask(mask | handler_mask(signum, action));
}

/// Continue from what a handler [`trap`] entered left in its frame, which its return
/// put on top of the stack.
pub(crate) fn sigreturn<C: Guest>(state: &ThreadState, ctx: &mut C) {
    // SAFETY: only `trap` hands out the address this is reached through.
    let frame = unsafe { &*(ctx.sp() as usize as *const Frame<C::Machine>) };
    let mask = frame.ucontext.sigmask;
    frame.mcontext.load(ctx);
    state.rsp.set(ctx.sp());
    darwin::signal::set_mask(mask);
}

#[cfg(test)]
mod tests {
    use super::*;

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
