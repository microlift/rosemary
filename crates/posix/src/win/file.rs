//! Files, directories and the console.

use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_HANDLE_EOF, ERROR_LOCK_VIOLATION, FILETIME, GENERIC_EXECUTE, GENERIC_READ,
    GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetNumberOfConsoleInputEvents, INPUT_RECORD, KEY_EVENT, PeekConsoleInputW,
};
use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};
use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;

use super::errno::{Res, check, count, from_io, last, returning, status};
use super::fd::{Changes, Object, READY, get, open_object};
use super::lock::{Held, Mutex};
use super::path::{at, from_c, wide};
use super::*;

/// How much is moved in one call; Win32 counts in 32 bits.
const MAX_TRANSFER: usize = 1 << 30;

pub(crate) const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// 1601, where Windows counts from, to 1970, in its units of 100 ns.
const EPOCH_OFFSET: i64 = 116_444_736_000_000_000;
const UNITS_PER_SECOND: i64 = 10_000_000;

pub(crate) fn to_unix(units: i64) -> timespec {
    let units = units - EPOCH_OFFSET;
    timespec {
        tv_sec: units.div_euclid(UNITS_PER_SECOND),
        tv_nsec: units.rem_euclid(UNITS_PER_SECOND) * 100,
    }
}

pub(crate) fn units(time: FILETIME) -> i64 {
    (i64::from(time.dwHighDateTime) << 32) | i64::from(time.dwLowDateTime)
}

fn from_unix(time: timespec) -> FILETIME {
    let units = time.tv_sec * UNITS_PER_SECOND + time.tv_nsec / 100 + EPOCH_OFFSET;
    FILETIME {
        dwLowDateTime: units as u32,
        dwHighDateTime: (units >> 32) as u32,
    }
}

fn overlapped(offset: u64) -> OVERLAPPED {
    OVERLAPPED {
        Anonymous: OVERLAPPED_0 {
            Anonymous: OVERLAPPED_0_0 {
                Offset: offset as u32,
                OffsetHigh: (offset >> 32) as u32,
            },
        },
        ..Default::default()
    }
}

/// Reads at `offset`, which on a handle opened for synchronous use also moves its
/// file pointer.
pub(crate) fn read_at(handle: HANDLE, out: &mut [u8], offset: u64) -> Res<usize> {
    let mut position = overlapped(offset);
    let mut read = 0;
    let len = out.len().min(MAX_TRANSFER) as u32;
    // SAFETY: a buffer with its length, and an offset that outlives the call.
    let ok = unsafe { ReadFile(handle, out.as_mut_ptr(), len, &mut read, &mut position) };
    // SAFETY: reads this thread's last-error value.
    if ok == 0 && unsafe { GetLastError() } != ERROR_HANDLE_EOF {
        return Err(last());
    }
    Ok(read as usize)
}

pub(crate) fn file_size(handle: HANDLE) -> Res<u64> {
    let mut size = 0;
    // SAFETY: a writable count.
    check(unsafe { GetFileSizeEx(handle, &mut size) })?;
    Ok(size as u64)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Regular,
    Directory,
    /// A console or `NUL`.
    Character,
}

/// An open file. The handle's own file pointer is the description's offset, so a
/// child that inherits the handle inherits that too.
pub(crate) struct File {
    handle: HANDLE,
    /// Whether closing this closes the handle.
    owned: bool,
    kind: Kind,
    append: bool,
    /// Held while the file pointer is somewhere other than the caller left it.
    pointer: Mutex<()>,
}

// SAFETY: file handles may be used from any thread.
unsafe impl Send for File {}
unsafe impl Sync for File {}

impl Drop for File {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: this file's own handle, closed once.
            unsafe { CloseHandle(self.handle) };
        }
    }
}

impl File {
    /// Takes an open handle; `owned` says whether to close it too.
    pub fn new(handle: HANDLE, owned: bool, append: bool) -> Self {
        let kind = match attributes(handle) {
            _ if is_character(handle) => Kind::Character,
            Ok(info) if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 => Kind::Directory,
            _ => Kind::Regular,
        };
        File {
            handle,
            owned,
            kind,
            append,
            pointer: Mutex::new(()),
        }
    }

    pub fn handle(&self) -> HANDLE {
        self.handle
    }

    fn pointer(&self) -> Held<std::sync::MutexGuard<'_, ()>> {
        self.pointer.lock()
    }

    fn seek(&self, offset: i64, method: u32) -> Res<i64> {
        let mut now = 0;
        // SAFETY: a writable count.
        check(unsafe { SetFilePointerEx(self.handle, offset, &mut now, method) })?;
        Ok(now)
    }

    /// Runs `f` and puts the file pointer back.
    fn keeping_pointer<R>(&self, f: impl FnOnce() -> Res<R>) -> Res<R> {
        let _held = self.pointer();
        let before = self.seek(0, FILE_CURRENT)?;
        let result = f();
        self.seek(before, FILE_BEGIN)?;
        result
    }

    fn write_with(&self, data: &[u8], position: Option<u64>) -> Res<usize> {
        let mut position = position.map(overlapped);
        let mut written = 0;
        let len = data.len().min(MAX_TRANSFER) as u32;
        let at = position
            .as_mut()
            .map_or(std::ptr::null_mut(), |p| p as *mut _);
        // SAFETY: a buffer with its length, and an offset that outlives the call.
        check(unsafe { WriteFile(self.handle, data.as_ptr(), len, &mut written, at) })?;
        Ok(written as usize)
    }

    fn pread(&self, out: &mut [u8], offset: off_t) -> Res<usize> {
        let offset = u64::try_from(offset).map_err(|_| EINVAL)?;
        match self.kind {
            Kind::Character => Err(ESPIPE),
            Kind::Directory => Err(EISDIR),
            Kind::Regular => self.keeping_pointer(|| read_at(self.handle, out, offset)),
        }
    }

    fn pwrite(&self, data: &[u8], offset: off_t) -> Res<usize> {
        let offset = u64::try_from(offset).map_err(|_| EINVAL)?;
        match self.kind {
            Kind::Character => Err(ESPIPE),
            _ => self.keeping_pointer(|| self.write_with(data, Some(offset))),
        }
    }

    fn set_len(&self, len: off_t) -> Res<()> {
        let len = i64::try_from(u64::try_from(len).map_err(|_| EINVAL)?).map_err(|_| EFBIG)?;
        let info = FILE_END_OF_FILE_INFO { EndOfFile: len };
        // SAFETY: the structure this class takes, with its size.
        check(unsafe {
            SetFileInformationByHandle(
                self.handle,
                FileEndOfFileInfo,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )
        })
    }

    fn set_times(&self, times: [timespec; 2]) -> Res<()> {
        let now = super::time::realtime();
        let value = |time: timespec| match time.tv_nsec {
            UTIME_OMIT => None,
            UTIME_NOW => Some(from_unix(now)),
            _ => Some(from_unix(time)),
        };
        let [accessed, modified] = times.map(value);
        let pointer = |time: &Option<FILETIME>| time.as_ref().map_or(std::ptr::null(), |t| t as _);
        // SAFETY: times this function owns, or null for one to leave alone.
        check(unsafe {
            SetFileTime(
                self.handle,
                std::ptr::null(),
                pointer(&accessed),
                pointer(&modified),
            )
        })
    }

    /// `F_GETLK`, `F_SETLK` and `F_SETLKW`.
    ///
    /// FIXME (ACCURACY): Windows holds a lock by handle, so one process's locks on a
    /// file conflict through two descriptors, and unlocking part of a range fails.
    pub fn lock(&self, command: c_int, lock: &mut flock) -> Res<c_int> {
        let base = match c_int::from(lock.l_whence) {
            SEEK_SET => 0,
            SEEK_CUR => self.seek(0, FILE_CURRENT)?,
            SEEK_END => file_size(self.handle)? as i64,
            _ => return Err(EINVAL),
        };
        let start = u64::try_from(base + lock.l_start).map_err(|_| EINVAL)?;
        let len = match lock.l_len {
            0 => u64::MAX - start,
            len => u64::try_from(len).map_err(|_| EINVAL)?,
        };
        let kind = c_int::from(lock.l_type);
        let mut position = overlapped(start);
        let mut take = |flags| {
            // SAFETY: an offset that outlives the call.
            check(unsafe {
                LockFileEx(
                    self.handle,
                    flags,
                    0,
                    len as u32,
                    (len >> 32) as u32,
                    &mut position,
                )
            })
        };
        let exclusive = match kind {
            F_WRLCK => LOCKFILE_EXCLUSIVE_LOCK,
            _ => 0,
        };
        let release = || {
            // SAFETY: a range of this file.
            unsafe {
                UnlockFile(
                    self.handle,
                    start as u32,
                    (start >> 32) as u32,
                    len as u32,
                    (len >> 32) as u32,
                )
            }
        };
        match command {
            F_GETLK => {
                if take(exclusive | LOCKFILE_FAIL_IMMEDIATELY).is_ok() {
                    release();
                    lock.l_type = F_UNLCK as c_short;
                }
            }
            _ if kind == F_UNLCK => {
                release();
            }
            F_SETLK => take(exclusive | LOCKFILE_FAIL_IMMEDIATELY).map_err(|_| EAGAIN)?,
            _ => take(exclusive)?,
        }
        Ok(0)
    }

    fn stat_file(&self) -> Res<stat> {
        if self.kind == Kind::Character {
            return Ok(special(S_IFCHR | 0o620));
        }
        let mut found = describe(&attributes(self.handle)?);
        found.st_nlink = links(self.handle)?;
        Ok(found)
    }
}

fn is_character(handle: HANDLE) -> bool {
    // SAFETY: any handle may be asked about.
    unsafe { GetFileType(handle) == FILE_TYPE_CHAR }
}

pub(crate) fn is_console(handle: HANDLE) -> bool {
    let mut mode = 0;
    // SAFETY: a writable mode; anything but a console fails.
    unsafe { GetConsoleMode(handle, &mut mode) != 0 }
}

/// Whether a console has a character for `ReadFile`, and not only the mouse and
/// key-release records that also signal its handle.
fn console_has_input(handle: HANDLE) -> bool {
    let mut waiting = 0;
    // SAFETY: a writable count.
    if unsafe { GetNumberOfConsoleInputEvents(handle, &mut waiting) } == 0 || waiting == 0 {
        return false;
    }
    let mut records = vec![INPUT_RECORD::default(); waiting as usize];
    let mut read = 0;
    // SAFETY: a buffer with its length.
    unsafe { PeekConsoleInputW(handle, records.as_mut_ptr(), waiting, &mut read) };
    records[..read as usize].iter().any(|record| {
        // SAFETY: the record's type says which member it holds.
        u32::from(record.EventType) == KEY_EVENT && unsafe { record.Event.KeyEvent.bKeyDown != 0 }
    })
}

impl Object for File {
    fn read(&self, out: &mut [u8], nonblocking: bool) -> Res<usize> {
        if self.kind == Kind::Directory {
            return Err(EISDIR);
        }
        if nonblocking && is_console(self.handle) && !console_has_input(self.handle) {
            return Err(EAGAIN);
        }
        // A console read may wait for a line, and nothing moves its pointer.
        let _held = (self.kind == Kind::Regular).then(|| self.pointer());
        let mut read = 0;
        let len = out.len().min(MAX_TRANSFER) as u32;
        // SAFETY: a buffer with its length.
        check(unsafe {
            ReadFile(
                self.handle,
                out.as_mut_ptr(),
                len,
                &mut read,
                std::ptr::null_mut(),
            )
        })?;
        Ok(read as usize)
    }

    fn write(&self, data: &[u8], _nonblocking: bool) -> Res<usize> {
        let _held = self.pointer();
        // Both halves all ones means the end of the file, wherever that is by then.
        let position = (self.append && self.kind == Kind::Regular).then_some(u64::MAX);
        self.write_with(data, position)
    }

    fn readiness(&self) -> c_short {
        match self.kind == Kind::Character && is_console(self.handle) {
            true if !console_has_input(self.handle) => POLLOUT | POLLWRNORM,
            _ => READY,
        }
    }

    fn changes(&self) -> Changes<'_> {
        Changes {
            handle: (self.kind == Kind::Character).then_some(self.handle),
            ..Default::default()
        }
    }

    fn stat(&self) -> Res<stat> {
        self.stat_file()
    }

    fn handle(&self) -> Option<HANDLE> {
        Some(self.handle)
    }

    fn as_file(&self) -> Option<&File> {
        Some(self)
    }
}

/// `/dev/random` and `/dev/urandom`.
struct Random;

/// Fills `out` from the system's generator.
pub(crate) fn random_bytes(out: &mut [u8]) -> Res<()> {
    for chunk in out.chunks_mut(MAX_TRANSFER) {
        // SAFETY: a buffer with its length, and no provider of the caller's own.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status < 0 {
            return Err(EIO);
        }
    }
    Ok(())
}

impl Object for Random {
    fn read(&self, out: &mut [u8], _: bool) -> Res<usize> {
        random_bytes(out).map(|()| out.len())
    }

    fn write(&self, data: &[u8], _: bool) -> Res<usize> {
        Ok(data.len())
    }

    fn stat(&self) -> Res<stat> {
        Ok(special(S_IFCHR | 0o666))
    }
}

/// `/dev/zero`.
struct Zero;

impl Object for Zero {
    fn read(&self, out: &mut [u8], _: bool) -> Res<usize> {
        out.fill(0);
        Ok(out.len())
    }

    fn write(&self, data: &[u8], _: bool) -> Res<usize> {
        Ok(data.len())
    }

    fn stat(&self) -> Res<stat> {
        Ok(special(S_IFCHR | 0o666))
    }
}

/// A `stat` for something that is no file on a disk.
pub(crate) fn special(mode: mode_t) -> stat {
    // SAFETY: all integers, for which zero is a value.
    let mut out: stat = unsafe { std::mem::zeroed() };
    out.st_mode = mode;
    out.st_nlink = 1;
    // SAFETY: it asks nothing of its caller.
    out.st_uid = unsafe { getuid() };
    out.st_gid = unsafe { getgid() };
    out.st_blksize = 4096;
    out
}

fn attributes(handle: HANDLE) -> Res<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: a writable structure.
    check(unsafe { GetFileInformationByHandle(handle, &mut info) })?;
    Ok(info)
}

/// Marks the file that stands for a socket, which otherwise only its contents would.
const SOCKET_MARK: u32 = FILE_ATTRIBUTE_SYSTEM;

pub(crate) fn mark_socket(path: &Path) -> Res<()> {
    let name = wide(path);
    // SAFETY: a NUL-terminated name.
    check(unsafe { SetFileAttributesW(name.as_ptr(), SOCKET_MARK) })
}

/// The mode a Windows file has here: its owner may do anything a read-only attribute
/// does not forbid, and anything may be run.
///
/// FIXME (ACCURACY): NTFS has no mode bits, so `chmod` keeps only the write one.
fn mode_of(attributes: u32) -> mode_t {
    let kind = match attributes {
        a if a & FILE_ATTRIBUTE_REPARSE_POINT != 0 => return S_IFLNK | 0o777,
        a if a & FILE_ATTRIBUTE_DIRECTORY != 0 => return S_IFDIR | 0o755,
        a if a & SOCKET_MARK != 0 => return S_IFSOCK | 0o755,
        _ => S_IFREG,
    };
    match attributes & FILE_ATTRIBUTE_READONLY {
        0 => kind | 0o755,
        _ => kind | 0o555,
    }
}

/// The permissions [`mode_of`] finds once [`set_mode`] has been given `mode`.
pub(crate) fn kept_mode(mode: mode_t, directory: bool) -> mode_t {
    let attributes = match directory {
        true => FILE_ATTRIBUTE_DIRECTORY,
        false if mode & S_IWUSR == 0 => FILE_ATTRIBUTE_READONLY,
        false => 0,
    };
    mode_of(attributes) & !S_IFMT
}

/// How many names an open file has, none once it was removed.
pub(crate) fn links_of(file: &std::fs::File) -> Res<u64> {
    links(file.as_raw_handle())
}

fn links(handle: HANDLE) -> Res<u64> {
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: a writable structure with its size.
    check(unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    })?;
    Ok(u64::from(info.NumberOfLinks))
}

fn describe(info: &BY_HANDLE_FILE_INFORMATION) -> stat {
    let mut out = special(mode_of(info.dwFileAttributes));
    out.st_dev = u64::from(info.dwVolumeSerialNumber);
    out.st_ino = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    out.st_nlink = u64::from(info.nNumberOfLinks);
    out.st_size = (i64::from(info.nFileSizeHigh) << 32) | i64::from(info.nFileSizeLow);
    const BLOCK: i64 = 512;
    out.st_blocks = out.st_size.div_euclid(BLOCK) + i64::from(out.st_size % BLOCK != 0);
    let [accessed, modified, created] = [
        info.ftLastAccessTime,
        info.ftLastWriteTime,
        info.ftCreationTime,
    ]
    .map(|time| to_unix(units(time)));
    (out.st_atime, out.st_atime_nsec) = (accessed.tv_sec, accessed.tv_nsec);
    (out.st_mtime, out.st_mtime_nsec) = (modified.tv_sec, modified.tv_nsec);
    // Windows does not record when the metadata changed; the contents did no later
    // than one of these.
    let changed = match (modified.tv_sec, modified.tv_nsec) > (created.tv_sec, created.tv_nsec) {
        true => modified,
        false => created,
    };
    (out.st_ctime, out.st_ctime_nsec) = (changed.tv_sec, changed.tv_nsec);
    out
}

/// Opens `path` for its metadata, itself rather than what it links to if `!follow`.
fn open_metadata(path: &Path, access: u32, follow: bool) -> Res<File> {
    let no_follow = match follow {
        true => 0,
        false => FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let handle = create(
        path,
        access,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | no_follow,
    )?;
    Ok(File::new(handle, true, false))
}

/// The reason `path` could not be opened: Windows does not tell a parent that is a file
/// from one that is not there.
fn missing(path: &Path, errno: c_int) -> c_int {
    // A name that ends in a separator is a directory's.
    let own = usize::from(!path.as_os_str().as_encoded_bytes().ends_with(b"\\"));
    let nearest = || {
        let mut above = path.ancestors().skip(own);
        above.find_map(|at| std::fs::metadata(at.components().as_path()).ok())
    };
    match errno == ENOENT && nearest().is_some_and(|found| !found.is_dir()) {
        true => ENOTDIR,
        false => errno,
    }
}

fn create(path: &Path, access: u32, disposition: u32, flags: u32) -> Res<HANDLE> {
    let name = wide(path);
    // SAFETY: a NUL-terminated name, and no attributes or template.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            SHARE_ALL,
            std::ptr::null(),
            disposition,
            flags,
            std::ptr::null_mut(),
        )
    };
    match handle == INVALID_HANDLE_VALUE {
        true => Err(missing(path, last())),
        false => Ok(handle),
    }
}

/// What `path` names in `/dev`, which holds what is here and nothing that a drive has.
pub(crate) fn device_name(path: &Path) -> Option<String> {
    let path = path.to_str()?.replace('\\', "/");
    let rest = path.strip_prefix("/dev")?;
    match rest.is_empty() {
        true => Some(String::new()),
        false => rest.strip_prefix('/').map(str::to_owned),
    }
}

/// The path a C string names, for what is only done to files on a drive.
///
/// # Safety
/// `path` must be null or NUL-terminated.
unsafe fn on_disk(path: *const c_char) -> Res<std::path::PathBuf> {
    // SAFETY: the caller's promise.
    let path = unsafe { from_c(path) }?;
    match device_name(&path) {
        // Win32 would take it for a directory of the current drive.
        Some(_) => Err(stat_path(&path, true).err().unwrap_or(EACCES)),
        None => Ok(path),
    }
}

/// What a device's POSIX name opens.
fn device(path: &Path, flags: c_int) -> Option<Res<c_int>> {
    Some(match device_name(path)?.as_str() {
        "null" => create(
            Path::new("NUL"),
            GENERIC_READ | GENERIC_WRITE,
            OPEN_EXISTING,
            0,
        )
        .and_then(|handle| open_object(File::new(handle, true, false), flags)),
        "tty" => {
            let name = match flags & O_ACCMODE {
                O_WRONLY => "CONOUT$",
                _ => "CONIN$",
            };
            create(
                Path::new(name),
                GENERIC_READ | GENERIC_WRITE,
                OPEN_EXISTING,
                0,
            )
            .map_err(|_| ENXIO)
            .and_then(|handle| open_object(File::new(handle, true, false), flags))
        }
        "random" | "urandom" => open_object(Random, flags),
        "zero" => open_object(Zero, flags),
        // The directory itself has no handle to be had.
        "" => Err(EACCES),
        _ => Err(ENOENT),
    })
}

fn open_path(path: &Path, flags: c_int, mode: mode_t) -> Res<c_int> {
    if let Some(opened) = device(path, flags) {
        return opened;
    }
    let existing = std::fs::symlink_metadata(path).ok();
    if let Some(metadata) = &existing {
        if flags & (O_CREAT | O_EXCL) == O_CREAT | O_EXCL {
            return Err(EEXIST);
        }
        if metadata.file_type().is_symlink() && flags & O_NOFOLLOW != 0 && flags & O_PATH == 0 {
            return Err(ELOOP);
        }
    }
    let target = std::fs::metadata(path).ok();
    let directory = target.as_ref().is_some_and(|m| m.is_dir());
    if directory && flags & O_ACCMODE != O_RDONLY {
        return Err(EISDIR);
    }
    if flags & O_DIRECTORY == O_DIRECTORY && target.is_some() && !directory {
        return Err(ENOTDIR);
    }
    let read = GENERIC_READ | GENERIC_EXECUTE;
    let access = match flags & O_ACCMODE {
        _ if flags & O_PATH != 0 => FILE_READ_ATTRIBUTES,
        O_RDONLY => read,
        // Windows can map a file writable only through a handle that can read it.
        _ => read | GENERIC_WRITE,
    };
    let disposition = match (flags & O_CREAT != 0, flags & O_TRUNC != 0) {
        (true, _) if flags & O_EXCL != 0 => CREATE_NEW,
        (true, _) => OPEN_ALWAYS,
        (false, true) => TRUNCATE_EXISTING,
        (false, false) => OPEN_EXISTING,
    };
    let mut attributes = FILE_FLAG_BACKUP_SEMANTICS;
    if flags & O_NOFOLLOW != 0 {
        attributes |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    if flags & O_CREAT != 0 && mode & S_IWUSR == 0 && existing.is_none() {
        attributes |= FILE_ATTRIBUTE_READONLY;
    }
    let handle = match create(path, access, disposition, attributes) {
        // Not everything readable may be executed.
        Err(EACCES) => create(path, access & !GENERIC_EXECUTE, disposition, attributes)?,
        opened => opened?,
    };
    let file = File::new(handle, true, flags & O_APPEND != 0);
    if flags & O_TRUNC != 0 && flags & O_CREAT != 0 && file.kind == Kind::Regular {
        file.set_len(0)?;
    }
    open_object(file, flags & !(O_CREAT | O_EXCL | O_TRUNC | O_NOCTTY))
}

pub unsafe extern "C" fn open(path: *const c_char, flags: c_int, mut args: ...) -> c_int {
    // SAFETY: the mode is passed exactly when a file may be made.
    let mode: mode_t = match flags & O_CREAT {
        0 => 0,
        _ => unsafe { args.next_arg::<c_int>() as mode_t },
    };
    // SAFETY: the caller's path.
    returning(
        unsafe { from_c(path) }.and_then(|path| open_path(&path, flags, mode)),
        -1,
    )
}

pub unsafe extern "C" fn openat(
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    mut args: ...
) -> c_int {
    // SAFETY: as in `open`.
    let mode: mode_t = match flags & O_CREAT {
        0 => 0,
        _ => unsafe { args.next_arg::<c_int>() as mode_t },
    };
    // SAFETY: the caller's path.
    returning(
        unsafe { from_c(path) }
            .and_then(|path| at(dirfd, path))
            .and_then(|path| open_path(&path, flags, mode)),
        -1,
    )
}

/// An unnamed file that lives in memory while it can: what `memfd_create` makes, and
/// what stands for a POSIX shared-memory object that has a name.
fn memory_file(path: &Path, disposition: u32, flags: u32) -> Res<File> {
    let access = GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE;
    let handle = create(path, access, disposition, FILE_ATTRIBUTE_TEMPORARY | flags)?;
    // Memory never touched costs nothing. A file system without sparse files only
    // makes it dearer.
    let mut returned = 0;
    // SAFETY: a control code that takes no buffers.
    unsafe {
        windows_sys::Win32::System::IO::DeviceIoControl(
            handle,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    Ok(File::new(handle, true, false))
}

fn unique(stem: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{stem}-{}-{serial}", std::process::id()))
}

pub unsafe extern "C" fn memfd_create(_name: *const c_char, flags: c_uint) -> c_int {
    let flags = match flags & MFD_CLOEXEC {
        0 => O_RDWR,
        _ => O_RDWR | O_CLOEXEC,
    };
    returning(
        memory_file(
            &unique("posix-memory"),
            CREATE_NEW,
            FILE_FLAG_DELETE_ON_CLOSE,
        )
        .and_then(|file| open_object(file, flags)),
        -1,
    )
}

/// The file behind shared-memory object `name`.
///
/// # Safety
/// `name` must be null or NUL-terminated.
unsafe fn shared_memory_path(name: *const c_char) -> Res<std::path::PathBuf> {
    // SAFETY: the caller's promise.
    let name = unsafe { from_c(name) }?;
    let name = name.to_string_lossy().replace(['\\', ':'], "_");
    Ok(std::env::temp_dir().join(format!("posix-shm-{name}")))
}

pub unsafe extern "C" fn shm_open(name: *const c_char, flags: c_int, _mode: mode_t) -> c_int {
    let disposition = match flags & (O_CREAT | O_EXCL) {
        f if f == O_CREAT | O_EXCL => CREATE_NEW,
        O_CREAT => OPEN_ALWAYS,
        _ => OPEN_EXISTING,
    };
    // SAFETY: the caller's name.
    returning(
        unsafe { shared_memory_path(name) }.and_then(|path| {
            let file = memory_file(&path, disposition, 0)?;
            if flags & O_TRUNC != 0 {
                file.set_len(0)?;
            }
            open_object(file, flags & O_ACCMODE | O_CLOEXEC)
        }),
        -1,
    )
}

pub unsafe extern "C" fn shm_unlink(name: *const c_char) -> c_int {
    // SAFETY: the caller's name.
    status(unsafe { shared_memory_path(name) }.and_then(|path| io(std::fs::remove_file(path))))
}

fn io<T>(result: std::io::Result<T>) -> Res<T> {
    result.map_err(|e| from_io(&e))
}

fn with_file<R>(fd: c_int, f: impl FnOnce(&File) -> Res<R>) -> Res<R> {
    f(get(fd)?.object.as_file().ok_or(ESPIPE)?)
}

pub unsafe extern "C" fn pread(
    fd: c_int,
    buffer: *mut c_void,
    len: size_t,
    offset: off_t,
) -> ssize_t {
    // SAFETY: the caller's buffer.
    count(with_file(fd, |file| unsafe {
        file.pread(super::fd::bytes_mut(buffer, len)?, offset)
    }))
}

pub unsafe extern "C" fn pwrite(
    fd: c_int,
    buffer: *const c_void,
    len: size_t,
    offset: off_t,
) -> ssize_t {
    // SAFETY: the caller's buffer.
    count(with_file(fd, |file| unsafe {
        file.pwrite(super::fd::bytes(buffer, len)?, offset)
    }))
}

pub unsafe extern "C" fn lseek(fd: c_int, offset: off_t, whence: c_int) -> off_t {
    returning(
        with_file(fd, |file| {
            if file.kind == Kind::Character {
                return Err(ESPIPE);
            }
            let _held = file.pointer();
            match whence {
                SEEK_SET => file.seek(offset, FILE_BEGIN),
                SEEK_CUR => file.seek(offset, FILE_CURRENT),
                SEEK_END => file.seek(offset, FILE_END),
                // A file without holes, which is always a permitted answer.
                SEEK_DATA | SEEK_HOLE => {
                    let end = file_size(file.handle)? as i64;
                    if !(0..end).contains(&offset) {
                        return Err(ENXIO);
                    }
                    let to = if whence == SEEK_DATA { offset } else { end };
                    file.seek(to, FILE_BEGIN)
                }
                _ => Err(EINVAL),
            }
        }),
        -1,
    )
}

pub unsafe extern "C" fn ftruncate(fd: c_int, len: off_t) -> c_int {
    status(
        with_file(fd, |file| file.set_len(len)).map_err(|e| if e == ESPIPE { EINVAL } else { e }),
    )
}

pub unsafe extern "C" fn truncate(path: *const c_char, len: off_t) -> c_int {
    // SAFETY: the caller's path.
    status(
        unsafe { on_disk(path) }.and_then(|path| {
            open_metadata(&path, GENERIC_READ | GENERIC_WRITE, true)?.set_len(len)
        }),
    )
}

pub unsafe extern "C" fn fallocate(fd: c_int, mode: c_int, offset: off_t, len: off_t) -> c_int {
    status(with_file(fd, |file| {
        let end = offset.checked_add(len).ok_or(EFBIG)?;
        let info = FILE_ALLOCATION_INFO {
            AllocationSize: end,
        };
        // Allocating less than there is would truncate.
        if end as u64 > file_size(file.handle)? {
            // SAFETY: the structure this class takes, with its size.
            check(unsafe {
                SetFileInformationByHandle(
                    file.handle,
                    FileAllocationInfo,
                    (&raw const info).cast(),
                    size_of_val(&info) as u32,
                )
            })?;
            if mode & FALLOC_FL_KEEP_SIZE == 0 {
                file.set_len(end)?;
            }
        }
        Ok(())
    }))
}

pub unsafe extern "C" fn fsync(fd: c_int) -> c_int {
    status(with_file(fd, |file| {
        // SAFETY: a live handle. One opened only for reading has nothing to flush.
        unsafe { FlushFileBuffers(file.handle) };
        Ok(())
    }))
}

pub unsafe extern "C" fn sync() {}

pub unsafe extern "C" fn flock(fd: c_int, operation: c_int) -> c_int {
    status(with_file(fd, |file| {
        let mut position = overlapped(0);
        // SAFETY: the whole file, on a live handle, with an offset that outlives it.
        unsafe {
            if operation & LOCK_UN != 0 {
                UnlockFileEx(file.handle, 0, u32::MAX, u32::MAX, &mut position);
                return Ok(());
            }
            let mut flags = 0;
            if operation & LOCK_EX != 0 {
                flags |= LOCKFILE_EXCLUSIVE_LOCK;
            }
            if operation & LOCK_NB != 0 {
                flags |= LOCKFILE_FAIL_IMMEDIATELY;
            }
            if LockFileEx(file.handle, flags, 0, u32::MAX, u32::MAX, &mut position) == 0 {
                return Err(match GetLastError() {
                    ERROR_LOCK_VIOLATION => EWOULDBLOCK,
                    _ => last(),
                });
            }
        }
        Ok(())
    }))
}

/// Fills a caller's `stat`.
unsafe fn give(out: *mut stat, result: Res<stat>) -> c_int {
    status(result.and_then(|value| {
        // SAFETY: the caller's structure, or null.
        *unsafe { out.as_mut() }.ok_or(EFAULT)? = value;
        Ok(())
    }))
}

fn stat_path(path: &Path, follow: bool) -> Res<stat> {
    match device_name(path).as_deref() {
        Some("null" | "zero" | "random" | "urandom" | "tty") => Ok(special(S_IFCHR | 0o666)),
        Some("") => Ok(special(S_IFDIR | 0o755)),
        Some(_) => Err(ENOENT),
        None => open_metadata(path, FILE_READ_ATTRIBUTES, follow)?.stat_file(),
    }
    .and_then(|mut found| {
        if found.st_mode & S_IFMT == S_IFLNK {
            // What `lstat` gives as a link's size is the length of its target.
            found.st_size =
                super::path::to_posix(io(std::fs::read_link(path))?.as_os_str()).len() as off_t;
        }
        Ok(found)
    })
}

pub unsafe extern "C" fn stat(path: *const c_char, out: *mut stat) -> c_int {
    // SAFETY: the caller's path and structure.
    unsafe { give(out, from_c(path).and_then(|path| stat_path(&path, true))) }
}

pub unsafe extern "C" fn lstat(path: *const c_char, out: *mut stat) -> c_int {
    // SAFETY: as in `stat`.
    unsafe { give(out, from_c(path).and_then(|path| stat_path(&path, false))) }
}

pub unsafe extern "C" fn fstat(fd: c_int, out: *mut stat) -> c_int {
    // SAFETY: as in `stat`.
    unsafe { give(out, get(fd).and_then(|d| d.object.stat())) }
}

pub unsafe extern "C" fn fstatat(
    dirfd: c_int,
    path: *const c_char,
    out: *mut stat,
    flags: c_int,
) -> c_int {
    // SAFETY: as in `stat`.
    unsafe {
        if flags & AT_EMPTY_PATH != 0 && !path.is_null() && *path == 0 {
            return fstat(dirfd, out);
        }
        let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
        give(
            out,
            from_c(path)
                .and_then(|path| at(dirfd, path))
                .and_then(|path| stat_path(&path, follow)),
        )
    }
}

fn check_access(path: &Path, mode: c_int) -> Res<()> {
    let found = stat_path(path, true)?;
    let writable = found.st_mode & S_IWUSR != 0 || found.st_mode & S_IFMT == S_IFDIR;
    match mode & W_OK != 0 && !writable {
        true => Err(EACCES),
        false => Ok(()),
    }
}

pub unsafe extern "C" fn access(path: *const c_char, mode: c_int) -> c_int {
    // SAFETY: the caller's path.
    status(unsafe { from_c(path) }.and_then(|path| check_access(&path, mode)))
}

pub unsafe extern "C" fn faccessat(
    dirfd: c_int,
    path: *const c_char,
    mode: c_int,
    _flags: c_int,
) -> c_int {
    // SAFETY: the caller's path.
    status(
        unsafe { from_c(path) }
            .and_then(|path| at(dirfd, path))
            .and_then(|path| check_access(&path, mode)),
    )
}

pub(crate) fn set_mode(path: &Path, mode: mode_t) -> Res<()> {
    let metadata = io(std::fs::metadata(path))?;
    let mut permissions = metadata.permissions();
    let readonly = mode & S_IWUSR == 0 && !metadata.is_dir();
    if permissions.readonly() != readonly {
        permissions.set_readonly(readonly);
        io(std::fs::set_permissions(path, permissions))?;
    }
    Ok(())
}

pub unsafe extern "C" fn chmod(path: *const c_char, mode: mode_t) -> c_int {
    // SAFETY: the caller's path.
    status(unsafe { on_disk(path) }.and_then(|path| set_mode(&path, mode)))
}

pub unsafe extern "C" fn fchmod(fd: c_int, mode: mode_t) -> c_int {
    status(with_file(fd, |file| {
        set_mode(&super::path::of_handle(file.handle)?, mode)
    }))
}

pub unsafe extern "C" fn fchmodat(
    dirfd: c_int,
    path: *const c_char,
    mode: mode_t,
    _flags: c_int,
) -> c_int {
    // SAFETY: the caller's path.
    status(
        unsafe { on_disk(path) }
            .and_then(|path| at(dirfd, path))
            .and_then(|path| set_mode(&path, mode)),
    )
}

/// Everything belongs to the one user there is, so only giving it to that user works.
fn own(found: Res<stat>, uid: uid_t, gid: gid_t) -> Res<()> {
    const UNCHANGED: u32 = u32::MAX;
    let found = found?;
    match (uid == UNCHANGED || uid == found.st_uid) && (gid == UNCHANGED || gid == found.st_gid) {
        true => Ok(()),
        false => Err(EPERM),
    }
}

pub unsafe extern "C" fn chown(path: *const c_char, uid: uid_t, gid: gid_t) -> c_int {
    // SAFETY: the caller's path.
    status(unsafe { from_c(path) }.and_then(|path| own(stat_path(&path, true), uid, gid)))
}

pub unsafe extern "C" fn lchown(path: *const c_char, uid: uid_t, gid: gid_t) -> c_int {
    // SAFETY: the caller's path.
    status(unsafe { from_c(path) }.and_then(|path| own(stat_path(&path, false), uid, gid)))
}

pub unsafe extern "C" fn fchown(fd: c_int, uid: uid_t, gid: gid_t) -> c_int {
    status(own(get(fd).and_then(|d| d.object.stat()), uid, gid))
}

pub unsafe extern "C" fn fchownat(
    dirfd: c_int,
    path: *const c_char,
    uid: uid_t,
    gid: gid_t,
    flags: c_int,
) -> c_int {
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    // SAFETY: the caller's path.
    status(
        unsafe { from_c(path) }
            .and_then(|path| at(dirfd, path))
            .and_then(|path| own(stat_path(&path, follow), uid, gid)),
    )
}

/// The two times a caller gave, or now for a null pointer.
unsafe fn times_of(times: *const timespec) -> [timespec; 2] {
    match times.is_null() {
        true => {
            [timespec {
                tv_sec: 0,
                tv_nsec: UTIME_NOW,
            }; 2]
        }
        // SAFETY: the caller's array of two.
        false => unsafe { [*times, *times.add(1)] },
    }
}

fn set_times(path: &Path, times: [timespec; 2], follow: bool) -> Res<()> {
    open_metadata(path, FILE_WRITE_ATTRIBUTES, follow)?.set_times(times)
}

pub unsafe extern "C" fn utimensat(
    dirfd: c_int,
    path: *const c_char,
    times: *const timespec,
    flags: c_int,
) -> c_int {
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    // SAFETY: the caller's path and times.
    unsafe {
        let times = times_of(times);
        status(
            on_disk(path)
                .and_then(|path| at(dirfd, path))
                .and_then(|path| set_times(&path, times, follow)),
        )
    }
}

pub unsafe extern "C" fn futimens(fd: c_int, times: *const timespec) -> c_int {
    // SAFETY: the caller's times.
    let times = unsafe { times_of(times) };
    status(with_file(fd, |file| {
        // The descriptor may only be open for reading, which cannot set times.
        set_times(&super::path::of_handle(file.handle)?, times, true)
    }))
}

unsafe fn times_from_timeval(times: *const timeval) -> [timespec; 2] {
    // SAFETY: the caller's array of two, or null.
    unsafe {
        if times.is_null() {
            return times_of(std::ptr::null());
        }
        [*times, *times.add(1)].map(|t| timespec {
            tv_sec: t.tv_sec,
            tv_nsec: t.tv_usec * 1000,
        })
    }
}

pub unsafe extern "C" fn utimes(path: *const c_char, times: *const timeval) -> c_int {
    // SAFETY: the caller's path and times.
    unsafe {
        let times = times_from_timeval(times);
        status(on_disk(path).and_then(|path| set_times(&path, times, true)))
    }
}

pub unsafe extern "C" fn lutimes(path: *const c_char, times: *const timeval) -> c_int {
    // SAFETY: the caller's path and times.
    unsafe {
        let times = times_from_timeval(times);
        status(on_disk(path).and_then(|path| set_times(&path, times, false)))
    }
}

pub unsafe extern "C" fn futimes(fd: c_int, times: *const timeval) -> c_int {
    // SAFETY: the caller's times.
    let times = unsafe { times_from_timeval(times) };
    // SAFETY: an array of two.
    unsafe { futimens(fd, times.as_ptr()) }
}

pub unsafe extern "C" fn utime(path: *const c_char, times: *const utimbuf) -> c_int {
    // SAFETY: the caller's path and times.
    unsafe {
        let times = times
            .as_ref()
            .map(|t| [t.actime, t.modtime].map(|tv_sec| timespec { tv_sec, tv_nsec: 0 }));
        let times = times.unwrap_or_else(|| times_of(std::ptr::null()));
        status(on_disk(path).and_then(|path| set_times(&path, times, true)))
    }
}

/// Removes a file, or a link to anything, open or not.
fn remove_path(path: &Path) -> Res<()> {
    super::local::forget_path(path);
    let metadata = io(std::fs::symlink_metadata(path))?;
    if metadata.is_dir() {
        return Err(EISDIR);
    }
    if delete_now(path).is_ok() {
        return Ok(());
    }
    let attributes = metadata.file_attributes();
    if attributes & FILE_ATTRIBUTE_READONLY != 0 {
        // Whether a file may be removed is up to its directory, except on Windows.
        let name = wide(path);
        // SAFETY: a NUL-terminated name.
        unsafe { SetFileAttributesW(name.as_ptr(), attributes & !FILE_ATTRIBUTE_READONLY) };
    }
    match attributes & FILE_ATTRIBUTE_DIRECTORY {
        0 => io(std::fs::remove_file(path)),
        // A link to a directory is one itself.
        _ => io(std::fs::remove_dir(path)),
    }
}

/// Takes away a file's name at once, where Win32's own way waits until nothing has the
/// file open. Not every file system can.
fn delete_now(path: &Path) -> Res<()> {
    use std::os::windows::fs::OpenOptionsExt as _;
    let file = io(std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path))?;
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: the structure this class takes, with its size.
    check(unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    })
}

pub unsafe extern "C" fn unlink(path: *const c_char) -> c_int {
    // SAFETY: the caller's path.
    status(unsafe { on_disk(path) }.and_then(|path| remove_path(&path)))
}

pub unsafe extern "C" fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int {
    // SAFETY: the caller's path.
    status(
        unsafe { on_disk(path) }
            .and_then(|path| at(dirfd, path))
            .and_then(|path| match flags & AT_REMOVEDIR {
                0 => remove_path(&path),
                _ => remove_directory(&path),
            }),
    )
}

fn remove_directory(path: &Path) -> Res<()> {
    match io(std::fs::symlink_metadata(path))?.is_dir() {
        true => io(std::fs::remove_dir(path)),
        false => Err(ENOTDIR),
    }
}

pub unsafe extern "C" fn rmdir(path: *const c_char) -> c_int {
    // SAFETY: the caller's path.
    status(unsafe { on_disk(path) }.and_then(|path| remove_directory(&path)))
}

pub unsafe extern "C" fn remove(path: *const c_char) -> c_int {
    // SAFETY: the caller's path.
    status(unsafe { on_disk(path) }.and_then(|path| {
        match io(std::fs::symlink_metadata(&path))?.is_dir() {
            true => io(std::fs::remove_dir(&path)),
            false => remove_path(&path),
        }
    }))
}

pub unsafe extern "C" fn mkdirat(dirfd: c_int, path: *const c_char, _mode: mode_t) -> c_int {
    // SAFETY: the caller's path.
    status(
        unsafe { on_disk(path) }
            .and_then(|path| at(dirfd, path))
            .and_then(|path| io(std::fs::create_dir(path))),
    )
}

pub unsafe extern "C" fn mkdir(path: *const c_char, mode: mode_t) -> c_int {
    // SAFETY: the caller's path.
    unsafe { mkdirat(AT_FDCWD, path, mode) }
}

fn rename_path(from: &Path, to: &Path) -> Res<()> {
    super::local::forget_path(from);
    super::local::forget_path(to);
    let source = io(std::fs::symlink_metadata(from))?;
    if let Ok(target) = std::fs::symlink_metadata(to) {
        match (source.is_dir(), target.is_dir()) {
            (false, true) => return Err(EISDIR),
            (true, false) => return Err(ENOTDIR),
            // POSIX replaces an empty directory, and Win32 none.
            (true, true) if stat_path(from, false)?.st_ino != stat_path(to, false)?.st_ino => {
                io(std::fs::remove_dir(to))?
            }
            _ => {}
        }
    }
    match io(std::fs::rename(from, to)) {
        Err(EACCES) if to.exists() && !source.is_dir() => rename_aside(from, to),
        result => result,
    }
}

/// Renames `from` to `to` where Windows will not replace a file that is open: the one
/// there is moved out of the way first, and back if that was for nothing.
///
/// FIXME (ACCURACY): for a moment there is nothing at `to`.
fn rename_aside(from: &Path, to: &Path) -> Res<()> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let mut name = to.file_name().ok_or(EINVAL)?.to_owned();
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".replaced-{}-{number}", std::process::id()));
    let aside = to.with_file_name(name);
    io(std::fs::rename(to, &aside))?;
    match io(std::fs::rename(from, to)) {
        Ok(()) => {
            let _ = remove_path(&aside);
            Ok(())
        }
        Err(errno) => {
            let _ = std::fs::rename(&aside, to);
            Err(errno)
        }
    }
}

pub unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> c_int {
    // SAFETY: the caller's paths.
    status(unsafe { on_disk(from).and_then(|from| rename_path(&from, &on_disk(to)?)) })
}

pub unsafe extern "C" fn renameat2(
    from_dir: c_int,
    from: *const c_char,
    to_dir: c_int,
    to: *const c_char,
    flags: c_uint,
) -> c_int {
    // SAFETY: the caller's paths.
    status(unsafe {
        on_disk(from).and_then(|from| {
            let (from, to) = (at(from_dir, from)?, at(to_dir, on_disk(to)?)?);
            match flags {
                0 => rename_path(&from, &to),
                RENAME_NOREPLACE => {
                    let (from, to) = (wide(&from), wide(&to));
                    check(MoveFileExW(from.as_ptr(), to.as_ptr(), 0))
                }
                _ => Err(EINVAL),
            }
        })
    })
}

pub unsafe extern "C" fn link(from: *const c_char, to: *const c_char) -> c_int {
    // SAFETY: the caller's paths.
    unsafe { linkat(AT_FDCWD, from, AT_FDCWD, to, 0) }
}

pub unsafe extern "C" fn linkat(
    from_dir: c_int,
    from: *const c_char,
    to_dir: c_int,
    to: *const c_char,
    flags: c_int,
) -> c_int {
    // SAFETY: the caller's paths.
    status(unsafe {
        on_disk(from).and_then(|from| {
            let (mut from, to) = (at(from_dir, from)?, at(to_dir, on_disk(to)?)?);
            if flags & AT_SYMLINK_FOLLOW != 0 {
                from = io(std::fs::canonicalize(from))?;
            }
            match io(std::fs::symlink_metadata(&from))?.is_dir() {
                true => Err(EPERM),
                false => io(std::fs::hard_link(from, to)),
            }
        })
    })
}

/// Makes a link to `target`, of the kind Windows needs told apart: one to a directory
/// is not one to a file. A target that is not there yet is taken for a file.
pub(crate) fn make_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let target = Path::new(&target.to_string_lossy().replace('/', r"\")).to_path_buf();
    let resolved = link.parent().unwrap_or(Path::new("")).join(&target);
    match std::fs::metadata(resolved).is_ok_and(|m| m.is_dir()) {
        true => symlink_dir(target, link),
        false => symlink_file(target, link),
    }
}

pub unsafe extern "C" fn symlink(target: *const c_char, link: *const c_char) -> c_int {
    // SAFETY: the caller's paths.
    unsafe { symlinkat(target, AT_FDCWD, link) }
}

pub unsafe extern "C" fn symlinkat(
    target: *const c_char,
    dirfd: c_int,
    link: *const c_char,
) -> c_int {
    // SAFETY: the caller's paths.
    status(unsafe {
        from_c(target).and_then(|target| io(make_symlink(&target, &at(dirfd, on_disk(link)?)?)))
    })
}

pub unsafe extern "C" fn readlinkat(
    dirfd: c_int,
    path: *const c_char,
    out: *mut c_char,
    size: size_t,
) -> ssize_t {
    // SAFETY: the caller's path and buffer.
    count(unsafe {
        on_disk(path)
            .and_then(|path| at(dirfd, path))
            .and_then(|path| {
                let target = std::fs::read_link(&path).map_err(|_| match path.exists() {
                    true => EINVAL,
                    false => ENOENT,
                })?;
                let target = super::path::to_posix(target.as_os_str());
                let len = target.len().min(size);
                super::fd::bytes_mut(out.cast(), len)?.copy_from_slice(&target.as_bytes()[..len]);
                Ok(len)
            })
    })
}

pub unsafe extern "C" fn readlink(path: *const c_char, out: *mut c_char, size: size_t) -> ssize_t {
    // SAFETY: the caller's path and buffer.
    unsafe { readlinkat(AT_FDCWD, path, out, size) }
}

pub unsafe extern "C" fn realpath(path: *const c_char, out: *mut c_char) -> *mut c_char {
    // SAFETY: the caller's path, and a buffer of `PATH_MAX` or null.
    unsafe {
        let resolved = from_c(path)
            .and_then(|path| match device_name(&path) {
                // It has no links, and is on no drive to be resolved by.
                Some(_) => stat_path(&path, true).map(|_| path),
                None => io(std::fs::canonicalize(path)),
            })
            .map(|path| super::path::to_posix(path.as_os_str()));
        returning(
            resolved.and_then(|path| {
                if out.is_null() {
                    return Ok(super::path::duplicate(path.as_bytes()));
                }
                super::path::copy_out(path.as_bytes(), out, PATH_MAX as usize)
                    .map_err(|_| ENAMETOOLONG)?;
                Ok(out)
            }),
            std::ptr::null_mut(),
        )
    }
}

pub unsafe extern "C" fn getcwd(out: *mut c_char, size: size_t) -> *mut c_char {
    let directory = io(std::env::current_dir()).map(|d| super::path::to_posix(d.as_os_str()));
    returning(
        directory.and_then(|directory| {
            if out.is_null() {
                return Ok(super::path::duplicate(directory.as_bytes()));
            }
            // SAFETY: the caller's buffer.
            unsafe { super::path::copy_out(directory.as_bytes(), out, size) }?;
            Ok(out)
        }),
        std::ptr::null_mut(),
    )
}

pub unsafe extern "C" fn chdir(path: *const c_char) -> c_int {
    // SAFETY: the caller's path.
    status(unsafe { on_disk(path) }.and_then(|path| io(std::env::set_current_dir(path))))
}

pub unsafe extern "C" fn fchdir(fd: c_int) -> c_int {
    status(with_file(fd, |file| match file.kind {
        Kind::Directory => io(std::env::set_current_dir(super::path::of_handle(
            file.handle,
        )?)),
        _ => Err(ENOTDIR),
    }))
}

/// Replaces the `X`s of a template until `make` accepts the name.
unsafe fn from_template<R>(
    template: *mut c_char,
    suffix: usize,
    mut make: impl FnMut() -> Res<R>,
) -> Res<R> {
    const LETTERS: &[u8; 62] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    const PLACES: usize = 6;
    const ATTEMPTS: usize = 256;
    // SAFETY: the caller's writable, NUL-terminated template.
    let name = unsafe {
        let len = std::ffi::CStr::from_ptr(template).count_bytes();
        std::slice::from_raw_parts_mut(template.cast::<u8>(), len)
    };
    let end = name.len().checked_sub(suffix).ok_or(EINVAL)?;
    let places = end.checked_sub(PLACES).ok_or(EINVAL)?..end;
    if name[places.clone()] != [b'X'; PLACES] {
        return Err(EINVAL);
    }
    for _ in 0..ATTEMPTS {
        let mut choice = [0; PLACES];
        random_bytes(&mut choice)?;
        for (place, choice) in name[places.clone()].iter_mut().zip(choice) {
            *place = LETTERS[usize::from(choice) % LETTERS.len()];
        }
        match make() {
            Err(EEXIST) => {}
            made => return made,
        }
    }
    Err(EEXIST)
}

pub unsafe extern "C" fn mkstemps(template: *mut c_char, suffix: c_int) -> c_int {
    // SAFETY: the caller's template.
    returning(
        unsafe {
            from_template(template, suffix as usize, || {
                open_path(&on_disk(template)?, O_RDWR | O_CREAT | O_EXCL, 0o600)
            })
        },
        -1,
    )
}

pub unsafe extern "C" fn mkstemp(template: *mut c_char) -> c_int {
    // SAFETY: the caller's template.
    unsafe { mkstemps(template, 0) }
}

pub unsafe extern "C" fn mkdtemp(template: *mut c_char) -> *mut c_char {
    // SAFETY: the caller's template.
    returning(
        unsafe {
            from_template(template, 0, || {
                io(std::fs::create_dir(on_disk(template)?)).map(|()| template)
            })
        },
        std::ptr::null_mut(),
    )
}

pub unsafe extern "C" fn umask(mask: mode_t) -> mode_t {
    use std::sync::atomic::{AtomicU32, Ordering};
    // Kept for the caller to read back; NTFS has nothing for it to clear.
    static MASK: AtomicU32 = AtomicU32::new(0o022);
    MASK.swap(mask & 0o777, Ordering::Relaxed)
}

/// The volume `path` is on.
fn volume(path: &Path) -> Res<statvfs> {
    let mut root = [0u16; 261];
    let name = wide(path);
    let (mut sectors, mut bytes, mut free, mut clusters) = (0, 0, 0, 0);
    let (mut serial, mut longest, mut flags) = (0, 0, 0);
    // SAFETY: NUL-terminated names and buffers with their lengths.
    unsafe {
        check(GetVolumePathNameW(
            name.as_ptr(),
            root.as_mut_ptr(),
            root.len() as u32,
        ))?;
        check(GetDiskFreeSpaceW(
            root.as_ptr(),
            &mut sectors,
            &mut bytes,
            &mut free,
            &mut clusters,
        ))?;
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            &mut longest,
            &mut flags,
            std::ptr::null_mut(),
            0,
        );
    }
    let block = u64::from(sectors) * u64::from(bytes);
    let (mut available, mut total, mut free_bytes) = (0, 0, 0);
    // SAFETY: as above. These counts do not saturate as the clusters' do.
    check(unsafe {
        GetDiskFreeSpaceExW(root.as_ptr(), &mut available, &mut total, &mut free_bytes)
    })?;
    // SAFETY: all integers, for which zero is a value.
    let mut out: statvfs = unsafe { std::mem::zeroed() };
    out.f_bsize = block;
    out.f_frsize = block;
    out.f_blocks = total / block;
    out.f_bfree = free_bytes / block;
    out.f_bavail = available / block;
    out.f_fsid = u64::from(serial);
    out.f_namemax = u64::from(longest);
    /// `FILE_READ_ONLY_VOLUME`, which the bindings leave out.
    const READ_ONLY_VOLUME: u32 = 0x0008_0000;
    if flags & READ_ONLY_VOLUME != 0 {
        out.f_flag |= ST_RDONLY;
    }
    Ok(out)
}

unsafe fn give_volume(out: *mut statvfs, volume: Res<statvfs>) -> c_int {
    status(volume.and_then(|value| {
        // SAFETY: the caller's structure, or null.
        *unsafe { out.as_mut() }.ok_or(EFAULT)? = value;
        Ok(())
    }))
}

pub unsafe extern "C" fn statvfs(path: *const c_char, out: *mut statvfs) -> c_int {
    // SAFETY: the caller's path and structure.
    unsafe {
        let found = on_disk(path).and_then(|path| stat_path(&path, true).and(volume(&path)));
        give_volume(out, found)
    }
}

pub unsafe extern "C" fn fstatvfs(fd: c_int, out: *mut statvfs) -> c_int {
    // SAFETY: the caller's structure.
    unsafe {
        let found = with_file(fd, |file| volume(&super::path::of_handle(file.handle)?));
        give_volume(out, found)
    }
}

/// `NTFS_SB_MAGIC`.
const NTFS: c_long = 0x5346_544e;

unsafe fn give_filesystem(out: *mut statfs, volume: Res<statvfs>) -> c_int {
    status(volume.and_then(|v| {
        // SAFETY: the caller's structure, or null; all integers.
        let out = unsafe {
            let out = out.as_mut().ok_or(EFAULT)?;
            *out = std::mem::zeroed();
            out
        };
        out.f_type = NTFS;
        out.f_bsize = v.f_bsize as c_long;
        out.f_frsize = v.f_frsize as c_long;
        (out.f_blocks, out.f_bfree, out.f_bavail) = (v.f_blocks, v.f_bfree, v.f_bavail);
        out.f_fsid.__val = [v.f_fsid as c_int, 0];
        out.f_namelen = v.f_namemax as c_long;
        Ok(())
    }))
}

pub unsafe extern "C" fn statfs(path: *const c_char, out: *mut statfs) -> c_int {
    // SAFETY: the caller's path and structure.
    unsafe {
        let found = on_disk(path).and_then(|path| stat_path(&path, true).and(volume(&path)));
        give_filesystem(out, found)
    }
}

pub unsafe extern "C" fn fstatfs(fd: c_int, out: *mut statfs) -> c_int {
    // SAFETY: the caller's structure.
    unsafe {
        let found = with_file(fd, |file| volume(&super::path::of_handle(file.handle)?));
        give_filesystem(out, found)
    }
}

/// An open directory: its entries as of when it was opened or rewound.
pub struct DIR {
    fd: c_int,
    entries: Vec<(String, c_uchar, ino_t)>,
    next: usize,
    current: dirent,
}

fn list(directory: &Path) -> Res<Vec<(String, c_uchar, ino_t)>> {
    let own = stat_path(directory, true)?.st_ino;
    let parent = stat_path(&directory.join(".."), true).map_or(own, |s| s.st_ino);
    let mut entries = vec![(".".into(), DT_DIR, own), ("..".into(), DT_DIR, parent)];
    for entry in io(std::fs::read_dir(directory))? {
        let entry = io(entry)?;
        let kind = match entry.file_type() {
            Ok(t) if t.is_symlink() => DT_LNK,
            Ok(t) if t.is_dir() => DT_DIR,
            Ok(t) if t.is_file() => DT_REG,
            _ => DT_UNKNOWN,
        };
        let number = stat_path(&entry.path(), false).map_or(0, |s| s.st_ino);
        entries.push((
            super::path::from_win32(&entry.file_name().to_string_lossy()),
            kind,
            number,
        ));
    }
    Ok(entries)
}

pub unsafe extern "C" fn fdopendir(fd: c_int) -> *mut DIR {
    returning(
        with_file(fd, |file| {
            if file.kind != Kind::Directory {
                return Err(ENOTDIR);
            }
            Ok(Box::into_raw(Box::new(DIR {
                fd,
                entries: list(&super::path::of_handle(file.handle)?)?,
                next: 0,
                // SAFETY: all integers, for which zero is a value.
                current: unsafe { std::mem::zeroed() },
            })))
        }),
        std::ptr::null_mut(),
    )
}

pub unsafe extern "C" fn opendir(path: *const c_char) -> *mut DIR {
    // SAFETY: the caller's path, and a descriptor this function then owns.
    unsafe {
        let fd = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        if fd < 0 {
            return std::ptr::null_mut();
        }
        let directory = fdopendir(fd);
        if directory.is_null() {
            let errno = *errno::__errno_location();
            close(fd);
            errno::set(errno);
        }
        directory
    }
}

pub unsafe extern "C" fn readdir(directory: *mut DIR) -> *mut dirent {
    // SAFETY: a directory `opendir` made, used by one thread at a time.
    let directory = unsafe { &mut *directory };
    let Some((name, kind, number)) = directory.entries.get(directory.next) else {
        return std::ptr::null_mut();
    };
    directory.next += 1;
    let current = &mut directory.current;
    current.d_ino = *number;
    current.d_off = directory.next as off_t;
    current.d_reclen = std::mem::size_of::<dirent>() as c_ushort;
    current.d_type = *kind;
    // A longer name cannot be given; NTFS's 255 UTF-16 units can be that in UTF-8.
    let len = name.len().min(current.d_name.len() - 1);
    for (out, &byte) in current.d_name.iter_mut().zip(&name.as_bytes()[..len]) {
        *out = byte as c_char;
    }
    current.d_name[len] = 0;
    current
}

pub unsafe extern "C" fn telldir(directory: *mut DIR) -> c_long {
    // SAFETY: as in `readdir`.
    unsafe { (*directory).next as c_long }
}

pub unsafe extern "C" fn seekdir(directory: *mut DIR, position: c_long) {
    // SAFETY: as in `readdir`.
    unsafe { (*directory).next = position.max(0) as usize };
}

pub unsafe extern "C" fn rewinddir(directory: *mut DIR) {
    // SAFETY: as in `readdir`.
    let directory = unsafe { &mut *directory };
    directory.next = 0;
    let listed = with_file(directory.fd, |file| {
        list(&super::path::of_handle(file.handle)?)
    });
    if let Ok(entries) = listed {
        directory.entries = entries;
    }
}

pub unsafe extern "C" fn dirfd(directory: *mut DIR) -> c_int {
    // SAFETY: as in `readdir`.
    unsafe { (*directory).fd }
}

pub unsafe extern "C" fn closedir(directory: *mut DIR) -> c_int {
    // SAFETY: a directory `opendir` made, given up here.
    unsafe {
        let directory = Box::from_raw(directory);
        close(directory.fd)
    }
}

pub unsafe extern "C" fn isatty(fd: c_int) -> c_int {
    let console = get(fd).and_then(|d| match d.object.handle().is_some_and(is_console) {
        true => Ok(1),
        false => Err(ENOTTY),
    });
    returning(console, 0)
}

/// What `pathconf` answers for every file here.
fn limit(name: c_int) -> Res<c_long> {
    Ok(match name {
        _PC_LINK_MAX => 1024,
        _PC_MAX_CANON | _PC_MAX_INPUT => 255,
        _PC_NAME_MAX => 255,
        _PC_PATH_MAX => PATH_MAX as c_long,
        _PC_PIPE_BUF => 4096,
        _PC_CHOWN_RESTRICTED | _PC_NO_TRUNC => 1,
        _PC_VDISABLE => 0,
        _PC_SYMLINK_MAX => PATH_MAX as c_long,
        _ => return Err(EINVAL),
    })
}

pub unsafe extern "C" fn pathconf(path: *const c_char, name: c_int) -> c_long {
    // SAFETY: the caller's path.
    returning(
        unsafe { from_c(path) }.and_then(|path| stat_path(&path, true).and_then(|_| limit(name))),
        -1,
    )
}

pub unsafe extern "C" fn fpathconf(fd: c_int, name: c_int) -> c_long {
    returning(get(fd).and_then(|_| limit(name)), -1)
}

pub unsafe extern "C" fn mkostemp(template: *mut c_char, flags: c_int) -> c_int {
    // SAFETY: the caller's template.
    returning(
        unsafe {
            from_template(template, 0, || {
                let flags = flags & !O_ACCMODE | O_RDWR | O_CREAT | O_EXCL;
                open_path(&on_disk(template)?, flags, 0o600)
            })
        },
        -1,
    )
}

pub unsafe extern "C" fn creat(path: *const c_char, mode: mode_t) -> c_int {
    // SAFETY: the caller's path.
    unsafe { open(path, O_WRONLY | O_CREAT | O_TRUNC, mode) }
}

/// Windows has pipes with names, but not in a directory.
pub unsafe extern "C" fn mkfifo(_: *const c_char, _: mode_t) -> c_int {
    status(Err(EOPNOTSUPP))
}

pub unsafe extern "C" fn mkfifoat(_: c_int, _: *const c_char, _: mode_t) -> c_int {
    status(Err(EOPNOTSUPP))
}

pub unsafe extern "C" fn mknod(path: *const c_char, mode: mode_t, _: dev_t) -> c_int {
    // SAFETY: the caller's path.
    unsafe { mknodat(AT_FDCWD, path, mode, 0) }
}

pub unsafe extern "C" fn mknodat(at: c_int, path: *const c_char, mode: mode_t, _: dev_t) -> c_int {
    if !matches!(mode & S_IFMT, 0 | S_IFREG) {
        return status(Err(EPERM));
    }
    // SAFETY: the caller's path, and a descriptor of this function's own.
    unsafe {
        match openat(at, path, O_WRONLY | O_CREAT | O_EXCL, mode) {
            -1 => -1,
            fd => close(fd),
        }
    }
}

pub unsafe extern "C" fn chroot(_: *const c_char) -> c_int {
    status(Err(EPERM))
}

/// A record lock from the descriptor's position on.
pub unsafe extern "C" fn lockf(fd: c_int, command: c_int, len: off_t) -> c_int {
    const F_ULOCK: c_int = 0;
    const F_LOCK: c_int = 1;
    const F_TLOCK: c_int = 2;
    const F_TEST: c_int = 3;
    // SAFETY: a structure of integers, given with the commands that take one.
    unsafe {
        let mut lock: flock = std::mem::zeroed();
        lock.l_whence = SEEK_CUR as c_short;
        lock.l_len = len;
        lock.l_type = match command {
            F_ULOCK => F_UNLCK as c_short,
            _ => F_WRLCK as c_short,
        };
        match command {
            F_LOCK => fcntl(fd, F_SETLKW, &raw mut lock),
            F_ULOCK | F_TLOCK => fcntl(fd, F_SETLK, &raw mut lock),
            F_TEST => match fcntl(fd, F_GETLK, &raw mut lock) {
                0 if c_int::from(lock.l_type) != F_UNLCK && lock.l_pid != getpid() => {
                    status(Err(EACCES))
                }
                result => result,
            },
            _ => status(Err(EINVAL)),
        }
    }
}

pub unsafe extern "C" fn ftok(path: *const c_char, project: c_int) -> c_int {
    // SAFETY: the caller's path and this frame's object.
    unsafe {
        let mut found: stat = std::mem::zeroed();
        match stat(path, &mut found) {
            0 => {
                (found.st_ino & 0xffff) as c_int
                    | ((found.st_dev & 0xff) << 16) as c_int
                    | (project & 0xff) << 24
            }
            _ => -1,
        }
    }
}
