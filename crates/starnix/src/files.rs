//! What a process has open, mapped and works in, one file at a time.

use std::io;
use std::path::PathBuf;

use crate::process::{DescriptorKind, Region, me};
use crate::sys;

/// A file, with the path the kernel knows it by.
#[derive(Clone)]
pub struct NamedFile {
    pub stat: libc::stat,
    /// `None` for one that has no name, or has lost it.
    pub path: Option<PathBuf>,
}

/// The directories a process resolves paths from.
#[derive(Clone)]
pub struct Directories {
    pub working: NamedFile,
    /// `None` for a process whose root is the system's.
    pub root: Option<NamedFile>,
}

/// What a descriptor leads to, for the kinds that are not sockets.
#[derive(Clone)]
pub enum Object {
    /// The path is as [`NamedFile::path`].
    File { path: Option<PathBuf> },
    /// Opaque identities for this end and the other, which match between
    /// processes. The other end's is 0 where it has gone or is not known.
    Pipe { handle: u64, peer: u64 },
    /// The host's own state bits for a kqueue; 0 on a host without one.
    Queue { state: u32 },
}

/// An open descriptor of some process.
#[derive(Clone)]
pub struct OpenDescriptor {
    pub read: bool,
    pub write: bool,
    /// The host's `O_*` status flags, without the access mode.
    pub flags: libc::c_int,
    pub close_on_exec: bool,
    pub offset: i64,
    pub stat: libc::stat,
    pub object: Object,
}

/// A mapping and the file behind it, if one is.
#[derive(Clone)]
pub struct Mapping {
    pub region: Region,
    pub file: Option<NamedFile>,
}

/// The working and root directories of `pid`. A host that shows only this
/// process's refuses any other with `Unsupported`.
pub fn directories(pid: i32) -> io::Result<Directories> {
    own_if_unsupported(pid, sys::files::directories(pid), own_directories)
}

/// What `fd` is in process `pid`, or `EBADF` if it is not a `kind`. Sockets are
/// [`crate::socket`]'s to describe. Refuses as [`directories`] does.
pub fn descriptor(pid: i32, fd: i32, kind: DescriptorKind) -> io::Result<OpenDescriptor> {
    if kind == DescriptorKind::Socket {
        return Err(io::ErrorKind::Unsupported.into());
    }
    own_if_unsupported(pid, sys::files::descriptor(pid, fd, kind), || {
        own_descriptor(fd, kind)
    })
}

/// The mapping of `pid` that holds `address`, or else the next one after it.
/// `None` past the last.
pub fn mapping(pid: i32, address: u64) -> io::Result<Option<Mapping>> {
    sys::files::mapping(pid, address)
}

fn own_if_unsupported<T>(
    pid: i32,
    answer: io::Result<T>,
    own: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    match answer {
        Err(error) if error.kind() == io::ErrorKind::Unsupported && pid == me() => own(),
        answer => answer,
    }
}

fn own_directories() -> io::Result<Directories> {
    Ok(Directories {
        working: NamedFile {
            stat: stat_of(c".")?,
            path: std::env::current_dir().ok(),
        },
        root: None,
    })
}

fn own_descriptor(fd: i32, kind: DescriptorKind) -> io::Result<OpenDescriptor> {
    let listed = crate::process::descriptors()?
        .into_iter()
        .any(|entry| entry.fd == fd && entry.kind == kind);
    if !listed {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    // SAFETY: a zeroed `struct stat` is what the host is asked to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `stat` is a live local; the rest take no pointers.
    let (rc, flags, descriptor, offset) = unsafe {
        (
            libc::fstat(fd, &mut stat),
            libc::fcntl(fd, libc::F_GETFL),
            libc::fcntl(fd, libc::F_GETFD),
            libc::lseek(fd, 0, libc::SEEK_CUR),
        )
    };
    if rc != 0 || flags < 0 || descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    let mode = flags & libc::O_ACCMODE;
    Ok(OpenDescriptor {
        read: mode != libc::O_WRONLY,
        write: mode != libc::O_RDONLY,
        flags: flags & !libc::O_ACCMODE,
        close_on_exec: descriptor & libc::FD_CLOEXEC != 0,
        // A pipe has no offset to ask for.
        offset: offset.max(0),
        stat,
        object: match kind {
            DescriptorKind::Pipe => Object::Pipe {
                handle: stat.st_ino as u64,
                peer: 0,
            },
            DescriptorKind::Queue => Object::Queue { state: 0 },
            _ => Object::File {
                path: crate::fd::resolved(fd),
            },
        },
    })
}

/// `stat`, following links.
pub(crate) fn stat_of(path: &std::ffi::CStr) -> io::Result<libc::stat> {
    // SAFETY: a zeroed `struct stat` is what the host is asked to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a live local.
    match unsafe { libc::stat(path.as_ptr(), &mut stat) } {
        0 => Ok(stat),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The backend of a host that describes no process's files.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) mod unsupported {
    use super::*;

    pub fn directories(_pid: i32) -> io::Result<Directories> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn descriptor(_pid: i32, _fd: i32, _kind: DescriptorKind) -> io::Result<OpenDescriptor> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Regions are listed; what is behind them is not.
    pub fn mapping(pid: i32, address: u64) -> io::Result<Option<Mapping>> {
        Ok(crate::process::regions_of(pid)?
            .into_iter()
            .find(|region| region.end > address)
            .map(|region| Mapping { region, file: None }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libc::os::fd::AsRawFd;
    use std::io::Write;

    #[test]
    fn the_working_directory_is_named() {
        let working = directories(me()).unwrap().working;
        let expected = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(working.path.unwrap().canonicalize().unwrap(), expected);
    }

    #[test]
    fn an_open_file_reports_its_path_access_and_offset() {
        let path = std::env::temp_dir().join(format!("starnix-files-{}", std::process::id()));
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"four").unwrap();
        let open = descriptor(me(), file.as_raw_fd(), DescriptorKind::File).unwrap();
        let Object::File { path: Some(named) } = &open.object else {
            panic!("a file with a path");
        };
        assert_eq!(named.canonicalize().unwrap(), path.canonicalize().unwrap());
        assert_eq!((open.read, open.write), (false, true));
        assert_eq!((open.offset, open.stat.st_size as i64), (4, 4));
        assert!(open.close_on_exec);
        std::fs::remove_file(&path).unwrap();
        let wrong = descriptor(me(), file.as_raw_fd(), DescriptorKind::Pipe);
        assert!(wrong.is_err(), "a file is not a pipe");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn the_ends_of_a_pipe_name_each_other() {
        let (reader, writer) = std::io::pipe().unwrap();
        let end = |fd| match descriptor(me(), fd, DescriptorKind::Pipe).unwrap() {
            OpenDescriptor {
                object: Object::Pipe { handle, peer },
                ..
            } => (handle, peer),
            _ => panic!("a pipe"),
        };
        let (reader, writer) = (end(reader.as_raw_fd()), end(writer.as_raw_fd()));
        assert_eq!(reader, (writer.1, writer.0));
        assert_ne!(reader.0, writer.0);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn this_functions_mapping_is_backed_by_the_test_program() {
        let here = this_functions_mapping_is_backed_by_the_test_program as *const () as u64;
        let found = mapping(me(), here).unwrap().unwrap();
        assert!((found.region.start..found.region.end).contains(&here));
        let path = found.file.unwrap().path.unwrap();
        let program = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert_eq!(path.canonicalize().unwrap(), program);
        assert!(mapping(me(), u64::MAX).unwrap().is_none());
    }
}
