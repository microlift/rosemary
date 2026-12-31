use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::guest::Arch;

/// The guest's breakpoint instruction, which is the whole of the stub.
pub(crate) fn breakpoint() -> &'static [u8] {
    match crate::guest::arch() {
        // `int3`
        Arch::X86_64 => &[0xCC],
        // `brk #0`
        Arch::Arm64 => &[0x00, 0x00, 0x20, 0xD4],
    }
}

/// The page, mapped once on the first call into guest code.
///
/// Zero until then. Read around every call the host makes into the guest, which a
/// `#[dynamic(lazy)]` checks at more cost.
static STUB: AtomicU64 = AtomicU64::new(0);

#[cold]
fn map_once() -> u64 {
    static MAPPED: Once = Once::new();
    MAPPED.call_once(|| {
        let stub = map().expect("rosemary: could not map the guest return stub");
        STUB.store(stub, Ordering::Release);
    });
    STUB.load(Ordering::Acquire)
}

/// The address every entry into guest code returns to.
///
/// Mapped on first use and never unmapped:
///
/// Panics if the page cannot be mapped, which is a process that cannot run a single
/// guest call - there is no return address to give it and nothing further to try.
#[inline]
pub fn address() -> u64 {
    match STUB.load(Ordering::Acquire) {
        0 => map_once(),
        stub => stub,
    }
}

/// Whether `va` is the return stub - that is, whether a breakpoint there is the
/// end of a call this runtime made.
#[inline(always)]
pub fn is_exit(va: u64) -> bool {
    address() == va
}

/// The address a signal handler entered by [`crate::siginfo::trap`] returns to,
/// standing in for Darwin's `_sigtramp`.
///
/// FIXME (ACCURACY): it has no unwind information, so an exception thrown by the
/// handler does not reach the code the signal interrupted.
pub fn sigreturn() -> u64 {
    address() + breakpoint().len() as u64
}

pub fn is_sigreturn(va: u64) -> bool {
    sigreturn() == va
}

/// Whether `va` is guest code this module owns.
#[inline(always)]
pub fn contains(va: u64) -> bool {
    is_exit(va) || is_sigreturn(va)
}

/// The region to lift in order to execute the stub at `va`.
pub fn lift_region(va: u64) -> Option<(crate::region::Region, Vec<u8>)> {
    if !contains(va) {
        return None;
    }
    let bytes = breakpoint();
    let region = crate::region::region_for(bytes, va, va, false)?;
    Some((region, bytes.to_vec()))
}

/// `va` as a name, for a diagnostic. See [`crate::program::Program::locate`].
pub fn locate(va: u64) -> Option<String> {
    if is_exit(va) {
        return Some("<return stub>".to_string());
    }
    is_sigreturn(va).then(|| "<signal return stub>".to_string())
}

/// Map the page and fill it with breakpoints.
///
/// Readable and writable by this runtime and never executable, which is the decision
/// every guest mapping is made under.
fn map() -> Option<u64> {
    let size = machish::memory::host_page_size() as usize;
    // SAFETY: an anonymous private mapping of one page at an address of the
    // kernel's choosing. Nothing is assumed about where it lands.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if base == libc::MAP_FAILED {
        return None;
    }
    // SAFETY: the page just mapped, writable and owned by this module. Written
    // before the address is published, so nothing can read it half-filled.
    unsafe { fill(base.cast(), size) };
    Some(base as usize as u64)
}

/// Fill `size` bytes at `base` with the guest's breakpoints.
///
/// # Safety
///
/// The bytes must be writable, and nothing else's.
pub(crate) unsafe fn fill(base: *mut u8, size: usize) {
    let instruction = breakpoint();
    // SAFETY: as the caller says.
    let bytes = unsafe { std::slice::from_raw_parts_mut(base, size) };
    for slot in bytes.chunks_exact_mut(instruction.len()) {
        slot.copy_from_slice(instruction);
    }
}

#[cfg(test)]
mod tests {
    /// The address is stable and the byte behind it is the breakpoint every part of
    /// this rests on.
    #[test]
    fn the_stub_is_one_breakpoint_at_a_stable_address() {
        let va = super::address();
        assert_eq!(va, super::address(), "the stub moved between calls");
        assert!(super::is_exit(va));
        assert!(!super::is_exit(va + 1), "only the first byte is the stub");

        let (region, bytes) = super::lift_region(va).expect("the stub is liftable");
        assert_eq!(bytes, super::breakpoint());
        assert_eq!(
            region.range,
            va..va + 1,
            "the region is the one instruction"
        );
        assert!(super::lift_region(super::sigreturn()).is_some());
        assert!(super::lift_region(va + 2).is_none());
    }
}
