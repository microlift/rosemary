//! `std`'s errors as errno values, and the other way about.

use std::io::Error;

use crate::c_int;

pub trait ErrorExt {
    /// The errno this error is, if it came from the host.
    fn errno(&self) -> Option<c_int>;
}

#[cfg(unix)]
impl ErrorExt for Error {
    fn errno(&self) -> Option<c_int> {
        self.raw_os_error()
    }
}

#[cfg(unix)]
pub fn from_errno(errno: c_int) -> Error {
    Error::from_raw_os_error(errno)
}

/// What the C function that just failed left in `errno`.
///
/// Not `Error::last_os_error`, whose kind is never `Interrupted` on Windows.
pub fn last() -> Error {
    #[cfg(unix)]
    return Error::last_os_error();
    #[cfg(windows)]
    from_errno(crate::win::errno::get())
}

#[cfg(windows)]
impl ErrorExt for Error {
    fn errno(&self) -> Option<c_int> {
        use std::io::ErrorKind;
        if let Some(code) = self.raw_os_error() {
            return Some(crate::win::errno::from_win32(code as u32));
        }
        match self.kind() {
            ErrorKind::Interrupted if self.get_ref().is_none() => Some(crate::EINTR),
            _ => None,
        }
    }
}

#[cfg(windows)]
pub fn from_errno(errno: c_int) -> Error {
    match errno {
        // `std` has no Windows code that is this kind, and callers retry on it.
        crate::EINTR => std::io::ErrorKind::Interrupted.into(),
        errno => Error::from_raw_os_error(crate::win::errno::to_win32(errno) as i32),
    }
}
