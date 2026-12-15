//! FreeBSD's packed `kinfo_file` table, parsed by offset.
//!
//! Built on every host so its test runs where the tree is usually tested; only
//! the FreeBSD backend calls it.

use std::{io, mem::size_of};

use crate::process::{Descriptor, DescriptorKind, FileId};

/// `KF_TYPE_*` from `<sys/user.h>`.
const KF_TYPE_VNODE: i32 = 1;
const KF_TYPE_SOCKET: i32 = 2;
const KF_TYPE_PIPE: i32 = 3;
const KF_TYPE_FIFO: i32 = 4;
const KF_TYPE_KQUEUE: i32 = 5;
const KF_ATTR_VALID: u16 = 0x0001;
const KF_FD_TYPE_CWD: i32 = -1;
const KF_FD_TYPE_ROOT: i32 = -2;

/// Offsets in `struct kinfo_file` from `<sys/user.h>`.
const KF_TYPE: usize = 4;
const KF_FD: usize = 8;
const HEADER_SIZE: usize = KF_FD + size_of::<i32>();
/// Start of the `kf_un` union.
const KF_UN: usize = 32;
/// `kf_file` fields within `kf_un`.
const KF_FILE_FSID: usize = KF_UN + 256;
const KF_FILE_FILEID: usize = KF_UN + 272;
/// `kf_un` is 304 bytes; `kf_status` follows it.
const KF_STATUS: usize = KF_UN + 304;

macro_rules! num {
    ($ty:ty, $bytes:expr, $start:expr) => {{
        let start = $start;
        let end = start + size_of::<$ty>();
        <$ty>::from_ne_bytes(
            *$bytes[start..end]
                .as_array()
                .expect("Kernel returns valid offsets"),
        )
    }};
}

/// `KERN_PROC_FILEDESC`'s answer: records of `kf_structsize`, each opening with
/// the size, the type and the descriptor.
pub fn descriptors(bytes: &[u8]) -> io::Result<Vec<Descriptor>> {
    let mut fds = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        if bytes.len() - offset < HEADER_SIZE {
            return Err(invalid());
        }
        let (size, kind, fd) = (
            num!(i32, bytes, offset),
            num!(i32, bytes, offset + KF_TYPE),
            num!(i32, bytes, offset + KF_FD),
        );
        if size < HEADER_SIZE as i32 || size as usize > bytes.len() - offset {
            return Err(invalid());
        }
        // The table also holds pseudo descriptors for cwd, root and the like.
        if fd >= 0 {
            let kind = match kind {
                KF_TYPE_SOCKET => DescriptorKind::Socket,
                KF_TYPE_PIPE | KF_TYPE_FIFO => DescriptorKind::Pipe,
                KF_TYPE_KQUEUE => DescriptorKind::Queue,
                _ => DescriptorKind::File,
            };
            fds.push(Descriptor { fd, kind });
        }
        offset += size as usize;
    }
    Ok(fds)
}

#[derive(Default)]
pub(crate) struct VNodes {
    pub(crate) directories: Vec<FileId>,
    pub(crate) open: Vec<FileId>,
}

/// The vnodes in a `KERN_PROC_FILEDESC` answer: the cwd and root, and what
/// real descriptors have open.
pub(crate) fn vnodes(bytes: &[u8]) -> io::Result<VNodes> {
    const MIN_LEN: usize = KF_STATUS + size_of::<u16>();

    let mut offset = 0;
    let mut vnodes = VNodes::default();

    while offset < bytes.len() {
        if bytes.len() - offset < HEADER_SIZE {
            return Err(invalid());
        }

        let size = num!(i32, bytes, offset);
        if size < HEADER_SIZE as i32 || size as usize > bytes.len() - offset {
            return Err(invalid());
        }

        let size = size as usize;
        let record = &bytes[offset..offset + size];
        offset += size;

        // Only vnodes the kernel could stat carry a valid id.
        if size < MIN_LEN
            || num!(i32, record, KF_TYPE) != KF_TYPE_VNODE
            || num!(u16, record, KF_STATUS) & KF_ATTR_VALID == 0
        {
            continue;
        }

        let id = (
            num!(u64, record, KF_FILE_FSID),
            num!(u64, record, KF_FILE_FILEID),
        );
        match num!(i32, record, KF_FD) {
            KF_FD_TYPE_CWD | KF_FD_TYPE_ROOT => vnodes.directories.push(id),
            fd if fd >= 0 => vnodes.open.push(id),
            _ => {}
        }
    }

    Ok(vnodes)
}

#[cold]
#[inline(never)]
fn invalid() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_records_skip_pseudo_fds_and_use_record_lengths() {
        let mut bytes = Vec::new();
        for (length, kind, fd) in [(16i32, 1i32, -1i32), (24, 2, 7), (16, 3, 4)] {
            bytes.extend_from_slice(&length.to_ne_bytes());
            bytes.extend_from_slice(&kind.to_ne_bytes());
            bytes.extend_from_slice(&fd.to_ne_bytes());
            bytes.resize(bytes.len() + length as usize - 12, 0);
        }
        let fds = descriptors(&bytes).unwrap();
        assert_eq!(
            fds,
            [
                Descriptor {
                    fd: 7,
                    kind: DescriptorKind::Socket
                },
                Descriptor {
                    fd: 4,
                    kind: DescriptorKind::Pipe
                },
            ]
        );
        bytes[16..20].copy_from_slice(&100i32.to_ne_bytes());
        assert!(descriptors(&bytes).is_err());
    }

    fn vnode_record(kind: i32, fd: i32, status: u16, id: FileId, length: usize) -> Vec<u8> {
        let mut record = vec![0u8; length];
        record[..4].copy_from_slice(&(length as i32).to_ne_bytes());
        record[KF_TYPE..KF_TYPE + 4].copy_from_slice(&kind.to_ne_bytes());
        record[KF_FD..KF_FD + 4].copy_from_slice(&fd.to_ne_bytes());
        if length >= KF_STATUS + 2 {
            record[KF_FILE_FSID..KF_FILE_FSID + 8].copy_from_slice(&id.0.to_ne_bytes());
            record[KF_FILE_FILEID..KF_FILE_FILEID + 8].copy_from_slice(&id.1.to_ne_bytes());
            record[KF_STATUS..KF_STATUS + 2].copy_from_slice(&status.to_ne_bytes());
        }
        record
    }

    #[test]
    fn vnode_records_split_directories_from_open_files() {
        const FULL: usize = KF_STATUS + 8;
        let mut bytes = Vec::new();
        for (kind, fd, status, id, length) in [
            (KF_TYPE_VNODE, KF_FD_TYPE_CWD, KF_ATTR_VALID, (1, 10), FULL),
            (KF_TYPE_VNODE, KF_FD_TYPE_ROOT, KF_ATTR_VALID, (1, 2), FULL),
            (KF_TYPE_VNODE, 3, KF_ATTR_VALID, (1, 30), FULL),
            (KF_TYPE_VNODE, 4, 0, (1, 40), FULL),
            (KF_TYPE_SOCKET, 5, KF_ATTR_VALID, (1, 50), FULL),
            (KF_TYPE_VNODE, 6, KF_ATTR_VALID, (1, 60), HEADER_SIZE),
        ] {
            bytes.extend(vnode_record(kind, fd, status, id, length));
        }
        let VNodes { directories, open } = vnodes(&bytes).unwrap();
        assert_eq!(directories, [(1, 10), (1, 2)]);
        assert_eq!(open, [(1, 30)]);
        let past_end = bytes.len() as i32 + 1;
        bytes[..4].copy_from_slice(&past_end.to_ne_bytes());
        assert!(vnodes(&bytes).is_err());
    }
}
