//! The thin kernel: owns the VM, runs the guest at EL0 and services every
//! exception it takes.

use std::sync::{Arc, Mutex, MutexGuard};

use machish::memory::Prot;

use crate::arm::{self, ISS_CM, ISS_WNR, ec, esr_class, esr_iss, spsr};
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
pub const COMMPAGE_RO_BASE: u64 = 0x0000_000f_ffff_4000;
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
    /// The process exited.
    Exited(i32),
    /// Only the calling guest thread ended.
    ThreadExited,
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

/// What libpthread told `bsdthread_register` about its thread layout.
#[derive(Clone, Copy, Default)]
pub struct PthreadLayout {
    /// `thread_start`, where every `bsdthread_create` thread begins.
    pub thread_start: u64,
    /// `start_wqthread`, where every workqueue thread begins.
    pub wq_thread: u64,
    /// `sizeof(struct pthread_s)`, which the kernel reserves for workqueue threads.
    pub pthread_size: u32,
    /// Offset of the TSD slots within a `pthread_t`.
    pub tsd_offset: u32,
    /// Offset within the TSD of the slot that holds the thread's port.
    pub mach_thread_self_offset: u32,
}

/// State every guest thread shares: one per VM.
pub struct Process {
    space: Mutex<GuestSpace>,
    pub options: Options,
    /// Base of the mapped shared cache, once dyld has mapped it.
    pub shared_region: Mutex<Option<u64>>,
    pub pthread: Mutex<PthreadLayout>,
    pub workq: crate::workq::Workqueue,
    /// The host kqueue standing in for the workqueue kqueue, once used.
    pub workq_kqueue: Mutex<Option<Arc<crate::kevent::WorkqKqueue>>>,
    pub workloops: crate::workloop::Workloops,
    timebase_offset: u64,
    /// Syscalls guest threads are in, when `ROSEMARY_HV_STACKS` is set.
    pub pending: crate::stacks::Table,
    /// Planted `ROSEMARY_HV_PROBE`s.
    pub probes: crate::stacks::Probes,
    /// Guest threads alive, each one `Kernel`.
    pub threads: std::sync::atomic::AtomicUsize,
    pub signals: crate::signal::Actions,
}

impl Process {
    pub fn space(&self) -> MutexGuard<'_, GuestSpace> {
        // A thread that panicked holding the lock has already ended the process.
        self.space.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One guest thread: a vCPU, run by the host thread that created it.
pub struct Kernel {
    pub process: Arc<Process>,
    pub vcpu: Vcpu,
    /// The space's TLB generation when this vCPU last flushed.
    tlb_generation: u64,
    /// Whether this is the thread exec started, whose stack the kernel made.
    pub is_main: bool,
    /// Set for a workqueue thread.
    pub workq: Option<crate::workq::WorkqThread>,
    pub signals: crate::signal::ThreadSignals,
}

impl Kernel {
    /// Create the VM and its first thread. Only one VM may exist per process.
    pub fn boot(options: Options) -> Result<Self, BootError> {
        // Before the pool or any thread exists, so they land above the zone.
        crate::vm::reserve_guest_zone();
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
        let process = Arc::new(Process {
            space: Mutex::new(space),
            options,
            shared_region: Mutex::new(None),
            pthread: Mutex::new(PthreadLayout::default()),
            workq: crate::workq::Workqueue::default(),
            workq_kqueue: Mutex::new(None),
            workloops: Default::default(),
            timebase_offset,
            pending: Default::default(),
            probes: Default::default(),
            threads: Default::default(),
            signals: Default::default(),
        });
        crate::stacks::start(&process);
        let mut main = Self::new_thread(process)?;
        main.is_main = true;
        Ok(main)
    }

    /// Create a vCPU for another guest thread. Hypervisor.framework binds a
    /// vCPU to its creating thread, so call this on the host thread that will run it.
    pub fn new_thread(process: Arc<Process>) -> Result<Self, HvError> {
        let vcpu = Vcpu::new()?;
        vcpu.configure(
            &process.space(),
            process.timebase_offset,
            process.options.tso,
        )?;
        process
            .threads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Kernel {
            process,
            vcpu,
            tlb_generation: 0,
            is_main: false,
            workq: None,
            signals: Default::default(),
        })
    }

    pub fn space(&self) -> MutexGuard<'_, GuestSpace> {
        self.process.space()
    }

    pub fn options(&self) -> &Options {
        &self.process.options
    }

    /// Set up the first return to EL0 at `pc` with stack `sp` and `args` in x0 onward.
    pub fn enter_user(&mut self, pc: u64, sp: u64, args: &[u64]) {
        for r in 0..31 {
            self.vcpu
                .set_reg(r, args.get(r as usize).copied().unwrap_or(0));
        }
        self.vcpu.set_sys(sys::SP_EL0, sp);
        self.vcpu.set_sys(sys::ELR_EL1, pc);
        self.vcpu.set_sys(sys::SPSR_EL1, spsr::MODE_EL0T);
        self.resume(true);
    }

    /// Start this thread over at `pc` with stack `sp`, as exec leaves it:
    /// every register zero and the TLB flushed on the way back to EL0.
    pub fn restart_user(&mut self, pc: u64, sp: u64) {
        for r in 0..31 {
            self.vcpu.set_reg(r, 0);
        }
        self.vcpu.set_sys(sys::TPIDR_EL0, 0);
        self.vcpu.set_sys(sys::TPIDRRO_EL0, 0);
        self.vcpu.set_sys(sys::SP_EL0, sp);
        self.vcpu.set_sys(sys::ELR_EL1, pc);
        self.vcpu.set_sys(sys::SPSR_EL1, spsr::MODE_EL0T);
        // No generation matches, so the next resume flushes.
        self.tlb_generation = u64::MAX;
    }

    /// Return to EL0 through the vector page, flushing the TLB if any vCPU
    /// changed a live translation since this one last flushed.
    fn resume(&mut self, flush: bool) {
        let generation = self.space().tlb_generation();
        let stale = generation != self.tlb_generation;
        self.tlb_generation = generation;
        let offset = if flush || stale {
            vectors::RETURN_FLUSH_OFFSET
        } else {
            vectors::RETURN_OFFSET
        };
        self.vcpu.set_reg(HV_REG_PC, KERNEL_BASE + offset);
        self.vcpu.set_reg(HV_REG_CPSR, spsr::MODE_EL1H | spsr::DAIF);
    }

    /// Invalidate every vCPU's TLB and wait for it, for a vCPU that will
    /// never resume and so never flushes on its way back to EL0.
    pub fn flush_tlb_now(&mut self) -> Result<(), String> {
        self.vcpu
            .set_reg(HV_REG_PC, KERNEL_BASE + vectors::FLUSH_OFFSET);
        self.vcpu.set_reg(HV_REG_CPSR, spsr::MODE_EL1H | spsr::DAIF);
        let exit = self.vcpu.run().map_err(|e| e.to_string())?;
        let esr2 = exit.exception.syndrome;
        if exit.reason != hvf::HV_EXIT_REASON_EXCEPTION
            || esr_class(esr2) != ec::HVC64
            || (esr_iss(esr2) & 0xffff) as u16 != vectors::FLUSHED
        {
            return Err(format!("TLB flush stub exited with ESR {esr2:#x}"));
        }
        Ok(())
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
                } else if esr_iss(esr) & (ISS_WNR | ISS_CM) == ISS_WNR {
                    Access::Write
                } else {
                    Access::Read
                };
                // Bound first: the space lock must be released before
                // describing a fault, which takes it again.
                let mut touched = self.space().touch(far, access);
                if let Err(Fault::Unmapped(va)) = touched
                    && crate::vm::adopt(self, va)
                {
                    touched = self.space().touch(far, access);
                }
                let Err(fault) = touched else {
                    return None;
                };
                // Above the zone, only a host mapping the companion could
                // not adopt was there: its limit, not the guest's bug.
                let host = if far >= crate::space::GUEST_ZONE_END {
                    let host = crate::phys::describe_host_region(far);
                    eprintln!("[hv] guest {access:?} fault at {far:#x} on host memory: {host}");
                    format!("\n  host: {host}")
                } else {
                    String::new()
                };
                match fault {
                    _ if crate::signal::raise_fault(self, fault, far, esr) => None,
                    fault => Some(Stop::Crashed(format!(
                        "guest {access:?} fault: {fault:?} (ESR {esr:#x}){host}\n{}",
                        self.describe_state()
                    ))),
                }
            }
            ec::BRK64 if crate::stacks::hit_probe(self, esr_iss(esr) & 0xffff) => None,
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
        for (name, va) in [
            ("pc", self.vcpu.sys(sys::ELR_EL1)),
            ("lr", self.vcpu.reg(30)),
        ] {
            if let Some(symbol) = self.shared_cache_symbol(va) {
                s += &format!("\n  {name} is {symbol}");
            }
        }
        // The innermost and outermost frames, which say where a deep
        // recursion is and what started it.
        const SHOWN: usize = 24;
        let frames = self.frame_returns();
        s += &format!("\n  frames ({}):", frames.len());
        for (i, &ret) in frames.iter().enumerate() {
            if i == SHOWN && frames.len() > 2 * SHOWN {
                s += "\n    ...";
            }
            if i >= SHOWN && i + SHOWN < frames.len() {
                continue;
            }
            let symbol = self.shared_cache_symbol(ret).unwrap_or_default();
            s += &format!("\n    {ret:#018x} {symbol}");
        }
        s
    }

    /// The guest's link register and frame chain, symbolized, one per line.
    pub fn guest_backtrace(&self) -> String {
        let lr = self.vcpu.reg(30);
        std::iter::once(lr)
            .chain(self.frame_returns())
            .map(|ret| {
                let symbol = self.shared_cache_symbol(ret).unwrap_or_default();
                format!("\n    {ret:#018x} {symbol}")
            })
            .collect()
    }

    /// Return addresses along the guest's frame-pointer chain.
    fn frame_returns(&self) -> Vec<u64> {
        frame_chain(&mut self.space(), self.vcpu.reg(29))
    }

    fn shared_cache_symbol(&self, va: u64) -> Option<String> {
        shared_cache_symbol(&self.process, va)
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

impl Drop for Kernel {
    fn drop(&mut self) {
        self.process
            .threads
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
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

/// Name the shared cache function containing guest address `va`, from
/// the host's copy of the same cache.
pub fn shared_cache_symbol(process: &Process, va: u64) -> Option<String> {
    unsafe extern "C" {
        fn _dyld_get_shared_cache_range(length: *mut usize) -> *const u8;
    }
    let guest_base = (*process.shared_region.lock().unwrap())?;
    let mut length = 0;
    // SAFETY: valid out-pointer; returns the host's mapped cache.
    let host_base = unsafe { _dyld_get_shared_cache_range(&mut length) } as u64;
    let offset = va.checked_sub(guest_base)?;
    if host_base == 0 || offset >= length as u64 {
        return None;
    }
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: dladdr only reads the host's loaded image list.
    if unsafe { libc::dladdr((host_base + offset) as *const _, &mut info) } == 0
        || info.dli_sname.is_null()
    {
        return None;
    }
    // SAFETY: dladdr returned NUL-terminated names.
    let (symbol, image) = unsafe {
        (
            std::ffi::CStr::from_ptr(info.dli_sname).to_string_lossy(),
            std::ffi::CStr::from_ptr(info.dli_fname).to_string_lossy(),
        )
    };
    let image = image.rsplit('/').next().unwrap_or_default().to_owned();
    Some(format!(
        "{image}`{symbol}+{:#x}",
        host_base + offset - info.dli_saddr as u64
    ))
}

/// Return addresses along a guest frame-pointer chain starting at `fp`.
pub fn frame_chain(space: &mut GuestSpace, mut fp: u64) -> Vec<u64> {
    const MAX_FRAMES: usize = 1 << 16;
    let mut out = Vec::new();
    while fp != 0 && fp.is_multiple_of(16) && out.len() < MAX_FRAMES {
        let (Ok(next), Ok(ret)) = (space.read_u64(fp), space.read_u64(fp + 8)) else {
            break;
        };
        out.push(ret);
        if next <= fp {
            break;
        }
        fp = next;
    }
    out
}
