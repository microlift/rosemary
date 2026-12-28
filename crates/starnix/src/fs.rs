//! Questions about the filesystem a path is on.

use libc::os::fd::RawFd;
use std::ffi::CStr;
use std::io;
use std::path::{Path, PathBuf};

use crate::sys;

/// Reserves blocks for `length` bytes of `fd` from `offset`, leaving the file's
/// size alone. A host or filesystem that cannot answers
/// [`Unsupported`](io::ErrorKind::Unsupported).
pub fn reserve(fd: RawFd, offset: libc::off_t, length: libc::off_t) -> io::Result<()> {
    sys::reserve(fd, offset, length)
}

/// Make `dest`, which must not exist, a copy of the regular file `source` that
/// shares its blocks until either is written. Nothing is left at `dest` where
/// the host or filesystem cannot; the mode of a copy is the host's choice.
pub fn reflink(source: &Path, dest: &Path) -> io::Result<()> {
    sys::reflink(source, dest)
}

/// Where an absolute path can start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    /// What tells it from the host's others; empty for a host that has one.
    pub name: String,
    pub path: PathBuf,
}

/// `/`, or each drive of a host that has those.
pub fn roots() -> Vec<Root> {
    sys::roots()
}

/// Whether the filesystem holding `directory` looks names up without regard
/// to case, so that a lookup that failed by its exact name cannot succeed by
/// another spelling. `false` where the host cannot say.
pub fn folds_case(directory: &CStr) -> bool {
    sys::folds_case(directory)
}

/// `path` made absolute with its symlinks followed, also where a sandbox lets
/// this process look at the file but not read the directories above it, which a
/// relative path is otherwise resolved through.
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    match libc::os::fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            sys::full_path(path).map_err(|_| error)
        }
        resolved => resolved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_directory_does_not_fold_case() {
        assert!(!folds_case(c"/nonexistent/starnix-fs-test"));
    }
}
