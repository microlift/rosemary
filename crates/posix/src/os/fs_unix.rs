//! Files, by `std` and by mode.

use std::ffi::OsString;
use std::fs::File;
use std::io::Result;
use std::path::{Path, PathBuf};

pub use std::fs::Metadata;
pub use std::os::unix::fs::*;

/// `std::fs::metadata`, whose answer has a file's identity on every host.
pub fn metadata(path: impl AsRef<Path>) -> Result<Metadata> {
    std::fs::metadata(path)
}

/// [`metadata`] of a link itself.
pub fn symlink_metadata(path: impl AsRef<Path>) -> Result<Metadata> {
    std::fs::symlink_metadata(path)
}

/// [`metadata`] of an open file.
pub fn file_metadata(file: &File) -> Result<Metadata> {
    file.metadata()
}

/// `File::open`, for a directory.
pub fn open_directory(path: impl AsRef<Path>) -> Result<File> {
    File::open(path)
}

/// Waits until what was made, renamed or removed in the directory `path` will last.
pub fn sync_directory(path: impl AsRef<Path>) -> Result<()> {
    File::open(path)?.sync_all()
}

/// `std::fs::read_link`, spelled as the link was made.
pub fn read_link(path: impl AsRef<Path>) -> Result<PathBuf> {
    std::fs::read_link(path)
}

/// `std::fs::canonicalize`, spelled with `/`.
pub fn canonicalize(path: impl AsRef<Path>) -> Result<PathBuf> {
    std::fs::canonicalize(path)
}

/// `std::path::absolute`, spelled with `/`.
pub fn absolute(path: impl AsRef<Path>) -> Result<PathBuf> {
    std::path::absolute(path)
}

/// `std::env::temp_dir`, spelled with `/`.
pub fn temp_dir() -> PathBuf {
    std::env::temp_dir()
}

/// The user's own directory, as the environment names it.
pub fn home() -> Option<OsString> {
    std::env::var_os("HOME").filter(|home| !home.is_empty())
}

/// `path` with `/` between its parts.
pub fn slashed(path: &str) -> String {
    path.to_owned()
}

/// Removes a file, or a link to anything.
pub fn remove_file(path: impl AsRef<Path>) -> Result<()> {
    std::fs::remove_file(path)
}

/// `std::fs::rename`, which replaces what a POSIX one does.
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    std::fs::rename(from, to)
}

/// What a file or directory given the permissions `mode` has from then on.
pub fn kept_mode(mode: u32, _directory: bool) -> u32 {
    mode
}

/// Gives `path` the permissions `mode`.
pub fn set_mode(path: impl AsRef<Path>, mode: u32) -> Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Gives `file` the permissions `mode`.
pub fn set_file_mode(file: &File, mode: u32) -> Result<()> {
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// What [`borrowed`] lends.
pub type BorrowedFile = File;

pub fn is_regular(file: &BorrowedFile) -> bool {
    file.metadata().is_ok_and(|meta| meta.is_file())
}

/// The file `fd` is, for `std`'s reading and writing, and still the caller's to close.
///
/// # Safety
/// `fd` must stay open for as long as this is used.
pub unsafe fn borrowed(fd: crate::c_int) -> std::mem::ManuallyDrop<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: the caller's descriptor, which `ManuallyDrop` leaves open.
    std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) })
}
