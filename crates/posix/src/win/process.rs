//! This process and its children.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, OnceLock};

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, FILETIME, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_TYPE_PIPE, FILE_TYPE_UNKNOWN, FILE_WRITE_DATA,
    GetFileType,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, GetCurrentProcess,
    GetCurrentProcessId, GetExitCodeProcess, GetProcessTimes, GetStartupInfoW, INFINITE,
    OpenProcess, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    RegisterWaitForSingleObject, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW,
    TerminateProcess, UnregisterWaitEx, WT_EXECUTEONLYONCE, WaitForSingleObject,
};

use super::errno::{Res, check, last, returning, status};
use super::fd::Description;
use super::file::File;
use super::lock::Mutex;
use super::path::{from_c, wide};
use super::poll::Watchers;
use super::signal::KILLED;
use super::*;

pub const WCOREFLAG: c_int = 0x80;

pub unsafe extern "C" fn getpid() -> pid_t {
    // SAFETY: no preconditions.
    unsafe { GetCurrentProcessId() as pid_t }
}

/// How a C runtime tells its child which descriptors it was given: in the reserved part
/// of the startup information, a count, a byte of flags for each, and a handle for each.
/// The same is written here, so that a child built with one finds them too.
mod block {
    pub const OPEN: u8 = 0x01;
    pub const PIPE: u8 = 0x08;
    pub const APPEND: u8 = 0x20;
    pub const DEVICE: u8 = 0x40;
    /// The block's length is a 16-bit count.
    pub const LIMIT: usize = 4096;
    /// After the handles, where a C runtime does not look: this, and two sets of
    /// signals, those blocked and those ignored.
    pub const SIGNALS: u64 = u64::from_ne_bytes(*b"signals\0");
}

/// The signals this process was started with blocked and ignored.
pub(crate) fn inherited_signals() -> &'static [u64; 2] {
    static FOUND: std::sync::OnceLock<[u64; 2]> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| {
        let mut info = STARTUPINFOW::default();
        const WORD: usize = size_of::<u64>();
        // SAFETY: a writable structure, and the block it names, as long as it says.
        let block = unsafe {
            GetStartupInfoW(&mut info);
            if info.lpReserved2.is_null() {
                return [0; 2];
            }
            std::slice::from_raw_parts(info.lpReserved2, usize::from(info.cbReserved2))
        };
        let Some((_, words)) = block.split_last_chunk::<{ 3 * WORD }>() else {
            return [0; 2];
        };
        let [tag, blocked, ignored] = [0, 1, 2].map(|at| {
            let mut word = [0; WORD];
            word.copy_from_slice(&words[at * WORD..][..WORD]);
            u64::from_ne_bytes(word)
        });
        match tag == block::SIGNALS {
            true => [blocked, ignored],
            false => [0; 2],
        }
    })
}

/// Gives a handle this process was started with a description.
fn adopt(handle: HANDLE, append: bool, writable: Option<bool>) -> Option<Arc<Description>> {
    // SAFETY: any value may be asked about.
    let kind = unsafe { GetFileType(handle) };
    match kind {
        FILE_TYPE_UNKNOWN => None,
        FILE_TYPE_PIPE => Some(match super::socket::Socket::inherited(handle) {
            Some(socket) => Description::new(socket, O_RDWR),
            None => {
                let writable = writable.unwrap_or_else(|| is_write_end(handle));
                super::pipe::adopt(handle, writable, 0)
            }
        }),
        _ => {
            let flags = match writable {
                Some(false) => O_RDONLY,
                Some(true) => O_WRONLY,
                None => O_RDWR,
            };
            let flags = flags | if append { O_APPEND } else { 0 };
            Some(Description::new(File::new(handle, true, append), flags))
        }
    }
}

/// Only the reading end of a pipe can be looked into.
fn is_write_end(handle: HANDLE) -> bool {
    let null = std::ptr::null_mut();
    // SAFETY: asks for nothing to be written anywhere.
    let peeked = unsafe {
        windows_sys::Win32::System::Pipes::PeekNamedPipe(
            handle,
            null,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    // SAFETY: reads this thread's last-error value.
    peeked == 0
        && unsafe { windows_sys::Win32::Foundation::GetLastError() }
            == windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED
}

/// The flags and handles of the block this process was started with, by descriptor.
fn startup_block() -> Vec<(u8, HANDLE)> {
    let mut info = STARTUPINFOW::default();
    // SAFETY: a writable structure, and the block it names, as long as it says.
    unsafe {
        GetStartupInfoW(&mut info);
        let size = usize::from(info.cbReserved2);
        const COUNT: usize = size_of::<c_int>();
        if info.lpReserved2.is_null() || size < COUNT {
            return Vec::new();
        }
        let block = std::slice::from_raw_parts(info.lpReserved2, size);
        let count = c_int::from_ne_bytes([block[0], block[1], block[2], block[3]]) as usize;
        if count > block::LIMIT || size < COUNT + count * (1 + size_of::<HANDLE>()) {
            return Vec::new();
        }
        let flags = &block[COUNT..][..count];
        let handles = block[COUNT + count..].as_ptr().cast::<HANDLE>();
        let handle = |fd| handles.add(fd).read_unaligned();
        flags
            .iter()
            .enumerate()
            .map(|(fd, &flags)| (flags, handle(fd)))
            .collect()
    }
}

/// The descriptors this process was started with.
pub(crate) fn inherited() -> Vec<(c_int, Arc<Description>)> {
    let mut found = Vec::new();
    let block = startup_block();
    let standard = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
    for (fd, which) in standard.into_iter().enumerate() {
        // SAFETY: names one of the three.
        let handle = unsafe { GetStdHandle(which) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        let append = block
            .get(fd)
            .is_some_and(|(flags, _)| flags & block::APPEND != 0);
        // One handle may stand for two of them, and `std` uses all three, so each
        // descriptor has its own.
        if let Ok(own) = duplicate(handle, false)
            && let Some(description) = adopt(own, append, Some(fd != STDIN_FILENO as usize))
        {
            found.push((fd as c_int, description));
        }
        // A child is lent the ones it is to have, and a daemon would otherwise
        // hold a terminal or pipe open for as long as it lives.
        // SAFETY: a handle this process was given.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
    for (fd, (flags, handle)) in block.into_iter().enumerate().skip(standard.len()) {
        if flags & block::OPEN != 0
            && let Some(description) = adopt(handle, flags & block::APPEND != 0, None)
        {
            // It is this process's own from here, and not for its children.
            // SAFETY: as above.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
            found.push((fd as c_int, description));
        }
    }
    found
}

pub(crate) fn duplicate(handle: HANDLE, inherit: bool) -> Res<HANDLE> {
    duplicate_with(handle, inherit, None)
}

/// [`duplicate`] with `access`, or the same as `handle` has.
fn duplicate_with(handle: HANDLE, inherit: bool, access: Option<u32>) -> Res<HANDLE> {
    let mut out = std::ptr::null_mut();
    // SAFETY: a writable handle.
    check(unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(
            me,
            handle,
            me,
            &mut out,
            access.unwrap_or(0),
            inherit.into(),
            access.map_or(DUPLICATE_SAME_ACCESS, |_| 0),
        )
    })?;
    Ok(out)
}

/// Handles made for a child, closed here once it has its own.
#[derive(Default)]
struct Lent(Vec<HANDLE>);

impl Drop for Lent {
    fn drop(&mut self) {
        for &handle in &self.0 {
            // SAFETY: made by `lend`, closed once.
            unsafe { CloseHandle(handle) };
        }
    }
}

impl Lent {
    fn lend(&mut self, handle: HANDLE) -> Res<HANDLE> {
        let handle = duplicate(handle, true)?;
        self.0.push(handle);
        Ok(handle)
    }

    /// [`Self::lend`] a handle to a file that writes at its end, whoever uses it.
    ///
    /// FIXME (ACCURACY): the child cannot turn that off, or truncate the file by it.
    fn lend_appending(&mut self, handle: HANDLE) -> Res<HANDLE> {
        const ACCESS: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE & !FILE_WRITE_DATA;
        let handle = duplicate_with(handle, true, Some(ACCESS))?;
        self.0.push(handle);
        Ok(handle)
    }
}

/// What a child is started with.
struct Plan {
    descriptors: HashMap<c_int, Arc<Description>>,
    directory: Option<std::path::PathBuf>,
    blocked: u64,
    ignored: u64,
}

impl Plan {
    /// This process's own, without what an `exec` closes.
    fn current() -> Self {
        Plan {
            descriptors: super::fd::all()
                .into_iter()
                .filter(|(_, _, close_on_exec)| !close_on_exec)
                .map(|(fd, description, _)| (fd, description))
                .collect(),
            directory: None,
            blocked: super::thread::current().signals.mask(),
            ignored: super::signal::ignored(),
        }
    }

    /// The block for [`block`], and the handles of the three standard descriptors.
    fn pack(&self, lent: &mut Lent) -> Res<(Vec<u8>, [HANDLE; 3])> {
        let count = self
            .descriptors
            .keys()
            .map(|&fd| fd as usize + 1)
            .filter(|&count| count <= block::LIMIT)
            .max()
            .unwrap_or(0);
        let mut flags = vec![0; count];
        let mut handles = vec![INVALID_HANDLE_VALUE; count];
        for (&fd, description) in &self.descriptors {
            // Something with no handle exists only in this process.
            let Some(handle) = description.object.handle() else {
                continue;
            };
            let fd = fd as usize;
            if fd >= count {
                continue;
            }
            description
                .object
                .inherit(description.flags() & O_NONBLOCK != 0)?;
            // `std` and most programs write to these without a look at the flags.
            let appends = description.flags() & O_APPEND != 0
                && matches!(fd as c_int, STDOUT_FILENO | STDERR_FILENO)
                && description.object.as_file().is_some();
            handles[fd] = match appends {
                true => lent
                    .lend_appending(handle)
                    // Its handle may not allow it, as one from another program's block.
                    .or_else(|_| lent.lend(handle))?,
                false => lent.lend(handle)?,
            };
            // SAFETY: a live handle.
            let kind = match unsafe { GetFileType(handle) } {
                FILE_TYPE_PIPE => block::PIPE,
                windows_sys::Win32::Storage::FileSystem::FILE_TYPE_CHAR => block::DEVICE,
                _ => 0,
            };
            let append = match description.flags() & O_APPEND {
                0 => 0,
                _ => block::APPEND,
            };
            flags[fd] = block::OPEN | kind | append;
        }
        let standard = [0, 1, 2].map(|fd| {
            handles
                .get(fd)
                .copied()
                .filter(|&handle| handle != INVALID_HANDLE_VALUE)
                .unwrap_or(std::ptr::null_mut())
        });
        let mut out = (count as c_int).to_ne_bytes().to_vec();
        out.extend_from_slice(&flags);
        for handle in handles {
            out.extend_from_slice(&(handle as usize).to_ne_bytes());
        }
        for word in [block::SIGNALS, self.blocked, self.ignored] {
            out.extend_from_slice(&word.to_ne_bytes());
        }
        Ok((out, standard))
    }
}

/// `arguments` as one command line, quoted so that a C runtime splits it back.
fn command_line(arguments: &[CString]) -> Vec<u16> {
    let mut line = String::new();
    for argument in arguments {
        let argument = argument.to_string_lossy();
        if !line.is_empty() {
            line.push(' ');
        }
        if !argument.is_empty() && !argument.contains([' ', '\t', '\n', '\u{b}', '"']) {
            line.push_str(&argument);
            continue;
        }
        line.push('"');
        let mut backslashes = 0;
        for c in argument.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    // Each one before a quote is doubled, and the quote escaped.
                    line.extend(std::iter::repeat_n('\\', backslashes + 1));
                    backslashes = 0;
                }
                _ => backslashes = 0,
            }
            line.push(c);
        }
        line.extend(std::iter::repeat_n('\\', backslashes));
        line.push('"');
    }
    line.encode_utf16().chain([0]).collect()
}

/// `variables` as Win32 takes them: sorted, each ended by a NUL, and another after.
fn environment(variables: &[CString]) -> Vec<u16> {
    let mut texts: Vec<_> = variables.iter().map(|v| v.to_string_lossy()).collect();
    let own = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| format!("{name}={value}"))
    };
    // A process without these cannot load its libraries.
    for name in ["SystemRoot", "SystemDrive", "windir"] {
        let set = texts.iter().any(|text| {
            text.split_once('=')
                .is_some_and(|(n, _)| n.eq_ignore_ascii_case(name))
        });
        if !set && let Some(value) = own(name) {
            texts.push(value.into());
        }
    }
    texts.sort_by_key(|text| text.to_uppercase());
    let mut out: Vec<u16> = texts
        .iter()
        .flat_map(|text| text.encode_utf16().chain([0]).collect::<Vec<_>>())
        .collect();
    if out.is_empty() {
        out.push(0);
    }
    out.push(0);
    out
}

/// A null-terminated array of strings.
unsafe fn strings(list: *const *const c_char) -> Vec<CString> {
    let mut out = Vec::new();
    if list.is_null() {
        return out;
    }
    // SAFETY: the caller's array, read up to its null.
    unsafe {
        let mut at = list;
        while !(*at).is_null() {
            out.push(CStr::from_ptr(*at).to_owned());
            at = at.add(1);
        }
    }
    out
}

struct Child {
    process: HANDLE,
    /// Something that turns readable as the child ends.
    ended: Arc<Watchers>,
}

// SAFETY: a process handle may be used from any thread.
unsafe impl Send for Child {}

static CHILDREN: Mutex<Option<HashMap<pid_t, Child>>> = Mutex::new(None);

fn with_children<R>(f: impl FnOnce(&mut HashMap<pid_t, Child>) -> R) -> R {
    let mut children = CHILDREN.lock();
    f(children.get_or_insert_default())
}

/// What `wait` waits for: any child's end.
fn any_ended() -> &'static Arc<Watchers> {
    static ENDED: OnceLock<Arc<Watchers>> = OnceLock::new();
    ENDED.get_or_init(Default::default)
}

/// What waits in Windows' thread pool for a child to end.
struct EndWatch {
    pid: pid_t,
    /// This watch's own, since a child may be reaped before the pool has looked.
    process: HANDLE,
    /// The registration, once there is one, or [`Self::TOLD`] once the child has ended.
    wait: AtomicPtr<c_void>,
}

impl EndWatch {
    const TOLD: HANDLE = INVALID_HANDLE_VALUE;

    fn start(pid: pid_t, process: HANDLE) -> Res<()> {
        let mut own = std::ptr::null_mut();
        // SAFETY: a live handle of this process, copied for this process.
        check(unsafe {
            let me = GetCurrentProcess();
            DuplicateHandle(me, process, me, &mut own, 0, 0, DUPLICATE_SAME_ACCESS)
        })?;
        let watch = Box::into_raw(Box::new(EndWatch {
            pid,
            process: own,
            wait: AtomicPtr::default(),
        }));
        let mut wait = std::ptr::null_mut();
        // SAFETY: the callback has the watch until both it and this function are done
        // with it, and whichever is last ends it.
        unsafe {
            let flags = WT_EXECUTEONLYONCE;
            let done = Some(on_end as _);
            if RegisterWaitForSingleObject(&mut wait, own, done, watch.cast(), INFINITE, flags) == 0
            {
                let errno = last();
                drop(Box::from_raw(watch));
                return Err(errno);
            }
            if (*watch).wait.swap(wait, Ordering::AcqRel) == Self::TOLD {
                Self::end(watch, wait);
            }
        }
        Ok(())
    }

    /// # Safety
    /// Nobody else may use `watch` any more, whose registration is `wait`.
    unsafe fn end(watch: *mut Self, wait: HANDLE) {
        // SAFETY: the caller's promise. This does not wait for the callback, which may
        // be the caller.
        unsafe {
            UnregisterWaitEx(wait, std::ptr::null_mut());
            drop(Box::from_raw(watch));
        }
    }
}

impl Drop for EndWatch {
    fn drop(&mut self) {
        // SAFETY: this watch's own handle.
        unsafe { CloseHandle(self.process) };
    }
}

unsafe extern "system" fn on_end(watch: *mut c_void, _: bool) {
    let watch = watch.cast::<EndWatch>();
    // SAFETY: the watch is this callback's until it says that it is done.
    let pid = unsafe { (*watch).pid };
    if let Some(ended) = with_children(|children| children.get(&pid).map(|c| Arc::clone(&c.ended)))
    {
        ended.notify();
    }
    super::signal::from_outside(
        SIGCHLD,
        [pid as u64 | u64::from(unsafe { getuid() }) << 32, 0],
    );
    // SAFETY: as above.
    unsafe {
        let wait = (*watch).wait.swap(EndWatch::TOLD, Ordering::AcqRel);
        if !wait.is_null() {
            EndWatch::end(watch, wait);
        }
    }
}

/// Starts a program that does not run yet: its caller has [`run`] it.
fn start(
    program: &std::path::Path,
    arguments: &[CString],
    variables: &[CString],
    plan: &Plan,
) -> Res<PROCESS_INFORMATION> {
    /// Handles are inheritable while a child starts, and no other child may have them.
    static STARTING: Mutex<()> = Mutex::new(());
    // Win32 answers for a missing file with less than POSIX asks for.
    let metadata = std::fs::metadata(program).map_err(|e| super::errno::from_io(&e))?;
    if metadata.is_dir() {
        return Err(EACCES);
    }
    let _held = STARTING.lock();
    let mut lent = Lent::default();
    let (mut block, [input, output, error]) = plan.pack(&mut lent)?;
    let name = wide(program);
    let mut line = command_line(arguments);
    let environment = environment(variables);
    let directory = plan.directory.as_deref().map(wide);
    let info = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        cbReserved2: block.len() as u16,
        lpReserved2: block.as_mut_ptr(),
        hStdInput: input,
        hStdOutput: output,
        hStdError: error,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: NUL-terminated text and structures that all outlive the call.
    check(unsafe {
        CreateProcessW(
            name.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            environment.as_ptr().cast(),
            directory.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
            &info,
            &mut process,
        )
    })?;
    Ok(process)
}

/// Lets a process [`start`] made run.
fn run(process: &PROCESS_INFORMATION) {
    // SAFETY: its first thread, for which nobody has a use after this.
    unsafe {
        ResumeThread(process.hThread);
        CloseHandle(process.hThread);
    }
}

#[derive(Clone, Debug)]
enum Action {
    Open(c_int, CString, c_int, mode_t),
    Duplicate(c_int, c_int),
    Close(c_int),
    Directory(CString),
    DirectoryOf(c_int),
}

#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub struct posix_spawn_file_actions_t {
    actions: *mut Vec<Action>,
    __size: [u64; 9],
}

#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub struct posix_spawnattr_t {
    flags: c_short,
    group: pid_t,
    defaults: sigset_t,
    mask: sigset_t,
    __size: [u64; 8],
}

pub unsafe extern "C" fn posix_spawn_file_actions_init(
    actions: *mut posix_spawn_file_actions_t,
) -> c_int {
    // SAFETY: the caller's object.
    unsafe {
        actions.write(posix_spawn_file_actions_t {
            actions: Box::into_raw(Box::default()),
            __size: [0; 9],
        })
    };
    0
}

pub unsafe extern "C" fn posix_spawn_file_actions_destroy(
    actions: *mut posix_spawn_file_actions_t,
) -> c_int {
    // SAFETY: an object `init` made, given up here.
    unsafe {
        let list = std::mem::replace(&mut (*actions).actions, std::ptr::null_mut());
        if !list.is_null() {
            drop(Box::from_raw(list));
        }
    }
    0
}

unsafe fn add(actions: *mut posix_spawn_file_actions_t, action: Action) -> c_int {
    // SAFETY: an object `init` made.
    unsafe { (*(*actions).actions).push(action) };
    0
}

pub unsafe extern "C" fn posix_spawn_file_actions_addopen(
    actions: *mut posix_spawn_file_actions_t,
    fd: c_int,
    path: *const c_char,
    flags: c_int,
    mode: mode_t,
) -> c_int {
    if fd < 0 {
        return EBADF;
    }
    // SAFETY: the caller's object and path.
    unsafe {
        let path = CStr::from_ptr(path).to_owned();
        add(actions, Action::Open(fd, path, flags, mode))
    }
}

pub unsafe extern "C" fn posix_spawn_file_actions_addclose(
    actions: *mut posix_spawn_file_actions_t,
    fd: c_int,
) -> c_int {
    if fd < 0 {
        return EBADF;
    }
    // SAFETY: the caller's object.
    unsafe { add(actions, Action::Close(fd)) }
}

pub unsafe extern "C" fn posix_spawn_file_actions_adddup2(
    actions: *mut posix_spawn_file_actions_t,
    from: c_int,
    to: c_int,
) -> c_int {
    if from.min(to) < 0 {
        return EBADF;
    }
    // SAFETY: the caller's object.
    unsafe { add(actions, Action::Duplicate(from, to)) }
}

pub unsafe extern "C" fn posix_spawn_file_actions_addchdir_np(
    actions: *mut posix_spawn_file_actions_t,
    path: *const c_char,
) -> c_int {
    // SAFETY: the caller's object and path.
    unsafe {
        let path = CStr::from_ptr(path).to_owned();
        add(actions, Action::Directory(path))
    }
}

pub unsafe extern "C" fn posix_spawn_file_actions_addfchdir_np(
    actions: *mut posix_spawn_file_actions_t,
    fd: c_int,
) -> c_int {
    if fd < 0 {
        return EBADF;
    }
    // SAFETY: the caller's object.
    unsafe { add(actions, Action::DirectoryOf(fd)) }
}

pub unsafe extern "C" fn posix_spawnattr_init(attr: *mut posix_spawnattr_t) -> c_int {
    // SAFETY: the caller's object; all integers.
    unsafe { attr.write(std::mem::zeroed()) };
    0
}

pub unsafe extern "C" fn posix_spawnattr_destroy(_: *mut posix_spawnattr_t) -> c_int {
    0
}

pub unsafe extern "C" fn posix_spawnattr_setflags(
    attr: *mut posix_spawnattr_t,
    flags: c_short,
) -> c_int {
    // SAFETY: the caller's object.
    unsafe { (*attr).flags = flags };
    0
}

pub unsafe extern "C" fn posix_spawnattr_getflags(
    attr: *const posix_spawnattr_t,
    flags: *mut c_short,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { *flags = (*attr).flags };
    0
}

/// Kept and not acted on: there are no process groups.
pub unsafe extern "C" fn posix_spawnattr_setpgroup(
    attr: *mut posix_spawnattr_t,
    group: pid_t,
) -> c_int {
    // SAFETY: the caller's object.
    unsafe { (*attr).group = group };
    0
}

pub unsafe extern "C" fn posix_spawnattr_setsigdefault(
    attr: *mut posix_spawnattr_t,
    set: *const sigset_t,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { (*attr).defaults = *set };
    0
}

pub unsafe extern "C" fn posix_spawnattr_setsigmask(
    attr: *mut posix_spawnattr_t,
    set: *const sigset_t,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { (*attr).mask = *set };
    0
}

fn apply(plan: &mut Plan, action: &Action) -> Res<()> {
    match action {
        Action::Open(fd, path, flags, mode) => {
            // SAFETY: a NUL-terminated path.
            let opened = unsafe { open(path.as_ptr(), *flags | O_CLOEXEC, *mode) };
            if opened < 0 {
                return Err(errno::get());
            }
            plan.descriptors.insert(*fd, super::fd::take(opened)?);
        }
        Action::Duplicate(from, to) => {
            // A descriptor onto itself also survives what would have closed it.
            let description = match plan.descriptors.get(from) {
                Some(description) => Arc::clone(description),
                None => super::fd::get(*from)?,
            };
            plan.descriptors.insert(*to, description);
        }
        Action::Close(fd) => {
            plan.descriptors.remove(fd);
        }
        Action::Directory(path) => {
            // SAFETY: a NUL-terminated path.
            plan.directory = Some(unsafe { from_c(path.as_ptr()) }?);
        }
        Action::DirectoryOf(fd) => {
            let description = super::fd::get(*fd)?;
            let handle = description.object.handle().ok_or(ENOTDIR)?;
            plan.directory = Some(super::path::of_handle(handle)?);
        }
    }
    Ok(())
}

pub unsafe extern "C" fn posix_spawn(
    out: *mut pid_t,
    path: *const c_char,
    actions: *const posix_spawn_file_actions_t,
    attr: *const posix_spawnattr_t,
    argv: *const *mut c_char,
    envp: *const *mut c_char,
) -> c_int {
    // SAFETY: the caller's objects; the actions may be null.
    let result = unsafe {
        (|| {
            let mut plan = Plan::current();
            if let Some(attr) = attr.as_ref() {
                let has = |flag| c_int::from(attr.flags) & flag != 0;
                if has(POSIX_SPAWN_SETSIGMASK) {
                    plan.blocked = attr.mask.bits[0];
                }
                if has(POSIX_SPAWN_SETSIGDEF) {
                    plan.ignored &= !attr.defaults.bits[0];
                }
            }
            if let Some(actions) = actions.as_ref()
                && let Some(list) = actions.actions.as_ref()
            {
                for action in list {
                    apply(&mut plan, action)?;
                }
            }
            let started = start(
                &from_c(path)?,
                &strings(argv.cast()),
                &strings(envp.cast()),
                &plan,
            )?;
            let pid = started.dwProcessId as pid_t;
            with_children(|children| {
                children.insert(
                    pid,
                    Child {
                        process: started.hProcess,
                        ended: Arc::clone(any_ended()),
                    },
                )
            });
            if EndWatch::start(pid, started.hProcess).is_err() {
                // Nobody would hear of its end, and it has done nothing yet.
                with_children(|children| children.remove(&pid));
                TerminateProcess(started.hProcess, 0);
                CloseHandle(started.hThread);
                CloseHandle(started.hProcess);
                return Err(EAGAIN);
            }
            run(&started);
            Ok(pid)
        })()
    };
    match result {
        Ok(pid) => {
            // SAFETY: the caller's object, or null.
            if let Some(out) = unsafe { out.as_mut() } {
                *out = pid;
            }
            0
        }
        Err(errno) => errno,
    }
}

/// Windows cannot copy a process.
pub unsafe extern "C" fn fork() -> pid_t {
    returning(Err(ENOSYS), -1)
}

/// Starts `path` and becomes its shadow: this process waits, and ends as that one does.
///
/// FIXME (ACCURACY): the new program has a process id of its own.
pub unsafe extern "C" fn execve(
    path: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    // SAFETY: the caller's strings.
    let started = unsafe {
        from_c(path).and_then(|path| start(&path, &strings(argv), &strings(envp), &Plan::current()))
    };
    match started {
        Ok(started) => {
            run(&started);
            let mut code = 0;
            // SAFETY: the new process's handle.
            unsafe {
                WaitForSingleObject(started.hProcess, INFINITE);
                GetExitCodeProcess(started.hProcess, &mut code);
            }
            end(code)
        }
        Err(errno) => status(Err(errno)),
    }
}

pub unsafe extern "C" fn execv(path: *const c_char, argv: *const *const c_char) -> c_int {
    let variables: Vec<CString> = std::env::vars()
        .filter_map(|(name, value)| CString::new(format!("{name}={value}")).ok())
        .collect();
    let list: Vec<*const c_char> = variables
        .iter()
        .map(|v| v.as_ptr())
        .chain([std::ptr::null()])
        .collect();
    // SAFETY: the caller's strings and a null-terminated array.
    unsafe { execve(path, argv, list.as_ptr()) }
}

pub(crate) fn has_exited(process: HANDLE) -> bool {
    // SAFETY: a process handle, and no wait.
    unsafe { WaitForSingleObject(process, 0) == WAIT_OBJECT_0 }
}

/// How a process ended.
#[derive(Clone, Copy)]
enum Ended {
    Exited(c_int),
    Signalled(c_int),
}

impl Ended {
    fn of(code: u32) -> Self {
        use windows_sys::Win32::Foundation as w;
        /// The bits of an exit code that say a signal ended it, and not which.
        const KIND: u32 = 0xffff_ff00;
        /// What `STATUS_*` codes that are errors have set.
        const ERROR: u32 = 0xc000_0000;
        match code as i32 {
            _ if code & KIND == KILLED => Ended::Signalled((code & !KIND) as c_int),
            w::STATUS_ACCESS_VIOLATION | w::STATUS_STACK_OVERFLOW => Ended::Signalled(SIGSEGV),
            w::STATUS_ILLEGAL_INSTRUCTION => Ended::Signalled(SIGILL),
            w::STATUS_BREAKPOINT => Ended::Signalled(SIGTRAP),
            w::STATUS_INTEGER_DIVIDE_BY_ZERO => Ended::Signalled(SIGFPE),
            w::STATUS_CONTROL_C_EXIT => Ended::Signalled(SIGINT),
            _ if code & ERROR == ERROR => Ended::Signalled(SIGABRT),
            _ => Ended::Exited((code & 0xff) as c_int),
        }
    }

    fn status(self) -> c_int {
        match self {
            Ended::Exited(code) => code << 8,
            Ended::Signalled(signo) => signo,
        }
    }
}

/// The signal a process that ended with `code` was ended by.
pub(crate) fn signal_of(code: u32) -> Option<c_int> {
    match Ended::of(code) {
        Ended::Signalled(signo) => Some(signo),
        Ended::Exited(_) => None,
    }
}

/// A child that has ended: who, how, and what it spent.
struct Reaped {
    pid: pid_t,
    ended: Ended,
    kernel: FILETIME,
    user: FILETIME,
}

/// Which children a wait is for.
#[derive(Clone, Copy)]
enum Which {
    Any,
    One(pid_t),
}

fn try_reap(which: Which, keep: bool) -> Res<Option<Reaped>> {
    with_children(|children| {
        let wanted = |pid: pid_t| match which {
            Which::Any => true,
            Which::One(one) => pid == one,
        };
        if !children.keys().any(|&pid| wanted(pid)) {
            return Err(ECHILD);
        }
        let found = children
            .iter()
            .find(|(pid, child)| wanted(**pid) && has_exited(child.process))
            .map(|(&pid, child)| (pid, child.process));
        let Some((pid, process)) = found else {
            return Ok(None);
        };
        let mut code = 0;
        let mut times = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: a live process handle, closed here if it is reaped.
        unsafe {
            GetExitCodeProcess(process, &mut code);
            GetProcessTimes(process, created, exited, kernel, user);
            if !keep {
                children.remove(&pid);
                CloseHandle(process);
                super::system::add_child(times[2], times[3]);
            }
        }
        Ok(Some(Reaped {
            pid,
            ended: Ended::of(code),
            kernel: times[2],
            user: times[3],
        }))
    })
}

/// Ready once a child it is about has ended.
struct Waiting {
    which: Which,
}

impl super::fd::Object for Waiting {
    fn readiness(&self) -> c_short {
        match try_reap(self.which, true) {
            Ok(None) => 0,
            _ => POLLIN,
        }
    }

    fn changes(&self) -> super::fd::Changes<'_> {
        super::fd::Changes {
            watchers: Some(any_ended()),
            ..Default::default()
        }
    }

    fn stat(&self) -> Res<stat> {
        Err(EBADF)
    }
}

fn reap(which: Which, options: c_int) -> Res<Option<Reaped>> {
    loop {
        let reaped = try_reap(which, options & WNOWAIT != 0)?;
        if reaped.is_some() || options & WNOHANG != 0 {
            return Ok(reaped);
        }
        super::poll::block_on(&Waiting { which }, POLLIN, None)?;
    }
}

pub unsafe extern "C" fn wait4(
    pid: pid_t,
    out: *mut c_int,
    options: c_int,
    usage: *mut rusage,
) -> pid_t {
    let which = match pid {
        -1 | 0 => Which::Any,
        pid => Which::One(pid.abs()),
    };
    let result = reap(which, options).map(|reaped| {
        let Some(reaped) = reaped else {
            return 0;
        };
        // SAFETY: the caller's objects, or null.
        unsafe {
            if let Some(out) = out.as_mut() {
                *out = reaped.ended.status();
            }
            if let Some(usage) = usage.as_mut() {
                *usage = super::system::usage_of(reaped.kernel, reaped.user);
            }
        }
        reaped.pid
    });
    returning(result, -1)
}

pub unsafe extern "C" fn waitpid(pid: pid_t, out: *mut c_int, options: c_int) -> pid_t {
    // SAFETY: the caller's object.
    unsafe { wait4(pid, out, options, std::ptr::null_mut()) }
}

/// A process a descriptor refers to, ready once it has ended.
struct ProcessDescriptor {
    pid: pid_t,
    process: HANDLE,
}

// SAFETY: a handle belongs to the process, not to a thread.
unsafe impl Send for ProcessDescriptor {}
// SAFETY: as above.
unsafe impl Sync for ProcessDescriptor {}

impl Drop for ProcessDescriptor {
    fn drop(&mut self) {
        // SAFETY: this object's own handle.
        unsafe { CloseHandle(self.process) };
    }
}

impl super::fd::Object for ProcessDescriptor {
    fn readiness(&self) -> c_short {
        match has_exited(self.process) {
            true => POLLIN | POLLRDNORM,
            false => 0,
        }
    }

    fn changes(&self) -> super::fd::Changes<'_> {
        super::fd::Changes {
            handle: Some(self.process),
            ..Default::default()
        }
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(0o700))
    }

    fn as_process(&self) -> Option<pid_t> {
        Some(self.pid)
    }
}

/// Linux's, which its own C library may not have.
pub unsafe extern "C" fn pidfd_open(pid: pid_t, flags: c_int) -> c_int {
    let opened = match (pid, flags & !O_NONBLOCK) {
        (1.., 0) => {
            // SAFETY: plain values; the handle is the object's.
            let process = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    pid as u32,
                )
            };
            match process.is_null() {
                true => Err(ESRCH),
                false => super::fd::open_object(
                    ProcessDescriptor { pid, process },
                    flags | O_RDWR | O_CLOEXEC,
                ),
            }
        }
        _ => Err(EINVAL),
    };
    returning(opened, -1)
}

pub unsafe extern "C" fn waitid(
    kind: idtype_t,
    id: id_t,
    out: *mut siginfo_t,
    options: c_int,
) -> c_int {
    let which = match kind {
        P_ALL => Ok(Which::Any),
        P_PID | P_PGID => Ok(Which::One(id as pid_t)),
        P_PIDFD => super::fd::get(id as c_int)
            .and_then(|d| d.object.as_process().ok_or(EBADF))
            .map(Which::One),
        _ => Err(EINVAL),
    };
    let result = which.and_then(|which| reap(which, options)).map(|reaped| {
        // SAFETY: the caller's object, or null; all integers.
        let Some(out) = (unsafe { out.as_mut() }) else {
            return;
        };
        *out = unsafe { std::mem::zeroed() };
        let Some(reaped) = reaped else {
            return;
        };
        let (code, value) = match reaped.ended {
            Ended::Exited(code) => (CLD_EXITED, code),
            Ended::Signalled(signo) => (CLD_KILLED, signo),
        };
        out.si_signo = SIGCHLD;
        out.si_code = code;
        out.fields[0] = reaped.pid as u64 | u64::from(unsafe { getuid() }) << 32;
        out.fields[1] = value as u64;
    });
    status(result)
}

pub fn WIFEXITED(status: c_int) -> bool {
    status & 0x7f == 0
}

pub fn WEXITSTATUS(status: c_int) -> c_int {
    status >> 8 & 0xff
}

pub fn WIFSIGNALED(status: c_int) -> bool {
    (status & 0x7f) as i8 + 1 >= 2
}

pub fn WTERMSIG(status: c_int) -> c_int {
    status & 0x7f
}

pub fn WCOREDUMP(status: c_int) -> bool {
    status & WCOREFLAG != 0
}

pub fn WIFSTOPPED(status: c_int) -> bool {
    status & 0xff == 0x7f
}

pub fn WSTOPSIG(status: c_int) -> c_int {
    WEXITSTATUS(status)
}

pub fn WIFCONTINUED(status: c_int) -> bool {
    status == 0xffff
}

/// Ends this process with `code`, running nothing first.
pub(crate) fn end(code: u32) -> ! {
    // SAFETY: this process, which is not returned to.
    unsafe {
        TerminateProcess(GetCurrentProcess(), code);
    }
    std::process::abort()
}

pub unsafe extern "C" fn _exit(code: c_int) -> ! {
    end((code & 0xff) as u32)
}

pub unsafe extern "C" fn abort() -> ! {
    unsafe { super::signal::raise(SIGABRT) };
    end(KILLED | SIGABRT as u32)
}

static AT_EXIT: Mutex<Vec<extern "C" fn()>> = Mutex::new(Vec::new());

fn run_at_exit() {
    loop {
        // One at a time and unlocked, since each may add another.
        let next = AT_EXIT.lock().pop();
        match next {
            Some(routine) => routine(),
            None => return,
        }
    }
}

unsafe extern "C" {
    #[link_name = "atexit"]
    fn runtime_atexit(routine: extern "C" fn()) -> c_int;
}

extern "C" fn from_runtime() {
    run_at_exit();
}

pub unsafe extern "C" fn atexit(routine: extern "C" fn()) -> c_int {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    // The C runtime's list, which `main` returning runs too.
    // SAFETY: a routine that is never unloaded.
    REGISTERED.call_once(|| unsafe {
        runtime_atexit(from_runtime);
    });
    AT_EXIT.lock().push(routine);
    0
}

pub unsafe extern "C" fn exit(code: c_int) -> ! {
    run_at_exit();
    std::process::exit(code & 0xff)
}

/// The process that started this one, or 1 once it has ended.
pub unsafe extern "C" fn getppid() -> pid_t {
    static PARENT: OnceLock<u32> = OnceLock::new();
    let parent = *PARENT.get_or_init(|| super::system::parent_of(std::process::id()).unwrap_or(0));
    const INIT: pid_t = 1;
    match parent {
        0 => INIT,
        parent => match unsafe { super::signal::kill(parent as pid_t, 0) } {
            0 => parent as pid_t,
            _ if errno::get() == EPERM => parent as pid_t,
            _ => INIT,
        },
    }
}

/// There are no sessions or groups: each process leads its own.
pub unsafe extern "C" fn setsid() -> pid_t {
    unsafe { getpid() }
}

pub unsafe extern "C" fn getsid(pid: pid_t) -> pid_t {
    if pid == 0 { unsafe { getpid() } } else { pid }
}

pub unsafe extern "C" fn getpgid(pid: pid_t) -> pid_t {
    unsafe { getsid(pid) }
}

pub unsafe extern "C" fn getpgrp() -> pid_t {
    unsafe { getpid() }
}

pub unsafe extern "C" fn setpgid(_: pid_t, _: pid_t) -> c_int {
    0
}

/// Points this process's own handle for a standard stream at a descriptor's, for the
/// parts of `std` that ask Windows.
pub fn set_standard(fd: c_int, from: c_int) -> c_int {
    let which = match fd {
        0 => STD_INPUT_HANDLE,
        1 => STD_OUTPUT_HANDLE,
        _ => STD_ERROR_HANDLE,
    };
    status(super::fd::get(from).and_then(|d| {
        let handle = duplicate(d.object.handle().ok_or(EINVAL)?, false)?;
        // SAFETY: a handle given over to the process.
        check(unsafe { SetStdHandle(which, handle) }).map_err(|_| last())
    }))
}

pub unsafe extern "C" fn setenv(
    name: *const c_char,
    value: *const c_char,
    overwrite: c_int,
) -> c_int {
    // SAFETY: the caller's strings.
    let (name, value) = unsafe { (CStr::from_ptr(name), CStr::from_ptr(value)) };
    let (Ok(name), Ok(value)) = (name.to_str(), value.to_str()) else {
        return status(Err(EILSEQ));
    };
    if name.is_empty() || name.contains('=') {
        return status(Err(EINVAL));
    }
    if overwrite != 0 || std::env::var_os(name).is_none() {
        let encoded = |text: &str| {
            OsStr::new(text)
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        };
        // SAFETY: NUL-terminated names. Windows guards its environment itself.
        let set = unsafe {
            windows_sys::Win32::System::Environment::SetEnvironmentVariableW(
                encoded(name).as_ptr(),
                encoded(value).as_ptr(),
            )
        };
        return status(check(set));
    }
    0
}
