//! The only code that runs at EL1: an exception vector table that hands every
//! exception to the host with `hvc #<vector>`, and the return paths the host
//! resumes at.
//!
//! Keeping the kernel's logic on the host side is what makes this an
//! experiment and not a kernel; paths that prove hot (page faults, `ulock`)
//! move into EL1 code later.

/// Offset of `eret` within the vector page.
pub const RETURN_OFFSET: u64 = 0x800;
/// Offset of a TLB flush, broadcast to every vCPU, followed by `eret`.
pub const RETURN_FLUSH_OFFSET: u64 = 0x880;
/// `hvc` immediate for a synchronous exception from lower-EL AArch64 code.
pub const VECTOR_LOWER_SYNC: u16 = 8;
/// Offset of a broadcast TLB flush that reports completion with
/// `hvc #FLUSHED`, for a vCPU that will not return to EL0.
pub const FLUSH_OFFSET: u64 = 0x900;
pub const FLUSHED: u16 = 16;

core::arch::global_asm!(
    ".section __TEXT,__text,regular,pure_instructions",
    ".p2align 11",
    ".globl _rosemary_hv_vectors",
    "_rosemary_hv_vectors:",
    ".irp vec, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15",
    ".p2align 7",
    "hvc #\\vec",
    "b .",
    ".endr",
    ".p2align 7",
    "eret",
    ".p2align 7",
    "tlbi vmalle1is",
    "dsb ish",
    "isb",
    "eret",
    ".p2align 7",
    "tlbi vmalle1is",
    "dsb ish",
    "isb",
    "hvc #16",
    "b .",
    ".globl _rosemary_hv_vectors_end",
    "_rosemary_hv_vectors_end:",
);

unsafe extern "C" {
    static rosemary_hv_vectors: u8;
    static rosemary_hv_vectors_end: u8;
}

/// The assembled vector page contents.
pub fn code() -> &'static [u8] {
    // SAFETY: both symbols bound the block assembled above, in one section.
    unsafe {
        let start = &raw const rosemary_hv_vectors;
        let end = &raw const rosemary_hv_vectors_end;
        core::slice::from_raw_parts(start, end.offset_from(start) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_paths_sit_where_the_host_resumes() {
        let code = code();
        let word =
            |off: u64| u32::from_le_bytes(code[off as usize..off as usize + 4].try_into().unwrap());
        const ERET: u32 = 0xd69f_03e0;
        const HVC_8: u32 = 0xd400_0002 | (8 << 5);
        assert_eq!(word(RETURN_OFFSET), ERET);
        assert_eq!(word(RETURN_FLUSH_OFFSET + 12), ERET);
        assert_eq!(word(u64::from(VECTOR_LOWER_SYNC) * 0x80), HVC_8);
        const HVC_FLUSHED: u32 = 0xd400_0002 | ((FLUSHED as u32) << 5);
        assert_eq!(word(FLUSH_OFFSET + 12), HVC_FLUSHED);
    }
}
