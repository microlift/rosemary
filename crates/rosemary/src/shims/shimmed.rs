//! Addresses for the functions only this crate's shims implement.
//!
//! An import has to be bound to something before its shim is looked up. Elsewhere that
//! is the C library's own function, which the shim then stands in for; Windows' has no
//! such function by that name, or has one with another meaning.

use machish::resolve::SyntheticDylib;

const NAMES: [&str; 13] = [
    "_setjmp",
    "__setjmp",
    "_sigsetjmp",
    "_longjmp",
    "__longjmp",
    "_siglongjmp",
    "_lldiv",
    "_imaxdiv",
    "___divti3",
    "___modti3",
    "___udivti3",
    "___umodti3",
    "___udivmodti4",
];

/// `ud2`, so that reaching one without its shim is a fault with an address in here.
/// Each is its own function, because a pointer to one names it.
#[repr(align(16))]
#[derive(Clone, Copy)]
struct Trap(#[expect(dead_code, reason = "it is run, not read")] [u8; 2]);

static TRAPS: [Trap; NAMES.len()] = [Trap([0x0f, 0x0b]); NAMES.len()];

pub fn provider() -> SyntheticDylib {
    let mut lib = SyntheticDylib::new("<rosemary shims>");
    lib.flat(true);
    for (name, trap) in NAMES.iter().zip(&TRAPS) {
        lib.define_fn(name, (&raw const *trap).cast());
    }
    lib
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_one_has_a_shim() {
        for name in NAMES {
            assert!(crate::shims::is_shimmed(name), "{name}");
        }
    }
}
