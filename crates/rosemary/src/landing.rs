//! A point on the host stack to leave the frames above it for, as `longjmp` does.
//!
//! The frames skipped do not unwind: a Rust one among them leaks what it owns, and a
//! caller of [`returns`] puts back whatever state they would have.

use std::any::Any;
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::panic::AssertUnwindSafe;

/// The host registers [`call_from`] saves for [`landed`] to put back:
/// the callee-saved ones, the stack pointer, and on AArch64 `FPCR`.
#[cfg(target_arch = "aarch64")]
const SAVED: usize = 20;
#[cfg(target_arch = "x86_64")]
const SAVED: usize = 6;

/// Written and read only by the assembly below, which knows the layout.
#[repr(C)]
pub(crate) struct Point(MaybeUninit<[u64; SAVED]>);

impl Point {
    pub const fn new() -> Self {
        Point(MaybeUninit::uninit())
    }
}

/// Runs the call at `data`, for the assembly, whose convention on x86-64 is System V's
/// on every host.
#[cfg(target_arch = "aarch64")]
type Body = unsafe extern "C" fn(*mut c_void);
#[cfg(target_arch = "x86_64")]
type Body = unsafe extern "sysv64" fn(*mut c_void);

/// What [`body`] is given.
struct Call<F> {
    call: Option<F>,
    panic: Option<Box<dyn Any + Send>>,
}

impl<F: FnOnce()> Call<F> {
    fn run(&mut self) {
        if let Some(call) = self.call.take() {
            // Caught here because a panic cannot unwind through the assembly frame.
            self.panic = std::panic::catch_unwind(AssertUnwindSafe(call)).err();
        }
    }
}

#[cfg(target_arch = "aarch64")]
unsafe extern "C" fn body<F: FnOnce()>(data: *mut c_void) {
    // SAFETY: `returns` passes its own live `Call`.
    unsafe { &mut *data.cast::<Call<F>>() }.run();
}

#[cfg(target_arch = "x86_64")]
unsafe extern "sysv64" fn body<F: FnOnce()>(data: *mut c_void) {
    // SAFETY: as above.
    unsafe { &mut *data.cast::<Call<F>>() }.run();
}

/// Run `call`, answering whether it returned: if not, [`landed`] was reached with `point`.
///
/// # Safety
///
/// `point` is writable until this returns, and is landed at only by this thread, only
/// until then, and only over frames that may be abandoned.
#[inline]
pub(crate) unsafe fn returns<F: FnOnce()>(point: *mut Point, call: F) -> bool {
    let mut call = Call {
        call: Some(call),
        panic: None,
    };
    // SAFETY: the caller's guarantee, and `body` is called with `call`.
    let landed = unsafe { call_from(point, body::<F>, (&raw mut call).cast::<c_void>()) } != 0;
    if landed {
        // Raised by the translated code left, whose exit would have taken them.
        let _ = starnix::fp::take_flags();
    } else if let Some(panic) = call.panic {
        std::panic::resume_unwind(panic);
    }
    !landed
}

// `call_from(point, body, data)` calls `body(data)` and answers 0. `landed(point)` makes
// it answer 1 instead, with the registers it saved in `point`.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn call_from(point: *mut Point, body: Body, data: *mut c_void) -> u64 {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-16]!",
        "mov x29, sp",
        "stp x19, x20, [x0, #0]",
        "stp x21, x22, [x0, #16]",
        "stp x23, x24, [x0, #32]",
        "stp x25, x26, [x0, #48]",
        "stp x27, x28, [x0, #64]",
        "stp d8, d9, [x0, #80]",
        "stp d10, d11, [x0, #96]",
        "stp d12, d13, [x0, #112]",
        "stp d14, d15, [x0, #128]",
        "mov x9, sp",
        "mrs x10, fpcr",
        "stp x9, x10, [x0, #144]",
        "mov x0, x2",
        "blr x1",
        "mov x0, #0",
        "ldp x29, x30, [sp], #16",
        "ret",
    )
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn landed(point: *mut Point) -> ! {
    core::arch::naked_asm!(
        "ldp x19, x20, [x0, #0]",
        "ldp x21, x22, [x0, #16]",
        "ldp x23, x24, [x0, #32]",
        "ldp x25, x26, [x0, #48]",
        "ldp x27, x28, [x0, #64]",
        "ldp d8, d9, [x0, #80]",
        "ldp d10, d11, [x0, #96]",
        "ldp d12, d13, [x0, #112]",
        "ldp d14, d15, [x0, #128]",
        "ldp x9, x10, [x0, #144]",
        "mov sp, x9",
        // Translated code, which has modes of its own, was not left through an exit.
        "msr fpcr, x10",
        "mov x0, #1",
        "ldp x29, x30, [sp], #16",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "sysv64" fn call_from(point: *mut Point, body: Body, data: *mut c_void) -> u64 {
    core::arch::naked_asm!(
        "push rbp",
        "mov rbp, rsp",
        "mov [rdi], rbx",
        "mov [rdi + 8], r12",
        "mov [rdi + 16], r13",
        "mov [rdi + 24], r14",
        "mov [rdi + 32], r15",
        "mov [rdi + 40], rsp",
        "mov rdi, rdx",
        "call rsi",
        "xor eax, eax",
        "pop rbp",
        "ret",
    )
}

#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
pub(crate) unsafe extern "sysv64" fn landed(point: *mut Point) -> ! {
    core::arch::naked_asm!(
        "mov rbx, [rdi]",
        "mov r12, [rdi + 8]",
        "mov r13, [rdi + 16]",
        "mov r14, [rdi + 24]",
        "mov r15, [rdi + 32]",
        "mov rsp, [rdi + 40]",
        "mov eax, 1",
        "pop rbp",
        "ret",
    )
}
