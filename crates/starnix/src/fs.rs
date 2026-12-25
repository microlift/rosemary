//! Questions about the filesystem a path is on.

use std::ffi::CStr;
use std::io;
use std::os::fd::RawFd;

use crate::sys;

/// Reserves blocks for `length` bytes of `fd` from `offset`, leaving the file's
/// size alone. A host or filesystem that cannot answers
/// [`Unsupported`](io::ErrorKind::Unsupported).
pub fn reserve(fd: RawFd, offset: libc::off_t, length: libc::off_t) -> io::Result<()> {
    sys::reserve(fd, offset, length)
}

/// Whether the filesystem holding `directory` looks names up without regard
/// to case, so that a lookup that failed by its exact name cannot succeed by
/// another spelling. `false` where the host cannot say.
pub fn folds_case(directory: &CStr) -> bool {
    sys::folds_case(directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_directory_does_not_fold_case() {
        assert!(!folds_case(c"/nonexistent/starnix-fs-test"));
    }
}
