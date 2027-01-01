//! Linux: `/proc`, `/sys` and `SO_PEERCRED`.

pub mod files;
pub mod memory;
pub mod signal;

pub(crate) use crate::sandbox::none as sandbox;

use libc::os::fd::{BorrowedFd, RawFd};
use libc::os::fs::MetadataExt;
use std::ffi::c_int;
use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::OnceLock;

use crate::process::{
    Audit, Descriptor, DescriptorKind, FileId, Footprint, Identity, InUse, Process, Region, State,
    Thread, Usage,
};
use crate::socket::{InternetSocket, Peer, TcpState, UnixSocket};
use crate::system::{CpuTicks, Memory, Swap};

/// Parsed fields from `/proc/<pid>/stat`.
//
/// man 5 proc_pid_stat:
/// <https://www.man7.org/linux/man-pages//man5/proc_pid_stat.5.html>
struct Stat {
    pub state: State,
    pub ppid: i32,
    pub pgrp: i32,
    pub session: i32,
    pub tty_nr: i32,
    pub tpgid: i32,
    pub minflt: u64,
    pub majflt: u64,
    pub utime: u64,
    pub stime: u64,
    pub nice: i64,
    pub num_threads: i64,
    pub starttime: u64,
}

impl Stat {
    fn read(path: &str) -> io::Result<Stat> {
        // Read directly into the stack buffer. BufReader allocates its own.
        let mut file = std::fs::File::open(path)?;
        let mut buf = [0u8; 4096];
        let mut len = 0;
        loop {
            match file.read(&mut buf[len..]) {
                Ok(0) => break,
                Ok(n) => {
                    len += n;
                    if len == buf.len() {
                        return Err(io::Error::other(
                            "INVARIANT: proc_pid_stat buffer is too small",
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        // The command name sits in parentheses before the state and may itself hold
        // spaces and parentheses, so the split starts after the *last* `)`.
        let comm_end = buf[..len]
            .iter()
            .rposition(|&b| b == b')')
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing comm"))?;
        let stat_line = str::from_utf8(&buf[comm_end + 1..len]).map_err(|_| {
            io::Error::other("INVARIANT: proc_pid_stat should be all ASCII after comm")
        })?;

        // Parse required fields. I walk the iterator instead of using `nth` because it's easier to
        // reason about. `nth` moves the iterator which means keeping an offset to find the right
        // field. The iterator doesn't allocate and returns &str. This method is also nice in case
        // we need more fields in the future. They're already here and easy to use.
        let mut fields = stat_line.split_ascii_whitespace();

        // (3) state
        let state_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing state"))?;
        let state = State::from_letter(
            state_raw
                .as_bytes()
                .first()
                .copied()
                .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat state is empty"))?,
        );

        // (4) ppid
        let ppid_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing ppid"))?;
        let ppid = ppid_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat ppid is not an i32"))?;

        // (5) pgrp
        let pgrp_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing pgrp"))?;
        let pgrp = pgrp_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat pgrp is not an i32"))?;

        // (6) session
        let session_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing session"))?;
        let session = session_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat session is not an i32"))?;

        // (7) tty_nr
        let tty_nr_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing tty_nr"))?;
        let tty_nr = tty_nr_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat tty_nr is not an i32"))?;

        // (8) tpgid
        let tpgid_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing tpgid"))?;
        let tpgid = tpgid_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat tpgid is not an i32"))?;

        // (9) flags
        let _flags_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing flags"))?;

        // (10) minflt
        let minflt_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing minflt"))?;
        let minflt = minflt_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat minflt is not a u64"))?;

        // (11) cminflt
        let _cminflt_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing cminflt"))?;

        // (12) majflt
        let majflt_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing majflt"))?;
        let majflt = majflt_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat majflt is not a u64"))?;

        // (13) cmajflt
        let _cmajflt_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing cmajflt"))?;

        // (14) utime
        let utime_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing utime"))?;
        let utime = utime_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat utime is not a u64"))?;

        // (15) stime
        let stime_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing stime"))?;
        let stime = stime_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat stime is not a u64"))?;

        // (16) cutime
        let _cutime_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing cutime"))?;

        // (17) cstime
        let _cstime_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing cstime"))?;

        // (18) priority
        let _priority_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing priority"))?;

        // (19) nice
        let nice_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing nice"))?;
        let nice = nice_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat nice is not an i64"))?;

        // (20) num_threads
        let num_threads_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing num_threads"))?;
        let num_threads = num_threads_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat num_threads is not an i64"))?;

        // (21) itrealvalue
        let _itrealvalue_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing itrealvalue"))?;

        // (22) starttime
        let starttime_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing starttime"))?;
        let starttime = starttime_raw
            .parse()
            .map_err(|_| io::Error::other("INVARIANT: proc_pid_stat starttime is not a u64"))?;

        // (23) vsize
        let _vsize_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing vsize"))?;

        // (24) rss
        let _rss_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing rss"))?;

        // (25) rsslim
        let _rsslim_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing rsslim"))?;

        // (26) startcode
        let _startcode_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing startcode"))?;

        // (27) endcode
        let _endcode_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing endcode"))?;

        // (28) startstack
        let _startstack_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing startstack"))?;

        // (29) kstkesp
        let _kstkesp_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing kstkesp"))?;

        // (30) kstkeip
        let _kstkeip_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing kstkeip"))?;

        // (31) signal
        let _signal_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing signal"))?;

        // (32) blocked
        let _blocked_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing blocked"))?;

        // (33) sigignore
        let _sigignore_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing sigignore"))?;

        // (34) sigcatch
        let _sigcatch_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing sigcatch"))?;

        // (35) wchan
        let _wchan_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing wchan"))?;

        // (36) nswap
        let _nswap_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing nswap"))?;

        // (37) cnswap
        let _cnswap_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing cnswap"))?;

        // (38) exit_signal
        let _exit_signal_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing exit_signal"))?;

        // (39) processor
        let _processor_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing processor"))?;

        // (40) rt_priority
        let _rt_priority_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing rt_priority"))?;

        // (41) policy
        let _policy_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing policy"))?;

        // (42) delayacct_blkio_ticks
        let _delayacct_blkio_ticks_raw = fields.next().ok_or_else(|| {
            io::Error::other("INVARIANT: proc_pid_stat is missing delayacct_blkio_ticks")
        })?;

        // (43) guest_time
        let _guest_time_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing guest_time"))?;

        // (44) cguest_time
        let _cguest_time_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing cguest_time"))?;

        // (45) start_data
        let _start_data_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing start_data"))?;

        // (46) end_data
        let _end_data_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing end_data"))?;

        // (47) start_brk
        let _start_brk_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing start_brk"))?;

        // (48) arg_start
        let _arg_start_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing arg_start"))?;

        // (49) arg_end
        let _arg_end_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing arg_end"))?;

        // (50) env_start
        let _env_start_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing env_start"))?;

        // (51) env_end
        let _env_end_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing env_end"))?;

        // (52) exit_code
        let _exit_code_raw = fields
            .next()
            .ok_or_else(|| io::Error::other("INVARIANT: proc_pid_stat is missing exit_code"))?;

        Ok(Stat {
            state,
            ppid,
            pgrp,
            session,
            tty_nr,
            tpgid,
            minflt,
            majflt,
            utime,
            stime,
            nice,
            num_threads,
            starttime,
        })
    }
}

#[inline]
fn ticks_per_second() -> NonZeroU64 {
    // SAFETY: `sysconf` only reads its argument.
    NonZeroU64::new(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64).unwrap()
}

#[inline]
const fn ticks_to_ns(ticks: u64, ticks_per_sec: NonZeroU64) -> u64 {
    ticks.saturating_mul(1_000_000_000) / ticks_per_sec.get()
}

/// The wall-clock time the machine booted, in seconds.
fn boot_time() -> i64 {
    static BOOT: OnceLock<i64> = OnceLock::new();
    *BOOT.get_or_init(|| {
        std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("btime "))
                    .and_then(|value| value.trim().parse().ok())
            })
            .unwrap_or(0)
    })
}

/// A `Key:` line of `/proc/<pid>/status`, as its whitespace-separated words.
fn status_words<'a>(status: &'a str, key: &str) -> Vec<&'a str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .map(|rest| rest.split_whitespace().collect())
        .unwrap_or_default()
}

fn status_number(status: &str, key: &str) -> u64 {
    status_words(status, key)
        .first()
        .and_then(|word| word.parse().ok())
        .unwrap_or(0)
}

pub fn identity(pid: i32) -> Option<Identity> {
    let stat = Stat::read(&format!("/proc/{pid}/stat")).ok()?;
    let exe = std::fs::metadata(format!("/proc/{pid}/exe"))
        .map(|meta| (meta.dev(), meta.ino()))
        // A zombie has no executable any more, and is still the same process.
        .unwrap_or((0, 0));
    Some(Identity {
        start: stat.starttime,
        exe,
    })
}

pub fn process(pid: i32) -> Option<Process> {
    let stat = Stat::read(&format!("/proc/{pid}/stat")).ok()?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let id = |key: &str, at: usize| -> u32 {
        status_words(&status, key)
            .get(at)
            .and_then(|word| word.parse().ok())
            .unwrap_or(0)
    };
    let tty = stat.tty_nr;
    let (tty_major, tty_minor) = match tty {
        0 => (-1, -1),
        nr => (((nr >> 8) & 0xfff), ((nr & 0xff) | ((nr >> 12) & 0xfff00))),
    };
    let ticks = stat.starttime;
    let per_second = ticks_per_second();
    Some(Process {
        ppid: stat.ppid,
        pgid: stat.pgrp,
        sid: stat.session,
        tty_major,
        tty_minor,
        tpgid: stat.tpgid,
        uid: id("Uid:", 0),
        euid: id("Uid:", 1),
        suid: id("Uid:", 2),
        gid: id("Gid:", 0),
        egid: id("Gid:", 1),
        sgid: id("Gid:", 2),
        state: stat.state,
        nice: stat.nice as i32,
        start_sec: boot_time() + (ticks / per_second) as i64,
        start_usec: ((ticks % per_second) * 1_000_000 / per_second) as i32,
    })
}

/// The sizes in `status`, which are in KiB.
///
/// XNU charges a task for its anonymous memory whether it is private, shared or
/// compressed, and for its page tables, but not for file pages, so `RssFile` is
/// what stays out.
// FIXME (ACCURACY): `VmSwap` leaves out swapped-out shared memory, which only
// `smaps_rollup` counts, by walking every page table.
fn footprint_from(status: &str) -> Footprint {
    let bytes = |key| status_number(status, key) * 1024;
    let resident_size = bytes("VmRSS:");
    Footprint {
        virtual_size: bytes("VmSize:"),
        resident_size,
        resident_peak: bytes("VmHWM:").max(resident_size),
        phys_footprint: bytes("RssAnon:") + bytes("RssShmem:") + bytes("VmSwap:") + bytes("VmPTE:"),
    }
}

pub fn footprint(pid: i32) -> Option<Footprint> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    Some(footprint_from(&status))
}

pub fn usage(pid: i32) -> Option<Usage> {
    let ticks_per_second = ticks_per_second();
    let stat = Stat::read(&format!("/proc/{pid}/stat")).ok()?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let footprint = footprint_from(&status);
    // Unreadable for a process that changed credentials, which leaves the
    // counters at zero rather than refusing the whole answer.
    let io = std::fs::read_to_string(format!("/proc/{pid}/io")).unwrap_or_default();
    let io_number = |key: &str| status_number(&io, key);
    let regions = super::procmap::regions(&format!("/proc/{pid}/maps"))
        .map_or(0, |regions| regions.len() as u32);
    let threads = threads(pid).unwrap_or_default();
    Some(Usage {
        virtual_size: footprint.virtual_size,
        resident_size: footprint.resident_size,
        resident_peak: footprint.resident_peak,
        phys_footprint: footprint.phys_footprint,
        user_ns: ticks_to_ns(stat.utime, ticks_per_second),
        system_ns: ticks_to_ns(stat.stime, ticks_per_second),
        minor_faults: stat.minflt,
        major_faults: stat.majflt,
        voluntary_switches: status_number(&status, "voluntary_ctxt_switches:"),
        involuntary_switches: status_number(&status, "nonvoluntary_ctxt_switches:"),
        threads: (threads.len() as u32).max(stat.num_threads.max(0) as u32),
        running_threads: threads
            .iter()
            .filter(|thread| thread.state == State::Running)
            .count() as u32,
        regions,
        read_bytes: io_number("read_bytes:"),
        write_bytes: io_number("write_bytes:"),
        start_ns: ticks_to_ns(stat.starttime, ticks_per_second),
    })
}

#[inline]
pub fn thread(pid: i32, tid: i32) -> Option<Thread> {
    thread_inner(pid, tid, ticks_per_second())
}

fn thread_inner(pid: i32, tid: i32, ticks_per_sec: NonZeroU64) -> Option<Thread> {
    let base = format!("/proc/{pid}/task/{tid}");
    let stat = Stat::read(&format!("{base}/stat")).ok()?;
    let name = std::fs::read_to_string(format!("{base}/comm"))
        .map(|name| name.trim_end_matches('\n').to_owned())
        .unwrap_or_default();
    Some(Thread {
        tid,
        name,
        user_ns: ticks_to_ns(stat.utime, ticks_per_sec),
        system_ns: ticks_to_ns(stat.stime, ticks_per_sec),
        state: stat.state,
        nice: stat.nice as i32,
    })
}

pub fn threads(pid: i32) -> Option<Vec<Thread>> {
    // The kernel walks `task/` from the thread it last listed, and stops early
    // if that thread exits mid-walk; the threads after it go missing. The one
    // that exited was listed and no longer reads, so that is the sign to list
    // again and keep what either pass found.
    let mut found = std::collections::BTreeMap::new();
    let ticks_per_second = ticks_per_second();
    for _ in 0..8 {
        let mut vanished = false;
        for entry in std::fs::read_dir(format!("/proc/{pid}/task"))
            .ok()?
            .flatten()
        {
            let Some(tid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            match thread_inner(pid, tid, ticks_per_second) {
                Some(thread) => {
                    found.insert(tid, thread);
                }
                None => vanished = true,
            }
        }
        if !vanished {
            break;
        }
    }
    // What an earlier pass found may have exited since.
    found.retain(|&tid, _| std::path::Path::new(&format!("/proc/{pid}/task/{tid}")).exists());
    Some(found.into_values().collect())
}

pub fn has_thread(tid: i32) -> bool {
    std::path::Path::new(&format!("/proc/self/task/{tid}")).exists()
}

pub fn command_line(pid: i32) -> Option<Vec<u8>> {
    std::fs::read(format!("/proc/{pid}/cmdline")).ok()
}

pub fn descriptors(pid: i32) -> io::Result<Vec<Descriptor>> {
    Ok(descriptors_in(&format!("/proc/{pid}/fd"))?
        .map(|(descriptor, _)| descriptor)
        .collect())
}

/// The inode of the socket `fd` is in process `pid`, as `/proc/net` prints it.
fn socket_inode(pid: i32, fd: c_int) -> Option<String> {
    let target = std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok()?;
    let inode = target.to_str()?.strip_prefix("socket:[")?;
    Some(inode.strip_suffix(']')?.to_owned())
}

pub fn unix_socket(pid: i32, fd: c_int) -> Option<UnixSocket> {
    let inode = socket_inode(pid, fd)?;
    let table = std::fs::read(format!("/proc/{pid}/net/unix")).ok()?;
    table
        .split(|&byte| byte == b'\n')
        .skip(1)
        .find_map(|line| unix_socket_entry(line, &inode))
}

/// A `/proc/net/unix` line, if it is `inode`'s: `Num RefCount Protocol Flags
/// Type St Inode Path`, the type in hex and the path, if any, after one space.
fn unix_socket_entry(line: &[u8], inode: &str) -> Option<UnixSocket> {
    const TYPE: usize = 4;
    const INODE: usize = 6;
    let mut rest = line;
    let mut fields = [""; INODE + 1];
    for field in &mut fields {
        rest = rest.trim_ascii_start();
        let end = rest.iter().position(|&b| b == b' ').unwrap_or(rest.len());
        *field = std::str::from_utf8(&rest[..end]).ok()?;
        rest = &rest[end..];
    }
    if fields[INODE] != inode {
        return None;
    }
    let mut path = rest.strip_prefix(b" ").unwrap_or(rest).to_vec();
    // An abstract name's leading NUL is printed as `@`; a file's name that is
    // not absolute cannot be told from one, and is rarer.
    if path.first() == Some(&b'@') {
        path[0] = 0;
    }
    Some(UnixSocket {
        kind: c_int::from_str_radix(fields[TYPE], 16).ok()?,
        handle: inode.parse().ok()?,
        path,
        // `/proc` does not say who is connected.
        peer: 0,
        peer_path: Vec::new(),
    })
}

pub fn internet_socket(pid: i32, fd: c_int) -> Option<InternetSocket> {
    let inode = socket_inode(pid, fd)?;
    // The process's own tables, since it may have another network namespace.
    ["tcp", "tcp6", "udp", "udp6"]
        .into_iter()
        .find_map(|table| {
            let text = std::fs::read_to_string(format!("/proc/{pid}/net/{table}")).ok()?;
            text.lines()
                .skip(1)
                .find_map(|line| socket_entry(line, &inode, table))
        })
}

/// A `/proc/net/{tcp,tcp6,udp,udp6}` line, if it is `inode`'s.
fn socket_entry(line: &str, inode: &str, table: &str) -> Option<InternetSocket> {
    const LOCAL: usize = 1;
    const REMOTE: usize = 2;
    const STATE: usize = 3;
    const INODE: usize = 9;
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    if *fields.get(INODE)? != inode {
        return None;
    }
    let tcp = match table.starts_with("tcp") {
        false => None,
        // The kernel's `TCP_*`.
        true => Some(match u8::from_str_radix(fields[STATE], 16).ok()? {
            1 => TcpState::Established,
            2 => TcpState::SynSent,
            3 | 12 => TcpState::SynReceived,
            4 => TcpState::FinWait1,
            5 => TcpState::FinWait2,
            6 => TcpState::TimeWait,
            8 => TcpState::CloseWait,
            9 => TcpState::LastAck,
            10 => TcpState::Listen,
            11 => TcpState::Closing,
            _ => TcpState::Closed,
        }),
    };
    Some(InternetSocket {
        v6: table.ends_with('6'),
        local: socket_address(fields[LOCAL])?,
        remote: socket_address(fields[REMOTE])?,
        tcp,
        handle: inode.parse().ok()?,
    })
}

/// `address:port` as `/proc/net` prints it: the address as host-order words of
/// network-order bytes, the port as a number.
fn socket_address(text: &str) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    let mut bytes = Vec::with_capacity(16);
    for at in (0..address.len()).step_by(8) {
        let word = u32::from_str_radix(address.get(at..at + 8)?, 16).ok()?;
        bytes.extend_from_slice(&word.to_ne_bytes());
    }
    let ip = match <[u8; 4]>::try_from(bytes.as_slice()) {
        Ok(v4) => IpAddr::from(v4),
        Err(_) => IpAddr::from(<[u8; 16]>::try_from(bytes.as_slice()).ok()?).to_canonical(),
    };
    Some(SocketAddr::new(ip, u16::from_str_radix(port, 16).ok()?))
}

/// What a `/proc/<pid>/fd` link says its descriptor is.
fn descriptor_kind(target: &std::path::Path) -> DescriptorKind {
    let target = target.to_string_lossy();
    match () {
        _ if target.starts_with("socket:") => DescriptorKind::Socket,
        _ if target.starts_with("pipe:") => DescriptorKind::Pipe,
        _ if target.contains("[eventpoll]") => DescriptorKind::Queue,
        _ => DescriptorKind::File,
    }
}

/// The descriptors a `/proc/<pid>/fd` directory lists, each with its entry
/// when it leads to a file that can be stat'ed through `/proc`.
fn descriptors_in(
    dir: &str,
) -> io::Result<impl Iterator<Item = (Descriptor, Option<std::fs::DirEntry>)> + use<>> {
    Ok(std::fs::read_dir(dir)?.flatten().filter_map(|entry| {
        let fd = entry.file_name().to_str()?.parse::<i32>().ok()?;
        let target = std::fs::read_link(entry.path()).unwrap_or_default();
        let kind = descriptor_kind(&target);
        // An `anon_inode:` link is an eventfd, a timerfd and the like: an
        // object of the kernel's, not a file anyone else can name.
        let anonymous = target.to_string_lossy().starts_with("anon_inode:");
        let file = (kind == DescriptorKind::File && !anonymous).then_some(entry);
        Some((Descriptor { fd, kind }, file))
    }))
}

/// The device and inode of what `path` leads to.
fn file_id(path: &std::path::Path) -> Option<FileId> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

pub fn in_use(pid: i32) -> Option<InUse> {
    let base = format!("/proc/{pid}");
    let mut directories: Vec<FileId> = ["cwd", "root"]
        .iter()
        .filter_map(|link| file_id(std::path::Path::new(&format!("{base}/{link}"))))
        .collect();
    let mut open: Vec<FileId> = descriptors_in(&format!("{base}/fd"))
        .ok()?
        .filter_map(|(_, file)| file_id(&file?.path()))
        .collect();
    for files in [&mut directories, &mut open] {
        files.sort_unstable();
        files.dedup();
    }
    Some(InUse {
        directories,
        open,
        mapped: mapped_files(&base),
    })
}

/// What `/proc/<pid>` shows mapped from files. `map_files` leads to each
/// file itself; without leave to read it, `maps` names them, and each path is
/// stat'ed for the device `stat` reports, which on a filesystem with
/// subvolumes is not the one `maps` gives.
fn mapped_files(base: &str) -> Vec<FileId> {
    let mut files: Vec<FileId> = match std::fs::read_dir(format!("{base}/map_files")) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| file_id(&entry.path()))
            .collect(),
        Err(_) => Vec::new(),
    };
    if files.is_empty() {
        let backing = super::procmap::backing_files(&format!("{base}/maps")).unwrap_or_default();
        files = backing
            .into_iter()
            .map(|file| {
                // The path is the process's own, so it is read through its root.
                let found = file.path.as_ref().and_then(|path| {
                    file_id(
                        &PathBuf::from(format!("{base}/root"))
                            .join(path.strip_prefix("/").unwrap_or(path)),
                    )
                });
                // A different file at the path is not the one mapped.
                found
                    .filter(|&(_, inode)| inode == file.inode)
                    .unwrap_or((file.dev, file.inode))
            })
            .collect();
    }
    files.sort_unstable();
    files.dedup();
    files
}

pub fn region_count(pid: i32) -> Option<u32> {
    regions(pid).ok().map(|regions| regions.len() as u32)
}

pub fn regions(pid: i32) -> io::Result<Vec<Region>> {
    match pid == crate::process::me() {
        true => super::procmap::regions("/proc/self/maps"),
        false => super::procmap::regions(&format!("/proc/{pid}/maps")),
    }
}

pub fn set_name(name: &std::ffi::CStr) -> io::Result<()> {
    // `/proc/self` is the thread group leader whichever thread asks, where
    // `PR_SET_NAME` would rename only the caller.
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .open("/proc/self/comm")?
        .write_all(name.to_bytes())
}

pub fn audit() -> Audit {
    /// Unset, in both `loginuid` and `sessionid`.
    const UNSET: u32 = u32::MAX;
    let id = |path: &str| {
        let id: u32 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
        (id != UNSET).then_some(id)
    };
    Audit {
        login_uid: id("/proc/self/loginuid"),
        session: id("/proc/self/sessionid"),
    }
}

/// The value of `key` in `/proc/meminfo`, in bytes.
fn meminfo(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_suffix(" kB"))
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_mul(1024)
}

pub fn memory() -> Memory {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    Memory {
        free: meminfo(&text, "MemFree:"),
        active: meminfo(&text, "Active:"),
        inactive: meminfo(&text, "Inactive:"),
        wired: meminfo(&text, "Unevictable:"),
        file_backed: meminfo(&text, "Cached:"),
        anonymous: meminfo(&text, "AnonPages:"),
    }
}

pub fn cpu_ticks() -> CpuTicks {
    let text = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix("cpu "))
        .map(ticks)
        .unwrap_or_default()
}

pub fn cpu_ticks_each() -> Option<Vec<CpuTicks>> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let each = text
        .lines()
        .filter_map(|line| line.strip_prefix("cpu")?.split_once(' '))
        .filter(|(number, _)| !number.is_empty())
        .map(|(_, fields)| ticks(fields))
        .collect();
    Some(each)
}

/// A `/proc/stat` line's `user nice system idle ...`, in that order.
fn ticks(fields: &str) -> CpuTicks {
    let mut fields = fields
        .split_whitespace()
        .map(|field| field.parse::<u64>().unwrap_or(0));
    let mut next = || fields.next().unwrap_or(0);
    CpuTicks {
        user: next(),
        nice: next(),
        system: next(),
        idle: next(),
    }
}

/// Distinct sibling sets in sysfs: one per core, however many threads it runs.
pub fn physical_cores() -> Option<u32> {
    let cores: std::collections::BTreeSet<String> = cpus()?
        .filter_map(|cpu| std::fs::read_to_string(cpu.join("topology/thread_siblings_list")).ok())
        .map(|siblings| siblings.trim().to_string())
        .collect();
    (!cores.is_empty()).then_some(cores.len() as u32)
}

/// Each `cpuN` directory in sysfs.
fn cpus() -> Option<impl Iterator<Item = PathBuf>> {
    let entries = std::fs::read_dir("/sys/devices/system/cpu").ok()?;
    Some(entries.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let index = name.to_str()?.strip_prefix("cpu")?;
        (!index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())).then(|| entry.path())
    }))
}

pub fn cpu_brand() -> Option<String> {
    let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        matches!(key.trim(), "model name" | "Model name" | "Processor")
            .then(|| value.trim().to_string())
    })
}

/// Distinct `physical_package_id`s in sysfs: one per socket.
pub fn packages() -> Option<u32> {
    let packages: std::collections::BTreeSet<String> = cpus()?
        .filter_map(|cpu| std::fs::read_to_string(cpu.join("topology/physical_package_id")).ok())
        .map(|id| id.trim().to_string())
        .collect();
    (!packages.is_empty()).then_some(packages.len() as u32)
}

/// `cpufreq`'s base frequency where the driver knows it (`intel_pstate`), and
/// its highest otherwise; both in kHz.
pub fn cpu_frequency() -> Option<u64> {
    const HZ_PER_KHZ: u64 = 1000;
    let cpufreq = std::path::Path::new("/sys/devices/system/cpu/cpu0/cpufreq");
    ["base_frequency", "cpuinfo_max_freq"]
        .into_iter()
        .find_map(|file| {
            let text = std::fs::read_to_string(cpufreq.join(file)).ok()?;
            text.trim().parse::<u64>().ok()
        })
        .map(|khz| khz * HZ_PER_KHZ)
}

pub fn booted() -> Option<std::time::SystemTime> {
    let seconds = u64::try_from(boot_time()).ok().filter(|&s| s > 0)?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
}

pub fn swap() -> Option<Swap> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    Some(Swap {
        total: meminfo(&text, "SwapTotal:"),
        free: meminfo(&text, "SwapFree:"),
    })
}

/// A process needs both a pid and a task, so whichever runs out first.
pub fn max_processes() -> Option<u32> {
    let limit = |name: &str| {
        let text = std::fs::read_to_string(format!("/proc/sys/kernel/{name}")).ok()?;
        text.trim().parse::<u32>().ok()
    };
    match (limit("threads-max"), limit("pid_max")) {
        (Some(tasks), Some(pids)) => Some(tasks.min(pids)),
        (tasks, pids) => tasks.or(pids),
    }
}

/// systemd's machine id, or D-Bus's where it is not installed.
pub fn host_uuid() -> Option<[u8; 16]> {
    ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .into_iter()
        .find_map(|path| crate::system::parse_uuid(&std::fs::read_to_string(path).ok()?))
}

pub fn peer(fd: RawFd) -> Option<Peer> {
    // SAFETY: `fd` is expected to be an open file descriptor
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let cred = rustix::net::sockopt::socket_peercred(fd).ok()?;
    Some(Peer {
        pid: Some(cred.pid.as_raw_pid()),
        uid: cred.uid.as_raw(),
        gid: cred.gid.as_raw(),
    })
}

pub fn fd_path(fd: RawFd) -> Option<PathBuf> {
    Some(PathBuf::from(format!("/proc/self/fd/{fd}")))
}

pub fn fd_target(fd: RawFd) -> Option<PathBuf> {
    std::fs::read_link(fd_path(fd)?).ok()
}

// Case-folding directories (ext4 and f2fs `casefold`) are opted into one
// by one and not detected here.
pub fn folds_case(_directory: &std::ffi::CStr) -> bool {
    false
}

pub fn full_path(_: &std::path::Path) -> io::Result<std::path::PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn reflink(source: &std::path::Path, dest: &std::path::Path) -> io::Result<()> {
    use libc::os::fd::AsRawFd;
    // `_IOW(0x94, 9, int)`, from <linux/fs.h>.
    const FICLONE: u32 = 0x4004_9409;
    let from = std::fs::File::open(source)?;
    let to = std::fs::File::create_new(dest)?;
    // SAFETY: two descriptors this function owns; FICLONE takes the source
    // descriptor by value.
    if unsafe { libc::ioctl(to.as_raw_fd(), FICLONE as _, from.as_raw_fd()) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    libc::os::fs::remove_file(dest)?;
    Err(error)
}

pub fn reserve(fd: RawFd, offset: libc::off_t, length: libc::off_t) -> io::Result<()> {
    // SAFETY: takes no pointer.
    match unsafe { libc::fallocate(fd, libc::FALLOC_FL_KEEP_SIZE, offset, length) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn errno_location() -> *mut libc::c_int {
    // SAFETY: takes no argument and returns this thread's own slot.
    unsafe { libc::__errno_location() }
}

fn xattr_result(rc: libc::ssize_t) -> io::Result<usize> {
    usize::try_from(rc).map_err(|_| io::Error::last_os_error())
}

pub fn xattr_get_fd(fd: RawFd, name: &std::ffi::CStr, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: a NUL-terminated name and a buffer of its own length.
    xattr_result(unsafe { libc::fgetxattr(fd, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) })
}

pub fn xattr_get_path(
    path: &std::ffi::CStr,
    name: &std::ffi::CStr,
    buf: &mut [u8],
    follow: bool,
) -> io::Result<usize> {
    let get = if follow {
        libc::getxattr
    } else {
        libc::lgetxattr
    };
    // SAFETY: NUL-terminated strings and a buffer of its own length.
    xattr_result(unsafe {
        get(
            path.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    })
}

fn xattr_status(rc: libc::c_int) -> io::Result<()> {
    match rc {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn xattr_set_fd(fd: RawFd, name: &std::ffi::CStr, value: &[u8]) -> io::Result<()> {
    // SAFETY: a NUL-terminated name and the value's own bytes.
    xattr_status(unsafe {
        libc::fsetxattr(fd, name.as_ptr(), value.as_ptr().cast(), value.len(), 0)
    })
}

pub fn xattr_set_path(
    path: &std::ffi::CStr,
    name: &std::ffi::CStr,
    value: &[u8],
    follow: bool,
) -> io::Result<()> {
    let set = if follow {
        libc::setxattr
    } else {
        libc::lsetxattr
    };
    // SAFETY: NUL-terminated strings and the value's own bytes.
    xattr_status(unsafe {
        set(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    })
}

pub fn xattr_remove_fd(fd: RawFd, name: &std::ffi::CStr) -> io::Result<()> {
    // SAFETY: a NUL-terminated name.
    xattr_status(unsafe { libc::fremovexattr(fd, name.as_ptr()) })
}

pub fn xattr_remove_path(
    path: &std::ffi::CStr,
    name: &std::ffi::CStr,
    follow: bool,
) -> io::Result<()> {
    let remove = if follow {
        libc::removexattr
    } else {
        libc::lremovexattr
    };
    // SAFETY: NUL-terminated strings.
    xattr_status(unsafe { remove(path.as_ptr(), name.as_ptr()) })
}

pub fn xattr_is_missing(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ENODATA)
}

pub fn hardware_address(name: &std::ffi::CStr) -> Option<[u8; 6]> {
    let path = std::path::Path::new("/sys/class/net")
        .join(name.to_str().ok()?)
        .join("address");
    let text = std::fs::read_to_string(path).ok()?;
    let octets: Vec<u8> = text
        .trim()
        .split(':')
        .map(|octet| u8::from_str_radix(octet, 16))
        .collect::<Result<_, _>>()
        .ok()?;
    octets.try_into().ok()
}

/// What `/sys/class/net/<name>` says carries the interface.
pub fn link_medium(name: &std::ffi::CStr) -> Option<crate::net::Link> {
    use crate::net::Link;
    let dir = std::path::Path::new("/sys/class/net").join(name.to_str().ok()?);
    if dir.join("wireless").exists() || dir.join("phy80211").exists() {
        return Some(Link::Wifi);
    }
    let uevent = std::fs::read_to_string(dir.join("uevent")).unwrap_or_default();
    if uevent.lines().any(|line| line == "DEVTYPE=wwan") {
        return Some(Link::Cellular);
    }
    // Bridges, veths and the like frame as Ethernet too, but only hardware
    // has a `device`; tunnels and PPP are other ARPHRD kinds.
    let kind = std::fs::read_to_string(dir.join("type")).ok()?;
    (kind.trim() == "1" && dir.join("device").exists()).then_some(Link::Wired)
}

/// Asahi's `PR_{GET,SET}_MEM_MODEL`, which upstream `<linux/prctl.h>` lacks.
const PR_GET_MEM_MODEL: libc::c_int = 0x6d4d_444c;
const PR_SET_MEM_MODEL: libc::c_int = 0x4d4d_444c;
const PR_SET_MEM_MODEL_TSO: libc::c_ulong = 1;

/// Pages are the granule here.
pub fn protection_granule() -> Option<u64> {
    None
}

pub fn enter_total_store_order() -> bool {
    const UNUSED: libc::c_ulong = 0;
    // SAFETY: neither option reads or writes memory.
    let set = unsafe {
        libc::prctl(
            PR_SET_MEM_MODEL,
            PR_SET_MEM_MODEL_TSO,
            UNUSED,
            UNUSED,
            UNUSED,
        )
    };
    // A kernel may grant a stricter model than asked for, so read back what it set.
    // SAFETY: as above.
    let model = unsafe { libc::prctl(PR_GET_MEM_MODEL, UNUSED, UNUSED, UNUSED, UNUSED) };
    set == 0 && model as libc::c_ulong == PR_SET_MEM_MODEL_TSO
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use super::*;

    /// A `status` with a different figure in every field, so that a sum which
    /// takes a wrong one cannot come out right.
    const STATUS: &str = "\
Name:\tguest
VmPeak:\t    9000 kB
VmSize:\t    8000 kB
VmHWM:\t    1200 kB
VmRSS:\t    1110 kB
RssAnon:\t     600 kB
RssFile:\t     500 kB
RssShmem:\t      10 kB
VmPTE:\t      40 kB
VmSwap:\t       0 kB
HugetlbPages:\t       0 kB
";

    #[test]
    fn file_pages_are_resident_and_not_charged() {
        assert_eq!(
            footprint_from(STATUS),
            Footprint {
                virtual_size: 8000 * 1024,
                resident_size: 1110 * 1024,
                resident_peak: 1200 * 1024,
                phys_footprint: 650 * 1024,
            }
        );
        let more_files = STATUS
            .replace("1110 kB", "2110 kB")
            .replace(" 500 kB", "1500 kB");
        let more = footprint_from(&more_files);
        assert_eq!(more.resident_size, 2110 * 1024);
        assert_eq!(more.phys_footprint, 650 * 1024);
    }

    #[test]
    fn swapping_memory_out_moves_it_from_resident_and_leaves_the_charge() {
        let swapped = STATUS
            .replace("1110 kB", "810 kB")
            .replace(" 600 kB", " 300 kB")
            .replace("VmSwap:\t       0 kB", "VmSwap:\t     300 kB");
        let (before, after) = (footprint_from(STATUS), footprint_from(&swapped));
        assert_eq!(after.resident_size, before.resident_size - 300 * 1024);
        assert_eq!(after.phys_footprint, before.phys_footprint);
    }

    /// A zombie's `status` has none of the memory fields.
    #[test]
    fn a_status_without_memory_fields_reads_zero() {
        assert_eq!(
            footprint_from("Name:\tgone\nState:\tZ (zombie)\n"),
            Footprint::default()
        );
    }

    /// The kernel's own figures: a touched shared object is charged, and the
    /// clean pages of a file are not.
    #[test]
    fn a_shared_object_is_charged_and_a_clean_file_is_not() {
        const LEN: usize = 64 << 20;
        /// Other tests allocate and free meanwhile, by far less than this.
        const MARGIN: u64 = LEN as u64 / 4;

        let charged_for = |fd: RawFd| {
            let before = footprint(crate::process::me()).unwrap();
            // SAFETY: a new mapping of `LEN` bytes of a live descriptor.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    LEN,
                    libc::PROT_READ,
                    libc::MAP_SHARED | libc::MAP_POPULATE,
                    fd,
                    0,
                )
            };
            assert_ne!(base, libc::MAP_FAILED);
            let after = footprint(crate::process::me()).unwrap();
            // SAFETY: the mapping just made, which nothing refers to.
            unsafe { libc::munmap(base, LEN) };
            assert!(
                after.resident_size > before.resident_size + LEN as u64 - MARGIN,
                "the mapping is resident"
            );
            after.phys_footprint.saturating_sub(before.phys_footprint)
        };

        let object = crate::memory::object(LEN as u64).unwrap();
        assert!(charged_for(object.as_raw_fd()) > LEN as u64 - MARGIN);

        // Beside the test binary, because the temporary directory may be a
        // tmpfs, whose files are shared memory to the kernel.
        let path = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("starnix-footprint-{}", std::process::id()));
        std::fs::write(&path, vec![1u8; LEN]).unwrap();
        let file = std::fs::File::open(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(charged_for(file.unwrap().as_raw_fd()) < MARGIN);
    }

    #[test]
    fn proc_pid_stat_reads_self_fields() {
        let stat = Stat::read("/proc/self/stat").unwrap();
        // SAFETY: these calls only inspect the current process.
        assert_eq!(stat.ppid, unsafe { libc::getppid() });
        assert_eq!(stat.pgrp, unsafe { libc::getpgrp() });
        assert_eq!(stat.session, unsafe { libc::getsid(0) });
        assert!(matches!(stat.state, State::Running | State::Sleeping));
        assert!(stat.num_threads >= 1);
        assert!(stat.starttime > 0);
        assert!((-20..=19).contains(&stat.nice));
    }

    #[test]
    fn proc_tid_stat_reads_a_thread() {
        let pid = crate::process::me();
        let (tid_tx, tid_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("stat-tid".into())
            .spawn(move || {
                let tid = rustix::thread::gettid().as_raw_nonzero().get();
                tid_tx.send(tid).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        let tid = tid_rx.recv().unwrap();
        let stat = Stat::read(&format!("/proc/self/task/{tid}/stat")).unwrap();
        let thread = super::thread(pid, tid).unwrap();

        assert_eq!(thread.tid, tid);
        assert_eq!(thread.name, "stat-tid");
        assert!(stat.starttime > 0);
        assert_eq!(thread.nice, stat.nice as i32);
        release_tx.send(()).unwrap();
        worker.join().unwrap();
    }
}
