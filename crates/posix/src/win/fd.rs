//! File descriptors: a table of open file descriptions, as a Unix kernel keeps one.
//!
//! What a descriptor refers to is an [`Object`]. Descriptors share the description
//! `dup` copied them from, and with it the status flags.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use windows_sys::Win32::Foundation::HANDLE;

use super::errno::{Res, count, returning, status};
use super::file::File;
use super::lock::RwLock;
use super::poll::Watchers;
use super::*;

/// What poll reports for something always ready.
pub(crate) const READY: c_short = POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM;

/// How [`super::poll`] learns that an object's readiness changed. The default is that
/// it never does.
#[derive(Default)]
pub(crate) struct Changes<'a> {
    /// Whom the object tells.
    pub watchers: Option<&'a Watchers>,
    /// What Windows signals.
    pub handle: Option<HANDLE>,
    /// Another process may change it, and then nothing is told.
    pub unannounced: bool,
}

/// Something a descriptor can refer to.
pub(crate) trait Object: Send + Sync {
    fn read(&self, _out: &mut [u8], _nonblocking: bool) -> Res<usize> {
        Err(EINVAL)
    }

    fn write(&self, _data: &[u8], _nonblocking: bool) -> Res<usize> {
        Err(EINVAL)
    }

    /// The `POLL*` conditions that hold now.
    fn readiness(&self) -> c_short {
        READY
    }

    fn changes(&self) -> Changes<'_> {
        Changes::default()
    }

    fn stat(&self) -> Res<stat>;

    /// The Win32 handle behind it, for a child to inherit or a view to map.
    fn handle(&self) -> Option<HANDLE> {
        None
    }

    /// Another process is about to have [`Self::handle`] too.
    fn inherit(&self, _nonblocking: bool) -> Res<()> {
        Ok(())
    }

    fn as_file(&self) -> Option<&File> {
        None
    }

    fn as_endpoint(&self) -> Option<&dyn super::socket::Endpoint> {
        None
    }

    fn as_timer(&self) -> Option<&super::event::Timer> {
        None
    }

    /// What it is ready because of, for one that is ready when others are.
    fn parts(&self) -> Vec<Arc<Description>> {
        Vec::new()
    }

    fn as_poller(&self) -> Option<&super::epoll::Poller> {
        None
    }

    /// The process it is about.
    fn as_process(&self) -> Option<pid_t> {
        None
    }

    /// Bytes `FIONREAD` finds waiting.
    fn waiting(&self) -> Res<usize> {
        Err(ENOTTY)
    }
}

/// An open file description.
pub(crate) struct Description {
    pub object: Box<dyn Object>,
    /// The `O_*` flags `F_GETFL` answers.
    flags: AtomicI32,
}

impl Description {
    pub fn new(object: impl Object + 'static, flags: c_int) -> Arc<Self> {
        Self::boxed(Box::new(object), flags)
    }

    pub fn boxed(object: Box<dyn Object>, flags: c_int) -> Arc<Self> {
        Arc::new(Description {
            object,
            flags: AtomicI32::new(flags),
        })
    }

    pub fn flags(&self) -> c_int {
        self.flags.load(Ordering::Relaxed)
    }

    pub fn nonblocking(&self) -> bool {
        self.flags() & O_NONBLOCK != 0
    }
}

struct Slot {
    description: Arc<Description>,
    close_on_exec: AtomicBool,
}

/// `RLIMIT_NOFILE`: generous, and only there to refuse a runaway `dup2`.
pub(crate) const LIMIT: usize = 65536;

static TABLE: RwLock<Vec<Option<Slot>>> = RwLock::new(Vec::new());

fn with_table<R>(f: impl FnOnce(&mut Vec<Option<Slot>>) -> R) -> R {
    adopt_standard();
    f(&mut TABLE.write())
}

/// Descriptors this process was started with take their places before any other.
fn adopt_standard() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let inherited = super::process::inherited();
        let mut table = TABLE.write();
        for (fd, description) in inherited {
            let index = fd as usize;
            if table.len() <= index {
                table.resize_with(index + 1, || None);
            }
            table[index] = Some(Slot {
                description,
                close_on_exec: AtomicBool::new(false),
            });
        }
    });
}

pub(crate) fn get(fd: c_int) -> Res<Arc<Description>> {
    adopt_standard();
    let table = TABLE.read();
    usize::try_from(fd)
        .ok()
        .and_then(|fd| table.get(fd)?.as_ref())
        .map(|slot| Arc::clone(&slot.description))
        .ok_or(EBADF)
}

/// The lowest free descriptor from `from` up, now referring to `description`.
pub(crate) fn install(
    description: Arc<Description>,
    close_on_exec: bool,
    from: c_int,
) -> Res<c_int> {
    let from = usize::try_from(from).map_err(|_| EINVAL)?;
    with_table(|table| {
        let fd = (from..)
            .find(|&fd| table.get(fd).is_none_or(Option::is_none))
            .filter(|&fd| fd < LIMIT)
            .ok_or(EMFILE)?;
        if table.len() <= fd {
            table.resize_with(fd + 1, || None);
        }
        table[fd] = Some(Slot {
            description,
            close_on_exec: AtomicBool::new(close_on_exec),
        });
        Ok(fd as c_int)
    })
}

/// Makes `fd`, open or not, refer to `description`.
pub(crate) fn replace(fd: c_int, description: Arc<Description>) -> Res<c_int> {
    let index = usize::try_from(fd).map_err(|_| EBADF)?;
    let replaced = with_table(|table| {
        if table.len() <= index {
            table.resize_with(index + 1, || None);
        }
        let close_on_exec = AtomicBool::new(true);
        table[index].replace(Slot {
            description,
            close_on_exec,
        })
    });
    drop(replaced);
    Ok(fd)
}

/// [`install`] for an object just opened with `flags`, which may have `O_CLOEXEC`.
pub(crate) fn open_object(object: impl Object + 'static, flags: c_int) -> Res<c_int> {
    let description = Description::new(object, flags & !O_CLOEXEC);
    install(description, flags & O_CLOEXEC != 0, 0)
}

/// Every open descriptor, with whether a new program image would lose it.
pub(crate) fn all() -> Vec<(c_int, Arc<Description>, bool)> {
    with_table(|table| {
        table
            .iter()
            .enumerate()
            .filter_map(|(fd, slot)| {
                let slot = slot.as_ref()?;
                Some((
                    fd as c_int,
                    Arc::clone(&slot.description),
                    slot.close_on_exec.load(Ordering::Relaxed),
                ))
            })
            .collect()
    })
}

/// Every open descriptor's number.
pub fn open_descriptors() -> Vec<c_int> {
    all().into_iter().map(|(fd, ..)| fd).collect()
}

/// The path `fd` was opened on, for one that names a file.
pub fn descriptor_path(fd: c_int) -> Option<std::path::PathBuf> {
    let description = get(fd).ok()?;
    let file = description.object.as_file()?;
    let path = super::path::of_handle(file.handle()).ok()?;
    Some(super::path::to_posix(path.as_os_str()).into())
}

/// Takes `fd` out of the table.
pub(crate) fn take(fd: c_int) -> Res<Arc<Description>> {
    let slot = with_table(|table| {
        usize::try_from(fd)
            .ok()
            .and_then(|fd| table.get_mut(fd)?.take())
    });
    // Dropped by the caller, outside the lock: closing may take a while.
    Ok(slot.ok_or(EBADF)?.description)
}

pub unsafe extern "C" fn close(fd: c_int) -> c_int {
    status(take(fd).map(drop))
}

pub unsafe extern "C" fn dup(fd: c_int) -> c_int {
    returning(get(fd).and_then(|d| install(d, false, 0)), -1)
}

pub unsafe extern "C" fn dup2(from: c_int, to: c_int) -> c_int {
    returning(
        (|| {
            let description = get(from)?;
            let index = usize::try_from(to).ok().filter(|&to| to < LIMIT);
            let index = index.ok_or(EBADF)?;
            if from == to {
                return Ok(to);
            }
            let replaced = with_table(|table| {
                if table.len() <= index {
                    table.resize_with(index + 1, || None);
                }
                table[index].replace(Slot {
                    description,
                    close_on_exec: AtomicBool::new(false),
                })
            });
            drop(replaced);
            Ok(to)
        })(),
        -1,
    )
}

fn close_on_exec(fd: c_int, set: Option<bool>) -> Res<bool> {
    with_table(|table| {
        let slot = usize::try_from(fd)
            .ok()
            .and_then(|fd| table.get(fd)?.as_ref())
            .ok_or(EBADF)?;
        Ok(match set {
            Some(set) => slot.close_on_exec.swap(set, Ordering::Relaxed),
            None => slot.close_on_exec.load(Ordering::Relaxed),
        })
    })
}

/// The flags `F_SETFL` may change.
const SETTABLE: c_int = O_NONBLOCK | O_APPEND | O_ASYNC;

pub unsafe extern "C" fn fcntl(fd: c_int, command: c_int, mut args: ...) -> c_int {
    // SAFETY: each command's own argument, which its caller passed.
    let result = unsafe {
        match command {
            F_GETFD => close_on_exec(fd, None).map(|set| if set { FD_CLOEXEC } else { 0 }),
            F_SETFD => {
                let flags: c_int = args.next_arg();
                close_on_exec(fd, Some(flags & FD_CLOEXEC != 0)).map(|_| 0)
            }
            F_GETFL => get(fd).map(|d| d.flags()),
            F_SETFL => {
                let flags: c_int = args.next_arg();
                get(fd).map(|d| {
                    let kept = d.flags() & !SETTABLE;
                    d.flags.store(kept | flags & SETTABLE, Ordering::Relaxed);
                    if let Some(file) = d.object.as_file() {
                        file.set_append(flags & O_APPEND != 0);
                    }
                    0
                })
            }
            F_DUPFD | F_DUPFD_CLOEXEC => {
                let from: c_int = args.next_arg();
                get(fd).and_then(|d| install(d, command == F_DUPFD_CLOEXEC, from))
            }
            F_GETLK | F_SETLK | F_SETLKW => {
                let lock: *mut flock = args.next_arg();
                get(fd).and_then(|d| {
                    let file = d.object.as_file().ok_or(EINVAL)?;
                    file.lock(command, lock.as_mut().ok_or(EFAULT)?)
                })
            }
            F_GETOWN | F_SETOWN => get(fd).map(|_| 0),
            _ => Err(EINVAL),
        }
    };
    returning(result, -1)
}

pub unsafe extern "C" fn read(fd: c_int, buffer: *mut c_void, len: size_t) -> ssize_t {
    count(get(fd).and_then(|d| {
        if len == 0 {
            return Ok(0);
        }
        // SAFETY: the caller's buffer of `len` bytes.
        let out = unsafe { bytes_mut(buffer, len) }?;
        d.object.read(out, d.nonblocking())
    }))
}

pub unsafe extern "C" fn write(fd: c_int, buffer: *const c_void, len: size_t) -> ssize_t {
    count(get(fd).and_then(|d| {
        if len == 0 {
            return Ok(0);
        }
        // SAFETY: the caller's buffer of `len` bytes.
        let data = unsafe { bytes(buffer, len) }?;
        d.object.write(data, d.nonblocking())
    }))
}

/// # Safety
/// `at` must be null or `len` readable bytes.
pub(crate) unsafe fn bytes<'a>(at: *const c_void, len: usize) -> Res<&'a [u8]> {
    match at.is_null() {
        true if len != 0 => Err(EFAULT),
        true => Ok(&[]),
        false => {
            let start = at as usize;
            super::memory::settle(start..start.saturating_add(len));
            // SAFETY: the caller's promise.
            Ok(unsafe { std::slice::from_raw_parts(at.cast(), len) })
        }
    }
}

/// # Safety
/// `at` must be null or `len` writable bytes nothing else refers to.
pub(crate) unsafe fn bytes_mut<'a>(at: *mut c_void, len: usize) -> Res<&'a mut [u8]> {
    match at.is_null() {
        true if len != 0 => Err(EFAULT),
        true => Ok(&mut []),
        false => {
            let start = at as usize;
            super::memory::settle(start..start.saturating_add(len));
            // SAFETY: the caller's promise.
            Ok(unsafe { std::slice::from_raw_parts_mut(at.cast(), len) })
        }
    }
}

/// The buffers of a scattered read or write.
///
/// # Safety
/// `iov` must be `count` valid `iovec`s.
pub(crate) unsafe fn vectors<'a>(iov: *const iovec, count: usize) -> Res<&'a [iovec]> {
    const IOV_MAX: usize = 1024;
    if count > IOV_MAX {
        return Err(EINVAL);
    }
    match iov.is_null() {
        true if count != 0 => Err(EFAULT),
        true => Ok(&[]),
        // SAFETY: the caller's promise.
        false => Ok(unsafe { std::slice::from_raw_parts(iov, count) }),
    }
}

/// The caller's buffers as one, for an object that takes a message whole.
///
/// # Safety
/// As [`vectors`], with every buffer readable.
pub(crate) unsafe fn gather(iov: &[iovec]) -> Res<Vec<u8>> {
    let mut data = Vec::with_capacity(iov.iter().map(|v| v.iov_len).sum());
    for v in iov {
        // SAFETY: the caller's promise.
        data.extend_from_slice(unsafe { bytes(v.iov_base, v.iov_len) }?);
    }
    Ok(data)
}

/// Spreads `data` over the caller's buffers.
///
/// # Safety
/// As [`vectors`], with every buffer writable.
pub(crate) unsafe fn scatter(iov: &[iovec], mut data: &[u8]) -> Res<()> {
    for v in iov {
        let take = data.len().min(v.iov_len);
        // SAFETY: the caller's promise.
        super::copy::fill(unsafe { bytes_mut(v.iov_base, take) }?, &data[..take])?;
        data = &data[take..];
    }
    Ok(())
}

pub unsafe extern "C" fn writev(fd: c_int, iov: *const iovec, count_: c_int) -> ssize_t {
    count(get(fd).and_then(|d| {
        // SAFETY: the caller's buffers.
        let data = unsafe { gather(vectors(iov, count_ as usize)?) }?;
        match data.is_empty() {
            true => Ok(0),
            false => d.object.write(&data, d.nonblocking()),
        }
    }))
}

pub unsafe extern "C" fn readv(fd: c_int, iov: *const iovec, count_: c_int) -> ssize_t {
    count(get(fd).and_then(|d| {
        // SAFETY: the caller's buffers.
        let iov = unsafe { vectors(iov, count_ as usize) }?;
        let mut data = vec![0; iov.iter().map(|v| v.iov_len).sum()];
        if data.is_empty() {
            return Ok(0);
        }
        let read = d.object.read(&mut data, d.nonblocking())?;
        // SAFETY: as above.
        unsafe { scatter(iov, &data[..read]) }?;
        Ok(read)
    }))
}
