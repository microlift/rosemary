//! The machine, its limits, and its terminals.

use std::ffi::{CStr, VaList};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console as con;
use windows_sys::Win32::System::Diagnostics::Debug::OutputDebugStringA;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::{
    ComputerNameDnsHostname, GetComputerNameExW, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows_sys::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetCurrentThread, IDLE_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, SetPriorityClass, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    THREAD_PRIORITY_IDLE, THREAD_PRIORITY_LOWEST, THREAD_PRIORITY_NORMAL,
};

use super::errno::{Res, check, returning, status};
use super::*;

/// How many descriptors a process may have; Windows itself has no such limit.
static OPEN_FILES: AtomicU32 = AtomicU32::new(4096);
const OPEN_FILES_MOST: u32 = 1 << 20;

pub const RUSAGE_CHILDREN: c_int = -1;
pub const RUSAGE_THREAD: c_int = 1;

pub(crate) fn host_name() -> String {
    let mut buffer = [0u16; 256];
    let mut len = buffer.len() as u32;
    // SAFETY: a buffer with its length.
    let ok = unsafe { GetComputerNameExW(ComputerNameDnsHostname, buffer.as_mut_ptr(), &mut len) };
    match ok {
        0 => "localhost".into(),
        _ => super::path::from_wide(&buffer)
            .to_string_lossy()
            .into_owned(),
    }
}

/// Every process and the one that started it.
pub fn processes() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: a structure with its size, and a handle closed once.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut more = Process32FirstW(snapshot, &mut entry);
        while more != 0 {
            out.push((entry.th32ProcessID, entry.th32ParentProcessID));
            more = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
    }
    out
}

pub(crate) fn parent_of(pid: u32) -> Option<u32> {
    processes()
        .into_iter()
        .find(|(one, _)| *one == pid)
        .map(|(_, parent)| parent)
}

fn physical_memory() -> u64 {
    let mut info = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: a structure with its size.
    match unsafe { GlobalMemoryStatusEx(&mut info) } {
        0 => 0,
        _ => info.ullTotalPhys,
    }
}

/// `_POSIX_VERSION` and the like: the 2008 edition.
const EDITION: c_long = 200_809;

pub unsafe extern "C" fn sysconf(name: c_int) -> c_long {
    match name {
        _SC_PAGESIZE => super::memory::PAGE as c_long,
        _SC_PHYS_PAGES => (physical_memory() / super::memory::PAGE as u64) as c_long,
        _SC_NPROCESSORS_ONLN | _SC_NPROCESSORS_CONF => super::thread::processors().0 as c_long,
        _SC_CLK_TCK => 100,
        _SC_OPEN_MAX => c_long::from(OPEN_FILES.load(Ordering::Relaxed)),
        _SC_VERSION
        | _SC_2_VERSION
        | _SC_2_C_BIND
        | _SC_REALTIME_SIGNALS
        | _SC_FSYNC
        | _SC_MAPPED_FILES
        | _SC_MEMLOCK_RANGE
        | _SC_MEMORY_PROTECTION
        | _SC_SEMAPHORES
        | _SC_SHARED_MEMORY_OBJECTS => EDITION,
        _SC_ARG_MAX => 32_767,
        _SC_IOV_MAX | _SC_THREAD_KEYS_MAX => 1024,
        _SC_NGROUPS_MAX => 65_536,
        _SC_STREAM_MAX => 16,
        _SC_TZNAME_MAX => 6,
        _SC_RTSIG_MAX => 32,
        _SC_SEM_VALUE_MAX | _SC_ATEXIT_MAX | _SC_DELAYTIMER_MAX => c_long::from(c_int::MAX),
        _SC_BC_BASE_MAX | _SC_BC_SCALE_MAX => 99,
        _SC_BC_DIM_MAX | _SC_LINE_MAX => 2048,
        _SC_BC_STRING_MAX => 1000,
        _SC_COLL_WEIGHTS_MAX => 255,
        _SC_EXPR_NEST_MAX => 32,
        _SC_RE_DUP_MAX => 32_767,
        _SC_LOGIN_NAME_MAX => 256,
        _SC_HOST_NAME_MAX => 64,
        _SC_TTY_NAME_MAX => 32,
        _SC_GETGR_R_SIZE_MAX | _SC_GETPW_R_SIZE_MAX => 1024,
        _SC_THREAD_DESTRUCTOR_ITERATIONS => 4,
        _SC_THREAD_STACK_MIN => 16_384,
        // POSIX's way of saying "not supported" or "no limit": no error.
        _SC_CHILD_MAX
        | _SC_JOB_CONTROL
        | _SC_SAVED_IDS
        | _SC_PRIORITY_SCHEDULING
        | _SC_ASYNCHRONOUS_IO
        | _SC_PRIORITIZED_IO
        | _SC_SYNCHRONIZED_IO
        | _SC_MEMLOCK
        | _SC_MESSAGE_PASSING
        | _SC_AIO_LISTIO_MAX
        | _SC_AIO_MAX
        | _SC_AIO_PRIO_DELTA_MAX
        | _SC_MQ_OPEN_MAX
        | _SC_SEM_NSEMS_MAX
        | _SC_SIGQUEUE_MAX
        | _SC_TIMER_MAX
        | _SC_THREAD_THREADS_MAX
        | _SC_2_C_DEV
        | _SC_2_FORT_DEV
        | _SC_2_FORT_RUN
        | _SC_2_SW_DEV
        | _SC_2_LOCALEDEF
        | _SC_2_CHAR_TERM
        | _SC_2_UPE => -1,
        _ => returning(Err(EINVAL), -1),
    }
}

pub unsafe extern "C" fn confstr(name: c_int, out: *mut c_char, size: size_t) -> size_t {
    if name != _CS_PATH {
        return returning(Err(EINVAL), 0);
    }
    const PATH: &[u8] = b"/bin:/usr/bin";
    if size > 0 && !out.is_null() {
        let len = PATH.len().min(size - 1);
        // SAFETY: the caller's buffer, which holds this much and a NUL.
        let _ = unsafe { super::path::copy_out(&PATH[..len], out, size) };
    }
    PATH.len() + 1
}

pub unsafe extern "C" fn getrlimit(resource: c_uint, out: *mut rlimit) -> c_int {
    let (current, most) = match resource {
        RLIMIT_NOFILE => (
            u64::from(OPEN_FILES.load(Ordering::Relaxed)),
            u64::from(OPEN_FILES_MOST),
        ),
        // What a thread is given unless it asks.
        RLIMIT_STACK => (8 << 20, RLIM_INFINITY),
        _ => (RLIM_INFINITY, RLIM_INFINITY),
    };
    // SAFETY: the caller's object.
    unsafe {
        out.write(rlimit {
            rlim_cur: current,
            rlim_max: most,
        });
    }
    0
}

pub unsafe extern "C" fn setrlimit(resource: c_uint, limit: *const rlimit) -> c_int {
    // SAFETY: the caller's object.
    let limit = unsafe { *limit };
    status((|| {
        if limit.rlim_cur > limit.rlim_max {
            return Err(EINVAL);
        }
        match resource {
            RLIMIT_NOFILE if limit.rlim_cur > u64::from(OPEN_FILES_MOST) => Err(EPERM),
            RLIMIT_NOFILE => {
                OPEN_FILES.store(limit.rlim_cur as u32, Ordering::Relaxed);
                Ok(())
            }
            // The others cannot be enforced, so only no limit can be set.
            _ if limit.rlim_cur == RLIM_INFINITY || resource == RLIMIT_STACK => Ok(()),
            _ => Err(EPERM),
        }
    })())
}

/// Ticks of 100 ns, as `FILETIME` counts them.
fn ticks(time: FILETIME) -> u64 {
    u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime)
}

pub(crate) fn usage_of(kernel: FILETIME, user: FILETIME) -> rusage {
    /// What every child reaped so far spent.
    const TICKS_PER_SECOND: u64 = 10_000_000;
    let time = |ticks: u64| timeval {
        tv_sec: (ticks / TICKS_PER_SECOND) as time_t,
        tv_usec: (ticks % TICKS_PER_SECOND / 10) as suseconds_t,
    };
    // SAFETY: all integers.
    let mut usage: rusage = unsafe { std::mem::zeroed() };
    usage.ru_utime = time(ticks(user));
    usage.ru_stime = time(ticks(kernel));
    usage
}

static CHILDREN: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Counts a reaped child's time for [`RUSAGE_CHILDREN`].
pub(crate) fn add_child(kernel: FILETIME, user: FILETIME) {
    for (total, time) in CHILDREN.iter().zip([kernel, user]) {
        total.fetch_add(ticks(time), Ordering::Relaxed);
    }
}

pub unsafe extern "C" fn getrusage(who: c_int, out: *mut rusage) -> c_int {
    let usage: Res<rusage> = (|| match who {
        RUSAGE_SELF => {
            let (kernel, user) = super::time::process_times()?;
            let mut usage = usage_of(kernel, user);
            let mut memory = PROCESS_MEMORY_COUNTERS::default();
            let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            // SAFETY: a structure with its size.
            check(unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, size) })?;
            usage.ru_maxrss = (memory.PeakWorkingSetSize / 1024) as c_long;
            usage.ru_minflt = c_long::from(memory.PageFaultCount);
            Ok(usage)
        }
        RUSAGE_THREAD => {
            let (kernel, user) = super::time::thread_times()?;
            Ok(usage_of(kernel, user))
        }
        RUSAGE_CHILDREN => {
            let [kernel, user] = [&CHILDREN[0], &CHILDREN[1]].map(|total| {
                let total = total.load(Ordering::Relaxed);
                FILETIME {
                    dwLowDateTime: total as u32,
                    dwHighDateTime: (total >> 32) as u32,
                }
            });
            Ok(usage_of(kernel, user))
        }
        _ => Err(EINVAL),
    })();
    // SAFETY: the caller's object.
    status(usage.map(|usage| unsafe { out.write(usage) }))
}

/// What a nice value may be.
const NICE: std::ops::RangeInclusive<c_int> = -20..=19;
/// From here on a process is to have only what others leave.
const NICE_BACKGROUND: c_int = 10;

/// What this process was last given, which Windows keeps only the class of.
static PROCESS_NICE: AtomicI32 = AtomicI32::new(0);

thread_local! {
    static THREAD_NICE: std::cell::Cell<c_int> = const { std::cell::Cell::new(0) };
}

enum Target {
    Thread,
    Process,
}

/// What `who` names. As on Linux that is a thread when it is 0, and
/// here the whole process when it is this one's id.
///
/// FIXME (ACCURACY): no other process, group or user can be named, and a new thread
/// begins at 0 and not at its maker's.
fn target(which: c_uint, who: id_t) -> Res<Target> {
    // SAFETY: it asks nothing of its caller.
    let me = unsafe { getpid() } as id_t;
    match (which, who) {
        (PRIO_PROCESS, 0) => Ok(Target::Thread),
        (PRIO_PROCESS, who) if who == me => Ok(Target::Process),
        _ => Err(ESRCH),
    }
}

pub unsafe extern "C" fn getpriority(which: c_uint, who: id_t) -> c_int {
    let nice = target(which, who).map(|target| match target {
        Target::Thread => THREAD_NICE.get(),
        Target::Process => PROCESS_NICE.load(Ordering::Relaxed),
    });
    returning(nice, -1)
}

/// FIXME (ACCURACY): Windows has a handful of priorities below the ordinary one, so
/// near nice values are the same. Those above it are refused, as for lack of privilege.
pub unsafe extern "C" fn setpriority(which: c_uint, who: id_t, priority: c_int) -> c_int {
    let nice = priority.clamp(*NICE.start(), *NICE.end());
    let set = || {
        if nice < 0 {
            return Err(EACCES);
        }
        match target(which, who)? {
            Target::Process => {
                let class = match nice {
                    0 => NORMAL_PRIORITY_CLASS,
                    1..NICE_BACKGROUND => BELOW_NORMAL_PRIORITY_CLASS,
                    _ => IDLE_PRIORITY_CLASS,
                };
                // SAFETY: this process, and one of the classes.
                check(unsafe { SetPriorityClass(GetCurrentProcess(), class) })?;
                PROCESS_NICE.store(nice, Ordering::Relaxed);
            }
            Target::Thread => {
                let level = match nice {
                    0 => THREAD_PRIORITY_NORMAL,
                    1..NICE_BACKGROUND => THREAD_PRIORITY_BELOW_NORMAL,
                    _ if nice == *NICE.end() => THREAD_PRIORITY_IDLE,
                    _ => THREAD_PRIORITY_LOWEST,
                };
                // SAFETY: the calling thread, and one of the levels.
                check(unsafe { SetThreadPriority(GetCurrentThread(), level) })?;
                THREAD_NICE.set(nice);
            }
        }
        Ok(())
    };
    status(set())
}

pub fn makedev(major: c_uint, minor: c_uint) -> dev_t {
    let (major, minor) = (u64::from(major), u64::from(minor));
    (major & 0xffff_f000) << 32
        | (major & 0xfff) << 8
        | (minor & 0xffff_ff00) << 12
        | (minor & 0xff)
}

pub fn major(device: dev_t) -> c_uint {
    ((device & 0xffff_f000_0000_0000) >> 32 | (device & 0xf_ff00) >> 8) as c_uint
}

pub fn minor(device: dev_t) -> c_uint {
    ((device & 0xfff_fff0_0000) >> 12 | (device & 0xff)) as c_uint
}

/// Sends a message to whoever listens to this process's debugging output.
///
/// Its format may hold `%s` and `%%`: every caller here renders its own text.
pub unsafe extern "C" fn syslog(_priority: c_int, format: *const c_char, mut args: ...) {
    let mut text = Vec::new();
    // SAFETY: the caller's strings, one for each `%s`.
    unsafe {
        let mut format = CStr::from_ptr(format).to_bytes().iter();
        while let Some(&byte) = format.next() {
            match (byte, format.as_slice().first()) {
                (b'%', Some(b's')) => {
                    format.next();
                    let argument = args.next_arg::<*const c_char>();
                    text.extend_from_slice(CStr::from_ptr(argument).to_bytes());
                }
                (b'%', Some(b'%')) => {
                    format.next();
                    text.push(b'%');
                }
                (b'%', _) => return,
                _ => text.push(byte),
            }
        }
        text.extend_from_slice(b"\n\0");
        OutputDebugStringA(text.as_ptr());
    }
}

pub unsafe extern "C" fn sendfile(
    to: c_int,
    from: c_int,
    offset: *mut off_t,
    count: size_t,
) -> ssize_t {
    const CHUNK: usize = 1 << 16;
    let mut buffer = vec![0u8; count.min(CHUNK)];
    let mut sent = 0;
    while sent < count {
        let want = (count - sent).min(CHUNK);
        // SAFETY: a buffer of at least `want` bytes, and the caller's offset or null.
        let written = unsafe {
            let start = offset.as_ref().map(|start| start + sent as off_t);
            let got = match start {
                Some(start) => pread(from, buffer.as_mut_ptr().cast(), want, start),
                None => read(from, buffer.as_mut_ptr().cast(), want),
            };
            if got <= 0 {
                if got < 0 && sent == 0 {
                    return got;
                }
                break;
            }
            let written = write(to, buffer.as_ptr().cast(), got as usize);
            if start.is_none() && written < got {
                // What was read and not sent is still to be read.
                lseek(from, written.max(0) as off_t - got as off_t, SEEK_CUR);
            }
            if written < got {
                sent += written.max(0) as usize;
                if sent == 0 {
                    return -1;
                }
                break;
            }
            written
        };
        sent += written as usize;
    }
    // SAFETY: the caller's object, or null.
    if let Some(offset) = unsafe { offset.as_mut() } {
        *offset += sent as off_t;
    }
    sent as ssize_t
}

/// The console behind `fd`, if that is what it is.
fn console(fd: c_int) -> Res<HANDLE> {
    let handle = super::fd::get(fd)?.object.handle().ok_or(ENOTTY)?;
    match super::file::is_console(handle) {
        true => Ok(handle),
        false => Err(ENOTTY),
    }
}

fn console_mode(handle: HANDLE) -> Res<u32> {
    let mut mode = 0;
    // SAFETY: a console's handle.
    check(unsafe { con::GetConsoleMode(handle, &mut mode) })?;
    Ok(mode)
}

/// Whether `handle` is a console's screen and not its keyboard.
fn is_screen(handle: HANDLE) -> bool {
    let mut info = con::CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: a console's handle.
    unsafe { con::GetConsoleScreenBufferInfo(handle, &mut info) != 0 }
}

/// The size of a console's window, whichever of its handles this is.
fn window_size(handle: HANDLE) -> Res<winsize> {
    let mut info = con::CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: a writable structure.
    unsafe {
        if con::GetConsoleScreenBufferInfo(handle, &mut info) == 0 {
            let screen = con::GetStdHandle(con::STD_OUTPUT_HANDLE);
            check(con::GetConsoleScreenBufferInfo(screen, &mut info)).map_err(|_| ENOTTY)?;
        }
    }
    let window = info.srWindow;
    Ok(winsize {
        ws_row: (window.Bottom - window.Top + 1) as c_ushort,
        ws_col: (window.Right - window.Left + 1) as c_ushort,
        ws_xpixel: 0,
        ws_ypixel: 0,
    })
}

unsafe fn control(fd: c_int, request: c_ulong, mut args: VaList) -> Res<c_int> {
    let object = super::fd::get(fd)?;
    // SAFETY: each request's argument is of the type it takes.
    unsafe {
        match request {
            FIOCLEX | FIONCLEX => {
                let flag = if request == FIOCLEX { FD_CLOEXEC } else { 0 };
                return Ok(fcntl(fd, F_SETFD, flag));
            }
            FIONBIO => {
                let on = *args.next_arg::<*const c_int>() != 0;
                let flags = object.flags() & !O_NONBLOCK;
                return Ok(fcntl(fd, F_SETFL, flags | if on { O_NONBLOCK } else { 0 }));
            }
            FIONREAD => *args.next_arg::<*mut c_int>() = object.object.waiting()? as c_int,
            TIOCGWINSZ => *args.next_arg::<*mut winsize>() = window_size(console(fd)?)?,
            TIOCGPGRP => {
                console(fd)?;
                *args.next_arg::<*mut pid_t>() = getpgrp();
            }
            TIOCSPGRP | TIOCSCTTY | TIOCNOTTY | TIOCEXCL | TIOCNXCL => {
                console(fd)?;
            }
            TIOCOUTQ => {
                console(fd)?;
                *args.next_arg::<*mut c_int>() = 0;
            }
            _ => return Err(ENOTTY),
        }
    }
    Ok(0)
}

/// What `ioctl` takes a request as.
pub type Ioctl = c_ulong;

pub unsafe extern "C" fn ioctl(fd: c_int, request: c_ulong, args: ...) -> c_int {
    // SAFETY: the caller's argument.
    returning(unsafe { control(fd, request, args) }, -1)
}

/// A console's settings, as far as it has them.
fn settings(handle: HANDLE) -> Res<termios> {
    let mode = console_mode(handle)?;
    let on = |bit: u32, flag: tcflag_t| if mode & bit != 0 { flag } else { 0 };
    let mut cc = [0; NCCS];
    /// The control character a letter makes.
    const fn ctrl(letter: u8) -> cc_t {
        letter & 0x1f
    }
    for (index, value) in [
        (VINTR, ctrl(b'C')),
        (VQUIT, ctrl(b'\\')),
        (VERASE, 0x7f),
        (VKILL, ctrl(b'U')),
        (VEOF, ctrl(b'D')),
        (VMIN, 1),
        (VSTART, ctrl(b'Q')),
        (VSTOP, ctrl(b'S')),
        (VSUSP, ctrl(b'Z')),
        (VREPRINT, ctrl(b'R')),
        (VDISCARD, ctrl(b'O')),
        (VWERASE, ctrl(b'W')),
        (VLNEXT, ctrl(b'V')),
    ] {
        cc[index] = value;
    }
    let mut out = termios {
        c_iflag: ICRNL,
        c_oflag: OPOST | ONLCR,
        c_cflag: CS8 | CREAD,
        c_lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | IEXTEN,
        c_line: 0,
        c_cc: cc,
        c_ispeed: B38400,
        c_ospeed: B38400,
    };
    if is_screen(handle) {
        out.c_oflag = on(con::ENABLE_PROCESSED_OUTPUT, OPOST)
            | match mode & con::DISABLE_NEWLINE_AUTO_RETURN {
                0 => ONLCR,
                _ => 0,
            };
    } else {
        out.c_lflag = on(con::ENABLE_PROCESSED_INPUT, ISIG)
            | on(con::ENABLE_LINE_INPUT, ICANON | IEXTEN)
            | on(con::ENABLE_ECHO_INPUT, ECHO | ECHOE | ECHOK);
    }
    Ok(out)
}

pub unsafe extern "C" fn tcgetattr(fd: c_int, out: *mut termios) -> c_int {
    // SAFETY: the caller's object.
    status(
        console(fd)
            .and_then(settings)
            .map(|settings| unsafe { out.write(settings) }),
    )
}

pub unsafe extern "C" fn tcsetattr(fd: c_int, _when: c_int, settings: *const termios) -> c_int {
    // SAFETY: the caller's object.
    let settings = unsafe { &*settings };
    status(console(fd).and_then(|handle| {
        let mut mode = console_mode(handle)?;
        let mut set = |bit: u32, on: bool| {
            mode = if on { mode | bit } else { mode & !bit };
        };
        if is_screen(handle) {
            set(con::ENABLE_PROCESSED_OUTPUT, settings.c_oflag & OPOST != 0);
            set(
                con::DISABLE_NEWLINE_AUTO_RETURN,
                settings.c_oflag & ONLCR == 0,
            );
        } else {
            let lines = settings.c_lflag & ICANON != 0;
            set(con::ENABLE_PROCESSED_INPUT, settings.c_lflag & ISIG != 0);
            set(con::ENABLE_LINE_INPUT, lines);
            // Win32 echoes only what it also gathers into lines.
            set(
                con::ENABLE_ECHO_INPUT,
                lines && settings.c_lflag & ECHO != 0,
            );
            // Arrow keys and the like arrive as a Unix terminal sends them.
            set(con::ENABLE_VIRTUAL_TERMINAL_INPUT, !lines);
        }
        // SAFETY: a console's handle.
        check(unsafe { con::SetConsoleMode(handle, mode) })
    }))
}

pub unsafe extern "C" fn cfgetispeed(settings: *const termios) -> speed_t {
    // SAFETY: the caller's object.
    unsafe { (*settings).c_ispeed }
}

pub unsafe extern "C" fn cfgetospeed(settings: *const termios) -> speed_t {
    // SAFETY: the caller's object.
    unsafe { (*settings).c_ospeed }
}

pub unsafe extern "C" fn cfsetispeed(settings: *mut termios, speed: speed_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe { (*settings).c_ispeed = speed };
    0
}

pub unsafe extern "C" fn cfsetospeed(settings: *mut termios, speed: speed_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe { (*settings).c_ospeed = speed };
    0
}

/// What Windows has no counterpart to.
macro_rules! unsupported {
    ($($name:ident($($type:ty),*) -> $out:ty = $errno:ident;)*) => {$(
        pub unsafe extern "C" fn $name($(_: $type),*) -> $out {
            returning(Err($errno), -1)
        }
    )*};
}

unsupported! {
    posix_openpt(c_int) -> c_int = ENOSYS;
    grantpt(c_int) -> c_int = ENOTTY;
    unlockpt(c_int) -> c_int = ENOTTY;
    openpty(*mut c_int, *mut c_int, *mut c_char, *const termios, *const winsize) -> c_int = ENOSYS;
    semget(key_t, c_int, c_int) -> c_int = ENOSYS;
    getxattr(*const c_char, *const c_char, *mut c_void, size_t) -> ssize_t = ENOTSUP;
    lgetxattr(*const c_char, *const c_char, *mut c_void, size_t) -> ssize_t = ENOTSUP;
    fgetxattr(c_int, *const c_char, *mut c_void, size_t) -> ssize_t = ENOTSUP;
    setxattr(*const c_char, *const c_char, *const c_void, size_t, c_int) -> c_int = ENOTSUP;
    lsetxattr(*const c_char, *const c_char, *const c_void, size_t, c_int) -> c_int = ENOTSUP;
    fsetxattr(c_int, *const c_char, *const c_void, size_t, c_int) -> c_int = ENOTSUP;
    removexattr(*const c_char, *const c_char) -> c_int = ENOTSUP;
    lremovexattr(*const c_char, *const c_char) -> c_int = ENOTSUP;
    fremovexattr(c_int, *const c_char) -> c_int = ENOTSUP;
}

/// A file with no attributes has an empty list of them.
macro_rules! no_attributes {
    ($($name:ident($type:ty);)*) => {$(
        pub unsafe extern "C" fn $name(_: $type, _: *mut c_char, _: size_t) -> ssize_t {
            0
        }
    )*};
}

no_attributes! {
    listxattr(*const c_char);
    llistxattr(*const c_char);
    flistxattr(c_int);
}

pub unsafe extern "C" fn semctl(_: c_int, _: c_int, _: c_int, _: ...) -> c_int {
    returning(Err(ENOSYS), -1)
}

pub unsafe extern "C" fn ptsname_r(_: c_int, _: *mut c_char, _: size_t) -> c_int {
    ENOTTY
}

pub unsafe extern "C" fn nice(more: c_int) -> c_int {
    // SAFETY: neither asks anything of its caller.
    unsafe {
        let me = getpid() as id_t;
        let nice = getpriority(PRIO_PROCESS, me).saturating_add(more);
        let nice = nice.clamp(*NICE.start(), *NICE.end());
        match setpriority(PRIO_PROCESS, me, nice) {
            0 => nice,
            // Which this one calls by another name.
            _ => returning(Err(EPERM), -1),
        }
    }
}

pub unsafe extern "C" fn getpagesize() -> c_int {
    // SAFETY: it asks nothing of its caller.
    unsafe { sysconf(_SC_PAGESIZE) as c_int }
}

pub unsafe extern "C" fn getdtablesize() -> c_int {
    OPEN_FILES.load(Ordering::Relaxed) as c_int
}

/// There is no load average to give, which is an answer the call has.
pub unsafe extern "C" fn getloadavg(_: *mut c_double, _: c_int) -> c_int {
    -1
}

/// Runs `then` if `fd` is a console.
fn on_console(fd: c_int, then: impl FnOnce(HANDLE) -> Res<()>) -> c_int {
    status(console(fd).and_then(then))
}

/// A console's output is never waited for.
pub unsafe extern "C" fn tcdrain(fd: c_int) -> c_int {
    on_console(fd, |_| Ok(()))
}

pub unsafe extern "C" fn tcflush(fd: c_int, _queue: c_int) -> c_int {
    on_console(fd, |handle| match is_screen(handle) {
        true => Ok(()),
        // SAFETY: a console's handle.
        false => check(unsafe { con::FlushConsoleInputBuffer(handle) }),
    })
}

pub unsafe extern "C" fn tcflow(fd: c_int, _action: c_int) -> c_int {
    on_console(fd, |_| Ok(()))
}

pub unsafe extern "C" fn tcsendbreak(fd: c_int, _duration: c_int) -> c_int {
    on_console(fd, |_| Ok(()))
}

/// Windows has no job control: whoever asks is in the foreground.
pub unsafe extern "C" fn tcgetpgrp(fd: c_int) -> pid_t {
    returning(
        // SAFETY: it asks nothing of its caller.
        console(fd).map(|_| unsafe { getpgrp() }),
        -1,
    )
}

pub unsafe extern "C" fn tcsetpgrp(fd: c_int, _group: pid_t) -> c_int {
    on_console(fd, |_| Ok(()))
}

pub unsafe extern "C" fn ttyname_r(fd: c_int, out: *mut c_char, size: size_t) -> c_int {
    // SAFETY: the caller's buffer.
    let result = console(fd).and_then(|_| unsafe { super::path::copy_out(b"/dev/tty", out, size) });
    result.err().unwrap_or(0)
}

pub unsafe extern "C" fn ttyname(fd: c_int) -> *mut c_char {
    returning(
        console(fd).map(|_| c"/dev/tty".as_ptr().cast_mut()),
        std::ptr::null_mut(),
    )
}

pub unsafe extern "C" fn openlog(_: *const c_char, _: c_int, _: c_int) {}

pub unsafe extern "C" fn closelog() {}
