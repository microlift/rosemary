//! Darwin's record of a thread's registers, which a signal handler's `ucontext_t` points
//! at and `thread_get_state` answers with.

use std::mem::{offset_of, size_of};

use darwin::signal::{Code, signum};
use microlift::arch::aarch64::context::Aarch64RegisterContext;
use microlift::arch::x86_64::context::RegisterContext;
use microlift::core::exit::ExitReason;

use crate::guest::{Arch, GuestContext};

/// Why a handler runs, as far as the exception state tells it.
#[derive(Clone, Copy)]
pub enum Trap {
    /// Another thread or process, or a call the thread made.
    None,
    /// The instruction left translated code with this exit.
    Exit(ExitReason),
    /// An access to `address`, which was a store if `write` says so.
    Memory { address: u64, write: bool },
}

/// `mcontext_t` for the guest whose registers are a `C`.
pub trait MachineContext: Sized {
    type Context: GuestContext;

    fn of(ctx: &Self::Context, trap: Trap) -> Self;
    /// Load what a handler leaves here, which `sigreturn` does.
    fn load(&self, ctx: &mut Self::Context);
    /// [`load`](Self::load) what differs from `before`.
    fn load_changes(&self, before: &Self, ctx: &mut Self::Context);
    /// Continue where `before` does, whatever the handler asked for.
    fn stay_at(&mut self, before: &Self);
}

/// What an exit means as a signal.
pub(crate) struct Raised {
    pub signum: i32,
    pub code: Code,
    /// How far past the instruction the thread stops.
    pub length: u64,
}

pub(crate) fn raised_by(arch: Arch, exit: ExitReason) -> Option<Raised> {
    /// The length of `int3`, which is a trap: it reports the address after itself.
    const INT3_LENGTH: u64 = 1;

    let (signum, code, length) = match (exit, arch) {
        (ExitReason::Ud2 | ExitReason::InvalidInstruction, _) => {
            (signum::SIGILL, Code::IllegalOpcode, 0)
        }
        (ExitReason::Breakpoint, Arch::X86_64) => (signum::SIGTRAP, Code::Breakpoint, INT3_LENGTH),
        (ExitReason::Breakpoint, Arch::Arm64) => (signum::SIGTRAP, Code::Breakpoint, 0),
        (ExitReason::DivideError, _) => (signum::SIGFPE, Code::IntegerDivide, 0),
        _ => return None,
    };
    Some(Raised {
        signum,
        code,
        length,
    })
}

/// `thread_get_state`'s answer for a thread with the registers `ctx`, or, with none, for
/// one that is not in guest code. `None` for a flavor not described here.
pub(crate) fn thread_state(
    arch: Arch,
    ctx: Option<&dyn GuestContext>,
    flavor: u32,
) -> Option<Vec<u8>> {
    const X86_THREAD_STATE64: u32 = 4;
    const X86_FLOAT_STATE64: u32 = 5;
    const ARM_THREAD_STATE64: u32 = 6;
    const ARM_NEON_STATE64: u32 = 17;

    let idle_x86 = RegisterContext::new();
    let idle_arm = Aarch64RegisterContext::new();
    let x86 = || ctx.and_then(|ctx| ctx.x86_64()).unwrap_or(&idle_x86);
    let arm = || ctx.and_then(|ctx| ctx.aarch64()).unwrap_or(&idle_arm);
    Some(match (arch, flavor) {
        (Arch::X86_64, X86_THREAD_STATE64) if ctx.is_none() => {
            vec![0; size_of::<x86::Registers>()]
        }
        (Arch::X86_64, X86_THREAD_STATE64) => bytes(&x86::Registers::of(x86())),
        (Arch::X86_64, X86_FLOAT_STATE64) => bytes(&x86::FloatState::of(x86())),
        (Arch::Arm64, ARM_THREAD_STATE64) => bytes(&arm::Registers::of(arm())),
        (Arch::Arm64, ARM_NEON_STATE64) => bytes(&arm::NeonState::of(arm())),
        _ => return None,
    })
}

/// A state's own memory. Only for the `repr(C)` structures below, which have no padding.
fn bytes<T: Copy>(state: &T) -> Vec<u8> {
    // SAFETY: a live value with no padding, read as bytes.
    unsafe { std::slice::from_raw_parts((&raw const *state).cast(), size_of::<T>()) }.to_vec()
}

pub(crate) mod x86 {
    use super::*;
    use crate::fxsave;

    /// `#DE`, `#BP`, `#UD` and `#PF`, as `__trapno` reports them.
    const T_DIVIDE_ERROR: u16 = 0;
    const T_INT3: u16 = 3;
    const T_INVALID_OPCODE: u16 = 6;
    const T_PAGE_FAULT: u16 = 14;
    /// Bits of `#PF`'s error code.
    const PF_WRITE: u32 = 1 << 1;
    const PF_USER: u32 = 1 << 2;

    /// `struct __darwin_x86_exception_state64`.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ExceptionState {
        trapno: u16,
        cpu: u16,
        err: u32,
        faultvaddr: u64,
    }

    impl ExceptionState {
        fn of(trap: Trap) -> Self {
            let trapno = match trap {
                Trap::None | Trap::Exit(ExitReason::DivideError) => T_DIVIDE_ERROR,
                Trap::Exit(ExitReason::Breakpoint) => T_INT3,
                Trap::Exit(_) => T_INVALID_OPCODE,
                // Rosetta's: no protection bit, even for a page that is mapped.
                Trap::Memory { address, write } => {
                    return ExceptionState {
                        trapno: T_PAGE_FAULT,
                        err: PF_USER | if write { PF_WRITE } else { 0 },
                        faultvaddr: address,
                        cpu: 0,
                    };
                }
            };
            ExceptionState {
                trapno,
                ..Default::default()
            }
        }
    }

    /// `struct __darwin_x86_thread_state64`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Registers {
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
        pub(super) fn of(ctx: &RegisterContext) -> Self {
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
                rflags: crate::iret::flags(ctx),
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
            crate::iret::set_flags(ctx, self.rflags);
        }
    }

    /// `struct __darwin_x86_float_state64`.
    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) struct FloatState {
        reserved: [i32; 2],
        fxsave: [u8; fxsave::AREA],
        reserved1: i32,
    }

    impl FloatState {
        pub(super) fn of(ctx: &RegisterContext) -> Self {
            FloatState {
                reserved: [0; 2],
                fxsave: fxsave::image(ctx),
                reserved1: 0,
            }
        }

        fn load(&self, ctx: &mut RegisterContext) {
            if let Err(reason) = fxsave::restore(ctx, &self.fxsave) {
                eprintln!("rosemary: a signal handler left a bad FPU state: {reason}");
            }
        }
    }

    /// `struct __darwin_mcontext64`.
    #[repr(C)]
    pub struct Mcontext {
        es: ExceptionState,
        ss: Registers,
        fs: FloatState,
    }

    const _: () = {
        assert!(size_of::<Mcontext>() == 712);
        assert!(offset_of!(Mcontext, fs) == 184);
    };

    impl MachineContext for Mcontext {
        type Context = RegisterContext;

        fn of(ctx: &RegisterContext, trap: Trap) -> Self {
            Mcontext {
                es: ExceptionState::of(trap),
                ss: Registers::of(ctx),
                fs: FloatState::of(ctx),
            }
        }

        fn load(&self, ctx: &mut RegisterContext) {
            self.fs.load(ctx);
            self.ss.load(ctx);
        }

        fn load_changes(&self, before: &Self, ctx: &mut RegisterContext) {
            if self.ss != before.ss {
                self.ss.load(ctx);
            }
            if self.fs != before.fs {
                self.fs.load(ctx);
            }
        }

        fn stay_at(&mut self, before: &Self) {
            (self.ss.rip, self.ss.rsp) = (before.ss.rip, before.ss.rsp);
        }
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
        fn a_float_state_holds_the_xmm_registers() {
            /// Byte offset of `__fpu_xmm0` in `x86_float_state64_t`.
            const FPU_XMM0: usize = 168;
            let mut ctx = RegisterContext::new();
            ctx.xmm[15] = [0xdead, 0xbeef];
            let state = bytes(&FloatState::of(&ctx));
            let last = FPU_XMM0 + 15 * 16;
            assert_eq!(state[last..last + 8], 0xdead_u64.to_le_bytes());
            assert_eq!(state[last + 8..last + 16], 0xbeef_u64.to_le_bytes());
        }
    }
}

pub(crate) mod arm {
    use super::*;

    /// `ESR_EL1.EC`, the exception classes that reach a handler, with `IL` set for a
    /// four-byte instruction.
    const fn syndrome(class: u32) -> u32 {
        const EC_SHIFT: u32 = 26;
        const IL: u32 = 1 << 25;
        class << EC_SHIFT | IL
    }
    const UNKNOWN: u32 = syndrome(0x00);
    const DATA_ABORT: u32 = syndrome(0x24);
    const BRK: u32 = syndrome(0x3c);
    /// A data abort's "write, not read" and "translation fault, level 3".
    const WNR: u32 = 1 << 6;
    const TRANSLATION_FAULT: u32 = 0b111;

    /// `struct __darwin_arm_exception_state64`.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ExceptionState {
        far: u64,
        esr: u32,
        exception: u32,
    }

    impl ExceptionState {
        fn of(ctx: &Aarch64RegisterContext, trap: Trap) -> Self {
            let (far, esr) = match trap {
                Trap::None => (0, 0),
                // The immediate, which the exit carries.
                Trap::Exit(ExitReason::Breakpoint) => (0, BRK | ctx.exit_code),
                Trap::Exit(_) => (0, UNKNOWN),
                // FIXME (ACCURACY): a protection fault reports a translation fault too.
                Trap::Memory { address, write } => {
                    let write = if write { WNR } else { 0 };
                    (address, DATA_ABORT | write | TRANSLATION_FAULT)
                }
            };
            ExceptionState {
                far,
                esr,
                exception: 0,
            }
        }
    }

    /// `N`, `Z`, `C` and `V` in `cpsr`.
    const FLAGS: [u32; 4] = [31, 30, 29, 28];

    /// `struct __darwin_arm_thread_state64`, with `fp` and `lr` as `x[29]` and `x[30]`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Registers {
        x: [u64; 31],
        sp: u64,
        pc: u64,
        cpsr: u32,
        /// `__opaque_flags`, which says that the pointers above are not signed.
        flags: u32,
    }

    /// `__DARWIN_ARM_THREAD_STATE64_FLAGS_NO_PTRAUTH`.
    const NO_PTRAUTH: u32 = 1;

    impl Registers {
        pub(super) fn of(ctx: &Aarch64RegisterContext) -> Self {
            let flags = [ctx.n, ctx.z, ctx.c, ctx.vf];
            Registers {
                x: ctx.x,
                sp: ctx.sp,
                pc: ctx.pc,
                cpsr: std::iter::zip(flags, FLAGS)
                    .map(|(flag, bit)| u32::from(flag) << bit)
                    .sum(),
                flags: NO_PTRAUTH,
            }
        }

        fn load(&self, ctx: &mut Aarch64RegisterContext) {
            ctx.x = self.x;
            ctx.sp = self.sp;
            ctx.pc = self.pc;
            [ctx.n, ctx.z, ctx.c, ctx.vf] = FLAGS.map(|bit| (self.cpsr >> bit & 1) as u8);
        }
    }

    /// `struct __darwin_arm_neon_state64`.
    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) struct NeonState {
        v: [[u64; 2]; 32],
        fpsr: u32,
        fpcr: u32,
        /// The registers are `__uint128_t`, which aligns the whole.
        padding: u64,
    }

    impl NeonState {
        pub(super) fn of(ctx: &Aarch64RegisterContext) -> Self {
            NeonState {
                v: ctx.v,
                fpsr: ctx.fpsr,
                fpcr: ctx.fpcr,
                padding: 0,
            }
        }

        fn load(&self, ctx: &mut Aarch64RegisterContext) {
            ctx.v = self.v;
            ctx.fpsr = self.fpsr;
            crate::guest::set_fpcr(ctx, self.fpcr);
        }
    }

    /// `struct __darwin_mcontext64`.
    #[repr(C, align(16))]
    pub struct Mcontext {
        es: ExceptionState,
        ss: Registers,
        ns: NeonState,
    }

    const _: () = {
        assert!(size_of::<Mcontext>() == 816);
        assert!(offset_of!(Mcontext, ss) == 16);
        assert!(offset_of!(Mcontext, ns) == 288);
    };

    impl MachineContext for Mcontext {
        type Context = Aarch64RegisterContext;

        fn of(ctx: &Aarch64RegisterContext, trap: Trap) -> Self {
            Mcontext {
                es: ExceptionState::of(ctx, trap),
                ss: Registers::of(ctx),
                ns: NeonState::of(ctx),
            }
        }

        fn load(&self, ctx: &mut Aarch64RegisterContext) {
            self.ns.load(ctx);
            self.ss.load(ctx);
        }

        fn load_changes(&self, before: &Self, ctx: &mut Aarch64RegisterContext) {
            if self.ss != before.ss {
                self.ss.load(ctx);
            }
            if self.ns != before.ns {
                self.ns.load(ctx);
            }
        }

        fn stay_at(&mut self, before: &Self) {
            (self.ss.pc, self.ss.sp) = (before.ss.pc, before.ss.sp);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn registers_survive_the_round_trip() {
            let mut ctx = Aarch64RegisterContext::new();
            (ctx.x[0], ctx.x[30], ctx.sp, ctx.pc) = (1, 2, 3, 4);
            (ctx.n, ctx.c) = (1, 1);
            let state = Registers::of(&ctx);
            assert_eq!(state.cpsr, 0b1010 << 28);
            let mut loaded = Aarch64RegisterContext::new();
            state.load(&mut loaded);
            assert_eq!(Registers::of(&loaded), state);
        }
    }
}
