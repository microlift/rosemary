//! IOSurface Mach send rights: a shared-memory descriptor and its identity.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;

use super::kern::MACH_RCV_BODY_ERROR;
use super::space::{self, Name};

pub struct Port {
    pub(crate) identity: u64,
    fd: OwnedFd,
    pub(crate) size: u64,
}

impl Port {
    pub(crate) fn fd(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    pub(crate) fn same_capability(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.size == other.size
            && file_identity(self.fd())
                .zip(file_identity(other.fd()))
                .is_some_and(|(left, right)| left == right)
    }
}

fn file_identity(fd: libc::c_int) -> Option<(libc::dev_t, libc::ino_t)> {
    let _host = crate::syscall::ScopedHostSyscallContext::new();
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut stat) } == 0).then_some((stat.st_dev, stat.st_ino))
}

fn validate(identity: u64, fd: libc::c_int, size: u64) -> Result<(), i32> {
    if identity == 0 || size == 0 || size > isize::MAX as u64 {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let _host = crate::syscall::ScopedHostSyscallContext::new();
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0
        || stat.st_mode & libc::S_IFMT != libc::S_IFREG
        || stat.st_size < 0
        || size > stat.st_size as u64
    {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let access = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if access < 0 || access & libc::O_ACCMODE != libc::O_RDWR {
        return Err(MACH_RCV_BODY_ERROR);
    }
    Ok(())
}

fn duplicate(fd: libc::c_int) -> Result<OwnedFd, i32> {
    let copied = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copied < 0 {
        return Err(MACH_RCV_BODY_ERROR);
    }
    // SAFETY: F_DUPFD_CLOEXEC returned a newly owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(copied) })
}

pub fn fresh_identity() -> u64 {
    super::wire::fresh_address()
}

/// Insert one IOSurface backing as a Mach send right.
pub fn insert(identity: u64, fd: OwnedFd, size: u64) -> Result<Name, i32> {
    validate(identity, fd.as_raw_fd(), size)?;
    space::insert_iosurface(Arc::new(Port { identity, fd, size }))
}

/// Duplicate the backing held by an IOSurface Mach port.
pub fn open(name: Name) -> Result<(u64, OwnedFd, u64), i32> {
    let port = lookup(name).ok_or(MACH_RCV_BODY_ERROR)?;
    Ok((port.identity, duplicate(port.fd())?, port.size))
}

pub(crate) fn adopt(identity: u64, fd: OwnedFd, size: u64) -> Result<Arc<Port>, i32> {
    validate(identity, fd.as_raw_fd(), size)?;
    Ok(Arc::new(Port { identity, fd, size }))
}

pub(crate) fn lookup(name: Name) -> Option<Arc<Port>> {
    space::with_right(name, |right| match right {
        space::Right::IOSurface { port, .. } => Some(port.clone()),
        _ => None,
    })
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_keeps_and_duplicates_a_shared_regular_file() {
        let file = starnix::memory::object(4096).unwrap();
        let identity = fresh_identity();
        let name = insert(identity, duplicate(file.as_raw_fd()).unwrap(), 4096).unwrap();
        let (opened_identity, opened, size) = open(name).unwrap();
        assert_eq!(opened_identity, identity);
        assert_eq!(size, 4096);
        assert_eq!(
            file_identity(file.as_raw_fd()),
            file_identity(opened.as_raw_fd())
        );
        assert_eq!(space::mach_port_deallocate(space::TASK_SELF, name), 0);
    }
}
