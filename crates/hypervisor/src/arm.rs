//! AArch64 architectural constants the kernel programs into the vCPU.

/// The stage-1 translation granule: the guest's page size as the kernel
/// maps, protects and faults it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Granule {
    shift: u32,
    /// Virtual address bits TTBR0 translates.
    va_bits: u32,
    tg0: u64,
}

/// 4 KiB pages over a 48-bit space, four levels: x86-64's own protection
/// granularity, so the default.
pub const GRANULE_4K: Granule = Granule {
    shift: 12,
    va_bits: 48,
    tg0: tcr::TG0_4K,
};

/// 16 KiB pages over a 47-bit space, three levels: the host's own pages, with
/// a shorter table walk and four times the reach per TLB entry. For guests
/// that cope with 16 KiB protection, as on the host itself.
pub const GRANULE_16K: Granule = Granule {
    shift: 14,
    va_bits: 47,
    tg0: tcr::TG0_16K,
};

/// The largest page any granule has, for buffers sized before one is chosen.
pub const MAX_PAGE_SIZE: u64 = 0x4000;

#[static_init::dynamic]
static GRANULE: Granule = if std::env::var_os("ROSEMARY_HV_16K_PAGES").is_some_and(|v| v == "1") {
    GRANULE_16K
} else {
    GRANULE_4K
};

pub fn granule() -> Granule {
    *GRANULE
}

pub fn page_shift() -> u32 {
    GRANULE.shift
}

pub fn page_size() -> u64 {
    1 << GRANULE.shift
}

/// Entries per translation table, which is one page of 8-byte descriptors.
pub fn table_entries() -> usize {
    1 << (GRANULE.shift - 3)
}

pub fn va_bits() -> u32 {
    GRANULE.va_bits
}

impl Granule {
    pub fn tg(self) -> u64 {
        self.tg0
    }

    /// The VA shift each table level indexes by, from the first level the
    /// address size needs down to the leaf.
    pub fn level_shifts(self) -> impl Iterator<Item = u32> {
        let per_level = self.shift - 3;
        let levels = (self.va_bits - self.shift).div_ceil(per_level);
        (0..levels).rev().map(move |l| self.shift + l * per_level)
    }
}

/// The kernel half, whatever the guest's granule: 25 bits of 16 KiB pages,
/// which one table translates. Every exit goes through it, so walks stay short.
pub mod kernel_half {
    pub const VA_BITS: u32 = 25;
    pub const PAGE_SIZE: u64 = 0x4000;
    pub const ENTRIES: u64 = (1 << VA_BITS) / PAGE_SIZE;
    /// Lowest address TTBR1 translates.
    pub const BASE: u64 = u64::MAX << VA_BITS;
}

/// `tlbi` by VA takes VA[55:12] whatever the granule.
pub const TLBI_VA_SHIFT: u32 = 12;

/// The page size user space is told it has (`hw.pagesize`, the commpage), the host's.
/// Code rounds its own ranges to it, so whatever the kernel places for user space
/// must be aligned and sized in these units, or a rounded range reaches a hole.
pub const USER_PAGE_SIZE: u64 = 0x4000;

pub mod pte {
    pub const VALID: u64 = 1 << 0;
    /// At levels 0-2 a table descriptor; at level 3 a page descriptor.
    pub const TABLE_OR_PAGE: u64 = 1 << 1;
    pub const ATTR_NORMAL: u64 = 0 << 2;
    /// AP[2:1] = 0b00: EL1 read/write, EL0 none.
    pub const AP_EL1_RW: u64 = 0b00 << 6;
    /// AP[2:1] = 0b01: EL1 and EL0 read/write.
    pub const AP_RW: u64 = 0b01 << 6;
    /// AP[2:1] = 0b10: EL1 read-only, EL0 none.
    pub const AP_EL1_RO: u64 = 0b10 << 6;
    /// AP[2:1] = 0b11: EL1 and EL0 read-only.
    pub const AP_RO: u64 = 0b11 << 6;
    pub const SH_INNER: u64 = 0b11 << 8;
    pub const AF: u64 = 1 << 10;
    /// Not global: the TLB tags the translation with the ASID in TTBR0, so
    /// guest processes' translations of one address never meet.
    pub const NG: u64 = 1 << 11;
    pub const PXN: u64 = 1 << 53;
    pub const UXN: u64 = 1 << 54;
    pub const ADDR_MASK: u64 = 0x0000_ffff_ffff_f000;
    /// Software bit (the hardware ignores bits 55-58 of a page descriptor):
    /// the page is shared copy-on-write, so the leaf is read-only even where
    /// the mapping allows writes.
    pub const COW: u64 = 1 << 55;
    /// Software bit: the page may have been written since it was filled
    /// from its backing, so it no longer shows what a new mapping would.
    pub const WRITTEN: u64 = 1 << 56;
}

/// Where TTBR0_EL1 holds the ASID its translations are tagged with.
pub const TTBR_ASID_SHIFT: u32 = 48;
/// 8-bit ASIDs (TCR_EL1.AS clear), which every arm64 CPU has; 0 is unused.
pub const MAX_ASID: u16 = 255;

/// MAIR_EL1 attribute 0: normal memory, inner/outer write-back non-transient.
pub const MAIR_NORMAL_WB: u64 = 0xff;

pub mod tcr {
    pub const T0SZ_SHIFT: u32 = 0;
    pub const IRGN0_WBWA: u64 = 1 << 8;
    pub const ORGN0_WBWA: u64 = 1 << 10;
    pub const SH0_INNER: u64 = 0b11 << 12;
    pub const TG0_4K: u64 = 0b00 << 14;
    pub const TG0_16K: u64 = 0b10 << 14;
    pub const T1SZ_SHIFT: u32 = 16;
    pub const IRGN1_WBWA: u64 = 1 << 24;
    pub const ORGN1_WBWA: u64 = 1 << 26;
    pub const SH1_INNER: u64 = 0b11 << 28;
    pub const TG1_16K: u64 = 0b01 << 30;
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
pub const ISS_FSC_MASK: u32 = 0x3f;
pub const ISS_FSC_ALIGNMENT: u32 = 0x21;
pub const ISS_WNR: u32 = 1 << 6;
/// Data abort ISS: the fault came from a cache maintenance instruction,
/// which reports WnR set but needs only read permission.
pub const ISS_CM: u32 = 1 << 8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn granules_walk_from_the_first_level_their_address_size_needs() {
        let four: Vec<u32> = GRANULE_4K.level_shifts().collect();
        assert_eq!(four, [39, 30, 21, 12]);
        let sixteen: Vec<u32> = GRANULE_16K.level_shifts().collect();
        assert_eq!(sixteen, [36, 25, 14]);
    }
}
