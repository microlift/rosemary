//! Minimal bindings to Hypervisor.framework (arm64).

use core::ffi::c_void;

pub type HvReturn = i32;
pub type HvVcpu = u64;
pub type HvIpa = u64;
pub type HvVmConfig = *mut c_void;

pub const HV_SUCCESS: HvReturn = 0;

pub const HV_MEMORY_READ: u64 = 1 << 0;
pub const HV_MEMORY_WRITE: u64 = 1 << 1;
pub const HV_MEMORY_EXEC: u64 = 1 << 2;
pub const HV_MEMORY_RWX: u64 = HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC;

/// `hv_ipa_granule_t`.
pub const HV_IPA_GRANULE_16KB: u32 = 1;

/// `hv_exit_reason_t`.
pub const HV_EXIT_REASON_CANCELED: u32 = 0;
pub const HV_EXIT_REASON_EXCEPTION: u32 = 1;
pub const HV_EXIT_REASON_VTIMER_ACTIVATED: u32 = 2;

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct HvExitException {
    /// ESR_EL2 of the exit.
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct HvVcpuExit {
    pub reason: u32,
    pub exception: HvExitException,
}

/// `hv_reg_t`: X0-X30 are 0-30.
pub const HV_REG_PC: u32 = 31;
pub const HV_REG_FPCR: u32 = 32;
pub const HV_REG_FPSR: u32 = 33;
pub const HV_REG_CPSR: u32 = 34;

/// `hv_simd_fp_reg_t`: Q0-Q31 are 0-31.
pub const HV_SIMD_FP_REGS: u32 = 32;

/// `hv_sys_reg_t`.
pub mod sys {
    pub const ID_AA64MMFR0_EL1: u16 = 0xc038;
    pub const SCTLR_EL1: u16 = 0xc080;
    pub const ACTLR_EL1: u16 = 0xc081;
    pub const CPACR_EL1: u16 = 0xc082;
    pub const TTBR0_EL1: u16 = 0xc100;
    pub const TTBR1_EL1: u16 = 0xc101;
    pub const TCR_EL1: u16 = 0xc102;
    pub const SPSR_EL1: u16 = 0xc200;
    pub const ELR_EL1: u16 = 0xc201;
    pub const SP_EL0: u16 = 0xc208;
    pub const ESR_EL1: u16 = 0xc290;
    pub const FAR_EL1: u16 = 0xc300;
    pub const MAIR_EL1: u16 = 0xc510;
    pub const VBAR_EL1: u16 = 0xc600;
    pub const CNTKCTL_EL1: u16 = 0xc708;
    pub const TPIDR_EL0: u16 = 0xde82;
    pub const TPIDRRO_EL0: u16 = 0xde83;
    pub const SP_EL1: u16 = 0xe208;
}

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    pub fn hv_vm_config_create() -> HvVmConfig;
    pub fn hv_vm_config_get_max_ipa_size(bits: *mut u32) -> HvReturn;
    pub fn hv_vm_config_set_ipa_size(config: HvVmConfig, bits: u32) -> HvReturn;
    pub fn hv_vm_config_set_ipa_granule(config: HvVmConfig, granule: u32) -> HvReturn;
    pub fn hv_vm_create(config: HvVmConfig) -> HvReturn;
    pub fn hv_vm_get_max_vcpu_count(count: *mut u32) -> HvReturn;
    pub fn hv_vm_destroy() -> HvReturn;
    pub fn hv_vm_map(addr: *mut c_void, ipa: HvIpa, size: usize, flags: u64) -> HvReturn;
    pub fn hv_vm_unmap(ipa: HvIpa, size: usize) -> HvReturn;

    pub fn hv_vcpu_create(
        vcpu: *mut HvVcpu,
        exit: *mut *const HvVcpuExit,
        config: *mut c_void,
    ) -> HvReturn;
    pub fn hv_vcpu_destroy(vcpu: HvVcpu) -> HvReturn;
    pub fn hv_vcpu_run(vcpu: HvVcpu) -> HvReturn;
    pub fn hv_vcpus_exit(vcpus: *const HvVcpu, count: u32) -> HvReturn;
    pub fn hv_vcpu_get_reg(vcpu: HvVcpu, reg: u32, value: *mut u64) -> HvReturn;
    pub fn hv_vcpu_set_reg(vcpu: HvVcpu, reg: u32, value: u64) -> HvReturn;
    pub fn hv_vcpu_get_sys_reg(vcpu: HvVcpu, reg: u16, value: *mut u64) -> HvReturn;
    pub fn hv_vcpu_set_sys_reg(vcpu: HvVcpu, reg: u16, value: u64) -> HvReturn;
    pub fn hv_vcpu_set_vtimer_offset(vcpu: HvVcpu, offset: u64) -> HvReturn;
    pub fn hv_vcpu_get_simd_fp_reg(vcpu: HvVcpu, reg: u32, value: *mut [u8; 16]) -> HvReturn;
}

// `hv_vcpu_set_simd_fp_reg` takes its vector by value, in q0, which Rust's
// stable FFI cannot pass; this loads it from memory and tail-calls.
core::arch::global_asm!(
    ".section __TEXT,__text,regular,pure_instructions",
    ".p2align 2",
    ".globl _rosemary_hv_set_simd_fp_reg",
    "_rosemary_hv_set_simd_fp_reg:",
    "ldr q0, [x2]",
    "b _hv_vcpu_set_simd_fp_reg",
);

unsafe extern "C" {
    #[link_name = "rosemary_hv_set_simd_fp_reg"]
    pub fn hv_vcpu_set_simd_fp_reg(vcpu: HvVcpu, reg: u32, value: *const [u8; 16]) -> HvReturn;
}

unsafe extern "C" {
    fn os_release(object: *mut c_void);
}

/// A failed Hypervisor.framework call, naming the call.
#[derive(Copy, Clone, Debug)]
pub struct HvError {
    pub call: &'static str,
    pub code: HvReturn,
}

impl core::fmt::Display for HvError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} failed: {:#x}", self.call, self.code as u32)
    }
}

impl std::error::Error for HvError {}

pub fn check(call: &'static str, code: HvReturn) -> Result<(), HvError> {
    if code == HV_SUCCESS {
        Ok(())
    } else {
        Err(HvError { call, code })
    }
}

/// Owns an `hv_vm_config_t`.
pub struct VmConfig(HvVmConfig);

impl VmConfig {
    pub fn new() -> Self {
        // SAFETY: plain constructor; the result is released in `Drop`.
        VmConfig(unsafe { hv_vm_config_create() })
    }

    pub fn raw(&self) -> HvVmConfig {
        self.0
    }
}

impl Default for VmConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VmConfig {
    fn drop(&mut self) {
        // SAFETY: `hv_vm_config_create` returned an owned os_object.
        unsafe { os_release(self.0) }
    }
}
