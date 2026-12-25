//! One guest thread's vCPU, which it gives back to the pool while it waits.

use std::cell::Cell;
use std::sync::Arc;

use crate::arm::{self, MAIR_NORMAL_WB, cntkctl, cpacr, ec, esr_class, esr_iss, sctlr, spsr, tcr};
use crate::frame::OwnFrame;
use crate::hvf::{
    self, HV_REG_CPSR, HV_REG_FPCR, HV_REG_FPSR, HV_REG_PC, HvError, HvVcpu, HvVcpuExit, sys,
};
use crate::pool::Seat;
use crate::space::KERNEL_BASE;
use crate::vectors;

/// What every vCPU of the VM starts from.
#[derive(Clone, Copy)]
pub struct Setup {
    pub ttbr0: u64,
    pub ttbr1: u64,
    pub timebase_offset: u64,
    pub tso: bool,
}

/// Why guest code stopped running.
pub enum Exit {
    /// It took an exception: its registers, ESR and FAR are the thread's.
    Exception,
    /// Another thread asked for the exit, or a timer fired.
    Interrupted,
    /// Nothing the guest can do causes it.
    Unexpected(String),
}

/// A guest thread's vCPU, created on its own host thread when it runs and
/// destroyed by [`Vcpu::detach`]. The thread's registers live in its
/// [`Frame`](crate::frame::Frame), with or without a vCPU: EL1 loads them on
/// the way to guest code and stores them on the way out.
pub struct Vcpu {
    hw: Cell<Option<Hw>>,
    frame: OwnFrame,
    /// Whether the vCPU stopped where the thread resumes, right after the
    /// vector's exit, and needs no PC.
    at_resume: Cell<bool>,
    /// ACTLR_EL1 while it has no vCPU; `None` is what a new one starts with.
    actlr: Cell<Option<u64>>,
    seat: Arc<Seat>,
    setup: Setup,
}

impl Vcpu {
    /// A thread with no vCPU yet; it gets one when it first runs.
    pub fn new(setup: Setup, frame: OwnFrame) -> Self {
        Vcpu {
            hw: Cell::new(None),
            frame,
            at_resume: Cell::new(false),
            actlr: Cell::new(None),
            seat: Seat::new(),
            setup,
        }
    }

    pub fn seat(&self) -> &Arc<Seat> {
        &self.seat
    }

    /// The thread's registers, while it is out of guest code.
    pub fn frame(&self) -> &OwnFrame {
        &self.frame
    }

    pub fn is_attached(&self) -> bool {
        self.hw.get().is_some()
    }

    /// Wait for a free vCPU and create it.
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
        let ready = hw.configure(&self.setup).and_then(|()| {
            hw.try_set_sys(sys::SP_EL1, self.frame.va())?;
            match self.actlr.get() {
                Some(actlr) => hw.try_set_sys(sys::ACTLR_EL1, actlr),
                None => Ok(()),
            }
        });
        if let Err(e) = ready {
            hw.destroy();
            crate::pool::release();
            return Err(e);
        }
        self.hw.set(Some(hw));
        self.at_resume.set(false);
        self.seat.set_vcpu(Some(hw.id));
        crate::stats::event(crate::stats::Event::VcpuAttach, timer);
        Ok(())
    }

    /// Give the thread's vCPU back.
    pub fn detach(&self) {
        let Some(hw) = self.hw.get() else {
            return;
        };
        let timer = crate::stats::start();
        self.actlr.set(Some(hw.sys(sys::ACTLR_EL1)));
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

    /// Where the thread keeps general register `reg`; X0-X30 are 0-30.
    fn reg_cell(&self, reg: u32) -> &Cell<u64> {
        match reg {
            HV_REG_FPSR => &self.frame.fpsr,
            HV_REG_FPCR => &self.frame.fpcr,
            x => &self.frame.x[x as usize],
        }
    }

    pub fn reg(&self, reg: u32) -> u64 {
        self.reg_cell(reg).get()
    }

    pub fn set_reg(&self, reg: u32, value: u64) {
        self.reg_cell(reg).set(value);
    }

    /// Where the thread keeps a system register EL1 loads and stores for it.
    fn sys_cell(&self, reg: u16) -> Option<&Cell<u64>> {
        Some(match reg {
            sys::SP_EL0 => &self.frame.sp,
            sys::ELR_EL1 => &self.frame.pc,
            sys::SPSR_EL1 => &self.frame.cpsr,
            sys::ESR_EL1 => &self.frame.esr,
            sys::FAR_EL1 => &self.frame.far,
            sys::TPIDR_EL0 => &self.frame.tpidr,
            sys::TPIDRRO_EL0 => &self.frame.tpidrro,
            _ => return None,
        })
    }

    pub fn sys(&self, reg: u16) -> u64 {
        match self.sys_cell(reg) {
            Some(cell) => cell.get(),
            None => self.hw().sys(reg),
        }
    }

    /// Set a system register. One not in the frame needs a vCPU to say
    /// whether it takes the value, so this creates one.
    pub fn try_set_sys(&self, reg: u16, value: u64) -> Result<(), HvError> {
        match self.sys_cell(reg) {
            Some(cell) => {
                cell.set(value);
                Ok(())
            }
            None => self.hw().try_set_sys(reg, value),
        }
    }

    pub fn set_sys(&self, reg: u16, value: u64) {
        self.try_set_sys(reg, value)
            .expect("vcpu system register write");
    }

    /// SIMD/FP register Qn, `n` in `0..HV_SIMD_FP_REGS`.
    pub fn simd(&self, reg: u32) -> u128 {
        self.frame.q[reg as usize].get()
    }

    pub fn set_simd(&self, reg: u32, value: u128) {
        self.frame.q[reg as usize].set(value);
    }

    /// Run guest code from the registers in the frame until it stops, once
    /// EL1 has done the invalidation the frame owes.
    pub fn run(&self) -> Result<Exit, HvError> {
        self.attach()?;
        let hw = self.hw.get().unwrap();
        self.resume(&hw)?;
        loop {
            let exit = hw.run()?;
            if !interrupted(&exit) {
                return Ok(match exception_vector(&exit) {
                    Some(vectors::VECTOR_LOWER_SYNC) => {
                        self.at_resume.set(true);
                        Exit::Exception
                    }
                    Some(vector) => {
                        // The vector stored nothing.
                        self.save(&hw, hw.sys(sys::ELR_EL1), hw.sys(sys::SPSR_EL1));
                        self.frame.esr.set(hw.sys(sys::ESR_EL1));
                        self.frame.far.set(hw.sys(sys::FAR_EL1));
                        Exit::Unexpected(describe_vector(vector))
                    }
                    None => Exit::Unexpected(describe_exit(&exit, &hw)),
                });
            }
            let (pc, cpsr) = (hw.reg(HV_REG_PC), hw.reg(HV_REG_CPSR));
            if cpsr & spsr::MODE_MASK == spsr::MODE_EL0T {
                self.save(&hw, pc, cpsr);
                return Ok(Exit::Interrupted);
            }
            // On the way out, the exit that reports the exception is near.
            if pc < KERNEL_BASE + vectors::resume_offset() {
                continue;
            }
            // On the way in, other vCPUs may be waiting for the invalidation.
            if self.frame.owes() {
                self.frame.set_exit_after(true);
                if let Err(why) = self.finish_invalidation(&hw) {
                    return Ok(Exit::Unexpected(why));
                }
            }
            return Ok(Exit::Interrupted);
        }
    }

    /// Broadcast the invalidation the frame owes, and wait for it, running no
    /// guest code. After a failure the frame may still owe it.
    pub fn invalidate(&self) -> Result<(), String> {
        self.attach().map_err(|e| e.to_string())?;
        let hw = self.hw.get().unwrap();
        self.resume(&hw).map_err(|e| e.to_string())?;
        self.finish_invalidation(&hw)
    }

    /// Point the vCPU at EL1's way back to guest code.
    fn resume(&self, hw: &Hw) -> Result<(), HvError> {
        if !self.at_resume.replace(false) {
            hw.try_set_reg(HV_REG_PC, KERNEL_BASE + vectors::resume_offset())?;
            hw.try_set_reg(HV_REG_CPSR, spsr::MODE_EL1H | spsr::DAIF)?;
        }
        Ok(())
    }

    /// Let EL1 run on to the exit after the invalidation.
    fn finish_invalidation(&self, hw: &Hw) -> Result<(), String> {
        // An exit another thread asked for lands wherever it lands.
        let exit = loop {
            let exit = hw.run().map_err(|e| e.to_string())?;
            if !interrupted(&exit) {
                break exit;
            }
        };
        self.frame.set_exit_after(false);
        if exception_vector(&exit) != Some(vectors::INVALIDATED) {
            return Err(format!("TLB invalidation: {}", describe_exit(&exit, hw)));
        }
        Ok(())
    }

    /// Store the registers of a thread stopped at `pc` without going
    /// through the vector that would have.
    fn save(&self, hw: &Hw, pc: u64, cpsr: u64) {
        for (r, x) in self.frame.x.iter().enumerate() {
            x.set(hw.reg(r as u32));
        }
        for (r, q) in self.frame.q.iter().enumerate() {
            q.set(hw.simd(r as u32));
        }
        self.frame.sp.set(hw.sys(sys::SP_EL0));
        self.frame.pc.set(pc);
        self.frame.cpsr.set(cpsr);
        self.frame.fpsr.set(hw.reg(HV_REG_FPSR));
        self.frame.fpcr.set(hw.reg(HV_REG_FPCR));
        self.frame.tpidr.set(hw.sys(sys::TPIDR_EL0));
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

/// Whether an exit came of a request or a timer and not of what ran.
fn interrupted(exit: &HvVcpuExit) -> bool {
    matches!(
        exit.reason,
        hvf::HV_EXIT_REASON_CANCELED | hvf::HV_EXIT_REASON_VTIMER_ACTIVATED
    )
}

/// The `hvc` immediate EL1 exited with.
fn exception_vector(exit: &HvVcpuExit) -> Option<u16> {
    let esr = exit.exception.syndrome;
    (exit.reason == hvf::HV_EXIT_REASON_EXCEPTION && esr_class(esr) == ec::HVC64)
        .then(|| (esr_iss(esr) & 0xffff) as u16)
}

fn describe_exit(exit: &HvVcpuExit, hw: &Hw) -> String {
    format!(
        "exit reason {} with ESR {:#x} at IPA {:#x}, PC {:#x}",
        exit.reason,
        exit.exception.syndrome,
        exit.exception.physical_address,
        hw.reg(HV_REG_PC)
    )
}

fn describe_vector(vector: u16) -> String {
    let from = [
        "EL1 with SP_EL0",
        "EL1 with SP_EL1",
        "EL0 AArch64",
        "EL0 AArch32",
    ];
    let kind = ["synchronous", "IRQ", "FIQ", "SError"][usize::from(vector % 4)];
    match from.get(usize::from(vector / 4)) {
        Some(from) => format!("{kind} exception from {from}"),
        None => format!("unexpected exit {vector} from EL1"),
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
        let t1sz = 64 - u64::from(arm::kernel_half::VA_BITS);
        let tcr = (t0sz << tcr::T0SZ_SHIFT)
            | tcr::IRGN0_WBWA
            | tcr::ORGN0_WBWA
            | tcr::SH0_INNER
            | granule.tg()
            | (t1sz << tcr::T1SZ_SHIFT)
            | tcr::IRGN1_WBWA
            | tcr::ORGN1_WBWA
            | tcr::SH1_INNER
            | tcr::TG1_16K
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
