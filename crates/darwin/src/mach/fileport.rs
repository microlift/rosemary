//! Fileports: Mach send rights that hold an open file description.

use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::Arc;

use super::kern::MACH_RCV_BODY_ERROR;
use super::space::{self, MACH_PORT_NULL, Name};

const SIGPIPE_SUPPRESSED: u32 = 1;

pub struct Fileport {
    pub(crate) identity: u64,
    fd: OwnedFd,
    sigpipe_suppressed: bool,
}

impl Fileport {
    pub(crate) fn fd(&self) -> libc::c_int {
        self.fd.as_raw_fd()
    }

    pub(crate) fn wire_flags(&self) -> u32 {
        u32::from(self.sigpipe_suppressed) * SIGPIPE_SUPPRESSED
    }
}

impl Drop for Fileport {
    fn drop(&mut self) {
        crate::net::sockopt::forget(self.fd());
    }
}

fn sendable(fd: libc::c_int) -> Result<(), libc::c_int> {
    let mut status: libc::stat = unsafe { core::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut status) } != 0 {
        return Err(crate::errno::get());
    }
    match status.st_mode & libc::S_IFMT {
        libc::S_IFREG
        | libc::S_IFDIR
        | libc::S_IFCHR
        | libc::S_IFBLK
        | libc::S_IFIFO
        | libc::S_IFSOCK => Ok(()),
        _ => Err(libc::EINVAL),
    }
}

fn duplicate(fd: libc::c_int) -> Result<OwnedFd, libc::c_int> {
    let copied = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copied < 0 {
        return Err(crate::errno::get());
    }
    crate::net::sockopt::inherit(fd, copied);
    Ok(unsafe { OwnedFd::from_raw_fd(copied) })
}

fn created(fd: libc::c_int) -> Result<Arc<Fileport>, libc::c_int> {
    sendable(fd)?;
    let file = duplicate(fd).map_err(|error| match error {
        libc::EBADF | libc::EINVAL => error,
        _ => libc::EAGAIN,
    })?;
    Ok(Arc::new(Fileport {
        identity: super::wire::fresh_address(),
        sigpipe_suppressed: crate::net::sockopt::suppresses_sigpipe(file.as_raw_fd()),
        fd: file,
    }))
}

pub(crate) fn adopt(identity: u64, fd: OwnedFd, flags: u32) -> Result<Arc<Fileport>, i32> {
    let _errno = crate::errno::Held::now();
    if identity == 0 || flags & !SIGPIPE_SUPPRESSED != 0 || sendable(fd.as_raw_fd()).is_err() {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let sigpipe_suppressed = flags & SIGPIPE_SUPPRESSED != 0;
    crate::net::sockopt::set_sigpipe_suppression(fd.as_raw_fd(), sigpipe_suppressed);
    Ok(Arc::new(Fileport {
        identity,
        fd,
        sigpipe_suppressed,
    }))
}

pub(crate) fn lookup(name: Name) -> Option<Arc<Fileport>> {
    space::with_right(name, |right| match right {
        space::Right::Fileport { fileport, .. } => Some(fileport.clone()),
        _ => None,
    })
    .flatten()
}

fn fail(error: libc::c_int) -> libc::c_int {
    crate::errno::set(error);
    -1
}

/// `int fileport_makeport(int fd, fileport_t *port)`.
pub unsafe extern "C" fn fileport_makeport(fd: libc::c_int, out: *mut Name) -> libc::c_int {
    if out.is_null() {
        return fail(libc::EFAULT);
    }
    let fileport = match created(fd) {
        Ok(fileport) => fileport,
        Err(error) => return fail(error),
    };
    let name = space::insert_fileport(fileport);
    if unsafe { super::local::write(out as u64, &name.to_ne_bytes()) }.is_err() {
        space::mach_port_deallocate(space::TASK_SELF, name);
        return fail(libc::EFAULT);
    }
    0
}

/// `int fileport_makefd(fileport_t port)`.
pub extern "C" fn fileport_makefd(port: Name) -> libc::c_int {
    if port == MACH_PORT_NULL {
        return fail(libc::EINVAL);
    }
    let Some(fileport) = lookup(port) else {
        return fail(libc::EINVAL);
    };
    match duplicate(fileport.fd()) {
        Ok(fd) => fd.into_raw_fd(),
        Err(error) => fail(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fileport_keeps_one_description_alive_and_makes_cloexec_fds() {
        let source = starnix::memory::object(4096).unwrap();
        assert_eq!(
            unsafe { libc::write(source.as_raw_fd(), b"abcdef".as_ptr().cast(), 6) },
            6
        );
        assert_eq!(
            unsafe { libc::lseek(source.as_raw_fd(), 0, libc::SEEK_SET) },
            0
        );

        let mut port = MACH_PORT_NULL;
        assert_eq!(
            unsafe { fileport_makeport(source.as_raw_fd(), &mut port) },
            0
        );
        drop(source);

        let first = fileport_makefd(port);
        let second = fileport_makefd(port);
        assert!(first >= 0 && second >= 0);
        assert_ne!(first, second);
        assert_ne!(
            unsafe { libc::fcntl(first, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        assert_ne!(
            unsafe { libc::fcntl(second, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );

        let mut bytes = [0u8; 2];
        assert_eq!(
            unsafe { libc::read(first, bytes.as_mut_ptr().cast(), 2) },
            2
        );
        assert_eq!(&bytes, b"ab");
        assert_eq!(
            unsafe { libc::read(second, bytes.as_mut_ptr().cast(), 2) },
            2
        );
        assert_eq!(&bytes, b"cd", "both descriptors share one offset");

        unsafe {
            crate::net::descriptor::close(first);
            crate::net::descriptor::close(second);
        }
        assert_eq!(space::mach_port_deallocate(space::TASK_SELF, port), 0);
        assert_eq!(fileport_makefd(port), -1);
        assert_eq!(crate::errno::get(), libc::EINVAL);
    }

    #[test]
    fn invalid_and_non_file_descriptors_are_refused_by_name() {
        let mut port = MACH_PORT_NULL;
        assert_eq!(unsafe { fileport_makeport(-1, &mut port) }, -1);
        assert_eq!(crate::errno::get(), libc::EBADF);
        assert_eq!(unsafe { fileport_makeport(0, core::ptr::null_mut()) }, -1);
        assert_eq!(crate::errno::get(), libc::EFAULT);

        #[cfg(target_os = "linux")]
        {
            let event = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
            assert!(event >= 0);
            assert_eq!(unsafe { fileport_makeport(event, &mut port) }, -1);
            assert_eq!(crate::errno::get(), libc::EINVAL);
            unsafe { libc::close(event) };
        }
    }
}
