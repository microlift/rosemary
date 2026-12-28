//! Windows, asked through Win32 and, for what only it says, `NtQueryInformationProcess`.

pub mod signal;

pub(crate) use crate::sandbox::none as sandbox;

pub(crate) use crate::files::unsupported as files;

use std::ffi::{CStr, OsString, c_int};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use libc::os::fd::RawFd;
use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessVmCounters};
use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, LocalFree, STILL_ACTIVE,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetIfEntry, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IF_TYPE_SOFTWARE_LOOPBACK,
    IF_TYPE_WWANPP, IF_TYPE_WWANPP2, MIB_IFROW,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQueryEx,
};
use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows_sys::Win32::System::SystemInformation::{
    GetLogicalProcessorInformationEx, GetTickCount64, GlobalMemoryStatusEx,
    LOGICAL_PROCESSOR_RELATIONSHIP, MEMORYSTATUSEX, RelationProcessorCore,
    RelationProcessorPackage, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows_sys::Win32::System::Threading::{
    DETACHED_PROCESS, GetCurrentProcess, GetExitCodeProcess, GetProcessIoCounters, GetProcessTimes,
    GetSystemTimes, GetThreadDescription, GetThreadTimes, IO_COUNTERS, OpenProcess, OpenThread,
    PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, THREAD_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
use windows_sys::core::{PCWSTR, w};

use crate::process::{
    Audit, Descriptor, DescriptorKind, Footprint, Identity, Process, Region, Thread, Usage,
};
use crate::socket::Peer;
use crate::system::{CpuTicks, Memory, Swap};

/// Copies `libc` recovers from a fault in, and no `fork` to keep memory out of.
pub mod memory {
    pub use crate::memory::named::object;
    pub(crate) use crate::memory::no_dma_buf as dma_buf;

    pub const NORESERVE: libc::c_int = libc::MAP_NORESERVE;

    /// Large pages need a privilege that no account has unless it is given one.
    pub const HUGE_2MB: Option<crate::memory::HugePages> = None;

    pub fn read(address: usize, out: &mut [u8]) -> usize {
        // SAFETY: `out` is writable, and nowhere else is written.
        unsafe { libc::copy_checked(out.as_mut_ptr(), address as *const u8, out.len()) }
    }

    /// # Safety
    ///
    /// As [`crate::memory::write`].
    pub unsafe fn write(address: usize, data: &[u8]) -> usize {
        // SAFETY: the caller's obligation.
        unsafe { libc::copy_checked(address as *mut u8, data.as_ptr(), data.len()) }
    }

    pub fn exclude_from_fork(_address: usize, _len: usize) -> std::io::Result<()> {
        Ok(())
    }
}

/// How many of a `FILETIME`'s units are in a second.
const UNITS_PER_SECOND: u64 = 10_000_000;
const NANOS_PER_UNIT: u64 = 100;
/// From 1601, where a `FILETIME` counts from, to 1970.
const EPOCH_SECONDS: u64 = 11_644_473_600;

fn units(time: FILETIME) -> u64 {
    u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime)
}

struct Owned(HANDLE);

impl Owned {
    fn new(handle: HANDLE) -> Option<Self> {
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(Owned(handle))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: this value's own handle, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// A process that has not ended.
fn open(pid: i32, access: u32) -> Option<Owned> {
    if pid == crate::process::me() {
        // Wine answers some questions only of this one.
        // SAFETY: a constant, which closing does nothing to.
        return Some(Owned(unsafe { GetCurrentProcess() }));
    }
    let mut code = 0;
    // SAFETY: a handle this owns, and a writable code.
    unsafe {
        let process = Owned::new(OpenProcess(access, 0, u32::try_from(pid).ok()?))?;
        (GetExitCodeProcess(process.0, &mut code) != 0 && code == STILL_ACTIVE as u32)
            .then_some(process)
    }
}

fn open_limited(pid: i32) -> Option<Owned> {
    open(pid, PROCESS_QUERY_LIMITED_INFORMATION)
}

/// When a process or thread started, and its time in the kernel and out of it.
struct Times {
    start: u64,
    system: u64,
    user: u64,
}

impl Times {
    fn ask(
        of: unsafe extern "system" fn(
            HANDLE,
            *mut FILETIME,
            *mut FILETIME,
            *mut FILETIME,
            *mut FILETIME,
        ) -> i32,
        handle: &Owned,
    ) -> Option<Self> {
        let mut times = [FILETIME::default(); 4];
        let [start, end, system, user] = &mut times;
        // SAFETY: a live handle and four writable times.
        let ok = unsafe { of(handle.0, start, end, system, user) };
        (ok != 0).then(|| Times {
            start: units(times[0]),
            system: units(times[2]),
            user: units(times[3]),
        })
    }
}

fn image(process: &Owned) -> Option<PathBuf> {
    const LONGEST: usize = 32768;
    let mut path = vec![0u16; LONGEST];
    let mut len = path.len() as u32;
    // SAFETY: a buffer with its length.
    let ok = unsafe {
        QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len)
    };
    (ok != 0).then(|| OsString::from_wide(&path[..len as usize]).into())
}

pub fn identity(pid: i32) -> Option<Identity> {
    use libc::os::fs::MetadataExt;
    let process = open_limited(pid)?;
    let exe = image(&process)
        .and_then(|path| libc::os::fs::metadata(path).ok())
        .map_or((0, 0), |meta| (meta.dev(), meta.ino()));
    Some(Identity {
        start: Times::ask(GetProcessTimes, &process)?.start,
        exe,
    })
}

pub fn process(pid: i32) -> Option<Process> {
    let handle = open_limited(pid)?;
    let start = Times::ask(GetProcessTimes, &handle)?.start;
    let ppid = libc::processes()
        .into_iter()
        .find(|(one, _)| *one as i32 == pid)
        .map(|(_, parent)| parent as i32)
        // Nothing started it that is still known, which elsewhere makes it `init`'s.
        .filter(|&parent| parent != 0)
        .unwrap_or(1);
    // SAFETY: opened for its information to be asked for.
    let (uid, gid) = unsafe { libc::owner_of(handle.0) }.unwrap_or_default();
    Some(Process {
        ppid,
        // Windows groups processes only by console, and that by none of their ids.
        pgid: pid,
        sid: pid,
        tty_major: -1,
        tty_minor: -1,
        tpgid: -1,
        uid,
        euid: uid,
        suid: uid,
        gid,
        egid: gid,
        sgid: gid,
        start_sec: (start / UNITS_PER_SECOND) as i64 - EPOCH_SECONDS as i64,
        start_usec: (start % UNITS_PER_SECOND / 10) as i32,
        ..Process::default()
    })
}

/// `VM_COUNTERS`, from `ntddk.h`.
#[repr(C)]
#[derive(Default)]
struct VmCounters {
    peak_virtual_size: usize,
    virtual_size: usize,
    page_faults: u32,
    peak_working_set: usize,
    working_set: usize,
    quota: [usize; 4],
    pagefile: usize,
    peak_pagefile: usize,
}

fn vm_counters(process: &Owned) -> Option<VmCounters> {
    let mut counters = VmCounters::default();
    // SAFETY: the structure this class is answered with, and its size.
    let status = unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessVmCounters,
            (&raw mut counters).cast(),
            size_of::<VmCounters>() as u32,
            std::ptr::null_mut(),
        )
    };
    (status >= 0).then_some(counters)
}

fn footprint_of(process: &Owned) -> Option<Footprint> {
    let counters = vm_counters(process)?;
    let resident = counters.working_set as u64;
    Some(Footprint {
        virtual_size: counters.virtual_size as u64,
        resident_size: resident,
        resident_peak: counters.peak_working_set as u64,
        phys_footprint: counters.pagefile as u64,
    })
}

pub fn footprint(pid: i32) -> Option<Footprint> {
    footprint_of(&open_limited(pid)?)
}

fn monotonic_ns() -> u64 {
    let mut now = libc::timespec::default();
    // SAFETY: a writable time.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

pub fn usage(pid: i32) -> Option<Usage> {
    let process = open_limited(pid)?;
    let footprint = footprint_of(&process)?;
    let times = Times::ask(GetProcessTimes, &process)?;
    let mut io = IO_COUNTERS::default();
    // SAFETY: a live handle and a writable structure.
    unsafe { GetProcessIoCounters(process.0, &mut io) };
    let since_epoch = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let started = Duration::from_nanos(times.start * NANOS_PER_UNIT)
        .saturating_sub(Duration::from_secs(EPOCH_SECONDS));
    let age = since_epoch.saturating_sub(started).as_nanos() as u64;
    Some(Usage {
        virtual_size: footprint.virtual_size,
        resident_size: footprint.resident_size,
        resident_peak: footprint.resident_peak,
        phys_footprint: footprint.phys_footprint,
        user_ns: times.user * NANOS_PER_UNIT,
        system_ns: times.system * NANOS_PER_UNIT,
        // Windows counts the two kinds of fault as one.
        minor_faults: vm_counters(&process).map_or(0, |c| u64::from(c.page_faults)),
        threads: thread_ids(pid).len() as u32,
        regions: region_count(pid).unwrap_or(0),
        read_bytes: io.ReadTransferCount,
        write_bytes: io.WriteTransferCount,
        start_ns: monotonic_ns().saturating_sub(age),
        ..Usage::default()
    })
}

/// The ids of `pid`'s threads.
fn thread_ids(pid: i32) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    // SAFETY: a snapshot this owns, and a structure with its size.
    unsafe {
        let Some(snapshot) = Owned::new(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)) else {
            return ids;
        };
        let mut more = Thread32First(snapshot.0, &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID as i32 == pid {
                ids.push(entry.th32ThreadID);
            }
            more = Thread32Next(snapshot.0, &mut entry);
        }
    }
    ids
}

fn thread_of(tid: u32) -> Option<Thread> {
    // SAFETY: a handle this owns.
    let handle = Owned::new(unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid) })?;
    let times = Times::ask(GetThreadTimes, &handle)?;
    let mut name = std::ptr::null_mut();
    // SAFETY: a writable pointer, to text this frees.
    let name = unsafe {
        GetThreadDescription(handle.0, &mut name);
        take_text(name)
    };
    Some(Thread {
        tid: tid as i32,
        name: name.unwrap_or_default(),
        user_ns: times.user * NANOS_PER_UNIT,
        system_ns: times.system * NANOS_PER_UNIT,
        ..Thread::default()
    })
}

/// # Safety
///
/// `text` is null, or NUL-terminated and from `LocalAlloc`, and is freed here.
unsafe fn take_text(text: *mut u16) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: the caller's obligation.
    unsafe {
        let taken = String::from_utf16_lossy(wide(text));
        LocalFree(text.cast());
        Some(taken)
    }
}

/// # Safety
///
/// `text` is NUL-terminated and outlives what is returned.
unsafe fn wide<'a>(text: *const u16) -> &'a [u16] {
    // SAFETY: the caller's obligation.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        std::slice::from_raw_parts(text, len)
    }
}

pub fn threads(pid: i32) -> Option<Vec<Thread>> {
    open_limited(pid)?;
    Some(thread_ids(pid).into_iter().filter_map(thread_of).collect())
}

pub fn thread(pid: i32, tid: i32) -> Option<Thread> {
    let tid = u32::try_from(tid).ok()?;
    thread_ids(pid).contains(&tid).then(|| thread_of(tid))?
}

pub fn has_thread(tid: i32) -> bool {
    thread_ids(crate::process::me()).contains(&(tid as u32))
}

pub fn command_line(pid: i32) -> Option<Vec<u8>> {
    if pid == crate::process::me() {
        // SAFETY: this process's own, which lives as long as it does.
        return unsafe { split(GetCommandLineW()) };
    }
    /// `ProcessCommandLineInformation`, which `ntddk.h` leaves out and Wine lacks.
    const COMMAND_LINE: i32 = 60;
    /// The most a `UNICODE_STRING` holds, and the structure itself.
    const ROOM: usize = 65536 + 16;
    let process = open_limited(pid)?;
    let mut buffer = vec![0u64; ROOM / 8 + 1];
    // SAFETY: the class is answered with a `UNICODE_STRING` and after it, in the same
    // buffer, its text, which `buffer`'s zeros end.
    unsafe {
        let status = NtQueryInformationProcess(
            process.0,
            COMMAND_LINE,
            buffer.as_mut_ptr().cast(),
            ROOM as u32,
            std::ptr::null_mut(),
        );
        let text = *buffer.as_ptr().add(1).cast::<*const u16>();
        match status {
            0.. if !text.is_null() => split(text),
            _ => None,
        }
    }
}

/// A command line's arguments, each NUL-terminated.
///
/// # Safety
///
/// `line` is NUL-terminated.
unsafe fn split(line: *const u16) -> Option<Vec<u8>> {
    let mut count = 0;
    // SAFETY: the caller's obligation. The result is that many strings, freed at once.
    unsafe {
        let arguments = CommandLineToArgvW(line, &mut count);
        if arguments.is_null() {
            return None;
        }
        let mut out = Vec::new();
        for argument in std::slice::from_raw_parts(arguments, count as usize) {
            out.extend(String::from_utf16_lossy(wide(*argument)).into_bytes());
            out.push(0);
        }
        LocalFree(arguments.cast());
        Some(out)
    }
}

pub fn internet_socket(_pid: i32, _fd: i32) -> Option<crate::socket::InternetSocket> {
    None
}

pub fn unix_socket(_pid: i32, _fd: i32) -> Option<crate::socket::UnixSocket> {
    None
}

pub fn descriptors(pid: i32) -> io::Result<Vec<Descriptor>> {
    if pid != crate::process::me() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let kind = |fd| {
        // SAFETY: a zeroed structure, filled in by a call that checks `fd`.
        let mode = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            (libc::fstat(fd, &mut st) == 0).then_some(st.st_mode)?
        };
        Some(match mode & libc::S_IFMT {
            libc::S_IFSOCK => DescriptorKind::Socket,
            libc::S_IFIFO => DescriptorKind::Pipe,
            // An event or timer, which has no type.
            0 => DescriptorKind::Queue,
            _ => DescriptorKind::File,
        })
    };
    Ok(libc::open_descriptors()
        .into_iter()
        .filter_map(|fd| {
            Some(Descriptor {
                fd,
                kind: kind(fd)?,
            })
        })
        .collect())
}

pub fn region_count(pid: i32) -> Option<u32> {
    regions(pid).ok().map(|regions| regions.len() as u32)
}

fn region(start: usize, end: usize, prot: c_int, shared: bool) -> Region {
    Region {
        start: start as u64,
        end: end as u64,
        read: prot & libc::PROT_READ != 0,
        write: prot & libc::PROT_WRITE != 0,
        execute: prot & libc::PROT_EXEC != 0,
        shared,
        offset: 0,
    }
}

pub fn regions(pid: i32) -> io::Result<Vec<Region>> {
    if pid == crate::process::me() {
        return Ok(libc::mappings()
            .into_iter()
            .map(|m| region(m.range.start, m.range.end, m.prot, m.shared))
            .collect());
    }
    let process = open(pid, PROCESS_QUERY_INFORMATION)
        .ok_or_else(|| libc::os::error::from_errno(libc::ESRCH))?;
    let mut found = Vec::new();
    let mut at = 0usize;
    let mut info = MEMORY_BASIC_INFORMATION::default();
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: a live handle, and a structure with its size.
    while unsafe { VirtualQueryEx(process.0, at as *const _, &mut info, size) } == size {
        let end = info.BaseAddress as usize + info.RegionSize;
        if info.State == MEM_COMMIT {
            let shared = info.Type == MEM_MAPPED;
            found.push(region(at, end, libc::page_access(&info), shared));
        }
        if end <= at {
            break;
        }
        at = end;
    }
    Ok(found)
}

pub fn audit() -> Audit {
    Audit::default()
}

/// Windows shows a process by its executable's name.
pub fn set_name(_name: &CStr) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub const CAN_FORK: bool = false;

/// Without a console a process has no session to leave, and nothing here waits
/// for it, since it is not to be split in two.
pub fn start_detached(command: &mut std::process::Command) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    command.creation_flags(DETACHED_PROCESS).spawn().map(drop)
}

/// Its parent has done it.
pub fn detach() -> io::Result<()> {
    Ok(())
}

fn performance() -> Option<PERFORMANCE_INFORMATION> {
    let mut info = PERFORMANCE_INFORMATION::default();
    let size = size_of::<PERFORMANCE_INFORMATION>() as u32;
    // SAFETY: a structure with its size.
    (unsafe { GetPerformanceInfo(&mut info, size) } != 0).then_some(info)
}

pub fn memory() -> Memory {
    let Some(info) = performance() else {
        return Memory::default();
    };
    let bytes = |pages: usize| (pages * info.PageSize) as u64;
    Memory {
        free: bytes(info.PhysicalAvailable),
        wired: bytes(info.KernelNonpaged),
        file_backed: bytes(info.SystemCache),
        ..Memory::default()
    }
}

pub fn cpu_ticks() -> CpuTicks {
    /// A hundred to the second, as other hosts count.
    const TICK: u64 = UNITS_PER_SECOND / 100;
    let mut times = [FILETIME::default(); 3];
    let [idle, kernel, user] = &mut times;
    // SAFETY: three writable times.
    unsafe { GetSystemTimes(idle, kernel, user) };
    let [idle, kernel, user] = times.map(|time| units(time) / TICK);
    CpuTicks {
        user,
        nice: 0,
        // The time in the kernel counts being idle there.
        system: kernel.saturating_sub(idle),
        idle,
    }
}

/// Windows documents no way to ask.
pub fn cpu_ticks_each() -> Option<Vec<CpuTicks>> {
    None
}

/// How many of `what` the machine has.
fn count(what: LOGICAL_PROCESSOR_RELATIONSHIP) -> Option<u32> {
    let mut size = 0;
    // SAFETY: asks for the size, then fills a buffer of it. Records follow one another,
    // each as long as it says.
    unsafe {
        GetLogicalProcessorInformationEx(what, std::ptr::null_mut(), &mut size);
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let start = buffer.as_mut_ptr().cast::<u8>();
        if size == 0 || GetLogicalProcessorInformationEx(what, start.cast(), &mut size) == 0 {
            return None;
        }
        let (mut at, mut found) = (0, 0);
        while at < size as usize {
            let record = start
                .add(at)
                .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>();
            found += 1;
            at += (*record).Size.max(1) as usize;
        }
        Some(found)
    }
}

pub fn physical_cores() -> Option<u32> {
    count(RelationProcessorCore)
}

pub fn packages() -> Option<u32> {
    count(RelationProcessorPackage)
}

fn registry_text(key: PCWSTR, name: PCWSTR) -> Option<String> {
    let mut text = [0u16; 256];
    let mut size = size_of_val(&text) as u32;
    // SAFETY: NUL-terminated names, and a buffer with its size. What it is given is
    // NUL-terminated too.
    unsafe {
        let status = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            name,
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut size,
        );
        (status == 0).then(|| String::from_utf16_lossy(wide(text.as_ptr())))
    }
}

const PROCESSOR: PCWSTR = w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0");

pub fn cpu_brand() -> Option<String> {
    let name = registry_text(PROCESSOR, w!("ProcessorNameString"))?;
    Some(name.trim().to_string()).filter(|name| !name.is_empty())
}

pub fn cpu_frequency() -> Option<u64> {
    let mut megahertz = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: NUL-terminated names, and a value with its size.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PROCESSOR,
            w!("~MHz"),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut megahertz).cast(),
            &mut size,
        )
    };
    (status == 0 && megahertz != 0).then_some(u64::from(megahertz) * 1_000_000)
}

pub fn host_uuid() -> Option<[u8; 16]> {
    let key = w!("SOFTWARE\\Microsoft\\Cryptography");
    crate::system::parse_uuid(&registry_text(key, w!("MachineGuid"))?)
}

pub fn booted() -> Option<SystemTime> {
    // Worked out once: the two clocks are read at different moments, and a caller may
    // compare what it was told.
    static BOOTED: std::sync::OnceLock<Option<SystemTime>> = std::sync::OnceLock::new();
    *BOOTED.get_or_init(|| {
        // SAFETY: no preconditions.
        let up = Duration::from_millis(unsafe { GetTickCount64() });
        SystemTime::now().checked_sub(up)
    })
}

pub fn swap() -> Option<Swap> {
    let mut info = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: a structure with its size.
    if unsafe { GlobalMemoryStatusEx(&mut info) } == 0 {
        return None;
    }
    // Windows counts memory and paging files together.
    let total = info.ullTotalPageFile.saturating_sub(info.ullTotalPhys);
    let free = info.ullAvailPageFile.saturating_sub(info.ullAvailPhys);
    Some(Swap {
        total,
        free: free.min(total),
    })
}

/// Bounded by memory alone.
pub fn max_processes() -> Option<u32> {
    None
}

pub fn peer(fd: RawFd) -> Option<Peer> {
    let mut found = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a writable structure with its size.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut found).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(Peer {
        pid: (found.pid != 0).then_some(found.pid),
        uid: found.uid,
        gid: found.gid,
    })
}

/// What a process has open is not to be had without its handles.
pub fn in_use(_pid: i32) -> Option<crate::process::InUse> {
    None
}

pub fn fd_path(fd: RawFd) -> Option<PathBuf> {
    libc::descriptor_path(fd)
}

pub fn fd_target(fd: RawFd) -> Option<PathBuf> {
    fd_path(fd)
}

pub fn roots() -> Vec<crate::fs::Root> {
    // SAFETY: takes nothing. One bit for each letter from `A`.
    let present = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    ('A'..='Z')
        .enumerate()
        .filter(|(bit, _)| present & 1 << bit != 0)
        .map(|(_, letter)| crate::fs::Root {
            name: letter.to_string(),
            path: PathBuf::from(format!("{letter}:/")),
        })
        .collect()
}

/// FIXME (ACCURACY): a directory can be marked as telling cases apart, which almost
/// none is, and this does not look.
pub fn folds_case(directory: &CStr) -> bool {
    let path = directory.to_str().ok();
    path.is_some_and(|path| std::fs::metadata(path).is_ok_and(|meta| meta.is_dir()))
}

pub fn full_path(_: &std::path::Path) -> io::Result<std::path::PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn reserve(_: RawFd, _: libc::off_t, _: libc::off_t) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn reflink(_: &std::path::Path, _: &std::path::Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn errno_location() -> *mut c_int {
    // SAFETY: takes no argument and returns this thread's own slot.
    unsafe { libc::__errno_location() }
}

/// NTFS has streams and extended attributes, but no filesystem here holds macOS's names.
fn no_xattrs() -> io::Error {
    libc::os::error::from_errno(libc::ENOTSUP)
}

pub fn xattr_get_fd(_: RawFd, _: &CStr, _: &mut [u8]) -> io::Result<usize> {
    Err(no_xattrs())
}

pub fn xattr_get_path(_: &CStr, _: &CStr, _: &mut [u8], _: bool) -> io::Result<usize> {
    Err(no_xattrs())
}

pub fn xattr_set_fd(_: RawFd, _: &CStr, _: &[u8]) -> io::Result<()> {
    Err(no_xattrs())
}

pub fn xattr_set_path(_: &CStr, _: &CStr, _: &[u8], _: bool) -> io::Result<()> {
    Err(no_xattrs())
}

pub fn xattr_remove_fd(_: RawFd, _: &CStr) -> io::Result<()> {
    Err(no_xattrs())
}

pub fn xattr_remove_path(_: &CStr, _: &CStr, _: bool) -> io::Result<()> {
    Err(no_xattrs())
}

pub fn xattr_is_missing(_: &io::Error) -> bool {
    false
}

/// What the interface table says about the interface called `name`.
fn interface_row(name: &CStr) -> Option<MIB_IFROW> {
    let mut row = MIB_IFROW {
        // SAFETY: a NUL-terminated name.
        dwIndex: unsafe { libc::if_nametoindex(name.as_ptr()) },
        ..Default::default()
    };
    // SAFETY: a writable row that says which interface it is for.
    if row.dwIndex == 0 || unsafe { GetIfEntry(&mut row) } != 0 {
        return None;
    }
    Some(row)
}

pub fn hardware_address(name: &CStr) -> Option<[u8; 6]> {
    let row = interface_row(name)?;
    row.bPhysAddr
        .get(..row.dwPhysAddrLen as usize)?
        .try_into()
        .ok()
}

pub fn link_medium(name: &CStr) -> Option<crate::net::Link> {
    use crate::net::Link;
    let row = interface_row(name)?;
    Some(match row.dwType {
        IF_TYPE_ETHERNET_CSMACD => Link::Wired,
        IF_TYPE_IEEE80211 => Link::Wifi,
        IF_TYPE_WWANPP | IF_TYPE_WWANPP2 => Link::Cellular,
        IF_TYPE_SOFTWARE_LOOPBACK => Link::Loopback,
        _ => Link::Other,
    })
}

/// An x86-64 processor is never out of it, and Windows on another has no way to ask.
pub fn enter_total_store_order() -> bool {
    false
}

/// Pages are the granule here.
pub fn protection_granule() -> Option<u64> {
    None
}
