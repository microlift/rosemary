//! `fenv.h` calls on x86-64's `fenv_t`, which the host's does not resemble. They
//! act on the guest's own control and status words.

use machish::resolve::SyntheticDylib;
use microlift::arch::x86_64::context::{MXCSR_RESET, RegisterContext, X87_CW_RESET};

use crate::abi::{GuestMemory, Result};
use crate::shims::{bind, set_int_return};

/// `fenv_t`: the x87 control and status words, `MXCSR`, and eight reserved bytes.
const FENV_SIZE: usize = 16;

/// `FE_ALL_EXCEPT`: every exception flag of both units, the denormal one included.
/// The x87 masks sit at the same bits of the control word.
const ALL_EXCEPTIONS: u16 = 0x3f;
const OVERFLOW: u16 = 0x08;
const UNDERFLOW: u16 = 0x10;
const INEXACT: u16 = 0x20;
/// Where `MXCSR` keeps the masks of the flags in its low bits.
const MXCSR_MASKS_SHIFT: u32 = 7;
/// `MXCSR`'s `FTZ` and `DAZ`.
const MXCSR_FLUSH: u32 = 0x8040;

/// The `FE_*` rounding modes, which are the x87 control word's field in place.
pub(super) const ROUNDING_MODES: u16 = 0x0c00;
pub(super) const ROUND_DOWN: u16 = 0x0400;
pub(super) const ROUND_UP: u16 = 0x0800;
/// How far above the x87 field `MXCSR` keeps its own.
const MXCSR_ROUNDING_SHIFT: u32 = 3;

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

/// A constant `fenv_t`, whose address is what the guest names it by.
#[repr(C)]
struct Fenv {
    control: u16,
    status: u16,
    mxcsr: u32,
    reserved: [u32; 2],
}

const _: () = assert!(size_of::<Fenv>() == FENV_SIZE);

static DEFAULT: Fenv = Fenv {
    control: X87_CW_RESET,
    status: 0,
    mxcsr: MXCSR_RESET,
    reserved: [0; 2],
};

static DEFAULT_WITHOUT_DENORMALS: Fenv = Fenv {
    mxcsr: MXCSR_RESET | MXCSR_FLUSH,
    ..DEFAULT
};

/// Define the environments `fenv.h` names, in the guest's layout.
pub fn provide(lib: &mut SyntheticDylib) {
    let address = |environment: &'static Fenv| &raw const *environment as usize as u64;
    lib.define_data("__FE_DFL_ENV", address(&DEFAULT));
    lib.define_data(
        "__FE_DFL_DISABLE_SSE_DENORMS_ENV",
        address(&DEFAULT_WITHOUT_DENORMALS),
    );
}

/// The exceptions raised in either unit.
fn raised(ctx: &RegisterContext) -> u16 {
    (ctx.fpu_sw | ctx.mxcsr as u16) & ALL_EXCEPTIONS
}

/// The exceptions a guest named in its first or second argument.
fn exceptions(argument: u64) -> u16 {
    argument as u16 & ALL_EXCEPTIONS
}

fn clear(ctx: &mut RegisterContext, exceptions: u16) {
    ctx.fpu_sw &= !exceptions;
    ctx.mxcsr &= !u32::from(exceptions);
}

/// Raise `exceptions` as Darwin does, by SSE arithmetic that has them: a result that
/// overflows or underflows is inexact too.
fn raise(ctx: &mut RegisterContext, mut exceptions: u16) {
    if exceptions & (OVERFLOW | UNDERFLOW) != 0 {
        exceptions |= INEXACT;
    }
    ctx.mxcsr |= u32::from(exceptions);
}

/// `int feclearexcept(int excepts)`
fn feclearexcept(_: &str, ctx: &mut RegisterContext, _: &mut dyn GuestMemory) -> Result<()> {
    clear(ctx, exceptions(ctx.rdi));
    set_int_return(ctx, 0);
    Ok(())
}

/// `int feraiseexcept(int excepts)`
///
/// FIXME (ACCURACY): an unmasked exception does not trap.
fn feraiseexcept(_: &str, ctx: &mut RegisterContext, _: &mut dyn GuestMemory) -> Result<()> {
    raise(ctx, exceptions(ctx.rdi));
    set_int_return(ctx, 0);
    Ok(())
}

/// `int fetestexcept(int excepts)`
fn fetestexcept(_: &str, ctx: &mut RegisterContext, _: &mut dyn GuestMemory) -> Result<()> {
    let found = raised(ctx) & exceptions(ctx.rdi);
    set_int_return(ctx, found.into());
    Ok(())
}

/// `int fegetexceptflag(fexcept_t *flagp, int excepts)`
fn fegetexceptflag(
    symbol: &str,
    ctx: &mut RegisterContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    let found = raised(ctx) & exceptions(ctx.rsi);
    mem.write_bytes(ctx.rdi, &found.to_le_bytes(), symbol)?;
    set_int_return(ctx, 0);
    Ok(())
}

/// `int fesetexceptflag(const fexcept_t *flagp, int excepts)`: give the named flags
/// the values in `flagp`, raising nothing.
fn fesetexceptflag(
    symbol: &str,
    ctx: &mut RegisterContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    let named = exceptions(ctx.rsi);
    let flags = mem.read_bytes(ctx.rdi, size_of::<u16>(), symbol)?;
    let flags = u16::from_le_bytes([flags[0], flags[1]]);
    clear(ctx, named);
    ctx.mxcsr |= u32::from(flags & named);
    set_int_return(ctx, 0);
    Ok(())
}

/// `int fegetround(void)`
fn fegetround(_: &str, ctx: &mut RegisterContext, _: &mut dyn GuestMemory) -> Result<()> {
    set_int_return(ctx, (ctx.fpu_cw & ROUNDING_MODES).into());
    Ok(())
}

/// `int fesetround(int round)`: for both units, answering with the bits that name no
/// rounding mode.
///
/// FIXME (ACCURACY): the host's `rint`, `lrint` and the rest of its `libm` go on
/// rounding to nearest.
fn fesetround(_: &str, ctx: &mut RegisterContext, _: &mut dyn GuestMemory) -> Result<()> {
    let mode = ctx.rdi as i32;
    let unknown = mode & !i32::from(ROUNDING_MODES);
    if unknown == 0 {
        let mxcsr_modes = u32::from(ROUNDING_MODES) << MXCSR_ROUNDING_SHIFT;
        ctx.fpu_cw = (ctx.fpu_cw & !ROUNDING_MODES) | mode as u16;
        ctx.mxcsr = (ctx.mxcsr & !mxcsr_modes) | ((mode as u32) << MXCSR_ROUNDING_SHIFT);
    }
    set_int_return(ctx, unknown);
    Ok(())
}

/// `int fegetenv(fenv_t *envp)`
fn fegetenv(symbol: &str, ctx: &mut RegisterContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let mut environment = [0u8; FENV_SIZE];
    environment[0..2].copy_from_slice(&ctx.fpu_cw.to_le_bytes());
    environment[2..4].copy_from_slice(&crate::fxsave::status_word(ctx).to_le_bytes());
    environment[4..8].copy_from_slice(&ctx.mxcsr.to_le_bytes());
    mem.write_bytes(ctx.rdi, &environment, symbol)?;
    set_int_return(ctx, 0);
    Ok(())
}

/// `int feholdexcept(fenv_t *envp)`: save the environment, clear every exception
/// flag and mask every exception.
fn feholdexcept(symbol: &str, ctx: &mut RegisterContext, mem: &mut dyn GuestMemory) -> Result<()> {
    fegetenv(symbol, ctx, mem)?;
    let flags = u32::from(ALL_EXCEPTIONS);
    ctx.fpu_cw |= ALL_EXCEPTIONS;
    ctx.fpu_sw &= !ALL_EXCEPTIONS;
    ctx.mxcsr = (ctx.mxcsr & !flags) | (flags << MXCSR_MASKS_SHIFT);
    Ok(())
}

/// `int fesetenv(const fenv_t *envp)`
fn fesetenv(symbol: &str, ctx: &mut RegisterContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let environment = mem.read_bytes(ctx.rdi, FENV_SIZE, symbol)?;
    let word = |at: usize| u16::from_le_bytes([environment[at], environment[at + 1]]);
    ctx.fpu_cw = word(0);
    crate::fxsave::set_status_word(ctx, word(2));
    ctx.mxcsr = u32::from(word(4)) | (u32::from(word(6)) << 16);
    set_int_return(ctx, 0);
    Ok(())
}

/// `int feupdateenv(const fenv_t *envp)`: install `envp`, then raise what was raised.
fn feupdateenv(symbol: &str, ctx: &mut RegisterContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let before = raised(ctx);
    fesetenv(symbol, ctx, mem)?;
    raise(ctx, before);
    Ok(())
}

#[cfg(test)]
mod tests {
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
