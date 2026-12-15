//! The calls through which the kernel fills a guest's buffer.
//!
//! A page [`crate::smc`] guards refuses the kernel's write with `EFAULT`, where a
//! store of the guest's would fault and go through. Data can share such a page with
//! code. Unguarding it first is not enough, as another thread may guard it again
//! while the call waits. So a buffer there is filled through memory of the host's,
//! and the copy out of it is a store like any other.
//!
//! FIXME (ACCURACY): only the buffers of the calls below are covered, not a small
//! structure the kernel writes, such as a `struct stat`.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU64, Ordering};

use machish::resolve::SyntheticDylib;

/// `IOV_MAX`. Past it the call fails, whatever the buffers are.
const IOV_MAX: usize = 1024;

/// Host memory standing in for a guest buffer on a guarded page.
struct Bounce {
    guest: *mut u8,
    bytes: Vec<u8>,
}

impl Bounce {
    fn new(guest: *mut c_void, len: usize) -> Option<Self> {
        crate::smc::refuses_kernel(guest as u64, len as u64).then(|| Bounce {
            guest: guest.cast(),
            bytes: vec![0; len],
        })
    }

    /// Copy out the first `filled` bytes, or all of them if it is more.
    fn deliver(&self, filled: usize) {
        let len = filled.min(self.bytes.len());
        // SAFETY: the guest's buffer, on pages it has writable; a guarded one
        // faults and is made so.
        unsafe { std::ptr::copy_nonoverlapping(self.bytes.as_ptr(), self.guest, len) };
    }
}

/// Run `call` on `buffer`, or on a [`Bounce`] for it.
fn fill(buffer: *mut c_void, len: usize, call: impl FnOnce(*mut c_void) -> isize) -> isize {
    let Some(mut bounce) = Bounce::new(buffer, len) else {
        return crate::siginfo::during_host_call(|| call(buffer));
    };
    let filled = crate::siginfo::during_host_call(|| call(bounce.bytes.as_mut_ptr().cast()));
    if filled > 0 {
        bounce.deliver(filled as usize);
    }
    filled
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
        return crate::siginfo::during_host_call(|| call(iov));
    };
    if iov.is_null() || count == 0 {
        return crate::siginfo::during_host_call(|| call(iov));
    }
    // SAFETY: the caller's guarantee.
    let mut buffers = unsafe { std::slice::from_raw_parts(iov, count) }.to_vec();
    let mut bounces: Vec<Option<Bounce>> = buffers
        .iter()
        .map(|b| Bounce::new(b.iov_base, b.iov_len))
        .collect();
    if bounces.iter().all(Option::is_none) {
        return crate::siginfo::during_host_call(|| call(iov));
    }
    for (buffer, bounce) in buffers.iter_mut().zip(&mut bounces) {
        if let Some(bounce) = bounce {
            buffer.iov_base = bounce.bytes.as_mut_ptr().cast();
        }
    }
    let filled = crate::siginfo::during_host_call(|| call(buffers.as_ptr()));
    let mut left = usize::try_from(filled).unwrap_or(0);
    for (buffer, bounce) in buffers.iter().zip(&bounces) {
        if let Some(bounce) = bounce {
            bounce.deliver(left);
        }
        left = left.saturating_sub(buffer.iov_len);
    }
    filled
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
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            if crate::trampoline::running_natively() {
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
                return crate::siginfo::during_host_call(|| unsafe { next(fd, message, flags) });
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
