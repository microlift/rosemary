//! File ports: a send right to an open file, which is how a descriptor crosses
//! in a Mach message.

use std::ffi::c_int;
use std::sync::Arc;

use libc::os::error::ErrorExt;
use libc::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::space::{self, Name, Right};
use crate::errno;

/// A new right to `file`.
pub fn insert(file: OwnedFd) -> Name {
    space::insert(Right::File {
        file: Arc::new(file),
        refs: 1,
    })
}

/// The file `name` is a send right to.
pub fn lookup(name: Name) -> Option<Arc<OwnedFd>> {
    space::with_right(name, |right| match right {
        Right::File { file, .. } => Some(file.clone()),
        _ => None,
    })?
}

/// A second descriptor for the file behind `fd`, closed on `exec`.
fn duplicate(fd: c_int) -> std::io::Result<c_int> {
    // SAFETY: no pointers.
    match unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) } {
        -1 => Err(std::io::Error::last_os_error()),
        copy => Ok(copy),
    }
}

fn fail(error: &std::io::Error) -> c_int {
    errno::set(error.errno().unwrap_or(libc::EBADF));
    -1
}

/// `int fileport_makeport(int fd, mach_port_t *port)`
///
/// # Safety
///
/// `out` is a writable `mach_port_t`.
unsafe extern "C" fn fileport_makeport(fd: c_int, out: *mut Name) -> c_int {
    if out.is_null() {
        errno::set(libc::EFAULT);
        return -1;
    }
    match duplicate(fd) {
        Ok(copy) => {
            // SAFETY: a descriptor just made for the port, and the caller's
            // `mach_port_t`.
            unsafe { out.write(insert(OwnedFd::from_raw_fd(copy))) };
            0
        }
        Err(error) => fail(&error),
    }
}

/// `int fileport_makefd(mach_port_t port)`: a new descriptor, which Darwin
/// makes close-on-exec.
extern "C" fn fileport_makefd(port: Name) -> c_int {
    let Some(file) = lookup(port) else {
        errno::set(libc::EINVAL);
        return -1;
    };
    duplicate(file.as_raw_fd()).unwrap_or_else(|error| fail(&error))
}

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "fileport_makeport" => fileport_makeport,
        "fileport_makefd" => fileport_makefd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_port_opens_the_same_file_after_its_descriptor_closes() {
        let mut pipe = [0; 2];
        // SAFETY: a live pair of descriptors.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let [read, write] = pipe;
        let mut port = space::MACH_PORT_NULL;
        // SAFETY: a live out-parameter, and descriptors this test owns.
        unsafe {
            assert_eq!(fileport_makeport(write, &mut port), 0);
            libc::close(write);
            let again = fileport_makefd(port);
            assert!(again >= 0);
            assert_eq!(libc::write(again, b"x".as_ptr().cast(), 1), 1);
            let mut byte = 0u8;
            assert_eq!(libc::read(read, (&raw mut byte).cast(), 1), 1);
            assert_eq!(byte, b'x');
            libc::close(again);
            libc::close(read);
        }
        space::destroy(port);
        assert_eq!(fileport_makefd(port), -1);
    }
}
