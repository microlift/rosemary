//! The memory model this thread's loads and stores run under.

use crate::sys;

/// The sysctl through which the Rosemary hypervisor companion offers hardware TSO.
///
/// An `int`, per thread: reading gives this thread's mode, writing 1 or 0 enters or
/// leaves total store order. Any other kernel answers `ENOENT`.
pub const HV_TSO_SYSCTL: &core::ffi::CStr = c"rosemary.hv.tso";

/// Ask the host to run this thread under x86's total store order in hardware.
///
/// Per thread, and true only if the kernel confirms the mode is now in effect.
/// Apple silicon has the mode. Asahi Linux lets a process ask for it; macOS
/// reserves it for Rosetta, except under the hypervisor companion, which offers
/// it through [`HV_TSO_SYSCTL`].
pub fn enter_total_store_order() -> bool {
    sys::enter_total_store_order()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asking_twice_gives_the_same_answer() {
        assert_eq!(enter_total_store_order(), enter_total_store_order());
    }
}
