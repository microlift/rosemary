//! A copy that stops at memory it cannot reach, where one of `memcpy`'s would fault.

use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;

use super::EFAULT;
use super::errno::Res;

unsafe extern "C" {
    fn posix_copy_checked(to: *mut u8, from: *const u8, len: usize) -> usize;
    /// The one instruction in it that can fault, and the one after.
    static posix_copy_checked_access: u8;
    static posix_copy_checked_stop: u8;
}

// Win64: `rcx`, `rdx` and `r8` in, `rax` out; `rsi` and `rdi` are the caller's. A
// `rep movsb` that faults leaves in `rcx` how much it had yet to do.
core::arch::global_asm!(
    ".globl posix_copy_checked",
    ".globl posix_copy_checked_access",
    ".globl posix_copy_checked_stop",
    "posix_copy_checked:",
    "mov r10, rdi",
    "mov r11, rsi",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "posix_copy_checked_access:",
    "rep movsb",
    "posix_copy_checked_stop:",
    "mov rdi, r10",
    "mov rsi, r11",
    "mov rax, r8",
    "sub rax, rcx",
    "ret",
);

/// Copies up to `len` bytes, and gives how many came before one that could not be read
/// or written. Takes no lock and allocates nothing.
///
/// # Safety
/// Writing to `to` must not break anything this process relies on.
pub unsafe fn copy_checked(to: *mut u8, from: *const u8, len: usize) -> usize {
    super::signal::handle_exceptions();
    // SAFETY: `resume` ends the copy at an address that faults.
    unsafe { posix_copy_checked(to, from, len) }
}

/// Copies `data` to the front of a caller's buffer, which the kernel would check: one
/// that cannot be written is `EFAULT`, and no signal.
pub(crate) fn fill(out: &mut [u8], data: &[u8]) -> Res<()> {
    let out = &mut out[..data.len()];
    // SAFETY: a buffer the caller gave up for this.
    match unsafe { copy_checked(out.as_mut_ptr(), data.as_ptr(), data.len()) } == data.len() {
        true => Ok(()),
        false => Err(EFAULT),
    }
}

/// Moves a thread that faulted in [`copy_checked`] past the copy. Says whether it had.
pub(crate) fn resume(context: &mut CONTEXT) -> bool {
    let within = context.Rip == &raw const posix_copy_checked_access as u64;
    if within {
        context.Rip = &raw const posix_copy_checked_stop as u64;
    }
    within
}
