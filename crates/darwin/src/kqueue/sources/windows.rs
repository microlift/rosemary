//! The host object behind `EVFILT_VNODE` on Windows: a timer, on which the file is
//! compared with what it was.
//!
//! Windows announces changes to a directory's entries, but not to one open file, and
//! Wine does not everywhere pass on what its host would say.

use libc::os::fd::{AsRawFd, OwnedFd};
use libc::os::fs::MetadataExt;
use std::ffi::c_int;
use std::path::PathBuf;

use super::*;

/// How often a file is looked at.
///
/// FIXME (ACCURACY): changes that undo each other between two looks go unseen.
const LOOK_EVERY_NANOS: u64 = 50_000_000;

/// What an `EVFILT_VNODE` registration compares.
struct Seen {
    status: libc::stat,
    path: Option<PathBuf>,
}

impl Seen {
    fn of(file: c_int) -> Result<Self, c_int> {
        Ok(Seen {
            status: status(file)?,
            path: starnix::fd::path(file),
        })
    }

    /// What there is to compare now. A path that is gone is told of once.
    fn again(&self, file: c_int) -> Result<Self, c_int> {
        Ok(Seen {
            status: status(file)?,
            path: match self.moved() {
                true => None,
                false => self.path.clone(),
            },
        })
    }

    /// The notes that say how `now` differs from this.
    fn notes(&self, now: &Seen) -> u32 {
        let (was, is) = (&self.status, &now.status);
        let modified = |s: &libc::stat| (s.st_mtime, s.st_mtime_nsec);
        let attributes = |s: &libc::stat| (s.st_mode, s.st_uid, s.st_gid);
        let mut notes = 0;
        if is.st_nlink == 0 && was.st_nlink != 0 {
            notes |= NOTE_DELETE;
        }
        if is.st_nlink != was.st_nlink {
            notes |= NOTE_LINK;
        }
        if modified(is) != modified(was) || is.st_size != was.st_size {
            notes |= NOTE_WRITE;
        }
        if is.st_size > was.st_size {
            notes |= NOTE_EXTEND;
        }
        if attributes(is) != attributes(was) {
            notes |= NOTE_ATTRIB;
        }
        if is.st_nlink == was.st_nlink && self.moved() {
            notes |= NOTE_RENAME;
        }
        notes
    }

    /// Whether the path leads elsewhere now. The file itself is not asked where it is:
    /// Wine keeps answering what it was opened as.
    fn moved(&self) -> bool {
        let Some(path) = &self.path else { return false };
        let file = (self.status.st_dev, self.status.st_ino);
        !libc::os::fs::symlink_metadata(path).is_ok_and(|there| (there.dev(), there.ino()) == file)
    }
}

/// What an `EVFILT_VNODE` registration keeps beside its timer.
pub(super) struct VnodeWatch {
    /// A descriptor of this source's own, so a guest closing its one does not take the
    /// file from under the watch.
    file: OwnedFd,
    seen: Seen,
}

impl VnodeWatch {
    /// The notes for what changed since the last call, and whether the file was
    /// revoked, which nothing here does.
    pub(super) fn collect(&mut self, timer: c_int) -> (u32, bool) {
        expirations(timer);
        let Ok(now) = self.seen.again(self.file.as_raw_fd()) else {
            return (0, false);
        };
        let notes = self.seen.notes(&now);
        self.seen = now;
        (notes, false)
    }
}

/// `EVFILT_VNODE`: a timer on which the file `guest` is open on is looked at.
pub(super) fn vnode(guest: c_int, _kind: libc::mode_t) -> Result<(OwnedFd, VnodeWatch), c_int> {
    // SAFETY: only makes a descriptor, owned below.
    let file = owned(unsafe { libc::fcntl(guest, libc::F_DUPFD_CLOEXEC, 0) })?;
    let seen = Seen::of(file.as_raw_fd())?;
    let timer = timer(Schedule {
        first: Some(LOOK_EVERY_NANOS),
        period: LOOK_EVERY_NANOS,
        clock: libc::CLOCK_MONOTONIC,
        absolute: false,
    })?;
    Ok((timer, VnodeWatch { file, seen }))
}
