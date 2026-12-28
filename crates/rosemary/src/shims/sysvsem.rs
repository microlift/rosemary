use microlift::arch::x86_64::context::RegisterContext;

use crate::abi::{GuestMemory, Result};

use super::set_int_return;
use crate::shims::bind;

/// The shim for `name`, if this module has one.
pub fn shim_for(name: &str) -> Option<super::Shim> {
    match name {
        "semctl" => Some(bind!("semctl" => semctl)),
        _ => None,
    }
}

/// `int semctl(int semid, int semnum, int cmd, ...)`
fn semctl(_symbol: &str, ctx: &mut RegisterContext, _mem: &mut dyn GuestMemory) -> Result<()> {
    // SAFETY: the fourth parameter is an `int` or a pointer into the guest,
    // which is identity-mapped and so is a pointer here; `semctl` reads it only
    // for the commands that take one.
    let rc = unsafe {
        darwin::sysvsem::semctl(
            ctx.rdi as i32,
            ctx.rsi as i32,
            ctx.rdx as i32,
            ctx.rcx as usize,
        )
    };
    set_int_return(ctx, rc);
    Ok(())
}
