//! One guest thread's vCPU, which it gives back to the pool while it waits.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use crate::arm::{self, MAIR_NORMAL_WB, cntkctl, cpacr, sctlr, tcr};
use crate::hvf::{self, HV_REG_CPSR, HV_SIMD_FP_REGS, HvError, HvVcpu, HvVcpuExit, sys};
use crate::pool::Seat;
use crate::space::KERNEL_BASE;

/// What every vCPU of the VM starts from.
#[derive(Clone, Copy)]
pub struct Setup {
    pub ttbr0: u64,
    pub ttbr1: u64,
    pub timebase_offset: u64,
    pub tso: bool,
}

/// `HV_REG_X0` through `HV_REG_CPSR`.
const REGS: usize = HV_REG_CPSR as usize + 1;
/// The system registers that are the thread's own; [`Hw::configure`] sets the rest.
const THREAD_SYS: [u16; 8] = [
    sys::SP_EL0,
    sys::ELR_EL1,
    sys::SPSR_EL1,
    sys::ESR_EL1,
    sys::FAR_EL1,
    sys::TPIDR_EL0,
    sys::TPIDRRO_EL0,
    sys::ACTLR_EL1,
];

/// A thread's registers while it has no vCPU. `None` is what a new vCPU starts with.
struct Saved {
    regs: [Option<u64>; REGS],
    simd: [Option<u128>; HV_SIMD_FP_REGS as usize],
    sys: [Option<u64>; THREAD_SYS.len()],
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            regs: [None; REGS],
            simd: [None; HV_SIMD_FP_REGS as usize],
            sys: [None; THREAD_SYS.len()],
        }
    }
}

fn thread_sys(reg: u16) -> Option<usize> {
    THREAD_SYS.iter().position(|&r| r == reg)
}

/// A guest thread's vCPU, created on its own host thread when it runs and
/// destroyed by [`Vcpu::detach`]. Registers read and written meanwhile are
/// the saved ones; anything else creates a vCPU first.
pub struct Vcpu {
    hw: Cell<Option<Hw>>,
    saved: RefCell<Saved>,
    seat: Arc<Seat>,
    setup: Setup,
}

impl Vcpu {
    /// A thread with no vCPU yet; it gets one when it first runs.
    pub fn new(setup: Setup) -> Self {
        Vcpu {
            hw: Cell::new(None),
            saved: RefCell::default(),
            seat: Seat::new(),
            setup,
        }
    }

    pub fn seat(&self) -> &Arc<Seat> {
        &self.seat
    }

    pub fn is_attached(&self) -> bool {
        self.hw.get().is_some()
    }

    /// Wait for a free vCPU, create it and load the thread's registers.
    pub fn attach(&self) -> Result<(), HvError> {
        if self.is_attached() {
            return Ok(());
        }
        let timer = crate::stats::start();
        crate::pool::acquire(&self.seat);
        let hw = match Hw::new() {
            Ok(hw) => hw,
            Err(e) => {
                crate::pool::release();
                return Err(e);
            }
        };
        let loaded = hw.configure(&self.setup).and_then(|()| {
            let saved = self.saved.borrow();
            for (r, value) in saved.regs.iter().enumerate() {
                if let Some(value) = value {
                    hw.try_set_reg(r as u32, *value)?;
                }
            }
            for (r, value) in saved.simd.iter().enumerate() {
                if let Some(value) = value {
                    hw.try_set_simd(r as u32, *value)?;
                }
            }
            for (i, value) in saved.sys.iter().enumerate() {
                if let Some(value) = value {
                    hw.try_set_sys(THREAD_SYS[i], *value)?;
                }
            }
            Ok(())
        });
        if let Err(e) = loaded {
            hw.destroy();
            crate::pool::release();
            return Err(e);
        }
        self.hw.set(Some(hw));
        self.seat.set_vcpu(Some(hw.id));
        crate::stats::event(crate::stats::Event::VcpuAttach, timer);
        Ok(())
    }

    /// Save the thread's registers and give its vCPU back.
    pub fn detach(&self) {
        let Some(hw) = self.hw.get() else {
            return;
        };
        let timer = crate::stats::start();
        *self.saved.borrow_mut() = Saved {
            regs: core::array::from_fn(|r| Some(hw.reg(r as u32))),
            simd: core::array::from_fn(|r| Some(hw.simd(r as u32))),
            sys: THREAD_SYS.map(|reg| Some(hw.sys(reg))),
        };
        self.seat.set_vcpu(None);
        self.hw.set(None);
        hw.destroy();
        crate::pool::release();
        crate::stats::event(crate::stats::Event::VcpuDetach, timer);
    }

    /// The vCPU, created if the thread has none.
    fn hw(&self) -> Hw {
        if let Some(hw) = self.hw.get() {
            return hw;
        }
        self.attach().expect("create a vCPU");
        self.hw.get().unwrap()
    }

    /// A general register; X0-X30 are 0-30.
    pub fn reg(&self, reg: u32) -> u64 {
        match self.hw.get() {
            Some(hw) => hw.reg(reg),
            None => match self.saved.borrow().regs[reg as usize] {
                Some(value) => value,
                None => self.hw().reg(reg),
            },
        }
    }

    pub fn set_reg(&self, reg: u32, value: u64) {
        match self.hw.get() {
            Some(hw) => hw.try_set_reg(reg, value).expect("vcpu register write"),
            None => self.saved.borrow_mut().regs[reg as usize] = Some(value),
        }
    }

    pub fn sys(&self, reg: u16) -> u64 {
        if self.hw.get().is_none()
            && let Some(value) = thread_sys(reg).and_then(|i| self.saved.borrow().sys[i])
        {
            return value;
        }
        self.hw().sys(reg)
    }

    /// Set a system register. ACTLR_EL1 needs a vCPU to say whether it
    /// takes the value, so it creates one.
    pub fn try_set_sys(&self, reg: u16, value: u64) -> Result<(), HvError> {
        if self.hw.get().is_none()
            && reg != sys::ACTLR_EL1
            && let Some(i) = thread_sys(reg)
        {
            self.saved.borrow_mut().sys[i] = Some(value);
            return Ok(());
        }
        self.hw().try_set_sys(reg, value)
    }

    pub fn set_sys(&self, reg: u16, value: u64) {
        self.try_set_sys(reg, value)
            .expect("vcpu system register write");
    }

    /// SIMD/FP register Qn, `n` in `0..HV_SIMD_FP_REGS`.
    pub fn simd(&self, reg: u32) -> u128 {
        match self.hw.get() {
            Some(hw) => hw.simd(reg),
            None => match self.saved.borrow().simd[reg as usize] {
                Some(value) => value,
                None => self.hw().simd(reg),
            },
        }
    }

    pub fn set_simd(&self, reg: u32, value: u128) {
        match self.hw.get() {
            Some(hw) => hw
                .try_set_simd(reg, value)
                .expect("vcpu SIMD register write"),
            None => self.saved.borrow_mut().simd[reg as usize] = Some(value),
        }
    }

    pub fn run(&self) -> Result<HvVcpuExit, HvError> {
        self.attach()?;
        self.hw.get().unwrap().run()
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        if let Some(hw) = self.hw.take() {
            self.seat.set_vcpu(None);
            hw.destroy();
            crate::pool::release();
        }
    }
}

/// A live Hypervisor.framework vCPU, usable only on the thread that created it.
#[derive(Clone, Copy)]
struct Hw {
    id: HvVcpu,
    exit: *const HvVcpuExit,
}

impl Hw {
    fn new() -> Result<Self, HvError> {
        let mut id = 0;
        let mut exit = core::ptr::null();
        // SAFETY: out-pointers are valid; a null config means defaults.
        hvf::check("hv_vcpu_create", unsafe {
            hvf::hv_vcpu_create(&mut id, &mut exit, core::ptr::null_mut())
        })?;
        Ok(Hw { id, exit })
    }

    fn destroy(self) {
        // SAFETY: called on the owning thread; the vCPU is not running.
        unsafe { hvf::hv_vcpu_destroy(self.id) };
    }

    fn reg(&self, reg: u32) -> u64 {
        let mut v = 0;
        // SAFETY: valid out-pointer; called on the owning thread.
        hvf::check("hv_vcpu_get_reg", unsafe {
            hvf::hv_vcpu_get_reg(self.id, reg, &mut v)
        })
        .expect("vcpu register read");
        v
    }

    fn try_set_reg(&self, reg: u32, value: u64) -> Result<(), HvError> {
        // SAFETY: called on the owning thread.
        hvf::check("hv_vcpu_set_reg", unsafe {
            hvf::hv_vcpu_set_reg(self.id, reg, value)
        })
    }

    fn sys(&self, reg: u16) -> u64 {
        let mut v = 0;
        // SAFETY: valid out-pointer; called on the owning thread.
        hvf::check("hv_vcpu_get_sys_reg", unsafe {
            hvf::hv_vcpu_get_sys_reg(self.id, reg, &mut v)
        })
        .expect("vcpu system register read");
        v
    }

    fn try_set_sys(&self, reg: u16, value: u64) -> Result<(), HvError> {
        // SAFETY: called on the owning thread.
        hvf::check("hv_vcpu_set_sys_reg", unsafe {
            hvf::hv_vcpu_set_sys_reg(self.id, reg, value)
        })
    }

    fn set_sys(&self, reg: u16, value: u64) {
        self.try_set_sys(reg, value)
            .expect("vcpu system register write");
    }

    fn simd(&self, reg: u32) -> u128 {
        let mut v = [0u8; 16];
        // SAFETY: valid out-pointer to 16 bytes; called on the owning thread.
        hvf::check("hv_vcpu_get_simd_fp_reg", unsafe {
            hvf::hv_vcpu_get_simd_fp_reg(self.id, reg, &mut v)
        })
        .expect("vcpu SIMD register read");
        u128::from_le_bytes(v)
    }

    fn try_set_simd(&self, reg: u32, value: u128) -> Result<(), HvError> {
        let v = value.to_le_bytes();
        // SAFETY: valid pointer to 16 bytes; called on the owning thread.
        hvf::check("hv_vcpu_set_simd_fp_reg", unsafe {
            hvf::hv_vcpu_set_simd_fp_reg(self.id, reg, &v)
        })
    }

    fn run(&self) -> Result<HvVcpuExit, HvError> {
        // SAFETY: called on the owning thread.
        hvf::check("hv_vcpu_run", unsafe { hvf::hv_vcpu_run(self.id) })?;
        // SAFETY: the exit record lives as long as the vCPU and is only
        // written while `hv_vcpu_run` executes.
        Ok(unsafe { *self.exit })
    }

    /// Program EL1 as a minimal kernel would: MMU on at the chosen granule over
    /// the space's tables, vectors at [`KERNEL_BASE`], FP and timers usable from EL0.
    fn configure(&self, setup: &Setup) -> Result<(), HvError> {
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
        self.set_sys(sys::TTBR0_EL1, setup.ttbr0);
        self.set_sys(sys::TTBR1_EL1, setup.ttbr1);
        self.set_sys(sys::VBAR_EL1, KERNEL_BASE);
        self.set_sys(sys::CPACR_EL1, cpacr::FPEN_ALL);
        self.set_sys(sys::CNTKCTL_EL1, cntkctl::EL0PCTEN | cntkctl::EL0VCTEN);
        self.set_sys(sys::SCTLR_EL1, sctlr);
        // Guest CNTVCT_EL0 is mach_absolute_time() minus this offset, and user
        // space adds the commpage's offset back, so the guest's clock is the host's.
        // SAFETY: called on the owning thread.
        hvf::check("hv_vcpu_set_vtimer_offset", unsafe {
            hvf::hv_vcpu_set_vtimer_offset(self.id, setup.timebase_offset)
        })?;
        if setup.tso {
            self.try_set_sys(sys::ACTLR_EL1, arm::ACTLR_ENTSO)?;
        }
        Ok(())
    }
}
