use crate::abi::{GuestMemory, Result};
use crate::guest::GuestContext;

use crate::shims::bind;

/// The shim for `name`, if this module has one.
pub fn shim_for(name: &str) -> Option<super::Shim> {
    match name {
        "semctl" => Some(bind!("semctl" => semctl)),
        _ => None,
    }
}

/// `int semctl(int semid, int semnum, int cmd, ...)`
fn semctl(symbol: &str, ctx: &mut dyn GuestContext, mem: &mut dyn GuestMemory) -> Result<()> {
    let argument = ctx.variadic_arg(3, 3, symbol, mem)?;
    // SAFETY: the fourth parameter is an `int` or a pointer into the guest,
    // which is identity-mapped and so is a pointer here; `semctl` reads it only
    // for the commands that take one.
    let rc = unsafe {
        darwin::sysvsem::semctl(
            ctx.arg(0) as i32,
            ctx.arg(1) as i32,
            ctx.arg(2) as i32,
            argument as usize,
        )
    };
    ctx.set_int_ret(rc);
    Ok(())
}
