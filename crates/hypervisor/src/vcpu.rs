//! One vCPU, bound to the thread that created it.

use crate::arm::{self, MAIR_NORMAL_WB, cntkctl, cpacr, sctlr, tcr};
use crate::hvf::{self, HvError, HvVcpu, HvVcpuExit, sys};
use crate::space::{GuestSpace, KERNEL_BASE};

pub struct Vcpu {
    id: HvVcpu,
    exit: *const HvVcpuExit,
}

impl Vcpu {
    pub fn new() -> Result<Self, HvError> {
        let mut id = 0;
        let mut exit = core::ptr::null();
        // SAFETY: out-pointers are valid; a null config means defaults.
        hvf::check("hv_vcpu_create", unsafe {
            hvf::hv_vcpu_create(&mut id, &mut exit, core::ptr::null_mut())
        })?;
        Ok(Vcpu { id, exit })
    }

    /// The handle other threads name this vCPU by, as for [`hvf::hv_vcpus_exit`].
    pub fn id(&self) -> HvVcpu {
        self.id
    }

    /// A general register; X0-X30 are 0-30.
    pub fn reg(&self, reg: u32) -> u64 {
        let mut v = 0;
        // SAFETY: valid out-pointer; called on the owning thread.
        hvf::check("hv_vcpu_get_reg", unsafe {
            hvf::hv_vcpu_get_reg(self.id, reg, &mut v)
        })
        .expect("vcpu register read");
        v
    }

    pub fn set_reg(&self, reg: u32, value: u64) {
        // SAFETY: called on the owning thread.
        hvf::check("hv_vcpu_set_reg", unsafe {
            hvf::hv_vcpu_set_reg(self.id, reg, value)
        })
        .expect("vcpu register write");
    }

    pub fn sys(&self, reg: u16) -> u64 {
        let mut v = 0;
        // SAFETY: valid out-pointer; called on the owning thread.
        hvf::check("hv_vcpu_get_sys_reg", unsafe {
            hvf::hv_vcpu_get_sys_reg(self.id, reg, &mut v)
        })
        .expect("vcpu system register read");
        v
    }

    pub fn try_set_sys(&self, reg: u16, value: u64) -> Result<(), HvError> {
        // SAFETY: called on the owning thread.
        hvf::check("hv_vcpu_set_sys_reg", unsafe {
            hvf::hv_vcpu_set_sys_reg(self.id, reg, value)
        })
    }

    pub fn set_sys(&self, reg: u16, value: u64) {
        self.try_set_sys(reg, value)
            .expect("vcpu system register write");
    }

    /// SIMD/FP register Qn, `n` in `0..HV_SIMD_FP_REGS`.
    pub fn simd(&self, reg: u32) -> u128 {
        let mut v = [0u8; 16];
        // SAFETY: valid out-pointer to 16 bytes; called on the owning thread.
        hvf::check("hv_vcpu_get_simd_fp_reg", unsafe {
            hvf::hv_vcpu_get_simd_fp_reg(self.id, reg, &mut v)
        })
        .expect("vcpu SIMD register read");
        u128::from_le_bytes(v)
    }

    pub fn set_simd(&self, reg: u32, value: u128) {
        let v = value.to_le_bytes();
        // SAFETY: valid pointer to 16 bytes; called on the owning thread.
        hvf::check("hv_vcpu_set_simd_fp_reg", unsafe {
            hvf::hv_vcpu_set_simd_fp_reg(self.id, reg, &v)
        })
        .expect("vcpu SIMD register write");
    }

    pub fn run(&self) -> Result<HvVcpuExit, HvError> {
        // SAFETY: called on the owning thread.
        hvf::check("hv_vcpu_run", unsafe { hvf::hv_vcpu_run(self.id) })?;
        // SAFETY: the exit record lives as long as the vCPU and is only
        // written while `hv_vcpu_run` executes.
        Ok(unsafe { *self.exit })
    }

    /// Program EL1 as a minimal kernel would: MMU on at the chosen granule over
    /// `space`, vectors at [`KERNEL_BASE`], FP and timers usable from EL0.
    pub fn configure(
        &self,
        space: &GuestSpace,
        timebase_offset: u64,
        tso: bool,
    ) -> Result<(), HvError> {
        let pa_range = self.sys(sys::ID_AA64MMFR0_EL1) & 0xf;
        let granule = arm::granule();
        let t0sz = 64 - u64::from(arm::va_bits());
        let tcr = (t0sz << tcr::T0SZ_SHIFT)
            | tcr::IRGN0_WBWA
            | tcr::ORGN0_WBWA
            | tcr::SH0_INNER
            | granule.tg()
            | (t0sz << tcr::T1SZ_SHIFT)
            | tcr::IRGN1_WBWA
            | tcr::ORGN1_WBWA
            | tcr::SH1_INNER
            | (pa_range << tcr::IPS_SHIFT)
            | tcr::TBI0
            | tcr::TBID0;
        // FIXME (ACCURACY): pointer authentication is left disabled (EnIA,
        // EnIB, EnDA, EnDB clear), so arm64e code runs with PAC instructions
        // as no-ops. Signing the shared cache's authenticated pointers needs
        // the guest's keys, which only EL1 code can use.
        let sctlr = sctlr::M
            | sctlr::C
            | sctlr::SA
            | sctlr::SA0
            | sctlr::EOS
            | sctlr::I
            | sctlr::DZE
            | sctlr::UCT
            | sctlr::NTWI
            | sctlr::NTWE
            | sctlr::TSCXT
            | sctlr::EIS
            | sctlr::SPAN
            | sctlr::UCI
            | sctlr::NTLSMD
            | sctlr::LSMAOE;
        self.set_sys(sys::MAIR_EL1, MAIR_NORMAL_WB);
        self.set_sys(sys::TCR_EL1, tcr);
        self.set_sys(sys::TTBR0_EL1, space.ttbr0());
        self.set_sys(sys::TTBR1_EL1, space.ttbr1());
        self.set_sys(sys::VBAR_EL1, KERNEL_BASE);
        self.set_sys(sys::CPACR_EL1, cpacr::FPEN_ALL);
        self.set_sys(sys::CNTKCTL_EL1, cntkctl::EL0PCTEN | cntkctl::EL0VCTEN);
        self.set_sys(sys::SCTLR_EL1, sctlr);
        // Guest CNTVCT_EL0 is mach_absolute_time() minus this offset, and user
        // space adds the commpage's offset back, so the guest's clock is the host's.
        // SAFETY: called on the owning thread.
        hvf::check("hv_vcpu_set_vtimer_offset", unsafe {
            hvf::hv_vcpu_set_vtimer_offset(self.id, timebase_offset)
        })?;
        if tso {
            self.try_set_sys(sys::ACTLR_EL1, arm::ACTLR_ENTSO)?;
        }
        Ok(())
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        // SAFETY: called on the owning thread; the vCPU is not running.
        unsafe { hvf::hv_vcpu_destroy(self.id) };
    }
}
