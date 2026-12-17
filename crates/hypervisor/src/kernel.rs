//! The thin kernel: owns the VM, runs the guest at EL0 and services every
//! exception it takes.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use machish::memory::Prot;

use crate::arm::{self, ISS_CM, ISS_WNR, ec, esr_class, esr_iss, spsr};
use crate::hvf::{self, HV_REG_CPSR, HV_REG_PC, HvError, sys};
use crate::phys::{PhysError, PhysMemory};
use crate::space::{Access, Backing, Fault, GuestSpace, Inherit, KERNEL_BASE};
use crate::syscall;
use crate::vcpu::{Setup, Vcpu};
use crate::vectors;

/// vCPUs broadcasting TLB invalidations right now. A vCPU returning to EL0
/// waits for them, since one may be for a change this vCPU made.
static INVALIDATING: AtomicUsize = AtomicUsize::new(0);

/// The most one wait counts toward a thread's typical wait.
const TYPICAL_WAIT_CAP: Duration = Duration::from_millis(8);
/// How many recent waits the typical wait roughly averages.
const TYPICAL_WAIT_WEIGHT: u32 = 4;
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
/// `_COMM_PAGE_APPROX_TIME`: `mach_approximate_time()`, kept by the kernel.
const COMMPAGE_APPROX_TIME: usize = 0xc0;
/// `_COMM_PAGE_NEWTIMEOFDAY_DATA`: `TimeStamp_tick`, then the seconds,
/// fraction, scale and ticks per second `gettimeofday` derives the time from.
/// User space falls back to the syscall once the tick is a second old.
const COMMPAGE_TIMEOFDAY: usize = 0x120;
const TIMEOFDAY_FIELDS: usize = 4;

#[derive(Clone, Copy)]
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

/// The shared cache as dyld mapped it: the slid base and the range its
/// mappings cover.
#[derive(Clone, Copy, Debug)]
pub struct SharedRegion {
    pub base: u64,
    pub start: u64,
    pub end: u64,
}

/// The image list dyld keeps for debuggers, as `task_set_dyld_info` records it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DyldImageInfo {
    pub addr: u64,
    pub size: u64,
}

/// One guest process: what all its threads share. Every guest process of
/// the VM is one of these, in the companion's one host process.
pub struct Process {
    space: Mutex<GuestSpace>,
    pub options: Options,
    pub pid: i32,
    /// The shared cache, once dyld has mapped it.
    pub shared_region: Mutex<Option<SharedRegion>>,
    pub pthread: Mutex<PthreadLayout>,
    pub workq: crate::workq::Workqueue,
    /// The host kqueue standing in for the workqueue kqueue, once used.
    pub workq_kqueue: Mutex<Option<Arc<crate::kevent::WorkqKqueue>>>,
    pub workloops: crate::workloop::Workloops,
    /// What each new vCPU is configured from.
    vcpu_setup: Setup,
    /// The host address of the guest's commpage copy.
    commpage: usize,
    /// Syscalls guest threads are in, when `ROSEMARY_HV_STACKS` is set.
    pub pending: crate::stacks::Table,
    /// Planted `ROSEMARY_HV_PROBE`s.
    pub probes: crate::stacks::Probes,
    /// Guest threads alive, each one `Kernel`.
    pub threads: std::sync::atomic::AtomicUsize,
    pub signals: crate::signal::Actions,
    pub(crate) pending_signals: crate::suspend::PendingSignals,
    /// Whether the space owes a TLB invalidation; see `GuestSpace::stale_flag`.
    stale_tlb: Arc<AtomicBool>,
    pub fds: Mutex<crate::fd::FdTable>,
    pub cwd: crate::process::Cwd,
    pub priority: crate::process::Priority,
    /// Parent, process group, session, children and exit.
    pub family: crate::process::Family,
    /// Set once the process exits: its threads run no more guest code.
    pub exiting: Arc<AtomicBool>,
    /// Set while a thread replaces the image, and so ends all others.
    pub execing: AtomicBool,
    /// What its executable's code signature says, for policies the
    /// companion answers in the host kernel's place.
    pub code_identity: Mutex<Option<crate::amfi::CodeIdentity>>,
    /// dyld's image list, once exec or dyld has named it.
    pub all_image_info: Mutex<DyldImageInfo>,
    /// The DOF dyld registered with the DTrace helper device.
    pub dtrace: crate::dtrace::Helpers,
    /// Its deferred reclamation ring, which libmalloc frees into.
    pub reclaim: crate::reclaim::Buffer,
    /// The host process standing in for this one, for all but the first.
    pub stub: Mutex<Option<crate::stub::Stub>>,
    /// How its stub sends its messages to host services, for a process that has one.
    pub relay: std::sync::OnceLock<crate::relay::Relay>,
}

impl Process {
    /// A process with `space` and none of the state threads build up.
    pub fn new(
        space: GuestSpace,
        options: Options,
        pid: i32,
        timebase_offset: u64,
        commpage: usize,
        fds: crate::fd::FdTable,
        family: crate::process::Family,
    ) -> Self {
        let vcpu_setup = Setup {
            ttbr0: space.ttbr0(),
            ttbr1: space.ttbr1(),
            timebase_offset,
            tso: options.tso,
        };
        Process {
            stale_tlb: space.stale_flag(),
            space: Mutex::new(space),
            options,
            pid,
            shared_region: Mutex::new(None),
            pthread: Mutex::new(PthreadLayout::default()),
            workq: crate::workq::Workqueue::default(),
            workq_kqueue: Mutex::new(None),
            workloops: Default::default(),
            vcpu_setup,
            commpage,
            pending: Default::default(),
            probes: Default::default(),
            threads: Default::default(),
            signals: Default::default(),
            pending_signals: Default::default(),
            fds: Mutex::new(fds),
            cwd: Default::default(),
            priority: Default::default(),
            family,
            exiting: Arc::default(),
            execing: AtomicBool::new(false),
            code_identity: Mutex::new(None),
            all_image_info: Mutex::default(),
            dtrace: Default::default(),
            reclaim: Default::default(),
            stub: Mutex::new(None),
            relay: std::sync::OnceLock::new(),
        }
    }

    /// What a new process's threads start their vCPUs from, as this one's
    /// do but over `space`.
    /// Record what the process now runs, after `program` was loaded as `image`.
    pub fn record_exec(&self, program: &crate::exec::Program, image: &crate::exec::Exec) {
        *self.code_identity.lock().unwrap() = program.code_identity();
        *self.all_image_info.lock().unwrap() = image.all_image_info;
        self.dtrace.clear();
        self.reclaim.clear();
    }

    pub fn timebase_offset(&self) -> u64 {
        self.vcpu_setup.timebase_offset
    }

    pub fn commpage(&self) -> usize {
        self.commpage
    }

    pub fn is_exiting(&self) -> bool {
        self.exiting.load(Ordering::SeqCst)
    }

    pub fn space(&self) -> MutexGuard<'_, GuestSpace> {
        // A thread that panicked holding the lock has already ended the process.
        self.space.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Bring the guest commpage's clocks up to the host's, which the host
    /// kernel keeps current. Without it, `mach_approximate_time()` stays at
    /// its boot value and every `gettimeofday` a second after boot traps.
    pub fn refresh_commpage_time(&self) {
        use std::sync::atomic::{AtomicU64, Ordering, fence};
        let word = |base: usize, offset: usize| {
            // SAFETY: both commpages are live, 8-byte aligned and never
            // unmapped; others update them only with whole-word stores.
            unsafe { &*((base + offset) as *const AtomicU64) }
        };
        let (host, guest) = (COMMPAGE_BASE as usize, self.commpage);
        let approx = word(host, COMMPAGE_APPROX_TIME).load(Ordering::Relaxed);
        word(guest, COMMPAGE_APPROX_TIME).store(approx, Ordering::Relaxed);

        let tick = word(host, COMMPAGE_TIMEOFDAY).load(Ordering::Acquire);
        if tick == 0 || tick == word(guest, COMMPAGE_TIMEOFDAY).load(Ordering::Relaxed) {
            return;
        }
        let fields: [u64; TIMEOFDAY_FIELDS] = core::array::from_fn(|i| {
            word(host, COMMPAGE_TIMEOFDAY + 8 * (i + 1)).load(Ordering::Relaxed)
        });
        fence(Ordering::Acquire);
        // The host changed it while we read; the next exit tries again.
        if word(host, COMMPAGE_TIMEOFDAY).load(Ordering::Relaxed) != tick {
            return;
        }
        // xnu's protocol: a zero tick tells readers the rest is changing.
        let guest_tick = word(guest, COMMPAGE_TIMEOFDAY);
        guest_tick.store(0, Ordering::Relaxed);
        fence(Ordering::Release);
        for (i, field) in fields.into_iter().enumerate() {
            word(guest, COMMPAGE_TIMEOFDAY + 8 * (i + 1)).store(field, Ordering::Relaxed);
        }
        guest_tick.store(tick, Ordering::Release);
    }
}

/// One guest thread: a vCPU, run by the host thread that created it.
pub struct Kernel {
    pub process: Arc<Process>,
    pub vcpu: Vcpu,
    /// Whether this is the thread exec started, whose stack the kernel made.
    pub is_main: bool,
    /// Set for a workqueue thread.
    pub workq: Option<crate::workq::WorkqThread>,
    pub signals: crate::signal::ThreadSignals,
    /// How other threads suspend this one and read its registers.
    pub(crate) control: Arc<crate::suspend::Control>,
    /// How long this thread's waits have lately lasted, to decide whether
    /// one is worth giving its vCPU up for.
    typical_wait: Duration,
    /// The process working directory this host thread was last pointed at.
    pub(crate) cwd_generation: u64,
    /// Whether the thread put itself in the background band
    /// (`PRIO_DARWIN_THREAD`), and whether its host thread is in it now.
    pub(crate) thread_background: bool,
    pub(crate) host_background: bool,
}

impl Kernel {
    /// Create the VM and its first process's first thread, which owns
    /// `fds`. Only one VM may exist per host process.
    pub fn boot(options: Options, fds: crate::fd::FdTable) -> Result<Self, BootError> {
        // Before the pool or any thread exists, so they land above the zone.
        crate::vm::reserve_guest_zone();
        crate::suspend::install_interrupt_signal();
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
        let (timebase_offset, commpage) = map_commpage(&mut space)?;
        let process = Arc::new(Process::new(
            space,
            options,
            // SAFETY: no arguments.
            unsafe { libc::getpid() },
            timebase_offset,
            commpage,
            fds,
            crate::process::Family::initial(),
        ));
        crate::process::register(&process);
        crate::stacks::start();
        crate::stats::start_reporter();
        let mut main = Self::new_thread(process);
        main.is_main = true;
        Ok(main)
    }

    /// Another guest thread. Hypervisor.framework binds a vCPU to the thread
    /// that creates it, so call this on the host thread that will run it.
    pub fn new_thread(process: Arc<Process>) -> Self {
        let vcpu = Vcpu::new(process.vcpu_setup);
        process
            .threads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let control = crate::suspend::Control::register(&vcpu, &process);
        // Made on the host thread that runs the guest thread.
        let mut thread = Kernel {
            process,
            vcpu,
            is_main: false,
            workq: None,
            signals: Default::default(),
            control,
            // Until it has waited, assume a thread mostly sleeps.
            typical_wait: crate::pool::LONG_WAIT,
            cwd_generation: 0,
            thread_background: false,
            host_background: false,
        };
        crate::process::apply_priority(&mut thread);
        thread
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
        self.space().invalidate_all();
    }

    /// Return to EL0 through the vector page, which ERETs to ELR_EL1.
    fn resume(&mut self) {
        self.vcpu
            .set_reg(HV_REG_PC, KERNEL_BASE + vectors::RETURN_OFFSET);
        self.vcpu.set_reg(HV_REG_CPSR, spsr::MODE_EL1H | spsr::DAIF);
    }

    /// Wait until no vCPU can translate through a mapping the guest has
    /// changed, just before this one runs guest code.
    fn settle_tlb(&mut self) {
        if self.process.stale_tlb.load(Ordering::Acquire)
            && let Err(why) = self.invalidate_stale_tlb()
        {
            // Nothing safe is left to run: the guest could reach freed pages.
            panic!("{why}");
        }
        // Another vCPU may be broadcasting a change this thread made or saw.
        while INVALIDATING.load(Ordering::Acquire) != 0 {
            std::hint::spin_loop();
        }
    }

    /// Run `wait`, which may block for long, giving this thread's vCPU back
    /// first if other threads need one.
    pub fn wait<R>(&mut self, wait: impl FnOnce(&mut Self) -> R) -> R {
        if crate::pool::release_for_wait(self.typical_wait) {
            self.vcpu.detach();
        }
        let seat = self.vcpu.seat().clone();
        let was_waiting = seat.set_waiting(true);
        let started = Instant::now();
        let result = wait(self);
        // Capped, so one long sleep sways only the next few waits.
        let took = started.elapsed().min(TYPICAL_WAIT_CAP);
        self.typical_wait =
            (self.typical_wait * (TYPICAL_WAIT_WEIGHT - 1) + took) / TYPICAL_WAIT_WEIGHT;
        seat.set_waiting(was_waiting);
        result
    }

    /// Broadcast the TLB invalidations the space owes to every vCPU and wait
    /// for them, from this vCPU at EL1. Guest registers x0-x7 survive.
    pub fn invalidate_stale_tlb(&mut self) -> Result<(), String> {
        // Before announcing it: other vCPUs spin until it is done, and
        // could not give a vCPU back meanwhile.
        self.vcpu.attach().map_err(|e| e.to_string())?;
        let stale = {
            let mut space = self.space();
            INVALIDATING.fetch_add(1, Ordering::AcqRel);
            space.take_stale_tlb()
        };
        let result = if stale.is_empty() {
            Ok(())
        } else {
            let timer = crate::stats::start();
            let result = self.broadcast(&stale);
            crate::stats::event(crate::stats::Event::TlbInvalidate, timer);
            result
        };
        INVALIDATING.fetch_sub(1, Ordering::AcqRel);
        // After a failure the pages stay out of the pool: a TLB may still reach them.
        if result.is_ok() && !stale.freed.is_empty() {
            self.space().reclaim(stale.freed);
        }
        result
    }

    fn broadcast(&mut self, stale: &crate::space::StaleTlb) -> Result<(), String> {
        if stale.all {
            return self.run_el1_stub(vectors::FLUSH_OFFSET, vectors::FLUSHED);
        }
        let mut saved = [0; vectors::INVALIDATE_PAGES];
        let saved = &mut saved[..stale.pages.len().min(vectors::INVALIDATE_PAGES)];
        for (r, value) in saved.iter_mut().enumerate() {
            *value = self.vcpu.reg(r as u32);
        }
        let mut result = Ok(());
        for chunk in stale.pages.chunks(vectors::INVALIDATE_PAGES) {
            for (r, &page) in chunk.iter().enumerate() {
                self.vcpu.set_reg(r as u32, page);
            }
            result = self.run_el1_stub(
                vectors::invalidate_offset(chunk.len()),
                vectors::INVALIDATED,
            );
            if result.is_err() {
                break;
            }
        }
        for (r, &value) in saved.iter().enumerate() {
            self.vcpu.set_reg(r as u32, value);
        }
        result
    }

    /// Run the EL1 stub at `offset` in the vector page to its `hvc #done`.
    fn run_el1_stub(&mut self, offset: u64, done: u16) -> Result<(), String> {
        self.vcpu.set_reg(HV_REG_PC, KERNEL_BASE + offset);
        self.vcpu.set_reg(HV_REG_CPSR, spsr::MODE_EL1H | spsr::DAIF);
        // An exit another thread asked for lands wherever it lands; the
        // stub carries on from there.
        let exit = loop {
            let exit = self.vcpu.run().map_err(|e| e.to_string())?;
            if !matches!(
                exit.reason,
                hvf::HV_EXIT_REASON_CANCELED | hvf::HV_EXIT_REASON_VTIMER_ACTIVATED
            ) {
                break exit;
            }
        };
        let esr2 = exit.exception.syndrome;
        if exit.reason != hvf::HV_EXIT_REASON_EXCEPTION
            || esr_class(esr2) != ec::HVC64
            || (esr_iss(esr2) & 0xffff) as u16 != done
        {
            return Err(format!("EL1 stub at {offset:#x} exited with ESR {esr2:#x}"));
        }
        Ok(())
    }

    /// Invalidate every vCPU's TLB and wait for it, as before freeing what
    /// a translation may still reach.
    pub fn flush_tlb_now(&mut self) -> Result<(), String> {
        let process = self.process.clone();
        self.flush_tlb_for(&process)
    }

    /// As `flush_tlb_now`, paying what `process`'s space owes, from this
    /// thread's vCPU: a broadcast reaches every vCPU of the VM.
    pub fn flush_tlb_for(&mut self, process: &Process) -> Result<(), String> {
        // As in `invalidate_stale_tlb`.
        self.vcpu.attach().map_err(|e| e.to_string())?;
        INVALIDATING.fetch_add(1, Ordering::AcqRel);
        // A full flush pays whatever page invalidations were owed.
        let stale = process.space().take_stale_tlb();
        let result = self.run_el1_stub(vectors::FLUSH_OFFSET, vectors::FLUSHED);
        INVALIDATING.fetch_sub(1, Ordering::AcqRel);
        if result.is_ok() {
            process.space().reclaim(stale.freed);
        }
        result
    }

    pub fn run(&mut self) -> Stop {
        let mut started = false;
        // Whether the thread's user state is in ELR/SPSR/SP_EL0, to return
        // to through the vector page's `eret`, or it stopped inside EL1 code
        // that must run on from its own PC.
        let mut at_return = true;
        self.control.set_blocked(self.signals.mask());
        loop {
            if self.control.is_ending() {
                return Stop::ThreadExited;
            }
            if self.vcpu.seat().take_yield() && crate::pool::contended() {
                self.control.publish(&self.vcpu);
                self.vcpu.detach();
            }
            if let Err(e) = self.vcpu.attach() {
                return Stop::Crashed(e.to_string());
            }
            if at_return && self.control.has_signal() {
                crate::signal::deliver(self);
                self.control.set_blocked(self.signals.mask());
                continue;
            }
            if !started {
                self.space().mark_running();
                started = true;
            }
            if !self.control.enter_guest(&self.vcpu) {
                // It was ended while out of guest code.
                self.control.leave_guest();
                return Stop::ThreadExited;
            }
            if !self.vcpu.is_attached() {
                // It gave its vCPU back while suspended.
                self.control.leave_guest();
                continue;
            }
            if at_return {
                self.settle_tlb();
                self.resume();
            }
            let timer = crate::stats::start();
            let run = self.vcpu.run();
            self.control.leave_guest();
            let exit = match run {
                Ok(e) => e,
                Err(e) => return Stop::Crashed(e.to_string()),
            };
            crate::stats::event(crate::stats::Event::Run, timer);
            match exit.reason {
                hvf::HV_EXIT_REASON_EXCEPTION => {}
                hvf::HV_EXIT_REASON_CANCELED | hvf::HV_EXIT_REASON_VTIMER_ACTIVATED => {
                    crate::stats::count(crate::stats::Event::OtherExit);
                    at_return = self.fold_interruption();
                    continue;
                }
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
            at_return = true;
            if let Some(stop) = self.user_sync() {
                return stop;
            }
            self.process.refresh_commpage_time();
            crate::vm::retire_stale_host(self);
        }
    }

    /// After an exit another thread asked for, put user state stopped
    /// mid-EL0 where an exception would have left it. Returns whether the
    /// thread can go back through the `eret`; it cannot while a vector's
    /// `hvc` has yet to report the exception it took.
    fn fold_interruption(&mut self) -> bool {
        let cpsr = self.vcpu.reg(HV_REG_CPSR);
        if cpsr & spsr::MODE_MASK == spsr::MODE_EL0T {
            self.vcpu.set_sys(sys::ELR_EL1, self.vcpu.reg(HV_REG_PC));
            self.vcpu.set_sys(sys::SPSR_EL1, cpsr);
            return true;
        }
        self.vcpu.reg(HV_REG_PC) == KERNEL_BASE + vectors::RETURN_OFFSET
    }

    /// Service a synchronous exception from EL0.
    fn user_sync(&mut self) -> Option<Stop> {
        let esr = self.vcpu.sys(sys::ESR_EL1);
        match esr_class(esr) {
            ec::SVC64 => syscall::dispatch(self),
            ec::DABT_LOWER
                if esr_iss(esr) & crate::arm::ISS_FSC_MASK == crate::arm::ISS_FSC_ALIGNMENT =>
            {
                let far = self.vcpu.sys(sys::FAR_EL1) & 0x00ff_ffff_ffff_ffff;
                crate::signal::raise_trap(self, libc::SIGBUS, libc::BUS_ADRALN, far, esr);
                None
            }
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
                let timer = crate::stats::start();
                let touch = |k: &Self| {
                    let mut space = k.space();
                    space.touch(far, access).map(|_| space.last_touch())
                };
                let mut touched = touch(self);
                if let Err(Fault::Unmapped(va)) = touched
                    && crate::vm::adopt(self, va)
                {
                    crate::stats::count(crate::stats::Event::FaultAdopt);
                    touched = touch(self);
                }
                let fault = match touched {
                    Ok(event) => {
                        crate::stats::event(event, timer);
                        return None;
                    }
                    Err(fault) => fault,
                };
                crate::stats::event(crate::stats::Event::FaultSignal, timer);
                // Above the zone, only a host mapping the companion could
                // not adopt was there: its limit, not the guest's bug.
                let host = if far >= crate::space::GUEST_ZONE_END {
                    let host = crate::phys::describe_host_region(far);
                    let guest = self.space().vma_at(far);
                    eprintln!(
                        "[hv] guest {access:?} fault at {far:#x} on host memory: {host}; \
                         {fault:?}, guest mapping {guest:?}"
                    );
                    format!("\n  host: {host}")
                } else {
                    String::new()
                };
                match fault {
                    _ if crate::signal::raise_fault(self, fault, access, far, esr) => None,
                    fault => Some(Stop::Crashed(format!(
                        "guest {access:?} fault: {fault:?} (ESR {esr:#x}){host}\n{}",
                        self.describe_state()
                    ))),
                }
            }
            ec::BRK64 if crate::stacks::hit_probe(self, esr_iss(esr) & 0xffff) => None,
            class @ (ec::BRK64 | ec::UNKNOWN | ec::SYS64 | ec::PC_ALIGN | ec::SP_ALIGN) => {
                let pc = self.vcpu.sys(sys::ELR_EL1);
                let (signo, code, addr) = match class {
                    ec::BRK64 => (libc::SIGTRAP, crate::signal::TRAP_BRKPT, pc),
                    ec::PC_ALIGN => (libc::SIGBUS, libc::BUS_ADRALN, pc),
                    ec::SP_ALIGN => (libc::SIGBUS, libc::BUS_ADRALN, self.vcpu.sys(sys::SP_EL0)),
                    _ => (libc::SIGILL, crate::signal::ILL_ILLOPC, pc),
                };
                crate::signal::raise_trap(self, signo, code, addr, esr);
                None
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
        self.control.unregister();
        let last = self.process.threads.fetch_sub(1, Ordering::AcqRel) == 1;
        if last {
            // A process ends with its last thread, as with pthread_exit in main.
            crate::process::request_exit(&self.process, crate::process::exited(0));
            crate::process::finish(self);
        }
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
/// kernel-owned page itself, so fields the kernel updates later stay as they
/// were at boot (memory pressure, CPU state), except for the clocks
/// [`Process::refresh_commpage_time`] copies.
///
/// Returns the timebase offset and the host address of the guest's copy.
fn map_commpage(space: &mut GuestSpace) -> Result<(u64, usize), BootError> {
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
    let ipa = space.touch(COMMPAGE_BASE, Access::Load)?;
    let copy = space.phys().host_ptr(ipa).ok_or(Fault::OutOfMemory)? as usize;
    // SAFETY: as above.
    let ro = unsafe {
        core::slice::from_raw_parts(COMMPAGE_RO_BASE as *const u8, COMMPAGE_SIZE as usize)
    };
    space.insert(COMMPAGE_RO_BASE, COMMPAGE_SIZE, Prot::RO, Backing::Anon);
    space.copy_out(COMMPAGE_RO_BASE, ro, Access::Load)?;
    // Every process sees the one copy the clocks are refreshed in.
    for base in [COMMPAGE_BASE, COMMPAGE_RO_BASE] {
        space.set_inherit(base, COMMPAGE_SIZE, Inherit::Share)?;
    }
    Ok((offset, copy))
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
    let guest_base = (*process.shared_region.lock().unwrap())?.base;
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
