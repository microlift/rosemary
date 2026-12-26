//! Descriptors, as `std::os::fd` has them on Unix.

use std::collections::HashMap;
use std::fs::File;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, IntoRawSocket, OwnedHandle};
use std::process::Stdio;
use std::sync::Mutex;

use super::error::last;
use crate::c_int;
use crate::win::borrowed;

pub type RawFd = c_int;

pub trait AsRawFd {
    fn as_raw_fd(&self) -> RawFd;
}

pub trait FromRawFd {
    /// # Safety
    /// `fd` must be open and the caller's to give away.
    unsafe fn from_raw_fd(fd: RawFd) -> Self;
}

pub trait IntoRawFd {
    fn into_raw_fd(self) -> RawFd;
}

pub trait AsFd {
    fn as_fd(&self) -> BorrowedFd<'_>;
}

/// A descriptor, closed when this is dropped.
#[derive(Debug)]
pub struct OwnedFd(RawFd);

impl OwnedFd {
    pub fn try_clone(&self) -> std::io::Result<OwnedFd> {
        self.as_fd().try_clone_to_owned()
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        // SAFETY: this one's own, closed once.
        unsafe { crate::close(self.0) };
    }
}

impl AsRawFd for OwnedFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

impl IntoRawFd for OwnedFd {
    fn into_raw_fd(self) -> RawFd {
        ManuallyDrop::new(self).0
    }
}

impl FromRawFd for OwnedFd {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        OwnedFd(fd)
    }
}

/// A descriptor that something else will close.
#[derive(Clone, Copy, Debug)]
pub struct BorrowedFd<'a>(RawFd, PhantomData<&'a OwnedFd>);

impl BorrowedFd<'_> {
    /// # Safety
    /// `fd` must stay open for as long as this is used.
    pub const unsafe fn borrow_raw(fd: RawFd) -> Self {
        BorrowedFd(fd, PhantomData)
    }

    pub fn try_clone_to_owned(&self) -> std::io::Result<OwnedFd> {
        // SAFETY: only integers.
        match unsafe { crate::fcntl(self.0, crate::F_DUPFD_CLOEXEC, 0) } {
            -1 => Err(last()),
            fd => Ok(OwnedFd(fd)),
        }
    }
}

impl AsRawFd for BorrowedFd<'_> {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

impl AsRawFd for RawFd {
    fn as_raw_fd(&self) -> RawFd {
        *self
    }
}

impl<T: AsRawFd> AsRawFd for &T {
    fn as_raw_fd(&self) -> RawFd {
        T::as_raw_fd(self)
    }
}

impl<T: AsFd> AsFd for &T {
    fn as_fd(&self) -> BorrowedFd<'_> {
        T::as_fd(self)
    }
}

impl AsFd for BorrowedFd<'_> {
    fn as_fd(&self) -> BorrowedFd<'_> {
        *self
    }
}

impl AsFd for OwnedFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        BorrowedFd(self.0, PhantomData)
    }
}

/// The descriptors lent to handles that `std` owns, by handle.
///
/// `std` closes such a handle without saying so, and Windows may then give its number
/// to another, so what a descriptor stands for is set again each time it is asked for.
static LENT: Mutex<Option<HashMap<usize, RawFd>>> = Mutex::new(None);

fn lend(key: usize, renew: impl FnOnce(Option<RawFd>) -> Option<RawFd>) -> RawFd {
    let mut lent = LENT.lock().unwrap_or_else(|e| e.into_inner());
    let lent = lent.get_or_insert_default();
    match renew(lent.get(&key).copied()) {
        Some(fd) => {
            lent.insert(key, fd);
            fd
        }
        None => -1,
    }
}

macro_rules! lent {
    ($($type:ty, $raw:ident, $renew:path;)*) => {$(
        impl AsRawFd for $type {
            fn as_raw_fd(&self) -> RawFd {
                let raw = self.$raw();
                lend(raw as usize, |fd| $renew(raw, fd))
            }
        }

        impl AsFd for $type {
            fn as_fd(&self) -> BorrowedFd<'_> {
                BorrowedFd(self.as_raw_fd(), PhantomData)
            }
        }
    )*};
}

lent! {
    File, as_raw_handle, borrowed::file;
    std::process::ChildStdin, as_raw_handle, borrowed::writer;
    std::process::ChildStdout, as_raw_handle, borrowed::reader;
    std::process::ChildStderr, as_raw_handle, borrowed::reader;
}

/// The three streams have the numbers they always have.
macro_rules! standard {
    ($($type:ty = $fd:expr;)*) => {$(
        impl AsRawFd for $type {
            fn as_raw_fd(&self) -> RawFd {
                $fd
            }
        }

        impl AsFd for $type {
            fn as_fd(&self) -> BorrowedFd<'_> {
                BorrowedFd($fd, PhantomData)
            }
        }
    )*};
}

standard! {
    std::io::Stdin = crate::STDIN_FILENO;
    std::io::Stdout = crate::STDOUT_FILENO;
    std::io::Stderr = crate::STDERR_FILENO;
}

impl IntoRawFd for File {
    fn into_raw_fd(self) -> RawFd {
        borrowed::give_file(self.into_raw_handle())
    }
}

impl From<File> for OwnedFd {
    fn from(file: File) -> Self {
        OwnedFd(file.into_raw_fd())
    }
}

macro_rules! given_sockets {
    ($($type:ty)*) => {$(
        impl IntoRawFd for $type {
            fn into_raw_fd(self) -> RawFd {
                borrowed::give_socket(self.into_raw_socket() as _)
            }
        }

        impl From<$type> for OwnedFd {
            fn from(socket: $type) -> Self {
                OwnedFd(socket.into_raw_fd())
            }
        }
    )*};
}

given_sockets! {
    std::net::TcpStream
    std::net::TcpListener
    std::net::UdpSocket
}

/// A handle `std` can own for `fd`, which it no longer needs.
fn into_handle(fd: OwnedFd) -> std::io::Result<OwnedHandle> {
    let handle = borrowed::duplicate(fd.0).map_err(super::error::from_errno)?;
    // SAFETY: a handle made just now, for this.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// `std` cannot say that a descriptor names nothing it could hold, and a file made of
/// no handle would do worse later.
const NOT_A_FILE: &str = "a descriptor that is a file's";

impl FromRawFd for File {
    unsafe fn from_raw_fd(fd: RawFd) -> Self {
        File::from(OwnedFd(fd))
    }
}

impl From<OwnedFd> for File {
    fn from(fd: OwnedFd) -> Self {
        File::from(into_handle(fd).expect(NOT_A_FILE))
    }
}

impl From<OwnedFd> for Stdio {
    fn from(fd: OwnedFd) -> Self {
        Stdio::from(into_handle(fd).expect(NOT_A_FILE))
    }
}
