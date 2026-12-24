//! The host object behind `EVFILT_VNODE` on Windows: a timer, on which the file is
//! compared with what it was.
//!
//! Windows announces changes to a directory's entries, but not to one open file, and
//! Wine does not everywhere pass on what its host would say.

use libc::os::fd::{AsRawFd, OwnedFd};
use libc::os::fs::MetadataExt;
use std::ffi::c_int;
use std::path::{Path, PathBuf};

use super::*;

/// How often a file is looked at.
///
/// FIXME (ACCURACY): changes that undo each other between two looks go unseen.
const LOOK_EVERY_NANOS: u64 = 50_000_000;

/// What an `EVFILT_VNODE` registration compares.
struct Seen {
    status: libc::stat,
    /// Where the file is, when that is known.
    path: Option<PathBuf>,
}

impl Seen {
    fn of(file: c_int) -> Result<Self, c_int> {
        Ok(Seen {
            status: status(file)?,
            path: starnix::fd::path(file),
        })
    }

    /// What there is to compare now, and whether the file has left where it was.
    ///
    /// FIXME (ACCURACY): Wine keeps answering what a file was opened as. There a file
    /// that has moved is lost sight of, and only the first move is told of.
    fn again(&self, file: c_int) -> Result<(Self, bool), c_int> {
        let is_here = |path: &PathBuf| leads_to(path, &self.status);
        let path = self.path.clone().filter(is_here);
        let moved = path.is_none() && self.path.is_some();
        let now = Seen {
            status: status(file)?,
            path: path.or_else(|| starnix::fd::path(file).filter(is_here)),
        };
        Ok((now, moved))
    }

    /// The notes that say how `now` differs from this.
    fn notes(&self, now: &Seen, moved: bool) -> u32 {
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
        if is.st_nlink == was.st_nlink && moved {
            notes |= NOTE_RENAME;
        }
        notes
    }
}

/// Whether `path` is that of the file with this status.
fn leads_to(path: &Path, file: &libc::stat) -> bool {
    libc::os::fs::symlink_metadata(path)
        .is_ok_and(|there| (there.dev(), there.ino()) == (file.st_dev, file.st_ino))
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
        let Ok((now, moved)) = self.seen.again(self.file.as_raw_fd()) else {
            return (0, false);
        };
        let notes = self.seen.notes(&now, moved);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_rename_of_a_watched_file_is_told_of_once() {
        let directory = std::env::temp_dir().join(format!("vnode-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let names = ["a", "a.1", "a.2"].map(|name| directory.join(name));
        std::fs::write(&names[0], "log").unwrap();
        let file = std::fs::File::open(&names[0]).unwrap();
        let look = |seen: Seen| {
            let (now, moved) = seen.again(file.as_raw_fd()).unwrap();
            (seen.notes(&now, moved) & NOTE_RENAME, now)
        };
        let mut seen = Seen::of(file.as_raw_fd()).unwrap();
        for pair in names.windows(2) {
            std::fs::rename(&pair[0], &pair[1]).unwrap();
            let (first, now) = look(seen);
            let (second, now) = look(now);
            assert_eq!((first, second), (NOTE_RENAME, 0), "to {:?}", pair[1]);
            if now.path.is_none() {
                eprintln!("skipped the second: this host does not say where a file went");
                break;
            }
            seen = now;
        }
        drop(file);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
