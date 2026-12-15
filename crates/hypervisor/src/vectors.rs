//! The only code that runs at EL1: an exception vector table that hands every
//! exception to the host with `hvc #<vector>`, and the return paths the host
//! resumes at.
//!
//! Keeping the kernel's logic on the host side is what makes this an
//! experiment and not a kernel; paths that prove hot (page faults, `ulock`)
//! move into EL1 code later.

/// Offset of `eret` within the vector page.
pub const RETURN_OFFSET: u64 = 0x800;
/// `hvc` immediate for a synchronous exception from lower-EL AArch64 code.
pub const VECTOR_LOWER_SYNC: u16 = 8;
/// Offset of a TLB flush, broadcast to every vCPU, that reports completion
/// with `hvc #FLUSHED`.
pub const FLUSH_OFFSET: u64 = 0x900;
pub const FLUSHED: u16 = 16;
/// Start of the broadcast invalidation stub, whose TLBI instructions run
/// from x7 down to x0 so a short batch can enter partway through.
pub const INVALIDATE_OFFSET: u64 = 0x980;
pub const INVALIDATE_PAGES: usize = 8;
pub const INVALIDATED: u16 = 17;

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
    ".p2align 8",
    "tlbi vmalle1is",
    "dsb ish",
    "isb",
    "hvc #16",
    "b .",
    ".p2align 7",
    "tlbi vaae1is, x7",
    "tlbi vaae1is, x6",
    "tlbi vaae1is, x5",
    "tlbi vaae1is, x4",
    "tlbi vaae1is, x3",
    "tlbi vaae1is, x2",
    "tlbi vaae1is, x1",
    "tlbi vaae1is, x0",
    "dsb ish",
    "isb",
    "hvc #17",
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

/// Enter where the first of `pages` operands in x0 through x(pages-1)
/// is used. Each invalidation still applies to all ASIDs.
pub fn invalidate_offset(pages: usize) -> u64 {
    debug_assert!((1..=INVALIDATE_PAGES).contains(&pages));
    INVALIDATE_OFFSET + 4 * (INVALIDATE_PAGES - pages) as u64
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
        assert_eq!(word(u64::from(VECTOR_LOWER_SYNC) * 0x80), HVC_8);
        const HVC_FLUSHED: u32 = 0xd400_0002 | ((FLUSHED as u32) << 5);
        assert_eq!(word(FLUSH_OFFSET + 12), HVC_FLUSHED);
        const HVC_INVALIDATED: u32 = 0xd400_0002 | ((INVALIDATED as u32) << 5);
        let after_tlbis = INVALIDATE_OFFSET + 4 * (INVALIDATE_PAGES as u64 + 2);
        assert_eq!(word(after_tlbis), HVC_INVALIDATED);
        const TLBI_VAAE1IS_X0: u32 = 0xd508_8360;
        for pages in 1..=INVALIDATE_PAGES {
            assert_eq!(
                word(invalidate_offset(pages)),
                TLBI_VAAE1IS_X0 | (pages - 1) as u32
            );
        }
    }
}
