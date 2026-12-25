//! Guest processes: fork, posix_spawn, exec, exit and wait, all inside the
//! one VM, as docs/design/hypervisor-processes.md lays out. The host
//! process never forks: a new guest process gets its own address space
//! (page tables and ASID) in the VM, its own descriptor table and working
//! directory, and threads that are new host threads. Its pid is that of a
//! stub host process (`crate::stub`), which ends with its status.
//!
//! FIXME (ACCURACY): Mach port names, the task port, umask, resource limits
//! and credentials are still the companion's, shared by every guest process.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::fd::{FdTable, HostFd, Kind};
use crate::hvf::sys;
use crate::kernel::{COMMPAGE_BASE, COMMPAGE_RO_BASE, Kernel, Process, PthreadLayout, Stop};
use crate::signal::{Disposition, ThreadSignals};
use crate::suspend::UserState;
use crate::syscall::{Args, EJUSTRETURN, SysResult, copy_in, copy_out};

/// Upper bound on argument and environment strings, like xnu's `ARG_MAX`.
const ARG_MAX: usize = 1 << 20;
const MAXPATHLEN: usize = 1024;
/// The commpages' extent, shared by every process.
const COMMPAGE_SIZE: u64 = 0x4000;
/// What an orphan's parent becomes: launchd, which reaps it.
const LAUNCHD_PID: i32 = 1;
/// `O_SEARCH`: open a directory to search it, as `chdir` needs.
const O_SEARCH: i32 = 0x4000_0000 | libc::O_DIRECTORY;
/// The exit status of a process that crashed in the companion, as the
/// companion itself exits with when the guest crashes.
const CRASH_EXIT_CODE: i32 = 134;
/// What a forked child's stub is called on the host.
const FORKED_STUB_NAME: &str = "(forked guest)";

/// `wait4` and `waitid` options and `waitid` id types.
const WNOHANG: i32 = 0x1;
const WUNTRACED: i32 = 0x2;
const WEXITED: i32 = 0x4;
const WSTOPPED: i32 = 0x8;
const WCONTINUED: i32 = 0x10;
const WNOWAIT: i32 = 0x20;
const P_ALL: u32 = 0;
const P_PID: u32 = 1;
const P_PGID: u32 = 2;
/// `user64_siginfo_t` for `waitid`: signo, errno, code, pid, uid, status.
const SIGINFO_SIZE: usize = 104;
const CLD_EXITED: i32 = 1;
const CLD_KILLED: i32 = 2;

const SIGKILL: i32 = 9;
const SIGCHLD: i32 = 20;

/// A wait status, as `wait4` reports it.
pub fn exited(code: i32) -> i32 {
    (code & 0xff) << 8
}

pub fn signaled(signo: i32) -> i32 {
    signo & 0x7f
}

fn term_signal(status: i32) -> i32 {
    status & 0x7f
}

/// The working directory of a guest process. Each guest thread is a host
/// thread, which is pointed at its process's directory with
/// `pthread_fchdir_np` before its next syscall whenever the directory
/// changed, so relative paths resolve as the guest expects. `None` is the
/// companion's own working directory, which no guest call changes.
#[derive(Default)]
pub struct Cwd {
    generation: AtomicU64,
    dir: Mutex<Option<Arc<HostFd>>>,
}

/// Generations of working directories ever set, so each is unique.
static NEXT_CWD_GENERATION: AtomicU64 = AtomicU64::new(1);
/// A thread's generation when it set a directory of its own
/// (`__pthread_fchdir`), which its process's changes do not override.
pub const OWN_CWD: u64 = u64::MAX;
/// A thread's generation when it must be pointed at its process's directory.
pub const STALE_CWD: u64 = u64::MAX - 1;

impl Cwd {
    /// A child's: the same directory.
    fn inherit(&self) -> Cwd {
        Cwd {
            generation: AtomicU64::new(self.generation.load(Ordering::Acquire)),
            dir: Mutex::new(self.dir.lock().unwrap().clone()),
        }
    }

    fn set(&self, dir: Arc<HostFd>) {
        *self.dir.lock().unwrap() = Some(dir);
        self.generation.store(
            NEXT_CWD_GENERATION.fetch_add(1, Ordering::Relaxed),
            Ordering::Release,
        );
    }

    fn dir(&self) -> Option<Arc<HostFd>> {
        self.dir.lock().unwrap().clone()
    }
}

unsafe extern "C" {
    fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
}

/// Point the calling host thread at its process's working directory if
/// that changed since it last was.
pub fn apply_cwd(k: &mut Kernel) {
    let generation = k.process.cwd.generation.load(Ordering::Acquire);
    if generation == k.cwd_generation || k.cwd_generation == OWN_CWD {
        return;
    }
    let fd = k.process.cwd.dir().map_or(-1, |d| d.raw());
    // SAFETY: a live directory descriptor, or -1 for the process's own.
    unsafe { pthread_fchdir_np(fd) };
    k.cwd_generation = generation;
}

/// A child as its parent sees it.
struct Child {
    pid: i32,
    /// Its wait status and process group, once it has exited.
    zombie: Option<(i32, i32)>,
}

struct FamilyState {
    ppid: i32,
    pgid: i32,
    sid: i32,
    children: Vec<Child>,
    /// The wait status the process exits with, once it does.
    status: Option<i32>,
    /// Its creation failed: no parent waits for it.
    stillborn: bool,
}

/// A process's place among the others: parent, group, session, children.
pub struct Family {
    state: Mutex<FamilyState>,
    /// Signalled when a child exits.
    child_exited: Condvar,
    /// Set once the process's resources are gone.
    finished: AtomicBool,
}

impl Family {
    fn new(ppid: i32, pgid: i32, sid: i32) -> Self {
        Family {
            state: Mutex::new(FamilyState {
                ppid,
                pgid,
                sid,
                children: Vec::new(),
                status: None,
                stillborn: false,
            }),
            child_exited: Condvar::new(),
            finished: AtomicBool::new(false),
        }
    }

    /// The first guest process's: the companion's own place on the host.
    pub fn initial() -> Self {
        // SAFETY: no pointer arguments.
        unsafe { Family::new(libc::getppid(), libc::getpgrp(), libc::getsid(0)) }
    }

    fn lock(&self) -> MutexGuard<'_, FamilyState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn pgid(&self) -> i32 {
        self.lock().pgid
    }
}

/// Every live guest process, by pid. Never held while taking a family lock,
/// which is held while looking processes up.
static TABLE: Mutex<BTreeMap<i32, Arc<Process>>> = Mutex::new(BTreeMap::new());
/// The first process's pid and, once it exits, its wait status, which the
/// companion exits with once the last process has.
static INITIAL: Mutex<(i32, Option<i32>)> = Mutex::new((0, None));

pub fn register(process: &Arc<Process>) {
    let mut table = TABLE.lock().unwrap();
    if table.is_empty() {
        INITIAL.lock().unwrap().0 = process.pid;
    }
    table.insert(process.pid, process.clone());
}

/// Every live guest process.
pub fn all() -> Vec<Arc<Process>> {
    TABLE.lock().unwrap().values().cloned().collect()
}

pub(crate) fn lookup(pid: i32) -> Option<Arc<Process>> {
    TABLE.lock().unwrap().get(&pid).cloned()
}

fn is_initial(process: &Process) -> bool {
    INITIAL.lock().unwrap().0 == process.pid
}

/// A NULL-terminated guest array of C strings.
fn strings(k: &Kernel, mut at: u64) -> Result<Vec<Vec<u8>>, i32> {
    let mut out = Vec::new();
    let mut total = 0;
    let mut space = k.space();
    while at != 0 {
        let ptr = space.read_u64(at).map_err(|_| libc::EFAULT)?;
        if ptr == 0 {
            break;
        }
        let s = space.read_cstr(ptr, ARG_MAX).map_err(|_| libc::EFAULT)?;
        total += s.len() + 1;
        if total > ARG_MAX {
            return Err(libc::E2BIG);
        }
        out.push(s);
        at += 8;
    }
    Ok(out)
}

fn guest_path(k: &Kernel, at: u64) -> Result<String, i32> {
    let path = k
        .space()
        .read_cstr(at, MAXPATHLEN)
        .map_err(|_| libc::EFAULT)?;
    String::from_utf8(path).map_err(|_| libc::ENOENT)
}

fn exec_errno(e: &crate::exec::ExecError) -> i32 {
    use crate::exec::ExecError;
    match e {
        ExecError::Io(_, e) => e.raw_os_error().unwrap_or(libc::EIO),
        // A Mach-O for other processors, which a shell must not take for a script.
        ExecError::Macho(
            _,
            machish::Error::NoMatchingSlice { .. } | machish::Error::WrongCpuType { .. },
        ) => libc::EBADARCH,
        ExecError::Macho(..)
        | ExecError::BadScript(_)
        | ExecError::NoDynamicLinker
        | ExecError::NoEntryPoint => libc::ENOEXEC,
        ExecError::Stack => libc::ENOMEM,
    }
}

/// `execve(path, argv, envp)`: replace this guest's image in place. On
/// success it does not return; the thread starts over in the new image.
pub(crate) fn execve(k: &mut Kernel, a: &Args) -> SysResult {
    let path = guest_path(k, a.x[0])?;
    let argv = strings(k, a.x[1])?;
    let envp = strings(k, a.x[2])?;
    let program = open_program(k, &path, &argv)?;
    exec_in_place(k, &path, &program, &envp)
}

/// Read what `path` runs, failing as exec does before it gives up the old image.
fn open_program(k: &Kernel, path: &str, argv: &[Vec<u8>]) -> Result<crate::exec::Program, i32> {
    crate::exec::Program::open(path, argv).map_err(|e| {
        if k.options().trace_syscalls {
            eprintln!("[hv] exec of {path} failed: {e}");
        }
        exec_errno(&e)
    })
}

/// End the process's threads other than the calling one, and forget the
/// thread pools they served, as xnu does before it replaces an image. One
/// still in a host call could write its results into the new image, so this
/// returns only once they are gone.
fn end_other_threads(k: &mut Kernel) -> Result<(), i32> {
    const KICK_PERIOD: std::time::Duration = std::time::Duration::from_millis(1);
    const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(10);
    let process = k.process.clone();
    if process.execing.swap(true, Ordering::SeqCst) {
        // The other exec ends this thread before it can look at the error.
        return Err(libc::EINTR);
    }
    crate::kevent::stop_watcher(&process);
    crate::workloop::stop_watcher(&process);
    let gone = k.wait(|k| {
        let start = std::time::Instant::now();
        while process.threads.load(Ordering::Acquire) > 1 {
            if process.is_exiting() || start.elapsed() > GIVE_UP {
                return false;
            }
            // Again each time: a thread may be starting another, or be
            // between its own check and a host wait.
            crate::suspend::end_others(process.pid, &k.control);
            process.workq.wake_all();
            crate::workloop::wake_all(&process);
            {
                let _family = process.family.lock();
                process.family.child_exited.notify_all();
            }
            std::thread::sleep(KICK_PERIOD);
        }
        true
    });
    if !gone {
        if !process.is_exiting() {
            eprintln!(
                "rosemary-hv: pid {}: exec could not end the other threads",
                process.pid
            );
            request_exit(&process, signaled(SIGKILL));
        }
        return Err(EJUSTRETURN);
    }
    process.workq.reset();
    process.workloops.reset();
    Ok(())
}

fn exec_in_place(
    k: &mut Kernel,
    path: &str,
    program: &crate::exec::Program,
    envp: &[Vec<u8>],
) -> SysResult {
    end_other_threads(k)?;
    crate::task_port::retire(k.process.pid);
    // FIXME (ACCURACY): Mach port rights survive, since every guest process
    // shares the companion's port names.
    k.process.fds.lock().unwrap().close_on_exec();
    let image = {
        let mut space = k.space();
        space.unmap_all_except(&[COMMPAGE_BASE, COMMPAGE_RO_BASE]);
        *k.process.shared_region.lock().unwrap() = None;
        *k.process.pthread.lock().unwrap() = PthreadLayout::default();
        k.process.signals.reset_caught();
        crate::exec::exec(&mut space, program, envp)
    };
    let image = match image {
        Ok(image) => image,
        // Past the point of no return: the old image is gone.
        Err(e) => {
            eprintln!("rosemary-hv: exec of {path} failed: {e}");
            request_exit(&k.process, signaled(SIGKILL));
            return Err(EJUSTRETURN);
        }
    };
    k.process.record_exec(program, &image);
    if k.options().trace_syscalls {
        eprintln!("[hv] exec {path}: pc {:#x}, sp {:#x}", image.pc, image.sp);
    }
    k.signals.reset_for_exec();
    k.is_main = true;
    k.workq = None;
    k.process.execing.store(false, Ordering::SeqCst);
    k.restart_user(image.pc, image.sp);
    Err(EJUSTRETURN)
}

/// The registers a thread carries into a forked child.
struct ThreadImage {
    user: UserState,
    tpidr: u64,
    tpidrro: u64,
    actlr: u64,
}

impl ThreadImage {
    fn capture(k: &Kernel) -> Self {
        ThreadImage {
            user: UserState::capture(&k.vcpu),
            tpidr: k.vcpu.sys(sys::TPIDR_EL0),
            tpidrro: k.vcpu.sys(sys::TPIDRRO_EL0),
            actlr: k.vcpu.sys(sys::ACTLR_EL1),
        }
    }

    fn restore(&self, k: &mut Kernel) {
        self.user.restore(&k.vcpu);
        k.vcpu.set_sys(sys::TPIDR_EL0, self.tpidr);
        k.vcpu.set_sys(sys::TPIDRRO_EL0, self.tpidrro);
        // The vCPU may refuse TSO, as the parent's would have.
        let _ = k.vcpu.try_set_sys(sys::ACTLR_EL1, self.actlr);
    }
}

/// Make a process with `space`, `fds` and the rest from `parent`, stood
/// for on the host by `stub`, and enter it in the table as `parent`'s child.
fn new_child(
    parent: &Arc<Process>,
    space: crate::space::GuestSpace,
    fds: FdTable,
    (stub, relay): (crate::stub::Stub, crate::relay::Relay),
    signals: crate::signal::Actions,
) -> Arc<Process> {
    let pid = stub.pid();
    let (pgid, sid) = {
        let family = parent.family.lock();
        (family.pgid, family.sid)
    };
    let mut process = Process::new(
        space,
        parent.options,
        pid,
        parent.timebase_offset(),
        parent.commpage(),
        fds,
        Family::new(parent.pid, pgid, sid),
    );
    process.cwd = parent.cwd.inherit();
    process.priority = parent.priority.inherit();
    process.signals = signals;
    *process.pthread.lock().unwrap() = *parent.pthread.lock().unwrap();
    *process.code_identity.get_mut().unwrap() = *parent.code_identity.lock().unwrap();
    *process.all_image_info.get_mut().unwrap() = *parent.all_image_info.lock().unwrap();
    process.dtrace = parent.dtrace.inherit();
    process.reclaim = parent.reclaim.inherit();
    let process = Arc::new(process);
    let weak = Arc::downgrade(&process);
    // A stub that cannot report signals still holds the pid and status.
    if let Err(e) = stub.forward_signals(move |signo| {
        if let Some(process) = weak.upgrade() {
            signal_from_host(&process, signo);
        }
    }) {
        eprintln!("[hv] signals sent to pid {pid} will not reach it: errno {e}");
    }
    *process.stub.lock().unwrap() = Some(stub);
    let _ = process.relay.set(relay);
    parent
        .family
        .lock()
        .children
        .push(Child { pid, zombie: None });
    register(&process);
    process
}

/// Run `process`'s first thread on a new host thread: `setup` prepares it
/// there, and its result is returned before the thread runs guest code.
fn start_thread(
    k: &mut Kernel,
    process: Arc<Process>,
    setup: impl FnOnce(&mut Kernel) -> Result<(), i32> + Send + 'static,
) -> Result<(), i32> {
    let (started, result) = mpsc::channel::<Result<(), i32>>();
    let child = process.clone();
    let spawned = std::thread::Builder::new()
        .name("guest thread".into())
        .spawn(move || {
            // Dropping `started` tells the parent there is no such thread.
            let Ok(mut thread) = Kernel::new_thread(process) else {
                return;
            };
            thread.is_main = true;
            apply_cwd(&mut thread);
            if let Err(e) = setup(&mut thread) {
                thread.process.family.lock().stillborn = true;
                request_exit(&thread.process, exited(CRASH_EXIT_CODE));
                let _ = started.send(Err(e));
                return;
            }
            let _ = started.send(Ok(()));
            let stop = thread.run();
            end_thread(&mut thread, stop);
        });
    // Restoring ACTLR_EL1 in a forked child needs a vCPU before it can reply.
    if spawned.is_ok()
        && let Ok(result) = k.wait(|_| result.recv())
    {
        return result;
    }
    // No guest thread was made to free what the child holds as it ends.
    child.family.lock().stillborn = true;
    request_exit(&child, exited(CRASH_EXIT_CODE));
    finish_process(k, child);
    Err(libc::EAGAIN)
}

/// `fork()` (and `vfork()`, which may be a fork): a child process with a
/// copy-on-write copy of this one's memory and a copy of the calling
/// thread, which returns the child's pid here and 0 in the child.
pub(crate) fn fork(k: &mut Kernel) -> SysResult {
    let parent = k.process.clone();
    // FIXME (ACCURACY): the stub is named for no executable, so host
    // tools show it so until the child execs.
    let stub = crate::stub::Stub::spawn(FORKED_STUB_NAME)?;
    let image = ThreadImage::capture(k);
    let signals = k.signals;
    let space = {
        // The child must see one instant's memory, and no thread may write
        // through a translation that fork makes read-only.
        let _held = crate::suspend::HeldThreads::hold(parent.pid, &k.control);
        let space = parent.space().fork();
        // Also takes stale translations of a reused ASID from every TLB.
        if let Err(why) = k.flush_tlb_now() {
            eprintln!("[hv] fork could not flush the TLB: {why}");
            return Err(libc::EAGAIN);
        }
        space.map_err(|_| libc::ENOMEM)?
    };
    let fds = parent.fds.lock().unwrap().fork();
    let child = new_child(&parent, space, fds, stub, parent.signals.copy());
    let pid = child.pid;
    start_thread(k, child, move |thread| {
        image.restore(thread);
        thread.signals = signals;
        // xnu's child returns (its pid, 1); libsystem's fork returns 0 for it.
        thread.set_syscall_result(Ok((pid as u64, 1)));
        Ok(())
    })?;
    if k.options().trace_syscalls {
        eprintln!("[hv] fork: child {pid}");
    }
    Ok((pid as u64, 0))
}

/// `struct _posix_spawn_args_desc` for 64-bit callers: size and pointer
/// pairs for attributes, file actions, port actions, MAC policy
/// extensions, coalition, persona, credentials, subsystem root and conclave.
const SPAWN_ARGS_PAIRS: usize = 9;
const SPAWN_ARGS_SIZE: usize = SPAWN_ARGS_PAIRS * 16;
const SPAWN_ATTR: usize = 0;
const SPAWN_FILE_ACTIONS: usize = 1;
/// The pairs this kernel refuses rather than ignores.
const SPAWN_UNSUPPORTED: [(usize, &str); 7] = [
    (2, "port actions"),
    (3, "MAC policy extensions"),
    (4, "coalitions"),
    (5, "personas"),
    (6, "credentials"),
    (7, "a subsystem root"),
    (8, "a conclave"),
];

/// The leading fields of `struct _posix_spawnattr`: flags, the signals to
/// default and to mask, and the process group.
const ATTR_MIN_SIZE: usize = 16;
const POSIX_SPAWN_SETPGROUP: u16 = 0x0002;
const POSIX_SPAWN_SETSIGDEF: u16 = 0x0004;
const POSIX_SPAWN_SETSIGMASK: u16 = 0x0008;
const POSIX_SPAWN_SETEXEC: u16 = 0x0040;
const POSIX_SPAWN_START_SUSPENDED: u16 = 0x0080;
const POSIX_SPAWN_SETSID: u16 = 0x0400;
const POSIX_SPAWN_CLOEXEC_DEFAULT: u16 = 0x4000;

/// `struct _posix_spawn_file_actions`: allocated and used counts, then
/// fixed-size `_psfa_action_t`s: type, descriptor, then per type an open's
/// flags, mode and path, a dup2's target, or a chdir's path.
const ACTIONS_HEADER: usize = 8;
const ACTION_SIZE: usize = 1040;
const ACTION_ARG: usize = 8;
const ACTION_OPEN_MODE: usize = 12;
const ACTION_OPEN_PATH: usize = 14;
const PSFA_OPEN: u32 = 0;
const PSFA_CLOSE: u32 = 1;
const PSFA_DUP2: u32 = 2;
const PSFA_INHERIT: u32 = 3;
const PSFA_FILEPORT_DUP2: u32 = 4;
const PSFA_CHDIR: u32 = 5;
const PSFA_FCHDIR: u32 = 6;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct SpawnAttr {
    flags: u16,
    sigdefault: u32,
    sigmask: u32,
    pgroup: i32,
}

#[derive(Debug, PartialEq, Eq)]
enum FileAction {
    Open {
        fd: i32,
        flags: i32,
        mode: u16,
        path: String,
    },
    Close(i32),
    Dup2 {
        from: i32,
        to: i32,
    },
    Inherit(i32),
    FileportDup2 {
        port: u32,
        to: i32,
    },
    Chdir(String),
    Fchdir(i32),
}

fn i32_at(b: &[u8], at: usize) -> i32 {
    i32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn parse_attr(b: &[u8]) -> SpawnAttr {
    SpawnAttr {
        flags: u16::from_le_bytes([b[0], b[1]]),
        sigdefault: i32_at(b, 4) as u32,
        sigmask: i32_at(b, 8) as u32,
        pgroup: i32_at(b, 12),
    }
}

fn c_string(b: &[u8]) -> Result<String, i32> {
    let end = b.iter().position(|&c| c == 0).ok_or(libc::ENAMETOOLONG)?;
    String::from_utf8(b[..end].to_vec()).map_err(|_| libc::EINVAL)
}

fn parse_file_actions(b: &[u8]) -> Result<Vec<FileAction>, i32> {
    if b.len() < ACTIONS_HEADER {
        return Err(libc::EINVAL);
    }
    let count = usize::try_from(i32_at(b, 4)).map_err(|_| libc::EINVAL)?;
    if b.len() < ACTIONS_HEADER + count * ACTION_SIZE {
        return Err(libc::EINVAL);
    }
    b[ACTIONS_HEADER..ACTIONS_HEADER + count * ACTION_SIZE]
        .chunks(ACTION_SIZE)
        .map(|a| {
            let fd = i32_at(a, 4);
            Ok(match i32_at(a, 0) as u32 {
                PSFA_OPEN => FileAction::Open {
                    fd,
                    flags: i32_at(a, ACTION_ARG),
                    mode: u16::from_le_bytes([a[ACTION_OPEN_MODE], a[ACTION_OPEN_MODE + 1]]),
                    path: c_string(&a[ACTION_OPEN_PATH..])?,
                },
                PSFA_CLOSE => FileAction::Close(fd),
                PSFA_DUP2 => FileAction::Dup2 {
                    from: fd,
                    to: i32_at(a, ACTION_ARG),
                },
                PSFA_INHERIT => FileAction::Inherit(fd),
                PSFA_FILEPORT_DUP2 => FileAction::FileportDup2 {
                    port: fd as u32,
                    to: i32_at(a, ACTION_ARG),
                },
                PSFA_CHDIR => FileAction::Chdir(c_string(&a[ACTION_ARG..])?),
                PSFA_FCHDIR => FileAction::Fchdir(fd),
                _ => return Err(libc::EINVAL),
            })
        })
        .collect()
}

unsafe extern "C" {
    fn fileport_makefd(port: u32) -> libc::c_int;
}

fn host_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// Apply spawn file actions to a new process's descriptor table and
/// working directory, as xnu's `exec_handle_file_actions` does.
fn apply_file_actions(
    actions: &[FileAction],
    fds: &mut FdTable,
    cwd: &Cwd,
    cloexec_default: bool,
) -> Result<(), i32> {
    let mut kept = Vec::new();
    // Relative paths resolve against the child's directory as it stands.
    let base = |cwd: &Cwd| cwd.dir().map_or(libc::AT_FDCWD, |d| d.raw());
    for action in actions {
        match action {
            FileAction::Open {
                fd,
                flags,
                mode,
                path,
            } => {
                let c_path = std::ffi::CString::new(path.as_str()).map_err(|_| libc::EINVAL)?;
                // SAFETY: a NUL-terminated path; returns a new descriptor or -1.
                let host = unsafe {
                    libc::openat(
                        base(cwd),
                        c_path.as_ptr(),
                        *flags,
                        libc::c_uint::from(*mode),
                    )
                };
                if host == -1 {
                    return Err(host_errno());
                }
                let file = HostFd::new(host, Kind::Plain, None);
                let at = fds.install_file(file, false, 0)?;
                if at != *fd {
                    fds.dup2(at, *fd)?;
                    fds.close(at)?;
                }
                kept.push(*fd);
            }
            FileAction::Close(fd) => fds.close(*fd)?,
            FileAction::Dup2 { from, to } => {
                fds.dup2(*from, *to)?;
                fds.set_cloexec(*to, false)?;
                kept.push(*to);
            }
            FileAction::Inherit(fd) => {
                fds.set_cloexec(*fd, false)?;
                kept.push(*fd);
            }
            FileAction::FileportDup2 { port, to } => {
                // SAFETY: makes a new descriptor from a port name, or fails.
                let host = unsafe { fileport_makefd(*port) };
                if host == -1 {
                    return Err(host_errno());
                }
                let at = fds.install(host, Kind::Plain, None)?;
                if at != *to {
                    fds.dup2(at, *to)?;
                    fds.close(at)?;
                }
                kept.push(*to);
            }
            FileAction::Chdir(path) => {
                let c_path = std::ffi::CString::new(path.as_str()).map_err(|_| libc::EINVAL)?;
                // SAFETY: as above.
                let host =
                    unsafe { libc::openat(base(cwd), c_path.as_ptr(), O_SEARCH | libc::O_CLOEXEC) };
                if host == -1 {
                    return Err(host_errno());
                }
                cwd.set(HostFd::new(host, Kind::Plain, None));
            }
            FileAction::Fchdir(fd) => cwd.set(directory(fds, *fd)?),
        }
    }
    if cloexec_default {
        fds.retain_only(&kept);
    }
    fds.close_on_exec();
    Ok(())
}

/// The host descriptor guest `fd` names, if it is a directory.
fn directory(fds: &FdTable, fd: i32) -> Result<Arc<HostFd>, i32> {
    let file = fds.file(fd)?;
    // SAFETY: valid out-pointer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    if unsafe { libc::fstat(file.raw(), &mut st) } != 0 {
        return Err(host_errno());
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(libc::ENOTDIR);
    }
    Ok(file)
}

/// `posix_spawn(pid, path, adesc, argv, envp)`: start a new process running
/// `path`, made inside the VM as fork and exec would make it.
pub(crate) fn posix_spawn(k: &mut Kernel, a: &Args) -> SysResult {
    let (pid_out, path_at, adesc, argv_at, envp_at) = (a.x[0], a.x[1], a.x[2], a.x[3], a.x[4]);
    let path = guest_path(k, path_at)?;
    let argv = strings(k, argv_at)?;
    let envp = strings(k, envp_at)?;
    let mut attr = SpawnAttr::default();
    let mut actions = Vec::new();
    if adesc != 0 {
        let desc = copy_in(k, adesc, SPAWN_ARGS_SIZE)?;
        let pair = |i: usize| (u64_at(&desc, i * 16), u64_at(&desc, i * 16 + 8));
        for (i, what) in SPAWN_UNSUPPORTED {
            if pair(i).0 != 0 {
                eprintln!("[hv] refusing posix_spawn with {what}");
                return Err(libc::ENOTSUP);
            }
        }
        let (size, at) = pair(SPAWN_ATTR);
        if at != 0 {
            if (size as usize) < ATTR_MIN_SIZE {
                return Err(libc::EINVAL);
            }
            attr = parse_attr(&copy_in(k, at, ATTR_MIN_SIZE)?);
        }
        let (size, at) = pair(SPAWN_FILE_ACTIONS);
        if at != 0 {
            actions = parse_file_actions(&copy_in(k, at, size as usize)?)?;
        }
    }
    if attr.flags & POSIX_SPAWN_START_SUSPENDED != 0 {
        // Resuming needs the child's own task port, which it does not have.
        eprintln!("[hv] refusing posix_spawn with POSIX_SPAWN_START_SUSPENDED");
        return Err(libc::ENOTSUP);
    }
    if attr.flags & POSIX_SPAWN_SETEXEC != 0 {
        return spawn_in_place(k, &path, &argv, &envp, &attr, &actions);
    }

    let parent = k.process.clone();
    let cwd = parent.cwd.inherit();
    let mut fds = parent.fds.lock().unwrap().fork();
    apply_file_actions(
        &actions,
        &mut fds,
        &cwd,
        attr.flags & POSIX_SPAWN_CLOEXEC_DEFAULT != 0,
    )?;

    let stub = crate::stub::Stub::spawn(&path)?;
    let space = {
        let mut parent_space = parent.space();
        let mut space = parent_space.sibling().map_err(|_| libc::EAGAIN)?;
        for base in [COMMPAGE_BASE, COMMPAGE_RO_BASE] {
            parent_space
                .share_pristine(&mut space, base, base + COMMPAGE_SIZE)
                .map_err(|_| libc::ENOMEM)?;
        }
        // The shared cache is the same for every process, as xnu's shared
        // region is: what dyld mapped is handed over, short of what this
        // process wrote.
        if let Some(region) = *parent.shared_region.lock().unwrap() {
            parent_space
                .share_pristine(&mut space, region.start, region.end)
                .map_err(|_| libc::ENOMEM)?;
        }
        space
    };
    // Takes stale translations of a reused ASID from every TLB.
    if let Err(why) = k.flush_tlb_now() {
        eprintln!("[hv] posix_spawn could not flush the TLB: {why}");
        return Err(libc::EAGAIN);
    }
    let signals = parent
        .signals
        .for_spawn(if attr.flags & POSIX_SPAWN_SETSIGDEF != 0 {
            attr.sigdefault
        } else {
            0
        });
    let child = new_child(&parent, space, fds, stub, signals);
    *child.shared_region.lock().unwrap() = *parent.shared_region.lock().unwrap();
    child.cwd.set_from(&cwd);
    let pid = child.pid;
    {
        let mut family = child.family.lock();
        if attr.flags & POSIX_SPAWN_SETSID != 0 {
            family.sid = pid;
            family.pgid = pid;
        } else if attr.flags & POSIX_SPAWN_SETPGROUP != 0 {
            family.pgid = if attr.pgroup == 0 { pid } else { attr.pgroup };
        }
    }
    let mask = if attr.flags & POSIX_SPAWN_SETSIGMASK != 0 {
        attr.sigmask
    } else {
        k.signals.mask()
    };
    let trace = k.options().trace_syscalls;
    start_thread(k, child, move |thread| {
        thread.signals = ThreadSignals::with_mask(mask);
        let program = open_program(thread, &path, &argv)?;
        let image = {
            let mut space = thread.space();
            crate::exec::exec(&mut space, &program, &envp)
        }
        .map_err(|e| {
            if trace {
                eprintln!("[hv] posix_spawn of {path} failed: {e}");
            }
            exec_errno(&e)
        })?;
        thread.process.record_exec(&program, &image);
        if trace {
            eprintln!(
                "[hv] posix_spawn {path}: pid {pid}, pc {:#x}, sp {:#x}",
                image.pc, image.sp
            );
        }
        thread.enter_user(image.pc, image.sp, &[]);
        Ok(())
    })?;
    if pid_out != 0 {
        copy_out(k, pid_out, &pid.to_le_bytes())?;
    }
    Ok((0, 0))
}

/// `POSIX_SPAWN_SETEXEC`: apply the attributes and file actions to this
/// process, then exec in place.
fn spawn_in_place(
    k: &mut Kernel,
    path: &str,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    attr: &SpawnAttr,
    actions: &[FileAction],
) -> SysResult {
    // FIXME (ACCURACY): a relative path is looked up before the file actions
    // change directory.
    let program = open_program(k, path, argv)?;
    let process = k.process.clone();
    {
        let mut fds = process.fds.lock().unwrap();
        let mut staged = fds.clone();
        let cwd = process.cwd.inherit();
        apply_file_actions(
            actions,
            &mut staged,
            &cwd,
            attr.flags & POSIX_SPAWN_CLOEXEC_DEFAULT != 0,
        )?;
        *fds = staged;
        process.cwd.set_from(&cwd);
    }
    if attr.flags & POSIX_SPAWN_SETSIGDEF != 0 {
        process.signals.set_default(attr.sigdefault);
    }
    if attr.flags & POSIX_SPAWN_SETSIGMASK != 0 {
        k.signals = ThreadSignals::with_mask(attr.sigmask);
    }
    if attr.flags & (POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_SETSID) != 0 {
        eprintln!("[hv] FIXME: posix_spawn(POSIX_SPAWN_SETEXEC) ignores process group flags");
    }
    exec_in_place(k, path, &program, envp)
}

impl Cwd {
    /// Take `other`'s directory, as a new generation.
    fn set_from(&self, other: &Cwd) {
        match other.dir() {
            Some(dir) => self.set(dir),
            None => {
                *self.dir.lock().unwrap() = None;
                self.generation.store(0, Ordering::Release);
            }
        }
    }
}

/// End the calling guest thread as `stop` says, ending its process with it
/// if the process exited or crashed.
pub fn end_thread(k: &mut Kernel, stop: Stop) {
    match stop {
        Stop::ThreadExited => {}
        Stop::Exited(code) => request_exit(&k.process, exited(code)),
        Stop::Crashed(why) => crash(&k.process, &why),
    }
}

/// End `process` because of `why`, which nothing can recover from.
pub(crate) fn crash(process: &Arc<Process>, why: &str) {
    if !process.is_exiting() {
        eprintln!("rosemary-hv: pid {}: {why}", process.pid);
    }
    request_exit(process, exited(CRASH_EXIT_CODE));
}

/// End `process` with wait status `status`: its threads stop running guest
/// code, and the last of them to go frees what it held ([`finish`]). The
/// first request wins.
pub fn request_exit(process: &Arc<Process>, status: i32) {
    if process.exiting.swap(true, Ordering::SeqCst) {
        return;
    }
    process.family.lock().status = Some(status);
    {
        let table = TABLE.lock().unwrap();
        if table.len() == 1 && table.contains_key(&process.pid) {
            // The last guest process: the companion ends with it, as it
            // stands for the first on the host.
            drop(table);
            if let Some(stub) = process.stub.lock().unwrap().take() {
                stub.finish(status);
            }
            // FIXME (ACCURACY): the first process's parent on the host
            // only sees it end once every guest process has.
            exit_companion(if is_initial(process) {
                status
            } else {
                INITIAL.lock().unwrap().1.unwrap_or(status)
            });
        }
    }
    {
        // Under the lock, so a thread about to wait for a child sees it.
        let _family = process.family.lock();
        process.family.child_exited.notify_all();
    }
    process.workq.wake_all();
    crate::workloop::wake_all(process);
    crate::kevent::stop_watcher(process);
    crate::workloop::stop_watcher(process);
    crate::suspend::interrupt_all(process.pid, None);
    reap_eventually(process.clone());
}

/// Keep interrupting `process`'s threads until the last has gone, since
/// one may be between the checks for its process's exit and a host wait.
fn reap_eventually(process: Arc<Process>) {
    const KICK_PERIOD: std::time::Duration = std::time::Duration::from_millis(10);
    const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(10);
    let _ = std::thread::Builder::new()
        .name("guest process reaper".into())
        .spawn(move || {
            let start = std::time::Instant::now();
            while !process.family.finished.load(Ordering::Acquire) {
                if start.elapsed() > GIVE_UP {
                    eprintln!(
                        "[hv] pid {}: {} threads still waiting in host calls after exit",
                        process.pid,
                        process.threads.load(Ordering::Relaxed)
                    );
                    return;
                }
                std::thread::sleep(KICK_PERIOD);
                crate::suspend::interrupt_all(process.pid, None);
                process.workq.wake_all();
            }
        });
}

/// End the companion as the first guest process ended, with wait status `status`.
fn exit_companion(status: i32) -> ! {
    crate::stub::exit_as(status)
}

/// Free what an exited process held, from its last thread, `k`, whose vCPU
/// flushes the TLB of the process's translations. Tells its parent and
/// its stub how it ended.
pub fn finish(k: &mut Kernel) {
    finish_process(k, k.process.clone());
}

fn finish_process(k: &mut Kernel, process: Arc<Process>) {
    if process.family.finished.swap(true, Ordering::AcqRel) {
        return;
    }
    let status = process.family.lock().status.unwrap_or(exited(0));
    let remaining = {
        let mut table = TABLE.lock().unwrap();
        table.remove(&process.pid);
        table.len()
    };
    crate::task_port::retire(process.pid);
    if is_initial(&process) {
        INITIAL.lock().unwrap().1 = Some(status);
    }
    if remaining == 0 {
        exit_companion(INITIAL.lock().unwrap().1.unwrap_or(status));
    }

    let asid = {
        let mut space = process.space();
        space.has_run().then(|| {
            space.teardown();
            space.asid()
        })
    };
    if let Some(asid) = asid {
        match k.flush_tlb_for(&process) {
            Ok(()) => crate::space::free_asid(asid),
            // A TLB may still reach the pages, so keep them and the ASID reserved.
            Err(why) => eprintln!("[hv] pid {}: leaking its memory: {why}", process.pid),
        }
    }
    process.fds.lock().unwrap().clear();
    *process.cwd.dir.lock().unwrap() = None;

    let (ppid, children, stillborn) = {
        let mut family = process.family.lock();
        (
            family.ppid,
            std::mem::take(&mut family.children),
            family.stillborn,
        )
    };
    for child in children {
        if let Some(child) = lookup(child.pid) {
            child.family.lock().ppid = LAUNCHD_PID;
        }
    }
    if let Some(parent) = lookup(ppid) {
        let pgid = process.family.pgid();
        let mut family = parent.family.lock();
        let keep = !stillborn && !parent.signals.reaps_children();
        if keep {
            if let Some(entry) = family.children.iter_mut().find(|c| c.pid == process.pid) {
                entry.zombie = Some((status, pgid));
            }
        } else {
            family.children.retain(|c| c.pid != process.pid);
        }
        drop(family);
        parent.family.child_exited.notify_all();
        if keep && parent.signals.disposition(SIGCHLD as usize) == Disposition::Catch {
            post(k, &parent, SIGCHLD);
        }
    }
    if let Some(stub) = process.stub.lock().unwrap().take() {
        stub.finish(status);
    }
    if k.options().trace_syscalls {
        eprintln!("[hv] pid {} exited with status {status:#x}", process.pid);
    }
}

/// Which children a wait is for.
#[derive(Clone, Copy)]
enum Selector {
    Any,
    Pid(i32),
    Group(i32),
}

impl Selector {
    fn matches(self, pid: i32, pgid: impl FnOnce() -> Option<i32>) -> bool {
        match self {
            Selector::Any => true,
            Selector::Pid(want) => pid == want,
            Selector::Group(want) => pgid() == Some(want),
        }
    }
}

/// Wait for a child that `selector` names to exit, as `wait4` and `waitid`
/// do: its pid and status, or `None` with `WNOHANG` when none has yet.
/// Unless `keep`, the child is reaped.
fn wait_child(
    k: &mut Kernel,
    selector: Selector,
    options: i32,
    keep: bool,
) -> Result<Option<(i32, i32)>, i32> {
    let process = k.process.clone();
    let family = &process.family;
    {
        let mut state = family.lock();
        loop {
            let mut any = false;
            let mut found = None;
            for (i, child) in state.children.iter().enumerate() {
                let pgid = || match child.zombie {
                    Some((_, pgid)) => Some(pgid),
                    None => lookup(child.pid).map(|c| c.family.pgid()),
                };
                if !selector.matches(child.pid, pgid) {
                    continue;
                }
                any = true;
                if let Some((status, _)) = child.zombie {
                    found = Some((i, child.pid, status));
                    break;
                }
            }
            if let Some((i, pid, status)) = found {
                if !keep {
                    state.children.remove(i);
                }
                return Ok(Some((pid, status)));
            }
            if !any {
                return Err(libc::ECHILD);
            }
            if options & WNOHANG != 0 {
                return Ok(None);
            }
            if k.control.is_ending() || k.control.has_signal() {
                return Err(libc::EINTR);
            }
            state = family
                .child_exited
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn selector_for_wait4(k: &Kernel, pid: i32) -> Selector {
    match pid {
        -1 => Selector::Any,
        0 => Selector::Group(k.process.family.pgid()),
        p if p < -1 => Selector::Group(-p),
        p => Selector::Pid(p),
    }
}

/// `wait4(pid, status, options, rusage)`.
///
/// FIXME (ACCURACY): no guest process is ever stopped, so `WUNTRACED` and
/// `WCONTINUED` never report one, and the resource usage is zero.
pub(crate) fn wait4(k: &mut Kernel, a: &Args) -> SysResult {
    let (pid, status_at, options, rusage_at) = (a.int(0), a.x[1], a.int(2), a.x[3]);
    if options & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
        return Err(libc::EINVAL);
    }
    let selector = selector_for_wait4(k, pid);
    let Some((pid, status)) = wait_child(k, selector, options, false)? else {
        return Ok((0, 0));
    };
    if status_at != 0 {
        copy_out(k, status_at, &status.to_le_bytes())?;
    }
    if rusage_at != 0 {
        copy_out(k, rusage_at, &[0u8; size_of::<libc::rusage>()])?;
    }
    Ok((pid as u64, 0))
}

/// `waitid(idtype, id, siginfo, options)`.
pub(crate) fn waitid(k: &mut Kernel, a: &Args) -> SysResult {
    let (idtype, id, info_at, options) = (a.x[0] as u32, a.int(1), a.x[2], a.int(3));
    if options & (WEXITED | WSTOPPED | WCONTINUED) == 0
        || options & !(WNOHANG | WEXITED | WSTOPPED | WCONTINUED | WNOWAIT) != 0
    {
        return Err(libc::EINVAL);
    }
    let selector = match idtype {
        P_ALL => Selector::Any,
        P_PID => Selector::Pid(id),
        P_PGID => Selector::Group(id),
        _ => return Err(libc::EINVAL),
    };
    let mut info = [0u8; SIGINFO_SIZE];
    // A stopped or continued child never happens; see `wait4`.
    if options & WEXITED != 0
        && let Some((pid, status)) = wait_child(k, selector, options, options & WNOWAIT != 0)?
    {
        let (code, value) = match term_signal(status) {
            0 => (CLD_EXITED, (status >> 8) & 0xff),
            signo => (CLD_KILLED, signo),
        };
        info[0..4].copy_from_slice(&SIGCHLD.to_le_bytes());
        info[8..12].copy_from_slice(&code.to_le_bytes());
        info[12..16].copy_from_slice(&pid.to_le_bytes());
        // SAFETY: no arguments.
        info[16..20].copy_from_slice(&unsafe { libc::getuid() }.to_le_bytes());
        info[20..24].copy_from_slice(&value.to_le_bytes());
    }
    if info_at != 0 {
        copy_out(k, info_at, &info)?;
    }
    Ok((0, 0))
}

/// Signals whose default action is to do nothing.
fn ignored_by_default(signo: i32) -> bool {
    matches!(
        signo,
        libc::SIGCHLD | libc::SIGURG | libc::SIGWINCH | libc::SIGINFO | libc::SIGCONT
    )
}

/// Signals whose default action stops the process.
fn stops_by_default(signo: i32) -> bool {
    matches!(
        signo,
        libc::SIGSTOP | libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU
    )
}

/// Do to `target` what signal `signo`, which it left at its default, does.
pub(crate) fn default_action(target: &Arc<Process>, signo: i32) {
    if ignored_by_default(signo) {
        return;
    }
    if stops_by_default(signo) {
        // FIXME (ACCURACY): stopping a process is not implemented.
        eprintln!(
            "[hv] refusing to stop pid {} with signal {signo}",
            target.pid
        );
        return;
    }
    request_exit(target, signaled(signo));
}

/// Have the threads of `process` that wait for a child look at their signals.
fn wake_parents(process: &Process) {
    // One that has looked and is yet to wait still holds the lock.
    drop(process.family.lock());
    process.family.child_exited.notify_all();
}

/// Post a maskable signal for delivery on return to guest code.
fn post(k: &Kernel, target: &Arc<Process>, signo: i32) {
    crate::suspend::post_process_signal(target, Some(&k.control), signo as usize, k.process.pid);
    wake_parents(target);
}

/// Send `signo` to guest process `target` from the calling thread's.
fn signal(k: &mut Kernel, target: &Arc<Process>, signo: i32) -> SysResult {
    if signo == 0 {
        return Ok((0, 0));
    }
    let disposition = if signo == SIGKILL || signo == libc::SIGSTOP {
        Disposition::Default
    } else {
        target.signals.disposition(signo as usize)
    };
    match disposition {
        Disposition::Ignore => Ok((0, 0)),
        Disposition::Default if ignored_by_default(signo) => Ok((0, 0)),
        Disposition::Default if stops_by_default(signo) => {
            // FIXME (ACCURACY): stopping a process is not implemented.
            eprintln!(
                "[hv] refusing to stop pid {} with signal {signo}",
                target.pid
            );
            Err(libc::ENOTSUP)
        }
        Disposition::Default if signo == SIGKILL => {
            request_exit(target, signaled(signo));
            Ok((0, 0))
        }
        Disposition::Default | Disposition::Catch => {
            k.control.set_blocked(k.signals.mask());
            post(k, target, signo);
            Ok((0, 0))
        }
    }
}

/// A signal the host sent a stub, for the guest process it stands for.
fn signal_from_host(process: &Arc<Process>, signo: i32) {
    match process.signals.disposition(signo as usize) {
        Disposition::Ignore => {}
        Disposition::Default if ignored_by_default(signo) => {}
        Disposition::Default | Disposition::Catch => {
            // FIXME (ACCURACY): the host does not say who sent it.
            crate::suspend::post_process_signal(process, None, signo as usize, 0);
            wake_parents(process);
        }
    }
}

/// `kill(pid, signo)`. Guest processes are signalled here; a pid no guest
/// process has is the host's.
pub(crate) fn kill(k: &mut Kernel, a: &Args) -> SysResult {
    let (pid, signo) = (a.int(0), a.int(1));
    if !(0..crate::signal::NSIG as i32).contains(&signo) {
        return Err(libc::EINVAL);
    }
    let group = match pid {
        // Every process the caller may signal: the host's too.
        -1 => return host_kill(pid, signo),
        0 => Some(k.process.family.pgid()),
        p if p < -1 => Some(-p),
        _ => None,
    };
    let Some(group) = group else {
        return match lookup(pid) {
            Some(target) => signal(k, &target, signo),
            // The first process's pid is the companion's, which outlives it.
            None if pid == std::process::id() as i32 => Err(libc::ESRCH),
            None => host_kill(pid, signo),
        };
    };
    let members: Vec<Arc<Process>> = all()
        .into_iter()
        .filter(|p| p.family.pgid() == group)
        .collect();
    if members.is_empty() {
        return host_kill(pid, signo);
    }
    // FIXME (ACCURACY): host processes in the group are not signalled.
    let mut result = Ok((0, 0));
    // The caller last: delivering to it may redirect it to a handler.
    let (own, others): (Vec<_>, Vec<_>) = members
        .into_iter()
        .partition(|p| Arc::ptr_eq(p, &k.process));
    for target in others.iter().chain(&own) {
        let r = signal(k, target, signo);
        if r.is_err() {
            result = r;
        }
    }
    result
}

fn host_kill(pid: i32, signo: i32) -> SysResult {
    // SAFETY: no pointer arguments.
    if unsafe { libc::kill(pid, signo) } == 0 {
        Ok((0, 0))
    } else {
        Err(host_errno())
    }
}

/// `getppid()`. The first process's parent is the companion's.
pub(crate) fn getppid(k: &Kernel) -> SysResult {
    let ppid = if is_initial(&k.process) && k.process.family.lock().ppid != LAUNCHD_PID {
        // SAFETY: no arguments.
        unsafe { libc::getppid() }
    } else {
        k.process.family.lock().ppid
    };
    Ok((ppid as u64, 0))
}

/// The guest process `pid` names, the caller's own for 0.
fn target(k: &Kernel, pid: i32) -> Option<Arc<Process>> {
    if pid == 0 {
        Some(k.process.clone())
    } else {
        lookup(pid)
    }
}

/// `getpgid(pid)` and `getsid(pid)`.
pub(crate) fn getpgid(k: &Kernel, pid: i32, session: bool) -> SysResult {
    let Some(target) = target(k, pid) else {
        // SAFETY: no pointer arguments.
        let r = unsafe {
            if session {
                libc::getsid(pid)
            } else {
                libc::getpgid(pid)
            }
        };
        return if r == -1 {
            Err(host_errno())
        } else {
            Ok((r as u64, 0))
        };
    };
    let family = target.family.lock();
    Ok((if session { family.sid } else { family.pgid } as u64, 0))
}

/// `setpgid(pid, pgid)`: on the caller or one of its children.
///
/// FIXME (ACCURACY): only the first process's group is the host's; other
/// guest processes' groups and sessions exist only here, so the host's job
/// control and group signals still treat them as the companion's.
pub(crate) fn setpgid(k: &Kernel, pid: i32, pgid: i32) -> SysResult {
    if pgid < 0 {
        return Err(libc::EINVAL);
    }
    let target = target(k, pid).ok_or(libc::ESRCH)?;
    let own = Arc::ptr_eq(&target, &k.process);
    if !own
        && !k
            .process
            .family
            .lock()
            .children
            .iter()
            .any(|c| c.pid == target.pid)
    {
        return Err(libc::ESRCH);
    }
    let pgid = if pgid == 0 { target.pid } else { pgid };
    if is_initial(&target) {
        // SAFETY: no pointer arguments.
        if unsafe { libc::setpgid(0, pgid) } != 0 {
            return Err(host_errno());
        }
    }
    let mut family = target.family.lock();
    if family.sid == target.pid {
        return Err(libc::EPERM);
    }
    family.pgid = pgid;
    Ok((0, 0))
}

/// `setsid()`.
pub(crate) fn setsid(k: &Kernel) -> SysResult {
    let process = &k.process;
    let pid = process.pid;
    if all().iter().any(|p| p.pid != pid && p.family.pgid() == pid) || process.family.pgid() == pid
    {
        return Err(libc::EPERM);
    }
    if is_initial(process) {
        // SAFETY: no arguments.
        if unsafe { libc::setsid() } == -1 {
            return Err(host_errno());
        }
    }
    let mut family = process.family.lock();
    family.sid = pid;
    family.pgid = pid;
    Ok((pid as u64, 0))
}

/// `setpriority` targets and the background band.
const PRIO_PROCESS: i32 = 0;
const PRIO_PGRP: i32 = 1;
const PRIO_USER: i32 = 2;
const PRIO_DARWIN_THREAD: i32 = 3;
const PRIO_DARWIN_PROCESS: i32 = 4;
const PRIO_DARWIN_BG: i32 = 0x1000;
const PRIO_MIN: i32 = -20;
const PRIO_MAX: i32 = 20;

/// A process's scheduling priority, as `setpriority` sets it. Every guest
/// process's threads are the companion's, so a process-wide setting is
/// applied to each of its threads, never to the companion as a whole.
#[derive(Default)]
pub struct Priority {
    /// FIXME (ACCURACY): recorded and reported, not enforced: Darwin has
    /// no per-thread nice value to give each of the process's threads.
    nice: AtomicI32,
    /// `PRIO_DARWIN_PROCESS`: every thread in the background band.
    background: AtomicBool,
}

impl Priority {
    /// A child's: the same nice value, out of the background band, as
    /// xnu's fork leaves its task policy.
    fn inherit(&self) -> Priority {
        Priority {
            nice: AtomicI32::new(self.nice.load(Ordering::Relaxed)),
            background: AtomicBool::new(false),
        }
    }
}

/// Put the calling host thread in or out of the background band, as its
/// own and its process's settings say, if that changed since it last was.
///
/// A thread that makes no syscall follows its process's change at its next one.
pub fn apply_priority(k: &mut Kernel) {
    let background = k.thread_background || k.process.priority.background.load(Ordering::Relaxed);
    if background == k.host_background {
        return;
    }
    let band = if background { PRIO_DARWIN_BG } else { 0 };
    // SAFETY: no pointer arguments; acts on the calling thread only.
    if unsafe { libc::setpriority(PRIO_DARWIN_THREAD, 0, band) } == 0 {
        k.host_background = background;
    }
}

fn host_priority_call(number: u32, a: &Args) -> SysResult {
    // SAFETY: `getpriority` and `setpriority` take scalars only.
    unsafe { crate::sync::host_syscall(number, &a.x) }.map(|x0| (x0, 0))
}

/// `setpriority(which, who, prio)`.
fn setpriority(k: &mut Kernel, a: &Args) -> SysResult {
    let (which, who, prio) = (a.int(0), a.int(1), a.int(2));
    let band = |prio: i32| match prio {
        0 => Ok(false),
        PRIO_DARWIN_BG => Ok(true),
        _ => Err(libc::EINVAL),
    };
    match which {
        PRIO_DARWIN_THREAD => {
            if who != 0 {
                return Err(libc::EINVAL);
            }
            k.thread_background = band(prio)?;
        }
        PRIO_PROCESS | PRIO_DARWIN_PROCESS => {
            let Some(target) = target(k, who) else {
                return host_priority_call(crate::numbers::bsd::SYS_setpriority, a);
            };
            if which == PRIO_DARWIN_PROCESS {
                target
                    .priority
                    .background
                    .store(band(prio)?, Ordering::Relaxed);
            } else {
                let nice = prio.clamp(PRIO_MIN, PRIO_MAX);
                // SAFETY: no arguments.
                let root = unsafe { libc::geteuid() } == 0;
                if nice < target.priority.nice.load(Ordering::Relaxed) && !root {
                    return Err(libc::EACCES);
                }
                target.priority.nice.store(nice, Ordering::Relaxed);
            }
        }
        PRIO_PGRP | PRIO_USER => {
            let group = if who == 0 {
                k.process.family.pgid()
            } else {
                who
            };
            let reaches_guests =
                which == PRIO_USER || all().iter().any(|p| p.family.pgid() == group);
            if reaches_guests {
                // FIXME (ACCURACY): would set the companion's, and so every
                // guest process's, priority on the host.
                eprintln!("[hv] refusing setpriority({which}, {who}) over guest processes");
                return Err(libc::ENOTSUP);
            }
            return host_priority_call(crate::numbers::bsd::SYS_setpriority, a);
        }
        _ => {
            if target(k, who).is_some_and(|t| !is_initial(&t)) {
                // FIXME (ACCURACY): process-wide Darwin policies (GPU, role,
                // game mode) of a guest other than the first are the companion's.
                eprintln!("[hv] refusing setpriority({which}) on guest process {who}");
                return Err(libc::ENOTSUP);
            }
            return host_priority_call(crate::numbers::bsd::SYS_setpriority, a);
        }
    }
    apply_priority(k);
    Ok((0, 0))
}

/// `getpriority(which, who)`.
fn getpriority(k: &Kernel, a: &Args) -> SysResult {
    let (which, who) = (a.int(0), a.int(1));
    let value = match which {
        PRIO_DARWIN_THREAD if who == 0 => i32::from(k.thread_background),
        PRIO_PROCESS | PRIO_DARWIN_PROCESS => match target(k, who) {
            Some(t) if which == PRIO_PROCESS => t.priority.nice.load(Ordering::Relaxed),
            Some(t) => i32::from(t.priority.background.load(Ordering::Relaxed)),
            None => return host_priority_call(crate::numbers::bsd::SYS_getpriority, a),
        },
        _ => return host_priority_call(crate::numbers::bsd::SYS_getpriority, a),
    };
    Ok((i64::from(value) as u64, 0))
}

/// The BSD calls about processes, or `None` if `number` is not one.
pub(crate) fn call(k: &mut Kernel, number: u32, a: &Args) -> Option<SysResult> {
    use crate::numbers::bsd;
    Some(match number {
        bsd::SYS_execve => execve(k, a),
        // vfork may be a fork, as the child cannot tell.
        bsd::SYS_fork | bsd::SYS_vfork => fork(k),
        bsd::SYS_posix_spawn => posix_spawn(k, a),
        bsd::SYS_wait4 | bsd::SYS_wait4_nocancel => crate::workq::blocking(k, |k| wait4(k, a)),
        bsd::SYS_waitid | bsd::SYS_waitid_nocancel => crate::workq::blocking(k, |k| waitid(k, a)),
        bsd::SYS_kill => kill(k, a),
        bsd::SYS_proc_info if a.x[0] == PROC_INFO_CALL_SET_DYLD_IMAGES => set_dyld_images(k, a),
        bsd::SYS_proc_info if a.x[0] == crate::forward::PROC_INFO_CALL_SETCONTROL => {
            set_control(k, a)
        }
        bsd::SYS_setpriority => setpriority(k, a),
        bsd::SYS_getpriority => getpriority(k, a),
        bsd::SYS_getpid => Ok((k.process.pid as u64, 0)),
        bsd::SYS_getppid => getppid(k),
        bsd::SYS_getpgrp => getpgid(k, 0, false),
        bsd::SYS_getpgid => getpgid(k, a.int(0), false),
        bsd::SYS_getsid => getpgid(k, a.int(0), true),
        bsd::SYS_setpgid => setpgid(k, a.int(0), a.int(1)),
        bsd::SYS_setsid => setsid(k),
        bsd::SYS_chdir => chdir(k, a),
        bsd::SYS_fchdir => fchdir(k, a.int(0)),
        bsd::SYS___pthread_chdir => pthread_chdir(k, a),
        bsd::SYS___pthread_fchdir => pthread_fchdir(k, a.int(0)),
        bsd::SYS_minherit => crate::vm::inherit_range(k, a.x[0], a.x[1], a.x[2] as u32)
            .map(|()| (0, 0))
            .map_err(|_| libc::EINVAL),
        _ => return None,
    })
}

/// `task_info` on the guest's own task: a request's flavor and count follow
/// its header and NDR record.
const TASK_INFO: u32 = 3405;
const TASK_INFO_FLAVOR: usize = 32;
const TASK_INFO_COUNT: usize = 36;
const TASK_AUDIT_TOKEN: u32 = 15;
const TASK_DYLD_INFO: u32 = 17;
const PROC_INFO_CALL_SET_DYLD_IMAGES: u64 = 15;
/// The `PROC_INFO_CALL_SETCONTROL` flavor that names the calling thread.
const PROC_SELFSET_THREADNAME: u64 = 2;
/// `task_dyld_info` in `natural_t`s, and without its format, which older callers omit.
const TASK_DYLD_INFO_COUNT: u32 = 5;
const TASK_LEGACY_DYLD_INFO_COUNT: u32 = 4;
const TASK_DYLD_ALL_IMAGE_INFO_64: u32 = 1;
const KERN_INVALID_ARGUMENT: u32 = 4;
const KERN_SUCCESS: u32 = 0;

/// The audit token of a guest process that is a child, which is its stub's.
pub(crate) fn child_audit_token(k: &Kernel) -> Option<[u32; crate::stub::AUDIT_TOKEN_WORDS]> {
    Some(k.process.stub.lock().unwrap().as_ref()?.audit_token())
}

/// Answer a MIG routine on the guest's own task whose answer is the guest
/// process's rather than the companion's, or `None` to make it as usual.
///
/// The audit token of a child is its stub's, so the pid in it is the pid
/// `getpid` returns and host services see the stub's identity.
pub(crate) fn task_routine(k: &Kernel, id: u32, req: &[u8]) -> Option<(u32, Vec<u8>)> {
    let u32_at = |at: usize| {
        req.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    if id != TASK_INFO {
        return None;
    }
    let count = u32_at(TASK_INFO_COUNT)?;
    let words: Vec<u32> = match u32_at(TASK_INFO_FLAVOR)? {
        TASK_AUDIT_TOKEN => {
            let token = child_audit_token(k)?;
            if (count as usize) < token.len() {
                return Some((KERN_INVALID_ARGUMENT, Vec::new()));
            }
            token.to_vec()
        }
        TASK_DYLD_INFO => {
            if count < TASK_LEGACY_DYLD_INFO_COUNT {
                return Some((KERN_INVALID_ARGUMENT, Vec::new()));
            }
            let info = *k.process.all_image_info.lock().unwrap();
            let halves = |v: u64| [v as u32, (v >> 32) as u32];
            let mut words = [halves(info.addr), halves(info.size)].concat();
            if count >= TASK_DYLD_INFO_COUNT {
                words.push(TASK_DYLD_ALL_IMAGE_INFO_64);
            }
            words
        }
        _ => return None,
    };
    let mut args = (words.len() as u32).to_le_bytes().to_vec();
    args.extend(words.iter().flat_map(|w| w.to_le_bytes()));
    Some((KERN_SUCCESS, args))
}

/// `proc_info(PROC_INFO_CALL_SET_DYLD_IMAGES, pid, 0, 0, buffer, size)`:
/// dyld naming its image list. xnu takes it only from the process itself,
/// and only while none is recorded: exec records the dynamic linker's.
pub(crate) fn set_dyld_images(k: &Kernel, a: &Args) -> SysResult {
    let (pid, addr, size) = (a.int(1), a.x[4], a.x[5] as u32);
    let mut info = k.process.all_image_info.lock().unwrap();
    if pid != k.process.pid || addr == 0 || size == 0 || info.addr != 0 {
        return Err(libc::EINVAL);
    }
    *info = crate::kernel::DyldImageInfo {
        addr,
        size: u64::from(size),
    };
    Ok((0, 0))
}

/// `proc_info(PROC_INFO_CALL_SETCONTROL, pid, flavor, arg, buffer, size)`:
/// xnu takes it only for the caller's own pid, and on the host the caller
/// is the companion, whose pid only the first guest process shares.
pub(crate) fn set_control(k: &mut Kernel, a: &Args) -> SysResult {
    let flavor = a.x[2];
    if a.int(1) != k.process.pid {
        return Err(libc::EINVAL);
    }
    // A thread's name is its own, and a guest thread runs on its host thread.
    if flavor != PROC_SELFSET_THREADNAME && !is_initial(&k.process) {
        // FIXME (ACCURACY): process-wide controls of a guest other than the
        // first would be the companion's.
        eprintln!(
            "[hv] refusing proc_info set control {flavor} on guest process {}",
            k.process.pid
        );
        return Err(libc::ENOTSUP);
    }
    let mut host = *a;
    // SAFETY: no arguments.
    host.x[1] = unsafe { libc::getpid() } as u64;
    crate::forward::forward(k, crate::numbers::bsd::SYS_proc_info, &host)
        .expect("proc_info is a forwarded call")
}

/// `chdir(path)`.
pub(crate) fn chdir(k: &mut Kernel, a: &Args) -> SysResult {
    let path = std::ffi::CString::new(guest_path(k, a.x[0])?).map_err(|_| libc::EINVAL)?;
    // Relative to this thread's directory, which is the process's.
    // SAFETY: a NUL-terminated path; returns a new descriptor or -1.
    let fd = unsafe { libc::open(path.as_ptr(), O_SEARCH | libc::O_CLOEXEC) };
    if fd == -1 {
        return Err(host_errno());
    }
    k.process.cwd.set(HostFd::new(fd, Kind::Plain, None));
    apply_cwd(k);
    Ok((0, 0))
}

/// `fchdir(fd)`.
pub(crate) fn fchdir(k: &mut Kernel, fd: i32) -> SysResult {
    let dir = directory(&k.process.fds.lock().unwrap(), fd)?;
    k.process.cwd.set(dir);
    apply_cwd(k);
    Ok((0, 0))
}

/// `__pthread_fchdir(fd)`: a directory for the calling thread alone, or
/// with -1 its process's again.
pub(crate) fn pthread_fchdir(k: &mut Kernel, fd: i32) -> SysResult {
    if fd == -1 {
        k.cwd_generation = STALE_CWD;
        apply_cwd(k);
        return Ok((0, 0));
    }
    let dir = directory(&k.process.fds.lock().unwrap(), fd)?;
    // SAFETY: a live directory descriptor.
    if unsafe { pthread_fchdir_np(dir.raw()) } != 0 {
        return Err(host_errno());
    }
    k.cwd_generation = OWN_CWD;
    Ok((0, 0))
}

/// `__pthread_chdir(path)`.
pub(crate) fn pthread_chdir(k: &mut Kernel, a: &Args) -> SysResult {
    let path = std::ffi::CString::new(guest_path(k, a.x[0])?).map_err(|_| libc::EINVAL)?;
    unsafe extern "C" {
        fn pthread_chdir_np(path: *const libc::c_char) -> libc::c_int;
    }
    // SAFETY: a NUL-terminated path.
    if unsafe { pthread_chdir_np(path.as_ptr()) } != 0 {
        return Err(host_errno());
    }
    k.cwd_generation = OWN_CWD;
    Ok((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_status_matches_libc_macros() {
        let status = exited(3);
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 3);
        let status = signaled(libc::SIGTERM);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGTERM);
    }

    /// Spawn attributes and file actions as the host's libc lays them out.
    #[test]
    fn parses_libc_spawn_attributes_and_file_actions() {
        // SAFETY: the objects are initialized, used and destroyed here.
        unsafe {
            let mut attr: libc::posix_spawnattr_t = core::ptr::null_mut();
            libc::posix_spawnattr_init(&mut attr);
            libc::posix_spawnattr_setflags(
                &mut attr,
                (POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_CLOEXEC_DEFAULT) as libc::c_short,
            );
            libc::posix_spawnattr_setpgroup(&mut attr, 4242);
            let mut mask: libc::sigset_t = 0;
            libc::sigaddset(&mut mask, libc::SIGUSR1);
            libc::posix_spawnattr_setsigmask(&mut attr, &mask);
            let raw = core::slice::from_raw_parts(attr.cast::<u8>(), ATTR_MIN_SIZE);
            assert_eq!(
                parse_attr(raw),
                SpawnAttr {
                    flags: POSIX_SPAWN_SETPGROUP | POSIX_SPAWN_CLOEXEC_DEFAULT,
                    sigdefault: 0,
                    sigmask: 1 << (libc::SIGUSR1 - 1),
                    pgroup: 4242,
                }
            );
            libc::posix_spawnattr_destroy(&mut attr);

            let mut fa: libc::posix_spawn_file_actions_t = core::ptr::null_mut();
            libc::posix_spawn_file_actions_init(&mut fa);
            libc::posix_spawn_file_actions_addopen(
                &mut fa,
                5,
                c"/tmp/x".as_ptr(),
                libc::O_CREAT,
                0o644,
            );
            libc::posix_spawn_file_actions_adddup2(&mut fa, 7, 1);
            libc::posix_spawn_file_actions_addclose(&mut fa, 9);
            let count = *(fa.cast::<i32>()).add(1) as usize;
            let raw =
                core::slice::from_raw_parts(fa.cast::<u8>(), ACTIONS_HEADER + count * ACTION_SIZE);
            assert_eq!(
                parse_file_actions(raw).unwrap(),
                vec![
                    FileAction::Open {
                        fd: 5,
                        flags: libc::O_CREAT,
                        mode: 0o644,
                        path: "/tmp/x".into(),
                    },
                    FileAction::Dup2 { from: 7, to: 1 },
                    FileAction::Close(9),
                ]
            );
            libc::posix_spawn_file_actions_destroy(&mut fa);
        }
    }

    #[test]
    fn file_actions_rearrange_descriptors() {
        let mut fds = FdTable::default();
        let mut pipe = [0; 2];
        // SAFETY: valid out-array of two.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        fds.install(pipe[0], Kind::Plain, None).unwrap();
        fds.install(pipe[1], Kind::Plain, None).unwrap();
        let actions = [FileAction::Dup2 { from: 1, to: 4 }, FileAction::Close(1)];
        apply_file_actions(&actions, &mut fds, &Cwd::default(), true).unwrap();
        assert!(!fds.is_open(0), "not named by an action");
        assert!(!fds.is_open(1));
        let fd = fds.host(4).unwrap();
        // SAFETY: fd is owned by fds and F_GETFL takes no other arguments.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_ACCMODE,
            libc::O_WRONLY
        );
    }
}
