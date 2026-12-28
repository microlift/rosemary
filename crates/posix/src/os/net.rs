//! Local sockets, as `std::os::unix::net` has them.

use std::ffi::CString;
use std::io::{Read, Result, Write};
use std::path::Path;
use std::time::Duration;

use super::error::{from_errno, last};
use super::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use super::ffi::OsStrExt;
use crate::*;

fn check(status: c_int) -> Result<c_int> {
    match status {
        -1 => Err(last()),
        status => Ok(status),
    }
}

fn size(count: ssize_t) -> Result<usize> {
    usize::try_from(count).map_err(|_| last())
}

fn open(kind: c_int) -> Result<OwnedFd> {
    // SAFETY: only integers; the descriptor is this call's own.
    unsafe {
        let fd = check(socket(AF_UNIX, kind | SOCK_CLOEXEC, 0))?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn pair_of(kind: c_int) -> Result<[OwnedFd; 2]> {
    let mut fds = [0; 2];
    // SAFETY: room for two descriptors, which are this call's own.
    unsafe {
        check(socketpair(
            AF_UNIX,
            kind | SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        ))?;
        Ok(fds.map(|fd| OwnedFd::from_raw_fd(fd)))
    }
}

/// `path` as an address, with the length that covers it.
fn address(path: &Path) -> Result<(sockaddr_un, socklen_t)> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let name = name.as_bytes_with_nul();
    // SAFETY: integers, for which zero is a value.
    let mut out: sockaddr_un = unsafe { std::mem::zeroed() };
    out.sun_family = AF_UNIX as sa_family_t;
    if name.len() > out.sun_path.len() {
        return Err(from_errno(ENAMETOOLONG));
    }
    for (to, &from) in out.sun_path.iter_mut().zip(name) {
        *to = from as c_char;
    }
    let len = std::mem::offset_of!(sockaddr_un, sun_path) + name.len();
    Ok((out, len as socklen_t))
}

type Call = unsafe extern "C" fn(c_int, *const sockaddr, socklen_t) -> c_int;

fn name(socket: &OwnedFd, path: &Path, call: Call) -> Result<()> {
    let (address, len) = address(path)?;
    // SAFETY: an address with its length.
    check(unsafe { call(socket.as_raw_fd(), (&raw const address).cast(), len) }).map(drop)
}

fn set_timeout(socket: &OwnedFd, option: c_int, timeout: Option<Duration>) -> Result<()> {
    if timeout == Some(Duration::ZERO) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let time = timeout.map_or(timeval::default(), |timeout| timeval {
        tv_sec: timeout.as_secs() as time_t,
        // Zero would mean none.
        tv_usec: match (timeout.as_secs(), timeout.subsec_micros()) {
            (0, 0) => 1,
            (_, micros) => suseconds_t::from(micros),
        },
    });
    // SAFETY: an option's value with its size.
    check(unsafe {
        setsockopt(
            socket.as_raw_fd(),
            SOL_SOCKET,
            option,
            (&raw const time).cast(),
            size_of_val(&time) as socklen_t,
        )
    })
    .map(drop)
}

fn set_nonblocking(socket: &OwnedFd, on: bool) -> Result<()> {
    // SAFETY: only integers.
    unsafe {
        let flags = check(fcntl(socket.as_raw_fd(), F_GETFL))? & !O_NONBLOCK;
        let wanted = if on { O_NONBLOCK } else { 0 };
        check(fcntl(socket.as_raw_fd(), F_SETFL, flags | wanted)).map(drop)
    }
}

fn receive(socket: &OwnedFd, out: &mut [u8]) -> Result<usize> {
    // SAFETY: a buffer with its length.
    size(unsafe { recv(socket.as_raw_fd(), out.as_mut_ptr().cast(), out.len(), 0) })
}

fn transmit(socket: &OwnedFd, data: &[u8]) -> Result<usize> {
    // SAFETY: a buffer with its length.
    size(unsafe {
        send(
            socket.as_raw_fd(),
            data.as_ptr().cast(),
            data.len(),
            MSG_NOSIGNAL,
        )
    })
}

macro_rules! sockets {
    ($($(#[$meta:meta])* $name:ident;)*) => {$(
        $(#[$meta])*
        #[derive(Debug)]
        pub struct $name(OwnedFd);

        impl $name {
            pub fn set_nonblocking(&self, on: bool) -> Result<()> {
                set_nonblocking(&self.0, on)
            }

            pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
                set_timeout(&self.0, SO_RCVTIMEO, timeout)
            }

            pub fn set_write_timeout(&self, timeout: Option<Duration>) -> Result<()> {
                set_timeout(&self.0, SO_SNDTIMEO, timeout)
            }

            pub fn try_clone(&self) -> Result<Self> {
                self.0.try_clone().map($name)
            }
        }

        impl AsRawFd for $name {
            fn as_raw_fd(&self) -> RawFd {
                self.0.as_raw_fd()
            }
        }

        impl AsFd for $name {
            fn as_fd(&self) -> BorrowedFd<'_> {
                self.0.as_fd()
            }
        }

        impl IntoRawFd for $name {
            fn into_raw_fd(self) -> RawFd {
                self.0.into_raw_fd()
            }
        }

        impl FromRawFd for $name {
            unsafe fn from_raw_fd(fd: RawFd) -> Self {
                // SAFETY: the caller's promise.
                $name(unsafe { OwnedFd::from_raw_fd(fd) })
            }
        }

        impl From<$name> for OwnedFd {
            fn from(socket: $name) -> Self {
                socket.0
            }
        }

        impl From<OwnedFd> for $name {
            fn from(fd: OwnedFd) -> Self {
                $name(fd)
            }
        }
    )*};
}

sockets! {
    /// A connection.
    UnixStream;
    /// A socket that takes connections.
    UnixListener;
    /// A socket that takes messages.
    UnixDatagram;
}

impl UnixStream {
    pub fn connect(path: impl AsRef<Path>) -> Result<Self> {
        let socket = open(SOCK_STREAM)?;
        name(&socket, path.as_ref(), crate::connect)?;
        Ok(UnixStream(socket))
    }

    pub fn pair() -> Result<(Self, Self)> {
        let [one, other] = pair_of(SOCK_STREAM)?;
        Ok((UnixStream(one), UnixStream(other)))
    }

    pub fn shutdown(&self, how: std::net::Shutdown) -> Result<()> {
        let how = match how {
            std::net::Shutdown::Read => SHUT_RD,
            std::net::Shutdown::Write => SHUT_WR,
            std::net::Shutdown::Both => SHUT_RDWR,
        };
        // SAFETY: only integers.
        check(unsafe { crate::shutdown(self.as_raw_fd(), how) }).map(drop)
    }
}

impl Read for &UnixStream {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        receive(&self.0, out)
    }
}

impl Write for &UnixStream {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        transmit(&self.0, data)
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Read for UnixStream {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        (&*self).read(out)
    }
}

impl Write for UnixStream {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        (&*self).write(data)
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Where a connection came from, which for a client is nowhere with a name.
#[derive(Clone, Debug)]
pub struct SocketAddr(());

impl UnixListener {
    pub fn bind(path: impl AsRef<Path>) -> Result<Self> {
        const BACKLOG: c_int = 128;
        let socket = open(SOCK_STREAM)?;
        name(&socket, path.as_ref(), crate::bind)?;
        // SAFETY: only integers.
        check(unsafe { listen(socket.as_raw_fd(), BACKLOG) })?;
        Ok(UnixListener(socket))
    }

    pub fn accept(&self) -> Result<(UnixStream, SocketAddr)> {
        let null = std::ptr::null_mut();
        // SAFETY: no address is asked for; the descriptor is this call's own.
        let socket = unsafe {
            let fd = accept4(self.as_raw_fd(), null, std::ptr::null_mut(), SOCK_CLOEXEC);
            OwnedFd::from_raw_fd(check(fd)?)
        };
        Ok((UnixStream(socket), SocketAddr(())))
    }
}

impl UnixDatagram {
    pub fn unbound() -> Result<Self> {
        open(SOCK_DGRAM).map(UnixDatagram)
    }

    pub fn bind(path: impl AsRef<Path>) -> Result<Self> {
        let socket = open(SOCK_DGRAM)?;
        name(&socket, path.as_ref(), crate::bind)?;
        Ok(UnixDatagram(socket))
    }

    pub fn pair() -> Result<(Self, Self)> {
        let [one, other] = pair_of(SOCK_DGRAM)?;
        Ok((UnixDatagram(one), UnixDatagram(other)))
    }

    pub fn recv(&self, out: &mut [u8]) -> Result<usize> {
        receive(&self.0, out)
    }

    pub fn send(&self, data: &[u8]) -> Result<usize> {
        transmit(&self.0, data)
    }

    pub fn send_to(&self, data: &[u8], path: impl AsRef<Path>) -> Result<usize> {
        let (address, len) = address(path.as_ref())?;
        // SAFETY: a buffer and an address with their lengths.
        size(unsafe {
            sendto(
                self.as_raw_fd(),
                data.as_ptr().cast(),
                data.len(),
                MSG_NOSIGNAL,
                (&raw const address).cast(),
                len,
            )
        })
    }
}
