//! Pipes, over Windows' own, so that a child can inherit one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_PIPE_CONNECTED_STATE, FILE_PIPE_LOCAL_INFORMATION, FilePipeLocalInformation,
    NtQueryInformationFile,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::Pipes::{
    CreatePipe, GetNamedPipeHandleStateW, PIPE_NOWAIT, PIPE_WAIT, PeekNamedPipe,
    SetNamedPipeHandleState,
};

use super::errno::{Res, check, last, status};
use super::fd::{Changes, Object, open_object};
use super::lock::Mutex;
use super::poll::{Watchers, block_on};
use super::*;

/// Linux's pipe buffer.
const CAPACITY: u32 = 65536;

/// What the two ends of a pipe tell each other.
struct Shared {
    watchers: Watchers,
    /// The last write found no room, and nothing has been read since.
    full: AtomicBool,
    /// Another process has an end too, and does not say what it does with it.
    foreign: AtomicBool,
}

impl Shared {
    fn new(foreign: bool) -> Arc<Self> {
        Arc::new(Shared {
            watchers: Watchers::new(),
            full: AtomicBool::new(false),
            foreign: AtomicBool::new(foreign),
        })
    }

    fn changes(&self) -> Changes<'_> {
        Changes {
            watchers: Some(&self.watchers),
            unannounced: self.foreign.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
}

struct Owned(HANDLE);

// SAFETY: pipe handles may be used from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: this end's own handle, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn closed(code: u32) -> bool {
    matches!(
        code,
        ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED
    )
}

struct Reader {
    handle: Owned,
    shared: Arc<Shared>,
}

impl Reader {
    /// How much there is to read, or `None` once every writer is gone.
    fn available(&self) -> Option<usize> {
        let mut available = 0;
        // SAFETY: a writable count, and nothing else asked for.
        let ok = unsafe {
            PeekNamedPipe(
                self.handle.0,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(available as usize)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let handle = std::mem::replace(&mut self.handle, Owned(INVALID_HANDLE_VALUE));
        drop(handle);
        self.shared.watchers.notify();
    }
}

impl Object for Reader {
    fn read(&self, out: &mut [u8], nonblocking: bool) -> Res<usize> {
        loop {
            match self.available() {
                None => return Ok(0),
                Some(0) if nonblocking => return Err(EAGAIN),
                Some(0) => {
                    block_on(self, POLLIN, None)?;
                    continue;
                }
                Some(_) => {}
            }
            let mut read = 0;
            // SAFETY: a buffer with its length. Something is there, so this does not
            // wait unless another reader takes it first.
            let ok = unsafe {
                ReadFile(
                    self.handle.0,
                    out.as_mut_ptr(),
                    out.len().min(CAPACITY as usize) as u32,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            // SAFETY: reads this thread's last-error value.
            if ok == 0 && closed(unsafe { GetLastError() }) {
                return Ok(0);
            }
            check(ok)?;
            // A zero-length write is a message of its own to Windows, and nothing here.
            if read > 0 {
                if self.shared.full.swap(false, Ordering::AcqRel) {
                    self.shared.watchers.notify_of(POLLOUT);
                }
                if self.shared.foreign.load(Ordering::Relaxed) {
                    // Nobody says when more comes, so whatever is there then is news.
                    self.shared.watchers.renew(POLLIN);
                }
                return Ok(read as usize);
            }
        }
    }

    fn write(&self, _: &[u8], _: bool) -> Res<usize> {
        Err(EBADF)
    }

    fn readiness(&self) -> c_short {
        match self.available() {
            None => POLLHUP,
            Some(0) => 0,
            Some(_) => POLLIN | POLLRDNORM,
        }
    }

    fn changes(&self) -> Changes<'_> {
        self.shared.changes()
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(S_IFIFO | 0o600))
    }

    fn handle(&self) -> Option<HANDLE> {
        Some(self.handle.0)
    }

    fn inherit(&self, _: bool) -> Res<()> {
        self.shared.foreign.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn waiting(&self) -> Res<usize> {
        Ok(self.available().unwrap_or(0))
    }
}

struct Writer {
    handle: Owned,
    shared: Arc<Shared>,
    /// Whether the handle itself never waits. Until a child shares it that is how it is
    /// kept, so that a signal can end a wait; from then on it follows `O_NONBLOCK`,
    /// which the child shares too.
    immediate: Mutex<bool>,
}

impl Writer {
    fn new(handle: HANDLE, shared: Arc<Shared>) -> Self {
        let mut mode = 0;
        // SAFETY: a writable mode, and nothing else asked for.
        let known = unsafe {
            GetNamedPipeHandleStateW(
                handle,
                &mut mode,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        Writer {
            handle: Owned(handle),
            shared,
            immediate: Mutex::new(known != 0 && mode & PIPE_NOWAIT != 0),
        }
    }

    fn set_immediate(&self, now: &mut bool, immediate: bool) -> Res<()> {
        if *now != immediate {
            let mode = if immediate { PIPE_NOWAIT } else { PIPE_WAIT };
            // SAFETY: a mode, and neither of the settings a remote pipe has.
            check(unsafe {
                SetNamedPipeHandleState(self.handle.0, &mode, std::ptr::null(), std::ptr::null())
            })?;
            *now = immediate;
        }
        Ok(())
    }

    /// Writes what there is room for, or if the pipe has to wait, all of it.
    fn put(&self, data: &[u8], nonblocking: bool) -> Res<usize> {
        let mut now = self.immediate.lock();
        // Read under the lock, which `inherit` takes after setting it.
        let immediate = nonblocking || !self.shared.foreign.load(Ordering::SeqCst);
        self.set_immediate(&mut now, immediate)?;
        // Held for a write that cannot wait, so that the mode stays as it is. Starting a
        // child must not wait for one that can.
        let _held = immediate.then_some(now);
        self.put_as_set(data)
    }

    fn broken(&self) -> bool {
        // Win32 only says when something is written, and writing nothing looks like the
        // end of the pipe to a reader that is not of this layer.
        let mut info = FILE_PIPE_LOCAL_INFORMATION::default();
        let mut result = IO_STATUS_BLOCK::default();
        // SAFETY: a writable structure with its size.
        let status = unsafe {
            NtQueryInformationFile(
                self.handle.0,
                &mut result,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                FilePipeLocalInformation,
            )
        };
        // A handle that may not ask finds out as it writes.
        status >= 0 && info.NamedPipeState != FILE_PIPE_CONNECTED_STATE
    }

    fn put_as_set(&self, data: &[u8]) -> Res<usize> {
        let mut len = data.len().min(CAPACITY as usize);
        loop {
            let mut written = 0;
            // SAFETY: a buffer with its length.
            check(unsafe {
                WriteFile(
                    self.handle.0,
                    data.as_ptr(),
                    len as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            })?;
            // Windows writes all or nothing without waiting; POSIX promises that only
            // up to `PIPE_BUF`.
            if written != 0 || len <= PIPE_BUF as usize {
                return Ok(written as usize);
            }
            len = (len / 2).max(PIPE_BUF as usize);
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let handle = std::mem::replace(&mut self.handle, Owned(INVALID_HANDLE_VALUE));
        drop(handle);
        self.shared.watchers.notify();
    }
}

impl Object for Writer {
    fn read(&self, _: &mut [u8], _: bool) -> Res<usize> {
        Err(EBADF)
    }

    fn write(&self, data: &[u8], nonblocking: bool) -> Res<usize> {
        let mut done = 0;
        while done < data.len() {
            let written = match self.put(&data[done..], nonblocking) {
                Err(EPIPE) if done == 0 => {
                    super::signal::raise_here(SIGPIPE);
                    return Err(EPIPE);
                }
                Err(_) if done != 0 => break,
                other => other?,
            };
            if written != 0 {
                done += written;
                self.shared.full.store(false, Ordering::SeqCst);
                self.shared.watchers.notify_of(POLLIN);
                continue;
            }
            // Tried again once this is said, since a reader that made room before had
            // nothing to take back.
            if !self.shared.full.swap(true, Ordering::SeqCst) {
                continue;
            }
            if nonblocking {
                match done {
                    0 => return Err(EAGAIN),
                    _ => break,
                }
            }
            match block_on(self, POLLOUT, None) {
                Err(_) if done != 0 => break,
                other => other?,
            }
        }
        Ok(done)
    }

    fn readiness(&self) -> c_short {
        if self.broken() {
            return POLLERR | POLLOUT;
        }
        // Only a write finds out whether another process has made room.
        let full = match self.shared.foreign.load(Ordering::Relaxed) {
            true => self.shared.full.swap(false, Ordering::AcqRel),
            false => self.shared.full.load(Ordering::Acquire),
        };
        if full { 0 } else { POLLOUT | POLLWRNORM }
    }

    fn changes(&self) -> Changes<'_> {
        self.shared.changes()
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(S_IFIFO | 0o600))
    }

    fn handle(&self) -> Option<HANDLE> {
        Some(self.handle.0)
    }

    fn inherit(&self, nonblocking: bool) -> Res<()> {
        self.shared.foreign.store(true, Ordering::SeqCst);
        self.set_immediate(&mut self.immediate.lock(), nonblocking)
    }
}

/// A pipe end another process gave this one.
pub(crate) fn adopt(handle: HANDLE, writable: bool, flags: c_int) -> Arc<super::fd::Description> {
    let shared = Shared::new(true);
    match writable {
        true => {
            let writer = Writer::new(handle, shared);
            let nonblocking = if *writer.immediate.lock() {
                O_NONBLOCK
            } else {
                0
            };
            super::fd::Description::new(writer, flags | nonblocking | O_WRONLY)
        }
        false => super::fd::Description::new(
            Reader {
                handle: Owned(handle),
                shared,
            },
            flags | O_RDONLY,
        ),
    }
}

fn make(flags: c_int) -> Res<[c_int; 2]> {
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
        return Err(EINVAL);
    }
    let (mut read, mut write) = (INVALID_HANDLE_VALUE, INVALID_HANDLE_VALUE);
    // SAFETY: two writable handles.
    check(unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), CAPACITY) })
        .map_err(|_| last())?;
    let shared = Shared::new(false);
    let writer = Writer::new(write, Arc::clone(&shared));
    let reader = Reader {
        handle: Owned(read),
        shared,
    };
    let read = open_object(reader, flags | O_RDONLY)?;
    let write = open_object(writer, flags | O_WRONLY).inspect_err(|_| {
        let _ = super::fd::take(read);
    })?;
    Ok([read, write])
}

pub unsafe extern "C" fn pipe2(fds: *mut c_int, flags: c_int) -> c_int {
    status(make(flags).and_then(|made| {
        // SAFETY: the caller's array of two, or null.
        *unsafe { fds.cast::<[c_int; 2]>().as_mut() }.ok_or(EFAULT)? = made;
        Ok(())
    }))
}

pub unsafe extern "C" fn pipe(fds: *mut c_int) -> c_int {
    // SAFETY: the caller's array of two.
    unsafe { pipe2(fds, 0) }
}
