//! This thread's floating-point modes and sticky exception flags, on a host where
//! translated code runs with the guest's in the same registers. Elsewhere these do
//! nothing.

/// Give the running signal handler the rounding and flush modes a thread starts with.
///
/// An AArch64 kernel leaves it the interrupted code's. Returning from the handler
/// puts those back.
pub fn enter_default_modes() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: zero is `FPCR`'s value in a new thread, which compiled code assumes.
    unsafe {
        core::arch::asm!("msr fpcr, xzr", options(nomem, nostack, preserves_flags))
    };
}

/// What [`flags`] read or [`take_flags`] cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct Flags(u64);

/// The sticky exception flags, left as they are.
#[inline]
pub fn flags() -> Flags {
    #[cfg(target_arch = "aarch64")]
    {
        let flags;
        // SAFETY: `FPSR` holds only sticky flags, which compiled code never reads.
        unsafe {
            core::arch::asm!("mrs {}, fpsr", out(reg) flags, options(nomem, nostack, preserves_flags))
        };
        Flags(flags)
    }
    #[cfg(not(target_arch = "aarch64"))]
    Flags(0)
}

/// Clear the sticky exception flags, answering with what they were.
pub fn take_flags() -> Flags {
    let flags = flags();
    // Writing it stalls the pipeline even when nothing changes.
    if flags.0 != 0 {
        set_flags(0);
    }
    flags
}

/// Put back what [`take_flags`] cleared. Flags raised since are lost if there was
/// anything to put back, and kept otherwise.
pub fn restore_flags(flags: Flags) {
    if flags.0 != 0 {
        set_flags(flags.0);
    }
}

fn set_flags(flags: u64) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: as in `take_flags`.
    unsafe {
        core::arch::asm!("msr fpsr, {}", in(reg) flags, options(nomem, nostack, preserves_flags))
    };
    #[cfg(not(target_arch = "aarch64"))]
    let _ = flags;
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;

    #[test]
    fn taken_flags_come_back() {
        /// `FPSR.IXC`.
        const INEXACT: Flags = Flags(1 << 4);
        let before = take_flags();
        assert_eq!(take_flags(), Flags(0));
        restore_flags(INEXACT);
        assert_eq!(take_flags(), INEXACT);
        restore_flags(before);
    }
}
