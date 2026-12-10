//! AArch64 architectural constants the kernel programs into the vCPU.

/// 4 KiB translation granule: the guest's page size, independent of the host's 16 KiB.
pub const PAGE_SIZE: u64 = 0x1000;
pub const PAGE_SHIFT: u32 = 12;
/// The page size user space is told it has (`hw.pagesize`, the commpage), the host's.
/// Code rounds its own ranges to it, so whatever the kernel places for user space
/// must be aligned and sized in these units, or a rounded range reaches a hole.
pub const USER_PAGE_SIZE: u64 = 0x4000;
/// Entries per translation table at a 4 KiB granule.
pub const TABLE_ENTRIES: usize = 512;
/// Virtual address bits for each of TTBR0 and TTBR1.
pub const VA_BITS: u32 = 48;

pub mod pte {
    pub const VALID: u64 = 1 << 0;
    /// At levels 0-2 a table descriptor; at level 3 a page descriptor.
    pub const TABLE_OR_PAGE: u64 = 1 << 1;
    pub const ATTR_NORMAL: u64 = 0 << 2;
    /// AP[2:1] = 0b00: EL1 read/write, EL0 none.
    pub const AP_EL1_RW: u64 = 0b00 << 6;
    /// AP[2:1] = 0b01: EL1 and EL0 read/write.
    pub const AP_RW: u64 = 0b01 << 6;
    /// AP[2:1] = 0b11: EL1 and EL0 read-only.
    pub const AP_RO: u64 = 0b11 << 6;
    pub const SH_INNER: u64 = 0b11 << 8;
    pub const AF: u64 = 1 << 10;
    pub const PXN: u64 = 1 << 53;
    pub const UXN: u64 = 1 << 54;
    pub const ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;
}

/// MAIR_EL1 attribute 0: normal memory, inner/outer write-back non-transient.
pub const MAIR_NORMAL_WB: u64 = 0xff;

pub mod tcr {
    pub const T0SZ_SHIFT: u32 = 0;
    pub const IRGN0_WBWA: u64 = 1 << 8;
    pub const ORGN0_WBWA: u64 = 1 << 10;
    pub const SH0_INNER: u64 = 0b11 << 12;
    pub const TG0_4K: u64 = 0b00 << 14;
    pub const T1SZ_SHIFT: u32 = 16;
    pub const IRGN1_WBWA: u64 = 1 << 24;
    pub const ORGN1_WBWA: u64 = 1 << 26;
    pub const SH1_INNER: u64 = 0b11 << 28;
    pub const TG1_4K: u64 = 0b10 << 30;
    pub const IPS_SHIFT: u32 = 32;
    /// Top byte ignored for EL0 addresses, as xnu configures user space.
    pub const TBI0: u64 = 1 << 37;
    /// ...but for data accesses only, so instruction addresses keep their PAC bits.
    pub const TBID0: u64 = 1 << 51;
}

pub mod sctlr {
    pub const M: u64 = 1 << 0;
    pub const C: u64 = 1 << 2;
    pub const SA: u64 = 1 << 3;
    pub const SA0: u64 = 1 << 4;
    pub const EOS: u64 = 1 << 11;
    pub const I: u64 = 1 << 12;
    /// EL0 may use `dc zva`, which libplatform's memset relies on.
    pub const DZE: u64 = 1 << 14;
    /// EL0 may read CTR_EL0.
    pub const UCT: u64 = 1 << 15;
    pub const NTWI: u64 = 1 << 16;
    pub const NTWE: u64 = 1 << 18;
    pub const TSCXT: u64 = 1 << 20;
    pub const EIS: u64 = 1 << 22;
    pub const SPAN: u64 = 1 << 23;
    /// EL0 may clean and invalidate caches by VA, which JITs need.
    pub const UCI: u64 = 1 << 26;
    pub const NTLSMD: u64 = 1 << 28;
    pub const LSMAOE: u64 = 1 << 29;
}

pub mod cpacr {
    /// FP/SIMD accessible at EL0 and EL1.
    pub const FPEN_ALL: u64 = 0b11 << 20;
}

pub mod cntkctl {
    pub const EL0PCTEN: u64 = 1 << 0;
    pub const EL0VCTEN: u64 = 1 << 1;
}

/// ACTLR_EL1.EnTSO on Apple cores, the one bit Hypervisor.framework lets through.
pub const ACTLR_ENTSO: u64 = 1 << 1;

pub mod spsr {
    pub const MODE_EL0T: u64 = 0b0000;
    pub const MODE_EL1H: u64 = 0b0101;
    pub const MODE_MASK: u64 = 0b1111;
    pub const DAIF: u64 = 0b1111 << 6;
    /// NZCV carry, which xnu uses as the syscall error flag.
    pub const C: u64 = 1 << 29;
    /// NZCV, the only PSTATE bits a signal context may set on return.
    pub const NZCV: u64 = 0b1111 << 28;
}

/// ESR_ELx exception classes.
pub mod ec {
    pub const UNKNOWN: u32 = 0x00;
    pub const SVC64: u32 = 0x15;
    pub const HVC64: u32 = 0x16;
    pub const SYS64: u32 = 0x18;
    pub const IABT_LOWER: u32 = 0x20;
    pub const IABT_CURRENT: u32 = 0x21;
    pub const PC_ALIGN: u32 = 0x22;
    pub const DABT_LOWER: u32 = 0x24;
    pub const DABT_CURRENT: u32 = 0x25;
    pub const SP_ALIGN: u32 = 0x26;
    pub const BRK64: u32 = 0x3c;
}

pub fn esr_class(esr: u64) -> u32 {
    ((esr >> 26) & 0x3f) as u32
}

pub fn esr_iss(esr: u64) -> u32 {
    (esr & 0x01ff_ffff) as u32
}

/// Data/instruction abort ISS: write-not-read.
pub const ISS_WNR: u32 = 1 << 6;
/// Data abort ISS: the fault came from a cache maintenance instruction,
/// which reports WnR set but needs only read permission.
pub const ISS_CM: u32 = 1 << 8;
