//! Linux: `/proc/<pid>/{cwd,root,fd,fdinfo,maps}`.

use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};

use crate::files::{Directories, Mapping, NamedFile, Object, OpenDescriptor, stat_of};
use crate::process::{DescriptorKind, me};

fn base(pid: i32) -> String {
    match pid == me() {
        true => "/proc/self".into(),
        false => format!("/proc/{pid}"),
    }
}

/// What a `/proc` link leads to. The kernel follows it to the file itself, so
/// the `stat` holds even where the name no longer does.
fn linked(link: &str) -> io::Result<NamedFile> {
    let stat = stat_of(&CString::new(link)?)?;
    let target = std::fs::read_link(link)?;
    // An unlinked file's name comes with " (deleted)" after it, and a kernel
    // object's (`anon_inode:[eventfd]`) is not a path.
    let named = stat.st_nlink != 0 && target.is_absolute();
    Ok(NamedFile {
        stat,
        path: named.then_some(target),
    })
}

pub fn directories(pid: i32) -> io::Result<Directories> {
    let base = base(pid);
    let root = linked(&format!("{base}/root"))?;
    Ok(Directories {
        working: linked(&format!("{base}/cwd"))?,
        root: (root.path.as_deref() != Some(Path::new("/"))).then_some(root),
    })
}

/// The `pos` and `flags` lines of an `fdinfo` file; the flags are in octal.
fn position_and_flags(text: &str) -> Option<(i64, libc::c_int)> {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
    };
    Some((
        field("pos")?.parse().ok()?,
        libc::c_int::from_str_radix(field("flags")?, 8).ok()?,
    ))
}

pub fn descriptor(pid: i32, fd: i32, kind: DescriptorKind) -> io::Result<OpenDescriptor> {
    let base = base(pid);
    let link = format!("{base}/fd/{fd}");
    let target = std::fs::read_link(&link).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => io::Error::from_raw_os_error(libc::EBADF),
        _ => error,
    })?;
    if super::descriptor_kind(&target) != kind {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    let file = linked(&link)?;
    let text = std::fs::read_to_string(format!("{base}/fdinfo/{fd}"))?;
    let (offset, flags) = position_and_flags(&text).ok_or(io::ErrorKind::InvalidData)?;
    let mode = flags & libc::O_ACCMODE;
    let (read, write) = (mode != libc::O_WRONLY, mode != libc::O_RDONLY);
    Ok(OpenDescriptor {
        read,
        write,
        flags: flags & !(libc::O_ACCMODE | libc::O_CLOEXEC),
        close_on_exec: flags & libc::O_CLOEXEC != 0,
        offset,
        object: match kind {
            // Both ends share one inode; the low bit tells them apart.
            DescriptorKind::Pipe => {
                let handle = file.stat.st_ino << 1 | u64::from(write);
                Object::Pipe {
                    handle,
                    peer: handle ^ 1,
                }
            }
            DescriptorKind::Queue => Object::Queue { state: 0 },
            _ => Object::File { path: file.path },
        },
        stat: file.stat,
    })
}

pub fn mapping(pid: i32, address: u64) -> io::Result<Option<Mapping>> {
    let base = base(pid);
    let Some((region, backing)) =
        crate::sys::procmap::mapping_from(&format!("{base}/maps"), address)?
    else {
        return Ok(None);
    };
    let file = backing.and_then(|backing| {
        let path = backing.path?;
        // The path is the process's own, so it is read through its root.
        let through =
            PathBuf::from(format!("{base}/root")).join(path.strip_prefix("/").unwrap_or(&path));
        let through = CString::new(through.into_os_string().into_encoded_bytes()).ok()?;
        // A different file at the path is not the one mapped.
        let stat = stat_of(&through)
            .ok()
            .filter(|stat| stat.st_ino == backing.inode)?;
        Some(NamedFile {
            stat,
            path: Some(path),
        })
    });
    Ok(Some(Mapping { region, file }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fdinfo_gives_the_offset_and_the_octal_flags() {
        let text = "pos:\t1024\nflags:\t02100001\nmnt_id:\t29\nino:\t7\n";
        assert_eq!(position_and_flags(text), Some((1024, 0o2100001)));
        assert_eq!(position_and_flags("pos:\t0\n"), None);
    }
}
