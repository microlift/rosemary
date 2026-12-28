use libc::os::error::ErrorExt;
use std::ffi::{CString, c_int, c_void};
use std::path::Path;

use starnix::files::{NamedFile, Object, OpenDescriptor};
use starnix::process::DescriptorKind;

use crate::stat::{Stat, Timespec};

const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDTASKALLINFO: c_int = 2;
const PROC_PIDTBSDINFO: c_int = 3;
const PROC_PIDTASKINFO: c_int = 4;
const PROC_PIDREGIONINFO: c_int = 7;
const PROC_PIDREGIONPATHINFO: c_int = 8;
const PROC_PIDVNODEPATHINFO: c_int = 9;
const PROC_PIDLISTFILEPORTS: c_int = 14;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcFdInfo {
    fd: i32,
    kind: u32,
}

const FDTYPE_VNODE: u32 = 1;
const FDTYPE_SOCKET: u32 = 2;
const FDTYPE_KQUEUE: u32 = 5;
const FDTYPE_PIPE: u32 = 6;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcTaskInfo {
    virtual_size: u64,
    resident_size: u64,
    total_user: u64,
    total_system: u64,
    threads_user: u64,
    threads_system: u64,
    policy: i32,
    faults: i32,
    pageins: i32,
    cow_faults: i32,
    messages_sent: i32,
    messages_received: i32,
    syscalls_mach: i32,
    syscalls_unix: i32,
    context_switches: i32,
    threadnum: i32,
    numrunning: i32,
    priority: i32,
}

const _: () = {
    assert!(size_of::<ProcFdInfo>() == 8);
    assert!(size_of::<ProcTaskInfo>() == 96);
};

/// `pid`'s descriptors, as `proc_fdinfo` records.
fn open_descriptors(pid: i32) -> std::io::Result<Vec<ProcFdInfo>> {
    Ok(starnix::process::descriptors_of(pid)?
        .into_iter()
        .map(|entry| ProcFdInfo {
            fd: entry.fd,
            kind: match entry.kind {
                DescriptorKind::File => FDTYPE_VNODE,
                DescriptorKind::Socket => FDTYPE_SOCKET,
                DescriptorKind::Pipe => FDTYPE_PIPE,
                DescriptorKind::Queue => FDTYPE_KQUEUE,
            },
        })
        .collect())
}

/// `PROC_PIDLISTFDS`.
///
/// # Safety
///
/// `buffer` is null or writable for `size` bytes.
unsafe fn list_descriptors(pid: i32, buffer: *mut c_void, size: c_int) -> c_int {
    let fds = match open_descriptors(pid) {
        Ok(fds) => fds,
        Err(error) => {
            crate::errno::set(error.errno().unwrap_or(libc::EIO));
            return 0;
        }
    };
    if buffer.is_null() {
        return (fds.len() * size_of::<ProcFdInfo>()) as c_int;
    }
    let room = (size as usize / size_of::<ProcFdInfo>()).min(fds.len());
    // SAFETY: `room` entries fit in what the caller said it has, and the two
    // do not overlap.
    unsafe { std::ptr::copy_nonoverlapping(fds.as_ptr(), buffer.cast::<ProcFdInfo>(), room) };
    (room * size_of::<ProcFdInfo>()) as c_int
}

/// `struct in_sockinfo`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InSockInfo {
    insi_fport: i32,
    insi_lport: i32,
    insi_gencnt: u64,
    insi_flags: u32,
    insi_flow: u32,
    insi_vflag: u8,
    insi_ip_ttl: u8,
    rfu_1: u32,
    insi_faddr: [u8; 16],
    insi_laddr: [u8; 16],
    insi_v4_v6: [u32; 4],
}

/// `struct tcp_sockinfo`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TcpSockInfo {
    tcpsi_ini: InSockInfo,
    tcpsi_state: i32,
    tcpsi_timer: [i32; 4],
    tcpsi_mss: i32,
    tcpsi_flags: u32,
    rfu_1: u32,
    tcpsi_tp: u64,
}

/// `SOCK_MAXADDRLEN`.
const SOCK_MAXADDRLEN: usize = 255;

/// `struct un_sockinfo`, whose addresses are each a `struct sockaddr_un`.
#[repr(C)]
#[derive(Clone, Copy)]
struct UnSockInfo {
    unsi_conn_so: u64,
    unsi_conn_pcb: u64,
    unsi_addr: [u8; SOCK_MAXADDRLEN],
    unsi_caddr: [u8; SOCK_MAXADDRLEN],
}

/// The protocol part of `struct socket_info`.
#[repr(C)]
#[derive(Clone, Copy)]
union ProtocolInfo {
    pri_tcp: TcpSockInfo,
    pri_un: UnSockInfo,
}

/// `struct proc_fileinfo`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

/// The kernel's form of the access mode, which `fi_openflags` has.
const FREAD: u32 = 1;
const FWRITE: u32 = 2;
/// A bit of `fi_status`.
const PROC_FP_CLEXEC: u32 = 2;

/// `struct socket_info`, as `struct socket_fdinfo` holds it.
#[repr(C)]
#[derive(Clone, Copy)]
struct SocketFdInfo {
    pfi: ProcFileInfo,
    soi_stat: VinfoStat,
    soi_so: u64,
    soi_pcb: u64,
    soi_type: i32,
    soi_protocol: i32,
    soi_family: i32,
    soi_options_to_buffers: [u32; 17],
    soi_kind: i32,
    rfu_1: u32,
    soi_proto: ProtocolInfo,
}

const _: () = {
    assert!(size_of::<InSockInfo>() == 80);
    assert!(size_of::<TcpSockInfo>() == 120);
    assert!(std::mem::offset_of!(SocketFdInfo, soi_kind) == 24 + 232);
    assert!(size_of::<SocketFdInfo>() == 792);
};

/// Flavours of `proc_pidfdinfo`.
const PROC_PIDFDVNODEINFO: c_int = 1;
const PROC_PIDFDVNODEPATHINFO: c_int = 2;
const PROC_PIDFDSOCKETINFO: c_int = 3;
const PROC_PIDFDPIPEINFO: c_int = 6;
const PROC_PIDFDKQUEUEINFO: c_int = 7;
/// `SOCKINFO_IN`, `SOCKINFO_TCP` and `SOCKINFO_UN`.
const SOCKINFO_IN: i32 = 1;
const SOCKINFO_TCP: i32 = 2;
const SOCKINFO_UN: i32 = 3;
/// `INI_IPV4` and `INI_IPV6`.
const INI_IPV4: u8 = 1;
const INI_IPV6: u8 = 2;
/// Darwin's `AF_UNIX`, `AF_INET`, `AF_INET6`, `SOCK_STREAM` and `SOCK_DGRAM`.
const AF_UNIX: i32 = 1;
const AF_INET: i32 = 2;
const AF_INET6: i32 = 30;
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
/// `IPPROTO_TCP` and `IPPROTO_UDP`.
const IPPROTO_TCP: i32 = 6;
const IPPROTO_UDP: i32 = 17;

/// What every socket's record says.
///
/// FIXME (ACCURACY): the buffers' sizes, the options, the state and
/// `PROC_FP_CLEXEC` are left zero: no host but macOS says them.
fn socket_header(handle: u64) -> SocketFdInfo {
    // SAFETY: plain data, valid when zeroed.
    let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
    info.pfi.fi_type = FDTYPE_SOCKET as i32;
    // Every socket is open both ways.
    info.pfi.fi_openflags = FREAD | FWRITE;
    // A host has one identity for a socket, where XNU gives two addresses.
    info.soi_so = handle;
    info.soi_pcb = handle;
    info
}

fn unix_socket_record(socket: &starnix::socket::UnixSocket) -> SocketFdInfo {
    let mut info = socket_header(socket.handle);
    info.soi_family = AF_UNIX;
    // `SOCK_*` has the same values on every host.
    info.soi_type = socket.kind;
    info.soi_kind = SOCKINFO_UN;
    info.soi_proto.pri_un = UnSockInfo {
        unsi_conn_so: socket.peer,
        unsi_conn_pcb: socket.peer,
        unsi_addr: unix_address(&socket.path),
        unsi_caddr: unix_address(&socket.peer_path),
    };
    info
}

/// A `struct sockaddr_un` naming what the host calls `path`, zeroed for a
/// socket without a name.
fn unix_address(path: &[u8]) -> [u8; SOCK_MAXADDRLEN] {
    /// `sun_len` and `sun_family`.
    const HEADER: usize = 2;
    let mut address = [0; SOCK_MAXADDRLEN];
    if path.is_empty() {
        return address;
    }
    let path = crate::sockpath::to_guest(path).unwrap_or_else(|| path.to_vec());
    // The last byte stays the terminator.
    let length = path.len().min(SOCK_MAXADDRLEN - HEADER - 1);
    address[0] = (HEADER + length) as u8;
    address[1] = AF_UNIX as u8;
    address[HEADER..HEADER + length].copy_from_slice(&path[..length]);
    address
}

fn socket_record(socket: &starnix::socket::InternetSocket) -> SocketFdInfo {
    use starnix::socket::TcpState;
    use std::net::{IpAddr, SocketAddr};
    // `in4in6_addr` holds an IPv4 address in its last word.
    let address = |end: SocketAddr| match end.ip() {
        IpAddr::V4(v4) => (u128::from(u32::from(v4))).to_be_bytes(),
        IpAddr::V6(v6) => v6.octets(),
    };
    let port = |end: SocketAddr| i32::from(end.port().to_be());
    let mut info = socket_header(socket.handle);
    info.soi_family = if socket.v6 { AF_INET6 } else { AF_INET };
    (info.soi_type, info.soi_protocol, info.soi_kind) = match socket.tcp {
        Some(_) => (SOCK_STREAM, IPPROTO_TCP, SOCKINFO_TCP),
        None => (SOCK_DGRAM, IPPROTO_UDP, SOCKINFO_IN),
    };
    let ini = InSockInfo {
        insi_fport: port(socket.remote),
        insi_lport: port(socket.local),
        insi_vflag: if socket.local.is_ipv4() {
            INI_IPV4
        } else {
            INI_IPV6
        },
        insi_faddr: address(socket.remote),
        insi_laddr: address(socket.local),
        ..InSockInfo::default()
    };
    let mut tcp = TcpSockInfo {
        tcpsi_ini: ini,
        ..TcpSockInfo::default()
    };
    if let Some(state) = socket.tcp {
        // `TSI_S_*`.
        tcp.tcpsi_state = match state {
            TcpState::Closed => 0,
            TcpState::Listen => 1,
            TcpState::SynSent => 2,
            TcpState::SynReceived => 3,
            TcpState::Established => 4,
            TcpState::CloseWait => 5,
            TcpState::FinWait1 => 6,
            TcpState::Closing => 7,
            TcpState::LastAck => 8,
            TcpState::FinWait2 => 9,
            TcpState::TimeWait => 10,
        };
    }
    info.soi_proto.pri_tcp = tcp;
    info
}

/// `struct vinfo_stat`: `struct stat` with its device and link count narrower
/// and its `st_rdev` moved to the end.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VinfoStat {
    vst_dev: u32,
    vst_mode: u16,
    vst_nlink: u16,
    vst_ino: u64,
    vst_uid: u32,
    vst_gid: u32,
    vst_atime: Timespec,
    vst_mtime: Timespec,
    vst_ctime: Timespec,
    vst_birthtime: Timespec,
    vst_size: i64,
    vst_blocks: i64,
    vst_blksize: i32,
    vst_flags: u32,
    vst_gen: u32,
    vst_rdev: u32,
    vst_qspare: [i64; 2],
}

impl From<Stat> for VinfoStat {
    fn from(stat: Stat) -> VinfoStat {
        VinfoStat {
            vst_dev: stat.dev as u32,
            vst_mode: stat.mode,
            vst_nlink: stat.nlink,
            vst_ino: stat.ino,
            vst_uid: stat.uid,
            vst_gid: stat.gid,
            vst_atime: stat.atime,
            vst_mtime: stat.mtime,
            vst_ctime: stat.ctime,
            vst_birthtime: stat.birthtime,
            vst_size: stat.size,
            vst_blocks: stat.blocks,
            vst_blksize: stat.blksize,
            vst_flags: stat.flags,
            vst_gen: stat.generation,
            vst_rdev: stat.rdev as u32,
            vst_qspare: stat.qspare,
        }
    }
}

/// `MAXPATHLEN`.
const MAXPATHLEN: usize = 1024;

/// `struct vnode_info_path`, with the `struct vnode_info` it starts with.
#[repr(C)]
#[derive(Clone, Copy)]
struct VnodeInfoPath {
    vi_stat: VinfoStat,
    vi_type: i32,
    vi_pad: i32,
    vi_fsid: [i32; 2],
    vip_path: [u8; MAXPATHLEN],
}

/// `struct vnode_fdinfowithpath`; `struct vnode_fdinfo` is all but its path.
#[repr(C)]
#[derive(Clone, Copy)]
struct VnodeFdInfo {
    pfi: ProcFileInfo,
    pvip: VnodeInfoPath,
}

/// `struct pipe_fdinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct PipeFdInfo {
    pfi: ProcFileInfo,
    pipe_stat: VinfoStat,
    pipe_handle: u64,
    pipe_peerhandle: u64,
    pipe_status: i32,
    rfu_1: i32,
}

/// `struct kqueue_fdinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct KqueueFdInfo {
    pfi: ProcFileInfo,
    kq_stat: VinfoStat,
    kq_state: u32,
    rfu_1: u32,
}

/// `struct proc_vnodepathinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcVnodePathInfo {
    pvi_cdir: VnodeInfoPath,
    pvi_rdir: VnodeInfoPath,
}

/// `struct proc_regioninfo`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcRegionInfo {
    pri_protection: u32,
    pri_max_protection: u32,
    pri_inheritance: u32,
    pri_flags: u32,
    pri_offset: u64,
    pri_behavior: u32,
    pri_user_wired_count: u32,
    pri_user_tag: u32,
    pri_pages_resident: u32,
    pri_pages_shared_now_private: u32,
    pri_pages_swapped_out: u32,
    pri_pages_dirtied: u32,
    pri_ref_count: u32,
    pri_shadow_depth: u32,
    pri_share_mode: u32,
    pri_private_pages_resident: u32,
    pri_shared_pages_resident: u32,
    pri_obj_id: u32,
    pri_depth: u32,
    pri_address: u64,
    pri_size: u64,
}

/// `struct proc_regionwithpathinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcRegionWithPathInfo {
    prp_prinfo: ProcRegionInfo,
    prp_vip: VnodeInfoPath,
}

const _: () = {
    assert!(size_of::<VinfoStat>() == 136);
    assert!(size_of::<VnodeInfoPath>() == 1176);
    assert!(size_of::<VnodeFdInfo>() == 1200);
    assert!(size_of::<PipeFdInfo>() == 184);
    assert!(size_of::<KqueueFdInfo>() == 168);
    assert!(size_of::<ProcVnodePathInfo>() == 2352);
    assert!(size_of::<ProcRegionInfo>() == 96);
    assert!(size_of::<ProcRegionWithPathInfo>() == 1272);
};

/// `enum vtype` for a file of `mode`.
fn vnode_type(mode: u16) -> i32 {
    match libc::mode_t::from(mode) & libc::S_IFMT {
        libc::S_IFREG => 1,
        libc::S_IFDIR => 2,
        libc::S_IFBLK => 3,
        libc::S_IFCHR => 4,
        libc::S_IFLNK => 5,
        libc::S_IFSOCK => 6,
        libc::S_IFIFO => 7,
        _ => 0,
    }
}

/// `file` as the guest is to see it. A file with no name in the guest's tree
/// has an empty path, as one whose name XNU has lost does.
fn vnode_record(stat: &libc::stat, path: Option<&Path>) -> VnodeInfoPath {
    let host = path.and_then(|path| CString::new(path.as_os_str().as_encoded_bytes()).ok());
    let stat = match &host {
        Some(host) => crate::stat::as_seen(stat, crate::stat::Found::Path(host, true)),
        None => crate::stat::from_host(stat),
    };
    let mut record = VnodeInfoPath {
        vi_stat: stat.into(),
        vi_type: vnode_type(stat.mode),
        vi_pad: 0,
        // FIXME (ACCURACY): the second word is the filesystem's type number,
        // which hosts do not number alike.
        vi_fsid: [stat.dev, 0],
        vip_path: [0; MAXPATHLEN],
    };
    if let Some(guest) = host.and_then(|host| crate::stat::guest_path(&host)) {
        // XNU keeps as much as fits, terminated.
        let length = guest.as_bytes().len().min(MAXPATHLEN - 1);
        record.vip_path[..length].copy_from_slice(&guest.as_bytes()[..length]);
    }
    record
}

/// The record that stands for no vnode.
const NO_VNODE: VnodeInfoPath = VnodeInfoPath {
    // SAFETY: plain data, valid when zeroed.
    vi_stat: unsafe { std::mem::zeroed() },
    vi_type: 0,
    vi_pad: 0,
    vi_fsid: [0; 2],
    vip_path: [0; MAXPATHLEN],
};

/// FIXME (ACCURACY): `PROC_FP_SHARED` is never set, and guards are not
/// reported.
fn file_record(open: &OpenDescriptor, kind: u32) -> ProcFileInfo {
    let access = |granted, bit| if granted { bit } else { 0 };
    ProcFileInfo {
        fi_openflags: crate::fcntl::flags_to_guest(open.flags) as u32
            | access(open.read, FREAD)
            | access(open.write, FWRITE),
        fi_status: access(open.close_on_exec, PROC_FP_CLEXEC),
        fi_offset: open.offset,
        fi_type: kind as i32,
        fi_guardflags: 0,
    }
}

/// `PROC_PIDVNODEPATHINFO`.
fn directories_record(pid: i32) -> std::io::Result<ProcVnodePathInfo> {
    let directories = starnix::files::directories(pid)?;
    let record = |file: &NamedFile| vnode_record(&file.stat, file.path.as_deref());
    Ok(ProcVnodePathInfo {
        pvi_cdir: record(&directories.working),
        pvi_rdir: directories.root.as_ref().map_or(NO_VNODE, record),
    })
}

/// `PROC_PIDREGIONPATHINFO`, for the region at or after `address`.
///
/// FIXME (ACCURACY): the maximum protection is given as the current one, and
/// the page counts and the VM object's facts are left zero: hosts other than
/// macOS do not say them.
fn region_record(pid: i32, address: u64) -> std::io::Result<ProcRegionWithPathInfo> {
    const VM_PROT_READ: u32 = 1;
    const VM_PROT_WRITE: u32 = 2;
    const VM_PROT_EXECUTE: u32 = 4;
    const SM_PRIVATE: u32 = 2;
    const SM_SHARED: u32 = 4;
    let mapping = starnix::files::mapping(pid, address)?
        // XNU's answer past the last region.
        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let region = mapping.region;
    let access = |granted, bit| if granted { bit } else { 0 };
    let protection = access(region.read, VM_PROT_READ)
        | access(region.write, VM_PROT_WRITE)
        | access(region.execute, VM_PROT_EXECUTE);
    Ok(ProcRegionWithPathInfo {
        prp_prinfo: ProcRegionInfo {
            pri_protection: protection,
            pri_max_protection: protection,
            pri_offset: region.offset,
            pri_share_mode: if region.shared { SM_SHARED } else { SM_PRIVATE },
            pri_address: region.start,
            pri_size: region.end - region.start,
            ..ProcRegionInfo::default()
        },
        prp_vip: mapping.file.as_ref().map_or(NO_VNODE, |file| {
            vnode_record(&file.stat, file.path.as_deref())
        }),
    })
}

/// Fails the call with what the host said.
fn refuse(error: &std::io::Error) -> c_int {
    crate::errno::set(error.errno().unwrap_or(match error.kind() {
        std::io::ErrorKind::Unsupported => libc::ENOTSUP,
        _ => libc::EIO,
    }));
    0
}

/// The record of the socket `fd` is in `pid`.
fn describe_socket(pid: i32, fd: c_int) -> std::io::Result<SocketFdInfo> {
    if let Some(socket) = starnix::socket::internet(pid, fd) {
        return Ok(socket_record(&socket));
    }
    if let Some(socket) = starnix::socket::unix(pid, fd) {
        return Ok(unix_socket_record(&socket));
    }
    let is_socket = open_descriptors(pid)?
        .iter()
        .any(|entry| entry.fd == fd && entry.kind == FDTYPE_SOCKET);
    // A socket of another family has nothing here to describe it.
    Err(std::io::Error::from_raw_os_error(match is_socket {
        true => libc::ENOTSUP,
        false => libc::EBADF,
    }))
}

/// `int proc_pidfdinfo(int pid, int fd, int flavor, void *buffer, int
/// buffersize)`: bytes written, for a descriptor of a guest.
///
/// # Safety
///
/// `buffer` is null or writable for `size` bytes.
pub unsafe extern "C" fn proc_pidfdinfo(
    pid: c_int,
    fd: c_int,
    flavor: c_int,
    buffer: *mut c_void,
    size: c_int,
) -> c_int {
    let pid = if pid == 0 {
        crate::process::host_self()
    } else {
        crate::process::host_pid(pid)
    };
    if !crate::process::visible(pid) {
        crate::errno::set(libc::ESRCH);
        return 0;
    }
    let kind = match flavor {
        PROC_PIDFDVNODEINFO | PROC_PIDFDVNODEPATHINFO => DescriptorKind::File,
        PROC_PIDFDPIPEINFO => DescriptorKind::Pipe,
        PROC_PIDFDKQUEUEINFO => DescriptorKind::Queue,
        PROC_PIDFDSOCKETINFO => {
            return match describe_socket(pid, fd) {
                // SAFETY: the caller's buffer.
                Ok(record) => unsafe { copy_record(record, buffer, size) },
                Err(error) => refuse(&error),
            };
        }
        _ => {
            eprintln!("rosemary: proc_pidfdinfo: flavor {flavor} is not implemented");
            crate::errno::set(libc::ENOTSUP);
            return 0;
        }
    };
    let open = match starnix::files::descriptor(pid, fd, kind) {
        Ok(open) => open,
        Err(error) => return refuse(&error),
    };
    match &open.object {
        Object::File { path } => {
            let record = VnodeFdInfo {
                pfi: file_record(&open, FDTYPE_VNODE),
                pvip: vnode_record(&open.stat, path.as_deref()),
            };
            let length = match flavor {
                PROC_PIDFDVNODEINFO => std::mem::offset_of!(VnodeFdInfo, pvip.vip_path),
                _ => size_of::<VnodeFdInfo>(),
            };
            // SAFETY: the caller's buffer, and no more than the record.
            unsafe { copy_start(&record, length, buffer, size) }
        }
        &Object::Pipe { handle, peer } => {
            let record = PipeFdInfo {
                pfi: file_record(&open, FDTYPE_PIPE),
                pipe_stat: crate::stat::from_host(&open.stat).into(),
                pipe_handle: handle,
                pipe_peerhandle: peer,
                pipe_status: 0,
                rfu_1: 0,
            };
            // SAFETY: the caller's buffer.
            unsafe { copy_record(record, buffer, size) }
        }
        &Object::Queue { state } => {
            let record = KqueueFdInfo {
                pfi: file_record(&open, FDTYPE_KQUEUE),
                kq_stat: crate::stat::from_host(&open.stat).into(),
                kq_state: state,
                rfu_1: 0,
            };
            // SAFETY: the caller's buffer.
            unsafe { copy_record(record, buffer, size) }
        }
    }
}

/// The flavours whose answers come from the host's view of `pid`, a guest.
///
/// # Safety
///
/// `buffer` is null or writable for `size` bytes.
unsafe fn host_view(
    pid: i32,
    flavor: c_int,
    address: u64,
    buffer: *mut c_void,
    size: c_int,
) -> c_int {
    if !crate::process::visible(pid) {
        crate::errno::set(libc::ESRCH);
        return 0;
    }
    match flavor {
        // SAFETY: the caller's buffer.
        PROC_PIDLISTFDS => unsafe { list_descriptors(pid, buffer, size) },
        PROC_PIDVNODEPATHINFO => match directories_record(pid) {
            // SAFETY: the caller's buffer.
            Ok(record) => unsafe { copy_record(record, buffer, size) },
            Err(error) => refuse(&error),
        },
        PROC_PIDREGIONINFO => match region_record(pid, address) {
            // SAFETY: the caller's buffer.
            Ok(record) => unsafe { copy_record(record.prp_prinfo, buffer, size) },
            Err(error) => refuse(&error),
        },
        PROC_PIDREGIONPATHINFO => match region_record(pid, address) {
            // SAFETY: the caller's buffer.
            Ok(record) => unsafe { copy_record(record, buffer, size) },
            Err(error) => refuse(&error),
        },
        // FIXME (ACCURACY): a guest's fileports live in its own port space,
        // which nothing outside it can list.
        PROC_PIDLISTFILEPORTS => 0,
        _ => {
            crate::errno::set(libc::EINVAL);
            0
        }
    }
}

pub unsafe extern "C" fn proc_pidinfo(
    pid: c_int,
    flavor: c_int,
    arg: u64,
    buffer: *mut c_void,
    size: c_int,
) -> c_int {
    let me = crate::process::host_self();
    let pid = if pid == 0 {
        me
    } else {
        crate::process::host_pid(pid)
    };
    if size < 0 {
        crate::errno::set(libc::EINVAL);
        return 0;
    }
    // Another guest's task and BSD records come from the process server, and
    // its descriptors from the host, which knows nothing of guests.
    if pid != me {
        return match flavor {
            // SAFETY: the caller's buffer, as for this process below.
            PROC_PIDTASKINFO | PROC_PIDTBSDINFO | PROC_PIDTASKALLINFO => unsafe {
                other_process_info(pid, flavor, buffer, size)
            },
            // SAFETY: as above.
            _ => unsafe { host_view(pid, flavor, arg, buffer, size) },
        };
    }
    match flavor {
        // SAFETY: the caller's buffer.
        PROC_PIDTBSDINFO | PROC_PIDTASKALLINFO => unsafe {
            other_process_info(pid, flavor, buffer, size)
        },
        PROC_PIDTASKINFO => {
            let wanted = size_of::<ProcTaskInfo>() as c_int;
            if buffer.is_null() {
                return wanted;
            }
            if size < wanted {
                crate::errno::set(libc::ENOMEM);
                return 0;
            }
            let Some(info) = crate::process::usage(pid).map(|usage| task_record(&usage)) else {
                crate::errno::set(libc::ESRCH);
                return 0;
            };
            // SAFETY: the caller's buffer has room for the structure.
            unsafe { buffer.cast::<ProcTaskInfo>().write_unaligned(info) };
            wanted
        }
        // SAFETY: the caller's buffer.
        _ => unsafe { host_view(pid, flavor, arg, buffer, size) },
    }
}

pub unsafe extern "C" fn proc_name(pid: c_int, buffer: *mut c_void, size: u32) -> c_int {
    // A guest's name is its guest executable's, whichever process asks.
    if let Some(process) = crate::process::describe(pid) {
        // SAFETY: the caller's buffer.
        return unsafe { copy_name(process.command(), buffer, size) };
    }
    let Some(name) = starnix::process::command_line(pid).and_then(|line| process_name(&line))
    else {
        crate::errno::set(libc::ESRCH);
        return 0;
    };
    // SAFETY: the caller's buffer.
    unsafe { copy_name(&name, buffer, size) }
}

/// `int proc_pidpath(int, void *, uint32_t)`, using the guest's executable.
///
/// # Safety
///
/// `buffer` is writable for `size` bytes.
pub unsafe extern "C" fn proc_pidpath(pid: c_int, buffer: *mut c_void, size: u32) -> c_int {
    let Some(process) = crate::process::describe(pid) else {
        crate::errno::set(libc::ESRCH);
        return 0;
    };
    let path = process.path.as_bytes();
    if buffer.is_null() || size as usize <= path.len() {
        crate::errno::set(libc::EINVAL);
        return 0;
    }
    // SAFETY: the caller's buffer holds the path and its terminator.
    unsafe {
        std::ptr::copy_nonoverlapping(path.as_ptr(), buffer.cast::<u8>(), path.len());
        *buffer.cast::<u8>().add(path.len()) = 0;
    }
    path.len() as c_int
}

/// # Safety
///
/// `buffer` is null or writable for `size` bytes.
unsafe fn copy_name(name: &str, buffer: *mut c_void, size: u32) -> c_int {
    // FIXME (PORTABILITY): may be different on other systems
    const MAXCOMLEN: usize = 16;
    // `p_name` is 2 * MAXCOMLEN bytes.
    let name = &name.as_bytes()[..name.len().min(MAXCOMLEN * 2)];
    if buffer.is_null() || (size as usize) <= name.len() {
        crate::errno::set(libc::EINVAL);
        return 0;
    }
    // SAFETY: the caller's buffer holds `size` bytes, more than the name.
    unsafe {
        std::ptr::copy_nonoverlapping(name.as_ptr(), buffer.cast::<u8>(), name.len());
        *buffer.cast::<u8>().add(name.len()) = 0;
    }
    name.len() as c_int
}

fn process_name(cmdline: &[u8]) -> Option<String> {
    let arguments: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    let base = |argument: &[u8]| {
        let text = String::from_utf8_lossy(argument).into_owned();
        text.rsplit('/').next().map(str::to_owned)
    };
    let program = base(arguments.first()?)?;
    if program == "rosemary"
        && arguments.get(1).is_some_and(|a| *a == b"run")
        && let Some(guest) = arguments[2..]
            .iter()
            .find(|a| !a.is_empty() && !a.starts_with(b"-"))
    {
        return base(guest);
    }
    (!program.is_empty()).then_some(program)
}

/// `proc_taskinfo` from what the host measured.
fn task_record(usage: &server::protocol::Usage) -> ProcTaskInfo {
    let clamp = |n: u64| n.min(i32::MAX as u64) as i32;
    ProcTaskInfo {
        virtual_size: usage.virtual_size,
        resident_size: usage.resident_size,
        total_user: usage.user_ns,
        total_system: usage.system_ns,
        threads_user: usage.user_ns,
        threads_system: usage.system_ns,
        // `POLICY_TIMESHARE`.
        policy: 1,
        faults: clamp(usage.minor_faults + usage.major_faults),
        pageins: clamp(usage.major_faults),
        context_switches: clamp(usage.voluntary_switches + usage.involuntary_switches),
        threadnum: usage.threads as i32,
        numrunning: usage.running_threads as i32,
        // `BASEPRI_DEFAULT`.
        priority: 31,
        ..ProcTaskInfo::default()
    }
}

/// `struct proc_bsdinfo`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcBsdInfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    rfu_1: u32,
    pbi_comm: [u8; 16],
    pbi_name: [u8; 32],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}

const _: () = assert!(size_of::<ProcBsdInfo>() == 136);

/// `struct proc_taskallinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcTaskAllInfo {
    pbsd: ProcBsdInfo,
    ptinfo: ProcTaskInfo,
}

const _: () = assert!(size_of::<ProcTaskAllInfo>() == 232);

/// `PROC_FLAG_*`.
const PROC_FLAG_LP64: u32 = 0x10;
const PROC_FLAG_SLEADER: u32 = 0x20;
const PROC_FLAG_CTTY: u32 = 0x40;

/// The slots of `pid`'s descriptor table, up to the last in use. Callers size
/// the buffer they give `PROC_PIDLISTFDS` by it, so 0 only where the host does
/// not list them.
fn descriptor_slots(pid: i32) -> u32 {
    open_descriptors(crate::process::host_pid(pid))
        .ok()
        .and_then(|fds| fds.last().map(|entry| entry.fd as u32 + 1))
        .unwrap_or(0)
}

fn bsd_record(process: &server::protocol::Process) -> ProcBsdInfo {
    use server::protocol::State;
    let mut info = ProcBsdInfo {
        pbi_flags: PROC_FLAG_LP64,
        // `p_stat`: `SRUN`, `SSLEEP`, `SSTOP`, `SZOMB`.
        pbi_status: match process.state {
            State::Running => 2,
            State::Sleeping | State::Waiting => 3,
            State::Stopped => 4,
            State::Zombie => 5,
        },
        pbi_pid: process.pid as u32,
        pbi_ppid: process.ppid as u32,
        pbi_uid: process.euid,
        pbi_gid: process.egid,
        pbi_ruid: process.uid,
        pbi_rgid: process.gid,
        pbi_svuid: process.suid,
        pbi_svgid: process.sgid,
        pbi_nfiles: descriptor_slots(process.pid),
        pbi_pgid: process.pgid as u32,
        e_tdev: match process.tty_major {
            -1 => u32::MAX,
            major => libc::makedev(major as _, process.tty_minor as _) as u32,
        },
        e_tpgid: process.tpgid as u32,
        pbi_nice: process.nice,
        pbi_start_tvsec: process.start_sec as u64,
        pbi_start_tvusec: process.start_usec as u64,
        ..ProcBsdInfo::default()
    };
    if process.pid == process.sid {
        info.pbi_flags |= PROC_FLAG_SLEADER;
    }
    if process.tty_major >= 0 {
        info.pbi_flags |= PROC_FLAG_CTTY;
    }
    let command = process.command().as_bytes();
    let n = command.len().min(info.pbi_comm.len() - 1);
    info.pbi_comm[..n].copy_from_slice(&command[..n]);
    let n = command.len().min(info.pbi_name.len() - 1);
    info.pbi_name[..n].copy_from_slice(&command[..n]);
    info
}

/// Copy `record` out the way `proc_pidinfo` does: a short buffer is an error,
/// not a partial structure.
///
/// # Safety
///
/// `buffer` is null or writable for `size` bytes.
unsafe fn copy_record<T: Copy>(record: T, buffer: *mut c_void, size: c_int) -> c_int {
    // SAFETY: the caller's buffer, and the whole of the record.
    unsafe { copy_start(&record, size_of::<T>(), buffer, size) }
}

/// [`copy_record`] for a structure that is the first `length` bytes of another.
///
/// # Safety
///
/// As [`copy_record`], and `length` is at most the size of `record`.
unsafe fn copy_start<T: Copy>(
    record: &T,
    length: usize,
    buffer: *mut c_void,
    size: c_int,
) -> c_int {
    let wanted = length as c_int;
    if buffer.is_null() {
        return wanted;
    }
    if size < wanted {
        crate::errno::set(libc::ENOMEM);
        return 0;
    }
    // SAFETY: the caller's buffer has room for the structure.
    unsafe {
        std::ptr::copy_nonoverlapping((&raw const *record).cast::<u8>(), buffer.cast(), length)
    };
    wanted
}

/// `PROC_PIDTASKINFO`, `PROC_PIDTBSDINFO` and `PROC_PIDTASKALLINFO` for any
/// guest, this one included.
///
/// # Safety
///
/// As [`copy_record`].
unsafe fn other_process_info(pid: c_int, flavor: c_int, buffer: *mut c_void, size: c_int) -> c_int {
    match flavor {
        PROC_PIDTBSDINFO => match crate::process::describe(pid) {
            // SAFETY: the caller's buffer.
            Some(process) => unsafe { copy_record(bsd_record(&process), buffer, size) },
            None => {
                crate::errno::set(libc::ESRCH);
                0
            }
        },
        PROC_PIDTASKINFO => match crate::process::usage(pid) {
            // SAFETY: the caller's buffer.
            Some(usage) => unsafe { copy_record(task_record(&usage), buffer, size) },
            None => {
                crate::errno::set(libc::ESRCH);
                0
            }
        },
        PROC_PIDTASKALLINFO => {
            match (crate::process::describe(pid), crate::process::usage(pid)) {
                (Some(process), Some(usage)) => {
                    let record = ProcTaskAllInfo {
                        pbsd: bsd_record(&process),
                        ptinfo: task_record(&usage),
                    };
                    // SAFETY: the caller's buffer.
                    unsafe { copy_record(record, buffer, size) }
                }
                _ => {
                    crate::errno::set(libc::ESRCH);
                    0
                }
            }
        }
        _ => {
            crate::errno::set(libc::ESRCH);
            0
        }
    }
}

/// `int proc_pid_rusage(int pid, int flavor, rusage_info_t *buffer)`.
///
/// Every version up to `RUSAGE_INFO_V5`, each a prefix of the next: the
/// fields are written as a run of words after the UUID, as far as the asked
/// version reaches. What the host does not count - wakeups, energy, QoS
/// buckets, instructions - reads zero.
///
/// # Safety
///
/// `buffer` is writable for the asked version's structure.
pub unsafe extern "C" fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int {
    /// Words after the 16-byte UUID, per version.
    const WORDS: [usize; 6] = [10, 16, 18, 27, 35, 36];
    let Some(&words) = usize::try_from(flavor).ok().and_then(|v| WORDS.get(v)) else {
        crate::errno::set(libc::EINVAL);
        return -1;
    };
    if buffer.is_null() {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    let Some(usage) = crate::process::usage(pid) else {
        crate::errno::set(libc::ESRCH);
        return -1;
    };
    let mut fields = [0u64; 36];
    fields[0] = usage.user_ns;
    fields[1] = usage.system_ns;
    fields[4] = usage.major_faults;
    fields[6] = usage.resident_size;
    fields[7] = usage.phys_footprint;
    fields[8] = usage.start_ns;
    fields[16] = usage.read_bytes;
    fields[17] = usage.write_bytes;
    fields[27] = usage.write_bytes;
    // SAFETY: the caller's buffer holds the version it asked for: sixteen
    // bytes of UUID and then `words` words.
    unsafe {
        std::ptr::write_bytes(buffer.cast::<u8>(), 0, 16);
        for (i, field) in fields[..words].iter().enumerate() {
            buffer
                .cast::<u8>()
                .add(16 + i * 8)
                .cast::<u64>()
                .write_unaligned(*field);
        }
    }
    0
}

/// `proc_listpids` types.
const PROC_ALL_PIDS: u32 = 1;
const PROC_PGRP_ONLY: u32 = 2;
const PROC_TTY_ONLY: u32 = 3;
const PROC_UID_ONLY: u32 = 4;
const PROC_RUID_ONLY: u32 = 5;
const PROC_PPID_ONLY: u32 = 6;

/// The pids `kind` selects, or `None` for a kind nothing here knows.
fn select_pids(kind: u32, info: u32) -> Option<Vec<i32>> {
    let keep = |process: &server::protocol::Process| match kind {
        PROC_ALL_PIDS => true,
        PROC_PGRP_ONLY => process.pgid == info as i32,
        PROC_TTY_ONLY => {
            process.tty_major >= 0
                && libc::makedev(process.tty_major as _, process.tty_minor as _) as u32 == info
        }
        PROC_UID_ONLY => process.euid == info,
        PROC_RUID_ONLY => process.uid == info,
        PROC_PPID_ONLY => process.ppid == info as i32,
        _ => false,
    };
    if !(PROC_ALL_PIDS..=PROC_PPID_ONLY).contains(&kind) {
        return None;
    }
    Some(
        crate::process::list()
            .iter()
            .filter(|process| keep(process))
            .map(|process| process.pid)
            .collect(),
    )
}

/// Copy as many of `pids` as fit; the number of bytes written, or with a null
/// buffer the number a caller should allow for.
///
/// # Safety
///
/// `buffer` is null or writable for `size` bytes.
unsafe fn copy_pids(pids: &[i32], buffer: *mut c_void, size: c_int) -> c_int {
    let bytes = std::mem::size_of_val(pids);
    if buffer.is_null() {
        // Room for a few more: the list can grow between the two calls, and a
        // caller that sizes exactly would lose the newest process.
        return (bytes + 16 * size_of::<i32>()) as c_int;
    }
    let room = (size.max(0) as usize / size_of::<i32>()).min(pids.len());
    // SAFETY: `room` pids fit in the caller's buffer.
    unsafe { std::ptr::copy_nonoverlapping(pids.as_ptr(), buffer.cast::<i32>(), room) };
    (room * size_of::<i32>()) as c_int
}

/// `int proc_listpids(uint32_t type, uint32_t typeinfo, void *buffer, int
/// buffersize)`: bytes written.
///
/// # Safety
///
/// As [`copy_pids`].
pub unsafe extern "C" fn proc_listpids(
    kind: u32,
    info: u32,
    buffer: *mut c_void,
    size: c_int,
) -> c_int {
    match select_pids(kind, info) {
        // SAFETY: the caller's buffer.
        Some(pids) => unsafe { copy_pids(&pids, buffer, size) },
        None => {
            crate::errno::set(libc::EINVAL);
            -1
        }
    }
}

/// `int proc_listallpids(void *buffer, int buffersize)`: a count, not bytes.
///
/// # Safety
///
/// As [`copy_pids`].
pub unsafe extern "C" fn proc_listallpids(buffer: *mut c_void, size: c_int) -> c_int {
    let pids = select_pids(PROC_ALL_PIDS, 0).unwrap_or_default();
    // SAFETY: the caller's buffer.
    let bytes = unsafe { copy_pids(&pids, buffer, size) };
    bytes / size_of::<i32>() as c_int
}

/// `int memorystatus_control(uint32_t command, int32_t pid, uint32_t flags,
/// void *buffer, size_t buffersize)`.
///
/// Jetsam - the kernel ranking processes for killing under memory pressure -
/// does not exist here, and a priority list from it would be invention.
pub extern "C" fn memorystatus_control(
    _command: u32,
    _pid: i32,
    _flags: u32,
    _buffer: *mut c_void,
    _size: usize,
) -> c_int {
    crate::errno::set(libc::ENOTSUP);
    -1
}

/// `int kpersona_pidinfo(pid_t pid, struct kpersona_info *info)`.
///
/// Personas are a macOS kernel concept with no host equivalent, so no process
/// has one to report and a made-up id would be invention.
pub extern "C" fn kpersona_pidinfo(_pid: i32, _info: *mut c_void) -> c_int {
    crate::errno::set(libc::ENOTSUP);
    -1
}

/// `WAKEMON_DISABLE`: no wakeups monitor is armed.
const WAKEMON_DISABLE: i32 = 0x02;

/// `int proc_get_wakemon_params(pid_t pid, int *rate_hz, int *flags)`
///
/// Nothing here counts a process's wakeups, so every process reads as one
/// whose monitor is off - what xnu reports for a task with no limit. Like the
/// rest of libproc's `rlimit_control` wrappers, it returns the error number
/// rather than -1.
///
/// # Safety
///
/// `rate_hz` and `flags` are writable.
pub unsafe extern "C" fn proc_get_wakemon_params(
    pid: c_int,
    rate_hz: *mut i32,
    flags: *mut i32,
) -> c_int {
    let error = if rate_hz.is_null() || flags.is_null() {
        libc::EFAULT
    } else if !crate::process::visible(pid) {
        libc::ESRCH
    } else {
        // SAFETY: the caller's out-parameters.
        unsafe {
            rate_hz.write(-1);
            flags.write(WAKEMON_DISABLE);
        }
        return 0;
    };
    crate::errno::set(error);
    crate::errno::from_host(error)
}

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "kpersona_pidinfo" => kpersona_pidinfo,
        "proc_get_wakemon_params" => proc_get_wakemon_params,
        "proc_pidinfo" => proc_pidinfo,
        "proc_pidfdinfo" => proc_pidfdinfo,
        "proc_name" => proc_name,
        "proc_pidpath" => proc_pidpath,
        "proc_pid_rusage" => proc_pid_rusage,
        "proc_listpids" => proc_listpids,
        "proc_listallpids" => proc_listallpids,
        "memorystatus_control" => memorystatus_control,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_guest_is_named_for_its_executable_not_the_runtime() {
        assert_eq!(
            process_name(b"/x/rosemary\0run\0--emulated\0/A.app/Contents/MacOS/Studio\0-p\0"),
            Some("Studio".to_owned())
        );
        assert_eq!(
            process_name(b"/usr/bin/bash\0-c\0"),
            Some("bash".to_owned())
        );
    }

    use super::*;

    #[test]
    fn the_descriptor_list_counts_what_this_process_has_open() {
        let mut fds = [ProcFdInfo::default(); 256];
        let size = std::mem::size_of_val(&fds) as c_int;
        // SAFETY: a buffer this test sized.
        let bytes = unsafe { proc_pidinfo(0, PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size) };
        assert!(bytes > 0 && bytes % 8 == 0);
        let open = bytes as usize / size_of::<ProcFdInfo>();
        assert!(open >= 3, "at least the three standard descriptors");
        assert!(fds[..open].iter().all(|entry| entry.kind != 0));

        let wanted = unsafe { proc_pidinfo(0, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        assert!(wanted > 0 && wanted % size_of::<ProcFdInfo>() as c_int == 0);
    }

    #[test]
    #[cfg(not(any(windows, target_os = "freebsd")))]
    fn a_listening_socket_is_described_by_its_port() {
        use std::os::fd::AsRawFd;
        const LISTEN: i32 = 1;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // SAFETY: plain data, valid when zeroed.
        let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
        let size = size_of::<SocketFdInfo>() as c_int;
        let fd = listener.as_raw_fd();
        // SAFETY: a record of the size it is said to be.
        let written =
            unsafe { proc_pidfdinfo(0, fd, PROC_PIDFDSOCKETINFO, (&raw mut info).cast(), size) };
        assert_eq!(written, size);
        assert_eq!(
            unsafe { info.soi_proto.pri_tcp.tcpsi_ini.insi_lport },
            i32::from(port.to_be())
        );
        assert_eq!(unsafe { info.soi_proto.pri_tcp.tcpsi_state }, LISTEN);
        // SAFETY: as above.
        let closed =
            unsafe { proc_pidfdinfo(0, 9999, PROC_PIDFDSOCKETINFO, (&raw mut info).cast(), size) };
        assert_eq!((closed, crate::errno::get()), (0, libc::EBADF));
    }

    /// A record of `T` from `proc_pidfdinfo`, with what the call returned.
    fn fdinfo<T: Copy>(fd: c_int, flavor: c_int) -> (T, c_int) {
        // SAFETY: plain data, valid when zeroed.
        let mut info: T = unsafe { std::mem::zeroed() };
        let size = size_of::<T>() as c_int;
        // SAFETY: a record of the size it is said to be.
        let got = unsafe { proc_pidfdinfo(0, fd, flavor, (&raw mut info).cast(), size) };
        (info, got)
    }

    #[test]
    fn the_working_directory_is_a_directory() {
        // SAFETY: plain data, valid when zeroed.
        let mut info: ProcVnodePathInfo = unsafe { std::mem::zeroed() };
        let size = size_of::<ProcVnodePathInfo>() as c_int;
        // SAFETY: a record of the size it is said to be.
        let got =
            unsafe { proc_pidinfo(0, PROC_PIDVNODEPATHINFO, 0, (&raw mut info).cast(), size) };
        assert_eq!(got, size);
        const VDIR: i32 = 2;
        assert_eq!(info.pvi_cdir.vi_type, VDIR);
        assert_eq!(info.pvi_cdir.vip_path[0], b'/');
    }

    #[test]
    fn an_open_file_is_described_only_as_a_file() {
        use libc::os::fd::AsRawFd;
        let path = std::env::temp_dir().join(format!("libproc-file-{}", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        let fd = file.as_raw_fd();
        let (info, got) = fdinfo::<VnodeFdInfo>(fd, PROC_PIDFDVNODEPATHINFO);
        assert_eq!(got, size_of::<VnodeFdInfo>() as c_int);
        assert_eq!(info.pfi.fi_openflags & (FREAD | FWRITE), FWRITE);
        let name = path.file_name().unwrap().as_encoded_bytes();
        let end = info.pvip.vip_path.iter().position(|&b| b == 0).unwrap();
        assert!(info.pvip.vip_path[..end].ends_with(name));
        let (_, got) = fdinfo::<PipeFdInfo>(fd, PROC_PIDFDPIPEINFO);
        assert_eq!((got, crate::errno::get()), (0, libc::EBADF));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_unix_socket_is_described_by_its_name() {
        use std::os::fd::AsRawFd;
        let path = std::env::temp_dir().join(format!("libproc-un-{}", std::process::id()));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (info, got) = fdinfo::<SocketFdInfo>(listener.as_raw_fd(), PROC_PIDFDSOCKETINFO);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(got, size_of::<SocketFdInfo>() as c_int);
        assert_eq!((info.soi_family, info.soi_kind), (AF_UNIX, SOCKINFO_UN));
        // SAFETY: the kind says which member it is.
        let address = unsafe { info.soi_proto.pri_un.unsi_addr };
        let name = path.file_name().unwrap().as_encoded_bytes();
        assert!(address[..address[0] as usize].ends_with(name));
    }

    #[test]
    fn the_regions_are_walked_to_an_end() {
        let mut address = 0;
        let mut regions = 0;
        loop {
            let mut info = ProcRegionInfo::default();
            let size = size_of::<ProcRegionInfo>() as c_int;
            // SAFETY: a record of the size it is said to be.
            let got = unsafe {
                proc_pidinfo(0, PROC_PIDREGIONINFO, address, (&raw mut info).cast(), size)
            };
            if got == 0 {
                break;
            }
            assert!(info.pri_address + info.pri_size > address);
            address = info.pri_address + info.pri_size;
            regions += 1;
        }
        assert!(regions > 0);
        assert_eq!(crate::errno::get(), libc::EINVAL);
    }

    #[test]
    fn the_descriptor_count_is_room_for_all_of_them() {
        let me = crate::process::guest_pid(crate::process::host_self());
        assert!(descriptor_slots(me) as usize >= open_descriptors(me).unwrap().len());
    }

    #[test]
    fn a_short_buffer_is_filled_to_its_own_length() {
        let mut fds = [ProcFdInfo::default(); 2];
        let bytes = unsafe { proc_pidinfo(0, PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), 16) };
        assert_eq!(bytes, 16);
    }

    #[test]
    fn the_task_flavour_reports_this_processs_memory() {
        let mut info = ProcTaskInfo::default();
        let bytes = unsafe {
            proc_pidinfo(
                0,
                PROC_PIDTASKINFO,
                0,
                (&raw mut info).cast(),
                size_of::<ProcTaskInfo>() as c_int,
            )
        };
        assert_eq!(bytes, 96);
        assert!(info.resident_size > 0);
        assert!(info.virtual_size >= info.resident_size);
        assert!(info.threadnum >= 1);
    }

    #[test]
    fn the_task_all_flavour_is_the_bsd_and_task_records_together() {
        // SAFETY: plain data, valid when zeroed.
        let mut info: ProcTaskAllInfo = unsafe { std::mem::zeroed() };
        let bytes = unsafe {
            proc_pidinfo(
                0,
                PROC_PIDTASKALLINFO,
                0,
                (&raw mut info).cast(),
                size_of::<ProcTaskAllInfo>() as c_int,
            )
        };
        assert_eq!(bytes, size_of::<ProcTaskAllInfo>() as c_int);
        let me = crate::process::guest_pid(crate::process::host_self());
        assert_eq!(info.pbsd.pbi_pid, me as u32);
        assert!(info.ptinfo.resident_size > 0);
    }

    #[test]
    fn another_process_and_an_unknown_flavour_are_refused() {
        let mut info = ProcTaskInfo::default();
        let mut ask = |pid, flavor| unsafe {
            proc_pidinfo(
                pid,
                flavor,
                0,
                (&raw mut info).cast(),
                size_of::<ProcTaskInfo>() as c_int,
            )
        };
        assert_eq!(ask(0, 999), 0);
        assert_eq!(ask(1, PROC_PIDTASKINFO), 0, "not this process");
    }

    #[test]
    fn the_wakeups_monitor_reads_as_disabled() {
        let (mut rate, mut flags) = (0, 0);
        let me = crate::process::guest_pid(crate::process::host_self());
        let rc = unsafe { proc_get_wakemon_params(me, &mut rate, &mut flags) };
        assert_eq!((rc, rate, flags), (0, -1, WAKEMON_DISABLE));
        let rc = unsafe { proc_get_wakemon_params(me, std::ptr::null_mut(), &mut flags) };
        assert_eq!(rc, crate::errno::from_host(libc::EFAULT));
    }
}
