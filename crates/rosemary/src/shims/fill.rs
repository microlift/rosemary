//! The calls through which the kernel fills a guest's buffer.
//!
//! Native guests are identity-mapped into this process, so the kernel writes
//! straight into the guest's own memory.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU64, Ordering};

use machish::resolve::SyntheticDylib;

/// `IOV_MAX`. Past it the call fails, whatever the buffers are.
const IOV_MAX: usize = 1024;

/// Run `call` on `buffer`.
fn fill(buffer: *mut c_void, len: usize, call: impl FnOnce(*mut c_void) -> isize) -> isize {
    let _ = len;
    call(buffer)
}

/// [`fill`] for a list of buffers, filled in order.
///
/// # Safety
///
/// `iov` is the guest's array of `count` buffers.
unsafe fn fill_vector(
    iov: *const libc::iovec,
    count: c_int,
    call: impl FnOnce(*const libc::iovec) -> isize,
) -> isize {
    let Some(count) = usize::try_from(count).ok().filter(|n| *n <= IOV_MAX) else {
        return call(iov);
    };
    if iov.is_null() || count == 0 {
        return call(iov);
    }
    call(iov)
}

/// Darwin's `struct msghdr`.
#[repr(C)]
#[derive(Clone, Copy)]
struct MsgHdr {
    name: *mut c_void,
    name_len: u32,
    iov: *const libc::iovec,
    iov_len: c_int,
    control: *mut c_void,
    control_len: u32,
    flags: c_int,
}

/// Define `$name` as a wrapper, and where [`provide`] keeps what it wraps.
macro_rules! wrappers {
    ($($symbol:literal => fn $name:ident($($arg:ident: $ty:ty),*) via $next:ident $body:block)*) => {
        /// What each wrapper calls: the function it took the name of.
        #[allow(non_upper_case_globals)]
        mod wrapped {
            $(pub static $name: super::AtomicU64 = super::AtomicU64::new(0);)*
        }

        $(
            unsafe extern "C" fn $name($($arg: $ty),*) -> isize {
                let $next = {
                    type Next = unsafe extern "C" fn($($ty),*) -> isize;
                    // SAFETY: [`provide`] stored the function of this name, which
                    // has this prototype, before it handed this wrapper out.
                    unsafe { std::mem::transmute::<u64, Next>(wrapped::$name.load(Ordering::Relaxed)) }
                };
                $body
            }
        )*

        /// Claim these calls for an emulated guest, the only kind whose pages are
        /// guarded.
        pub(crate) fn provide(lib: &mut SyntheticDylib) {
            if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                let _ = lib;
                return;
            }
            $(
                if let Some(next) = darwin::shim_symbol($symbol) {
                    wrapped::$name.store(next, Ordering::Relaxed);
                    lib.define_fn($symbol, $name as *const ());
                }
            )*
        }

        /// The wrapper for a symbol `dlsym` would otherwise find the host's of.
        pub(crate) fn host_substitute(name: &str) -> Option<u64> {
            let name = name.strip_prefix('_').unwrap_or(name);
            $(
                if $symbol.strip_prefix('_') == Some(name) && wrapped::$name.load(Ordering::Relaxed) != 0 {
                    return Some($name as *const () as u64);
                }
            )*
            None
        }
    };
}

mod calls {
    use super::*;

    wrappers! {
        "_read" => fn read(fd: c_int, buffer: *mut c_void, len: usize) via next {
            fill(buffer, len, |buffer| unsafe { next(fd, buffer, len) })
        }
        "_pread" => fn pread(fd: c_int, buffer: *mut c_void, len: usize, offset: i64) via next {
            fill(buffer, len, |buffer| unsafe { next(fd, buffer, len, offset) })
        }
        "_readv" => fn readv(fd: c_int, iov: *const libc::iovec, count: c_int) via next {
            unsafe { fill_vector(iov, count, |iov| next(fd, iov, count)) }
        }
        "_recv" => fn recv(fd: c_int, buffer: *mut c_void, len: usize, flags: c_int) via next {
            fill(buffer, len, |buffer| unsafe { next(fd, buffer, len, flags) })
        }
        "_recvfrom" => fn recvfrom(
            fd: c_int, buffer: *mut c_void, len: usize, flags: c_int,
            from: *mut c_void, from_len: *mut u32
        ) via next {
            fill(buffer, len, |buffer| unsafe {
                next(fd, buffer, len, flags, from, from_len)
            })
        }
        "_recvmsg" => fn recvmsg(fd: c_int, message: *mut MsgHdr, flags: c_int) via next {
            if message.is_null() {
                return unsafe { next(fd, message, flags) };
            }
            // SAFETY: the guest's own `struct msghdr`.
            let original = unsafe { *message };
            unsafe {
                fill_vector(original.iov, original.iov_len, |iov| {
                    let mut header = MsgHdr { iov, ..original };
                    let filled = next(fd, &mut header, flags);
                    if filled >= 0 {
                        *message = MsgHdr { iov: original.iov, ..header };
                    }
                    filled
                })
            }
        }
    }
}

pub(crate) use calls::{host_substitute, provide};
