//! Who is at the ends of a socket.

use std::net::SocketAddr;

use libc::os::fd::AsRawFd;

use crate::sys;

/// Who is on the other end of a connected Unix socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    /// `None` where the host cannot say.
    pub pid: Option<i32>,
    pub uid: u32,
    pub gid: u32,
}

pub fn peer(socket: &impl AsRawFd) -> Option<Peer> {
    sys::peer(socket.as_raw_fd())
}

/// Where a TCP connection stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpState {
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    CloseWait,
    FinWait1,
    Closing,
    LastAck,
    FinWait2,
    TimeWait,
}

/// A TCP or UDP socket some process holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InternetSocket {
    /// Whether it was made as an IPv6 socket, which can still carry IPv4.
    pub v6: bool,
    pub local: SocketAddr,
    /// Unspecified, with port 0, for a socket that is not connected.
    pub remote: SocketAddr,
    /// `None` for UDP.
    pub tcp: Option<TcpState>,
    /// An opaque identity, the same in every process that holds the socket.
    pub handle: u64,
}

/// A Unix-domain socket some process holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnixSocket {
    /// The host's `SOCK_*`.
    pub kind: i32,
    /// As [`InternetSocket::handle`].
    pub handle: u64,
    /// The name it is bound to, as `sun_path` holds it: empty for none, and
    /// starting with a NUL for an abstract one.
    pub path: Vec<u8>,
    /// The connected socket's handle, or 0 where there is none or the host does
    /// not say.
    pub peer: u64,
    /// The connected socket's name.
    pub peer_path: Vec<u8>,
}

/// The TCP or UDP socket that `fd` is in process `pid`. `None` for any other
/// descriptor, and on a host that does not say.
pub fn internet(pid: i32, fd: i32) -> Option<InternetSocket> {
    sys::internet_socket(pid, fd)
}

/// The Unix-domain socket that `fd` is in process `pid`. `None` as for
/// [`internet`].
pub fn unix(pid: i32, fd: i32) -> Option<UnixSocket> {
    sys::unix_socket(pid, fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn an_internet_socket_is_known_by_its_endpoints() {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let me = crate::process::me();

        let socket = internet(me, client.as_raw_fd()).unwrap();
        assert!(!socket.v6);
        assert_eq!(socket.local, client.local_addr().unwrap());
        assert_eq!(socket.remote, client.peer_addr().unwrap());
        assert_eq!(socket.tcp, Some(TcpState::Established));

        let socket = internet(me, listener.as_raw_fd()).unwrap();
        assert_eq!(socket.local, listener.local_addr().unwrap());
        assert_eq!(socket.remote.port(), 0);
        assert_eq!(socket.tcp, Some(TcpState::Listen));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_unix_socket_is_known_by_the_name_it_is_bound_to() {
        let path = std::env::temp_dir().join(format!("starnix-un-{}", std::process::id()));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let socket = unix(crate::process::me(), listener.as_raw_fd()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(socket.path, path.as_os_str().as_encoded_bytes());
        assert_eq!(socket.kind, libc::SOCK_STREAM);
        assert_ne!(socket.handle, 0);
        assert!(internet(crate::process::me(), listener.as_raw_fd()).is_none());
    }

    #[test]
    fn a_socket_pair_is_this_user_at_both_ends() {
        let (one, _other) = libc::os::net::UnixStream::pair().unwrap();
        let peer = peer(&one).unwrap();
        // SAFETY: the identity getters have no preconditions.
        assert_eq!(peer.uid, unsafe { libc::geteuid() });
        assert_eq!(peer.gid, unsafe { libc::getegid() });
        assert!(peer.pid.is_none_or(|pid| pid == crate::process::me()));
    }
}
