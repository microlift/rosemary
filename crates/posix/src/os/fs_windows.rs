//! Files, by `std` and by mode.

use std::ffi::{CString, OsString};
use std::fs::{DirBuilder, File, FileType, OpenOptions, Permissions};
use std::io::Result;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::error::last;
use super::fd::AsRawFd;
use super::ffi::OsStrExt;
use crate::{c_int, mode_t, stat};

/// `std::fs::Metadata` with a file's identity, which that has no stable way to give.
#[derive(Clone, Debug)]
pub struct Metadata {
    std: std::fs::Metadata,
    stat: stat,
}

impl Metadata {
    pub fn file_type(&self) -> FileType {
        self.std.file_type()
    }

    pub fn is_dir(&self) -> bool {
        self.std.is_dir()
    }

    pub fn is_file(&self) -> bool {
        self.std.is_file()
    }

    pub fn is_symlink(&self) -> bool {
        self.std.is_symlink()
    }

    pub fn len(&self) -> u64 {
        self.stat.st_size as u64
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn permissions(&self) -> Permissions {
        self.std.permissions()
    }

    pub fn modified(&self) -> Result<SystemTime> {
        self.std.modified()
    }

    pub fn accessed(&self) -> Result<SystemTime> {
        self.std.accessed()
    }

    pub fn created(&self) -> Result<SystemTime> {
        self.std.created()
    }
}

/// What `std` is asked about for `path`: the name it has on the disk. Any directory
/// does for `/dev`, which is on no drive.
fn on_disk(path: &Path) -> PathBuf {
    match path == Path::new("/dev") {
        true => PathBuf::from("/"),
        false => crate::win::to_win32(&path.to_string_lossy()).into(),
    }
}

fn name(path: &Path) -> Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

fn stat_with(f: impl FnOnce(*mut stat) -> c_int) -> Result<stat> {
    // SAFETY: all integers, for which zero is a value.
    let mut out = unsafe { std::mem::zeroed() };
    match f(&mut out) {
        0 => Ok(out),
        _ => Err(last()),
    }
}

/// `std::fs::metadata`, whose answer has a file's identity on every host.
pub fn metadata(path: impl AsRef<Path>) -> Result<Metadata> {
    let name = name(path.as_ref())?;
    Ok(Metadata {
        // First, for its error, which tells more cases apart.
        // SAFETY: a NUL-terminated name and a writable structure.
        stat: stat_with(|out| unsafe { crate::stat(name.as_ptr(), out) })?,
        std: std::fs::metadata(on_disk(path.as_ref()))?,
    })
}

/// [`metadata`] of a link itself.
pub fn symlink_metadata(path: impl AsRef<Path>) -> Result<Metadata> {
    let name = name(path.as_ref())?;
    Ok(Metadata {
        // SAFETY: a NUL-terminated name and a writable structure.
        stat: stat_with(|out| unsafe { crate::lstat(name.as_ptr(), out) })?,
        std: std::fs::symlink_metadata(on_disk(path.as_ref()))?,
    })
}

/// [`metadata`] of an open file.
pub fn file_metadata(file: &File) -> Result<Metadata> {
    Ok(Metadata {
        std: file.metadata()?,
        // SAFETY: a writable structure.
        stat: stat_with(|out| unsafe { crate::fstat(file.as_raw_fd(), out) })?,
    })
}

/// `File::open`, for a directory.
pub fn open_directory(path: impl AsRef<Path>) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    let flags = windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    OpenOptionsExt::custom_flags(File::options().read(true), flags).open(on_disk(path.as_ref()))
}

/// Waits until what was made, renamed or removed in the directory `path` will last.
///
/// NTFS logs such changes itself, and Win32 has no way to wait for one directory's.
pub fn sync_directory(_path: impl AsRef<Path>) -> Result<()> {
    Ok(())
}

/// `std::fs::read_link`, spelled as the link was made.
pub fn read_link(path: impl AsRef<Path>) -> Result<PathBuf> {
    let target = std::fs::read_link(on_disk(path.as_ref()))?;
    Ok(PathBuf::from(crate::win::to_posix(target.as_os_str())))
}

/// `std::fs::canonicalize`, spelled with `/`.
pub fn canonicalize(path: impl AsRef<Path>) -> Result<PathBuf> {
    let name = name(path.as_ref())?;
    // SAFETY: a NUL-terminated name, and a string this call allocates and gives up.
    unsafe {
        let found = crate::realpath(name.as_ptr(), std::ptr::null_mut());
        if found.is_null() {
            return Err(last());
        }
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(
            std::ffi::CStr::from_ptr(found).to_bytes(),
        ));
        crate::free(found.cast());
        Ok(path)
    }
}

/// `std::path::absolute`, spelled with `/`.
pub fn absolute(path: impl AsRef<Path>) -> Result<PathBuf> {
    let path = path.as_ref();
    if crate::win::device_name(path).is_some() {
        return Ok(path.to_path_buf());
    }
    let absolute = std::path::absolute(path)?;
    Ok(PathBuf::from(crate::win::to_posix(absolute.as_os_str())))
}

/// `std::env::temp_dir`, spelled with `/`.
pub fn temp_dir() -> PathBuf {
    slashed(&std::env::temp_dir().to_string_lossy()).into()
}

/// The user's own directory, as the environment names it, spelled with `/`.
///
/// Windows sets `USERPROFILE`. A `HOME` is there only if the user wants another.
pub fn home() -> Option<OsString> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|home| !home.is_empty())
        .map(|home| crate::win::to_posix(&home).into())
}

/// `path` with `/` between its parts.
pub fn slashed(path: &str) -> String {
    crate::win::to_posix(path.as_ref())
}

/// Removes a file, or a link to anything.
pub fn remove_file(path: impl AsRef<Path>) -> Result<()> {
    let name = name(path.as_ref())?;
    // SAFETY: a NUL-terminated name.
    match unsafe { crate::unlink(name.as_ptr()) } {
        0 => Ok(()),
        _ => Err(last()),
    }
}

/// `std::fs::rename`, which replaces what a POSIX one does.
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    let (from, to) = (name(from.as_ref())?, name(to.as_ref())?);
    // SAFETY: NUL-terminated names.
    done(unsafe { crate::rename(from.as_ptr(), to.as_ptr()) })
}

/// What a file or directory given the permissions `mode` has from then on.
pub fn kept_mode(mode: u32, directory: bool) -> u32 {
    crate::win::kept_mode(mode, directory)
}

/// Gives `path` the permissions `mode`.
pub fn set_mode(path: impl AsRef<Path>, mode: u32) -> Result<()> {
    let name = name(path.as_ref())?;
    // SAFETY: a NUL-terminated name.
    match unsafe { crate::chmod(name.as_ptr(), mode as mode_t) } {
        0 => Ok(()),
        _ => Err(last()),
    }
}

/// Gives `file` the permissions `mode`.
pub fn set_file_mode(file: &File, mode: u32) -> Result<()> {
    // SAFETY: only integers.
    match unsafe { crate::fchmod(file.as_raw_fd(), mode as mode_t) } {
        0 => Ok(()),
        _ => Err(last()),
    }
}

pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> Result<()> {
    crate::win::make_symlink(&on_disk(target.as_ref()), &on_disk(link.as_ref()))
}

pub trait MetadataExt {
    fn stat(&self) -> &stat;

    fn dev(&self) -> u64 {
        self.stat().st_dev
    }

    fn ino(&self) -> u64 {
        self.stat().st_ino
    }

    fn mode(&self) -> u32 {
        self.stat().st_mode
    }

    fn nlink(&self) -> u64 {
        self.stat().st_nlink
    }

    fn uid(&self) -> u32 {
        self.stat().st_uid
    }

    fn gid(&self) -> u32 {
        self.stat().st_gid
    }

    fn rdev(&self) -> u64 {
        self.stat().st_rdev
    }

    fn size(&self) -> u64 {
        self.stat().st_size as u64
    }

    fn atime(&self) -> i64 {
        self.stat().st_atime
    }

    fn atime_nsec(&self) -> i64 {
        self.stat().st_atime_nsec
    }

    fn mtime(&self) -> i64 {
        self.stat().st_mtime
    }

    fn mtime_nsec(&self) -> i64 {
        self.stat().st_mtime_nsec
    }

    fn ctime(&self) -> i64 {
        self.stat().st_ctime
    }

    fn ctime_nsec(&self) -> i64 {
        self.stat().st_ctime_nsec
    }

    fn blksize(&self) -> u64 {
        self.stat().st_blksize as u64
    }

    fn blocks(&self) -> u64 {
        self.stat().st_blocks as u64
    }
}

impl MetadataExt for Metadata {
    fn stat(&self) -> &stat {
        &self.stat
    }
}

pub trait PermissionsExt {
    fn mode(&self) -> u32;
}

impl PermissionsExt for Permissions {
    /// Windows keeps one bit of a mode, and runs what it can run.
    fn mode(&self) -> u32 {
        if self.readonly() { 0o555 } else { 0o755 }
    }
}

pub trait FileTypeExt {
    fn is_fifo(&self) -> bool;
    fn is_socket(&self) -> bool;
    fn is_block_device(&self) -> bool;
    fn is_char_device(&self) -> bool;
}

/// None of these is a kind of file Windows has on a disk. The file that stands for a
/// socket is known by its mode, which a `FileType` does not have.
impl FileTypeExt for FileType {
    fn is_fifo(&self) -> bool {
        false
    }

    fn is_socket(&self) -> bool {
        false
    }

    fn is_block_device(&self) -> bool {
        false
    }

    fn is_char_device(&self) -> bool {
        false
    }
}

pub trait OpenOptionsExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
    fn custom_flags(&mut self, flags: c_int) -> &mut Self;
}

impl OpenOptionsExt for OpenOptions {
    /// A file made here is its owner's alone or not as its directory says.
    fn mode(&mut self, _: u32) -> &mut Self {
        self
    }

    /// Takes `O_NOFOLLOW`, with which a link is itself what is opened.
    fn custom_flags(&mut self, flags: c_int) -> &mut Self {
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        debug_assert_eq!(flags & !(crate::O_NOFOLLOW | crate::O_CLOEXEC), 0);
        let flags = match flags & crate::O_NOFOLLOW {
            0 => 0,
            _ => FILE_FLAG_OPEN_REPARSE_POINT,
        };
        std::os::windows::fs::OpenOptionsExt::custom_flags(self, flags)
    }
}

pub trait DirBuilderExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

impl DirBuilderExt for DirBuilder {
    /// As [`OpenOptionsExt::mode`].
    fn mode(&mut self, _: u32) -> &mut Self {
        self
    }
}

pub trait FileExt {
    fn read_at(&self, out: &mut [u8], offset: u64) -> Result<usize>;
    fn write_at(&self, data: &[u8], offset: u64) -> Result<usize>;

    fn read_exact_at(&self, mut out: &mut [u8], mut offset: u64) -> Result<()> {
        while !out.is_empty() {
            match self.read_at(out, offset)? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                n => {
                    out = &mut out[n..];
                    offset += n as u64;
                }
            }
        }
        Ok(())
    }

    fn write_all_at(&self, mut data: &[u8], mut offset: u64) -> Result<()> {
        while !data.is_empty() {
            match self.write_at(data, offset)? {
                0 => return Err(std::io::ErrorKind::WriteZero.into()),
                n => {
                    data = &data[n..];
                    offset += n as u64;
                }
            }
        }
        Ok(())
    }
}

impl FileExt for File {
    fn read_at(&self, out: &mut [u8], offset: u64) -> Result<usize> {
        // SAFETY: a buffer with its length.
        let read = unsafe {
            crate::pread(
                self.as_raw_fd(),
                out.as_mut_ptr().cast(),
                out.len(),
                offset as i64,
            )
        };
        usize::try_from(read).map_err(|_| last())
    }

    fn write_at(&self, data: &[u8], offset: u64) -> Result<usize> {
        // SAFETY: a buffer with its length.
        let written = unsafe {
            crate::pwrite(
                self.as_raw_fd(),
                data.as_ptr().cast(),
                data.len(),
                offset as i64,
            )
        };
        usize::try_from(written).map_err(|_| last())
    }
}

/// A file's time as `std` has it.
pub fn time(seconds: i64, nanos: i64) -> SystemTime {
    let whole = Duration::from_secs(seconds.unsigned_abs());
    let start = match seconds < 0 {
        true => UNIX_EPOCH - whole,
        false => UNIX_EPOCH + whole,
    };
    start + Duration::from_nanos(nanos as u64)
}

/// The file `fd` is, for `std`'s reading and writing, and still the caller's to close.
///
/// # Safety
/// `fd` must stay open for as long as this is used.
pub unsafe fn borrowed(fd: c_int) -> std::mem::ManuallyDrop<BorrowedFile> {
    std::mem::ManuallyDrop::new(BorrowedFile(fd))
}

pub fn is_regular(file: &BorrowedFile) -> bool {
    file.stat()
        .is_ok_and(|stat| stat.st_mode & crate::S_IFMT == crate::S_IFREG)
}

/// A descriptor used as `std` uses a `File`, which on Windows can only own a handle.
pub struct BorrowedFile(c_int);

fn length(result: crate::ssize_t) -> Result<usize> {
    usize::try_from(result).map_err(|_| last())
}

impl BorrowedFile {
    fn stat(&self) -> Result<stat> {
        // SAFETY: all integers, for which zero is a value.
        let mut out: stat = unsafe { std::mem::zeroed() };
        // SAFETY: a writable structure.
        done(unsafe { crate::fstat(self.0, &mut out) }).map(|_| out)
    }

    pub fn set_len(&self, len: u64) -> Result<()> {
        // SAFETY: only integers.
        done(unsafe { crate::ftruncate(self.0, len as crate::off_t) })
    }

    pub fn sync_all(&self) -> Result<()> {
        // SAFETY: only an integer.
        done(unsafe { crate::fsync(self.0) })
    }
}

fn done(status: c_int) -> Result<()> {
    match status {
        0 => Ok(()),
        _ => Err(last()),
    }
}

impl std::io::Read for &BorrowedFile {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        // SAFETY: a writable buffer with its length.
        length(unsafe { crate::read(self.0, out.as_mut_ptr().cast(), out.len()) })
    }
}

impl std::io::Write for &BorrowedFile {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        // SAFETY: a buffer with its length.
        length(unsafe { crate::write(self.0, data.as_ptr().cast(), data.len()) })
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

impl std::io::Seek for &BorrowedFile {
    fn seek(&mut self, to: std::io::SeekFrom) -> Result<u64> {
        let (offset, whence) = match to {
            std::io::SeekFrom::Start(at) => (at as crate::off_t, crate::SEEK_SET),
            std::io::SeekFrom::End(by) => (by, crate::SEEK_END),
            std::io::SeekFrom::Current(by) => (by, crate::SEEK_CUR),
        };
        // SAFETY: only integers.
        u64::try_from(unsafe { crate::lseek(self.0, offset, whence) }).map_err(|_| last())
    }
}
