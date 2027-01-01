use std::sync::Arc;

use microlift::arch::aarch64::context::{Aarch64Callbacks, Aarch64RegisterContext};
use microlift::arch::x86_64::context::{RegisterContext, X86_64Callbacks};
use microlift::core::bridge::{
    BridgeEffects, BridgeImport, ImportKind, ImportRegistry, RESUME_CALLED, RESUME_LINKED, RegMask,
};
use microlift::core::exit::{ExitReason, TransferKind};

use crate::guest::{Guest, GuestContext, with_guest};
use crate::thread::Redirect;

/// The call was serviced; continue inline.
pub const HANDLED: u32 = 0;

/// The run loop should take over. The exit reason in the context says how.
const EXIT: u32 = 1;

/// Continue the guest wherever the context now says, without servicing anything
/// further.
fn resume(pending: bool, ctx: &mut dyn GuestContext) -> u32 {
    ctx.exit_reason = ExitReason::UnknownJump as u32;
    ctx.exit_code = TransferKind::IndirectJump as u32;
    match pending {
        true => EXIT,
        false => RESUME_LINKED,
    }
}

/// Answer a call that was serviced, and redirected the guest as `redirect` says.
fn answer(
    redirect: Redirect,
    state: Option<&crate::thread::ThreadState>,
    ctx: &mut dyn GuestContext,
) -> u32 {
    match (redirect, state) {
        (Redirect::None, _) => settle(state, ctx),
        // Only the region knows where its own return is predicted to go, so it links.
        (Redirect::Call, Some(thread)) if crate::jit::side_stack().is_some() && !pending(state) => {
            resume(false, ctx);
            let row = thread.code().link_row(ctx.pc());
            ctx.set_link_hit(row);
            RESUME_CALLED
        }
        (Redirect::Jump | Redirect::Call, _) => resume(pending(state), ctx),
    }
}

/// Hand the call back to the run loop, exactly as if no bridge had been registered.
fn defer(_ctx: &mut dyn GuestContext) -> u32 {
    EXIT
}

/// Continue inline - unless something failed underneath the call.
///
/// A host function this runtime forwards to may call *back* into the guest, and a
/// failure there cannot be returned through the host frame in the middle.
fn settle(state: Option<&crate::thread::ThreadState>, ctx: &mut dyn GuestContext) -> u32 {
    match pending(state) {
        true => resume(true, ctx),
        false => HANDLED,
    }
}

/// Whether an error is parked on this thread, from the state already in hand.
///
/// The state is passed rather than looked up because every read of it is a
/// `pthread_getspecific`, and an indirect call that is serviced inline asks this
/// question twice - see [`indirect_call`].
fn pending(state: Option<&crate::thread::ThreadState>) -> bool {
    state.is_some_and(|s| s.pending.borrow().is_some())
}

/// Record the guest stack pointer the way a VM exit would have.
fn publish_rsp(state: Option<&crate::thread::ThreadState>, ctx: &dyn GuestContext) {
    if let Some(state) = state {
        state.rsp.set(ctx.sp());
    }
}

/// Run `body`, turning a Rust **panic** into a parked [`VmError`].
///
/// The bridges are `extern "C"`, so a panic escaping one aborts the process with `panic
/// in a function that cannot unwind` - a message naming this runtime's calling
/// convention and nothing about the guest.
///
/// A panic here is a bug in this runtime rather than something the guest did, which is
/// exactly why it should be *reported* rather than aborted on.
fn caught(vm: &crate::vm::Vm, what: &str, body: impl FnOnce() -> u32) -> u32 {
    // `AssertUnwindSafe` because the only state crossing in is the guest's
    // register context and this runtime's own locks, and a panic leaves both in
    // the state the failing operation left them - which is what the parked
    // error then reports on.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(code) => code,
        Err(payload) => {
            let detail = panic_message(&*payload);
            vm.set_pending(
                crate::abi::AbiError::Refused {
                    symbol: what.to_string(),
                    reason: Box::leak(format!("the runtime panicked: {detail}").into_boxed_str()),
                }
                .into(),
            );
            HANDLED
        }
    }
}

/// What a caught panic said, for a diagnostic.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic with no message".to_string())
}

/// Service a call to a registered import.
extern "C" fn import_call<C: Guest>(ctx: *mut C, import_va: u64) -> u32 {
    // SAFETY: microlift passes the context pointer the translation is running
    // on, which the run loop owns for the duration of `Translation::enter` and
    // no one else touches. The borrow ends before this returns.
    let ctx = unsafe { &mut *ctx };
    let Some(vm) = crate::thunk::current() else {
        // No VM published on this thread. Not reachable from the run loop, and
        // the honest answer is the old path rather than a guess.
        return defer(ctx);
    };
    let state = crate::thread::current();
    publish_rsp(state, ctx);
    caught(vm, "<bridged import call>", || {
        match vm.service_import(import_va, ctx, state) {
            Ok(redirect) => answer(redirect, state, ctx),
            Err(err) => {
                vm.set_pending(err);
                resume(true, ctx)
            }
        }
    })
}

/// Service a message or a runtime call that may send one, reached through its
/// [`crate::trampoline`]. A guest method is continued to, and a host one has run when
/// this returns.
extern "C" fn objc_call<C: Guest>(ctx: *mut C, import_va: u64) -> u32 {
    // SAFETY: as in `import_call`.
    let ctx = unsafe { &mut *ctx };
    let (Some(vm), Some(state), Some(entry)) = (
        crate::thunk::current(),
        crate::thread::current(),
        crate::trampoline::bridged_import(import_va),
    ) else {
        return defer(ctx);
    };
    publish_rsp(Some(state), ctx);
    caught(vm, "<bridged Objective-C call>", || {
        state.took_redirect();
        // The jump popped the return address into the PC, as a call that exits leaves it.
        state.set_entered_by_jump(false);
        match entry.call_bridged(vm, state, ctx) {
            Ok(()) => answer(state.take_redirect(), Some(state), ctx),
            Err(err) => {
                vm.set_pending(err.into());
                resume(true, ctx)
            }
        }
    })
}

/// Decide what an indirect call through a runtime-computed address means, and make it
/// if it is a host call.
extern "C" fn indirect_call<C: Guest>(ctx: *mut C, target: u64) -> u32 {
    // SAFETY: as in `import_call`.
    let ctx = unsafe { &mut *ctx };
    let Some(vm) = crate::thunk::current() else {
        return defer(ctx);
    };
    // Read once, and handed to everything below that wants it: this is the hottest
    // host function in the runtime, and each of the three readers it replaced was a
    // `pthread_getspecific` of its own.
    let state = crate::thread::current();
    publish_rsp(state, ctx);
    caught(vm, "<bridged indirect call>", || {
        match vm.dispatch_indirect_bridged(target, ctx, state) {
            Ok(redirect) => answer(redirect, state, ctx),
            Err(err) => {
                vm.set_pending(err);
                resume(true, ctx)
            }
        }
    })
}

/// The PC a callback leaves behind once it has parked an error: not guest code and
/// in no link table, so the region it returns into dispatches it straight back to
/// the run loop, which raises the parked error instead of ever looking it up.
///
/// **Not zero.** A link table's rows start zeroed, so a probe for `0` matches an
/// empty row and jumps to the host code it names, which is also zero. `u64::MAX`
/// is the address no row can hold and no guest can be at.
const ABORT_PC: u64 = u64::MAX;

/// Park `err` and stop the guest at the region's next dispatch.
///
/// A callback returns `()`, so it cannot hand a failure back the way a bridge
/// does, and returning normally would resume a guest that has an unserviced
/// event behind it.
fn abort(vm: &crate::vm::Vm, ctx: &mut dyn GuestContext, err: crate::vm::VmError) {
    vm.set_pending(err);
    ctx.set_pc(ABORT_PC);
}

/// End the process, for a callback reached with no VM published on this thread.
///
/// Not reachable from the run loop, which publishes the VM around every entry into
/// guest code; and there is nothing better to do about it than say so, since the
/// alternative is a guest resumed past an event nothing serviced.
fn no_vm(what: &str) -> ! {
    eprintln!("rosemary: {what} with no VM on this thread, which cannot be serviced");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    std::process::abort()
}

/// Service a guest `syscall`.
///
/// Under high-level emulation the host's libSystem issues the real syscalls
/// natively, so a guest `syscall` means hand-written assembly: it goes to the same
/// table a native guest's raw syscalls reach, except for the machine-dependent trap
/// that sets `%gs`, which only the guest context can carry out. The PC is the
/// return address, as it was on the old exit.
unsafe extern "C" fn syscall(ctx: *mut RegisterContext) {
    use darwin::syscall::numbers::{SYSCALL_CLASS_MDEP, SYSCALL_CLASS_UNIX, mdep};

    // SAFETY: as in `import_call`.
    let ctx = unsafe { &mut *ctx };
    let (class, number) = darwin::syscall::split_syscall_number(ctx.rax);
    if (class, number) == (SYSCALL_CLASS_MDEP, mdep::thread_fast_set_cthread_self64) {
        let base = ctx.rdi;
        crate::shims::tsd::set_cthread_self(ctx, base);
        // FIXME (ACCURACY): xnu returns the `USER_CTHREAD` selector, which a
        // 64-bit caller never reads.
        ctx.rax = 0;
        return;
    }
    if (class, number) == (SYSCALL_CLASS_MDEP, mdep::i386_set_ldt64) {
        // A BSD-style machdep call, so it fails as a BSD syscall does.
        ctx.rax = crate::shims::ldt::SET_LDT_ERRNO as u64;
        ctx.cf = 1;
        return;
    }
    let args = [ctx.rdi, ctx.rsi, ctx.rdx, ctx.r10, ctx.r8, ctx.r9];
    // A BSD syscall reports failure by setting CF, with the positive `errno` in
    // `%rax`; a Mach trap answers a `kern_return_t` and leaves the flags alone.
    match darwin::syscall::guest_syscall(ctx.rax, args) {
        Some(Ok(value)) => {
            ctx.rax = value;
            if class == SYSCALL_CLASS_UNIX {
                ctx.cf = 0;
            }
        }
        Some(Err(errno)) => {
            ctx.rax = errno as u64;
            ctx.cf = 1;
        }
        None => {
            let number = ctx.rax;
            unknown_syscall(ctx, number);
        }
    }
}

/// [`syscall`] for `svc #0x80`: the number is in `x16`, positive for a BSD syscall and
/// negative for a Mach trap.
///
/// FIXME (ACCURACY): the platform syscalls and the two commpage time traps, whose numbers
/// have a class of their own, are not serviced. libSystem alone makes them.
unsafe extern "C" fn svc(ctx: *mut Aarch64RegisterContext) {
    use darwin::syscall::numbers::{SYSCALL_CLASS_MACH, SYSCALL_CLASS_UNIX};

    /// Where a syscall number goes.
    const X16: usize = 16;

    // SAFETY: as in `import_call`.
    let ctx = unsafe { &mut *ctx };
    // The kernel reads a 32-bit number.
    let number = ctx.x[X16] as i32;
    let (class, index) = match number {
        ..0 => (SYSCALL_CLASS_MACH, number.unsigned_abs()),
        _ => (SYSCALL_CLASS_UNIX, number as u32),
    };
    let unified = darwin::syscall::join_syscall_number(class, index);
    let args = *ctx.x.first_chunk().expect("eight argument registers");
    match darwin::syscall::guest_syscall(unified, args) {
        Some(Ok(value)) => {
            ctx.x[0] = value;
            if class == SYSCALL_CLASS_UNIX {
                ctx.c = 0;
            }
        }
        Some(Err(errno)) => {
            ctx.x[0] = errno as u64;
            ctx.c = 1;
        }
        None => unknown_syscall(ctx, number as i64 as u64),
    }
}

/// Stop at a syscall nothing here services.
fn unknown_syscall(ctx: &mut dyn GuestContext, number: u64) {
    let Some(vm) = crate::thunk::current() else {
        no_vm("a guest syscall")
    };
    let pc = ctx.pc();
    abort(vm, ctx, crate::vm::VmError::Syscall { number, pc });
}

/// Perform the instructions the recompiler declined to lift, at the PC it left.
unsafe extern "C" fn interpret(ctx: *mut RegisterContext, instructions: u64) {
    // SAFETY: as in `import_call`.
    let ctx = unsafe { &mut *ctx };
    let Some(vm) = crate::thunk::current() else {
        no_vm("an instruction for the interpreter")
    };
    let state = crate::thread::current();
    publish_rsp(state, ctx);
    // `AssertUnwindSafe` for the reason `caught` gives: a panic here is a bug in
    // this runtime, and one worth reporting rather than aborting on.
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::interp::run(ctx, &mut vm.view(), instructions)
    }));
    match done {
        Ok(Ok(())) => {}
        Ok(Err(err)) => abort(vm, ctx, err),
        // The PC advances per finished instruction, so it names the one that panicked.
        Err(payload) => {
            let (pc, why) = (ctx.rip, panic_message(&*payload));
            let what = format!("the runtime panicked: {why}");
            abort(vm, ctx, crate::vm::VmError::Interpret { pc, what });
        }
    }
}

/// [`interpret`] for a processor with no interpreter: say which instruction it was.
unsafe extern "C" fn refuse(ctx: *mut Aarch64RegisterContext, _instructions: u64) {
    // SAFETY: as in `import_call`.
    let ctx = unsafe { &mut *ctx };
    let Some(vm) = crate::thunk::current() else {
        no_vm("an instruction for the interpreter")
    };
    let pc = ctx.pc;
    let word = crate::region::ARM64_INSTRUCTION_LEN;
    let view = vm.view();
    let mem: &dyn crate::abi::GuestMemory = &view;
    let what = match mem.read_bytes(pc, word, "<instruction>") {
        Ok(word) => crate::region::describe_arm64(&word, pc),
        Err(_) => "unreadable".to_string(),
    };
    abort(vm, ctx, crate::vm::VmError::Interpret { pc, what });
}

/// The callbacks an x86-64 context carries. See [`crate::vm::Vm::enter`].
pub fn x86_64_callbacks() -> X86_64Callbacks {
    X86_64Callbacks {
        handle_syscall: syscall,
        interpreter_fallback: interpret,
    }
}

/// The callbacks an arm64 context carries.
pub fn aarch64_callbacks() -> Aarch64Callbacks {
    Aarch64Callbacks {
        handle_syscall: svc,
        interpreter_fallback: refuse,
    }
}

/// The address of a bridge function, as microlift wants it.
fn entry<C>(f: extern "C" fn(*mut C, u64) -> u32) -> *const u8 {
    f as usize as *const u8
}

/// The bridge every registered import is reached through.
pub fn import_bridge() -> BridgeImport {
    // `Direct`, not `Slot`: this function is one address for the life of the
    // process.
    with_guest!(C => BridgeImport::direct("rosemary-import", entry(import_call::<C>)))
}

/// The bridge [`crate::trampoline`]s for Objective-C calls jump to.
///
/// Only a trampoline may use it. It holds no guest state but the pinned registers, so
/// everything else is in the context already, and a call defines no flags.
pub fn objc_bridge() -> BridgeImport {
    /// `RAX` and `RDX`, or `X0` and `X1`.
    const X86_64_RESULTS: RegMask = RegMask::gpr(0).with_gpr(2).with_vec(0).with_vec(1);
    /// An aggregate of up to four floating-point members comes back in `V0` to `V3`.
    const ARM64_RESULTS: RegMask = RegMask {
        gprs: 0b11,
        vecs: 0b1111,
        ..RegMask::NONE
    };
    let reads = RegMask {
        gprs: u32::MAX,
        ..RegMask::NONE
    };
    let results = match crate::guest::arch() {
        crate::guest::Arch::X86_64 => X86_64_RESULTS,
        crate::guest::Arch::Arm64 => ARM64_RESULTS,
    };
    // A guest method is entered with its own registers, and an exception lands with all of
    // its frame's.
    let effects =
        BridgeEffects::new(reads, results).with_exit_writes(RegMask::ALL.without_fp_environment());
    with_guest!(C => BridgeImport::direct("rosemary-objc", entry(objc_call::<C>)))
        .with_effects(effects)
}

/// The bridge every unregistered indirect call is dispatched through.
pub fn indirect_bridge() -> BridgeImport {
    with_guest!(C => BridgeImport::direct("rosemary-indirect", entry(indirect_call::<C>)))
}

/// The imports that did not exist when the `LifterConfig` was built.
#[derive(Debug)]
pub struct DynamicImports;

impl ImportRegistry for DynamicImports {
    fn lookup(&self, va: u64) -> Option<ImportKind> {
        // The synthetic address a [`crate::trampoline`] jumps to, which is the
        // one kind of import that exists only because this runtime made it.
        if let Some(kind) = crate::trampoline::import_kind(va) {
            return Some(kind);
        }
        // Consulted only for addresses absent from `LifterConfig::imports`, so
        // this never has to answer for the root program's own sites.
        let site = crate::dyld::import_at(va)?;
        // A loaded image's imports were bridged wholesale, which is correct and
        // leaves the best case on the table.
        Some(fast_import(site).unwrap_or_else(|| ImportKind::Bridge(import_bridge())))
    }
}

/// `site` as an inline call, if it is one an inline call can express.
fn fast_import(site: &crate::program::ImportSite) -> Option<ImportKind> {
    if site.resolved == 0 || crate::trace::watching(&site.symbol) || site.patchable() {
        return None;
    }
    // Guest-resolved is the exclusion that cannot be skipped, and it is not
    // hypothetical.
    let vm = crate::thunk::current()?;
    if vm.program.is_guest_address(site.resolved) {
        return None;
    }
    let promotion = site.promotion()?;
    Some(ImportKind::Fast(crate::abi::fast_import(site, &promotion)))
}

/// The registry, as [`microlift::core::LifterConfig`] wants it.
pub fn registry() -> Arc<dyn ImportRegistry> {
    Arc::new(DynamicImports)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three answers must stay distinguishable, and only one of them may be
    /// zero: microlift branches on nothing else.
    #[test]
    fn only_handled_is_zero() {
        let mut ctx = RegisterContext::new();
        assert_eq!(HANDLED, 0);
        assert_ne!(resume(false, &mut ctx), 0);
        assert_ne!(resume(true, &mut ctx), 0);
        assert_ne!(defer(&mut ctx), 0);
    }

    /// `resume` must name an exit the run loop answers by continuing at `rip`.
    #[test]
    fn resume_does_not_ask_for_the_call_to_be_repeated() {
        let mut ctx = RegisterContext::new();
        resume(false, &mut ctx);
        assert_eq!(ctx.exit_reason, ExitReason::UnknownJump as u32);
        assert_ne!(ctx.exit_code, TransferKind::DirectCall as u32);
        assert!(TransferKind::try_from(ctx.exit_code).is_ok());
    }

    /// The one difference a parked error makes: the same exit, but not a linkable one.
    #[test]
    fn a_parked_error_is_not_linkable() {
        let mut clean = RegisterContext::new();
        let mut parked = RegisterContext::new();
        assert_eq!(resume(false, &mut clean), RESUME_LINKED);
        assert_eq!(resume(true, &mut parked), EXIT);
        // And the exit itself is identical either way: linkability is a
        // statement about what the host still owes, not about the transfer.
        assert_eq!(clean.exit_reason, parked.exit_reason);
        assert_eq!(clean.exit_code, parked.exit_code);
        assert_eq!(clean.rip, parked.rip);
    }

    /// `defer` leaves microlift's seeded exit intact; that is its whole content.
    #[test]
    fn defer_preserves_the_seeded_exit() {
        let mut ctx = RegisterContext::new();
        ctx.exit_reason = ExitReason::ImportedFunctionCall as u32;
        ctx.imported_function_va = 0x1234;
        defer(&mut ctx);
        assert_eq!(ctx.exit_reason, ExitReason::ImportedFunctionCall as u32);
        assert_eq!(ctx.imported_function_va, 0x1234);
    }

    /// A bridge is reached through its address, and a null one would be a call
    /// to zero from lifted code with nothing to report.
    #[test]
    fn bridges_have_addresses() {
        assert!(!entry(import_call::<RegisterContext>).is_null());
        assert!(!entry(indirect_call::<RegisterContext>).is_null());
        assert_ne!(
            entry(import_call::<RegisterContext>),
            entry(indirect_call::<RegisterContext>)
        );
    }

    /// Nothing is a dynamic import before anything is `dlopen`ed, and the
    /// registry is consulted per call site while lifting - so the empty answer
    /// is the one that has to be cheap and correct.
    #[test]
    fn the_registry_is_empty_until_something_is_loaded() {
        assert!(DynamicImports.lookup(0x1000).is_none());
    }
}
