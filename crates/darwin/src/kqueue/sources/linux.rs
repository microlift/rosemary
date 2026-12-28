//! The host object behind `EVFILT_VNODE` on Linux: an inotify instance.

use libc::os::fd::{AsRawFd, OwnedFd};
use std::ffi::c_int;

use super::*;

/// The path that names whatever `fd` is open on, deleted or not.
fn proc_path(fd: c_int) -> std::ffi::CString {
    std::ffi::CString::new(format!("/proc/self/fd/{fd}")).expect("no interior NUL")
}

/// What an `EVFILT_VNODE` registration keeps beside its inotify.
pub(super) struct VnodeWatch {
    /// An `O_PATH` reference of this source's own, so a guest closing its
    /// descriptor does not take the file from under the watch.
    file: OwnedFd,
    directory: bool,
    /// The inotify watch on a directory's parent, which is the only
    /// place a removed directory is heard of while it is still open.
    parent: Option<c_int>,
    size: i64,
    links: u64,
}

impl VnodeWatch {
    /// The notes `inotify` reported since the last call, and whether the
    /// file was revoked.
    pub(super) fn collect(&mut self, inotify: c_int) -> (u32, bool) {
        let Self {
            file,
            directory,
            parent,
            size,
            links,
        } = self;
        // Aligned for `inotify_event`, and room for many at once.
        let mut buffer = [0u64; 512];
        let mut hints = 0;
        let mut revoked = false;
        let mut recheck_links = false;
        let mut moved = false;
        loop {
            // SAFETY: the buffer, with its size; the inotify is non-blocking.
            let read =
                unsafe { libc::read(inotify, buffer.as_mut_ptr().cast(), size_of_val(&buffer)) };
            if read <= 0 {
                break;
            }
            // SAFETY: the kernel wrote `read` bytes of whole events.
            let bytes =
                unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), read as usize) };
            let mut offset = 0;
            while offset + size_of::<libc::inotify_event>() <= bytes.len() {
                // SAFETY: a whole `inotify_event` header at `offset`.
                let event = unsafe {
                    bytes
                        .as_ptr()
                        .add(offset)
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                offset += size_of::<libc::inotify_event>() + event.len as usize;
                let from_parent = Some(event.wd) == *parent;
                let named = event.len != 0;
                let mask = event.mask;
                if from_parent {
                    // A directory left the parent: perhaps the watched one.
                    recheck_links |= mask & libc::IN_ISDIR != 0;
                    continue;
                }
                if mask & libc::IN_UNMOUNT != 0 {
                    revoked = true;
                } else if named {
                    // A directory's entries changed: Darwin's `NOTE_WRITE` on
                    // it, and `NOTE_LINK` too when the entry is a directory,
                    // whose `..` is one of its links.
                    if mask
                        & (libc::IN_CREATE
                            | libc::IN_DELETE
                            | libc::IN_MOVED_FROM
                            | libc::IN_MOVED_TO)
                        != 0
                    {
                        hints |= NOTE_WRITE;
                        if mask & libc::IN_ISDIR != 0 {
                            hints |= NOTE_LINK;
                        }
                    }
                } else if mask & libc::IN_MODIFY != 0 {
                    hints |= NOTE_WRITE;
                    if let Ok(now) = status(file.as_raw_fd()) {
                        if now.st_size > *size {
                            hints |= NOTE_EXTEND;
                        }
                        *size = now.st_size;
                    }
                } else if mask & libc::IN_ATTRIB != 0 {
                    // Linux tells a link count change apart from other
                    // attribute changes only by the count itself.
                    match status(file.as_raw_fd()) {
                        Ok(now) if now.st_nlink as u64 != *links => recheck_links = true,
                        _ => hints |= NOTE_ATTRIB,
                    }
                } else if mask & libc::IN_MOVE_SELF != 0 {
                    hints |= NOTE_RENAME;
                    moved = true;
                } else if mask & libc::IN_DELETE_SELF != 0 {
                    hints |= NOTE_DELETE;
                }
            }
        }
        if recheck_links && let Ok(now) = status(file.as_raw_fd()) {
            let count = now.st_nlink as u64;
            if count != *links {
                hints |= NOTE_LINK;
                if count == 0 {
                    hints |= NOTE_DELETE;
                }
                *links = count;
            }
        }
        if moved && *directory {
            *parent = watch_parent(inotify, file.as_raw_fd(), *parent);
        }
        (hints, revoked)
    }
}

/// `EVFILT_VNODE`: an inotify instance watching the file `guest` is open on.
pub(super) fn vnode(guest: c_int, kind: libc::mode_t) -> Result<(OwnedFd, VnodeWatch), c_int> {
    // SAFETY: a NUL-terminated path; the descriptor is owned below.
    let file =
        owned(unsafe { libc::open(proc_path(guest).as_ptr(), libc::O_PATH | libc::O_CLOEXEC) })?;
    // SAFETY: plain flags; the descriptor is owned below.
    let inotify = owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) })?;
    let mask = libc::IN_MODIFY
        | libc::IN_ATTRIB
        | libc::IN_MOVE_SELF
        | libc::IN_DELETE_SELF
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO;
    // SAFETY: a NUL-terminated path naming this source's own reference.
    let watch = unsafe {
        libc::inotify_add_watch(
            inotify.as_raw_fd(),
            proc_path(file.as_raw_fd()).as_ptr(),
            mask,
        )
    };
    if watch < 0 {
        return Err(match crate::errno::get() {
            // Not a file inotify can watch (a pipe, say): not a vnode either.
            libc::ENOENT | libc::EACCES => libc::EINVAL,
            errno => errno,
        });
    }
    let now = status(file.as_raw_fd())?;
    let directory = kind == libc::S_IFDIR;
    let parent = match directory {
        true => watch_parent(inotify.as_raw_fd(), file.as_raw_fd(), None),
        false => None,
    };
    Ok((
        inotify,
        VnodeWatch {
            file,
            directory,
            parent,
            size: now.st_size,
            links: now.st_nlink as u64,
        },
    ))
}

/// Watch the current parent of directory `file` for entries leaving it, in
/// place of `previous`. Unlinking a file is an attribute change on the file
/// itself; removing a directory is heard of only on its parent.
fn watch_parent(inotify: c_int, file: c_int, previous: Option<c_int>) -> Option<c_int> {
    if let Some(previous) = previous {
        // SAFETY: a watch on this source's own inotify.
        unsafe { libc::inotify_rm_watch(inotify, previous) };
    }
    let dotdot = c"..";
    // SAFETY: an `O_PATH` directory reference and a NUL-terminated name.
    let parent =
        owned(unsafe { libc::openat(file, dotdot.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) })
            .ok()?;
    // SAFETY: a NUL-terminated path naming the parent just opened.
    let watch = unsafe {
        libc::inotify_add_watch(
            inotify,
            proc_path(parent.as_raw_fd()).as_ptr(),
            libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_ONLYDIR,
        )
    };
    (watch >= 0).then_some(watch)
}
