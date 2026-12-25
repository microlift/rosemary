//! The guest's local descriptor table, which Wine fills with 32-bit code
//! segments to run 32-bit Windows programs.

use std::ffi::{c_int, c_void};

use machish::resolve::SyntheticDylib;

/// What `i386_set_ldt` fails with.
///
/// FIXME (ACCURACY): xnu installs the descriptors. The recompiler lifts only
/// 64-bit code, so a 32-bit segment could never be entered; the call is
/// refused the way a system policy refuses it, which callers such as Wine
/// already report and survive.
pub const SET_LDT_ERRNO: c_int = libc::EPERM;

/// `int i386_set_ldt(int start_sel, const union ldt_entry *descs, int num_sels)`.
extern "C" fn i386_set_ldt(_start_sel: c_int, _descs: *const c_void, _num_sels: c_int) -> c_int {
    darwin::errno::set(SET_LDT_ERRNO);
    -1
}

/// The definitions only lifted code gets: a native guest on an x86-64 host
/// reaches the host's own.
pub fn emulation_provider() -> SyntheticDylib {
    let mut lib = SyntheticDylib::new("<rosemary emulation>");
    // Imports name libSystem, which re-exports libsystem_kernel's definition.
    lib.flat(true)
        .define_fn("_i386_set_ldt", i386_set_ldt as *const ());
    super::fenv::provide(&mut lib);
    lib
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_set_ldt_with_eperm() {
        darwin::errno::set(0);
        assert_eq!(i386_set_ldt(0, std::ptr::null(), 1), -1);
        assert_eq!(darwin::errno::get(), libc::EPERM);
    }
}
