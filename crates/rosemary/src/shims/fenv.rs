//! `fenv.h` calls on the guest's own `fenv_t` and its own control and status words.

use machish::resolve::SyntheticDylib;

use crate::abi::{GuestMemory, Result};
use crate::guest::{Arch, GuestContext};
use crate::shims::bind;

/// `fenv_t`, which both processors' have the size of.
const FENV_SIZE: usize = 16;

/// How a program has asked for results to be rounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rounding {
    Nearest,
    Down,
    Up,
    TowardZero,
}

/// What `ctx` rounds by. On x86-64 it is the x87 mode that Darwin's `libc` consults.
pub(super) fn rounding(ctx: &dyn GuestContext) -> Rounding {
    let (mode, modes) = match (ctx.x86_64(), ctx.aarch64()) {
        (Some(ctx), _) => (ctx.fpu_cw & x86::ROUNDING_MODES, x86::MODES),
        (_, Some(ctx)) => ((ctx.fpcr >> arm::RMODE_SHIFT) as u16 & 0b11, arm::MODES),
        _ => unreachable!("a context is one or the other"),
    };
    modes
        .into_iter()
        .find_map(|(value, rounding)| (value == mode).then_some(rounding))
        .expect("a two-bit field has four values")
}

pub type Shim = crate::shims::Shim;

pub fn shim_for(name: &str) -> Option<Shim> {
    Some(match name {
        "feclearexcept" => bind!("feclearexcept" => feclearexcept),
        "fegetenv" => bind!("fegetenv" => fegetenv),
        "fegetexceptflag" => bind!("fegetexceptflag" => fegetexceptflag),
        "fegetround" => bind!("fegetround" => fegetround),
        "feholdexcept" => bind!("feholdexcept" => feholdexcept),
        "feraiseexcept" => bind!("feraiseexcept" => feraiseexcept),
        "fesetenv" => bind!("fesetenv" => fesetenv),
        "fesetexceptflag" => bind!("fesetexceptflag" => fesetexceptflag),
        "fesetround" => bind!("fesetround" => fesetround),
        "fetestexcept" => bind!("fetestexcept" => fetestexcept),
        "feupdateenv" => bind!("feupdateenv" => feupdateenv),
        _ => return None,
    })
}

/// Define the environments `fenv.h` names, in the guest's layout.
pub fn provide(lib: &mut SyntheticDylib) {
    fn define<T>(lib: &mut SyntheticDylib, name: &'static str, environment: &'static T) {
        const { assert!(size_of::<T>() == FENV_SIZE) };
        lib.define_data(name, &raw const *environment as usize as u64);
    }
    match crate::guest::arch() {
        Arch::X86_64 => {
            define(lib, "__FE_DFL_ENV", &x86::DEFAULT);
            define(
                lib,
                "__FE_DFL_DISABLE_SSE_DENORMS_ENV",
                &x86::WITHOUT_DENORMALS,
            );
        }
        Arch::Arm64 => {
            define(lib, "__FE_DFL_ENV", &arm::DEFAULT);
            define(lib, "__FE_DFL_DISABLE_DENORMS_ENV", &arm::WITHOUT_DENORMALS);
        }
    }
}

/// One processor's floating-point environment, in the terms of its own `fenv.h`.
trait Environment {
    /// `FE_ALL_EXCEPT`.
    const ALL_EXCEPTIONS: u16;

    /// The exceptions raised.
    fn raised(&self) -> u16;
    fn clear(&mut self, exceptions: u16);
    /// Raise `exceptions` as Darwin does, by arithmetic that has them.
    fn raise(&mut self, exceptions: u16);
    /// Set flags, raising nothing.
    fn set(&mut self, exceptions: u16);
    /// The current `FE_*` rounding mode.
    fn round(&self) -> u32;
    /// Round by `mode`, answering with the bits that name no rounding mode.
    fn set_round(&mut self, mode: u32) -> u32;
    fn save(&self) -> [u8; FENV_SIZE];
    fn restore(&mut self, environment: [u8; FENV_SIZE]);
    /// Let no exception trap.
    fn mask(&mut self);
}

/// Run `$body` on the environment of `$ctx`, whichever processor it belongs to.
macro_rules! with_environment {
    ($ctx:ident, $environment:ident => $body:expr) => {
        if let Some($environment) = $ctx.x86_64_mut() {
            $body
        } else {
            let $environment = $ctx.aarch64_mut().expect("the other processor");
            $body
        }
    };
}

mod x86 {
    use microlift::arch::x86_64::context::{MXCSR_RESET, RegisterContext, X87_CW_RESET};

    use super::{Environment, FENV_SIZE, Rounding};

    const OVERFLOW: u16 = 0x08;
    const UNDERFLOW: u16 = 0x10;
    const INEXACT: u16 = 0x20;
    /// Where `MXCSR` keeps the masks of the flags in its low bits.
    const MXCSR_MASKS_SHIFT: u32 = 7;
    /// `MXCSR`'s `FTZ` and `DAZ`.
    const MXCSR_FLUSH: u32 = 0x8040;

    /// The `FE_*` rounding modes, which are the x87 control word's field in place.
    pub(super) const ROUNDING_MODES: u16 = 0x0c00;
    pub(super) const MODES: [(u16, Rounding); 4] = [
        (0x0000, Rounding::Nearest),
        (0x0400, Rounding::Down),
        (0x0800, Rounding::Up),
        (0x0c00, Rounding::TowardZero),
    ];
    /// How far above the x87 field `MXCSR` keeps its own.
    const MXCSR_ROUNDING_SHIFT: u32 = 3;

    /// `fenv_t`: the x87 control and status words, `MXCSR`, and eight reserved bytes.
    #[repr(C)]
    pub(super) struct Fenv {
        control: u16,
        status: u16,
        mxcsr: u32,
        reserved: [u32; 2],
    }

    pub(super) static DEFAULT: Fenv = Fenv {
        control: X87_CW_RESET,
        status: 0,
        mxcsr: MXCSR_RESET,
        reserved: [0; 2],
    };

    pub(super) static WITHOUT_DENORMALS: Fenv = Fenv {
        mxcsr: MXCSR_RESET | MXCSR_FLUSH,
        ..DEFAULT
    };

    /// Exceptions are kept by both units.
    impl Environment for RegisterContext {
        /// The denormal one included. The x87 masks sit at the same bits of the control
        /// word.
        const ALL_EXCEPTIONS: u16 = 0x3f;

        fn raised(&self) -> u16 {
            (self.fpu_sw | self.mxcsr as u16) & Self::ALL_EXCEPTIONS
        }

        fn clear(&mut self, exceptions: u16) {
            self.fpu_sw &= !exceptions;
            self.mxcsr &= !u32::from(exceptions);
        }

        /// A result that overflows or underflows is inexact too.
        fn raise(&mut self, mut exceptions: u16) {
            if exceptions & (OVERFLOW | UNDERFLOW) != 0 {
                exceptions |= INEXACT;
            }
            self.set(exceptions);
        }

        fn set(&mut self, exceptions: u16) {
            self.mxcsr |= u32::from(exceptions);
        }

        fn round(&self) -> u32 {
            (self.fpu_cw & ROUNDING_MODES).into()
        }

        fn set_round(&mut self, mode: u32) -> u32 {
            let unknown = mode & !u32::from(ROUNDING_MODES);
            if unknown == 0 {
                let mxcsr_modes = u32::from(ROUNDING_MODES) << MXCSR_ROUNDING_SHIFT;
                self.fpu_cw = (self.fpu_cw & !ROUNDING_MODES) | mode as u16;
                self.mxcsr = (self.mxcsr & !mxcsr_modes) | (mode << MXCSR_ROUNDING_SHIFT);
            }
            unknown
        }

        fn save(&self) -> [u8; FENV_SIZE] {
            let mut environment = [0u8; FENV_SIZE];
            environment[0..2].copy_from_slice(&self.fpu_cw.to_le_bytes());
            environment[2..4].copy_from_slice(&crate::fxsave::status_word(self).to_le_bytes());
            environment[4..8].copy_from_slice(&self.mxcsr.to_le_bytes());
            environment
        }

        fn restore(&mut self, environment: [u8; FENV_SIZE]) {
            let word = |at: usize| u16::from_le_bytes([environment[at], environment[at + 1]]);
            self.fpu_cw = word(0);
            crate::fxsave::set_status_word(self, word(2));
            self.mxcsr = u32::from(word(4)) | (u32::from(word(6)) << 16);
        }

        fn mask(&mut self) {
            self.fpu_cw |= Self::ALL_EXCEPTIONS;
            self.mxcsr |= u32::from(Self::ALL_EXCEPTIONS) << MXCSR_MASKS_SHIFT;
        }
    }
}

mod arm {
    use microlift::arch::aarch64::context::Aarch64RegisterContext;

    use super::{Environment, FENV_SIZE, Rounding};

    /// `FPCR.RMode`, whose place the `FE_*` rounding modes have.
    pub(super) const RMODE_SHIFT: u32 = 22;
    const ROUNDING_MODES: u32 = 0b11 << RMODE_SHIFT;
    pub(super) const MODES: [(u16, Rounding); 4] = [
        (0b00, Rounding::Nearest),
        (0b01, Rounding::Up),
        (0b10, Rounding::Down),
        (0b11, Rounding::TowardZero),
    ];
    /// `FPCR.FZ`.
    const FLUSH_TO_ZERO: u64 = 1 << 24;
    /// `FPCR`'s `IOE`, `DZE`, `OFE`, `UFE`, `IXE` and `IDE`.
    const TRAP_ENABLES: u32 = 0x9f00;

    /// `fenv_t`.
    #[repr(C)]
    pub(super) struct Fenv {
        fpsr: u64,
        fpcr: u64,
    }

    pub(super) static DEFAULT: Fenv = Fenv { fpsr: 0, fpcr: 0 };

    pub(super) static WITHOUT_DENORMALS: Fenv = Fenv {
        fpcr: FLUSH_TO_ZERO,
        ..DEFAULT
    };

    impl Environment for Aarch64RegisterContext {
        /// `FE_FLUSHTOZERO` included.
        const ALL_EXCEPTIONS: u16 = 0x9f;

        fn raised(&self) -> u16 {
            self.fpsr as u16 & Self::ALL_EXCEPTIONS
        }

        fn clear(&mut self, exceptions: u16) {
            self.fpsr &= !u32::from(exceptions);
        }

        fn raise(&mut self, exceptions: u16) {
            self.set(exceptions);
        }

        fn set(&mut self, exceptions: u16) {
            self.fpsr |= u32::from(exceptions);
        }

        fn round(&self) -> u32 {
            self.fpcr & ROUNDING_MODES
        }

        fn set_round(&mut self, mode: u32) -> u32 {
            let unknown = mode & !ROUNDING_MODES;
            if unknown == 0 {
                crate::guest::set_fpcr(self, (self.fpcr & !ROUNDING_MODES) | mode);
            }
            unknown
        }

        fn save(&self) -> [u8; FENV_SIZE] {
            let words = [u64::from(self.fpsr), u64::from(self.fpcr)].map(u64::to_le_bytes);
            words.concat().try_into().expect("two words")
        }

        fn restore(&mut self, environment: [u8; FENV_SIZE]) {
            let word = |at: usize| u32::from_le_bytes(environment[at..at + 4].try_into().unwrap());
            self.fpsr = word(0);
            crate::guest::set_fpcr(self, word(8));
        }

        fn mask(&mut self) {
            crate::guest::set_fpcr(self, self.fpcr & !TRAP_ENABLES);
        }
    }
}

/// The exceptions a guest named in an argument.
fn named<E: Environment>(_: &E, argument: u64) -> u16 {
    argument as u16 & E::ALL_EXCEPTIONS
}

/// `int feclearexcept(int excepts)`
fn feclearexcept(_: &str, ctx: &mut dyn GuestContext, _: &mut dyn GuestMemory) -> Result<()> {
    let excepts = ctx.arg(0);
    with_environment!(ctx, env => env.clear(named(env, excepts)));
    ctx.set_int_ret(0);
    Ok(())
}

/// `int feraiseexcept(int excepts)`
///
/// FIXME (ACCURACY): an unmasked exception does not trap.
fn feraiseexcept(_: &str, ctx: &mut dyn GuestContext, _: &mut dyn GuestMemory) -> Result<()> {
    let excepts = ctx.arg(0);
    with_environment!(ctx, env => env.raise(named(env, excepts)));
    ctx.set_int_ret(0);
    Ok(())
}

/// `int fetestexcept(int excepts)`
fn fetestexcept(_: &str, ctx: &mut dyn GuestContext, _: &mut dyn GuestMemory) -> Result<()> {
    let excepts = ctx.arg(0);
    let found = with_environment!(ctx, env => env.raised() & named(env, excepts));
    ctx.set_int_ret(found.into());
    Ok(())
}

/// `int fegetexceptflag(fexcept_t *flagp, int excepts)`
fn fegetexceptflag(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    let excepts = ctx.arg(1);
    let found = with_environment!(ctx, env => env.raised() & named(env, excepts));
    mem.write_bytes(ctx.arg(0), &found.to_le_bytes(), symbol)?;
    ctx.set_int_ret(0);
    Ok(())
}

/// `int fesetexceptflag(const fexcept_t *flagp, int excepts)`: give the named flags
/// the values in `flagp`, raising nothing.
fn fesetexceptflag(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    let excepts = ctx.arg(1);
    let flags = mem.read_bytes(ctx.arg(0), size_of::<u16>(), symbol)?;
    let flags = u16::from_le_bytes([flags[0], flags[1]]);
    with_environment!(ctx, env => {
        let named = named(env, excepts);
        env.clear(named);
        env.set(flags & named);
    });
    ctx.set_int_ret(0);
    Ok(())
}

/// `int fegetround(void)`
fn fegetround(_: &str, ctx: &mut dyn GuestContext, _: &mut dyn GuestMemory) -> Result<()> {
    let mode = with_environment!(ctx, env => env.round());
    ctx.set_int_ret(mode as i32);
    Ok(())
}

/// `int fesetround(int round)`, answering with the bits that name no rounding mode.
///
/// FIXME (ACCURACY): the host's `rint`, `lrint` and the rest of its `libm` go on
/// rounding to nearest.
fn fesetround(_: &str, ctx: &mut dyn GuestContext, _: &mut dyn GuestMemory) -> Result<()> {
    let mode = ctx.arg(0) as u32;
    let unknown = with_environment!(ctx, env => env.set_round(mode));
    ctx.set_int_ret(unknown as i32);
    Ok(())
}

/// `int fegetenv(fenv_t *envp)`
fn fegetenv(symbol: &str, ctx: &mut dyn GuestContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let environment = with_environment!(ctx, env => env.save());
    mem.write_bytes(ctx.arg(0), &environment, symbol)?;
    ctx.set_int_ret(0);
    Ok(())
}

/// `int feholdexcept(fenv_t *envp)`: save the environment, clear every exception
/// flag and mask every exception.
fn feholdexcept(symbol: &str, ctx: &mut dyn GuestContext, mem: &mut dyn GuestMemory) -> Result<()> {
    fegetenv(symbol, ctx, mem)?;
    with_environment!(ctx, env => {
        env.clear(named(env, u64::MAX));
        env.mask();
    });
    Ok(())
}

/// `int fesetenv(const fenv_t *envp)`
fn fesetenv(symbol: &str, ctx: &mut dyn GuestContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let environment = mem.read_bytes(ctx.arg(0), FENV_SIZE, symbol)?;
    let environment = environment.try_into().expect("the length read");
    with_environment!(ctx, env => env.restore(environment));
    ctx.set_int_ret(0);
    Ok(())
}

/// `int feupdateenv(const fenv_t *envp)`: install `envp`, then raise what was raised.
fn feupdateenv(symbol: &str, ctx: &mut dyn GuestContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let before = with_environment!(ctx, env => env.raised());
    fesetenv(symbol, ctx, mem)?;
    with_environment!(ctx, env => env.raise(before));
    Ok(())
}

#[cfg(test)]
mod tests {
    use microlift::arch::x86_64::context::RegisterContext;

    use super::*;

    #[test]
    fn a_held_environment_is_masked_and_comes_back_whole() {
        let mut saved = [0xffu8; FENV_SIZE];
        let mut mem = crate::vm::GuestView::new(Vec::new());
        let mut ctx = RegisterContext::new();
        // Divide-by-zero unmasked and inexact raised, in both units.
        (ctx.fpu_cw, ctx.fpu_sw, ctx.mxcsr) = (0x037b, 0x4020, 0x1da0);
        ctx.fpu_top = 6;
        ctx.rdi = saved.as_mut_ptr() as u64;

        feholdexcept("_feholdexcept", &mut ctx, &mut mem).expect("held");
        assert_eq!(ctx.rax as i32, 0);
        assert_eq!(saved[..8], [0x7b, 0x03, 0x20, 0x70, 0xa0, 0x1d, 0, 0]);
        assert_eq!(
            (ctx.fpu_cw, ctx.fpu_sw, ctx.mxcsr),
            (0x037f, 0x4000, 0x1f80)
        );

        fesetenv("_fesetenv", &mut ctx, &mut mem).expect("restored");
        assert_eq!((ctx.fpu_cw, ctx.mxcsr), (0x037b, 0x1da0));
        assert_eq!(crate::fxsave::status_word(&ctx), 0x7020);
    }
}
