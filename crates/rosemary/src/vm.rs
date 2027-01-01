use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use machish::memory::{MmapSpace, Regions};

use microlift::core::exit::{ExitReason, TransferKind};
use static_init::dynamic;

use crate::abi::{AbiError, GuestMemory};
use crate::cache::CodeCache;
use crate::guest::{self, Guest, GuestContext, with_guest};
use crate::program::Program;
use crate::stack::GuestStack;
use crate::thread::Redirect;
use crate::thunk::ThunkTable;

/// Anything that stops the guest.
#[derive(Debug)]
pub enum VmError {
    /// Nothing at this address decodes as guest code, or it is not mapped.
    NoCode { pc: u64, from: Option<Transfer> },
    /// Microlift could not translate the region - an instruction it does not implement,
    /// or a compilation failure.
    Lift {
        pc: u64,
        start: u64,
        source: microlift::MicroliftError,
        /// `start` as `image+unslid-va`, the form a disassembler can be pointed at.
        at: Option<String>,
    },
    /// An intercepted import could not be called. See [`AbiError`]: every
    /// variant names the symbol.
    Abi(AbiError),
    /// An indirect call to an address that is neither guest code nor anything
    /// the runtime can describe well enough to call.
    UnknownIndirectCall { callee: u64, resume: u64 },
    /// The guest executed a `syscall` instruction. A stop rather than a passthrough.
    Syscall { number: u64, pc: u64 },
    /// An instruction the recompiler handed to [`crate::interp`], which does not
    /// perform it either. `what` names it, or says why it was refused.
    Interpret { pc: u64, what: String },
    /// An exit the runtime has nothing to do about: an invalid instruction, a
    /// trap, a divide error.
    Trap {
        reason: ExitReason,
        code: u32,
        pc: u64,
    },
    /// A memory fault in translated code that the guest's handler could not take.
    Fault { signum: i32, addr: u64, pc: u64 },
    /// The guest stack could not be reserved or written.
    Stack { source: machish::Error },
    /// A host->guest thunk could not be built.
    Thunk { guest: u64, reason: String },
    /// A guest callback the *host* invoked failed partway through.
    Callback { guest: u64, reason: String },
    /// The program could not be loaded or linked.
    Load { path: String, reason: String },
    /// Guest execution nested deeper than [`MAX_DEPTH`] host->guest callbacks.
    TooDeep { pc: u64 },
    /// The selected execution backend does not implement what this image needs.
    Unsupported { what: String },
    /// The guest called `pthread_exit` on a thread this runtime started: not a
    /// failure, but the way its guest frames are left, to the thread's entry,
    /// which returns `value` as the thread's result.
    ThreadExit { value: u64 },
}

/// How many times the runtime will say the same thing before going quiet.
const SAY_LIMIT: usize = 16;

/// Report a failure once, and stop repeating yourself.
fn say(err: &VmError) {
    use std::sync::Mutex;
    static SAID: Mutex<(usize, String)> = Mutex::new((0, String::new()));

    let text = err.to_string();
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let (count, last) = &mut *said;
    if *count > SAY_LIMIT || *last == text {
        return;
    }
    *count += 1;
    last.clear();
    last.push_str(&text);
    match *count > SAY_LIMIT {
        // The cap is announced rather than silently applied: a run that simply
        // stopped reporting would look like a run that stopped failing.
        true => eprintln!(
            "rosemary: {SAY_LIMIT} failures reported; further ones are parked and not printed"
        ),
        false => eprintln!("rosemary: {text}"),
    }
}

/// How often [`Vm::run_loop`] should report the guest's position, if at all.
#[inline(always)]
fn trace_interval() -> Option<u64> {
    #[dynamic]
    static EVERY: Option<u64> = {
        std::env::var("ROSEMARY_TRACE_PC")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| *n > 0)
    };
    *EVERY
}

/// How control reached the address that stopped the guest.
#[derive(Debug, Clone)]
pub struct Transfer {
    /// The region control left, as a *slid* address.
    pub pc: u64,
    /// The exit that transferred it, and microlift's sub-code.
    pub exit: ExitReason,
    pub code: u32,
    /// The guest stack pointer as the region left it.
    pub sp: u64,
    /// `pc` as `image+offset`, filled in only on the error path.
    pub at: Option<String>,
}

impl fmt::Display for Transfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "reached from {:#x}", self.pc)?;
        if let Some(at) = &self.at {
            write!(f, " ({at})")?;
        }
        write!(
            f,
            " by {} (code {:#x}), sp {:#x}",
            self.exit, self.code, self.sp
        )
    }
}

/// The registers a returning guest call can have left its answer in.
///
/// Both conventions split an aggregate across integer or vector registers by class, so
/// a caller that knows only the first cannot read one back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Returned {
    pub int: [u64; 2],
    /// The low halves of the vector registers.
    pub fp: [u64; 4],
}

/// How [`Vm::run_region`] left guest code.
enum Left {
    /// The call is over.
    Finished,
    /// The region entered at `pc` needs something.
    Region { pc: u64, exit: ExitReason },
}

/// Whether the guest returned to the stub this VM named as its caller and executed the
/// one breakpoint there: the function it called is finished.
#[inline]
fn finishes(exit: ExitReason, ctx: &impl Guest) -> bool {
    matches!(exit, ExitReason::Breakpoint) && crate::retstub::is_exit(ctx.pc())
}

/// The host's sticky floating-point flags, held for as long as an entry into guest code
/// needs its own.
///
/// Translated code swaps them for the guest's whenever it is entered and left, which is
/// several times cheaper while the host's are clear. An entry that is one region long, as
/// most callbacks are, has nothing to gain and leaves them where they are. Under an inline
/// host call they are an outer guest's.
struct HostFlags(Option<starnix::fp::Flags>);

impl HostFlags {
    #[inline]
    fn hold(&mut self) {
        if self.0.is_none() {
            self.take();
        }
    }

    #[inline(never)]
    fn take(&mut self) {
        if crate::jit::fp_environment().is_native() {
            self.0 = Some(starnix::fp::take_flags());
        }
    }

    fn restore(self) {
        if let Some(flags) = self.0 {
            starnix::fp::restore_flags(flags);
        }
    }
}

impl Returned {
    fn of(ctx: &impl GuestContext) -> Self {
        Returned {
            int: std::array::from_fn(|n| ctx.result(n)),
            fp: std::array::from_fn(|n| ctx.vector(n)[0]),
        }
    }
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VmError::NoCode { pc, from: None } => write!(f, "no guest code at {pc:#x}"),
            VmError::NoCode {
                pc,
                from: Some(from),
            } => write!(f, "no guest code at {pc:#x}: {from}"),
            VmError::Lift {
                pc,
                start,
                source,
                at,
            } => {
                write!(f, "lifting the region at {start:#x}")?;
                if let Some(at) = at {
                    write!(f, " ({at})")?;
                }
                write!(f, " (for pc {pc:#x}): {source}")
            }
            VmError::Abi(e) => write!(f, "{e}"),
            VmError::UnknownIndirectCall { callee, resume } => write!(
                f,
                "indirect call to {callee:#x} from {resume:#x}: neither guest code nor a \
                 described host function"
            ),
            VmError::Syscall { number, pc } => {
                write!(f, "guest syscall {number:#x} at {pc:#x}: not translated")
            }
            VmError::Interpret { pc, what } => {
                write!(f, "the interpreter refused {pc:#x}: {what}")
            }
            VmError::Trap { reason, code, pc } => {
                write!(f, "guest stopped at {pc:#x}: {reason} (code {code:#x})")
            }
            VmError::Fault { signum, addr, pc } => write!(
                f,
                "guest faulted at {pc:#x} on an access to {addr:#x} (signal {signum}), \
                 which its handler can no longer take"
            ),
            VmError::Stack { source } => write!(f, "guest stack: {source}"),
            VmError::Thunk { guest, reason } => {
                write!(f, "no host->guest thunk for {guest:#x}: {reason}")
            }
            VmError::Callback { guest, reason } => {
                write!(f, "in the guest callback at {guest:#x}: {reason}")
            }
            VmError::Load { path, reason } => write!(f, "{path}: {reason}"),
            VmError::TooDeep { pc } => {
                write!(f, "guest re-entered {MAX_DEPTH} deep at {pc:#x}")
            }
            VmError::Unsupported { what } => write!(f, "not supported by this backend: {what}"),
            VmError::ThreadExit { value } => write!(f, "the thread exited with {value:#x}"),
        }
    }
}

impl std::error::Error for VmError {}

/// An exit, as [`crate::stats`] counts them.
pub(crate) fn classify(exit: ExitReason, code: u32) -> crate::stats::Exit {
    use crate::stats::Exit;
    match exit {
        // The end of a call this runtime made - the `int3` in [`crate::retstub`]
        // - and not a guest breakpoint, which does not come back from `step` at
        // all.
        ExitReason::Breakpoint => Exit::Return,
        ExitReason::Return => Exit::ReturnOut,
        ExitReason::None => Exit::Fallthrough,
        ExitReason::ImportedFunctionCall => Exit::Import,
        ExitReason::IndirectCall => Exit::Indirect,
        ExitReason::Cpuid => Exit::Instruction,
        ExitReason::UnknownJump => match TransferKind::try_from(code) {
            Ok(TransferKind::DirectCall) => Exit::DirectCall,
            Ok(TransferKind::RegionTail | TransferKind::NoResumePoint) => Exit::RegionTail,
            Ok(TransferKind::Superseded) => Exit::Superseded,
            Ok(TransferKind::IndirectJump) => Exit::IndirectJump,
            Ok(TransferKind::Return) => Exit::ReturnOut,
            Ok(TransferKind::DirectJump) => Exit::DirectJump,
            Ok(TransferKind::ConditionalJump) => Exit::CondJump,
            _ => Exit::OtherJump,
        },
        _ => Exit::Other,
    }
}

impl From<AbiError> for VmError {
    fn from(e: AbiError) -> Self {
        VmError::Abi(e)
    }
}

/// Bytes below the stack pointer that a leaf function may use, in both conventions.
const RED_ZONE: u64 = 128;

/// What both conventions keep the stack pointer a multiple of at a call.
const STACK_ALIGNMENT: u64 = 16;

const X86_64_ONLY: &str = "an x86-64 instruction";

/// How many host->guest callbacks may nest before the runtime calls it runaway.
pub const MAX_DEPTH: usize = 64;

/// Guest memory, as a value that can be handed to a shim without borrowing the VM.
///
/// ## Addresses outside the guest are permitted, and why
///
/// A guest under high-level emulation routinely holds pointers to *host* memory:
///
/// It answers "is anything here", not "may I read this", which is enough to turn the
/// common bug - a null or wild pointer - into a named error instead of a fault.
///
/// ## Why the page cache is not a set behind a lock
///
/// It was, and `read_cstr`'s byte-at-a-time walk is what made that untenable:
///
/// ## What is *not* in the region list
///
/// The stacks of threads the guest spawned.
#[derive(Clone)]
pub struct GuestView {
    regions: Arc<Vec<Range<u64>>>,
    mapped: Arc<PageCache>,
}

/// Pages [`GuestView`] has already probed, direct-mapped and lock-free.
///
/// A zero slot is empty.
pub struct PageCache {
    slots: Box<[std::sync::atomic::AtomicU64]>,
}

/// How many probed pages are remembered. A power of two, so the index is a mask.
const PAGES: usize = 4096;

impl PageCache {
    fn new() -> Self {
        PageCache {
            slots: (0..PAGES)
                .map(|_| std::sync::atomic::AtomicU64::new(0))
                .collect(),
        }
    }

    /// The slot a page-aligned address maps to. Shifted past the page offset
    /// first, which is all zeros and would leave most of the table empty.
    fn slot(page: u64) -> usize {
        (page >> host_page_size().trailing_zeros()) as usize & (PAGES - 1)
    }

    /// Whether `page` is known to be mapped.
    fn known(&self, page: u64) -> bool {
        self.slots[Self::slot(page)].load(Ordering::Relaxed) == page
    }

    /// Record that it is.
    fn remember(&self, page: u64) {
        self.slots[Self::slot(page)].store(page, Ordering::Relaxed);
    }
}

impl GuestView {
    /// A view over `regions`, which must be identity-mapped host memory.
    ///
    /// Sorted here, once, because [`GuestView::region_of`] is a binary search and this
    /// answers a question for every guest byte the *runtime* touches. A Hat in Time
    /// spent 1.2% of its running time walking the list unsorted.
    pub fn new(mut regions: Vec<Range<u64>>) -> Self {
        regions.sort_by_key(|r| r.start);
        // The search below takes the last region beginning at or below `va` and
        // checks only *its* end, which is the right answer exactly when the
        // regions do not overlap - a `va` inside an enclosing region but past a
        // nested one would be missed.
        debug_assert!(
            regions.windows(2).all(|p| p[0].end <= p[1].start),
            "GuestView's regions must not overlap"
        );
        GuestView {
            regions: Arc::new(regions),
            mapped: Arc::new(PageCache::new()),
        }
    }

    /// The mapped guest region holding `va`, if there is one.
    fn region_of(&self, va: u64) -> Option<&Range<u64>> {
        let at = self.regions.partition_point(|r| r.start <= va);
        self.regions.get(at.checked_sub(1)?).filter(|r| va < r.end)
    }

    /// Whether `va` is inside a mapped guest region.
    pub fn contains(&self, va: u64) -> bool {
        self.region_of(va).is_some()
    }

    /// Check `[va, va+len)` is addressable, and return the host pointer.
    fn resolve(&self, va: u64, len: usize) -> Option<*mut u8> {
        let end = va.checked_add(len as u64)?;
        if va == 0 {
            return None;
        }
        let inside = self.region_of(va).is_some_and(|r| end <= r.end);
        if !inside && !self.host_readable(va, end) {
            return None;
        }
        usize::try_from(va).ok().map(|a| a as *mut u8)
    }

    /// Whether every page of `[va, end)` is mapped in this process.
    fn host_readable(&self, va: u64, end: u64) -> bool {
        let page = host_page_size();
        let mut at = va & !(page - 1);
        while at < end {
            if !self.mapped.known(at) {
                if !page_is_mapped(at, page) {
                    return false;
                }
                self.mapped.remember(at);
            }
            at += page;
        }
        true
    }
}

fn host_page_size() -> u64 {
    #[dynamic]
    static PAGE_SIZE: u64 = machish::memory::host_page_size();
    *PAGE_SIZE
}

/// Whether the host has anything mapped at `[at, at+len)`.
fn page_is_mapped(at: u64, len: u64) -> bool {
    let Ok(addr) = usize::try_from(at) else {
        return false;
    };
    // SAFETY: `msync` inspects the process's own mappings and, for a private
    // anonymous one, has nothing to write back. An unmapped address is
    // reported as `ENOMEM` rather than faulting, which is the entire reason
    // for asking this way.
    let rc = unsafe {
        libc::msync(
            addr as *mut libc::c_void,
            len as libc::size_t,
            libc::MS_ASYNC,
        )
    };
    rc == 0
}

impl GuestView {
    /// Write `data` at `va` without taking a `&mut` view.
    ///
    /// The same store [`GuestMemory::write`] makes - nothing in a write mutates the
    /// view, and `PageCache` is atomics - reachable from a shared borrow, so the
    /// per-call paths never clone the view's two `Arc`s, a line every guest thread
    /// shares.
    pub fn store(&self, va: u64, data: &[u8]) -> Result<(), machish::Error> {
        let dst = self
            .resolve(va, data.len())
            .ok_or(machish::Error::OutOfBounds {
                addr: va,
                len: data.len(),
            })?;
        // SAFETY: as for `GuestMemory::write`, which is this function with a `&mut`
        // borrow in front of it.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
        Ok(())
    }
}

impl GuestMemory for GuestView {
    fn read(&self, va: u64, out: &mut [u8]) -> Result<(), machish::Error> {
        let src = self
            .resolve(va, out.len())
            .ok_or(machish::Error::OutOfBounds {
                addr: va,
                len: out.len(),
            })?;
        // SAFETY: `resolve` checked that `[va, va+len)` lies in a guest region
        // this VM keeps mapped, or in a page the host has mapped. Guest and
        // host share one address space by construction, so the address is the
        // pointer.
        unsafe { std::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), out.len()) };
        Ok(())
    }

    // Writability is the guest's business: a store to a page it made read-only
    // faults exactly as it would have on x86.
    fn write(&mut self, va: u64, data: &[u8]) -> Result<(), machish::Error> {
        GuestView::store(self, va, data)
    }
}

// Nothing in a write mutates the view, so a borrow serves wherever a
// `&mut dyn GuestMemory` is wanted without cloning one.
impl GuestMemory for &GuestView {
    fn read(&self, va: u64, out: &mut [u8]) -> Result<(), machish::Error> {
        GuestView::read(self, va, out)
    }

    fn write(&mut self, va: u64, data: &[u8]) -> Result<(), machish::Error> {
        GuestView::store(self, va, data)
    }
}

/// A loaded program and everything needed to run it.
///
/// ## What is shared between guest threads, and what is not
///
/// Everything in this struct is shared, because everything in it is either immutable or
/// genuinely common to every thread.
pub struct Vm {
    /// The linked guest, identity-mapped. Immutable once loaded: guest *memory*
    /// changes constantly, but through [`GuestView`], not through this.
    pub program: SharedProgram,
    cache: CodeCache,
    thunks: RwLock<ThunkTable>,
    /// The published, immutable half of `thunks` - see [`crate::thunk::ThunkView`].
    thunk_view: AtomicPtr<crate::thunk::ThunkView>,
    /// How many thunks exist, readable without the lock.
    thunk_count: AtomicUsize,
    view: GuestView,
    /// The guest's Objective-C classes, once realized in the selected runtime.
    objc: AtomicPtr<crate::objc::ObjcRuntime>,
    /// Held across a registration pass, so two `dlopen`s cannot each extend the
    /// same snapshot and publish one of the results.
    objc_registration: Mutex<()>,
}

/// A linked program, shareable between the threads running it.
///
/// The `unsafe impl` is deliberately confined to this one field rather than asserted
/// over the whole [`Vm`], so that everything else - the code cache, the thunk table,
/// the guest view - still has to convince the compiler on its own.
pub struct SharedProgram(Program<MmapSpace>);

// SAFETY: a `Program` is not mutated after construction; what makes it `!Sync` is
// the raw pointers inside its `MmapSpace`, which are read-only handles to mappings
// living exactly as long as the `Vm`. Guest memory is shared and unsynchronised
// deliberately - two guest threads racing on a guest variable is a race the guest
// wrote and would have had on Intel. What this runtime owes is that its own
// structures survive concurrent use, which is what the mutexes are for.
unsafe impl Sync for SharedProgram {}
unsafe impl Send for SharedProgram {}

impl std::ops::Deref for SharedProgram {
    type Target = Program<MmapSpace>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// A `Vm` is reached from more than one thread - through
// [`crate::thunk::publish`], which is how a thread the guest spawned finds it -
// and nothing in the type system was demanding it be sound, because a published
// VM travels through an `AtomicPtr` and a raw pointer carries no bounds.
const _: () = {
    const fn requires_sync<T: Sync>() {}
    requires_sync::<Vm>();
};

/// Keep this thread's side stack in step with a call the runtime made for the guest.
fn note_redirect(
    state: &crate::thread::ThreadState,
    redirect: Redirect,
    ctx: &mut dyn GuestContext,
) {
    if redirect == Redirect::Call {
        state.code().note_call(ctx);
    }
}

impl Vm {
    /// Load `path`, identity-mapped, with a guest stack and `argv`.
    pub fn load(path: &str, args: &[std::ffi::OsString]) -> Result<Self, VmError> {
        let program = Program::load_executable(path, &[]).map_err(|e| VmError::Load {
            path: path.to_string(),
            reason: e.to_string(),
        })?;
        Self::new(program, path, args)
    }

    /// Wrap an already-linked program.
    pub fn new(
        program: Program<MmapSpace>,
        exe_path: &str,
        args: &[std::ffi::OsString],
    ) -> Result<Self, VmError> {
        Self::with_policy(program, exe_path, args, crate::ImportPolicy::default())
    }

    /// As [`Vm::new`], choosing how imports reach the host.
    pub fn with_policy(
        program: Program<MmapSpace>,
        exe_path: &str,
        args: &[std::ffi::OsString],
        policy: crate::ImportPolicy,
    ) -> Result<Self, VmError> {
        let mut program = program;
        // Before anything reads the program's memory, and only under the fast
        // policy.
        match policy {
            crate::ImportPolicy::AlwaysSlow => crate::trampoline::disarm(),
            _ => {
                program.install_trampolines();
            }
        }
        program.seal_import_slots();
        let program = program;

        let stack = GuestStack::new(crate::stack::DEFAULT_STACK, exe_path, args)?;
        // What `_NSGetArgc`/`_NSGetArgv` answer with, now that there is a layout
        // for them to point into.
        let (argc, argv, _, _) = stack.main_args();
        crate::shims::runtime::set_process_args(argc, argv);
        foundation::processinfo::set_arguments(args);

        let mut ranges: Vec<Range<u64>> = program
            .memory
            .regions()
            .into_iter()
            .map(|(base, bytes)| base..base + bytes.len() as u64)
            .collect();
        ranges.push(stack.range());

        // Every `_Thread_local` in the program becomes addressable here, before
        // a line of guest code runs - an initializer may touch one.
        crate::tls::register(
            &program.report,
            crate::exec::Engine::Emulated(guest::arch()),
        );
        // Where `@executable_path` points, and where a guest `dlopen` of a bare
        // library name looks.
        crate::dyld::set_executable_path(exe_path, program.report.root().map_or(0, |i| i.slide));
        // Where the guest's own `mach_header` is, for the guest's own sake.
        if let Some(root) = program.report.root() {
            crate::dyld::set_executable_header(root.base);
        }
        // What `RTLD_NEXT` and a later `dlopen` resolve against, which a
        // static initializer may already ask for.
        crate::dyld::register_mapped_images(&program.report);

        let cache = CodeCache::new(program.lifter_config_with(policy));
        // The calling thread becomes the guest's main thread: this is the stack
        // `argv` was laid out on, so it is the only one `main` can run on.
        crate::thread::install(crate::thread::ThreadState::new(stack));
        Ok(Vm {
            program: SharedProgram(program),
            cache,
            thunks: RwLock::new(ThunkTable::new()),
            thunk_view: AtomicPtr::new(core::ptr::null_mut()),
            thunk_count: AtomicUsize::new(0),
            view: GuestView::new(ranges),
            objc: AtomicPtr::new(core::ptr::null_mut()),
            objc_registration: Mutex::new(()),
        })
    }

    /// Realize the guest's Objective-C classes in the selected runtime.
    ///
    /// Idempotent, and deliberately *not* done in [`Vm::with_policy`].
    pub fn register_objc(&self) -> Result<&'static crate::objc::ObjcRuntime, VmError> {
        let _guard = self
            .objc_registration
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = self.objc() {
            return Ok(existing);
        }
        Ok(self.publish_objc(crate::objc::register(self)?))
    }

    /// Realize the classes of an image the guest `dlopen`ed, into the same runtime.
    ///
    /// A `Vm` that has never registered at all is left alone.
    pub fn register_loaded_objc(
        &self,
        report: &machish::report::LinkReport,
    ) -> Result<(), VmError> {
        let _guard = self
            .objc_registration
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(current) = self.objc() else {
            return Ok(());
        };
        let mut extended = current.clone();
        crate::objc::register_loaded(self, &mut extended, report)?;
        self.publish_objc(extended);
        Ok(())
    }

    /// Call the `+load` methods of an image [`Vm::register_loaded_objc`] just realized,
    /// returning how many ran.
    ///
    /// Deliberately outside that call's lock.
    pub fn run_loaded_load_methods(
        &self,
        report: &machish::report::LinkReport,
    ) -> Result<usize, VmError> {
        match self.objc() {
            Some(rt) => crate::objc::call_loaded_load_methods(self, rt, report),
            None => Ok(0),
        }
    }

    /// Leak `rt` and make it the runtime every dispatching thread reads.
    fn publish_objc(&self, rt: crate::objc::ObjcRuntime) -> &'static crate::objc::ObjcRuntime {
        let leaked: &'static crate::objc::ObjcRuntime = Box::leak(Box::new(rt));
        self.objc.store(
            leaked as *const _ as *mut crate::objc::ObjcRuntime,
            Ordering::Release,
        );
        // And the same reference where a caller with no `Vm` can find it.
        crate::objc::publish(leaked);
        leaked
    }

    /// The lifter config every region of this program is lifted under.
    pub fn lifter_config(&self) -> &microlift::core::LifterConfig {
        self.cache.config()
    }

    /// The registered Objective-C classes, if [`Vm::register_objc`] has run.
    pub fn objc(&self) -> Option<&'static crate::objc::ObjcRuntime> {
        let published = self.objc.load(Ordering::Acquire);
        // SAFETY: non-null only after `publish_objc` stored a leaked runtime,
        // which is never freed and never mutated after publication - an
        // extending pass builds a separate copy. See the field note.
        (!published.is_null()).then(|| unsafe { &*published })
    }

    /// A class pointer on its way *out* to the runtime.
    ///
    /// Identity before [`Vm::register_objc`] has run, when there is nothing to
    /// translate against.
    pub fn objc_host_class(&self, va: u64) -> u64 {
        self.objc().map_or(va, |rt| rt.host_or(va))
    }

    /// A class pointer on its way back *in*.
    pub fn objc_guest_class(&self, host: u64) -> u64 {
        self.objc().map_or(host, |rt| rt.guest_or(host))
    }

    /// A `Protocol *` on its way out to the runtime.
    ///
    /// [`Vm::objc_host_class`] for protocols.
    pub fn objc_host_protocol(&self, va: u64) -> u64 {
        self.objc().map_or(va, |rt| rt.host_protocol_or(va))
    }

    /// A guest pointer on its way out where the encoding cannot say what it is.
    ///
    /// A method's type encoding spells `id`, `Class` and `Protocol *` all as
    /// `@`, so `-conformsToProtocol:` is indistinguishable from any other
    /// one-object message until the argument is looked up. Classes first, then
    /// protocols
    ///
    /// Only messages need this. A runtime entry point is described by
    /// [`crate::objc::dispatch::RUNTIME`], which names which parameter is which.
    pub fn objc_host_id(&self, va: u64) -> u64 {
        let Some(rt) = self.objc() else {
            return va;
        };
        match rt.host_or(va) {
            same if same == va => rt.host_protocol_or(va),
            class => class,
        }
    }

    /// Guest memory, borrowed. A shim that needs to hold it clones it; everything on
    /// a per-call path borrows, because a clone is two atomic increments on a line
    /// every guest thread shares.
    pub fn view(&self) -> &GuestView {
        &self.view
    }

    /// How many regions have been translated so far.
    pub fn translated(&self) -> usize {
        self.cache.len()
    }

    /// What the shared code cache has been asked to do, and how much of it block
    /// linking spared it.
    pub fn cache_stats(&self) -> microlift::runtime::CacheStats {
        self.cache.stats()
    }

    /// How many translations still wait for an upgrade. See [`crate::jit::tiered`].
    pub fn provisional_count(&self) -> usize {
        self.cache.provisional_count()
    }

    /// `(installed, pending)` link cells. See [`crate::cache::CodeCache::cell_counts`].
    pub fn cell_counts(&self) -> (usize, usize) {
        self.cache.cell_counts()
    }

    /// Record `n` successors reached without this loop being asked.
    ///
    /// Counted here rather than inside the chain because the counter is the shared
    /// cache's and the chain runs guest code - see
    /// [`microlift::runtime::Entered::links`].
    pub fn note_links_followed(&self, n: usize) {
        self.cache.note_links_followed(n);
    }

    /// `(argc, argv, envp, apple)` for the entry point and the initializers.
    pub fn main_args(&self) -> (u64, u64, u64, u64) {
        crate::thread::current().map_or((0, 0, 0, 0), |t| t.main_args())
    }

    /// The stack pointer an `LC_UNIXTHREAD` entry point is entered with - the word holding
    /// `argc`, with `argv`, `envp` and `apple` laid out above it.
    ///
    /// Same thread restriction as [`Vm::main_args`], and for the same reason.
    pub fn kernel_sp(&self) -> Option<u64> {
        crate::thread::current().and_then(|t| t.kernel_sp())
    }

    /// Call a guest function with integer arguments that all go in registers, and return
    /// its integer result.
    pub fn call(&self, entry: u64, args: &[u64]) -> Result<u64, VmError> {
        with_guest!(C => {
            let mut ctx = C::new();
            ctx.set_args(args);
            self.call_with(entry, ctx)
        })
    }

    /// As [`Vm::call`], with the whole initial register context supplied - the
    /// form a thunk needs, since it has floating-point arguments to place too.
    #[inline]
    pub fn call_with<C: Guest>(&self, entry: u64, ctx: C) -> Result<u64, VmError> {
        self.call_with_stack(entry, ctx, &[]).map(|r| r.int[0])
    }

    /// As [`Vm::call_with`], with arguments the guest's ABI puts on its *stack*.
    ///
    /// Registers alone cannot express every call, and the case that forces this is not
    /// exotic: an aggregate SysV classifies MEMORY travels there.
    #[inline(always)]
    pub fn call_with_stack<C: Guest>(
        &self,
        entry: u64,
        ctx: C,
        stack: &[u8],
    ) -> Result<Returned, VmError> {
        // A thread the guest spawned reaches here first, through a thunk, with
        // no stack of its own yet.
        let state = crate::thread::ensure()?;

        // Below the innermost live frame, past the red zone the guest's ABI
        // lets a leaf function use without adjusting its stack pointer.
        let top = (state.rsp.get() - RED_ZONE) & !(STACK_ALIGNMENT - 1);
        // Padded so that the callee is entered at the alignment the ABI promises.
        let args_at = top - (stack.len() as u64).next_multiple_of(STACK_ALIGNMENT);
        if !stack.is_empty() {
            self.view
                .store(args_at, stack)
                .map_err(|source| VmError::Stack { source })?;
        }
        self.call_at(state, entry, ctx, args_at)
    }

    /// Enter guest code at `entry` as a call made with the stack pointer at `sp` does,
    /// and run it until it returns.
    #[inline]
    pub(crate) fn jump_with_return<C: Guest>(
        &self,
        entry: u64,
        ctx: C,
        sp: u64,
    ) -> Result<Returned, VmError> {
        self.call_at(crate::thread::ensure()?, entry, ctx, sp)
    }

    #[inline]
    fn call_at<C: Guest>(
        &self,
        state: &crate::thread::ThreadState,
        entry: u64,
        mut ctx: C,
        sp: u64,
    ) -> Result<Returned, VmError> {
        ctx.set_sp(sp);
        state
            .push_call(&mut ctx, crate::retstub::address(), &mut &self.view)
            .map_err(|source| VmError::Stack { source })?;
        self.enter(state, entry, &mut ctx)
    }

    /// Enter guest code at `entry` with the stack pointer exactly as given, and **no
    /// return address**.
    pub fn jump_to<C: Guest>(&self, entry: u64, mut ctx: C, sp: u64) -> Result<Returned, VmError> {
        let state = crate::thread::ensure()?;
        ctx.set_sp(sp);
        self.enter(state, entry, &mut ctx)
    }

    /// Run the guest from `entry` on the stack `ctx` names, and service its exits until
    /// the entry this made is finished.
    ///
    /// Where the per-entry bookkeeping lives - depth, the published register context,
    /// the `setjmp` identity - so that the two ways in, a call with a return address
    /// and a jump without one, differ only in whether there is one.
    fn enter<C: Guest>(
        &self,
        state: &crate::thread::ThreadState,
        entry: u64,
        ctx: &mut C,
    ) -> Result<Returned, VmError> {
        if state.depth.get() >= MAX_DEPTH {
            return Err(VmError::TooDeep { pc: entry });
        }
        let in_host = state.signals().enter_guest();
        let mut host_flags = HostFlags(None);
        ctx.set_pc(entry);
        // The guest reads thread-specific data off a register without calling
        // anything, so the base has to be right before the first region runs and
        // it is a fact about *this* thread - which is why it is set here, in the
        // one place every entry into guest code passes through, rather than
        // wherever a context happens to be built. See [`crate::thread`].
        ctx.set_thread_pointer(crate::thread::tsd_base());
        // The two events lifted code services *inline*, by calling the host
        // rather than exiting to it: a `syscall`, and an instruction the
        // recompiler does not lift. Set here for the reason the base is - this
        // is the one place every entry into guest code passes through - and
        // because microlift's own defaults abort rather than return.
        ctx.set_callbacks();
        // The two tables lifted code reads: the block-link rows a probe hashes into
        // and the ring a `call` pushes its return address onto. Facts about *this
        // thread*, for the same reason and in the same place, and set
        // through microlift's own `ThreadLinks::attach` so that a field added to the
        // pair is not a store this crate has to remember to add.
        state.code().attach(ctx);
        // Resumed where the entry below this one left off rather than at the top, so a
        // callback's first `call` does not overwrite the frame its caller will return
        // through. Read from that entry's own context, which is still the published
        // one here - `publish_context` below is what displaces it.
        let outer = state.published_context();
        microlift::runtime::ThreadLinks::resume_call_return(ctx as &mut dyn GuestContext, outer);
        state.code().resume_side_stack(ctx, outer);

        // The import this may be nested in still has to know how it was reached.
        let outer_jumped = state.entered_by_jump();
        let saved_rsp = state.rsp.get();
        state.rsp.set(ctx.sp());
        state.depth.set(state.depth.get() + 1);
        // This entry gets an identity of its own, which `setjmp` records and
        // `longjmp` checks.
        let outer_entry = state.enter();
        // Publish the register context for the duration, for the same shape of
        // reason and a different reader.
        let outer_context = state.publish_context(ctx);
        // Publish the VM for the duration: a thunk called from inside a host
        // function has no other way to find it. See `crate::thunk`.
        let result = crate::thunk::with_current(self, || {
            // Boxed because an error is large, and this is moved from frame to frame.
            crate::entry::run(state, ctx, |ctx| {
                self.run(state, ctx, &mut host_flags).map_err(Box::new)
            })
        });
        crate::stats::record_returns(ctx);
        state.restore_context(outer_context);
        state.leave(outer_entry);
        state.depth.set(state.depth.get() - 1);
        state.rsp.set(saved_rsp);
        state.set_entered_by_jump(outer_jumped);
        host_flags.restore();
        state.signals().resume(state, in_host);
        match result {
            Ok(()) => Ok(Returned::of(ctx)),
            Err(err) => Err(*err),
        }
    }

    /// Enter regions and service exits until the call that started this returns.
    #[inline]
    fn run<C: Guest>(
        &self,
        state: &crate::thread::ThreadState,
        ctx: &mut C,
        host_flags: &mut HostFlags,
    ) -> Result<(), VmError> {
        match self.run_first(state, ctx) {
            Some(Left::Finished) => Ok(()),
            left => self.run_loop(state, ctx, host_flags, left),
        }
    }

    /// Enter the first region of a call as [`run_region`](Self::run_region) would, if this
    /// thread has it at hand and nothing else is to be done first. Most callbacks are no
    /// longer than that.
    #[inline]
    fn run_first<C: Guest>(&self, state: &crate::thread::ThreadState, ctx: &mut C) -> Option<Left> {
        if state.signals().waiting()
            || crate::smc::dirty()
            || state.code().behind()
            || crate::recover::watches()
            || crate::stats::enabled()
            || trace_interval().is_some()
        {
            return None;
        }
        let pc = ctx.pc();
        let translation = state.code().get(pc)?;
        let exit = crate::recover::enter_unwatched(state, &translation, ctx);
        if finishes(exit, ctx) {
            return Some(Left::Finished);
        }
        Some(Left::Region { pc, exit })
    }

    /// [`run`](Self::run), from how the first region was left if it has been entered.
    #[inline(never)]
    fn run_loop<C: Guest>(
        &self,
        state: &crate::thread::ThreadState,
        ctx: &mut C,
        host_flags: &mut HostFlags,
        mut first: Option<Left>,
    ) -> Result<(), VmError> {
        // How control left the previous region, kept for exactly one step. It is
        // what makes a lost PC diagnosable: see [`Transfer`].
        let mut from: Option<Transfer> = None;
        let mut ticks: u64 = 0;
        loop {
            let left = match first.take() {
                Some(left) => Some(left),
                None => self.run_region(state, ctx, host_flags, &mut from, &mut ticks)?,
            };
            let (pc, exit) = match left {
                Some(Left::Region { pc, exit }) => (pc, exit),
                Some(Left::Finished) => return Ok(()),
                None => continue,
            };
            state.rsp.set(ctx.sp());
            // Reaching here at all is what makes this a probe miss: a linked exit
            // continues in guest code and never comes back to this loop.
            let kind = classify(exit, ctx.exit_code);
            crate::stats::record_exit(kind);
            crate::stats::record_probe_miss(kind);
            if finishes(exit, ctx) {
                return Ok(());
            }
            host_flags.hold();
            from = Some(Transfer {
                pc,
                exit,
                code: ctx.exit_code,
                sp: ctx.sp(),
                // Left empty here: this runs on every exit, and rendering a name
                // per exit would be a trace. Filled in where it is reported.
                at: None,
            });

            self.step(state, ctx, exit)?;
            if let Some(err) = state.pending.borrow_mut().take() {
                return Err(err);
            }
        }
    }

    /// Run the region at the guest's PC, or service the import there. `None` if the guest
    /// has only been moved.
    #[inline(always)]
    fn run_region<C: Guest>(
        &self,
        state: &crate::thread::ThreadState,
        ctx: &mut C,
        host_flags: &mut HostFlags,
        from: &mut Option<Transfer>,
        ticks: &mut u64,
    ) -> Result<Option<Left>, VmError> {
        if state.signals().waiting() {
            state.signals().deliver(state);
        }
        let pc = ctx.pc();

        // `ROSEMARY_TRACE_PC=n` reports where the guest is every `n` region
        // entries, as `image+offset`.
        if let Some(every) = trace_interval() {
            *ticks += 1;
            if ticks.is_multiple_of(every) {
                let at = self
                    .program
                    .locate(pc)
                    .unwrap_or_else(|| format!("{pc:#x}"));
                // The two lookups are reported because a *livelock* is what
                // this exists to find, and a livelock here is always one of
                // them matching an address it should not.
                let by_site = self.program.import_at(pc).map(|s| s.symbol.as_str());
                let by_target = self.program.import_by_target(pc).map(|s| s.symbol.as_str());
                // The previous exit is on the line because a livelock is
                // always a region that leaves the way it came, and which
                // exit it leaves by is the difference between "the guest is
                // spinning" and "this runtime is".
                eprintln!(
                    "rosemary: trace {ticks}: {at} sp={:#x} import_at={by_site:?} \
                     by_target={by_target:?} from={:?}",
                    ctx.sp(),
                    from.as_ref().map(|f| (f.exit, f.code, f.pc)),
                );
            }
        }

        // A write to generated code retires what was lifted from it, here and
        // in every thread's tables, before anything is looked up. See
        // [`crate::smc`].
        if crate::smc::dirty() {
            self.cache.drain_writes();
        }
        state.code().catch_up();

        let mut missed = false;
        let translation = match state.code().get(pc) {
            Some(hit) => {
                // The window answered, so nothing would otherwise notice that
                // this thread can no longer link here. See
                // [`CodeWindow::relink`]. The host does not link, so its calls
                // say nothing about that.
                if from.is_some() {
                    state.code().relink(pc, &hit);
                }
                hit
            }
            None => {
                missed = true;
                // The compiler does arithmetic of its own.
                host_flags.hold();

                // Asked before the import lookups below, and not only to save
                // the second lookup on a hit: a translation existing at `pc`
                // settles that `pc` is guest code, and the two import questions
                // together cost more than this one does. They are a bloom
                // filter, a bounds check and a binary search each, on a path the
                // guest takes two million times a second - measured at 1.1% of a
                // Subnautica steady state against 0.5% for this lookup.
                //
                // An address can only stop being guest code by becoming an
                // import, and every way that happens gives an address that was
                // *nothing* beforehand - the same argument [`crate::dispatch`]
                // makes for caching a verdict at all.
                let known = self.cache.lookup(pc);

                // Control *jumped* to an import rather than calling one.
                let site = match known {
                    Some(_) => None,
                    None => self
                        .program
                        .import_at(pc)
                        .or_else(|| self.program.import_by_target(pc)),
                };
                if let Some(site) = site {
                    crate::stats::record_tail_import();
                    ctx.imported_function_va = pc;
                    if self.service_site_as(site, ctx, true, Some(state))? != Redirect::None {
                        return Ok(None);
                    }
                    let ret = ctx.return_address(&site.symbol, &self.view)?;
                    ctx.end_call();
                    state.code().note_return(ctx);
                    if crate::retstub::is_exit(ret) {
                        return Ok(Some(Left::Finished));
                    }
                    ctx.set_pc(ret);
                    return Ok(None);
                }

                // The lock is dropped before guest code runs, which is
                // what keeps a callback re-entering the VM on this same
                // thread from deadlocking against its own caller.
                let lifted = match known {
                    Some(hit) => hit,
                    None => self
                        .cache
                        .get_or_lift_fresh(&self.program, pc)
                        .map(|(lifted, fresh)| {
                            if let Some(fresh) = fresh {
                                self.lift_successors(&lifted, &fresh, 1);
                                self.queue_upgrade(pc, true);
                                let _ = starnix::fp::take_flags();
                            }
                            lifted
                        })
                        .map_err(|e| match e {
                            VmError::NoCode { pc, from: None } => VmError::NoCode {
                                pc,
                                from: from.take().map(|mut t| {
                                    t.at = self.program.locate(t.pc);
                                    t
                                }),
                            },
                            other => other,
                        })?,
                };
                state.code().put(pc, &lifted);
                lifted
            }
        };
        ctx.set_pc(pc);
        // Where a region that ends in a `ret`, a jump or a call out of
        // itself looks its own successor up, instead of coming back here to
        // have this loop do it.
        ctx.set_link_table(state.code().link_table());
        // The reader is a signal handler, which takes the table away again.
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        // One that arrived before the table was set did so for nothing.
        if state.signals().ready() {
            return Ok(None);
        }
        crate::stats::record_entry(missed);
        match crate::recover::enter(state, &translation, ctx) {
            Ok(exit) => Ok(Some(Left::Region { pc, exit })),
            Err(fault) => {
                host_flags.hold();
                state.rsp.set(ctx.sp());
                crate::recover::trace(&fault, ctx.pc());
                if !crate::siginfo::fault(self, state, ctx, &fault) {
                    return Err(VmError::Fault {
                        signum: fault.signum,
                        addr: fault.addr,
                        pc: ctx.pc(),
                    });
                }
                *from = None;
                Ok(None)
            }
        }
    }

    /// Service one VM exit that does not finish the call.
    ///
    /// ## What each arm assumes about the stack
    ///
    /// Microlift leaves the guest stack exactly as the instruction would have.
    fn step<C: Guest>(
        &self,
        state: &crate::thread::ThreadState,
        ctx: &mut C,
        exit: ExitReason,
    ) -> Result<(), VmError> {
        match exit {
            // A signal handler returned.
            ExitReason::Breakpoint if crate::retstub::is_sigreturn(ctx.pc()) => {
                crate::siginfo::sigreturn(state, ctx);
                Ok(())
            }

            // Control fell out of the *bottom* of the region.
            ExitReason::None => Ok(()),

            // An arm64 `ret` out of a region lifted without block linking. With it, and
            // from x86-64 code, the same return is an `UnknownJump`.
            ExitReason::Return => Ok(()),

            // Control left the region: a jump, a return into a region not yet
            // translated, or a call to one.
            ExitReason::UnknownJump => match TransferKind::try_from(ctx.exit_code) {
                Ok(TransferKind::DirectCall) => {
                    ctx.set_pc(ctx.imported_function_va);
                    Ok(())
                }
                // Two of the kinds are not about the guest's control flow at
                // all - they are the translation saying it cannot serve this
                // address, either because the instruction there runs past the
                // bytes it was given or because its dispatch was never offered
                // that address.
                Ok(TransferKind::RegionTail | TransferKind::NoResumePoint) => {
                    crate::stats::record_tail_exit();
                    Ok(())
                }
                // An upgrade replaced the region: the loop catches up and enters the
                // replacement at the same PC.
                Ok(TransferKind::Superseded) => {
                    self.cache.lift_loop(&self.program, ctx.pc());
                    Ok(())
                }
                // A tail `jmp` through a register or a memory operand, whose
                // target may be **one of this runtime's own thunks**.
                Ok(TransferKind::IndirectJump) => {
                    if !self.program.is_guest_address(ctx.pc()) {
                        if let Some(guest) = self.guest_behind_thunk(ctx.pc()) {
                            ctx.set_pc(guest);
                        }
                    }
                    Ok(())
                }
                Ok(_) => Ok(()),
                Err(()) => Err(VmError::Trap {
                    reason: exit,
                    code: ctx.exit_code,
                    pc: ctx.pc(),
                }),
            },

            ExitReason::ImportedFunctionCall => {
                let redirect = self.service_import(ctx.imported_function_va, ctx, Some(state))?;
                note_redirect(state, redirect, ctx);
                Ok(())
            }

            ExitReason::IndirectCall => {
                let redirect = self.dispatch_indirect(ctx, Some(state))?;
                note_redirect(state, redirect, ctx);
                Ok(())
            }

            // The guest asked what CPU it is running on.
            ExitReason::Cpuid => {
                let ctx = ctx.x86_64_mut().expect(X86_64_ONLY);
                let [eax, ebx, ecx, edx] = darwin::cpu::cpuid(ctx.rax as u32, ctx.rcx as u32);
                // `CPUID` writes the 32-bit registers, which zero-extend.
                ctx.rax = eax as u64;
                ctx.rbx = ebx as u64;
                ctx.rcx = ecx as u64;
                ctx.rdx = edx as u64;
                Ok(())
            }

            // The guest read the time-stamp counter.
            ExitReason::Rdtsc => {
                let ctx = ctx.x86_64_mut().expect(X86_64_ONLY);
                let tsc = darwin::cpu::time_stamp_counter();
                // `RDTSC` writes `edx:eax`, which zero-extend.
                ctx.rax = tsc & u64::from(u32::MAX);
                ctx.rdx = tsc >> u32::BITS;
                Ok(())
            }

            // An instruction that raises a signal, or one nothing here services.
            _ => match crate::siginfo::trap(self, state, ctx, exit) {
                true => Ok(()),
                false => Err(VmError::Trap {
                    reason: exit,
                    code: ctx.exit_code,
                    pc: ctx.pc(),
                }),
            },
        }
    }

    /// Call the host function an intercepted import resolved to.
    pub(crate) fn service_import(
        &self,
        import_va: u64,
        ctx: &mut dyn GuestContext,
        state: Option<&crate::thread::ThreadState>,
    ) -> Result<Redirect, VmError> {
        let Some(site) = self.program.import_at(import_va) else {
            return Err(AbiError::NoSignature {
                symbol: format!("<unregistered {import_va:#x}>"),
            }
            .into());
        };
        self.service_site_as(site, ctx, false, state)
    }

    /// [`Vm::dispatch_indirect`] from a fast-call bridge.
    pub(crate) fn dispatch_indirect_bridged<C: Guest>(
        &self,
        target: u64,
        ctx: &mut C,
        state: Option<&crate::thread::ThreadState>,
    ) -> Result<Redirect, VmError> {
        // `dispatch_indirect` reads the callee from the context, and microlift
        // has already parked it there. Set explicitly rather than relied upon.
        ctx.imported_function_va = target;
        self.dispatch_indirect(ctx, state)
    }

    /// [`Vm::service_import`] for a site already looked up.
    fn service_site_as(
        &self,
        site: &crate::program::ImportSite,
        ctx: &mut dyn GuestContext,
        jumped: bool,
        state: Option<&crate::thread::ThreadState>,
    ) -> Result<Redirect, VmError> {
        // Both flags are set here rather than read here, so each always
        // describes *this* call.
        if let Some(state) = state {
            state.took_redirect();
            state.set_entered_by_jump(jumped);
        }
        // A guest that rebound the import goes where its slot now points, as
        // the stub's `jmp [slot]` would.
        // FIXME (ACCURACY): only a slow import notices a changed slot: a fast one
        // was baked into its caller's translation, and a slot rebound to a host
        // address is still serviced as the import it was linked as. A function
        // patched in place is noticed, but not by the program's own link, whose
        // fast imports `LifterConfig` fixes.
        if let Some(target) = site.rebound()
            && self.program.is_guest_address(target)
        {
            self.transfer_to_guest(target, ctx)?;
        } else {
            self.call_site(site, ctx)?;
        }
        Ok(state.map_or(Redirect::None, |s| s.take_redirect()))
    }

    /// Retire every translation, and keep this thread from linking into one.
    pub(crate) fn retire_translations(&self) {
        self.cache.retire_all();
        crate::thread::break_links();
    }

    /// Marshal and perform the call `site` describes.
    fn call_site(
        &self,
        site: &crate::program::ImportSite,
        ctx: &mut dyn GuestContext,
    ) -> Result<(), VmError> {
        // Every question below is a string lookup or a region search whose answer
        // never changes for a site, so it is asked once and kept on the site.
        let plan = site.plan(|va| self.program.is_guest_address(va));
        // An import that resolved into another **guest** image, which happens
        // as soon as one exists.
        if plan.resolves_to_guest {
            return self.transfer_to_guest(site.resolved, ctx);
        }
        let mut mem = &self.view;
        crate::abi::call_planned(plan.call, &site.symbol, site.resolved, ctx, &mut mem, self)?;
        Ok(())
    }

    /// Continue the guest at `target` as if the import just serviced had tail-called
    /// it, for a shim that must not leave a host frame behind - see
    /// `objc::dispatch::exception_throw`.
    pub(crate) fn tail_call(&self, target: u64, ctx: &mut dyn GuestContext) -> Result<(), VmError> {
        self.transfer_to_guest(target, ctx)
    }

    /// Where the import this thread is servicing returns to in the guest.
    ///
    /// Only meaningful during a slow import: a fast one never synchronizes the
    /// context.
    pub(crate) fn import_return_address(&self) -> Option<u64> {
        let ctx = crate::thread::current()?.published_context()?;
        ctx.import_return("<import>", &self.view).ok()
    }

    /// Continue the guest at `target`, as the intercepted transfer would have.
    fn transfer_to_guest(&self, target: u64, ctx: &mut dyn GuestContext) -> Result<(), VmError> {
        let Some(state) = crate::thread::current() else {
            return Err(AbiError::Refused {
                symbol: format!("<guest import at {target:#x}>"),
                reason: "a guest-to-guest import outside a running guest thread",
            }
            .into());
        };
        state
            .transfer(ctx, target, &mut &self.view)
            .map_err(|source| VmError::Stack { source })
    }

    /// Stand in for the call microlift declined to perform: continue at `target`, which
    /// returns to `resume`.
    ///
    /// The push is onto this thread's own guest stack, which is one range it already
    /// knows, so `state` is asked before [`GuestView`] is: the general answer is a
    /// binary search over every mapped region, and after the lookups above it became
    /// cheap this was the largest thing left on the path. A guest that has switched
    /// stacks - a fibre, a `makecontext` - answers no and takes the search.
    fn enter_guest_callee<C: Guest>(
        &self,
        target: u64,
        resume: u64,
        ctx: &mut C,
        state: Option<&crate::thread::ThreadState>,
    ) -> Result<(), VmError> {
        if let Some(slot) = ctx.begin_call(resume) {
            match state {
                Some(state) => state.store_return(slot, resume, &mut &self.view),
                None => self.view.store(slot, &resume.to_le_bytes()),
            }
            .map_err(|source| VmError::Stack { source })?;
        }
        ctx.set_pc(target);
        Ok(())
    }

    /// Decide what an indirect call through a runtime-computed address means.
    ///
    /// `state` is this thread's, read once by the caller: the fast path needs it for
    /// the cache and the slow one for the redirect flag, and reading it here as well
    /// would be a second `pthread_getspecific` per call.
    fn dispatch_indirect<C: Guest>(
        &self,
        ctx: &mut C,
        state: Option<&crate::thread::ThreadState>,
    ) -> Result<Redirect, VmError> {
        let callee = ctx.imported_function_va;
        let resume = ctx.pc();

        // Where this address went last time, which is where it goes now. Ahead of
        // every lookup below because it stands in for all four of them - see
        // [`crate::dispatch`].
        if let Some(known) = state
            && let Some(target) = known.indirect().get(callee)
        {
            crate::stats::record_dispatch(true);
            self.enter_guest_callee(target, resume, ctx, state)?;
            return Ok(Redirect::Call);
        }
        crate::stats::record_dispatch(false);

        // A pointer read out of an import slot: the same host function the
        // import would have reached, so service it identically.
        if let Some(site) = self.program.import_at(callee) {
            return self.service_site_as(site, ctx, false, state);
        }

        // One of our own thunks, handed out earlier and now called by the guest
        // through a variable.
        let target = self.guest_behind_thunk(callee).unwrap_or(callee);

        if self.program.is_guest_address(target) {
            self.enter_guest_callee(target, resume, ctx, state)?;
            // Only this verdict is remembered, and only once it has been reached the
            // long way round.
            if state.is_some_and(|s| s.indirect().put(callee, target)) {
                crate::stats::record_dispatch_eviction();
            }
            return Ok(Redirect::Call);
        }

        // A host address the guest *loaded from an import slot* and then called
        // through a register, rather than at a `call` site the lifter could
        // match - a descriptor `tls::register` declined still calls its
        // `__tlv_bootstrap` this way.
        if let Some(site) = self.program.import_by_target(callee) {
            // A host pointer that reached the guest by neither of the routes
            // [`crate::trampoline`] substitutes - not out of a slot, not out of
            // `dlsym`, but returned by some host function the guest then called
            // through.
            if let Some(stub) = crate::trampoline::for_site(site) {
                self.enter_guest_callee(stub, resume, ctx, state)?;
                return Ok(Redirect::Call);
            }
            // `service_site_as`, not `call_site`.
            return self.service_site_as(site, ctx, false, state);
        }

        // A host `IMP` the runtime handed the guest, called as a function.
        if let Some(imp) = crate::objc::dispatch::host_imp(callee) {
            if let Some(state) = state {
                state.took_redirect();
                state.set_entered_by_jump(false);
            }
            let mut mem = &self.view;
            imp.call(self, ctx, &mut mem)?;
            return Ok(state.map_or(Redirect::None, |s| s.take_redirect()));
        }

        if let Some(state) = state {
            state.took_redirect();
            state.set_entered_by_jump(false);
        }
        let mut mem = &self.view;
        if let Some(called) = crate::objc::dispatch::call_host_block(self, ctx, &mut mem, callee) {
            called?;
            return Ok(state.map_or(Redirect::None, |s| s.take_redirect()));
        }

        Err(VmError::UnknownIndirectCall { callee, resume })
    }

    /// A native arm64 address that re-enters the guest at `guest_va`, whose code a
    /// worker lifts ahead of its first call.
    ///
    /// The generic trampoline forwards six integer and eight floating-point registers
    /// because a bare function pointer says nothing about its own shape.
    pub fn typed_thunk_for(
        &self,
        guest_va: u64,
        signature: crate::thunk::ThunkSignature,
    ) -> Result<u64, VmError> {
        let host = self.typed_thunk(guest_va, signature)?;
        // Handing the pointer out is a hint, not a call: the callback may run much
        // later or never (a destructor `__cxa_atexit` holds until exit).
        self.lift_hinted(guest_va);
        Ok(host)
    }

    fn typed_thunk(
        &self,
        guest_va: u64,
        signature: crate::thunk::ThunkSignature,
    ) -> Result<u64, VmError> {
        // A generic thunk is not ABI-compatible, and a guest address may be
        // used with more than one callback prototype. Typed thunks are not in
        // the published view, but a read lock does not stall other readers.
        let cached = self
            .thunks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .typed_host_for(guest_va, &signature);
        if let Some(existing) = cached {
            return Ok(existing);
        }
        // Built outside the lock; a thread that lost the race to insert
        // drops its copy, which nothing has seen yet.
        let thunk = crate::thunk::build_typed(guest_va, signature.clone())?;
        let mut table = self.thunks.write().unwrap_or_else(|e| e.into_inner());
        let (host, kept) = table.insert_typed(signature, thunk);
        if kept {
            self.publish_thunk_view(&table);
        }
        Ok(host)
    }

    pub fn thunk_for(&self, guest_va: u64) -> Result<u64, VmError> {
        let host = self.thunk(guest_va)?;
        // As for typed thunks: a hint, which a worker acts on.
        self.lift_hinted(guest_va);
        Ok(host)
    }

    fn thunk(&self, guest_va: u64) -> Result<u64, VmError> {
        if let Some(existing) = self.host_thunk_for(guest_va) {
            return Ok(existing);
        }
        // As for typed thunks: built outside the lock, and the first one
        // inserted is the one every caller gets.
        let thunk = crate::thunk::build(guest_va)?;
        Ok(self.insert_thunk(thunk))
    }

    /// Lift the code at `guest_va` if it is not already, ignoring a failure: the
    /// call that reaches it reports the same failure where it can be raised.
    pub(crate) fn lift_now(&self, guest_va: u64) {
        if let Ok((_, Some(_))) = self.cache.get_or_lift_fresh(&self.program, guest_va) {
            self.queue_upgrade(guest_va, false);
        }
    }

    /// Recompile the code lifted for `guest_va` at the run's own level, on a worker,
    /// if it was lifted provisionally. See [`crate::jit::tiered`].
    fn queue_upgrade(&self, guest_va: u64, ran: bool) {
        if let Some(vm) = self.as_published()
            && let Some(code) = self.cache.provisional(guest_va)
        {
            crate::prelift::upgrade(vm, guest_va, ran, code);
        }
    }

    /// Replace the provisional translation lifted for `guest_va`, if there is one,
    /// with one compiled at the run's own level. What a worker does for
    /// [`queue_upgrade`](Self::queue_upgrade).
    pub fn upgrade(&self, guest_va: u64) {
        self.cache.upgrade(&self.program, guest_va);
    }

    /// The code cache's locks, held across a fork; see [`crate::fork`].
    pub(crate) fn hold_cache_for_fork(&'static self) -> crate::cache::ForkHold {
        self.cache.hold_for_fork()
    }

    /// Whether the translation lifted for `guest_va` is still provisional.
    pub fn is_provisional(&self, guest_va: u64) -> bool {
        self.cache.is_provisional(guest_va)
    }

    /// Lift provisionally from now on, when [`crate::jit::tiered`] says to. Publishing
    /// the VM does this, since that is what gives upgrades a worker to run on.
    pub fn start_tiering(&self) {
        self.cache.start_tiering();
    }

    /// Lift the code at `guest_va`, `depth` hops from code that ran, unless it is
    /// translated or being translated already. Called by [`crate::prelift`]'s workers.
    pub(crate) fn lift_ahead(&self, guest_va: u64, depth: usize) {
        if self.cache.has_or_lifting(guest_va) || !self.lifts_ahead_at(guest_va, depth) {
            return;
        }
        if let Some((lifted, fresh)) = self.cache.lift_ahead(&self.program, guest_va) {
            self.lift_successors(&lifted, &fresh, depth + 1);
            self.queue_upgrade(guest_va, false);
        }
    }

    /// Queue the constant targets `lifted` can leave for, `depth` hops from code
    /// that ran, to be lifted ahead on workers - and where the calls it ends at
    /// return to, which continue the code `lifted` came from and so are as near as it.
    fn lift_successors(
        &self,
        lifted: &crate::cache::Translation,
        fresh: &crate::cache::Fresh,
        depth: usize,
    ) {
        let Some(vm) = self.as_published() else {
            return;
        };
        if depth > crate::prelift::ahead_depth() {
            return;
        }
        // Lock-free: a worker's `lift_ahead` checks again, claims included.
        let returns = fresh
            .returns
            .iter()
            .copied()
            .filter(|&target| !self.cache.is_translated(target));
        crate::prelift::ahead(vm, returns, (depth - 1).max(1));
        let targets = lifted
            .link_sites
            .iter()
            .filter(|site| site.kind == microlift::core::link::LinkSiteKind::StaticEdge)
            .map(|site| site.target)
            .filter(|&target| !self.cache.is_translated(target));
        crate::prelift::ahead(vm, targets, depth);
    }

    /// Whether a lift ahead `depth` hops from code that ran may translate `guest_va`:
    /// never an import, which the run loop services rather than lifts, and code the
    /// guest wrote only one hop from code that ran, which is code the guest finished
    /// writing; further out it may be memory the guest is still filling.
    fn lifts_ahead_at(&self, guest_va: u64, depth: usize) -> bool {
        let written = crate::shims::vmmap::contains(guest_va);
        let reachable = match written {
            true => depth <= 1,
            false => self.program.code_image(guest_va).is_some(),
        };
        reachable
            && self.program.import_at(guest_va).is_none()
            && self.program.import_by_target(guest_va).is_none()
    }

    /// Lift the code at `guest_va` on a worker, as a lift ahead of one hop, or not at
    /// all if this VM is not the process's published one: its first call lifts it.
    fn lift_hinted(&self, guest_va: u64) {
        // A callback can be passed on every call. Avoid waking a worker
        // just to have it find the translation already in the cache.
        if let Some(vm) = self.as_published()
            && !self.cache.is_translated(guest_va)
        {
            crate::prelift::ahead(vm, std::iter::once(guest_va), 1);
        }
    }

    /// Lift the code at `guest_va` on a worker, or now if this VM is not the
    /// process's published one and so cannot be handed to another thread.
    fn lift_soon(&self, guest_va: u64) {
        match self.as_published() {
            Some(vm) => crate::prelift::expect(vm, [guest_va]),
            None => self.lift_now(guest_va),
        }
    }

    /// This VM, if it is the process's published one: only that one can be handed to
    /// [`crate::prelift`]'s workers.
    fn as_published(&self) -> Option<&'static Vm> {
        crate::thunk::published().filter(|vm| std::ptr::eq(*vm, self))
    }

    /// How many host thunks exist, including typed variants of one guest address.
    pub fn thunks(&self) -> usize {
        self.thunks.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Whether `va` is a thunk this VM handed out.
    pub fn guest_behind_thunk(&self, va: u64) -> Option<u64> {
        self.ask_thunks(|view| view.guest_for(va), |table| table.guest_for(va))
    }

    /// The thunk already built for a guest address, if there is one.
    fn host_thunk_for(&self, guest_va: u64) -> Option<u64> {
        self.ask_thunks(
            |view| view.host_for(guest_va),
            |table| table.host_for(guest_va),
        )
    }

    /// Ask the published snapshot, and fall back to the lock only when a miss might be
    /// stale.
    ///
    /// The published half is what every indirect call consults; see
    /// [`crate::thunk::ThunkView`] for why a miss cannot simply be believed.
    fn ask_thunks(
        &self,
        from_view: impl Fn(&crate::thunk::ThunkView) -> Option<u64>,
        from_table: impl Fn(&ThunkTable) -> Option<u64>,
    ) -> Option<u64> {
        let published = self.thunk_view.load(Ordering::Acquire);
        if !published.is_null() {
            // SAFETY: the pointer was leaked by `publish_thunks` and is never
            // freed, so it stays valid for the life of the process.
            let view = unsafe { &*published };
            if let Some(hit) = from_view(view) {
                return Some(hit);
            }
            if view.count == self.thunk_count.load(Ordering::Acquire) {
                return None;
            }
        } else if self.thunk_count.load(Ordering::Acquire) == 0 {
            // Nothing has ever crossed outward, which is the whole answer for a
            // program that hands the host no function pointers at all.
            return None;
        }
        from_table(&self.thunks.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Add a thunk and republish the snapshot, both under the one lock.
    fn insert_thunk(&self, thunk: crate::thunk::Thunk) -> u64 {
        let mut table = self.thunks.write().unwrap_or_else(|e| e.into_inner());
        let (host, kept) = table.insert(thunk);
        if kept {
            self.publish_thunk_view(&table);
        }
        host
    }

    fn publish_thunk_view(&self, table: &ThunkTable) {
        let view = Box::leak(Box::new(table.view()));
        let count = view.count;
        self.thunk_view.store(view, Ordering::Release);
        // After the view, so a reader that sees this count has already had the
        // chance to see the view that produced it.
        self.thunk_count.store(count, Ordering::Release);
        // An address that meant nothing a moment ago is now a thunk. See
        // [`crate::dispatch::invalidate`].
        crate::dispatch::invalidate();
    }

    /// Record an error raised inside a host->guest callback, on the thread it happened
    /// on.
    pub(crate) fn set_pending(&self, err: VmError) {
        let Some(state) = crate::thread::current() else {
            return;
        };
        let mut slot = state.pending.borrow_mut();
        if slot.is_none() {
            if !matches!(err, VmError::ThreadExit { .. }) {
                say(&err);
            }
            *slot = Some(err);
        }
    }

    /// Take whatever error a callback left behind on this thread.
    pub fn take_pending(&self) -> Option<VmError> {
        crate::thread::current().and_then(|s| s.pending.borrow_mut().take())
    }
}

impl crate::exec::Execution for Vm {
    fn engine(&self) -> crate::exec::Engine {
        crate::exec::Engine::Emulated(guest::arch())
    }

    fn report(&self) -> &machish::report::LinkReport {
        &self.program.report
    }

    fn main_args(&self) -> (u64, u64, u64, u64) {
        Vm::main_args(self)
    }

    fn call(&self, entry: u64, args: &[u64]) -> Result<u64, VmError> {
        Vm::call(self, entry, args)
    }

    /// The emulated backend extends the snapshot this `Vm` holds. No
    /// `rewrite_refs` pass: a send from an emulated image is intercepted and
    /// `dispatch` translates the receiver, so the guest's own class references
    /// never have to hold a host pointer.
    fn objc_realizer(&self) -> &dyn crate::objc::Realizer {
        self
    }

    fn realize_loaded_objc(&self, report: &machish::report::LinkReport) -> Result<(), VmError> {
        match self.objc() {
            // Registered classes: extend that runtime, selectors included.
            Some(_) => Vm::register_loaded_objc(self, report),
            // A program with no Objective-C of its own never registered, so
            // there is no runtime to extend and no class of the program's a
            // loaded image could subclass. The selectors are still its own.
            None => crate::objc::unique_loaded_selectors(self, report).map(|_| ()),
        }
    }

    fn run_loaded_load_methods(
        &self,
        report: &machish::report::LinkReport,
    ) -> Result<usize, VmError> {
        Vm::run_loaded_load_methods(self, report)
    }

    fn expect_calls(&self, entries: &[u64]) {
        if let Some(vm) = self.as_published() {
            crate::prelift::expect(vm, entries.iter().copied());
        }
    }

    fn prepare(&self) -> Result<(), VmError> {
        // Another task's `vm_protect` and `vm_write` reach this one's memory
        // from the service handler, past the shims, and an unmap by any route
        // takes away memory the code cache reads: they keep its books through
        // these instead.
        crate::smc::warm();
        if crate::jit::fp_environment().is_native() {
            darwin::signal::enter_handlers_in_default_fp_modes();
        }
        darwin::mach::local::set_protect_hook(crate::shims::vmmap::protect_hook);
        darwin::mach::local::set_write_hook(crate::smc::before_write);
        darwin::vmmap::set_readability_hooks(crate::smc::revoke, crate::smc::restore);
        // The sampler and the overlay, neither of which a host without Mach and
        // Metal has. See the module list in `lib.rs`.
        #[cfg(target_os = "macos")]
        {
            crate::profile::start();
            crate::stats::start_fps_reporter();
            crate::gui::install();
            crate::shims::machthread::warm();
        }
        let objc = self.register_objc()?;
        // `+load` before the C constructors of the same image, which is dyld's
        // order and the one a program that uses both depends on.
        crate::objc::call_load_methods(self, objc)?;
        Ok(())
    }

    fn enter_main(&self) -> Result<u64, VmError> {
        let entry = self
            .program
            .entry()
            .ok_or(VmError::NoCode { pc: 0, from: None })?;
        // Which of the two entry-point encodings the root image used decides how it
        // is reached, and the difference is not cosmetic.
        if self.program.entry_reads_stack() {
            let sp = self.kernel_sp().expect(
                "an LC_UNIXTHREAD program starts on the stack its arguments were laid out on",
            );
            return with_guest!(C => self.jump_to(entry, C::new(), sp)).map(|r| r.int[0]);
        }
        let (argc, argv, envp, apple) = Vm::main_args(self);
        Vm::call(self, entry, &[argc, argv, envp, apple])
    }
}

impl crate::objc::Realizer for Vm {
    fn report(&self) -> &machish::report::LinkReport {
        &self.program.report
    }

    fn memory(&self) -> Box<dyn crate::abi::GuestMemory + '_> {
        Box::new(&self.view)
    }

    fn is_guest_address(&self, va: u64) -> bool {
        self.program.is_guest_address(va)
    }

    fn call(&self, f: u64, args: &[u64]) -> Result<u64, VmError> {
        Vm::call(self, f, args)
    }

    /// A trampoline built from the method's own type encoding, which is what
    /// makes this callback different from every other one: a host caller enters
    /// guest code through it. The untyped thunk is the fallback, and what it
    /// cannot carry is reported rather than silently dropped.
    fn imp_for(
        &self,
        m: &machish::extensions::objc::ObjcMethod,
    ) -> Result<(u64, Option<&'static str>), &'static str> {
        let typed = crate::objc::thunk_signature(m).and_then(|signature| {
            self.typed_thunk(m.imp, signature)
                .map_err(|_| "a host->guest thunk could not be built")
        });
        let imp = match typed {
            Ok(imp) => (imp, None),
            Err(reason) => (
                self.thunk(m.imp)
                    .map_err(|_| "a host->guest thunk could not be built")?,
                Some(reason),
            ),
        };
        // Realization only hands the method out; its first call needs it lifted.
        self.lift_soon(m.imp);
        Ok(imp)
    }

    /// The guest's own `objc_class`: a send to it is intercepted, and
    /// `crate::objc::dispatch` is what turns it into the registered one.
    fn class_value(&self, _rt: &crate::objc::ObjcRuntime, guest_va: u64) -> u64 {
        guest_va
    }
}

/// What a guest-held function pointer is on its way out to host code.
enum Outbound {
    /// Already callable by the host, and passed as it is.
    Host(u64),
    /// Guest code, which needs a thunk of the callee's chosen kind.
    Guest(u64),
}

impl Vm {
    /// Classify a pointer for [`crate::abi::Callbacks::substitute`] and its typed twin,
    /// so both apply the same rules.
    fn outbound(&self, va: u64) -> Outbound {
        if va == 0 {
            return Outbound::Host(0);
        }
        // A thunk the guest read back out of host-visible state. Its guest
        // target is what gets a thunk again: the one it came from may have a
        // different ABI from the one this callee calls through.
        if let Some(guest) = self.guest_behind_thunk(va) {
            return Outbound::Guest(guest);
        }
        // One of this runtime's own import stubs, which the guest is holding
        // because a slot it loaded was substituted for one.
        if let Some(host) = crate::trampoline::host_behind(va) {
            return Outbound::Host(host);
        }
        // Not guest code: a host pointer the guest is handing back, which the
        // host may compare against one it gave out.
        if !self.program.is_guest_address(va) {
            return Outbound::Host(va);
        }
        Outbound::Guest(va)
    }
}

fn thunk_refusal(symbol: &str, e: VmError) -> AbiError {
    AbiError::Refused {
        symbol: symbol.to_string(),
        reason: match e {
            VmError::Thunk { .. } => "a host->guest thunk could not be built",
            _ => "the guest function pointer could not be made callable",
        },
    }
}

impl crate::abi::Callbacks for Vm {
    fn guest_target(&self, va: u64) -> Option<u64> {
        match self.outbound(va) {
            Outbound::Guest(guest) => Some(guest),
            Outbound::Host(_) => None,
        }
    }

    fn substitute(&self, symbol: &str, va: u64) -> Result<u64, AbiError> {
        match self.outbound(va) {
            Outbound::Host(host) => Ok(host),
            Outbound::Guest(guest) => self.thunk_for(guest).map_err(|e| thunk_refusal(symbol, e)),
        }
    }

    fn substitute_typed(
        &self,
        symbol: &str,
        va: u64,
        signature: crate::thunk::ThunkSignature,
    ) -> Result<u64, AbiError> {
        match self.outbound(va) {
            Outbound::Host(host) => Ok(host),
            Outbound::Guest(guest) => self
                .typed_thunk_for(guest, signature)
                .map_err(|e| thunk_refusal(symbol, e)),
        }
    }

    /// A thunk handed back by host code becomes the guest pointer it stands for.
    fn unsubstitute(&self, va: u64) -> u64 {
        self.guest_behind_thunk(va).unwrap_or(va)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The binary search must agree with the linear scan it replaced, including on the
    /// two cases a `partition_point` is easy to get wrong.
    #[test]
    fn a_region_is_found_by_search_wherever_a_scan_would_find_it() {
        // Deliberately out of order on the way in, because `new` is what sorts
        // them and a caller has never been asked to.
        let ranges = vec![0x3000..0x3100, 0x1000..0x1100, 0x2000..0x2400];
        let view = GuestView::new(ranges.clone());
        for va in (0x0fff..0x3200u64).step_by(1) {
            let scan = ranges.iter().any(|r| r.contains(&va));
            assert_eq!(view.contains(va), scan, "disagreed at {va:#x}");
        }
        // And the ends specifically, spelled out so a regression names itself.
        assert!(view.contains(0x1000), "a region includes its start");
        assert!(!view.contains(0x1100), "a region excludes its end");
        assert!(!view.contains(0x0fff));
    }

    /// Finding the region `va` is in is not the same as the whole span fitting inside
    /// it.
    #[test]
    fn a_span_that_runs_past_its_region_does_not_count_as_inside_one() {
        let view = GuestView::new(vec![0x1000..0x1100, 0x4000..0x4100]);
        let fits = |va: u64, len: u64| view.region_of(va).is_some_and(|r| va + len <= r.end);
        assert!(
            fits(0x10f8, 8),
            "eight bytes at 0x10f8 end exactly at 0x1100"
        );
        assert!(!fits(0x10f8, 9), "nine run past the end of the region");
        // And a span may not bridge two regions, however close they look in a
        // sorted list.
        assert!(!fits(0x10ff, 0x2f02));
    }
}
