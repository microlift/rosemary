//! Memory faults in translated code, delivered to the guest's own handler.
//!
//! Microlift records where every guest register is at each instruction that can
//! fault (see [`microlift::core::fault`]). A host `SIGSEGV` or `SIGBUS` there,
//! on a thread whose guest handles the signal, rebuilds the registers into the
//! thread's context and returns from the host handler into [`landed`], which
//! leaves translated code as if its entry had returned. The run loop then enters
//! the guest's handler, as [`crate::siginfo::trap`] does for an instruction that
//! exits on its own.
//!
//! FIXME (ACCURACY): a register no table locates keeps the value the context last
//! held. Such a value is dead to the code that faulted, but a handler that resumes
//! somewhere else may read it.

use std::any::Any;
use std::ffi::{c_int, c_void};
use std::panic::AssertUnwindSafe;

use darwin::signal::Code;
use microlift::core::exit::ExitReason;
use microlift::core::fault::HostState;
#[cfg(target_arch = "aarch64")]
use microlift::core::fpenv::FpEnvironment;
use microlift::runtime::Translation;
use starnix::signal::Machine;
use static_init::dynamic;

use crate::guest::{Guest, GuestContext};
use crate::thread::ThreadState;

/// The host registers [`enter_recoverable`] saves for [`landed`] to put back:
/// the callee-saved ones, the stack pointer, and on AArch64 `FPCR` and `FPSR`.
#[cfg(target_arch = "aarch64")]
const SAVED: usize = 21;
#[cfg(target_arch = "x86_64")]
const SAVED: usize = 6;

/// Where a fault in one entry into translated code returns to.
#[repr(C)]
pub(crate) struct Landing {
    /// Written and read only by the assembly below, which knows the layout.
    saved: [u64; SAVED],
    /// The context the entry was made with, which a fault rebuilds.
    ctx: *mut dyn GuestContext,
    /// Set by [`intercept`] before it returns into [`landed`].
    fault: Option<Fault>,
}

/// A memory fault the guest's handler is to see.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fault {
    /// Darwin's number.
    pub signum: i32,
    pub code: Code,
    /// The address the access was to.
    pub addr: u64,
    /// Whether the access was a store, where the host says.
    pub write: Option<bool>,
    /// How many guest registers no table located.
    pub unknown: u32,
}

/// Set to report every fault delivered this way.
pub const TRACE_ENV: &str = "ROSEMARY_TRACE_GUEST_FAULTS";

/// Report `fault`, taken by the guest instruction at `pc`, under [`TRACE_ENV`].
pub(crate) fn trace(fault: &Fault, pc: u64) {
    #[dynamic]
    static ON: bool = std::env::var_os(TRACE_ENV).is_some_and(|v| v != "0");
    if *ON {
        eprintln!(
            "rosemary: guest fault: signal {} at {pc:#x} on {:#x}, {} registers not located",
            fault.signum, fault.addr, fault.unknown
        );
    }
}

/// Enter `translation` with `ctx` as [`crate::cache::enter`] does. `Err` is a
/// fault the guest handles: `ctx` then holds the registers before the guest
/// instruction that took it, PC included.
#[inline]
pub(crate) fn enter<C: Guest>(
    state: &ThreadState,
    translation: &Translation,
    ctx: &mut C,
) -> Result<ExitReason, Fault> {
    if !crate::signal::handles_faults() || !crate::jit::fault_states() {
        // An outer entry's landing is behind host frames this entry must not skip.
        let outer = state.landing.replace(std::ptr::null_mut());
        let exit = crate::cache::enter(translation, ctx);
        state.landing.set(outer);
        return Ok(exit);
    }
    enter_slow(state, translation, ctx)
}

/// What [`body`] is given.
struct Call<'a, C> {
    translation: &'a Translation,
    ctx: *mut C,
    exit: ExitReason,
    panic: Option<Box<dyn Any + Send>>,
}

/// Runs the [`Call`] at `data`, for the assembly, whose convention on x86-64 is System
/// V's on every host.
#[cfg(target_arch = "aarch64")]
type Body = extern "C" fn(*mut c_void);
#[cfg(target_arch = "x86_64")]
type Body = extern "sysv64" fn(*mut c_void);

#[cfg(target_arch = "aarch64")]
extern "C" fn body<C: Guest>(data: *mut c_void) {
    // SAFETY: `enter_slow` passes its own live `Call`.
    run(unsafe { &mut *data.cast::<Call<C>>() });
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn body<C: Guest>(data: *mut c_void) {
    // SAFETY: as above.
    run(unsafe { &mut *data.cast::<Call<C>>() });
}

fn run<C: Guest>(call: &mut Call<C>) {
    // Caught here because a panic cannot unwind through the assembly frame.
    // SAFETY: nothing else uses the context until the entry is over.
    let entered = std::panic::catch_unwind(AssertUnwindSafe(|| {
        crate::cache::enter(call.translation, unsafe { &mut *call.ctx })
    }));
    match entered {
        Ok(exit) => call.exit = exit,
        Err(panic) => call.panic = Some(panic),
    }
}

#[inline(never)]
fn enter_slow<C: Guest>(
    state: &ThreadState,
    translation: &Translation,
    ctx: &mut C,
) -> Result<ExitReason, Fault> {
    let ctx: *mut C = ctx;
    let mut landing = Landing {
        saved: [0; SAVED],
        ctx,
        fault: None,
    };
    let mut call = Call {
        translation,
        ctx,
        exit: ExitReason::None,
        panic: None,
    };
    let outer = state.landing.replace(&raw mut landing);
    // SAFETY: `landing` outlives the call, and `body` is called with `call`.
    let faulted = unsafe {
        enter_recoverable(
            &raw mut landing,
            body::<C>,
            (&raw mut call).cast::<c_void>(),
        )
    };
    state.landing.set(outer);
    if let Some(panic) = call.panic {
        std::panic::resume_unwind(panic);
    }
    match (faulted, landing.fault) {
        (0, _) => Ok(call.exit),
        (_, Some(fault)) => Err(fault),
        (_, None) => unreachable!("a landing without a fault"),
    }
}

// `enter_recoverable(landing, body, data)` calls `body(data)` and answers 0; a
// fault that [`intercept`] took answers 1 from [`landed`] instead, with the
// registers `enter_recoverable` saved in `landing`.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn enter_recoverable(
    landing: *mut Landing,
    body: Body,
    data: *mut c_void,
) -> u64 {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-16]!",
        "mov x29, sp",
        "stp x19, x20, [x0, #0]",
        "stp x21, x22, [x0, #16]",
        "stp x23, x24, [x0, #32]",
        "stp x25, x26, [x0, #48]",
        "stp x27, x28, [x0, #64]",
        "stp d8, d9, [x0, #80]",
        "stp d10, d11, [x0, #96]",
        "stp d12, d13, [x0, #112]",
        "stp d14, d15, [x0, #128]",
        "mov x9, sp",
        "mrs x10, fpcr",
        "mrs x11, fpsr",
        "stp x9, x10, [x0, #144]",
        "str x11, [x0, #160]",
        "mov x0, x2",
        "blr x1",
        "mov x0, #0",
        "ldp x29, x30, [sp], #16",
        "ret",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn landed(landing: *mut Landing) -> u64 {
    core::arch::naked_asm!(
        "ldp x19, x20, [x0, #0]",
        "ldp x21, x22, [x0, #16]",
        "ldp x23, x24, [x0, #32]",
        "ldp x25, x26, [x0, #48]",
        "ldp x27, x28, [x0, #64]",
        "ldp d8, d9, [x0, #80]",
        "ldp d10, d11, [x0, #96]",
        "ldp d12, d13, [x0, #112]",
        "ldp d14, d15, [x0, #128]",
        "ldp x9, x10, [x0, #144]",
        "ldr x11, [x0, #160]",
        "mov sp, x9",
        // Translated code was not left through the exit that puts these back.
        "msr fpcr, x10",
        "msr fpsr, x11",
        "mov x0, #1",
        "ldp x29, x30, [sp], #16",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "sysv64" fn enter_recoverable(
    landing: *mut Landing,
    body: Body,
    data: *mut c_void,
) -> u64 {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "mov [rdi], rbx",
        "mov [rdi + 8], r12",
        "mov [rdi + 16], r13",
        "mov [rdi + 24], r14",
        "mov [rdi + 32], r15",
        "mov [rdi + 40], rsp",
        "mov rdi, rdx",
        "call rsi",
        "xor eax, eax",
        "pop rbp",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "sysv64" fn landed(landing: *mut Landing) -> u64 {
    core::arch::naked_asm!(
        "mov rbx, [rdi]",
        "mov r12, [rdi + 8]",
        "mov r13, [rdi + 16]",
        "mov r14, [rdi + 24]",
        "mov r15, [rdi + 32]",
        "mov rsp, [rdi + 40]",
        "mov eax, 1",
        "pop rbp",
        "ret",
    )
}

/// The interrupted host registers, as microlift's tables name them.
struct Host<'a>(&'a Machine);

/// Cranelift's canonical frame address is the frame pointer plus the saved
/// frame pointer and return address above it, on both hosts.
const CFA_ABOVE_FP: u64 = 16;

impl Host<'_> {
    fn frame_pointer(&self) -> u64 {
        #[cfg(target_arch = "aarch64")]
        return self.0.x[29];
        #[cfg(target_arch = "x86_64")]
        return self.0.gpr[5];
    }
}

impl HostState for Host<'_> {
    fn int(&self, index: u8) -> u64 {
        #[cfg(target_arch = "aarch64")]
        return match self.0.x.get(usize::from(index)) {
            Some(&value) => value,
            None => self.0.sp,
        };
        #[cfg(target_arch = "x86_64")]
        return self.0.gpr[usize::from(index) % self.0.gpr.len()];
    }

    fn vector(&self, index: u8) -> u128 {
        #[cfg(target_arch = "aarch64")]
        return self
            .0
            .fpsimd
            .map_or(0, |f| f.v[usize::from(index) % f.v.len()]);
        #[cfg(target_arch = "x86_64")]
        return self.0.fxsave.map_or(0, |area| {
            /// Where `FXSAVE` puts `xmm0`, and how far apart the registers are.
            const XMM0: usize = 160;
            const XMM_BYTES: usize = 16;
            let at = XMM0 + XMM_BYTES * (usize::from(index) % 16);
            u128::from_le_bytes(area[at..at + XMM_BYTES].try_into().unwrap_or_default())
        });
    }

    fn frame(&self, offset: i32) -> Option<u128> {
        let at = self
            .frame_pointer()
            .checked_add(CFA_ABOVE_FP)?
            .checked_add_signed(i64::from(offset))?;
        // SAFETY: a slot in the faulting function's own frame, on this thread's
        // stack, which a fault in its code leaves mapped.
        Some(unsafe { (at as usize as *const u128).read_unaligned() })
    }
}

/// Move the exceptions translated code raised in the host's status register into the
/// guest's own, as leaving through an exit does.
fn merge_fp_flags(ctx: &mut dyn GuestContext, machine: &Machine) {
    #[cfg(target_arch = "aarch64")]
    if let FpEnvironment::Native { afp } = crate::jit::fp_environment()
        && let Some(fpsimd) = &machine.fpsimd
    {
        use microlift::arch::aarch64::context::FP_ENVIRONMENT;
        use microlift::arch::x86_64::context::RegisterContext;

        let raised = fpsimd.fpsr.into();
        if let Some(ctx) = ctx.x86_64_mut() {
            ctx.mxcsr |= RegisterContext::fp_environment(afp).guest_flags(raised);
        } else if let Some(ctx) = ctx.aarch64_mut() {
            ctx.fpsr |= FP_ENVIRONMENT.guest_flags(raised);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (ctx, machine);
}

/// Whether the access that faulted was a store, from the host's report of it.
fn was_write(machine: &Machine) -> Option<bool> {
    #[cfg(target_arch = "aarch64")]
    {
        /// `ESR_ELx.EC` for a data abort from a lower and from the same level.
        const EC_DATA_ABORT: [u64; 2] = [0x24, 0x25];
        const EC_SHIFT: u32 = 26;
        const EC_MASK: u64 = 0x3f;
        /// `ISS.WnR`: the abort was a write.
        const WNR: u64 = 1 << 6;
        let ec = (machine.esr >> EC_SHIFT) & EC_MASK;
        EC_DATA_ABORT
            .contains(&ec)
            .then_some(machine.esr & WNR != 0)
    }
    #[cfg(target_arch = "x86_64")]
    {
        /// The page fault error code's `W/R` bit.
        const PF_WRITE: u64 = 1 << 1;
        /// `#PF`.
        const T_PAGE_FAULT: u32 = 14;
        (machine.trapno == T_PAGE_FAULT).then_some(machine.err & PF_WRITE != 0)
    }
}

/// Take a host `SIGSEGV` or `SIGBUS` in translated code that the guest handles:
/// rebuild the guest's registers and have the handler return into [`landed`].
/// Answers whether it did. Async-signal-safe.
pub(crate) fn intercept(host: c_int, info: *mut libc::siginfo_t, raw: *mut c_void) -> bool {
    if !crate::signal::handles_faults() || info.is_null() {
        return false;
    }
    // SAFETY: the kernel's own, live for the handler.
    let info = unsafe { starnix::signal::info(info) };
    let Some((signum, code)) = darwin::signal::memory_fault(host, info.code) else {
        return false;
    };
    if !crate::signal::handles_fault(signum) {
        return false;
    }
    let Some(state) = crate::thread::current() else {
        return false;
    };
    let landing = state.landing.get();
    if landing.is_null() {
        return false;
    }
    // SAFETY: the third argument of the running handler.
    let Some(mut context) = (unsafe { starnix::signal::context(raw) }) else {
        return false;
    };
    // SAFETY: `landing` is the innermost live entry's, and the fault is in the
    // translated code it entered, the only code between the two.
    let landing = unsafe { &mut *landing };
    let pc = context.machine.pc();
    // SAFETY: the context that entry was made with.
    let Some(unknown) =
        (unsafe { crate::fault::recover_guest(pc, &Host(&context.machine), landing.ctx) })
    else {
        return false;
    };
    // SAFETY: as above.
    merge_fp_flags(unsafe { &mut *landing.ctx }, &context.machine);
    landing.fault = Some(Fault {
        signum,
        code,
        addr: info.addr as u64,
        write: was_write(&context.machine),
        unknown,
    });
    let to = landed as *const () as u64;
    let arg = (&raw mut *landing) as u64;
    #[cfg(target_arch = "aarch64")]
    {
        context.machine.pc = to;
        context.machine.x[0] = arg;
    }
    #[cfg(target_arch = "x86_64")]
    {
        context.machine.rip = to;
        context.machine.gpr[7] = arg;
    }
    // SAFETY: the running handler's own context.
    unsafe { starnix::signal::set_context(raw, &context) };
    true
}
