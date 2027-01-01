use crate::abi::{GuestMemory, Result};
use crate::guest::GuestContext;

use super::bad_pointer;
use crate::shims::bind;

/// `KERN_SUCCESS` and the one failure this module produces itself.
const KERN_SUCCESS: i32 = 0;
const KERN_INVALID_ARGUMENT: i32 = 4;

/// `kern_return_t thread_get_state(thread_act_t, thread_state_flavor_t, thread_state_t,
/// mach_msg_type_number_t *)`
fn thread_get_state(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    let (port, flavor, out, count_at) =
        (ctx.arg(0) as u32, ctx.arg(1) as u32, ctx.arg(2), ctx.arg(3));

    // Off macOS the runtime's own answers for what is not described here. On it, a
    // name of the runtime's means nothing to the host.
    let elsewhere = |ctx: &mut dyn GuestContext| {
        if cfg!(target_os = "macos") && darwin::libc_backend::using_builtin() {
            ctx.set_int_ret(KERN_INVALID_ARGUMENT);
            return Ok(());
        }
        passthrough(symbol, ctx)
    };
    let thread = if darwin::libc_backend::using_builtin() {
        darwin::mach::space::thread_of(port)
            .filter(|(pid, _)| *pid == std::process::id() as i32)
            .and_then(|(_, tid)| crate::thread::by_tid(tid))
    } else {
        crate::thread::by_key(port)
    };
    let Some(thread) = thread else {
        return elsewhere(ctx);
    };
    // A thread that has entered guest code before and returned has no registers.
    let arch = crate::guest::arch();
    let Some(bytes) = crate::mcontext::thread_state(arch, thread.context(), flavor) else {
        return elsewhere(ctx);
    };

    // The count is in-out: the caller states its buffer's capacity in 32-bit
    // words and the callee overwrites it with what it wrote.
    let mut capacity = [0u8; 4];
    mem.read(count_at, &mut capacity)
        .map_err(|_| bad_pointer(symbol, count_at))?;
    let capacity = u32::from_le_bytes(capacity);

    let want = (bytes.len() / size_of::<u32>()) as u32;
    if capacity < want {
        ctx.set_int_ret(KERN_INVALID_ARGUMENT);
        return Ok(());
    }

    mem.write(out, &bytes)
        .map_err(|_| bad_pointer(symbol, out))?;
    mem.write(count_at, &want.to_le_bytes())
        .map_err(|_| bad_pointer(symbol, count_at))?;
    ctx.set_int_ret(KERN_SUCCESS);
    Ok(())
}

#[cfg(target_os = "macos")]
/// `void *pthread_get_stackaddr_np(pthread_t)` - the *highest* address of the
/// stack, which is where a stack that grows down begins.
fn pthread_get_stackaddr_np(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    _mem: &mut dyn GuestMemory,
) -> Result<()> {
    match guest_thread_of(ctx.arg(0)) {
        Some(thread) => ctx.set_ret(thread.stack().end),
        None => return passthrough(symbol, ctx),
    }
    Ok(())
}

#[cfg(target_os = "macos")]
/// `size_t pthread_get_stacksize_np(pthread_t)`
fn pthread_get_stacksize_np(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    _mem: &mut dyn GuestMemory,
) -> Result<()> {
    match guest_thread_of(ctx.arg(0)) {
        Some(thread) => {
            let range = thread.stack();
            ctx.set_ret(range.end - range.start);
        }
        None => return passthrough(symbol, ctx),
    }
    Ok(())
}

#[cfg(target_os = "macos")]
/// The guest thread a `pthread_t` names, if it is one.
fn guest_thread_of(pthread: u64) -> Option<&'static crate::thread::GuestThread> {
    if pthread == 0 {
        return None;
    }
    // SAFETY: `pthread` is a `pthread_t` the guest holds - from `pthread_self` or
    // `pthread_create` - mapped back to the host's, so the value is one libpthread
    // issued. `pthread_mach_thread_np` reads the port name out of it and sends
    // nothing.
    let port = unsafe { libc::pthread_mach_thread_np(darwin::pthread::thread_of(pthread)) };
    crate::thread::by_key(port)
}

#[cfg(target_os = "macos")]
/// The host's own implementation of each name this module claims, resolved **before**
/// any of them can be called.
static HOST: std::sync::OnceLock<[Option<u64>; 3]> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
/// Resolve this module's host entry points. Called once, before the guest runs.
pub fn warm() {
    HOST.get_or_init(|| {
        [
            crate::host::symbol("thread_get_state"),
            crate::host::symbol("pthread_get_stackaddr_np"),
            crate::host::symbol("pthread_get_stacksize_np"),
        ]
    });
}

/// Forward to the host's own implementation, unshimmed.
///
/// Reached for every thread this runtime has not run guest code on, and for
/// every flavour but the two above - a guest crash reporter asking for
/// `THREAD_IDENTIFIER_INFO` is asking something the kernel can answer.
#[cfg(target_os = "macos")]
fn passthrough(symbol: &str, ctx: &mut dyn GuestContext) -> Result<()> {
    let index = match symbol {
        "thread_get_state" => 0,
        "pthread_get_stackaddr_np" => 1,
        _ => 2,
    };
    let host = HOST
        .get()
        .and_then(|h| h[index])
        .ok_or(crate::abi::AbiError::NoShim {
            symbol: symbol.to_string(),
        })?;
    // SAFETY: each of the three symbols this module claims takes at most four
    // integer arguments and returns one, and the host's own declaration is
    // narrower than this prototype in the argument registers only - the same
    // over-wide-prototype argument [`crate::abi::marshal`] rests on.
    let f: extern "C" fn(u64, u64, u64, u64) -> u64 =
        unsafe { core::mem::transmute::<u64, extern "C" fn(u64, u64, u64, u64) -> u64>(host) };
    ctx.set_ret(f(ctx.arg(0), ctx.arg(1), ctx.arg(2), ctx.arg(3)));
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn passthrough(_symbol: &str, ctx: &mut dyn GuestContext) -> Result<()> {
    // SAFETY: the guest's own arguments, whose addresses are the host's.
    let rc = unsafe {
        darwin::mach::thread::thread_get_state(
            ctx.arg(0) as u32,
            ctx.arg(1) as i32,
            ctx.arg(2) as usize as *mut u32,
            ctx.arg(3) as usize as *mut u32,
        )
    };
    ctx.set_int_ret(rc);
    Ok(())
}

pub type Shim = crate::shims::Shim;

/// Whether `name` (underscore already stripped) is one of this module's.
pub fn shim_for(name: &str) -> Option<Shim> {
    match name {
        "thread_get_state" => Some(bind!("thread_get_state" => thread_get_state)),
        // Elsewhere the runtime's libpthread is told of every guest stack.
        #[cfg(target_os = "macos")]
        "pthread_get_stackaddr_np" => {
            Some(bind!("pthread_get_stackaddr_np" => pthread_get_stackaddr_np))
        }
        #[cfg(target_os = "macos")]
        "pthread_get_stacksize_np" => {
            Some(bind!("pthread_get_stacksize_np" => pthread_get_stacksize_np))
        }
        _ => None,
    }
}
