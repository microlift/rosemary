//! macOS: `libproc`'s vnode, pipe and kqueue records.

use std::ffi::{OsStr, c_int};
use std::io;
use std::path::PathBuf;

use libc::os::ffi::OsStrExt;

use super::{RegionInfo, pidinfo};
use crate::files::{Directories, Mapping, NamedFile, Object, OpenDescriptor};
use crate::process::DescriptorKind;

/// `<sys/proc_info.h>` flavours and flags the `libc` crate does not name.
const PROC_PIDREGIONPATHINFO: c_int = 8;
const PROC_PIDFDVNODEPATHINFO: c_int = 2;
const PROC_PIDFDPIPEINFO: c_int = 6;
const PROC_PIDFDKQUEUEINFO: c_int = 7;
const PROC_FP_CLEXEC: u32 = 2;

/// The kernel's form of the access mode, `<sys/fcntl.h>`.
const FREAD: u32 = 1;
const FWRITE: u32 = 2;

/// `struct proc_fileinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct FileInfo {
    open_flags: u32,
    status: u32,
    offset: i64,
    kind: i32,
    guard_flags: u32,
}

/// `struct vnode_fdinfowithpath`.
#[repr(C)]
#[derive(Clone, Copy)]
struct VnodeFdInfo {
    file: FileInfo,
    vnode: libc::vnode_info_path,
}

/// `struct pipe_fdinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct PipeFdInfo {
    file: FileInfo,
    stat: libc::vinfo_stat,
    handle: u64,
    peer: u64,
    status: c_int,
    reserved: c_int,
}

/// `struct kqueue_fdinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct QueueFdInfo {
    file: FileInfo,
    stat: libc::vinfo_stat,
    state: u32,
    reserved: u32,
}

/// `struct proc_regionwithpathinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RegionPathInfo {
    region: RegionInfo,
    vnode: libc::vnode_info_path,
}

const _: () = {
    assert!(size_of::<VnodeFdInfo>() == 1200);
    assert!(size_of::<PipeFdInfo>() == 184);
    assert!(size_of::<QueueFdInfo>() == 168);
    assert!(size_of::<RegionPathInfo>() == 1272);
};

fn stat(info: &libc::vinfo_stat) -> libc::stat {
    // SAFETY: plain data, valid when zeroed.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    stat.st_dev = info.vst_dev as _;
    stat.st_mode = info.vst_mode;
    stat.st_nlink = info.vst_nlink;
    stat.st_ino = info.vst_ino;
    stat.st_uid = info.vst_uid;
    stat.st_gid = info.vst_gid;
    stat.st_atime = info.vst_atime;
    stat.st_atime_nsec = info.vst_atimensec;
    stat.st_mtime = info.vst_mtime;
    stat.st_mtime_nsec = info.vst_mtimensec;
    stat.st_ctime = info.vst_ctime;
    stat.st_ctime_nsec = info.vst_ctimensec;
    stat.st_birthtime = info.vst_birthtime;
    stat.st_birthtime_nsec = info.vst_birthtimensec;
    stat.st_size = info.vst_size;
    stat.st_blocks = info.vst_blocks;
    stat.st_blksize = info.vst_blksize;
    stat.st_flags = info.vst_flags;
    stat.st_gen = info.vst_gen;
    stat.st_rdev = info.vst_rdev as _;
    stat
}

fn path(info: &libc::vnode_info_path) -> Option<PathBuf> {
    let bytes: Vec<u8> = info
        .vip_path
        .as_flattened()
        .iter()
        .map(|&byte| byte as u8)
        .take_while(|&byte| byte != 0)
        .collect();
    (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(&bytes)))
}

/// `None` for the empty record that stands for no vnode.
fn named(info: &libc::vnode_info_path) -> Option<NamedFile> {
    let path = path(info);
    (path.is_some() || info.vip_vi.vi_stat.vst_mode != 0).then(|| NamedFile {
        stat: stat(&info.vip_vi.vi_stat),
        path,
    })
}

pub fn directories(pid: i32) -> io::Result<Directories> {
    let info: libc::proc_vnodepathinfo =
        pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0).ok_or_else(io::Error::last_os_error)?;
    Ok(Directories {
        working: named(&info.pvi_cdir).ok_or(io::ErrorKind::NotFound)?,
        root: named(&info.pvi_rdir),
    })
}

/// One `proc_pidfdinfo` record.
fn fdinfo<T: Copy>(pid: i32, fd: i32, flavor: c_int) -> io::Result<T> {
    // SAFETY: every `*_fdinfo` structure is plain data, valid when zeroed.
    let mut value: T = unsafe { std::mem::zeroed() };
    let size = size_of::<T>() as c_int;
    // SAFETY: `value` is writable for `size` bytes.
    let got = unsafe { libc::proc_pidfdinfo(pid, fd, flavor, (&raw mut value).cast(), size) };
    match got == size {
        true => Ok(value),
        false => Err(io::Error::last_os_error()),
    }
}

pub fn descriptor(pid: i32, fd: i32, kind: DescriptorKind) -> io::Result<OpenDescriptor> {
    let (file, info, object) = match kind {
        DescriptorKind::File => {
            let info: VnodeFdInfo = fdinfo(pid, fd, PROC_PIDFDVNODEPATHINFO)?;
            let path = path(&info.vnode);
            (info.file, info.vnode.vip_vi.vi_stat, Object::File { path })
        }
        DescriptorKind::Pipe => {
            let info: PipeFdInfo = fdinfo(pid, fd, PROC_PIDFDPIPEINFO)?;
            let (handle, peer) = (info.handle, info.peer);
            (info.file, info.stat, Object::Pipe { handle, peer })
        }
        DescriptorKind::Queue => {
            let info: QueueFdInfo = fdinfo(pid, fd, PROC_PIDFDKQUEUEINFO)?;
            (info.file, info.stat, Object::Queue { state: info.state })
        }
        DescriptorKind::Socket => return Err(io::ErrorKind::Unsupported.into()),
    };
    Ok(OpenDescriptor {
        read: file.open_flags & FREAD != 0,
        write: file.open_flags & FWRITE != 0,
        flags: (file.open_flags & !(FREAD | FWRITE)) as c_int,
        close_on_exec: file.status & PROC_FP_CLEXEC != 0,
        offset: file.offset,
        stat: stat(&info),
        object,
    })
}

pub fn mapping(pid: i32, address: u64) -> io::Result<Option<Mapping>> {
    let Some(info) = pidinfo::<RegionPathInfo>(pid, PROC_PIDREGIONPATHINFO, address) else {
        let error = io::Error::last_os_error();
        // What the kernel says past the last region.
        return match error.raw_os_error() {
            Some(libc::EINVAL) => Ok(None),
            _ => Err(error),
        };
    };
    Ok(Some(Mapping {
        region: info.region.region(),
        file: named(&info.vnode),
    }))
}
