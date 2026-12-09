//! The thin kernel: owns the VM, runs the guest at EL0 and services every
//! exception it takes.

use machish::memory::Prot;

use crate::arm::{self, ISS_WNR, ec, esr_class, esr_iss, spsr};
use crate::hvf::{self, HV_REG_CPSR, HV_REG_PC, HvError, sys};
use crate::phys::{PhysError, PhysMemory};
use crate::space::{Access, Backing, Fault, GuestSpace, KERNEL_BASE};
use crate::syscall;
use crate::vcpu::Vcpu;
use crate::vectors;

/// Guest RAM reserved up front; the host commits it lazily.
const POOL_SIZE: u64 = 8 << 30;
/// Where xnu puts the arm64 commpage, which libsystem reads without a syscall.
pub const COMMPAGE_BASE: u64 = 0x0000_000f_ffff_c000;
/// xnu's read-only commpage, a separate page of data dyld reads.
const COMMPAGE_RO_BASE: u64 = 0x0000_000f_ffff_4000;
const COMMPAGE_SIZE: u64 = 0x4000;
/// `_COMM_PAGE_TIMEBASE_OFFSET`: added to the counter to get mach_absolute_time().
const COMMPAGE_TIMEBASE_OFFSET: u64 = 0x88;
/// `_COMM_PAGE_USER_TIMEBASE`: which counter user space reads.
const COMMPAGE_USER_TIMEBASE: u64 = 0x90;
/// `USER_TIMEBASE_SPEC`: `isb; mrs CNTVCT_EL0`, which needs nothing Apple-specific.
const USER_TIMEBASE_SPEC: u8 = 1;
/// `USER_TIMEBASE_NOSPEC_APPLE`: Apple's ACNTVCT_EL0, which the hypervisor traps.
const USER_TIMEBASE_NOSPEC_APPLE: u8 = 3;
/// `_COMM_PAGE_APRR_SUPPORT`: whether user space may toggle JIT write
/// protection through Apple's SPRR registers, which the vCPU does not expose
/// to EL0. Reporting none leaves `MAP_JIT` memory read/write/execute.
const COMMPAGE_APRR_SUPPORT: u64 = 0x10c;
const APRR_SUPPORT_NONE: u8 = 0;

pub struct Options {
    pub tso: bool,
    pub trace_syscalls: bool,
}

#[derive(Debug)]
pub enum Stop {
    Exited(i32),
    Crashed(String),
}

#[derive(Debug)]
pub enum BootError {
    Hv(HvError),
    Phys(PhysError),
    Fault(Fault),
}

impl std::fmt::Display for BootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BootError::Hv(e) => e.fmt(f),
            BootError::Phys(e) => e.fmt(f),
            BootError::Fault(e) => write!(f, "{e:?}"),
        }
    }
}

impl From<HvError> for BootError {
    fn from(e: HvError) -> Self {
        BootError::Hv(e)
    }
}

impl From<PhysError> for BootError {
    fn from(e: PhysError) -> Self {
        BootError::Phys(e)
    }
}

impl From<Fault> for BootError {
    fn from(e: Fault) -> Self {
        BootError::Fault(e)
    }
}

pub struct Kernel {
    pub space: GuestSpace,
    pub vcpu: Vcpu,
    pub options: Options,
    /// Base of the mapped shared cache, once dyld has mapped it.
    pub shared_region: Option<u64>,
}

impl Kernel {
    /// Create the VM. Only one may exist per process.
    pub fn boot(options: Options) -> Result<Self, BootError> {
        let config = hvf::VmConfig::new();
        let mut max_ipa = 0;
        // SAFETY: valid out-pointer.
        hvf::check("hv_vm_config_get_max_ipa_size", unsafe {
            hvf::hv_vm_config_get_max_ipa_size(&mut max_ipa)
        })?;
        // SAFETY: `config` is a live config object.
        hvf::check("hv_vm_config_set_ipa_size", unsafe {
            hvf::hv_vm_config_set_ipa_size(config.raw(), max_ipa)
        })?;
        // SAFETY: as above.
        hvf::check("hv_vm_config_set_ipa_granule", unsafe {
            hvf::hv_vm_config_set_ipa_granule(config.raw(), hvf::HV_IPA_GRANULE_16KB)
        })?;
        // SAFETY: as above.
        hvf::check("hv_vm_create", unsafe { hvf::hv_vm_create(config.raw()) })?;

        let mut space = GuestSpace::new(PhysMemory::new(POOL_SIZE)?)?;
        space.map_kernel_text(KERNEL_BASE, vectors::code())?;
        let timebase_offset = map_commpage(&mut space)?;
        let vcpu = Vcpu::new()?;
        vcpu.configure(&space, timebase_offset, options.tso)?;
        Ok(Kernel {
            space,
            vcpu,
            options,
            shared_region: None,
        })
    }

    /// Set up the first return to EL0 at `pc` with stack `sp`.
    pub fn enter_user(&mut self, pc: u64, sp: u64) {
        for r in 0..31 {
            self.vcpu.set_reg(r, 0);
        }
        self.vcpu.set_sys(sys::SP_EL0, sp);
        self.vcpu.set_sys(sys::ELR_EL1, pc);
        self.vcpu.set_sys(sys::SPSR_EL1, spsr::MODE_EL0T);
        self.space.take_tlb_dirty();
        self.resume(true);
    }

    /// Return to EL0 through the vector page, flushing the TLB if needed.
    fn resume(&mut self, flush: bool) {
        let offset = if flush || self.space.take_tlb_dirty() {
            vectors::RETURN_FLUSH_OFFSET
        } else {
            vectors::RETURN_OFFSET
        };
        self.vcpu.set_reg(HV_REG_PC, KERNEL_BASE + offset);
        self.vcpu.set_reg(HV_REG_CPSR, spsr::MODE_EL1H | spsr::DAIF);
    }

    pub fn run(&mut self) -> Stop {
        loop {
            let exit = match self.vcpu.run() {
                Ok(e) => e,
                Err(e) => return Stop::Crashed(e.to_string()),
            };
            match exit.reason {
                hvf::HV_EXIT_REASON_EXCEPTION => {}
                hvf::HV_EXIT_REASON_CANCELED | hvf::HV_EXIT_REASON_VTIMER_ACTIVATED => continue,
                other => return Stop::Crashed(format!("unexpected exit reason {other}")),
            }
            let esr2 = exit.exception.syndrome;
            if esr_class(esr2) != ec::HVC64 {
                return Stop::Crashed(format!(
                    "EL2 exit with ESR {esr2:#x} at IPA {:#x}, PC {:#x}",
                    exit.exception.physical_address,
                    self.vcpu.reg(HV_REG_PC)
                ));
            }
            let vector = (esr_iss(esr2) & 0xffff) as u16;
            if vector != vectors::VECTOR_LOWER_SYNC {
                return Stop::Crashed(format!(
                    "{}\n{}",
                    describe_vector(vector),
                    self.describe_state()
                ));
            }
            if let Some(stop) = self.user_sync() {
                return stop;
            }
            self.resume(false);
        }
    }

    /// Service a synchronous exception from EL0.
    fn user_sync(&mut self) -> Option<Stop> {
        let esr = self.vcpu.sys(sys::ESR_EL1);
        match esr_class(esr) {
            ec::SVC64 => syscall::dispatch(self),
            class @ (ec::DABT_LOWER | ec::IABT_LOWER) => {
                // Top byte ignore leaves the tag in FAR; translation never sees it.
                let far = self.vcpu.sys(sys::FAR_EL1) & 0x00ff_ffff_ffff_ffff;
                let access = if class == ec::IABT_LOWER {
                    Access::Execute
                } else if esr_iss(esr) & ISS_WNR != 0 {
                    Access::Write
                } else {
                    Access::Read
                };
                match self.space.touch(far, access) {
                    Ok(_) => None,
                    Err(fault) => Some(Stop::Crashed(format!(
                        "guest {access:?} fault: {fault:?} (ESR {esr:#x})\n{}",
                        self.describe_state()
                    ))),
                }
            }
            class => Some(Stop::Crashed(format!(
                "unhandled EL0 exception class {class:#x} (ESR {esr:#x})\n{}",
                self.describe_state()
            ))),
        }
    }

    pub fn describe_state(&self) -> String {
        let mut s = format!(
            "  pc  {:#018x}  sp  {:#018x}  far {:#018x}\n",
            self.vcpu.sys(sys::ELR_EL1),
            self.vcpu.sys(sys::SP_EL0),
            self.vcpu.sys(sys::FAR_EL1)
        );
        for r in 0..31 {
            s += &format!("  x{r:<2} {:#018x}", self.vcpu.reg(r));
            if r % 4 == 3 {
                s.push('\n');
            }
        }
        s
    }

    /// Set the syscall result registers and xnu's carry-flag error convention.
    pub fn set_syscall_result(&mut self, result: Result<(u64, u64), i32>) {
        let mut spsr = self.vcpu.sys(sys::SPSR_EL1);
        match result {
            Ok((x0, x1)) => {
                self.vcpu.set_reg(0, x0);
                self.vcpu.set_reg(1, x1);
                spsr &= !spsr::C;
            }
            Err(errno) => {
                self.vcpu.set_reg(0, errno as u64);
                spsr |= spsr::C;
            }
        }
        self.vcpu.set_sys(sys::SPSR_EL1, spsr);
    }
}

fn describe_vector(vector: u16) -> String {
    let from = [
        "EL1 with SP_EL0",
        "EL1 with SP_EL1",
        "EL0 AArch64",
        "EL0 AArch32",
    ][usize::from(vector / 4)];
    let kind = ["synchronous", "IRQ", "FIQ", "SError"][usize::from(vector % 4)];
    format!("{kind} exception from {from}")
}

/// Give the guest the host's commpage, read-only, at its usual address, and
/// return the timebase offset the guest's counter must be biased by.
///
/// FIXME (ACCURACY): a snapshot. Hypervisor.framework refuses to map the
/// kernel-owned page itself, so fields the kernel updates later (the
/// gettimeofday base, memory pressure, CPU state) stay as they were at boot.
fn map_commpage(space: &mut GuestSpace) -> Result<u64, BootError> {
    // SAFETY: the commpage is mapped readable in every macOS process.
    let mut page =
        unsafe { core::slice::from_raw_parts(COMMPAGE_BASE as *const u8, COMMPAGE_SIZE as usize) }
            .to_vec();
    let timebase = &mut page[COMMPAGE_USER_TIMEBASE as usize];
    if *timebase == USER_TIMEBASE_NOSPEC_APPLE {
        *timebase = USER_TIMEBASE_SPEC;
    }
    page[COMMPAGE_APRR_SUPPORT as usize] = APRR_SUPPORT_NONE;
    let at = COMMPAGE_TIMEBASE_OFFSET as usize;
    let offset = u64::from_le_bytes(page[at..at + 8].try_into().unwrap());
    space.insert(COMMPAGE_BASE, COMMPAGE_SIZE, Prot::RO, Backing::Anon);
    space.copy_out(COMMPAGE_BASE, &page, Access::Load)?;
    // SAFETY: as above.
    let ro = unsafe {
        core::slice::from_raw_parts(COMMPAGE_RO_BASE as *const u8, COMMPAGE_SIZE as usize)
    };
    space.insert(COMMPAGE_RO_BASE, COMMPAGE_SIZE, Prot::RO, Backing::Anon);
    space.copy_out(COMMPAGE_RO_BASE, ro, Access::Load)?;
    Ok(offset)
}

/// Whether the vCPU accepted the TSO bit; reported by the CLI.
pub fn tso_enabled(kernel: &Kernel) -> bool {
    kernel.vcpu.sys(sys::ACTLR_EL1) & arm::ACTLR_ENTSO != 0
}
