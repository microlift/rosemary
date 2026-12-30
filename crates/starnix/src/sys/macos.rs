//! macOS: `libproc`, `sysctl` and the Mach host statistics.

pub mod files;
pub mod sandbox;
pub mod signal;

/// Reads are `mach_vm_read_overwrite` on this task: one call, where the pipe
/// takes two a page. Writes still go through the pipe, since `mach_vm_write`
/// wants page-aligned source buffers.
pub mod memory {
    pub use crate::memory::piped::write;

    pub use crate::memory::named::object;

    pub const NORESERVE: libc::c_int = libc::MAP_NORESERVE;

    /// An anonymous `mmap` takes `VM_FLAGS_*` in `fd`. xnu has superpages on
    /// x86-64 alone.
    #[cfg(target_arch = "x86_64")]
    pub const HUGE_2MB: Option<crate::memory::HugePages> = {
        const VM_FLAGS_SUPERPAGE_SIZE_2MB: libc::c_int = 2 << 16;
        Some(crate::memory::HugePages {
            flags: 0,
            fd: VM_FLAGS_SUPERPAGE_SIZE_2MB,
        })
    };
    #[cfg(not(target_arch = "x86_64"))]
    pub const HUGE_2MB: Option<crate::memory::HugePages> = None;

    pub(crate) use crate::memory::no_dma_buf as dma_buf;

    pub fn exclude_from_fork(address: usize, len: usize) -> std::io::Result<()> {
        unsafe extern "C" {
            fn minherit(address: *mut core::ffi::c_void, len: usize, flags: u32) -> i32;
        }

        const VM_INHERIT_NONE: u32 = 2;

        // SAFETY: changes only what a child inherits of the range.
        match unsafe { minherit(address as *mut core::ffi::c_void, len, VM_INHERIT_NONE) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    unsafe extern "C" {
        static mach_task_self_: libc::mach_port_t;
        fn mach_vm_read_overwrite(
            task: libc::mach_port_t,
            address: u64,
            size: u64,
            data: u64,
            out_size: *mut u64,
        ) -> libc::c_int;
    }

    /// `KERN_SUCCESS`.
    const KERN_SUCCESS: libc::c_int = 0;

    /// Copy all of `out` from `address`, or fail without saying where.
    fn copy(address: usize, out: &mut [u8]) -> bool {
        let mut copied = 0;
        // SAFETY: the kernel checks the source; `out` is ours to fill.
        // `mach_task_self_` is this task's own send right.
        let rc = unsafe {
            mach_vm_read_overwrite(
                mach_task_self_,
                address as u64,
                out.len() as u64,
                out.as_mut_ptr() as u64,
                &mut copied,
            )
        };
        rc == KERN_SUCCESS && copied == out.len() as u64
    }

    pub fn read(address: usize, out: &mut [u8]) -> usize {
        if out.is_empty() || copy(address, out) {
            return out.len();
        }
        // The whole copy fails at the first bad page; find which, a page at
        // a time, so a short copy names it.
        let mut done = 0;
        while done < out.len() {
            let n = crate::memory::piped::step(address + done, out.len() - done);
            if !copy(address + done, &mut out[done..done + n]) {
                break;
            }
            done += n;
        }
        done
    }
}

use libc::os::fd::RawFd;
use libc::os::fs::MetadataExt;
use std::ffi::{CStr, c_int, c_void};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::OnceLock;

use super::sysctl;
use crate::process::{
    Audit, Descriptor, DescriptorKind, Footprint, Identity, Process, Region, State, Thread, Usage,
};
use crate::socket::{InternetSocket, Peer, TcpState, UnixSocket};
use crate::system::{CpuTicks, Memory, Swap, page_size};

/// `<sys/proc_info.h>` flavours the `libc` crate does not name.
const PROC_PIDREGIONINFO: c_int = 7;
const PROC_PIDTHREADID64INFO: c_int = 15;
const PROC_PIDLISTTHREADIDS: c_int = 28;

// Declared here rather than taken from `libc`, which deprecates its Mach
// bindings in favour of a crate this one does not otherwise need.
#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
    fn mach_host_self() -> libc::mach_port_t;
    fn task_info(
        task: libc::mach_port_t,
        flavor: c_int,
        info: *mut i32,
        count: *mut libc::mach_msg_type_number_t,
    ) -> c_int;
    static mach_task_self_: libc::mach_port_t;
}

/// `<mach/task_info.h>`'s `TASK_VM_INFO`, whose `struct task_vm_info` starts with a
/// 64-bit `virtual_size` and then the `region_count`.
const TASK_VM_INFO: c_int = 22;
const TASK_VM_INFO_REGION_COUNT_WORD: usize = 2;

/// `NODEV`: no controlling terminal.
const NODEV: u32 = u32::MAX;

/// `struct proc_regioninfo`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RegionInfo {
    protection: u32,
    max_protection: u32,
    inheritance: u32,
    flags: u32,
    offset: u64,
    behavior: u32,
    user_wired_count: u32,
    user_tag: u32,
    pages_resident: u32,
    pages_shared_now_private: u32,
    pages_swapped_out: u32,
    pages_dirtied: u32,
    ref_count: u32,
    shadow_depth: u32,
    share_mode: u32,
    private_pages_resident: u32,
    shared_pages_resident: u32,
    obj_id: u32,
    depth: u32,
    address: u64,
    size: u64,
}

const _: () = assert!(size_of::<RegionInfo>() == 96);

/// One fixed-size `proc_pidinfo` record, or `None` if the process is not
/// there or not this user's.
fn pidinfo<T: Copy>(pid: i32, flavor: c_int, arg: u64) -> Option<T> {
    // SAFETY: every `proc_*info` structure is plain data, valid when zeroed.
    let mut value: T = unsafe { std::mem::zeroed() };
    let size = size_of::<T>() as c_int;
    // SAFETY: `value` is writable for `size` bytes.
    let got = unsafe { libc::proc_pidinfo(pid, flavor, arg, (&raw mut value).cast(), size) };
    (got == size).then_some(value)
}

/// A `proc_pidinfo` list of `T`, with room for a few more than the `expected`
/// count, since the list can grow between asking and reading.
fn pidinfo_list<T: Copy>(pid: i32, flavor: c_int, expected: usize) -> Option<Vec<T>> {
    let mut list: Vec<T> = Vec::with_capacity(expected + 16);
    let room = (list.capacity() * size_of::<T>()) as c_int;
    // SAFETY: `list` has capacity for `room` bytes.
    let got = unsafe { libc::proc_pidinfo(pid, flavor, 0, list.as_mut_ptr().cast(), room) };
    if got <= 0 {
        return None;
    }
    // SAFETY: the kernel wrote `got` bytes of whole records.
    unsafe { list.set_len(got as usize / size_of::<T>()) };
    Some(list)
}

fn bsdinfo(pid: i32) -> Option<libc::proc_bsdinfo> {
    pidinfo(pid, libc::PROC_PIDTBSDINFO, 0)
}

fn state(status: u32) -> State {
    // `p_stat`: `SIDL`, `SRUN`, `SSLEEP`, `SSTOP`, `SZOMB`.
    match status {
        1 | 2 => State::Running,
        4 => State::Stopped,
        5 => State::Zombie,
        _ => State::Sleeping,
    }
}

/// Mach absolute time to nanoseconds, which on Apple silicon differ.
fn abstime_ns(ticks: u64) -> u64 {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut info = Timebase { numer: 0, denom: 0 };
        // SAFETY: one writable structure.
        unsafe { mach_timebase_info(&mut info) };
        (info.numer.max(1) as u64, info.denom.max(1) as u64)
    });
    (ticks as u128 * numer as u128 / denom as u128) as u64
}

fn executable(pid: i32) -> Option<PathBuf> {
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `path` is writable for its length.
    let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let n = usize::try_from(n).ok().filter(|&n| n > 0)?;
    Some(PathBuf::from(
        String::from_utf8_lossy(&path[..n]).into_owned(),
    ))
}

/// libproc omits exiting processes before they become zombies;
/// KERN_PROC_PID retains them until their parent reaps.
/// Offsets are the 64-bit kinfo_proc layout in <sys/sysctl.h>.
fn kernel_process(pid: i32) -> Option<Process> {
    let bytes = sysctl::bytes(&[libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid]).ok()?;
    if bytes.len() != 648 {
        return None;
    }
    let word = |at| i32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
    let wide = |at| i64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap());
    if word(40) != pid {
        return None;
    }
    let tty = word(572) as u32;
    let (tty_major, tty_minor) = if tty == NODEV {
        (-1, -1)
    } else {
        (((tty >> 24) & 0xff) as i32, (tty & 0xff_ffff) as i32)
    };
    Some(Process {
        ppid: word(560),
        pgid: word(564),
        tty_major,
        tty_minor,
        tpgid: word(576),
        uid: word(392) as u32,
        euid: word(420) as u32,
        suid: word(396) as u32,
        gid: word(400) as u32,
        egid: word(428) as u32,
        sgid: word(404) as u32,
        state: state(bytes[36] as u32),
        nice: bytes[242] as i8 as i32,
        start_sec: wide(0),
        start_usec: word(8),
        ..Process::default()
    })
}

pub fn identity(pid: i32) -> Option<Identity> {
    let Some(info) = bsdinfo(pid) else {
        let process = kernel_process(pid)?;
        return Some(Identity {
            start: (process.start_sec as u64)
                .wrapping_mul(1_000_000)
                .wrapping_add(process.start_usec as u64),
            exe: (0, 0),
        });
    };
    let exe = executable(pid)
        .and_then(|path| std::fs::metadata(path).ok())
        // A zombie has no executable any more, and is still the same process.
        .map_or((0, 0), |meta| (meta.dev(), meta.ino()));
    Some(Identity {
        start: info
            .pbi_start_tvsec
            .wrapping_mul(1_000_000)
            .wrapping_add(info.pbi_start_tvusec),
        exe,
    })
}

pub fn process(pid: i32) -> Option<Process> {
    let Some(info) = bsdinfo(pid) else {
        return kernel_process(pid);
    };
    let (tty_major, tty_minor) = match info.e_tdev {
        NODEV => (-1, -1),
        dev => (((dev >> 24) & 0xff) as i32, (dev & 0xff_ffff) as i32),
    };
    // SAFETY: `getsid` only reads its argument.
    let sid = unsafe { libc::getsid(pid) };
    Some(Process {
        ppid: info.pbi_ppid as i32,
        pgid: info.pbi_pgid as i32,
        sid: sid.max(0),
        tty_major,
        tty_minor,
        tpgid: info.e_tpgid as i32,
        uid: info.pbi_ruid,
        euid: info.pbi_uid,
        suid: info.pbi_svuid,
        gid: info.pbi_rgid,
        egid: info.pbi_gid,
        sgid: info.pbi_svgid,
        state: state(info.pbi_status),
        nice: info.pbi_nice,
        start_sec: info.pbi_start_tvsec as i64,
        start_usec: info.pbi_start_tvusec as i32,
    })
}

// `<mach/vm_region.h>`; `SM_EMPTY` (3) is untouched private memory.
const SM_SHARED: u32 = 4;
const SM_TRUESHARED: u32 = 5;
const SM_SHARED_ALIASED: u32 = 7;

impl RegionInfo {
    fn region(&self) -> Region {
        Region {
            start: self.address,
            end: self.address + self.size,
            read: self.protection & 1 != 0,
            write: self.protection & 2 != 0,
            execute: self.protection & 4 != 0,
            shared: matches!(
                self.share_mode,
                SM_SHARED | SM_TRUESHARED | SM_SHARED_ALIASED
            ),
            offset: self.offset,
        }
    }
}

/// `pid`'s mappings, walked one `PROC_PIDREGIONINFO` at a time.
fn regions_of(pid: i32) -> Vec<Region> {
    let mut regions = Vec::new();
    let mut address = 0u64;
    while let Some(info) = pidinfo::<RegionInfo>(pid, PROC_PIDREGIONINFO, address) {
        if info.size == 0 {
            break;
        }
        regions.push(info.region());
        address = info.address + info.size;
    }
    regions
}

/// How many mappings `pid` has. This process asks its own task, in one call, rather
/// than walking every mapping with a call each: an emulated program's JIT keeps
/// thousands, and engines poll the count with their memory figures every frame.
pub fn region_count(pid: i32) -> Option<u32> {
    if pid == crate::process::me() {
        let mut info = [0i32; 128];
        let mut count = info.len() as libc::mach_msg_type_number_t;
        // SAFETY: `info` holds `count` words, which is all the kernel writes, and
        // `mach_task_self_` is this task's own send right.
        let rc = unsafe { task_info(mach_task_self_, TASK_VM_INFO, info.as_mut_ptr(), &mut count) };
        if rc == 0 && count as usize > TASK_VM_INFO_REGION_COUNT_WORD {
            return Some(info[TASK_VM_INFO_REGION_COUNT_WORD] as u32);
        }
    }
    bsdinfo(pid)?;
    Some(regions_of(pid).len() as u32)
}

/// The figures `proc_pid_rusage` gives, among them the kernel's own
/// `phys_footprint` of the process.
fn rusage(pid: i32) -> Option<libc::rusage_info_v2> {
    // SAFETY: plain data, valid when zeroed.
    let mut rusage: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: `rusage` is the structure the flavour asks for.
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            (&raw mut rusage).cast::<libc::rusage_info_t>(),
        )
    };
    (rc == 0).then_some(rusage)
}

pub fn footprint(pid: i32) -> Option<Footprint> {
    let task: libc::proc_taskinfo = pidinfo(pid, libc::PROC_PIDTASKINFO, 0)?;
    Some(Footprint {
        virtual_size: task.pti_virtual_size,
        resident_size: task.pti_resident_size,
        resident_peak: task.pti_resident_size,
        phys_footprint: rusage(pid)?.ri_phys_footprint,
    })
}

pub fn usage(pid: i32) -> Option<Usage> {
    let task: libc::proc_taskinfo = pidinfo(pid, libc::PROC_PIDTASKINFO, 0)?;
    let rusage = rusage(pid)?;
    let faults = task.pti_faults.max(0) as u64;
    let pageins = task.pti_pageins.max(0) as u64;
    Some(Usage {
        virtual_size: task.pti_virtual_size,
        resident_size: task.pti_resident_size,
        // Not in this flavour of `rusage_info`.
        resident_peak: task.pti_resident_size,
        phys_footprint: rusage.ri_phys_footprint,
        user_ns: abstime_ns(rusage.ri_user_time),
        system_ns: abstime_ns(rusage.ri_system_time),
        minor_faults: faults.saturating_sub(pageins),
        major_faults: pageins,
        // Counted only as one total.
        voluntary_switches: task.pti_csw.max(0) as u64,
        involuntary_switches: 0,
        threads: task.pti_threadnum.max(0) as u32,
        running_threads: task.pti_numrunning.max(0) as u32,
        regions: region_count(pid).unwrap_or(0),
        read_bytes: rusage.ri_diskio_bytesread,
        write_bytes: rusage.ri_diskio_byteswritten,
        start_ns: abstime_ns(rusage.ri_proc_start_abstime),
    })
}

pub fn threads(pid: i32) -> Option<Vec<Thread>> {
    let task: libc::proc_taskinfo = pidinfo(pid, libc::PROC_PIDTASKINFO, 0)?;
    let nice = bsdinfo(pid).map_or(0, |info| info.pbi_nice);
    let ids: Vec<u64> = pidinfo_list(
        pid,
        PROC_PIDLISTTHREADIDS,
        task.pti_threadnum.max(0) as usize,
    )?;
    // A thread that exited between the listing and this read is gone, not an error.
    Some(
        ids.into_iter()
            .filter_map(|id| thread_by_id(pid, id, nice))
            .collect(),
    )
}

fn thread_by_id(pid: i32, id: u64, nice: i32) -> Option<Thread> {
    let info: libc::proc_threadinfo = pidinfo(pid, PROC_PIDTHREADID64INFO, id)?;
    let name = unsafe { CStr::from_ptr(info.pth_name.as_ptr()) };
    Some(Thread {
        tid: id as i32,
        name: name.to_string_lossy().into_owned(),
        user_ns: info.pth_user_time,
        system_ns: info.pth_system_time,
        // `TH_STATE_*`: running, stopped, waiting, uninterruptible, halted.
        state: match info.pth_run_state {
            1 => State::Running,
            2 | 5 => State::Stopped,
            4 => State::Waiting,
            _ => State::Sleeping,
        },
        nice,
    })
}

/// One of `pid`'s threads, read on its own: a `thread_info` poll would otherwise
/// cost two reads for every thread in the process.
///
/// A [`Thread::tid`] is the low half of the kernel's 64-bit thread id, which is the
/// whole id until the system has made four billion threads; past that, the id is
/// found by listing them all.
pub fn thread(pid: i32, tid: i32) -> Option<Thread> {
    let nice = bsdinfo(pid).map_or(0, |info| info.pbi_nice);
    thread_by_id(pid, u64::from(tid as u32), nice)
        .or_else(|| threads(pid)?.into_iter().find(|thread| thread.tid == tid))
}

pub fn has_thread(tid: i32) -> bool {
    let me = crate::process::me();
    pidinfo::<libc::proc_threadinfo>(me, PROC_PIDTHREADID64INFO, u64::from(tid as u32)).is_some()
        || threads(me).is_some_and(|threads| threads.iter().any(|t| t.tid == tid))
}

/// `KERN_PROCARGS2`: `argc`, the executable path, padding, then the arguments,
/// which are what comes back.
pub fn command_line(pid: i32) -> Option<Vec<u8>> {
    let bytes = sysctl::bytes(&[libc::CTL_KERN, libc::KERN_PROCARGS2, pid]).ok()?;
    let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
    let rest = &bytes[4..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    let rest = &rest[path_end..];
    let start = rest.iter().position(|&b| b != 0)?;
    let mut out = Vec::new();
    for argument in rest[start..].split(|&b| b == 0).take(argc.max(0) as usize) {
        out.extend_from_slice(argument);
        out.push(0);
    }
    Some(out)
}

pub fn descriptors(pid: i32) -> io::Result<Vec<Descriptor>> {
    // SAFETY: a null buffer asks for the size.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Err(io::Error::last_os_error());
    }
    let expected = needed as usize / size_of::<libc::proc_fdinfo>();
    let fds: Vec<libc::proc_fdinfo> =
        pidinfo_list(pid, libc::PROC_PIDLISTFDS, expected).ok_or_else(io::Error::last_os_error)?;
    Ok(fds
        .into_iter()
        .map(|entry| Descriptor {
            fd: entry.proc_fd,
            kind: match entry.proc_fdtype as c_int {
                libc::PROX_FDTYPE_SOCKET => DescriptorKind::Socket,
                libc::PROX_FDTYPE_PIPE => DescriptorKind::Pipe,
                libc::PROX_FDTYPE_KQUEUE => DescriptorKind::Queue,
                _ => DescriptorKind::File,
            },
        })
        .collect())
}

/// `struct in_sockinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct InSockInfo {
    foreign_port: c_int,
    local_port: c_int,
    generation: u64,
    flags: u32,
    flow: u32,
    version: u8,
    ttl: u8,
    reserved: u32,
    foreign: [u8; 16],
    local: [u8; 16],
    v4_v6: [u32; 4],
}

/// `struct tcp_sockinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct TcpSockInfo {
    ini: InSockInfo,
    state: c_int,
    rest: [u32; 9],
}

/// `struct socket_fdinfo`, whose protocol part is a union as large as its
/// Unix-domain member.
#[repr(C)]
#[derive(Clone, Copy)]
struct SocketFdInfo {
    file: [u64; 3],
    stat: [u64; 17],
    socket: u64,
    pcb: u64,
    kind: c_int,
    protocol: c_int,
    family: c_int,
    options_to_buffers: [u32; 17],
    info: c_int,
    reserved: u32,
    tcp: TcpSockInfo,
    larger_members: [u64; 51],
}

const _: () = {
    assert!(size_of::<InSockInfo>() == 80);
    assert!(size_of::<TcpSockInfo>() == 120);
    assert!(std::mem::offset_of!(SocketFdInfo, info) == 24 + 232);
    assert!(std::mem::offset_of!(SocketFdInfo, tcp) == 24 + 240);
    assert!(size_of::<SocketFdInfo>() == 792);
};

/// `PROC_PIDFDSOCKETINFO`, `SOCKINFO_*` and `INI_IPV4`.
const PROC_PIDFDSOCKETINFO: c_int = 3;
const SOCKINFO_IN: c_int = 1;
const SOCKINFO_TCP: c_int = 2;
const SOCKINFO_UN: c_int = 3;
const INI_IPV4: u8 = 1;

/// `struct un_sockinfo`: each address is a `sockaddr_un` in `SOCK_MAXADDRLEN`
/// bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct UnSockInfo {
    peer_socket: u64,
    peer_pcb: u64,
    address: [u8; 255],
    peer_address: [u8; 255],
}

const _: () = assert!(size_of::<UnSockInfo>() == size_of::<TcpSockInfo>() + 51 * 8);

fn socket_info(pid: i32, fd: c_int) -> Option<SocketFdInfo> {
    // SAFETY: plain data, valid when zeroed.
    let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
    let size = size_of::<SocketFdInfo>() as c_int;
    // SAFETY: `info` is writable for `size` bytes.
    let got = unsafe {
        libc::proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, (&raw mut info).cast(), size)
    };
    (got == size).then_some(info)
}

pub fn unix_socket(pid: i32, fd: c_int) -> Option<UnixSocket> {
    /// `sun_len` and `sun_family`, before the path.
    const SUN_PATH: usize = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    let info = socket_info(pid, fd)?;
    if info.info != SOCKINFO_UN {
        return None;
    }
    // SAFETY: the kernel says the union holds its Unix-domain member, which
    // is as large as the two fields read here.
    let un = unsafe {
        (&raw const info)
            .byte_add(std::mem::offset_of!(SocketFdInfo, tcp))
            .cast::<UnSockInfo>()
            .read_unaligned()
    };
    let path = |address: [u8; 255]| {
        let path = &address[SUN_PATH..];
        let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
        path[..end].to_vec()
    };
    Some(UnixSocket {
        kind: info.kind,
        handle: info.pcb,
        path: path(un.address),
        peer: un.peer_pcb,
        peer_path: path(un.peer_address),
    })
}

pub fn internet_socket(pid: i32, fd: c_int) -> Option<InternetSocket> {
    let info = socket_info(pid, fd)?;
    let tcp = match info.info {
        SOCKINFO_IN => None,
        // `TSI_S_*`.
        SOCKINFO_TCP => Some(match info.tcp.state {
            1 => TcpState::Listen,
            2 => TcpState::SynSent,
            3 => TcpState::SynReceived,
            4 => TcpState::Established,
            5 => TcpState::CloseWait,
            6 => TcpState::FinWait1,
            7 => TcpState::Closing,
            8 => TcpState::LastAck,
            9 => TcpState::FinWait2,
            10 => TcpState::TimeWait,
            _ => TcpState::Closed,
        }),
        _ => return None,
    };
    let ini = &info.tcp.ini;
    let end = |address: [u8; 16], port: c_int| {
        let ip = if ini.version & INI_IPV4 != 0 {
            // `in4in6_addr`: the IPv4 address is the last word.
            let [.., a, b, c, d] = address;
            IpAddr::from([a, b, c, d])
        } else {
            IpAddr::from(address)
        };
        SocketAddr::new(ip, u16::from_be(port as u16))
    };
    Some(InternetSocket {
        v6: info.family == libc::AF_INET6,
        local: end(ini.local, ini.local_port),
        remote: end(ini.foreign, ini.foreign_port),
        tcp,
        handle: info.pcb,
    })
}

pub fn regions(pid: i32) -> io::Result<Vec<Region>> {
    Ok(regions_of(pid))
}

/// The real BSM ids are a Darwin API, answered by the host itself to anything
/// that asks; nothing here needs to stand in for them.
pub fn audit() -> Audit {
    Audit::default()
}

// A positive nice value cannot be undone by an unprivileged process.
// Darwin's background band throttles both CPU and I/O and is reversible.
pub fn set_background(background: bool) -> io::Result<()> {
    let priority = if background { libc::PRIO_DARWIN_BG } else { 0 };
    // SAFETY: targets this process and takes no pointers.
    if unsafe { libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, priority) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// `p_comm` is copied from the executable at `exec` and nothing changes it
// after.
pub fn set_name(_name: &CStr) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn host() -> libc::mach_port_t {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: no preconditions; the right is kept for the process's life.
    *HOST.get_or_init(|| unsafe { mach_host_self() })
}

pub fn memory() -> Memory {
    // SAFETY: plain data, valid when zeroed.
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `vm` is `count` words long.
    let rc = unsafe {
        libc::host_statistics64(
            host(),
            libc::HOST_VM_INFO64,
            (&raw mut vm).cast(),
            &mut count,
        )
    };
    if rc != 0 {
        return Memory::default();
    }
    let page = page_size();
    let bytes = |pages: u32| pages as u64 * page;
    Memory {
        free: bytes(vm.free_count),
        active: bytes(vm.active_count),
        inactive: bytes(vm.inactive_count),
        wired: bytes(vm.wire_count),
        file_backed: bytes(vm.external_page_count),
        anonymous: bytes(vm.internal_page_count),
    }
}

pub fn cpu_ticks() -> CpuTicks {
    // SAFETY: plain data, valid when zeroed.
    let mut load: libc::host_cpu_load_info = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: `load` is `count` words long.
    let rc = unsafe {
        libc::host_statistics(
            host(),
            libc::HOST_CPU_LOAD_INFO,
            (&raw mut load).cast(),
            &mut count,
        )
    };
    if rc != 0 {
        return CpuTicks::default();
    }
    // `CPU_STATE_USER`, `SYSTEM`, `IDLE`, `NICE`.
    let [user, system, idle, nice] = load.cpu_ticks.map(u64::from);
    CpuTicks {
        user,
        nice,
        system,
        idle,
    }
}

pub fn cpu_ticks_each() -> Option<Vec<CpuTicks>> {
    const STATES: usize = 4;
    let mut processors = 0;
    let mut info: *mut c_int = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: three live out-parameters.
    let rc = unsafe {
        libc::host_processor_info(
            host(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut processors,
            &mut info,
            &mut count,
        )
    };
    if rc != 0 {
        return None;
    }
    // SAFETY: the kernel placed `count` words here, now this task's to free.
    let each = unsafe {
        let words = std::slice::from_raw_parts(info.cast::<u32>(), count as usize);
        // `CPU_STATE_USER`, `SYSTEM`, `IDLE`, `NICE`.
        let each = words
            .as_chunks::<STATES>()
            .0
            .iter()
            .map(|state| CpuTicks {
                user: state[0].into(),
                system: state[1].into(),
                idle: state[2].into(),
                nice: state[3].into(),
            })
            .collect();
        libc::vm_deallocate(
            mach_task_self_,
            info as libc::vm_address_t,
            count as usize * size_of::<c_int>(),
        );
        each
    };
    Some(each)
}

pub fn physical_cores() -> Option<u32> {
    sysctl::by_name::<c_int>(c"hw.physicalcpu")
        .filter(|&cores| cores > 0)
        .map(|cores| cores as u32)
}

pub fn cpu_brand() -> Option<String> {
    sysctl::string_by_name(c"machdep.cpu.brand_string")
}

pub fn packages() -> Option<u32> {
    sysctl::by_name::<c_int>(c"hw.packages")
        .filter(|&packages| packages > 0)
        .map(|packages| packages as u32)
}

/// Absent on Apple silicon, which publishes no clock.
pub fn cpu_frequency() -> Option<u64> {
    sysctl::by_name::<u64>(c"hw.cpufrequency")
}

pub fn booted() -> Option<std::time::SystemTime> {
    let boot = sysctl::by_name::<libc::timeval>(c"kern.boottime")?;
    let since = std::time::Duration::new(boot.tv_sec as u64, boot.tv_usec as u32 * 1000);
    Some(std::time::UNIX_EPOCH + since)
}

pub fn swap() -> Option<Swap> {
    /// `struct xsw_usage`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XswUsage {
        total: u64,
        avail: u64,
        used: u64,
        pagesize: u32,
        encrypted: u32,
    }
    let usage = sysctl::by_name::<XswUsage>(c"vm.swapusage")?;
    Some(Swap {
        total: usage.total,
        free: usage.avail,
    })
}

pub fn max_processes() -> Option<u32> {
    sysctl::by_name::<c_int>(c"kern.maxproc").map(|n| n as u32)
}

pub fn host_uuid() -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    let wait = libc::timespec {
        tv_sec: 5,
        tv_nsec: 0,
    };
    // SAFETY: sixteen writable bytes and a timeout.
    (unsafe { libc::gethostuuid(out.as_mut_ptr(), &wait) } == 0).then_some(out)
}

pub fn peer(fd: RawFd) -> Option<Peer> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: two writable ids.
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
        return None;
    }
    let mut pid: libc::pid_t = 0;
    let mut len = size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `pid` is a `pid_t` and `len` says so.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast::<c_void>(),
            &mut len,
        )
    };
    Some(Peer {
        pid: (rc == 0 && pid > 0).then_some(pid),
        uid,
        gid,
    })
}

pub fn in_use(_pid: i32) -> Option<crate::process::InUse> {
    None
}

pub fn fd_path(fd: RawFd) -> Option<PathBuf> {
    let mut path = [0u8; libc::MAXPATHLEN as usize];
    // SAFETY: `F_GETPATH` writes at most `MAXPATHLEN` bytes.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } != 0 {
        return None;
    }
    let path = CStr::from_bytes_until_nul(&path).ok()?;
    Some(PathBuf::from(path.to_string_lossy().into_owned()))
}

pub fn fd_target(fd: RawFd) -> Option<PathBuf> {
    fd_path(fd)
}

pub fn folds_case(directory: &CStr) -> bool {
    // SAFETY: a NUL-terminated path; `pathconf` reads nothing else.
    unsafe { libc::pathconf(directory.as_ptr(), libc::_PC_CASE_SENSITIVE) == 0 }
}

/// The kernel's own name for the file at `path`, which takes no more than leave
/// to look at it.
pub fn full_path(path: &std::path::Path) -> io::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    struct Answer {
        length: u32,
        name: libc::attrreference_t,
        text: [u8; libc::PATH_MAX as usize],
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: plain data, for which zero is a value.
    let (mut wanted, mut answer): (libc::attrlist, Answer) = unsafe { std::mem::zeroed() };
    wanted.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    wanted.commonattr = libc::ATTR_CMN_FULLPATH;
    // SAFETY: a NUL-terminated path, and two live locals of the sizes given.
    let rc = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&raw mut wanted).cast(),
            (&raw mut answer).cast(),
            size_of::<Answer>(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let text = CStr::from_bytes_until_nul(&answer.text).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(std::ffi::OsStr::from_bytes(text.to_bytes()).into())
}

// `F_PREALLOCATE` counts from the end of the file, not from an offset.
pub fn reserve(_: RawFd, _: libc::off_t, _: libc::off_t) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn reflink(source: &std::path::Path, dest: &std::path::Path) -> io::Result<()> {
    let source = std::ffi::CString::new(source.as_os_str().as_encoded_bytes())?;
    let dest = std::ffi::CString::new(dest.as_os_str().as_encoded_bytes())?;
    // SAFETY: two NUL-terminated paths.
    match unsafe { libc::clonefile(source.as_ptr(), dest.as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn errno_location() -> *mut libc::c_int {
    // SAFETY: takes no argument and returns this thread's own slot.
    unsafe { libc::__error() }
}

fn xattr_result(rc: libc::ssize_t) -> io::Result<usize> {
    usize::try_from(rc).map_err(|_| io::Error::last_os_error())
}

fn xattr_status(rc: libc::c_int) -> io::Result<()> {
    match rc {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn xattr_options(follow: bool) -> libc::c_int {
    if follow { 0 } else { libc::XATTR_NOFOLLOW }
}

/// Darwin answers the length of a value for a null buffer only: an empty one is
/// too short for it, and refused with `ERANGE`.
fn xattr_buffer(buf: &mut [u8]) -> *mut libc::c_void {
    match buf.is_empty() {
        true => std::ptr::null_mut(),
        false => buf.as_mut_ptr().cast(),
    }
}

pub fn xattr_get_fd(fd: RawFd, name: &CStr, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: a NUL-terminated name and a buffer of its own length.
    xattr_result(unsafe { libc::fgetxattr(fd, name.as_ptr(), xattr_buffer(buf), buf.len(), 0, 0) })
}

pub fn xattr_get_path(path: &CStr, name: &CStr, buf: &mut [u8], follow: bool) -> io::Result<usize> {
    // SAFETY: NUL-terminated strings and a buffer of its own length.
    xattr_result(unsafe {
        libc::getxattr(
            path.as_ptr(),
            name.as_ptr(),
            xattr_buffer(buf),
            buf.len(),
            0,
            xattr_options(follow),
        )
    })
}

pub fn xattr_set_fd(fd: RawFd, name: &CStr, value: &[u8]) -> io::Result<()> {
    // SAFETY: a NUL-terminated name and the value's own bytes.
    xattr_status(unsafe {
        libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0)
    })
}

pub fn xattr_set_path(path: &CStr, name: &CStr, value: &[u8], follow: bool) -> io::Result<()> {
    // SAFETY: NUL-terminated strings and the value's own bytes.
    xattr_status(unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            xattr_options(follow),
        )
    })
}

pub fn xattr_remove_fd(fd: RawFd, name: &CStr) -> io::Result<()> {
    // SAFETY: a NUL-terminated name.
    xattr_status(unsafe { libc::fremovexattr(fd, name.as_ptr(), 0) })
}

pub fn xattr_remove_path(path: &CStr, name: &CStr, follow: bool) -> io::Result<()> {
    // SAFETY: NUL-terminated strings.
    xattr_status(unsafe { libc::removexattr(path.as_ptr(), name.as_ptr(), xattr_options(follow)) })
}

pub fn xattr_is_missing(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ENOATTR)
}

pub fn protection_granule() -> Option<u64> {
    let mut value: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated; `value` and `len` are live and sized as passed.
    let got = unsafe {
        libc::sysctlbyname(
            crate::system::HV_PAGE_SIZE_SYSCTL.as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (got == 0 && value > 0).then_some(value as u64)
}

pub fn enter_total_store_order() -> bool {
    const TSO: libc::c_int = 1;
    let name = crate::ordering::HV_TSO_SYSCTL;
    let mut value: libc::c_int = TSO;
    // SAFETY: `name` is NUL-terminated and the new value is a live `int`.
    let set = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            (&raw mut value).cast(),
            size_of::<libc::c_int>(),
        )
    };
    if set != 0 {
        return false;
    }
    // Read back, as on Linux: only the kernel's own answer says the mode is in effect.
    let mut len = size_of::<libc::c_int>();
    value = 0;
    // SAFETY: `value` and `len` are live and sized as passed.
    let get = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    get == 0 && value == TSO
}
