//! `fenv.h` calls on x86-64's `fenv_t`, which the host's does not resemble. They
//! act on the guest's own control and status words.

use microlift::arch::x86_64::context::RegisterContext;

use crate::abi::{GuestMemory, Result};
use crate::shims::{bind, set_int_return};

/// `fenv_t`: the x87 control and status words, `MXCSR`, and eight reserved bytes.
const FENV_SIZE: usize = 16;

/// `FE_ALL_EXCEPT`: every exception flag of both units, the denormal one included.
/// The x87 masks sit at the same bits of the control word.
const ALL_EXCEPTIONS: u16 = 0x3f;
/// Where `MXCSR` keeps the masks of the flags in its low bits.
const MXCSR_MASKS_SHIFT: u32 = 7;

pub type Shim = crate::shims::Shim;

pub fn shim_for(name: &str) -> Option<Shim> {
    match name {
        "fegetenv" => Some(bind!("fegetenv" => fegetenv)),
        "feholdexcept" => Some(bind!("feholdexcept" => feholdexcept)),
        "fesetenv" => Some(bind!("fesetenv" => fesetenv)),
        _ => None,
    }
}


/// `TOP`, bits 11-13 of the status word.
const FSW_TOP_SHIFT: u16 = 11;
const FSW_TOP: u16 = 0b111 << FSW_TOP_SHIFT;

fn status_word(ctx: &RegisterContext) -> u16 {
    (ctx.fpu_sw & !FSW_TOP) | ((ctx.fpu_top & 0b111) << FSW_TOP_SHIFT)
}

fn set_status_word(ctx: &mut RegisterContext, sw: u16) {
    ctx.fpu_sw = sw & !FSW_TOP;
    ctx.fpu_top = (sw & FSW_TOP) >> FSW_TOP_SHIFT;
}

/// `int fegetenv(fenv_t *envp)`
fn fegetenv(symbol: &str, ctx: &mut RegisterContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let mut environment = [0u8; FENV_SIZE];
    environment[0..2].copy_from_slice(&ctx.fpu_cw.to_le_bytes());
    environment[2..4].copy_from_slice(&status_word(ctx).to_le_bytes());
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
    // `FE_DFL_ENV` is the address of a host object, laid out as the host's `fenv_t`.
    if crate::host::symbol("_FE_DFL_ENV") == Some(ctx.rdi) {
        let reset = RegisterContext::new();
        (ctx.fpu_cw, ctx.mxcsr) = (reset.fpu_cw, reset.mxcsr);
        set_status_word(ctx, status_word(&reset));
    } else {
        let environment = mem.read_bytes(ctx.rdi, FENV_SIZE, symbol)?;
        let word = |at: usize| u16::from_le_bytes([environment[at], environment[at + 1]]);
        ctx.fpu_cw = word(0);
        set_status_word(ctx, word(2));
        ctx.mxcsr = u32::from(word(4)) | (u32::from(word(6)) << 16);
    }
    set_int_return(ctx, 0);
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
        assert_eq!(status_word(&ctx), 0x7020);
    }
}
