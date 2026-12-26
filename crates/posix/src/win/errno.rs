//! `errno`, and Win32's and Winsock's errors as values of it.

use std::cell::Cell;

use windows_sys::Win32::Foundation as w;
use windows_sys::Win32::Networking::WinSock as ws;

use super::*;

/// Marks a `GetLastError` value as an errno Win32 has no code for: the bit it reserves
/// for codes an application defines.
pub(crate) const APPLICATION_ERROR: u32 = 1 << 29;

/// What this layer's own functions return: an errno on failure.
pub(crate) type Res<T> = Result<T, c_int>;

thread_local! {
    static ERRNO: Cell<c_int> = const { Cell::new(0) };
}

pub unsafe extern "C" fn __errno_location() -> *mut c_int {
    ERRNO.with(Cell::as_ptr)
}

pub(crate) fn set(errno: c_int) {
    ERRNO.set(errno);
    // SAFETY: sets this thread's last-error value.
    unsafe { w::SetLastError(to_win32(errno)) };
}

/// Puts `errno` back after something that may have changed it.
pub(crate) fn restore(errno: c_int) {
    set(errno);
}

/// The code that [`from_win32`] reads back as `errno`. This is what `std` finds when it
/// makes an error of the last one, so where Win32 has the same error it is that.
pub(crate) fn to_win32(errno: c_int) -> u32 {
    let socket = |code: i32| code as u32;
    match errno {
        ENOENT => w::ERROR_FILE_NOT_FOUND,
        EACCES => w::ERROR_ACCESS_DENIED,
        EPERM => w::ERROR_PRIVILEGE_NOT_HELD,
        EEXIST => w::ERROR_FILE_EXISTS,
        EBADF => w::ERROR_INVALID_HANDLE,
        ENOMEM => w::ERROR_NOT_ENOUGH_MEMORY,
        EINVAL => w::ERROR_INVALID_PARAMETER,
        EFAULT => w::ERROR_NOACCESS,
        EMFILE => w::ERROR_TOO_MANY_OPEN_FILES,
        EXDEV => w::ERROR_NOT_SAME_DEVICE,
        EROFS => w::ERROR_WRITE_PROTECT,
        ENOSPC => w::ERROR_DISK_FULL,
        ENOTEMPTY => w::ERROR_DIR_NOT_EMPTY,
        ENOTDIR => w::ERROR_DIRECTORY,
        EISDIR => w::ERROR_DIRECTORY_NOT_SUPPORTED,
        ENAMETOOLONG => w::ERROR_FILENAME_EXCED_RANGE,
        EPIPE => w::ERROR_BROKEN_PIPE,
        ELOOP => w::ERROR_CANT_RESOLVE_FILENAME,
        EBUSY => w::ERROR_BUSY,
        ENOTSUP => w::ERROR_NOT_SUPPORTED,
        ENOEXEC => w::ERROR_BAD_EXE_FORMAT,
        EAGAIN => socket(ws::WSAEWOULDBLOCK),
        ETIMEDOUT => socket(ws::WSAETIMEDOUT),
        EINPROGRESS => socket(ws::WSAEINPROGRESS),
        EADDRINUSE => socket(ws::WSAEADDRINUSE),
        EADDRNOTAVAIL => socket(ws::WSAEADDRNOTAVAIL),
        ECONNABORTED => socket(ws::WSAECONNABORTED),
        ECONNREFUSED => socket(ws::WSAECONNREFUSED),
        ECONNRESET => socket(ws::WSAECONNRESET),
        ENOTCONN => socket(ws::WSAENOTCONN),
        EHOSTUNREACH => socket(ws::WSAEHOSTUNREACH),
        ENETUNREACH => socket(ws::WSAENETUNREACH),
        ENETDOWN => socket(ws::WSAENETDOWN),
        errno => APPLICATION_ERROR | errno as u32,
    }
}

pub(crate) fn get() -> c_int {
    ERRNO.get()
}

/// A C function's way of returning `result`: `failure`, with `errno` set.
pub(crate) fn returning<T>(result: Res<T>, failure: T) -> T {
    result.unwrap_or_else(|errno| {
        set(errno);
        failure
    })
}

/// [`returning`], for the functions that answer 0 or -1.
pub(crate) fn status(result: Res<()>) -> c_int {
    returning(result.map(|()| 0), -1)
}

/// [`returning`], for the functions that answer a count or -1.
pub(crate) fn count(result: Res<usize>) -> ssize_t {
    returning(result.map(|n| n as ssize_t), -1)
}

/// The errno for the Win32 call that just failed.
pub(crate) fn last() -> c_int {
    // SAFETY: reads this thread's last-error value.
    from_win32(unsafe { w::GetLastError() })
}

/// The errno for the Winsock call that just failed.
pub(crate) fn last_socket() -> c_int {
    // SAFETY: as in `last`.
    from_winsock(unsafe { ws::WSAGetLastError() })
}

/// Win32's `BOOL` as a result.
pub(crate) fn check(ok: windows_sys::core::BOOL) -> Res<()> {
    match ok {
        0 => Err(last()),
        _ => Ok(()),
    }
}

/// The errno in an error `std` returned.
pub(crate) fn from_io(error: &std::io::Error) -> c_int {
    crate::os::error::ErrorExt::errno(error).unwrap_or(EIO)
}

pub(crate) fn from_win32(code: u32) -> c_int {
    if code & APPLICATION_ERROR != 0 {
        return (code & !APPLICATION_ERROR) as c_int;
    }
    match code {
        w::ERROR_FILE_NOT_FOUND
        | w::ERROR_PATH_NOT_FOUND
        | w::ERROR_INVALID_DRIVE
        | w::ERROR_BAD_PATHNAME
        | w::ERROR_INVALID_NAME
        | w::ERROR_BAD_NETPATH
        | w::ERROR_BAD_NET_NAME
        | w::ERROR_MOD_NOT_FOUND
        | w::ERROR_PROC_NOT_FOUND => ENOENT,
        w::ERROR_ACCESS_DENIED
        | w::ERROR_SHARING_VIOLATION
        | w::ERROR_LOCK_VIOLATION
        | w::ERROR_CANNOT_MAKE
        | w::ERROR_DELETE_PENDING => EACCES,
        w::ERROR_PRIVILEGE_NOT_HELD => EPERM,
        w::ERROR_FILE_EXISTS | w::ERROR_ALREADY_EXISTS => EEXIST,
        w::ERROR_INVALID_HANDLE => EBADF,
        w::ERROR_NOT_ENOUGH_MEMORY
        | w::ERROR_OUTOFMEMORY
        | w::ERROR_COMMITMENT_LIMIT
        | w::ERROR_INVALID_ADDRESS => ENOMEM,
        w::ERROR_NOACCESS => EFAULT,
        w::ERROR_TOO_MANY_OPEN_FILES => EMFILE,
        w::ERROR_NOT_SAME_DEVICE => EXDEV,
        w::ERROR_WRITE_PROTECT => EROFS,
        w::ERROR_DISK_FULL | w::ERROR_HANDLE_DISK_FULL => ENOSPC,
        w::ERROR_DIR_NOT_EMPTY => ENOTEMPTY,
        w::ERROR_DIRECTORY => ENOTDIR,
        w::ERROR_DIRECTORY_NOT_SUPPORTED => EISDIR,
        w::ERROR_FILENAME_EXCED_RANGE | w::ERROR_BUFFER_OVERFLOW => ENAMETOOLONG,
        w::ERROR_BROKEN_PIPE | w::ERROR_NO_DATA | w::ERROR_PIPE_NOT_CONNECTED => EPIPE,
        w::ERROR_CANT_RESOLVE_FILENAME => ELOOP,
        w::ERROR_BUSY | w::ERROR_PIPE_BUSY => EBUSY,
        w::WAIT_TIMEOUT | w::ERROR_SEM_TIMEOUT | w::ERROR_TIMEOUT => ETIMEDOUT,
        w::ERROR_OPERATION_ABORTED => ECANCELED,
        w::ERROR_NOT_SUPPORTED | w::ERROR_CALL_NOT_IMPLEMENTED | w::ERROR_INVALID_FUNCTION => {
            ENOTSUP
        }
        w::ERROR_BAD_EXE_FORMAT => ENOEXEC,
        w::ERROR_SEEK | w::ERROR_NEGATIVE_SEEK | w::ERROR_INVALID_PARAMETER => EINVAL,
        w::ERROR_WAIT_NO_CHILDREN => ECHILD,
        w::ERROR_NOT_A_REPARSE_POINT => EINVAL,
        w::ERROR_HANDLE_EOF => EINVAL,
        code if (ws::WSABASEERR as u32..ws::WSABASEERR as u32 + 2000).contains(&code) => {
            from_winsock(code as i32)
        }
        _ => EIO,
    }
}

pub(crate) fn from_winsock(code: i32) -> c_int {
    match code {
        ws::WSAEINTR => EINTR,
        ws::WSAEBADF => EBADF,
        ws::WSAEACCES => EACCES,
        ws::WSAEFAULT => EFAULT,
        ws::WSAEINVAL => EINVAL,
        ws::WSAEMFILE => EMFILE,
        ws::WSAEWOULDBLOCK => EAGAIN,
        ws::WSAEINPROGRESS => EINPROGRESS,
        ws::WSAEALREADY => EALREADY,
        ws::WSAENOTSOCK => ENOTSOCK,
        ws::WSAEDESTADDRREQ => EDESTADDRREQ,
        ws::WSAEMSGSIZE => EMSGSIZE,
        ws::WSAEPROTOTYPE => EPROTOTYPE,
        ws::WSAENOPROTOOPT => ENOPROTOOPT,
        ws::WSAEPROTONOSUPPORT => EPROTONOSUPPORT,
        ws::WSAESOCKTNOSUPPORT => ESOCKTNOSUPPORT,
        ws::WSAEOPNOTSUPP => EOPNOTSUPP,
        ws::WSAEPFNOSUPPORT => EPFNOSUPPORT,
        ws::WSAEAFNOSUPPORT => EAFNOSUPPORT,
        ws::WSAEADDRINUSE => EADDRINUSE,
        ws::WSAEADDRNOTAVAIL => EADDRNOTAVAIL,
        ws::WSAENETDOWN => ENETDOWN,
        ws::WSAENETUNREACH => ENETUNREACH,
        ws::WSAENETRESET => ENETRESET,
        ws::WSAECONNABORTED => ECONNABORTED,
        ws::WSAECONNRESET => ECONNRESET,
        ws::WSAENOBUFS => ENOBUFS,
        ws::WSAEISCONN => EISCONN,
        ws::WSAENOTCONN => ENOTCONN,
        ws::WSAESHUTDOWN => EPIPE,
        ws::WSAETIMEDOUT => ETIMEDOUT,
        ws::WSAECONNREFUSED => ECONNREFUSED,
        ws::WSAEHOSTDOWN => EHOSTDOWN,
        ws::WSAEHOSTUNREACH => EHOSTUNREACH,
        _ => EIO,
    }
}

/// `strerror`'s text, in glibc's words.
pub(crate) fn message(errno: c_int) -> &'static core::ffi::CStr {
    match errno {
        0 => c"Success",
        EPERM => c"Operation not permitted",
        ENOENT => c"No such file or directory",
        ESRCH => c"No such process",
        EINTR => c"Interrupted system call",
        EIO => c"Input/output error",
        E2BIG => c"Argument list too long",
        ENOEXEC => c"Exec format error",
        EBADF => c"Bad file descriptor",
        ECHILD => c"No child processes",
        EAGAIN => c"Resource temporarily unavailable",
        ENOMEM => c"Cannot allocate memory",
        EACCES => c"Permission denied",
        EFAULT => c"Bad address",
        EBUSY => c"Device or resource busy",
        EEXIST => c"File exists",
        EXDEV => c"Invalid cross-device link",
        ENODEV => c"No such device",
        ENOTDIR => c"Not a directory",
        EISDIR => c"Is a directory",
        EINVAL => c"Invalid argument",
        ENFILE => c"Too many open files in system",
        EMFILE => c"Too many open files",
        ENOTTY => c"Inappropriate ioctl for device",
        EFBIG => c"File too large",
        ENOSPC => c"No space left on device",
        ESPIPE => c"Illegal seek",
        EROFS => c"Read-only file system",
        EPIPE => c"Broken pipe",
        EDOM => c"Numerical argument out of domain",
        ERANGE => c"Numerical result out of range",
        EDEADLK => c"Resource deadlock avoided",
        ENAMETOOLONG => c"File name too long",
        ENOSYS => c"Function not implemented",
        ENOTEMPTY => c"Directory not empty",
        ELOOP => c"Too many levels of symbolic links",
        EOVERFLOW => c"Value too large for defined data type",
        EILSEQ => c"Invalid or incomplete multibyte or wide character",
        ENOTSOCK => c"Socket operation on non-socket",
        EMSGSIZE => c"Message too long",
        ENOPROTOOPT => c"Protocol not available",
        EPROTONOSUPPORT => c"Protocol not supported",
        ENOTSUP => c"Operation not supported",
        EAFNOSUPPORT => c"Address family not supported by protocol",
        EADDRINUSE => c"Address already in use",
        EADDRNOTAVAIL => c"Cannot assign requested address",
        ENETUNREACH => c"Network is unreachable",
        ECONNABORTED => c"Software caused connection abort",
        ECONNRESET => c"Connection reset by peer",
        ENOBUFS => c"No buffer space available",
        EISCONN => c"Transport endpoint is already connected",
        ENOTCONN => c"Transport endpoint is not connected",
        ETIMEDOUT => c"Connection timed out",
        ECONNREFUSED => c"Connection refused",
        EHOSTUNREACH => c"No route to host",
        EALREADY => c"Operation already in progress",
        EINPROGRESS => c"Operation now in progress",
        ECANCELED => c"Operation canceled",
        _ => c"Unknown error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_errno_survives_being_a_win32_code() {
        for errno in 1..134 {
            assert_eq!(from_win32(to_win32(errno)), errno);
        }
    }
}
