use std::ffi::c_void;

use super::host;
use crate::errno;

/// Darwin's `SOL_SOCKET`.
const SOL_SOCKET: i32 = 0xffff;
#[cfg(not(target_os = "macos"))]
const TICKS_PER_SECOND: u32 = 100;
/// The `IPPROTO_*` levels, which do agree: they are the IANA protocol numbers.
const IPPROTO_IP: i32 = 0;
const IPPROTO_TCP: i32 = 6;
const IPPROTO_IPV6: i32 = 41;

/// Darwin socket option names from `<sys/socket.h>`.
mod so {
    pub const DEBUG: i32 = 0x0001;
    pub const ACCEPTCONN: i32 = 0x0002;
    pub const REUSEADDR: i32 = 0x0004;
    pub const KEEPALIVE: i32 = 0x0008;
    pub const DONTROUTE: i32 = 0x0010;
    pub const BROADCAST: i32 = 0x0020;
    pub const LINGER: i32 = 0x0080;
    pub const OOBINLINE: i32 = 0x0100;
    pub const REUSEPORT: i32 = 0x0200;
    pub const TIMESTAMP: i32 = 0x0400;
    pub const SNDBUF: i32 = 0x1001;
    pub const RCVBUF: i32 = 0x1002;
    pub const SNDLOWAT: i32 = 0x1003;
    pub const RCVLOWAT: i32 = 0x1004;
    pub const SNDTIMEO: i32 = 0x1005;
    pub const RCVTIMEO: i32 = 0x1006;
    pub const ERROR: i32 = 0x1007;
    pub const TYPE: i32 = 0x1008;
    pub const NREAD: i32 = 0x1020;
    pub const NOSIGPIPE: i32 = 0x1022;
    pub const NWRITE: i32 = 0x1024;
    pub const LINGER_SEC: i32 = 0x1080;
}

/// Darwin IPv4 option names from `<netinet/in.h>`.
///
/// Allowed dead because the set is the point: a name missing from one of these
/// tables is a Darwin option that would be forwarded unrecognised, and a host
/// with no counterpart for one leaves it listed but unused.
#[allow(dead_code)]
mod ip {
    pub const OPTIONS: i32 = 1;
    pub const HDRINCL: i32 = 2;
    pub const TOS: i32 = 3;
    pub const TTL: i32 = 4;
    pub const RECVOPTS: i32 = 5;
    pub const RECVDSTADDR: i32 = 7;
    pub const MULTICAST_IF: i32 = 9;
    pub const MULTICAST_TTL: i32 = 10;
    pub const MULTICAST_LOOP: i32 = 11;
    pub const ADD_MEMBERSHIP: i32 = 12;
    pub const DROP_MEMBERSHIP: i32 = 13;
    pub const RECVIF: i32 = 20;
    pub const RECVTTL: i32 = 24;
    pub const PKTINFO: i32 = 26;
    pub const RECVTOS: i32 = 27;
    pub const DONTFRAG: i32 = 28;
}

/// Darwin IPv6 option names from `<netinet6/in6.h>`.
#[allow(dead_code)]
mod ipv6 {
    pub const UNICAST_HOPS: i32 = 4;
    pub const MULTICAST_IF: i32 = 9;
    pub const MULTICAST_HOPS: i32 = 10;
    pub const MULTICAST_LOOP: i32 = 11;
    pub const ADD_MEMBERSHIP: i32 = 12;
    pub const DROP_MEMBERSHIP: i32 = 13;
    /// RFC 2292's `IPV6_PKTINFO`, which is what a program built without
    /// `__APPLE_USE_RFC_3542` - libresolv among them - calls it.
    pub const PKTINFO_2292: i32 = 19;
    pub const V6ONLY: i32 = 27;
    pub const RECVTCLASS: i32 = 35;
    pub const TCLASS: i32 = 36;
    pub const RECVPKTINFO: i32 = 61;
    pub const DONTFRAG: i32 = 62;
}

/// Darwin TCP option names from `<netinet/tcp.h>`.
#[allow(dead_code)]
mod tcp {
    pub const NODELAY: i32 = 0x01;
    pub const MAXSEG: i32 = 0x02;
    pub const NOPUSH: i32 = 0x04;
    pub const KEEPALIVE: i32 = 0x10;
    pub const KEEPINTVL: i32 = 0x101;
    pub const KEEPCNT: i32 = 0x102;
    pub const NOTSENT_LOWAT: i32 = 0x201;
}

/// Darwin's `SO_*` names, paired with the host's.
///
/// Linux implements SO_NOSIGPIPE per send.
const SOCKET_OPTIONS: &[(i32, i32)] = &[
    (so::DEBUG, libc::SO_DEBUG),
    (so::ACCEPTCONN, libc::SO_ACCEPTCONN),
    (so::REUSEADDR, libc::SO_REUSEADDR),
    (so::KEEPALIVE, libc::SO_KEEPALIVE),
    (so::DONTROUTE, libc::SO_DONTROUTE),
    (so::BROADCAST, libc::SO_BROADCAST),
    (so::LINGER, libc::SO_LINGER),
    (so::OOBINLINE, libc::SO_OOBINLINE),
    (so::REUSEPORT, libc::SO_REUSEPORT),
    (so::TIMESTAMP, libc::SO_TIMESTAMP),
    (so::SNDBUF, libc::SO_SNDBUF),
    (so::RCVBUF, libc::SO_RCVBUF),
    (so::SNDLOWAT, libc::SO_SNDLOWAT),
    (so::RCVLOWAT, libc::SO_RCVLOWAT),
    (so::SNDTIMEO, libc::SO_SNDTIMEO),
    (so::RCVTIMEO, libc::SO_RCVTIMEO),
    (so::ERROR, libc::SO_ERROR),
    (so::TYPE, libc::SO_TYPE),
    #[cfg(target_os = "macos")]
    (so::LINGER_SEC, libc::SO_LINGER_SEC),
    #[cfg(not(target_os = "macos"))]
    (so::LINGER_SEC, libc::SO_LINGER),
    #[cfg(not(any(target_os = "linux", windows)))]
    (so::NOSIGPIPE, libc::SO_NOSIGPIPE),
];

/// Darwin's `IP_*`, paired with the host's.
///
/// The numbering agrees with this host's up to `IP_RECVOPTS` and then stops:
/// Darwin's 26 is `IP_PKTINFO` (spelled `IP_RECVPKTINFO` when it is asked for
/// on receive) where this host's is 8, and Darwin's 27 is `IP_RECVTOS`.
const IP_OPTIONS: &[(i32, i32)] = &[
    (ip::OPTIONS, host::IP_OPTIONS),
    (ip::HDRINCL, libc::IP_HDRINCL),
    (ip::TOS, libc::IP_TOS),
    (ip::TTL, libc::IP_TTL),
    (ip::RECVOPTS, host::IP_RECVOPTS),
    (ip::MULTICAST_IF, libc::IP_MULTICAST_IF),
    (ip::MULTICAST_TTL, libc::IP_MULTICAST_TTL),
    (ip::MULTICAST_LOOP, libc::IP_MULTICAST_LOOP),
    (ip::ADD_MEMBERSHIP, libc::IP_ADD_MEMBERSHIP),
    (ip::DROP_MEMBERSHIP, libc::IP_DROP_MEMBERSHIP),
    (ip::RECVTTL, libc::IP_RECVTTL),
    (ip::RECVTOS, host::IP_RECVTOS),
];

/// Entries only some hosts can answer; a `None` is refused, not approximated.
///
/// Linux has neither `IP_RECVIF` nor `IP_RECVDSTADDR`, and answers all three
/// through its `IP_PKTINFO`; see [`interface`], which takes them before this
/// table.
const IP_OPTIONAL: &[(i32, Option<i32>)] = &[
    (ip::PKTINFO, host::IP_PKTINFO),
    (ip::RECVIF, host::IP_RECVIF),
    (ip::RECVDSTADDR, host::IP_RECVDSTADDR),
];

/// As [`IP_OPTIONAL`].
const IPV6_OPTIONAL: &[(i32, Option<i32>)] = &[(ipv6::PKTINFO_2292, host::IPV6_2292PKTINFO)];

/// Darwin's `IPV6_*`, paired with the host's.
///
/// Darwin keeps the RFC 3493 numbers - `IPV6_UNICAST_HOPS` is 4, as it is on
/// every other BSD - and this host does not: 4 here is `IPV6_ADDRFORM`, and 16
/// here is the hop limit. Darwin's 36 is `IPV6_TCLASS`, which is what this table
/// once aimed at the hop limit.
const IPV6_OPTIONS: &[(i32, i32)] = &[
    (ipv6::UNICAST_HOPS, libc::IPV6_UNICAST_HOPS),
    (ipv6::MULTICAST_IF, libc::IPV6_MULTICAST_IF),
    (ipv6::MULTICAST_HOPS, libc::IPV6_MULTICAST_HOPS),
    (ipv6::MULTICAST_LOOP, libc::IPV6_MULTICAST_LOOP),
    // The BSDs spell these `IPV6_JOIN_GROUP`/`IPV6_LEAVE_GROUP`; same numbers,
    // same payload.
    (ipv6::ADD_MEMBERSHIP, host::IPV6_JOIN_GROUP),
    (ipv6::DROP_MEMBERSHIP, host::IPV6_LEAVE_GROUP),
    (ipv6::V6ONLY, libc::IPV6_V6ONLY),
    (ipv6::RECVTCLASS, libc::IPV6_RECVTCLASS),
    (ipv6::TCLASS, libc::IPV6_TCLASS),
    (ipv6::RECVPKTINFO, libc::IPV6_RECVPKTINFO),
];

/// Darwin's `TCP_*`, paired with the host's.
///
/// `TCP_NOPUSH` (4) is this host's `TCP_CORK`, and the two are not the same
/// promise: Darwin's is advisory - the stack sends when it suits it - and this
/// host's holds a partial segment until the option is cleared or 200ms pass.
/// Mapped anyway, because the failure modes are not comparable. A caller sets
/// `TCP_NOPUSH` around a header-then-body write and clears it after; corking is
/// what it meant, and the worst it costs is the delay it asked to avoid. The
/// refusal it replaces cost the write itself, three layers under a caller that
/// reported the network was broken.
const TCP_OPTIONS: &[(i32, i32)] = &[
    (tcp::NODELAY, libc::TCP_NODELAY),
    (tcp::MAXSEG, libc::TCP_MAXSEG),
    // Darwin's own meaning on the BSDs, so the mapping is exact there; see
    // `host::TCP_NOPUSH`.
    (tcp::NOPUSH, host::TCP_NOPUSH),
    (tcp::KEEPALIVE, host::TCP_KEEPIDLE),
    (tcp::KEEPINTVL, libc::TCP_KEEPINTVL),
    (tcp::KEEPCNT, libc::TCP_KEEPCNT),
];

/// As [`IP_OPTIONAL`].
const TCP_OPTIONAL: &[(i32, Option<i32>)] = &[(tcp::NOTSENT_LOWAT, host::TCP_NOTSENT_LOWAT)];

/// Darwin's `IP_DONTFRAG` / `IPV6_DONTFRAG`: set the Don't Fragment (DF) bit on
/// outgoing packets.
///
/// On Linux, there is no direct `IP_DONTFRAG` socket option; the DF bit is
/// controlled via Path MTU Discovery (`IP_MTU_DISCOVER` / `IPV6_MTU_DISCOVER`).
/// Setting `IP_DONTFRAG` to 1 maps to `IP_PMTUDISC_DO`, and 0 maps to
/// `IP_PMTUDISC_DONT`. On Darwin and FreeBSD, the option is native.
fn is_dontfrag(level: i32, name: i32) -> bool {
    (level == IPPROTO_IP && name == ip::DONTFRAG)
        || (level == IPPROTO_IPV6 && name == ipv6::DONTFRAG)
}

/// This host's number for `IP_DONTFRAG`, which FreeBSD gives a different one.
/// `IPV6_DONTFRAG` is the same everywhere it exists.
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
const HOST_IP_DONTFRAG: i32 = libc::IP_DONTFRAG;
#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "freebsd"
)))]
const HOST_IP_DONTFRAG: i32 = ip::DONTFRAG;

/// # Safety
///
/// `value` is `len` readable bytes, or is null with `len` zero.
unsafe fn set_dontfrag(fd: i32, level: i32, value: *const c_void, len: u32) -> i32 {
    if value.is_null() || (len as usize) < core::mem::size_of::<i32>() {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    // SAFETY: caller guarantees `value` points to at least `len` readable bytes.
    let on = unsafe { value.cast::<i32>().read_unaligned() } != 0;
    #[cfg(any(target_os = "linux", windows))]
    {
        let (host_level, host_opt, host_val) = if level == IPPROTO_IP {
            (
                libc::IPPROTO_IP,
                libc::IP_MTU_DISCOVER,
                if on {
                    libc::IP_PMTUDISC_DO
                } else {
                    libc::IP_PMTUDISC_DONT
                },
            )
        } else {
            (
                libc::IPPROTO_IPV6,
                libc::IPV6_MTU_DISCOVER,
                if on {
                    libc::IPV6_PMTUDISC_DO
                } else {
                    libc::IPV6_PMTUDISC_DONT
                },
            )
        };
        // SAFETY: host_val is a stack-allocated c_int.
        unsafe {
            libc::setsockopt(
                fd,
                host_level,
                host_opt,
                (&raw const host_val).cast(),
                core::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let (host_level, host_opt) = if level == IPPROTO_IP {
            (libc::IPPROTO_IP, HOST_IP_DONTFRAG)
        } else {
            (libc::IPPROTO_IPV6, ipv6::DONTFRAG)
        };
        let host_val: libc::c_int = on as libc::c_int;
        // SAFETY: host_val is a stack-allocated c_int.
        unsafe {
            libc::setsockopt(
                fd,
                host_level,
                host_opt,
                (&raw const host_val).cast(),
                core::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        }
    }
}

/// # Safety
///
/// `value` is `*len` writable bytes and `len` is a writable `socklen_t`.
unsafe fn get_dontfrag(fd: i32, level: i32, value: *mut c_void, len: *mut u32) -> i32 {
    if value.is_null() || len.is_null() {
        crate::errno::set(libc::EFAULT);
        return -1;
    }
    // SAFETY: caller guarantees `len` points to a writable socklen_t.
    if (unsafe { len.read() } as usize) < core::mem::size_of::<i32>() {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        let (host_level, host_opt) = if level == IPPROTO_IP {
            (libc::IPPROTO_IP, libc::IP_MTU_DISCOVER)
        } else {
            (libc::IPPROTO_IPV6, libc::IPV6_MTU_DISCOVER)
        };
        let mut host_val: libc::c_int = 0;
        let mut host_len = core::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: host_val is stack-allocated with its own size in host_len.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                host_level,
                host_opt,
                (&raw mut host_val).cast(),
                &mut host_len,
            )
        };
        if rc == 0 {
            let on: i32 = match host_val {
                libc::IP_PMTUDISC_DO | libc::IP_PMTUDISC_PROBE => 1,
                _ => 0,
            };
            // SAFETY: `value` has room for an i32, verified above.
            unsafe {
                value.cast::<i32>().write_unaligned(on);
                len.write(core::mem::size_of::<i32>() as u32);
            }
        }
        rc
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let (host_level, host_opt) = if level == IPPROTO_IP {
            (libc::IPPROTO_IP, HOST_IP_DONTFRAG)
        } else {
            (libc::IPPROTO_IPV6, ipv6::DONTFRAG)
        };
        let mut host_val: libc::c_int = 0;
        let mut host_len = core::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: host_val is stack-allocated with its own size in host_len.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                host_level,
                host_opt,
                (&raw mut host_val).cast(),
                &mut host_len,
            )
        };
        if rc == 0 {
            let on: i32 = if host_val != 0 { 1 } else { 0 };
            // SAFETY: `value` has room for an i32, verified above.
            unsafe {
                value.cast::<i32>().write_unaligned(on);
                len.write(core::mem::size_of::<i32>() as u32);
            }
        }
        rc
    }
}

/// Darwin's `SO_NREAD` and `SO_NWRITE`: how much is waiting to be read, and how
/// much this side has written that the peer has not acknowledged.
///
/// Both are read-only options on Darwin and neither is an option at all here -
/// this host asks the same two questions with `FIONREAD` and `TIOCOUTQ`. A
/// `setsockopt` on either is `ENOPROTOOPT`, which is what Darwin answers too.
/// # Safety
///
/// `value` is `*len` writable bytes and `len` is a writable `socklen_t`.
unsafe fn queued_bytes(fd: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32 {
    if value.is_null() || len.is_null() {
        crate::errno::set(libc::EFAULT);
        return -1;
    }
    // SAFETY: the caller's length slot.
    if (unsafe { len.read() } as usize) < core::mem::size_of::<i32>() {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    let request = match (name, host::QUEUED_WRITE_IOCTL) {
        (so::NREAD, _) => libc::FIONREAD as libc::c_ulong,
        (_, Some(request)) => request,
        // The host has `SO_NWRITE` as an option of its own, in Darwin's number.
        // SAFETY: the caller's buffer and length slot, checked above.
        (_, None) => {
            return unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, so::NWRITE, value, len) };
        }
    };
    let mut bytes: i32 = 0;
    // SAFETY: both requests write one `int` through the pointer they are given.
    if unsafe { libc::ioctl(fd, request as _, &raw mut bytes) } < 0 {
        return -1;
    }
    // SAFETY: at least an `int` of the caller's, just checked.
    unsafe {
        value.cast::<i32>().write_unaligned(bytes);
        len.write(core::mem::size_of::<i32>() as u32);
    }
    0
}

// Aliases must share even the first change made after dup.
#[cfg(any(target_os = "linux", windows))]
mod aliases {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, RwLock};

    #[derive(Default)]
    pub(super) struct Options {
        suppressed: AtomicBool,
        pub interface: Mutex<Option<super::interface::Wanted>>,
    }

    static SOCKETS: RwLock<BTreeMap<i32, Arc<Options>>> = RwLock::new(BTreeMap::new());
    // Avoid taking a lock on every write when no socket needs suppression.
    static SUPPRESSED: AtomicUsize = AtomicUsize::new(0);

    impl Options {
        pub fn suppress(&self, on: bool) {
            // Count new users before publishing the flag to concurrent setters.
            if on {
                SUPPRESSED.fetch_add(1, Ordering::Relaxed);
            }
            if self.suppressed.swap(on, Ordering::AcqRel) {
                SUPPRESSED.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }

    impl Drop for Options {
        fn drop(&mut self) {
            self.suppress(false);
        }
    }

    pub(super) fn options(fd: i32) -> Arc<Options> {
        let mut guard = SOCKETS.write().unwrap_or_else(|e| e.into_inner());
        guard.entry(fd).or_default().clone()
    }

    pub(super) fn lookup(fd: i32) -> Option<Arc<Options>> {
        SOCKETS
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&fd)
            .cloned()
    }

    pub(super) fn suppressed(fd: i32) -> bool {
        SUPPRESSED.load(Ordering::Relaxed) != 0
            && lookup(fd).is_some_and(|s| s.suppressed.load(Ordering::Relaxed))
    }

    pub(super) fn is_socket(fd: i32) -> bool {
        let mut kind = 0i32;
        let mut len = size_of::<i32>() as libc::socklen_t;
        unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&raw mut kind).cast(),
                &mut len,
            ) == 0
        }
    }

    pub fn inherit(from: i32, to: i32) {
        if from == to || to < 0 {
            return;
        }
        let _errno = crate::errno::Held::now();
        let mut sockets = SOCKETS.write().unwrap_or_else(|e| e.into_inner());
        if is_socket(to) {
            let shared = sockets.entry(from).or_default().clone();
            sockets.insert(to, shared);
        } else {
            sockets.remove(&to);
        }
    }

    pub fn forget(fd: i32) {
        SOCKETS
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fd);
    }
}

#[cfg(any(target_os = "linux", windows))]
pub use aliases::{forget, inherit};

#[cfg(not(any(target_os = "linux", windows)))]
pub fn inherit(_: i32, _: i32) {}
#[cfg(not(any(target_os = "linux", windows)))]
pub fn forget(_: i32) {}

// BSD kernels apply the socket option to write and writev themselves.
pub(super) fn needs_nosignal(fd: i32) -> bool {
    #[cfg(any(target_os = "linux", windows))]
    if aliases::suppressed(fd) {
        let _errno = errno::Held::now();
        if aliases::is_socket(fd) {
            return true;
        }
        forget(fd);
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = fd;
    false
}

pub fn suppresses_sigpipe(fd: i32) -> bool {
    let _errno = errno::Held::now();
    let mut value = 0i32;
    let mut len = size_of::<i32>() as u32;
    unsafe {
        getsockopt(
            fd,
            SOL_SOCKET,
            so::NOSIGPIPE,
            (&raw mut value).cast(),
            &mut len,
        ) == 0
            && value != 0
    }
}

/// Darwin's `IP_PKTINFO`, `IP_RECVIF` and `IP_RECVDSTADDR` on a host that has
/// only the first.
///
/// Each asks the kernel to describe how a datagram arrived: as a `struct
/// in_pktinfo`, as the interface's `sockaddr_dl`, or as the header's
/// destination address. Linux's `IP_PKTINFO` answers all three, so it is on
/// while any is, and each socket records which the guest asked for so that
/// [`super::control`] gives it exactly those.
#[cfg(any(target_os = "linux", windows))]
pub mod interface {
    use super::{IPPROTO_IP, aliases, ip};
    use std::ffi::c_void;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Wanted {
        pub pktinfo: bool,
        pub recvif: bool,
        pub dstaddr: bool,
    }

    /// A socket the guest set neither on, but whose host option is on - one
    /// it inherited, or a test's - is answered as `IP_PKTINFO` alone, which is
    /// what the host's own message is.
    const UNRECORDED: Wanted = Wanted {
        pktinfo: true,
        recvif: false,
        dstaddr: false,
    };

    fn recorded(fd: i32) -> Option<Wanted> {
        let socket = aliases::lookup(fd)?;
        *socket.interface.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_one(level: i32, name: i32) -> bool {
        level == IPPROTO_IP && matches!(name, ip::PKTINFO | ip::RECVIF | ip::RECVDSTADDR)
    }

    pub fn wanted(fd: i32) -> Wanted {
        recorded(fd).unwrap_or(UNRECORDED)
    }

    /// # Safety
    ///
    /// `value` is `len` readable bytes, or is null with `len` zero.
    pub unsafe fn set(fd: i32, name: i32, value: *const c_void, len: u32) -> i32 {
        if value.is_null() || (len as usize) < core::mem::size_of::<i32>() {
            crate::errno::set(libc::EINVAL);
            return -1;
        }
        // SAFETY: at least an `int` of the caller's, just checked.
        let on = unsafe { value.cast::<i32>().read_unaligned() } != 0;
        if !aliases::is_socket(fd) {
            return -1;
        }
        let socket = aliases::options(fd);
        let mut saved = socket.interface.lock().unwrap_or_else(|e| e.into_inner());
        let mut now = saved.unwrap_or(Wanted {
            pktinfo: false,
            recvif: false,
            dstaddr: false,
        });
        match name {
            ip::RECVIF => now.recvif = on,
            ip::RECVDSTADDR => now.dstaddr = on,
            _ => now.pktinfo = on,
        }
        let host = (now.pktinfo || now.recvif || now.dstaddr) as i32;
        // SAFETY: an `int` this function owns, with its own size.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_PKTINFO,
                (&raw const host).cast(),
                core::mem::size_of::<i32>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            *saved = Some(now);
        }
        rc
    }

    /// # Safety
    ///
    /// `value` is `*len` writable bytes and `len` is a writable `socklen_t`.
    pub unsafe fn get(fd: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32 {
        if value.is_null() || len.is_null() {
            crate::errno::set(libc::EFAULT);
            return -1;
        }
        // SAFETY: the caller's length slot.
        if (unsafe { len.read() } as usize) < core::mem::size_of::<i32>() {
            crate::errno::set(libc::EINVAL);
            return -1;
        }
        if !aliases::is_socket(fd) {
            return -1;
        }
        let held = recorded(fd);
        let on = match (held, name) {
            (Some(w), ip::RECVIF) => w.recvif,
            (Some(w), ip::RECVDSTADDR) => w.dstaddr,
            (Some(w), _) => w.pktinfo,
            // Nothing recorded: the host's own option is the answer, and
            // only `IP_PKTINFO` has one.
            (None, ip::RECVIF | ip::RECVDSTADDR) => false,
            (None, _) => {
                let mut host = 0i32;
                let mut host_len = core::mem::size_of::<i32>() as libc::socklen_t;
                // SAFETY: an `int` this function owns, with its own size.
                let rc = unsafe {
                    libc::getsockopt(
                        fd,
                        libc::IPPROTO_IP,
                        libc::IP_PKTINFO,
                        (&raw mut host).cast(),
                        &mut host_len,
                    )
                };
                if rc < 0 {
                    return -1;
                }
                host != 0
            }
        };
        // SAFETY: at least an `int` of the caller's, just checked.
        unsafe {
            value.cast::<i32>().write_unaligned(on as i32);
            len.write(core::mem::size_of::<i32>() as u32);
        }
        0
    }
}

/// # Safety
///
/// `value` is `len` readable bytes, or is null with `len` zero.
#[cfg(any(target_os = "linux", windows))]
unsafe fn set_nosigpipe(fd: i32, value: *const c_void, len: u32) -> i32 {
    if value.is_null() || (len as usize) < core::mem::size_of::<i32>() {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    // SAFETY: at least an `int` of the caller's, just checked.
    let wanted = unsafe { value.cast::<i32>().read_unaligned() } != 0;
    if !aliases::is_socket(fd) {
        return -1;
    }
    aliases::options(fd).suppress(wanted);
    0
}

/// # Safety
///
/// `value` is `*len` writable bytes and `len` is a writable `socklen_t`.
#[cfg(any(target_os = "linux", windows))]
unsafe fn get_nosigpipe(fd: i32, value: *mut c_void, len: *mut u32) -> i32 {
    if value.is_null() || len.is_null() {
        crate::errno::set(libc::EFAULT);
        return -1;
    }
    // SAFETY: the caller's length slot.
    if (unsafe { len.read() } as usize) < core::mem::size_of::<i32>() {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    // SAFETY: at least an `int` of the caller's, just checked.
    if !aliases::is_socket(fd) {
        return -1;
    }
    unsafe {
        value
            .cast::<i32>()
            .write_unaligned(aliases::suppressed(fd) as i32);
        len.write(core::mem::size_of::<i32>() as u32);
    }
    0
}

/// `(level, name)` in the host's numbering, or `None` for a pair this module has
/// not been taught.
///
/// A `None` is named on stderr, once per pair. `ENOPROTOOPT` on its own is a
/// refusal the caller reports as a network failure three layers away - it looks
/// like the peer, not like a gap in this table - and the pair is the only thing
/// that says which entry to add.
fn option_to_host(level: i32, name: i32) -> Option<(i32, i32)> {
    let translated = || {
        let (host_level, table) = match level {
            SOL_SOCKET => (libc::SOL_SOCKET, SOCKET_OPTIONS),
            IPPROTO_IP => (IPPROTO_IP, IP_OPTIONS),
            IPPROTO_IPV6 => (IPPROTO_IPV6, IPV6_OPTIONS),
            IPPROTO_TCP => (IPPROTO_TCP, TCP_OPTIONS),
            _ => return None,
        };
        let optional = match level {
            IPPROTO_IP => IP_OPTIONAL,
            IPPROTO_IPV6 => IPV6_OPTIONAL,
            IPPROTO_TCP => TCP_OPTIONAL,
            _ => &[],
        };
        let host_name = table
            .iter()
            .find(|(theirs, _)| *theirs == name)
            .map(|entry| entry.1)
            .or_else(|| optional.iter().find(|(theirs, _)| *theirs == name)?.1)?;
        Some((host_level, host_name))
    };
    let found = translated();
    if found.is_none() {
        say_unknown_option(level, name);
    }
    found
}

/// Name a refused `(level, name)` pair, once for each distinct one.
fn say_unknown_option(level: i32, name: i32) {
    use std::sync::Mutex;
    static SAID: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&(level, name)) {
        return;
    }
    said.push((level, name));
    eprintln!(
        "rosemary: socket option level {level:#x} name {name:#x} is not in \
         darwin::net::sockopt's tables - refused with ENOPROTOOPT"
    );
}

/// Whether an option's *value* is a `struct timeval`, whose two platforms differ
/// in the width of `tv_usec`.
///
/// Darwin's `suseconds_t` is a 32-bit `int` followed by four bytes of padding;
/// this host's is a 64-bit `long`. The bytes are the same length and not the
/// same value: a guest asking for a 500 ms timeout is asking here for one of
/// 500000 seconds plus whatever the padding held.
fn is_timeval(level: i32, name: i32) -> bool {
    level == SOL_SOCKET && matches!(name, so::SNDTIMEO | so::RCVTIMEO)
}

/// A guest's `struct timeval` as this host's.
///
/// # Safety
///
/// `value` is at least sixteen readable bytes.
pub(crate) unsafe fn timeval_to_host(value: *const c_void) -> libc::timeval {
    // SAFETY: the caller's guarantee; `Timeval::read` performs an unaligned
    // read of the shared Darwin guest representation.
    unsafe { crate::clock::Timeval::read(value.cast()).host() }
}

/// `int setsockopt(int, int, int, const void *, socklen_t)`
///
/// # Safety
///
/// `value` is `len` readable bytes, or is null with `len` zero.
pub(crate) unsafe extern "C" fn setsockopt(
    fd: i32,
    level: i32,
    name: i32,
    value: *const c_void,
    len: u32,
) -> i32 {
    #[cfg(any(target_os = "linux", windows))]
    if level == SOL_SOCKET && name == so::NOSIGPIPE {
        // SAFETY: the caller's buffer, with the length they gave for it.
        return unsafe { set_nosigpipe(fd, value, len) };
    }
    if is_dontfrag(level, name) {
        // SAFETY: the caller's buffer, with the length they gave for it.
        return unsafe { set_dontfrag(fd, level, value, len) };
    }
    if level == SOL_SOCKET && matches!(name, so::NREAD | so::NWRITE) {
        crate::errno::set(libc::ENOPROTOOPT);
        return -1;
    }
    #[cfg(any(target_os = "linux", windows))]
    if interface::is_one(level, name) {
        // SAFETY: the caller's buffer, with the length they gave for it.
        return unsafe { interface::set(fd, name, value, len) };
    }
    #[cfg(not(target_os = "macos"))]
    if level == SOL_SOCKET && name == so::LINGER {
        if value.is_null() || (len as usize) < size_of::<libc::linger>() {
            errno::set(libc::EINVAL);
            return -1;
        }
        let mut linger = unsafe { value.cast::<libc::linger>().read_unaligned() };
        // FIXME (ACCURACY): whole-second hosts must round up a fractional timeout.
        if linger.l_linger > 0 {
            linger.l_linger = ((linger.l_linger as u32).div_ceil(TICKS_PER_SECOND)) as i32;
        }
        return unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const linger).cast(),
                size_of::<libc::linger>() as _,
            )
        };
    }
    let Some((level, name)) = option_to_host(level, name) else {
        crate::errno::set(libc::ENOPROTOOPT);
        return -1;
    };
    if level == libc::SOL_SOCKET && (name == libc::SO_SNDTIMEO || name == libc::SO_RCVTIMEO) {
        if value.is_null() || (len as usize) < 16 {
            crate::errno::set(libc::EINVAL);
            return -1;
        }
        // SAFETY: sixteen readable bytes, just checked.
        let host = unsafe { timeval_to_host(value) };
        // SAFETY: a `timeval` this function owns, with its own size.
        return unsafe {
            libc::setsockopt(
                fd,
                level,
                name,
                (&raw const host).cast(),
                core::mem::size_of::<libc::timeval>() as u32,
            )
        };
    }
    // SAFETY: the caller's buffer, with the length they gave for it. Every
    // remaining option's value is an `int` or a `struct` that agrees on both.
    unsafe { libc::setsockopt(fd, level, name, value, len) }
}

/// `SOL_LOCAL`, and the options on it that name the peer of a Unix socket.
const SOL_LOCAL: i32 = 0;
const LOCAL_PEERCRED: i32 = 0x001;
const LOCAL_PEERPID: i32 = 0x002;
const LOCAL_PEEREPID: i32 = 0x003;

/// Darwin's `struct xucred`: version, uid, a count, and the group list, whose
/// first entry is the effective gid.
#[repr(C)]
struct Xucred {
    version: u32,
    uid: u32,
    ngroups: i16,
    /// The two bytes of padding Darwin's layout has here, spelled out so the
    /// struct has none Rust could leave uninitialised.
    _pad: u16,
    groups: [u32; 16],
}

impl Xucred {
    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `repr(C)` of plain integers with no padding (see `_pad`).
        unsafe { core::slice::from_raw_parts((self as *const Xucred).cast(), size_of::<Xucred>()) }
    }
}

/// The `SOL_LOCAL` options, which this host has none of: Linux says the same
/// things through `SO_PEERCRED`, in a different structure.
///
/// # Safety
///
/// `value` is `*len` writable bytes and `len` is a writable `socklen_t`.
unsafe fn local_option(fd: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32 {
    if value.is_null() || len.is_null() {
        crate::errno::set(libc::EFAULT);
        return -1;
    }
    let cred;
    let pid;
    let answer: &[u8] = match name {
        LOCAL_PEERCRED | LOCAL_PEERPID | LOCAL_PEEREPID => {
            let Some(peer) = super::socket::peer_ids(fd) else {
                return -1;
            };
            if name == LOCAL_PEERCRED {
                let mut value = Xucred {
                    version: 0,
                    uid: peer.euid,
                    ngroups: 0,
                    _pad: 0,
                    groups: [0; 16],
                };
                // The effective gid leads, as a Mac's `cr_groups[0]` does.
                let list = std::iter::once(peer.egid)
                    .chain(peer.groups.iter().copied().filter(|g| *g != peer.egid));
                for (slot, gid) in value.groups.iter_mut().zip(list) {
                    *slot = gid;
                    value.ngroups += 1;
                }
                cred = value;
                cred.as_bytes()
            } else {
                let Some(found) = peer.pid else {
                    crate::errno::set(libc::ENOTCONN);
                    return -1;
                };
                pid = found.to_ne_bytes();
                &pid
            }
        }
        _ => {
            say_unknown_option(SOL_LOCAL, name);
            crate::errno::set(libc::ENOPROTOOPT);
            return -1;
        }
    };
    // SAFETY: `len` is the caller's; a short buffer gets a short answer, as
    // `getsockopt` gives.
    unsafe {
        let room = *len as usize;
        core::ptr::copy_nonoverlapping(answer.as_ptr(), value.cast::<u8>(), answer.len().min(room));
        *len = answer.len() as u32;
    }
    0
}

/// Whether `fd` is a Unix-domain socket.
///
/// `SOL_LOCAL` and `IPPROTO_IP` are both level 0; Darwin tells them apart by
/// the socket's domain, so `IP_MULTICAST_IF` on an inet socket is not
/// `SOL_LOCAL`'s option 9.
fn is_local_socket(fd: i32) -> bool {
    // SAFETY: zero is a valid `sockaddr_storage`.
    let mut addr: libc::sockaddr_storage = unsafe { core::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: a `sockaddr_storage` this function owns, with its own size.
    let rc = unsafe { libc::getsockname(fd, (&raw mut addr).cast(), &mut len) };
    rc == 0 && i32::from(addr.ss_family) == libc::AF_UNIX
}

/// `int getsockopt(int, int, int, void *, socklen_t *)`
///
/// # Safety
///
/// `value` is `*len` writable bytes and `len` is a writable `socklen_t`.
unsafe extern "C" fn getsockopt(
    fd: i32,
    level: i32,
    name: i32,
    value: *mut c_void,
    len: *mut u32,
) -> i32 {
    #[cfg(any(target_os = "linux", windows))]
    if level == SOL_SOCKET && name == so::NOSIGPIPE {
        // SAFETY: the caller's buffer and length slot.
        return unsafe { get_nosigpipe(fd, value, len) };
    }
    if is_dontfrag(level, name) {
        // SAFETY: the caller's buffer and length slot.
        return unsafe { get_dontfrag(fd, level, value, len) };
    }
    if level == SOL_SOCKET && matches!(name, so::NREAD | so::NWRITE) {
        // SAFETY: the caller's buffer and length slot.
        return unsafe { queued_bytes(fd, name, value, len) };
    }
    if level == SOL_LOCAL && is_local_socket(fd) {
        // SAFETY: the caller's buffer and length slot.
        return unsafe { local_option(fd, name, value, len) };
    }
    #[cfg(any(target_os = "linux", windows))]
    if interface::is_one(level, name) {
        // SAFETY: the caller's buffer and length slot.
        return unsafe { interface::get(fd, name, value, len) };
    }
    let Some((host_level, host_name)) = option_to_host(level, name) else {
        crate::errno::set(libc::ENOPROTOOPT);
        return -1;
    };
    if is_timeval(level, name) {
        if value.is_null() || len.is_null() {
            crate::errno::set(libc::EFAULT);
            return -1;
        }
        let mut host = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut host_len = core::mem::size_of::<libc::timeval>() as u32;
        // SAFETY: a `timeval` this function owns, with its own length beside it.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                host_level,
                host_name,
                (&raw mut host).cast(),
                &mut host_len,
            )
        };
        if rc == 0 {
            // SAFETY: the caller's buffer, which must be Darwin's sixteen bytes.
            unsafe {
                if (*len as usize) < 16 {
                    crate::errno::set(libc::EINVAL);
                    return -1;
                }
                crate::clock::Timeval::from_host(host).write(value.cast());
                *len = 16;
            }
        }
        return rc;
    }
    // SAFETY: the caller's buffer and length slot.
    #[cfg(not(target_os = "macos"))]
    if level == SOL_SOCKET && name == so::LINGER && !value.is_null() && !len.is_null() {
        let mut linger = libc::linger {
            l_onoff: 0,
            l_linger: 0,
        };
        let mut size = size_of::<libc::linger>() as u32;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                host_level,
                host_name,
                (&raw mut linger).cast(),
                &mut size,
            )
        };
        if rc == 0 {
            linger.l_linger = linger.l_linger.saturating_mul(TICKS_PER_SECOND as i32);
            unsafe {
                *len = (*len).min(size);
                core::ptr::copy_nonoverlapping(
                    (&raw const linger).cast::<u8>(),
                    value.cast(),
                    *len as usize,
                );
            }
        }
        return rc;
    }
    let rc = unsafe { libc::getsockopt(fd, host_level, host_name, value, len) };
    if rc == 0 && is_pending_error(level, name, len) {
        // SAFETY: `len` said the buffer holds at least an `int`, checked above.
        unsafe {
            let host = value.cast::<i32>().read_unaligned();
            value
                .cast::<i32>()
                .write_unaligned(crate::errno::from_host(host));
        }
    }
    rc
}

/// Whether this is `SO_ERROR`, whose *value* is an `errno` in the host's
/// numbering and has to be translated like any other.
///
/// The one option whose payload is not a flag, a size or a structure. Left
/// untranslated it is the `errno` collision in its most misleading form: a guest
/// asking a non-blocking `connect` how it went reads `EINPROGRESS` (115 here) as
/// Darwin's 115, which is nothing, or `ECONNREFUSED` (111) as Darwin's 111,
/// which is nothing either - so a failed connection reports an error the guest
/// has no name for rather than the one that happened.
fn is_pending_error(level: i32, name: i32, len: *const u32) -> bool {
    // SAFETY: `len` is the caller's length slot, already known non-null here.
    level == SOL_SOCKET
        && name == so::ERROR
        && unsafe { *len as usize >= core::mem::size_of::<i32>() }
}

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "setsockopt" => setsockopt,
        "getsockopt" => getsockopt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The level itself collides: Darwin's `SOL_SOCKET` passed through names an
    /// IP protocol here, and this host's names one on Darwin.
    #[test]
    fn a_unix_socket_peer_is_named_by_its_credentials() {
        use libc::os::fd::AsRawFd;
        let (one, _other) = libc::os::net::UnixStream::pair().unwrap();
        // SAFETY: `getuid` has no preconditions.
        let uid = unsafe { libc::getuid() };
        let mut cred = [0u8; size_of::<Xucred>()];
        let mut len = cred.len() as u32;
        // SAFETY: a buffer and its length.
        let rc = unsafe {
            local_option(
                one.as_raw_fd(),
                LOCAL_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut len,
            )
        };
        assert_eq!((rc, len as usize), (0, size_of::<Xucred>()));
        assert_eq!(u32::from_ne_bytes(cred[4..8].try_into().unwrap()), uid);
        assert!(i16::from_ne_bytes(cred[8..10].try_into().unwrap()) >= 1);

        let mut pid = [0u8; 4];
        let mut len = 4;
        // SAFETY: as above.
        let rc = unsafe {
            local_option(
                one.as_raw_fd(),
                LOCAL_PEERPID,
                pid.as_mut_ptr().cast(),
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(i32::from_ne_bytes(pid), std::process::id() as i32);
    }

    #[test]
    fn the_level_is_translated_rather_than_passed_through() {
        #[cfg(any(target_os = "linux", windows))]
        assert_ne!(SOL_SOCKET, libc::SOL_SOCKET);
        assert_eq!(
            option_to_host(SOL_SOCKET, so::REUSEADDR),
            Some((libc::SOL_SOCKET, libc::SO_REUSEADDR))
        );
    }

    /// Darwin's `SO_REUSEADDR` is this host's `SO_ERROR` - a real option, so
    /// passing it through succeeds and reads or writes something else.
    #[test]
    #[cfg(any(target_os = "linux", windows))]
    fn a_boolean_option_is_not_the_option_the_guest_named() {
        assert_eq!(so::REUSEADDR, libc::SO_ERROR);
        assert_eq!(so::KEEPALIVE, libc::SO_RCVBUF, "Darwin's SO_KEEPALIVE");
    }

    #[test]
    fn an_option_this_module_has_not_been_taught_is_refused() {
        assert_eq!(option_to_host(SOL_SOCKET, 0x4242), None);
        assert_eq!(option_to_host(1234, 1), None);
    }

    /// The IPv6 numbering is the one place a table entry aimed at the wrong
    /// real option rather than at nothing: Darwin's 36 is the traffic class and
    /// this host's 36 is not, so a guest setting it once set the hop limit.
    #[test]
    fn the_ipv6_options_are_the_rfc_numbers_and_not_this_hosts() {
        assert_eq!(
            option_to_host(IPPROTO_IPV6, ipv6::TCLASS),
            Some((IPPROTO_IPV6, libc::IPV6_TCLASS))
        );
        assert_eq!(
            option_to_host(IPPROTO_IPV6, ipv6::UNICAST_HOPS),
            Some((IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS))
        );
        #[cfg(any(target_os = "linux", windows))]
        assert_ne!(
            ipv6::UNICAST_HOPS,
            libc::IPV6_UNICAST_HOPS,
            "the collision being avoided"
        );
        // Darwin's `IP_PKTINFO` is 26; 27 there is `IP_RECVTOS`. A host with no
        // counterpart refuses the option.
        assert_eq!(
            option_to_host(IPPROTO_IP, ip::PKTINFO),
            host::IP_PKTINFO.map(|name| (IPPROTO_IP, name))
        );
    }

    /// `TCP_NOPUSH` is corking, which is the closest thing this host has, and
    /// is mapped rather than refused - a refused write is worse than a delayed
    /// one. See [`TCP_OPTIONS`].
    #[test]
    fn tcp_nopush_corks_rather_than_being_refused() {
        assert_eq!(
            option_to_host(IPPROTO_TCP, tcp::NOPUSH),
            Some((IPPROTO_TCP, host::TCP_NOPUSH))
        );
    }

    /// `SO_NREAD` is not a `getsockopt` name on this host, and the question it
    /// asks still has an answer: five bytes written into a socket pair are five
    /// bytes waiting at the other end.
    #[test]
    fn the_bytes_waiting_are_reported_through_an_option_this_host_has_not_got() {
        let mut ends = [0 as std::ffi::c_int; 2];
        // SAFETY: a live array of two `int`.
        let rc =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, ends.as_mut_ptr()) };
        assert_eq!(rc, 0);
        // SAFETY: one end of a socket pair this test owns.
        assert_eq!(
            unsafe { libc::write(ends[1], c"hello".as_ptr().cast(), 5) },
            5
        );

        let mut waiting: i32 = 0;
        let mut len = 4u32;
        // SAFETY: four writable bytes and a live length.
        let rc = unsafe {
            getsockopt(
                ends[0],
                SOL_SOCKET,
                so::NREAD,
                (&raw mut waiting).cast(),
                &mut len,
            )
        };
        assert_eq!((rc, waiting, len), (0, 5, 4));

        // And it is read-only, as it is on Darwin.
        let value = 1i32;
        // SAFETY: four readable bytes, and the length says four.
        let rc =
            unsafe { setsockopt(ends[0], SOL_SOCKET, so::NREAD, (&raw const value).cast(), 4) };
        assert_eq!((rc, crate::errno::get()), (-1, libc::ENOPROTOOPT));
        crate::errno::set(0);

        // SAFETY: two descriptors this test opened and no longer uses.
        unsafe {
            libc::close(ends[0]);
            libc::close(ends[1]);
        }
    }

    /// Through the real stack: `SO_REUSEADDR` set in Darwin's spelling comes
    /// back set, in Darwin's spelling.
    #[test]
    fn a_socket_option_set_in_darwins_numbering_reads_back_set() {
        // SAFETY: a TCP socket of this host's own making.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0);

        let on: i32 = 1;
        // SAFETY: four readable bytes, and the length says four.
        let rc = unsafe { setsockopt(fd, SOL_SOCKET, so::REUSEADDR, (&raw const on).cast(), 4) };
        assert_eq!(rc, 0, "SO_REUSEADDR in Darwin's numbering");

        let mut back: i32 = 0;
        let mut len = 4u32;
        // SAFETY: four writable bytes and a live length.
        let rc = unsafe {
            getsockopt(
                fd,
                SOL_SOCKET,
                so::REUSEADDR,
                (&raw mut back).cast(),
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_ne!(back, 0, "the option the guest set is the one that is on");

        // SAFETY: a descriptor this test opened and no longer uses.
        unsafe { libc::close(fd) };
    }

    /// Level 0 is `IPPROTO_IP` on an inet socket and `SOL_LOCAL` on a Unix
    /// one, so the same name reaches a different option on each.
    #[test]
    fn level_zero_is_chosen_by_the_sockets_domain() {
        use libc::os::fd::AsRawFd;
        // SAFETY: a UDP socket of this host's own making.
        let inet = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        assert!(inet >= 0);
        let mut interface = [0xffu8; 4];
        let mut len = 4u32;
        // SAFETY: four writable bytes and a live length.
        let rc = unsafe {
            getsockopt(
                inet,
                IPPROTO_IP,
                ip::MULTICAST_IF,
                interface.as_mut_ptr().cast(),
                &mut len,
            )
        };
        assert_eq!((rc, len, interface), (0, 4, [0; 4]), "INADDR_ANY");
        // SAFETY: a descriptor this test opened and no longer uses.
        unsafe { libc::close(inet) };

        let (local, _other) = libc::os::net::UnixStream::pair().unwrap();
        let mut pid = 0i32;
        let mut len = 4u32;
        // SAFETY: four writable bytes and a live length.
        let rc = unsafe {
            getsockopt(
                local.as_raw_fd(),
                SOL_LOCAL,
                LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut len,
            )
        };
        assert_eq!((rc, pid), (0, std::process::id() as i32));
    }

    /// The timeout's `tv_usec` is thirty-two bits wide on Darwin and sixty-four
    /// here, so the value has to be rebuilt rather than handed along.
    #[test]
    fn a_timeout_survives_the_narrower_microseconds_field() {
        // SAFETY: a UDP socket of this host's own making.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        assert!(fd >= 0);

        // Darwin's sixteen bytes: eight of seconds, four of microseconds, four
        // of padding left deliberately non-zero.
        let mut guest = [0u8; 16];
        guest[0..8].copy_from_slice(&2i64.to_le_bytes());
        guest[8..12].copy_from_slice(&500_000i32.to_le_bytes());
        guest[12..16].copy_from_slice(&(-1i32).to_le_bytes());

        // SAFETY: sixteen readable bytes, and the length says sixteen.
        let rc = unsafe { setsockopt(fd, SOL_SOCKET, so::RCVTIMEO, guest.as_ptr().cast(), 16) };
        assert_eq!(rc, 0, "SO_RCVTIMEO in Darwin's numbering and shape");

        let mut back = [0u8; 16];
        let mut len = 16u32;
        // SAFETY: sixteen writable bytes and a live length.
        let rc = unsafe {
            getsockopt(
                fd,
                SOL_SOCKET,
                so::RCVTIMEO,
                back.as_mut_ptr().cast(),
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(i64::from_le_bytes(back[0..8].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(back[8..12].try_into().unwrap()), 500_000);

        // SAFETY: a descriptor this test opened and no longer uses.
        unsafe { libc::close(fd) };
    }

    /// `SO_NOSIGPIPE` is honoured per send rather than refused, and a
    /// descriptor number reused by a new socket does not inherit it.
    #[test]
    fn nosigpipe_is_recorded_read_back_and_forgotten_when_the_number_is_reused() {
        // SAFETY: a plain socket call with constant arguments.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0);

        let on = 1i32;
        // SAFETY: one readable `int`, and the length says four.
        let rc = unsafe { setsockopt(fd, SOL_SOCKET, so::NOSIGPIPE, (&raw const on).cast(), 4) };
        assert_eq!(rc, 0, "refusing this aborts Crashpad before it starts");
        assert!(suppresses_sigpipe(fd));

        let mut back = 0i32;
        let mut len = 4u32;
        // SAFETY: one writable `int` and a live length.
        let rc = unsafe {
            getsockopt(
                fd,
                SOL_SOCKET,
                so::NOSIGPIPE,
                (&raw mut back).cast(),
                &mut len,
            )
        };
        assert_eq!((rc, back, len), (0, 1, 4));

        unsafe { crate::net::descriptor::close(fd) };
        assert!(!suppresses_sigpipe(fd));
    }

    /// `IP_DONTFRAG` sets the DF bit on IPv4 sockets (translated to PMTUD on Linux)
    /// and reads back in Darwin's 0/1 boolean representation.
    #[test]
    fn ip_dontfrag_sets_and_reads_back() {
        // SAFETY: a UDP socket of this host's own making.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        assert!(fd >= 0);

        let on = 1i32;
        // SAFETY: four readable bytes, and the length says four.
        let rc = unsafe { setsockopt(fd, IPPROTO_IP, ip::DONTFRAG, (&raw const on).cast(), 4) };
        assert_eq!(rc, 0, "IP_DONTFRAG must succeed");

        let mut back = 0i32;
        let mut len = 4u32;
        // SAFETY: four writable bytes and a live length.
        let rc = unsafe {
            getsockopt(
                fd,
                IPPROTO_IP,
                ip::DONTFRAG,
                (&raw mut back).cast(),
                &mut len,
            )
        };
        assert_eq!((rc, back, len), (0, 1, 4));

        let off = 0i32;
        // SAFETY: four readable bytes, and the length says four.
        let rc = unsafe { setsockopt(fd, IPPROTO_IP, ip::DONTFRAG, (&raw const off).cast(), 4) };
        assert_eq!(rc, 0);

        let rc = unsafe {
            getsockopt(
                fd,
                IPPROTO_IP,
                ip::DONTFRAG,
                (&raw mut back).cast(),
                &mut len,
            )
        };
        assert_eq!((rc, back, len), (0, 0, 4));

        // SAFETY: a descriptor this test opened and no longer uses.
        unsafe { libc::close(fd) };
    }

    /// `IPV6_DONTFRAG` sets the DF bit on IPv6 sockets.
    #[test]
    fn ipv6_dontfrag_sets_and_reads_back() {
        // SAFETY: an IPv6 UDP socket of this host's own making.
        let fd = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            // Host environment might not have IPv6 enabled.
            return;
        }

        let on = 1i32;
        // SAFETY: four readable bytes, and the length says four.
        let rc = unsafe { setsockopt(fd, IPPROTO_IPV6, ipv6::DONTFRAG, (&raw const on).cast(), 4) };
        assert_eq!(rc, 0, "IPV6_DONTFRAG must succeed");

        let mut back = 0i32;
        let mut len = 4u32;
        // SAFETY: four writable bytes and a live length.
        let rc = unsafe {
            getsockopt(
                fd,
                IPPROTO_IPV6,
                ipv6::DONTFRAG,
                (&raw mut back).cast(),
                &mut len,
            )
        };
        assert_eq!((rc, back, len), (0, 1, 4));

        // SAFETY: a descriptor this test opened and no longer uses.
        unsafe { libc::close(fd) };
    }

    #[test]
    fn invalid_descriptors_refuse_nosigpipe() {
        use libc::os::fd::AsRawFd;
        let file = std::fs::File::open("/dev/null").unwrap();
        for (fd, error) in [(-1, libc::EBADF), (file.as_raw_fd(), libc::ENOTSOCK)] {
            let mut value = 1i32;
            let mut len = 4;
            unsafe {
                assert_eq!(
                    setsockopt(fd, SOL_SOCKET, so::NOSIGPIPE, (&raw const value).cast(), 4),
                    -1
                );
                assert_eq!(errno::get(), error);
                assert_eq!(
                    getsockopt(
                        fd,
                        SOL_SOCKET,
                        so::NOSIGPIPE,
                        (&raw mut value).cast(),
                        &mut len
                    ),
                    -1
                );
                assert_eq!(errno::get(), error);
            }
        }
    }

    #[test]
    #[cfg_attr(windows, ignore = "a local socket keeps no linger time")]
    fn linger_ticks_and_seconds_share_a_timeout() {
        use libc::os::fd::AsRawFd;
        let (socket, _peer) = libc::os::net::UnixStream::pair().unwrap();
        let fd = socket.as_raw_fd();
        for (set, get, from, to) in [
            (so::LINGER_SEC, so::LINGER, 3, 300),
            (so::LINGER, so::LINGER_SEC, 200, 2),
        ] {
            let mut value = libc::linger {
                l_onoff: 1,
                l_linger: from,
            };
            let mut len = size_of_val(&value) as u32;
            unsafe {
                assert_eq!(
                    setsockopt(fd, SOL_SOCKET, set, (&raw const value).cast(), len),
                    0
                );
                assert_eq!(
                    getsockopt(fd, SOL_SOCKET, get, (&raw mut value).cast(), &mut len),
                    0
                );
            }
            assert_eq!(value.l_linger, to);
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    #[cfg_attr(windows, ignore = "no IP control messages")]
    fn duplicated_sockets_share_packet_options_after_duplication() {
        use libc::os::fd::AsRawFd;
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = libc::os::fd::OwnedFd::from(socket);
        let fd = socket.as_raw_fd();
        let copy = unsafe { crate::net::descriptor::dup(fd) };
        assert!(copy >= 0);
        let on = 1i32;
        for (target, option) in [(fd, ip::RECVIF), (copy, ip::RECVDSTADDR)] {
            assert_eq!(
                unsafe { setsockopt(target, IPPROTO_IP, option, (&raw const on).cast(), 4) },
                0
            );
        }
        let wanted = interface::wanted(fd);
        assert!(wanted.recvif && wanted.dstaddr && !wanted.pktinfo);
        assert_eq!(interface::wanted(copy), wanted);
        unsafe { crate::net::descriptor::close(copy) };
        assert_eq!(interface::wanted(fd), wanted);
        forget(fd);
    }
}
