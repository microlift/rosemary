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

const HEADER_SIZE: usize = size_of::<i32>() * 3;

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
            num!(i32, bytes, offset + 4),
            num!(i32, bytes, offset + 8),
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

pub(crate) fn vnodes(bytes: &[u8]) -> io::Result<VNodes> {
    // Offsets calculated from struct kinfo_file from `<sys/user.h>`
    // kf_file is a union variant.
    const KF_FILE_FSID: usize = 32 + 256;
    const KF_FILE_FILEID: usize = 32 + 272;
    const KF_STATUS: usize = 32 + 304;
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

        // Skip if not VNODE or status is invalid
        if size < MIN_LEN
            || num!(i32, record, 4) != KF_TYPE_VNODE
            || num!(u16, record, KF_STATUS) & KF_ATTR_VALID == 0
        {
            continue;
        }

        let id = (
            num!(u64, record, KF_FILE_FSID),
            num!(u64, record, KF_FILE_FILEID),
        );
        match num!(i32, record, 8) {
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
}
