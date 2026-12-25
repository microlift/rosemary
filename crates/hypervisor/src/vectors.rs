//! The only code that runs at EL1: an exception vector table, and the paths
//! that exchange a thread's registers with its [`Frame`](crate::frame::Frame)
//! around each exit to the host.
//!
//! An exception from guest code stores the registers and exits with
//! `hvc #`[`VECTOR_LOWER_SYNC`]; the host resumes at the next instruction,
//! [`resume_offset`]. EL1 broadcasts the TLB invalidations the frame asks for
//! there, so they take no VM entry of their own. Any other vector exits at
//! once and is fatal.
//!
//! The host may stop a vCPU anywhere in here. Before the exit, it has to let
//! the vCPU run on. After it the frame holds everything and no code here changes
//! the registers in it, so the path can start over.

use crate::frame;

/// `hvc` immediate for a synchronous exception from lower-EL AArch64 code.
pub const VECTOR_LOWER_SYNC: u16 = 8;
/// `hvc` immediate once the invalidation the frame asked for is done, if it
/// asked to exit then.
pub const INVALIDATED: u16 = 16;

core::arch::global_asm!(
    ".section __TEXT,__text,regular,pure_instructions",
    // x0 and x1 last: they are scratch on both sides of this.
    ".macro rosemary_hv_gprs op",
    "\\op x28, x29, [sp, #224]",
    "\\op x26, x27, [sp, #208]",
    "\\op x24, x25, [sp, #192]",
    "\\op x22, x23, [sp, #176]",
    "\\op x20, x21, [sp, #160]",
    "\\op x18, x19, [sp, #144]",
    "\\op x16, x17, [sp, #128]",
    "\\op x14, x15, [sp, #112]",
    "\\op x12, x13, [sp, #96]",
    "\\op x10, x11, [sp, #80]",
    "\\op x8, x9, [sp, #64]",
    "\\op x6, x7, [sp, #48]",
    "\\op x4, x5, [sp, #32]",
    "\\op x2, x3, [sp, #16]",
    "\\op x0, x1, [sp, #0]",
    ".endm",
    ".macro rosemary_hv_simd op",
    "\\op q0, q1, [sp, #{q} + 0]",
    "\\op q2, q3, [sp, #{q} + 32]",
    "\\op q4, q5, [sp, #{q} + 64]",
    "\\op q6, q7, [sp, #{q} + 96]",
    "\\op q8, q9, [sp, #{q} + 128]",
    "\\op q10, q11, [sp, #{q} + 160]",
    "\\op q12, q13, [sp, #{q} + 192]",
    "\\op q14, q15, [sp, #{q} + 224]",
    "\\op q16, q17, [sp, #{q} + 256]",
    "\\op q18, q19, [sp, #{q} + 288]",
    "\\op q20, q21, [sp, #{q} + 320]",
    "\\op q22, q23, [sp, #{q} + 352]",
    "\\op q24, q25, [sp, #{q} + 384]",
    "\\op q26, q27, [sp, #{q} + 416]",
    "\\op q28, q29, [sp, #{q} + 448]",
    "\\op q30, q31, [sp, #{q} + 480]",
    ".endm",
    ".p2align 11",
    ".globl _rosemary_hv_vectors",
    "_rosemary_hv_vectors:",
    ".irp vec, 0, 1, 2, 3, 4, 5, 6, 7",
    ".p2align 7",
    "hvc #\\vec",
    "b .",
    ".endr",
    ".p2align 7",
    "b 1f",
    ".irp vec, 9, 10, 11, 12, 13, 14, 15",
    ".p2align 7",
    "hvc #\\vec",
    "b .",
    ".endr",
    ".p2align 7",
    "1:",
    "rosemary_hv_gprs stp",
    "mrs x0, sp_el0",
    "stp x30, x0, [sp, #{lr}]",
    "mrs x0, elr_el1",
    "mrs x1, spsr_el1",
    "stp x0, x1, [sp, #{pc}]",
    "mrs x0, esr_el1",
    "mrs x1, far_el1",
    "stp x0, x1, [sp, #{esr}]",
    "mrs x0, fpsr",
    "mrs x1, fpcr",
    "stp x0, x1, [sp, #{fpsr}]",
    "mrs x0, tpidr_el0",
    "str x0, [sp, #{tpidr}]",
    "rosemary_hv_simd stp",
    "hvc #{lower_sync}",
    ".globl _rosemary_hv_resume",
    "_rosemary_hv_resume:",
    "ldr x0, [sp, #{invalidate}]",
    "cbz x0, 6f",
    // The host's page table writes come before any invalidation.
    "dsb ishst",
    "tbnz x0, #63, 3f",
    "add x1, sp, #{pages}",
    "2:",
    "ldr x2, [x1], #8",
    "tlbi vaae1is, x2",
    "subs x0, x0, #1",
    "b.ne 2b",
    "b 4f",
    "3:",
    "tlbi vmalle1is",
    "4:",
    "dsb ish",
    "isb",
    "ldr x1, [sp, #{shared}]",
    "mov x0, #-1",
    // Stopped between these two, the vCPU must run on: starting over would
    // count the invalidation as finished twice.
    "staddl x0, [x1]",
    "str xzr, [sp, #{invalidate}]",
    "ldr x0, [sp, #{exit_after}]",
    "cbz x0, 5f",
    "hvc #{invalidated}",
    // As `Kernel::settle_tlb` waits when this thread owes nothing, which
    // could not wait before this thread's own were done.
    "5:",
    "ldar x0, [x1]",
    "cbz x0, 6f",
    "yield",
    "b 5b",
    "6:",
    "rosemary_hv_simd ldp",
    "ldp x0, x1, [sp, #{fpsr}]",
    "msr fpsr, x0",
    "msr fpcr, x1",
    "ldp x0, x1, [sp, #{tpidr}]",
    "msr tpidr_el0, x0",
    "msr tpidrro_el0, x1",
    "ldp x0, x1, [sp, #{pc}]",
    "msr elr_el1, x0",
    "msr spsr_el1, x1",
    "ldp x30, x0, [sp, #{lr}]",
    "msr sp_el0, x0",
    "rosemary_hv_gprs ldp",
    "eret",
    ".globl _rosemary_hv_vectors_end",
    "_rosemary_hv_vectors_end:",
    lr = const frame::LR,
    pc = const frame::PC,
    esr = const frame::ESR,
    fpsr = const frame::FPSR,
    tpidr = const frame::TPIDR,
    q = const frame::Q,
    invalidate = const frame::INVALIDATE,
    exit_after = const frame::EXIT_AFTER,
    shared = const frame::SHARED,
    pages = const frame::PAGES,
    lower_sync = const VECTOR_LOWER_SYNC,
    invalidated = const INVALIDATED,
);

unsafe extern "C" {
    static rosemary_hv_vectors: u8;
    static rosemary_hv_resume: u8;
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

/// Where in the vector page the host resumes a thread whose registers are
/// all in its frame.
pub fn resume_offset() -> u64 {
    // SAFETY: both symbols are in the block assembled above.
    unsafe { (&raw const rosemary_hv_resume).offset_from(&raw const rosemary_hv_vectors) as u64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(offset: u64) -> u32 {
        let at = offset as usize;
        u32::from_le_bytes(code()[at..at + 4].try_into().unwrap())
    }

    fn hvc(imm: u16) -> u32 {
        0xd400_0002 | (u32::from(imm) << 5)
    }

    #[test]
    fn the_host_resumes_right_after_the_exit() {
        assert_eq!(word(resume_offset() - 4), hvc(VECTOR_LOWER_SYNC));
        const ERET: u32 = 0xd69f_03e0;
        assert_eq!(word(code().len() as u64 - 4), ERET);
    }

    #[test]
    fn fits_the_page_it_is_mapped_in_with_every_vector_in_its_slot() {
        assert!(code().len() as u64 <= crate::arm::kernel_half::PAGE_SIZE);
        const VECTOR_SIZE: u64 = 0x80;
        for vector in (0..16).filter(|&v| v != VECTOR_LOWER_SYNC) {
            assert_eq!(word(u64::from(vector) * VECTOR_SIZE), hvc(vector));
        }
    }
}
