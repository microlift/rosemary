use microlift::arch::aarch64::context::Aarch64RegisterContext;
use microlift::arch::x86_64::context::RegisterContext;

use crate::abi::{AbiError, GuestMemory, Result};
use crate::guest::{Arch, GuestContext};
use crate::shims::bind;

/// The magic word a buffer this runtime wrote begins with.
const MAGIC: u64 = 0x524f_5345_5454_4133; // "ROSEMARY"

/// The words ahead of the registers: [`MAGIC`], the thread, the entry and mask.
const HEADER: usize = 3;

/// `rip`, `rsp`, `rbx`, `rbp`, `r12` to `r15`, and the control words of both units.
const X86_64_REGISTERS: usize = 9;
/// `pc`, `sp`, `x19` to `x29`, and `d8` to `d15`.
const ARM64_REGISTERS: usize = 21;
const MAX_REGISTERS: usize = ARM64_REGISTERS;

/// How many registers a call preserves.
fn register_count(arch: Arch) -> usize {
    match arch {
        Arch::X86_64 => X86_64_REGISTERS,
        Arch::Arm64 => ARM64_REGISTERS,
    }
}

/// Where the word holding `MXCSR` keeps the x87 control word.
const FPU_CW_SHIFT: u32 = 32;

fn x86_64_registers(ctx: &RegisterContext) -> [u64; X86_64_REGISTERS] {
    let fp_control = u64::from(ctx.fpu_cw) << FPU_CW_SHIFT | u64::from(ctx.mxcsr);
    [
        ctx.rip, ctx.rsp, ctx.rbx, ctx.rbp, ctx.r12, ctx.r13, ctx.r14, ctx.r15, fp_control,
    ]
}

/// As in Darwin's, the x87 stack ends up empty and its status word clear.
fn restore_x86_64(ctx: &mut RegisterContext, registers: &[u64; X86_64_REGISTERS]) {
    let fp_control;
    [
        ctx.rip, ctx.rsp, ctx.rbx, ctx.rbp, ctx.r12, ctx.r13, ctx.r14, ctx.r15, fp_control,
    ] = *registers;
    ctx.fpu_cw = (fp_control >> FPU_CW_SHIFT) as u16;
    ctx.fpu_tag = 0;
    crate::fxsave::set_status_word(ctx, 0);
    ctx.mxcsr = fp_control as u32;
}

/// `x19` to `x29`.
const PRESERVED_X: std::ops::Range<usize> = 19..30;
/// `v8` to `v15`, whose low halves a call preserves.
const PRESERVED_V: std::ops::Range<usize> = 8..16;

/// Every register of [`ARM64_REGISTERS`], in that order.
fn arm64_registers(ctx: &mut Aarch64RegisterContext) -> impl Iterator<Item = &mut u64> {
    [&mut ctx.pc, &mut ctx.sp]
        .into_iter()
        .chain(&mut ctx.x[PRESERVED_X])
        .chain(ctx.v[PRESERVED_V].iter_mut().map(|v| &mut v[0]))
}

/// A guest context, as `setjmp` records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedContext {
    arch: Arch,
    /// The first [`register_count`] are in use.
    registers: [u64; MAX_REGISTERS],
    /// The [`crate::thread::ThreadState`] that saved this, as an integer.
    owner: u64,
    /// Which VM entry was live when this was saved. See [`crate::entry`]. The low half of
    /// its number, for which an arm64 `jmp_buf` has room.
    entry: u32,
    /// The signal mask to put back, if this was saved with one.
    mask: Option<u32>,
}

/// Set in the word naming the thread, which is an aligned address, when the record holds
/// a mask.
const HAS_MASK: u64 = 1;

impl SavedContext {
    /// Everything `setjmp` must record, taken from a live exit context.
    pub fn capture(ctx: &dyn GuestContext, owner: u64, entry: u64, mask: Option<u32>) -> Self {
        let mut registers = [0; MAX_REGISTERS];
        if let Some(ctx) = ctx.x86_64() {
            registers[..X86_64_REGISTERS].copy_from_slice(&x86_64_registers(ctx));
        } else if let Some(mut ctx) = ctx.aarch64().copied() {
            for (slot, register) in registers.iter_mut().zip(arm64_registers(&mut ctx)) {
                *slot = *register;
            }
        }
        SavedContext {
            arch: ctx.arch(),
            registers,
            owner,
            entry: entry as u32,
            mask,
        }
    }

    /// Put the guest back where [`SavedContext::capture`] found it.
    ///
    /// The registers a call preserves only, with the x86-64 floating-point environment,
    /// which Darwin's restores there.
    pub fn restore(&self, ctx: &mut dyn GuestContext) {
        if let Some(ctx) = ctx.x86_64_mut() {
            let registers = self.registers.first_chunk().expect("fewer than the most");
            restore_x86_64(ctx, registers);
        } else if let Some(ctx) = ctx.aarch64_mut() {
            for (register, saved) in arm64_registers(ctx).zip(self.registers) {
                *register = saved;
            }
        }
    }

    fn to_bytes(self) -> Vec<u8> {
        let owner = self.owner | if self.mask.is_some() { HAS_MASK } else { 0 };
        let entry = u64::from(self.entry) << u32::BITS | u64::from(self.mask.unwrap_or(0));
        [MAGIC, owner, entry]
            .into_iter()
            .chain(self.registers)
            .take(HEADER + register_count(self.arch))
            .flat_map(u64::to_le_bytes)
            .collect()
    }

    fn from_bytes(arch: Arch, bytes: &[u8]) -> Option<Self> {
        let mut words = bytes
            .chunks_exact(size_of::<u64>())
            .map(|word| u64::from_le_bytes(word.try_into().expect("a whole word")));
        (words.next()? == MAGIC).then_some(())?;
        let owner = words.next()?;
        let entry = words.next()?;
        Some(SavedContext {
            arch,
            registers: std::array::from_fn(|_| words.next().unwrap_or(0)),
            owner: owner & !HAS_MASK,
            entry: (entry >> u32::BITS) as u32,
            mask: (owner & HAS_MASK != 0).then_some(entry as u32),
        })
    }
}

/// Bytes [`SavedContext`] takes of a guest's `jmp_buf`.
fn record_size(arch: Arch) -> usize {
    (HEADER + register_count(arch)) * size_of::<u64>()
}

/// `int setjmp(jmp_buf)`, which saves the signal mask.
pub fn setjmp(symbol: &str, ctx: &mut dyn GuestContext, mem: &mut dyn GuestMemory) -> Result<()> {
    save(symbol, ctx, mem, true)
}

/// `int _setjmp(jmp_buf)`, which does not.
pub fn setjmp_without_mask(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    save(symbol, ctx, mem, false)
}

/// What every spelling of `setjmp` does.
///
/// Returns zero, as a first return must.
fn save(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    save_mask: bool,
) -> Result<()> {
    let env = ctx.arg(0);
    let Some(state) = crate::thread::current() else {
        return Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "setjmp outside a running guest thread",
        });
    };
    let mask = save_mask.then(|| darwin::signal::block(0));
    let resume = ctx.import_return(symbol, mem)?;
    let sp = ctx.stack_args();
    let mut saved = SavedContext::capture(ctx, state as *const _ as u64, state.entry(), mask);
    // Where the call returns to, which is not where the registers are after a jump here.
    saved.registers[..2].copy_from_slice(&[resume, sp]);
    mem.write(env, &saved.to_bytes())
        .map_err(|_| AbiError::Memory {
            symbol: symbol.to_string(),
            addr: env,
        })?;
    ctx.set_ret(0);
    Ok(())
}

/// `void longjmp(jmp_buf, int)`, and every spelling of it.
pub fn longjmp(symbol: &str, ctx: &mut dyn GuestContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let env = ctx.arg(0);
    // C.
    let value = int_argument(ctx);
    longjmp_to(symbol, env, if value == 0 { 1 } else { value }, ctx, mem)
}

/// The half of [`longjmp`] that is about the buffer rather than the value.
fn longjmp_to(
    symbol: &str,
    env: u64,
    value: i32,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    // Freed before a jump that would leak it.
    let saved = {
        let bytes = mem.read_bytes(env, record_size(ctx.arch()), symbol)?;
        SavedContext::from_bytes(ctx.arch(), &bytes)
    };
    let Some(saved) = saved else {
        return Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "the jmp_buf was not filled in by a setjmp this runtime serviced",
        });
    };
    let Some(state) = crate::thread::current() else {
        return Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "longjmp outside a running guest thread",
        });
    };

    if saved.owner != state as *const _ as u64 {
        return Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "the jmp_buf belongs to another thread",
        });
    }
    let load = |ctx: &mut dyn GuestContext| {
        saved.restore(ctx);
        ctx.set_ret(value as i64 as u64);
    };
    if saved.entry != state.entry() as u32 {
        state.entries().jump(saved.entry, |ctx| {
            load(ctx);
            // A signal this unblocks waits for the entry's run loop.
            if let Some(mask) = saved.mask {
                darwin::signal::set_mask(mask);
            }
        });
        return Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "the jmp_buf belongs to a call from the host that has returned",
        });
    }

    load(ctx);
    // The guest's live stack pointer moved without an exit reporting it, and a
    // host->guest callback entered before the next exit would otherwise start
    // below a frame that no longer exists.
    state.rsp.set(ctx.sp());
    // The PC is now the destination, not a return address.
    state.redirect();
    // Last, since a signal this unblocks is handled over `ctx`.
    if let Some(mask) = saved.mask {
        darwin::signal::set_mask(mask);
    }
    Ok(())
}

/// `int sigsetjmp(sigjmp_buf, int savemask)`.
pub fn sigsetjmp(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    let save_mask = int_argument(ctx) != 0;
    save(symbol, ctx, mem, save_mask)
}

/// `void siglongjmp(sigjmp_buf, int)` - [`longjmp`], with the same caveat.
pub fn siglongjmp(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    longjmp(symbol, ctx, mem)
}

/// The second argument as the `int` the C declaration says it is.
fn int_argument(ctx: &dyn GuestContext) -> i32 {
    ctx.arg(1) as i32
}

/// One of this module's implementations, in the shape [`crate::shims`] dispatches.
pub type Shim = crate::shims::Shim;

/// Whether `name` (underscore already stripped) is one of this module's.
pub fn shim_for(name: &str) -> Option<Shim> {
    Some(match name {
        "setjmp" => bind!("setjmp" => setjmp),
        "_setjmp" => bind!("_setjmp" => setjmp_without_mask),
        "sigsetjmp" => bind!("sigsetjmp" => sigsetjmp),
        "longjmp" => bind!("longjmp" => longjmp),
        "_longjmp" => bind!("_longjmp" => longjmp),
        "siglongjmp" => bind!("siglongjmp" => siglongjmp),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes a guest sets aside for a `jmp_buf`: `int[37]` on x86-64, `int[48]` on arm64.
    fn guest_jmp_buf(arch: Arch) -> usize {
        match arch {
            Arch::X86_64 => 148,
            Arch::Arm64 => 192,
        }
    }

    /// A flat span of guest memory at a known base.
    ///
    /// Enough for a `jmp_buf` and nothing else, deliberately.
    struct TestMem {
        base: u64,
        bytes: Vec<u8>,
    }

    impl TestMem {
        fn new(base: u64) -> Self {
            TestMem {
                base,
                bytes: vec![0; guest_jmp_buf(Arch::X86_64)],
            }
        }

        fn at(&self, va: u64, len: usize) -> Option<std::ops::Range<usize>> {
            let off = usize::try_from(va.checked_sub(self.base)?).ok()?;
            (off + len <= self.bytes.len()).then_some(off..off + len)
        }
    }

    impl GuestMemory for TestMem {
        fn read(&self, va: u64, out: &mut [u8]) -> core::result::Result<(), machish::Error> {
            let r = self.at(va, out.len()).ok_or(machish::Error::OutOfBounds {
                addr: va,
                len: out.len(),
            })?;
            out.copy_from_slice(&self.bytes[r]);
            Ok(())
        }

        fn write(&mut self, va: u64, data: &[u8]) -> core::result::Result<(), machish::Error> {
            let r = self.at(va, data.len()).ok_or(machish::Error::OutOfBounds {
                addr: va,
                len: data.len(),
            })?;
            self.bytes[r].copy_from_slice(data);
            Ok(())
        }
    }

    /// Give this test thread somewhere to run a guest, as a real entry would.
    fn on_a_guest_thread() -> &'static crate::thread::ThreadState {
        crate::thread::ensure().expect("a guest stack for the test thread")
    }

    fn ctx_with(rip: u64, rsp: u64) -> RegisterContext {
        let mut ctx = RegisterContext::new();
        ctx.rip = rip;
        ctx.rsp = rsp;
        ctx.rbx = 0xb;
        ctx.rbp = 0xbb;
        ctx.r12 = 0xc;
        ctx.r13 = 0xd;
        ctx.r14 = 0xe;
        ctx.r15 = 0xf;
        ctx
    }

    #[test]
    fn a_record_round_trips_through_the_guests_buffer() {
        let ctx = ctx_with(0x1_0000_1234, 0x7fff_0000);
        let saved = SavedContext::capture(&ctx, 0x42, 7, Some(0x8000_0001));
        let bytes = saved.to_bytes();
        assert_eq!(SavedContext::from_bytes(Arch::X86_64, &bytes), Some(saved));
    }

    #[test]
    fn a_record_fits_in_the_buffer_the_guest_allocated() {
        for arch in [Arch::X86_64, Arch::Arm64] {
            assert!(record_size(arch) <= guest_jmp_buf(arch), "{arch:?}");
        }
    }

    #[test]
    fn an_arm64_record_restores_what_a_call_preserves_and_nothing_else() {
        let mut ctx = Aarch64RegisterContext::new();
        ctx.pc = 0x1_0000_1234;
        ctx.sp = 0x7fff_0000;
        ctx.x = std::array::from_fn(|n| n as u64);
        ctx.v = std::array::from_fn(|n| [n as u64, n as u64]);
        let bytes = SavedContext::capture(&ctx, 0x40, 7, None).to_bytes();
        let mut live = Aarch64RegisterContext::new();
        SavedContext::from_bytes(Arch::Arm64, &bytes)
            .expect("a record")
            .restore(&mut live);
        assert_eq!((live.pc, live.sp), (ctx.pc, ctx.sp));
        assert_eq!(live.x[19..30], ctx.x[19..30]);
        assert_eq!((live.x[18], live.x[30]), (0, 0));
        assert_eq!((live.v[8], live.v[15]), ([8, 0], [15, 0]));
        assert_eq!((live.v[7], live.v[16]), ([0; 2], [0; 2]));
    }

    #[test]
    fn a_buffer_no_setjmp_of_ours_wrote_is_not_a_context() {
        // Uninitialised stack, which is what a guest's `jmp_buf` holds before
        // its first `setjmp`. Restoring from it would be a jump to garbage.
        assert_eq!(SavedContext::from_bytes(Arch::X86_64, &[0; 192]), None);
        let mut bytes = SavedContext::capture(&ctx_with(1, 2), 0, 0, None).to_bytes();
        bytes[0] ^= 1;
        assert_eq!(SavedContext::from_bytes(Arch::X86_64, &bytes), None);
    }

    #[test]
    fn restoring_touches_the_callee_saved_set_and_nothing_else() {
        let saved = SavedContext::capture(&ctx_with(0x1_0000_1234, 0x7fff_0000), 0, 0, None);
        let mut live = RegisterContext::new();
        live.rax = 0xdead;
        live.rcx = 0xbeef;
        live.rdi = 0xfeed;
        saved.restore(&mut live);
        assert_eq!(
            (live.rip, live.rsp, live.rbx, live.r15),
            (0x1_0000_1234, 0x7fff_0000, 0xb, 0xf)
        );
        // Caller-saved registers are dead across a call by definition, and a
        // `longjmp` that resurrected stale ones would be inventing state.
        assert_eq!((live.rax, live.rcx, live.rdi), (0xdead, 0xbeef, 0xfeed));
    }

    #[test]
    fn a_round_trip_restores_the_context_and_reports_the_value() {
        let state = on_a_guest_thread();
        let entry = state.enter();
        let mut mem = TestMem::new(0x2_0000_0000);

        let mut ctx = ctx_with(0x1_0000_1234, 0x7fff_1000);
        ctx.rdi = mem.base;
        setjmp("_setjmp", &mut ctx, &mut mem).expect("setjmp");
        assert_eq!(ctx.rax, 0, "a first return is zero");

        // The guest runs on: deeper stack, different callee-saved registers,
        // somewhere else entirely.
        let mut ctx = ctx_with(0x1_0000_9999, 0x7fff_0800);
        ctx.rbx = 0xdead;
        ctx.r15 = 0xbeef;
        ctx.rdi = mem.base;
        ctx.rsi = 7;
        longjmp("_longjmp", &mut ctx, &mut mem).expect("longjmp");

        assert_eq!((ctx.rip, ctx.rsp), (0x1_0000_1234, 0x7fff_1000));
        assert_eq!(
            (ctx.rbx, ctx.r15),
            (0xb, 0xf),
            "callee-saved registers were not restored"
        );
        assert_eq!(ctx.rax, 7, "setjmp must return what longjmp was given");
        // The stack pointer moved without an exit reporting it, and a callback
        // entered before the next one would otherwise start below a dead frame.
        assert_eq!(state.rsp.get(), 0x7fff_1000);
        state.leave(entry);
    }

    #[test]
    fn a_longjmp_says_it_transferred_control_rather_than_returned() {
        // What the tail-call path in [`crate::vm`] consults.
        let state = on_a_guest_thread();
        let entry = state.enter();
        let mut mem = TestMem::new(0x2_0000_0000);

        let mut ctx = ctx_with(0x1_0000_1234, 0x7fff_1000);
        ctx.rdi = mem.base;
        setjmp("_setjmp", &mut ctx, &mut mem).expect("setjmp");
        assert!(!state.took_redirect(), "a setjmp returns normally");

        ctx.rdi = mem.base;
        ctx.rsi = 0;
        longjmp("_longjmp", &mut ctx, &mut mem).expect("longjmp");
        assert_eq!(ctx.rax, 1, "a longjmp of zero arrives as one");
        assert!(
            state.took_redirect(),
            "a longjmp did not report the transfer"
        );
        assert!(
            !state.took_redirect(),
            "the flag must not survive being read"
        );
        state.leave(entry);
    }

    #[test]
    fn a_longjmp_into_an_entry_that_has_ended_is_refused_with_its_reason() {
        // The `setjmp` happens in a callback the host has since returned from.
        let state = on_a_guest_thread();
        let outer = state.enter();
        let mut mem = TestMem::new(0x2_0000_0000);

        let mut ctx = ctx_with(0x1_0000_1234, 0x7fff_1000);
        ctx.rdi = mem.base;
        setjmp("_setjmp", &mut ctx, &mut mem).expect("setjmp");

        state.leave(outer);
        let later = state.enter();
        let mut jumping = ctx_with(0x1_0000_9999, 0x7fff_0800);
        jumping.rdi = mem.base;
        jumping.rsi = 3;
        let before = jumping;
        let err = longjmp("_longjmp", &mut jumping, &mut mem).expect_err("should refuse");

        assert_eq!(err.symbol(), "_longjmp");
        assert!(format!("{err}").contains("returned"), "{err}");
        // The guest context is untouched on a refusal, exactly as a missing
        // signature leaves it: a diagnostic, not half a jump.
        assert_eq!(
            (jumping.rip, jumping.rsp, jumping.rbx),
            (before.rip, before.rsp, before.rbx)
        );
        assert!(!state.took_redirect());

        state.leave(later);
    }

    #[test]
    fn a_longjmp_through_a_buffer_no_setjmp_wrote_is_refused() {
        let state = on_a_guest_thread();
        let entry = state.enter();
        let mut mem = TestMem::new(0x2_0000_0000);
        let mut ctx = ctx_with(0x1_0000_9999, 0x7fff_0800);
        ctx.rdi = mem.base;

        let err = longjmp("_longjmp", &mut ctx, &mut mem).expect_err("should refuse");
        assert!(format!("{err}").contains("setjmp"), "{err}");
        state.leave(entry);
    }

    #[test]
    fn a_buffer_outside_guest_memory_fails_by_address() {
        let state = on_a_guest_thread();
        let entry = state.enter();
        let mut mem = TestMem::new(0x2_0000_0000);
        let mut ctx = ctx_with(0x1_0000_1234, 0x7fff_1000);
        ctx.rdi = 0x9_0000_0000;
        ctx.rax = 0xdead;

        let err = setjmp("_setjmp", &mut ctx, &mut mem).expect_err("should fail");
        assert_eq!(
            err,
            AbiError::Memory {
                symbol: "_setjmp".into(),
                addr: 0x9_0000_0000
            }
        );
        // A `setjmp` that failed must not look like one that returned zero.
        assert_eq!(ctx.rax, 0xdead, "rax is untouched on failure");
        state.leave(entry);
    }

    #[test]
    fn every_darwin_spelling_has_a_shim() {
        for name in [
            "setjmp",
            "_setjmp",
            "sigsetjmp",
            "longjmp",
            "_longjmp",
            "siglongjmp",
        ] {
            assert!(shim_for(name).is_some(), "{name} has no shim");
            // And the table agrees, so the audit does not report as refused
            // something that in fact runs.
            assert!(
                matches!(
                    crate::abi::table::lookup(0, name),
                    crate::abi::Lookup::Known(_)
                ),
                "{name} is shimmed but not described"
            );
        }
        assert!(shim_for("strlen").is_none());
    }

    #[test]
    fn the_second_argument_is_read_as_a_signed_int() {
        let mut ctx = RegisterContext::new();
        // A guest passing -1 leaves the high half of `rsi` as whatever the
        // caller had; `int` is the low 32 bits.
        ctx.rsi = 0xdead_beef_ffff_ffff;
        assert_eq!(int_argument(&ctx), -1);
    }
}
