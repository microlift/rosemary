//! Sockets: the calls, and the Internet's over Winsock.
//!
//! A Winsock socket never blocks here: its events are bound to a handle, which has that
//! effect, and a call that should wait does so in [`super::poll`].

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Networking::WinSock as ws;

use super::errno::{Res, count, from_winsock, last_socket, returning, status};
use super::fd::{Changes, Description, Object, get};
use super::lock::Mutex;
use super::poll::{Watchers, block_on};
use super::*;

pub const SOCK_SEQPACKET: c_int = 5;
pub const SO_DOMAIN: c_int = 39;
pub const SO_PROTOCOL: c_int = 38;
pub const SHUT_RD: c_int = 0;
pub const IPPROTO_TCP: c_int = 6;

/// What one receive brings.
#[derive(Default)]
pub(crate) struct Received {
    pub len: usize,
    /// The sender's address, for a datagram.
    pub from: Vec<u8>,
    pub descriptors: Vec<Arc<Description>>,
    /// `MSG_*` flags for `recvmsg` to return.
    pub flags: c_int,
}

/// What the socket calls ask of a socket. Addresses are Linux's `sockaddr`s as bytes.
pub(crate) trait Endpoint: Object {
    fn bind(&self, address: &[u8]) -> Res<()>;
    fn connect(&self, address: &[u8], nonblocking: bool) -> Res<()>;
    fn listen(&self, backlog: c_int) -> Res<()>;
    /// A new connection and its peer's address.
    fn accept(&self, nonblocking: bool) -> Res<(Box<dyn Object>, Vec<u8>)>;
    fn send(
        &self,
        data: &[u8],
        to: Option<&[u8]>,
        descriptors: Vec<Arc<Description>>,
        flags: c_int,
        nonblocking: bool,
    ) -> Res<usize>;
    fn receive(&self, out: &mut [u8], flags: c_int, nonblocking: bool) -> Res<Received>;
    fn shutdown(&self, how: c_int) -> Res<()>;
    fn name(&self) -> Res<Vec<u8>>;
    fn peer(&self) -> Res<Vec<u8>>;
    fn option(&self, level: c_int, name: c_int) -> Res<Vec<u8>>;
    fn set_option(&self, level: c_int, name: c_int, value: &[u8]) -> Res<()>;
}

/// Bytes of a value that is only integers.
pub(crate) fn raw<T: Copy>(value: &T) -> Vec<u8> {
    // SAFETY: the value's own bytes, of a layout without padding.
    unsafe { std::slice::from_raw_parts((&raw const *value).cast::<u8>(), size_of::<T>()) }.to_vec()
}

/// A `T` from the front of an option's value.
pub(crate) fn from_raw<T: Copy>(value: &[u8]) -> Res<T> {
    match value.len() >= size_of::<T>() {
        // SAFETY: enough bytes, for a type that is only integers.
        true => Ok(unsafe { value.as_ptr().cast::<T>().read_unaligned() }),
        false => Err(EINVAL),
    }
}

pub(crate) fn family_of(address: &[u8]) -> Res<c_int> {
    from_raw::<sa_family_t>(address).map(c_int::from)
}

/// The number of an address family differs for IPv6 alone.
pub(crate) fn family_to_windows(family: c_int) -> Res<i32> {
    match family {
        AF_UNSPEC => Ok(i32::from(ws::AF_UNSPEC)),
        AF_INET => Ok(i32::from(ws::AF_INET)),
        AF_INET6 => Ok(i32::from(ws::AF_INET6)),
        _ => Err(EAFNOSUPPORT),
    }
}

fn family_from_windows(family: u16) -> c_int {
    match family {
        ws::AF_INET => AF_INET,
        ws::AF_INET6 => AF_INET6,
        _ => AF_UNSPEC,
    }
}

fn with_family(address: &[u8], family: u16) -> Vec<u8> {
    let mut address = address.to_vec();
    if let Some(slot) = address.first_chunk_mut::<2>() {
        *slot = family.to_ne_bytes();
    }
    address
}

pub(crate) fn to_windows(address: &[u8]) -> Res<Vec<u8>> {
    let family = family_of(address)?;
    let len = match family {
        AF_INET => size_of::<sockaddr_in>(),
        AF_INET6 => size_of::<sockaddr_in6>(),
        _ => return Err(EAFNOSUPPORT),
    };
    if address.len() < len {
        return Err(EINVAL);
    }
    Ok(with_family(
        &address[..len],
        family_to_windows(family)? as u16,
    ))
}

/// An address Winsock gave, as Linux has it.
///
/// # Safety
/// `address` must be null or `len` readable bytes.
pub(crate) unsafe fn from_windows(address: *const ws::SOCKADDR, len: usize) -> Vec<u8> {
    if address.is_null() || len < size_of::<sa_family_t>() {
        return Vec::new();
    }
    // SAFETY: the caller's promise.
    let bytes = unsafe { std::slice::from_raw_parts(address.cast::<u8>(), len) };
    let family = u16::from_ne_bytes([bytes[0], bytes[1]]);
    with_family(bytes, family_from_windows(family) as u16)
}

pub(crate) fn start() {
    static STARTED: Once = Once::new();
    /// Winsock 2.2.
    const VERSION: u16 = 0x0202;
    STARTED.call_once(|| {
        let mut data = ws::WSADATA::default();
        // SAFETY: a writable structure.
        unsafe { ws::WSAStartup(VERSION, &mut data) };
    });
}

const EVENTS: i32 =
    (ws::FD_READ | ws::FD_WRITE | ws::FD_OOB | ws::FD_ACCEPT | ws::FD_CONNECT | ws::FD_CLOSE)
        as i32;

pub(crate) struct Socket {
    socket: ws::SOCKET,
    event: ws::WSAEVENT,
    watchers: Arc<Watchers>,
    family: c_int,
    kind: c_int,
    protocol: c_int,
    listening: AtomicBool,
    /// A stream that has neither connected nor started to, or been refused.
    idle: AtomicBool,
    /// `SO_RCVTIMEO` and `SO_SNDTIMEO` in microseconds; zero is forever.
    timeouts: [AtomicI64; 2],
    /// `SO_REUSEADDR` and `SO_REUSEPORT`, as set.
    reuse: [AtomicU32; 2],
    /// An error `connect` left, for `SO_ERROR`.
    error: Mutex<c_int>,
}

// SAFETY: Winsock's handles may be used from any thread.
unsafe impl Send for Socket {}
unsafe impl Sync for Socket {}

impl Drop for Socket {
    fn drop(&mut self) {
        // SAFETY: this socket's own handles, closed once.
        unsafe {
            ws::closesocket(self.socket);
            ws::WSACloseEvent(self.event);
        }
    }
}

/// Winsock's `-1` as an error.
fn check(result: i32) -> Res<i32> {
    match result {
        ws::SOCKET_ERROR => Err(last_socket()),
        result => Ok(result),
    }
}

impl Socket {
    pub fn new(family: c_int, kind: c_int, protocol: c_int) -> Res<Self> {
        start();
        let windows = family_to_windows(family)?;
        // SAFETY: only integers.
        let socket = unsafe {
            ws::WSASocketW(
                windows,
                kind,
                protocol,
                std::ptr::null(),
                0,
                ws::WSA_FLAG_OVERLAPPED | ws::WSA_FLAG_NO_HANDLE_INHERIT,
            )
        };
        if socket == ws::INVALID_SOCKET {
            return Err(last_socket());
        }
        let made = Self::adopt(socket, family, kind, protocol)?;
        if family == AF_INET6 {
            // Linux's default is to take IPv4 as well.
            let _ = made.set_int(ws::IPPROTO_IPV6, ws::IPV6_V6ONLY, 0);
        }
        Ok(made)
    }

    /// Takes a socket that is already open.
    pub fn adopt(socket: ws::SOCKET, family: c_int, kind: c_int, protocol: c_int) -> Res<Self> {
        // SAFETY: a live socket and the event made here.
        unsafe {
            let event = ws::WSACreateEvent();
            if ws::WSAEventSelect(socket, event, EVENTS) != 0 {
                let error = last_socket();
                ws::WSACloseEvent(event);
                ws::closesocket(socket);
                return Err(error);
            }
            Ok(Socket {
                socket,
                event,
                watchers: Arc::default(),
                family,
                kind,
                protocol,
                listening: AtomicBool::new(false),
                idle: AtomicBool::new(kind == SOCK_STREAM),
                timeouts: Default::default(),
                reuse: Default::default(),
                error: Mutex::new(0),
            })
        }
    }

    /// Takes one another process left open in this.
    pub fn inherited(handle: HANDLE) -> Option<Self> {
        start();
        let socket = handle as ws::SOCKET;
        let mut info = ws::WSAPROTOCOL_INFOW::default();
        let mut len = size_of_val(&info) as i32;
        // SAFETY: a writable structure with its size; what is no socket fails.
        let found = unsafe {
            ws::getsockopt(
                socket,
                ws::SOL_SOCKET,
                ws::SO_PROTOCOL_INFOW,
                (&raw mut info).cast(),
                &mut len,
            )
        };
        if found != 0 {
            return None;
        }
        let family = family_from_windows(info.iAddressFamily as u16);
        let adopted = Self::adopt(socket, family, info.iSocketType, info.iProtocol).ok()?;
        let listening = adopted.get_int(ws::SOL_SOCKET, ws::SO_ACCEPTCONN) == Ok(1);
        let idle = adopted.kind == SOCK_STREAM && !listening && adopted.peer().is_err();
        adopted.listening.store(listening, Ordering::Relaxed);
        adopted.idle.store(idle, Ordering::Relaxed);
        Some(adopted)
    }

    fn get_int(&self, level: i32, name: i32) -> Res<c_int> {
        let mut value = 0;
        let mut len = size_of_val(&value) as i32;
        // SAFETY: a writable value with its size.
        check(unsafe {
            ws::getsockopt(self.socket, level, name, (&raw mut value).cast(), &mut len)
        })?;
        // Some of Winsock's answers are one byte.
        Ok(match len {
            1 => value & 0xff,
            _ => value,
        })
    }

    fn set_int(&self, level: i32, name: i32, value: c_int) -> Res<()> {
        // SAFETY: a value with its size.
        check(unsafe {
            ws::setsockopt(
                self.socket,
                level,
                name,
                (&raw const value).cast(),
                size_of_val(&value) as i32,
            )
        })
        .map(drop)
    }

    fn poll_now(&self) -> c_short {
        let mut poll = ws::WSAPOLLFD {
            fd: self.socket,
            events: ws::POLLRDNORM | ws::POLLWRNORM | ws::POLLRDBAND,
            revents: 0,
        };
        // SAFETY: one entry, and no wait.
        unsafe { ws::WSAPoll(&mut poll, 1, 0) };
        poll.revents
    }

    fn timeout(&self, which: usize) -> Option<Instant> {
        match self.timeouts[which].load(Ordering::Relaxed) {
            0 => None,
            micros => Some(Instant::now() + Duration::from_micros(micros as u64)),
        }
    }

    /// Runs a call that fails with `EAGAIN` rather than wait, and waits here if it
    /// should.
    fn retrying<R>(
        &self,
        events: c_short,
        nonblocking: bool,
        deadline: Option<Instant>,
        mut call: impl FnMut() -> Res<R>,
    ) -> Res<R> {
        loop {
            match call() {
                Err(EAGAIN) if !nonblocking => block_on(self, events, deadline)?,
                result => return result,
            }
        }
    }

    fn address(
        &self,
        call: unsafe extern "system" fn(ws::SOCKET, *mut ws::SOCKADDR, *mut i32) -> i32,
    ) -> Res<Vec<u8>> {
        let mut address = ws::SOCKADDR_STORAGE::default();
        let mut len = size_of_val(&address) as i32;
        // SAFETY: a writable address with its size, which the call replaces.
        unsafe {
            check(call(self.socket, (&raw mut address).cast(), &mut len))?;
            Ok(from_windows((&raw const address).cast(), len as usize))
        }
    }

    /// The address of a socket nothing has bound: Winsock has none, and Linux zeros.
    fn unbound(&self) -> Vec<u8> {
        let len = match self.family {
            AF_INET6 => size_of::<sockaddr_in6>(),
            _ => size_of::<sockaddr_in>(),
        };
        with_family(&vec![0; len], self.family as u16)
    }

    /// The error of a connection attempt that has ended, given once.
    fn take_error(&self) -> c_int {
        let mut kept = self.error.lock();
        match std::mem::take(&mut *kept) {
            0 => match self.get_int(ws::SOL_SOCKET, ws::SO_ERROR) {
                Ok(0) | Err(_) => 0,
                Ok(code) => from_winsock(code),
            },
            errno => errno,
        }
    }
}

impl Object for Socket {
    fn read(&self, out: &mut [u8], nonblocking: bool) -> Res<usize> {
        self.receive(out, 0, nonblocking).map(|r| r.len)
    }

    fn write(&self, data: &[u8], nonblocking: bool) -> Res<usize> {
        self.send(data, None, Vec::new(), 0, nonblocking)
    }

    fn readiness(&self) -> c_short {
        let mut happened = ws::WSANETWORKEVENTS::default();
        // Before looking, so that what happens after is signalled again.
        // SAFETY: a writable record of what has happened, which also resets the event.
        unsafe { ws::WSAEnumNetworkEvents(self.socket, self.event, &mut happened) };
        if happened.lNetworkEvents != 0 {
            // Another thread may be waiting on the event this has just reset.
            const FOR_READER: u32 = ws::FD_READ | ws::FD_OOB | ws::FD_ACCEPT;
            const FOR_WRITER: u32 = ws::FD_WRITE;
            self.watchers
                .notify_of(match happened.lNetworkEvents as u32 {
                    events if events & !FOR_READER == 0 => POLLIN,
                    events if events & !FOR_WRITER == 0 => POLLOUT,
                    _ => POLLIN | POLLOUT,
                });
        }
        if self.idle.load(Ordering::Acquire) && !self.listening.load(Ordering::Acquire) {
            return POLLOUT | POLLHUP;
        }
        let ready = self.poll_now();
        let mut out = 0;
        let mut also = |theirs: i16, ours: c_short| {
            if ready & theirs != 0 {
                out |= ours;
            }
        };
        also(ws::POLLRDNORM, POLLIN | POLLRDNORM);
        also(ws::POLLWRNORM, POLLOUT | POLLWRNORM);
        also(ws::POLLRDBAND, POLLPRI);
        also(ws::POLLERR, POLLERR | POLLHUP | POLLIN | POLLOUT);
        // The peer has finished sending, which is all this says of a live connection.
        also(ws::POLLHUP, POLLIN | POLLRDNORM | POLLRDHUP);
        out
    }

    fn changes(&self) -> Changes<'_> {
        Changes {
            watchers: Some(&self.watchers),
            handle: Some(self.event as HANDLE),
            ..Default::default()
        }
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(S_IFSOCK | 0o777))
    }

    fn handle(&self) -> Option<HANDLE> {
        Some(self.socket as HANDLE)
    }

    fn as_endpoint(&self) -> Option<&dyn Endpoint> {
        Some(self)
    }

    fn waiting(&self) -> Res<usize> {
        let mut waiting = 0;
        // SAFETY: a writable count.
        check(unsafe { ws::ioctlsocket(self.socket, ws::FIONREAD, &mut waiting) })?;
        Ok(waiting as usize)
    }
}

/// An option as Winsock numbers it, for those that are one integer to both.
fn integer_option(level: c_int, name: c_int) -> Res<(i32, i32)> {
    Ok(match (level, name) {
        (SOL_SOCKET, SO_DEBUG) => (ws::SOL_SOCKET, ws::SO_DEBUG),
        (SOL_SOCKET, SO_DONTROUTE) => (ws::SOL_SOCKET, ws::SO_DONTROUTE),
        (SOL_SOCKET, SO_BROADCAST) => (ws::SOL_SOCKET, ws::SO_BROADCAST),
        (SOL_SOCKET, SO_SNDBUF) => (ws::SOL_SOCKET, ws::SO_SNDBUF),
        (SOL_SOCKET, SO_RCVBUF) => (ws::SOL_SOCKET, ws::SO_RCVBUF),
        (SOL_SOCKET, SO_KEEPALIVE) => (ws::SOL_SOCKET, ws::SO_KEEPALIVE),
        (SOL_SOCKET, SO_OOBINLINE) => (ws::SOL_SOCKET, ws::SO_OOBINLINE),
        (IPPROTO_TCP, TCP_NODELAY) => (ws::IPPROTO_TCP, ws::TCP_NODELAY),
        (IPPROTO_TCP, TCP_MAXSEG) => (ws::IPPROTO_TCP, ws::TCP_MAXSEG),
        (IPPROTO_TCP, TCP_KEEPIDLE) => (ws::IPPROTO_TCP, ws::TCP_KEEPIDLE),
        (IPPROTO_TCP, TCP_KEEPINTVL) => (ws::IPPROTO_TCP, ws::TCP_KEEPINTVL),
        (IPPROTO_TCP, TCP_KEEPCNT) => (ws::IPPROTO_TCP, ws::TCP_KEEPCNT),
        (IPPROTO_IP, IP_TTL) => (ws::IPPROTO_IP, ws::IP_TTL),
        (IPPROTO_IP, IP_TOS) => (ws::IPPROTO_IP, ws::IP_TOS),
        (IPPROTO_IP, IP_HDRINCL) => (ws::IPPROTO_IP, ws::IP_HDRINCL),
        (IPPROTO_IP, IP_MULTICAST_TTL) => (ws::IPPROTO_IP, ws::IP_MULTICAST_TTL),
        (IPPROTO_IP, IP_MULTICAST_LOOP) => (ws::IPPROTO_IP, ws::IP_MULTICAST_LOOP),
        (IPPROTO_IPV6, IPV6_V6ONLY) => (ws::IPPROTO_IPV6, ws::IPV6_V6ONLY),
        (IPPROTO_IPV6, IPV6_UNICAST_HOPS) => (ws::IPPROTO_IPV6, ws::IPV6_UNICAST_HOPS),
        (IPPROTO_IPV6, IPV6_MULTICAST_IF) => (ws::IPPROTO_IPV6, ws::IPV6_MULTICAST_IF),
        (IPPROTO_IPV6, IPV6_MULTICAST_HOPS) => (ws::IPPROTO_IPV6, ws::IPV6_MULTICAST_HOPS),
        (IPPROTO_IPV6, IPV6_MULTICAST_LOOP) => (ws::IPPROTO_IPV6, ws::IPV6_MULTICAST_LOOP),
        _ => return Err(ENOPROTOOPT),
    })
}

/// Options that hold a structure, laid out alike by both.
fn structured_option(level: c_int, name: c_int) -> Option<(i32, i32)> {
    Some(match (level, name) {
        (IPPROTO_IP, IP_MULTICAST_IF) => (ws::IPPROTO_IP, ws::IP_MULTICAST_IF),
        (IPPROTO_IP, IP_ADD_MEMBERSHIP) => (ws::IPPROTO_IP, ws::IP_ADD_MEMBERSHIP),
        (IPPROTO_IP, IP_DROP_MEMBERSHIP) => (ws::IPPROTO_IP, ws::IP_DROP_MEMBERSHIP),
        (IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP) => (ws::IPPROTO_IPV6, ws::IPV6_JOIN_GROUP),
        (IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP) => (ws::IPPROTO_IPV6, ws::IPV6_LEAVE_GROUP),
        _ => return None,
    })
}

fn timeout_index(level: c_int, name: c_int) -> Option<usize> {
    match (level, name) {
        (SOL_SOCKET, SO_RCVTIMEO) => Some(0),
        (SOL_SOCKET, SO_SNDTIMEO) => Some(1),
        _ => None,
    }
}

/// The option that forbids fragments, for one that says how a path's MTU is found.
fn fragment_option(level: c_int, name: c_int) -> Option<(i32, i32)> {
    match (level, name) {
        (IPPROTO_IP, IP_MTU_DISCOVER) => Some((ws::IPPROTO_IP, ws::IP_DONTFRAGMENT)),
        (IPPROTO_IPV6, IPV6_MTU_DISCOVER) => Some((ws::IPPROTO_IPV6, ws::IPV6_DONTFRAG)),
        _ => None,
    }
}

const MICROS: i64 = 1_000_000;

pub(crate) fn micros_of(value: &[u8]) -> Res<i64> {
    let time: timeval = from_raw(value)?;
    match time.tv_sec >= 0 && (0..MICROS).contains(&time.tv_usec) {
        true => Ok(time.tv_sec.saturating_mul(MICROS) + time.tv_usec),
        false => Err(EDOM),
    }
}

impl Socket {
    /// Those told when this changes, for something that changes with it.
    pub fn watchers(&self) -> &Arc<Watchers> {
        &self.watchers
    }
}

impl Endpoint for Socket {
    fn bind(&self, address: &[u8]) -> Res<()> {
        let address = to_windows(address)?;
        // SAFETY: an address with its length.
        check(unsafe { ws::bind(self.socket, address.as_ptr().cast(), address.len() as i32) })
            .map(drop)
    }

    fn connect(&self, address: &[u8], nonblocking: bool) -> Res<()> {
        let address = match family_of(address)? {
            // To Winsock, no address at all is what ends a datagram socket's
            // association.
            AF_UNSPEC if self.kind == SOCK_DGRAM => self.unbound(),
            _ => address.to_vec(),
        };
        let address = to_windows(&address)?;
        // SAFETY: an address with its length.
        let result = check(unsafe {
            ws::connect(self.socket, address.as_ptr().cast(), address.len() as i32)
        });
        match result {
            Ok(_) => {
                self.idle.store(false, Ordering::Release);
                return Ok(());
            }
            Err(EAGAIN) => self.idle.store(false, Ordering::Release),
            Err(errno) => return Err(errno),
        }
        if nonblocking {
            return Err(EINPROGRESS);
        }
        match block_on(self, POLLOUT, self.timeout(1)) {
            Err(EAGAIN) => return Err(EINPROGRESS),
            other => other?,
        }
        match self.take_error() {
            0 => Ok(()),
            errno => {
                self.idle.store(true, Ordering::Release);
                Err(errno)
            }
        }
    }

    fn listen(&self, backlog: c_int) -> Res<()> {
        let listening = || {
            // SAFETY: only integers.
            check(unsafe { ws::listen(self.socket, backlog.max(1)) })
        };
        if listening().is_err() {
            // Linux binds a socket nobody has.
            self.bind(&self.unbound())?;
            listening()?;
        }
        self.listening.store(true, Ordering::Release);
        self.watchers.notify();
        Ok(())
    }

    fn accept(&self, nonblocking: bool) -> Res<(Box<dyn Object>, Vec<u8>)> {
        let (socket, peer) = self.accept_socket(nonblocking)?;
        Ok((Box::new(socket), peer))
    }

    fn send(
        &self,
        data: &[u8],
        to: Option<&[u8]>,
        descriptors: Vec<Arc<Description>>,
        flags: c_int,
        nonblocking: bool,
    ) -> Res<usize> {
        if !descriptors.is_empty() {
            return Err(EINVAL);
        }
        const PASSED: c_int = MSG_OOB | MSG_DONTROUTE;
        let to = to.map(to_windows).transpose()?;
        let (address, len) = to
            .as_ref()
            .map_or((std::ptr::null(), 0), |to| (to.as_ptr(), to.len()));
        let nonblocking = nonblocking || flags & MSG_DONTWAIT != 0;
        let deadline = self.timeout(1);
        let mut done = 0;
        loop {
            let part = &data[done..];
            let sent = self.retrying(POLLOUT, nonblocking, deadline, || {
                // SAFETY: a buffer and an address with their lengths.
                check(unsafe {
                    ws::sendto(
                        self.socket,
                        part.as_ptr(),
                        part.len().min(i32::MAX as usize) as i32,
                        flags & PASSED,
                        address.cast(),
                        len as i32,
                    )
                })
            });
            match sent {
                Ok(sent) => done += sent as usize,
                Err(_) if done != 0 => return Ok(done),
                Err(errno) => {
                    let errno = match errno {
                        ECONNABORTED => EPIPE,
                        errno => errno,
                    };
                    if errno == EPIPE && flags & MSG_NOSIGNAL == 0 {
                        super::signal::raise_here(SIGPIPE);
                    }
                    return Err(errno);
                }
            }
            // A stream that waits sends everything.
            if done >= data.len() || nonblocking || self.kind != SOCK_STREAM {
                return Ok(done);
            }
        }
    }

    fn receive(&self, out: &mut [u8], flags: c_int, nonblocking: bool) -> Res<Received> {
        const PASSED: c_int = MSG_OOB | MSG_PEEK;
        let nonblocking = nonblocking || flags & MSG_DONTWAIT != 0;
        let deadline = self.timeout(0);
        let mut received = Received::default();
        loop {
            let mut address = ws::SOCKADDR_STORAGE::default();
            let mut len = size_of_val(&address) as i32;
            let part = &mut out[received.len..];
            let result = self.retrying(POLLIN, nonblocking, deadline, || {
                // SAFETY: a buffer and an address with their lengths.
                check(unsafe {
                    ws::recvfrom(
                        self.socket,
                        part.as_mut_ptr(),
                        part.len().min(i32::MAX as usize) as i32,
                        flags & PASSED,
                        (&raw mut address).cast(),
                        &mut len,
                    )
                })
            });
            let read = match result {
                Ok(read) => read as usize,
                // Winsock fills the buffer and says so by failing.
                Err(EMSGSIZE) => {
                    received.flags |= MSG_TRUNC;
                    part.len()
                }
                // The last thing sent to this socket was refused, which a socket that
                // has no peer is not told.
                Err(ECONNRESET) if self.kind == SOCK_DGRAM && self.peer().is_err() => continue,
                Err(_) if received.len != 0 => return Ok(received),
                Err(ECONNABORTED | EPIPE) => 0,
                Err(errno) => return Err(errno),
            };
            received.len += read;
            if self.kind != SOCK_STREAM {
                // SAFETY: what the call wrote.
                received.from =
                    unsafe { from_windows((&raw const address).cast(), len.max(0) as usize) };
                return Ok(received);
            }
            let whole = flags & MSG_WAITALL != 0 && flags & MSG_PEEK == 0 && !nonblocking;
            if read == 0 || received.len == out.len() || !whole {
                return Ok(received);
            }
        }
    }

    fn shutdown(&self, how: c_int) -> Res<()> {
        // SAFETY: only integers.
        check(unsafe { ws::shutdown(self.socket, how) })?;
        self.watchers.notify();
        Ok(())
    }

    fn name(&self) -> Res<Vec<u8>> {
        match self.address(ws::getsockname) {
            Err(EINVAL) => Ok(self.unbound()),
            name => name,
        }
    }

    fn peer(&self) -> Res<Vec<u8>> {
        self.address(ws::getpeername)
    }

    fn option(&self, level: c_int, name: c_int) -> Res<Vec<u8>> {
        if let Some(which) = timeout_index(level, name) {
            let micros = self.timeouts[which].load(Ordering::Relaxed);
            return Ok(raw(&timeval {
                tv_sec: micros / MICROS,
                tv_usec: micros % MICROS,
            }));
        }
        if let Some((level, name)) = structured_option(level, name) {
            return self.get_int(level, name).map(|value| raw(&value));
        }
        if let Some((level, name)) = fragment_option(level, name) {
            return self.get_int(level, name).map(|forbidden| {
                raw(&match forbidden {
                    0 => IP_PMTUDISC_DONT,
                    _ => IP_PMTUDISC_DO,
                })
            });
        }
        let value = match (level, name) {
            (SOL_SOCKET, SO_TYPE) => self.kind,
            (SOL_SOCKET, SO_DOMAIN) => self.family,
            (SOL_SOCKET, SO_PROTOCOL) => self.protocol,
            (SOL_SOCKET, SO_ERROR) => self.take_error(),
            (SOL_SOCKET, SO_ACCEPTCONN) => c_int::from(self.listening.load(Ordering::Relaxed)),
            (SOL_SOCKET, SO_REUSEADDR) => self.reuse[0].load(Ordering::Relaxed) as c_int,
            (SOL_SOCKET, SO_REUSEPORT) => self.reuse[1].load(Ordering::Relaxed) as c_int,
            (SOL_SOCKET, SO_RCVLOWAT | SO_SNDLOWAT) => 1,
            (SOL_SOCKET, SO_PEERNAME) => return self.peer(),
            (SOL_SOCKET, SO_LINGER) => {
                let value = self.get_int(ws::SOL_SOCKET, ws::SO_LINGER)?;
                // Two 16-bit halves in Winsock, and two integers in Linux.
                return Ok(raw(&[value & 0xffff, value >> 16 & 0xffff]));
            }
            _ => {
                let (level, name) = integer_option(level, name)?;
                self.get_int(level, name)?
            }
        };
        Ok(raw(&value))
    }

    fn set_option(&self, level: c_int, name: c_int, value: &[u8]) -> Res<()> {
        if let Some(which) = timeout_index(level, name) {
            self.timeouts[which].store(micros_of(value)?, Ordering::Relaxed);
            return Ok(());
        }
        if let Some((level, name)) = structured_option(level, name) {
            // SAFETY: a value with its size.
            return check(unsafe {
                ws::setsockopt(self.socket, level, name, value.as_ptr(), value.len() as i32)
            })
            .map(drop);
        }
        match (level, name) {
            (SOL_SOCKET, SO_LINGER) => {
                let linger: linger = from_raw(value)?;
                let seconds = linger.l_linger.clamp(0, i32::from(u16::MAX));
                let value = c_int::from(linger.l_onoff != 0) | seconds << 16;
                self.set_int(ws::SOL_SOCKET, ws::SO_LINGER, value)
            }
            (SOL_SOCKET, SO_REUSEADDR | SO_REUSEPORT) => {
                let set: c_int = from_raw(value)?;
                self.reuse[usize::from(name == SO_REUSEPORT)].store(set as u32, Ordering::Relaxed);
                // To Winsock it lets a stream steal a port that is in use, and a port
                // that was in use needs nothing set.
                match self.kind {
                    SOCK_STREAM => Ok(()),
                    _ => self.set_int(ws::SOL_SOCKET, ws::SO_REUSEADDR, set),
                }
            }
            _ if let Some((level, name)) = fragment_option(level, name) => {
                let how: c_int = from_raw(value)?;
                let forbid = matches!(how, IP_PMTUDISC_DO | IP_PMTUDISC_PROBE);
                self.set_int(level, name, c_int::from(forbid))
            }
            _ => {
                let (level, name) = integer_option(level, name)?;
                // The multicast options may be one byte.
                let value = match value {
                    [byte] => c_int::from(*byte),
                    value => from_raw(value)?,
                };
                self.set_int(level, name, value)
            }
        }
    }
}

/// A connection just made to a listener, which its listener's event is set for.
pub(crate) struct Arrival(ws::SOCKET);

impl Drop for Arrival {
    fn drop(&mut self) {
        // SAFETY: this connection's own handle, closed once.
        unsafe { ws::closesocket(self.0) };
    }
}

impl Arrival {
    /// Reads what there is, or fails with `EAGAIN`.
    pub fn read(&self, out: &mut [u8]) -> Res<usize> {
        // SAFETY: a buffer with its length. A socket with an event never waits.
        let read = unsafe { ws::recv(self.0, out.as_mut_ptr(), out.len() as i32, 0) };
        check(read).map(|read| read as usize)
    }
}

impl Socket {
    pub fn is_listening(&self) -> bool {
        self.listening.load(Ordering::Acquire)
    }

    /// Takes a connection without waiting, to be looked into before it is accepted.
    pub fn arrival(&self) -> Res<Arrival> {
        let null = std::ptr::null_mut();
        // SAFETY: a live socket, and no address asked for.
        let socket = unsafe { ws::accept(self.socket, null, null.cast()) };
        if socket == ws::INVALID_SOCKET {
            return Err(last_socket());
        }
        let arrival = Arrival(socket);
        let events = (ws::FD_READ | ws::FD_CLOSE) as i32;
        // SAFETY: a live socket and event.
        check(unsafe { ws::WSAEventSelect(socket, self.event, events) })?;
        Ok(arrival)
    }

    /// The socket of an [`Arrival`] at this one.
    pub fn welcome(&self, arrival: Arrival) -> Res<Socket> {
        let socket = std::mem::ManuallyDrop::new(arrival).0;
        let accepted = Socket::adopt(socket, self.family, self.kind, self.protocol)?;
        accepted.idle.store(false, Ordering::Release);
        Ok(accepted)
    }

    pub fn accept_socket(&self, nonblocking: bool) -> Res<(Socket, Vec<u8>)> {
        let mut address = ws::SOCKADDR_STORAGE::default();
        let mut len = size_of_val(&address) as i32;
        let socket = self.retrying(POLLIN, nonblocking, self.timeout(0), || {
            len = size_of_val(&address) as i32;
            // SAFETY: a writable address with its size.
            let socket = unsafe { ws::accept(self.socket, (&raw mut address).cast(), &mut len) };
            match socket {
                ws::INVALID_SOCKET => Err(last_socket()),
                socket => Ok(socket),
            }
        })?;
        let accepted = Socket::adopt(socket, self.family, self.kind, self.protocol)?;
        accepted.idle.store(false, Ordering::Release);
        // SAFETY: what the call wrote.
        let peer = unsafe { from_windows((&raw const address).cast(), len as usize) };
        Ok((accepted, peer))
    }
}

fn with_endpoint<R>(fd: c_int, f: impl FnOnce(&dyn Endpoint, bool) -> Res<R>) -> Res<R> {
    let description = get(fd)?;
    let endpoint = description.object.as_endpoint().ok_or(ENOTSOCK)?;
    f(endpoint, description.nonblocking())
}

/// The descriptor flags in a socket type's upper bits.
fn split_type(kind: c_int) -> (c_int, c_int) {
    let flags = kind & (SOCK_CLOEXEC | SOCK_NONBLOCK);
    // They have `O_CLOEXEC`'s and `O_NONBLOCK`'s values.
    (kind & !flags, flags | O_RDWR)
}

fn open_boxed(object: Box<dyn Object>, flags: c_int) -> Res<c_int> {
    let description = Description::boxed(object, flags & !O_CLOEXEC);
    super::fd::install(description, flags & O_CLOEXEC != 0, 0)
}

pub unsafe extern "C" fn socket(family: c_int, kind: c_int, protocol: c_int) -> c_int {
    let (kind, flags) = split_type(kind);
    let object: Res<Box<dyn Object>> = match family {
        AF_UNIX => super::local::Local::new(kind).map(|local| Box::new(local) as _),
        _ => Socket::new(family, kind, protocol).map(|socket| Box::new(socket) as _),
    };
    returning(object.and_then(|object| open_boxed(object, flags)), -1)
}

pub unsafe extern "C" fn socketpair(
    family: c_int,
    kind: c_int,
    _protocol: c_int,
    out: *mut c_int,
) -> c_int {
    let (kind, flags) = split_type(kind);
    let result = (|| {
        if family != AF_UNIX {
            return Err(EOPNOTSUPP);
        }
        let (one, other) = super::local::Local::pair(kind)?;
        let one = open_boxed(Box::new(one), flags)?;
        let other = open_boxed(Box::new(other), flags).inspect_err(|_| {
            let _ = super::fd::take(one);
        })?;
        // SAFETY: the caller's array of two, or null.
        *unsafe { out.cast::<[c_int; 2]>().as_mut() }.ok_or(EFAULT)? = [one, other];
        Ok(())
    })();
    status(result)
}

/// A caller's address.
unsafe fn address<'a>(address: *const sockaddr, len: socklen_t) -> Res<&'a [u8]> {
    // SAFETY: the caller's `len` bytes.
    unsafe { super::fd::bytes(address.cast(), len as usize) }
}

/// Gives a caller an address or an option's value, as much as there is room for, and its
/// whole length.
unsafe fn give(value: &[u8], out: *mut c_void, len: *mut socklen_t) -> Res<()> {
    // SAFETY: the caller's buffer and its length, or null for no interest in either.
    unsafe {
        let Some(len) = len.as_mut() else {
            return Ok(());
        };
        let room = value.len().min(*len as usize);
        super::fd::bytes_mut(out, room)?.copy_from_slice(&value[..room]);
        *len = value.len() as socklen_t;
    }
    Ok(())
}

pub unsafe extern "C" fn bind(fd: c_int, at: *const sockaddr, len: socklen_t) -> c_int {
    // SAFETY: the caller's address.
    status(with_endpoint(fd, |socket, _| {
        socket.bind(unsafe { address(at, len) }?)
    }))
}

pub unsafe extern "C" fn connect(fd: c_int, to: *const sockaddr, len: socklen_t) -> c_int {
    // SAFETY: the caller's address.
    status(with_endpoint(fd, |socket, nonblocking| {
        socket.connect(unsafe { address(to, len) }?, nonblocking)
    }))
}

pub unsafe extern "C" fn listen(fd: c_int, backlog: c_int) -> c_int {
    status(with_endpoint(fd, |socket, _| socket.listen(backlog)))
}

pub unsafe extern "C" fn accept4(
    fd: c_int,
    from: *mut sockaddr,
    len: *mut socklen_t,
    flags: c_int,
) -> c_int {
    let accepted = with_endpoint(fd, |socket, nonblocking| {
        let (object, peer) = socket.accept(nonblocking)?;
        if !from.is_null() {
            // SAFETY: the caller's buffer.
            unsafe { give(&peer, from.cast(), len) }?;
        }
        open_boxed(object, flags & (SOCK_CLOEXEC | SOCK_NONBLOCK) | O_RDWR)
    });
    returning(accepted, -1)
}

pub unsafe extern "C" fn accept(fd: c_int, from: *mut sockaddr, len: *mut socklen_t) -> c_int {
    // SAFETY: the caller's buffer.
    unsafe { accept4(fd, from, len, 0) }
}

pub unsafe extern "C" fn sendto(
    fd: c_int,
    data: *const c_void,
    len: size_t,
    flags: c_int,
    to: *const sockaddr,
    to_len: socklen_t,
) -> ssize_t {
    // SAFETY: the caller's buffer and address.
    count(with_endpoint(fd, |socket, nonblocking| unsafe {
        let to = match to.is_null() {
            true => None,
            false => Some(address(to, to_len)?),
        };
        let data = super::fd::bytes(data, len)?;
        socket.send(data, to, Vec::new(), flags, nonblocking)
    }))
}

pub unsafe extern "C" fn send(
    fd: c_int,
    data: *const c_void,
    len: size_t,
    flags: c_int,
) -> ssize_t {
    // SAFETY: the caller's buffer.
    unsafe { sendto(fd, data, len, flags, std::ptr::null(), 0) }
}

pub unsafe extern "C" fn recvfrom(
    fd: c_int,
    out: *mut c_void,
    len: size_t,
    flags: c_int,
    from: *mut sockaddr,
    from_len: *mut socklen_t,
) -> ssize_t {
    // SAFETY: the caller's buffers.
    count(with_endpoint(fd, |socket, nonblocking| unsafe {
        let out = super::fd::bytes_mut(out, len)?;
        let received = socket.receive(out, flags, nonblocking)?;
        if !from.is_null() {
            give(&received.from, from.cast(), from_len)?;
        }
        Ok(received.len)
    }))
}

pub unsafe extern "C" fn recv(fd: c_int, out: *mut c_void, len: size_t, flags: c_int) -> ssize_t {
    // SAFETY: the caller's buffer.
    unsafe {
        recvfrom(
            fd,
            out,
            len,
            flags,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    }
}

const fn align(len: usize) -> usize {
    len.next_multiple_of(size_of::<size_t>())
}

pub const unsafe fn CMSG_LEN(len: c_uint) -> c_uint {
    (align(size_of::<cmsghdr>()) + len as usize) as c_uint
}

pub const unsafe fn CMSG_SPACE(len: c_uint) -> c_uint {
    (align(size_of::<cmsghdr>()) + align(len as usize)) as c_uint
}

pub unsafe fn CMSG_DATA(message: *const cmsghdr) -> *mut c_uchar {
    message.wrapping_add(1).cast_mut().cast()
}

pub unsafe fn CMSG_FIRSTHDR(message: *const msghdr) -> *mut cmsghdr {
    // SAFETY: the caller's message.
    unsafe {
        match (*message).msg_controllen >= size_of::<cmsghdr>() {
            true => (*message).msg_control.cast(),
            false => std::ptr::null_mut(),
        }
    }
}

pub unsafe fn CMSG_NXTHDR(message: *const msghdr, at: *const cmsghdr) -> *mut cmsghdr {
    // SAFETY: the caller's message, and a header within its control data.
    unsafe {
        if (*at).cmsg_len < size_of::<cmsghdr>() {
            return std::ptr::null_mut();
        }
        let next = at as usize + align((*at).cmsg_len);
        let end = (*message).msg_control as usize + (*message).msg_controllen;
        match next + size_of::<cmsghdr>() <= end {
            true => next as *mut cmsghdr,
            false => std::ptr::null_mut(),
        }
    }
}

pub unsafe extern "C" fn sendmsg(fd: c_int, message: *const msghdr, flags: c_int) -> ssize_t {
    // SAFETY: the caller's message, and everything it points to.
    count(with_endpoint(fd, |socket, nonblocking| unsafe {
        let mut descriptors = Vec::new();
        let mut at = CMSG_FIRSTHDR(message);
        while let Some(header) = at.as_ref() {
            match (header.cmsg_level, header.cmsg_type) {
                (SOL_SOCKET, SCM_RIGHTS) => {
                    let len = header.cmsg_len.saturating_sub(size_of::<cmsghdr>());
                    let fds = CMSG_DATA(at).cast::<c_int>();
                    for i in 0..len / size_of::<c_int>() {
                        descriptors.push(get(fds.add(i).read_unaligned())?);
                    }
                }
                // Everyone here is the same user, whom the receiver can ask about.
                (SOL_SOCKET, SCM_CREDENTIALS) => {}
                _ => return Err(EOPNOTSUPP),
            }
            at = CMSG_NXTHDR(message, at);
        }
        let message = &*message;
        let data = super::fd::gather(super::fd::vectors(message.msg_iov, message.msg_iovlen)?)?;
        let to = match message.msg_name.is_null() || message.msg_namelen == 0 {
            true => None,
            false => Some(address(message.msg_name.cast(), message.msg_namelen)?),
        };
        socket.send(&data, to, descriptors, flags, nonblocking)
    }))
}

/// Writes received descriptors as control data, and says how much of it there is.
unsafe fn give_descriptors(
    message: &msghdr,
    received: &mut Received,
    close_on_exec: bool,
) -> Res<usize> {
    if received.descriptors.is_empty() {
        return Ok(0);
    }
    let header = size_of::<cmsghdr>();
    let room = message.msg_controllen.saturating_sub(header) / size_of::<c_int>();
    let taken = room.min(received.descriptors.len());
    if taken < received.descriptors.len() {
        received.flags |= MSG_CTRUNC;
    }
    if message.msg_control.is_null() || taken == 0 {
        return Ok(0);
    }
    let len = header + taken * size_of::<c_int>();
    // SAFETY: the caller's control buffer, which `room` was measured against.
    unsafe {
        let at = message.msg_control.cast::<cmsghdr>();
        at.write(cmsghdr {
            cmsg_len: len,
            cmsg_level: SOL_SOCKET,
            cmsg_type: SCM_RIGHTS,
        });
        let fds = CMSG_DATA(at).cast::<c_int>();
        for (i, description) in received.descriptors.drain(..).take(taken).enumerate() {
            fds.add(i)
                .write_unaligned(super::fd::install(description, close_on_exec, 0)?);
        }
    }
    Ok(align(len).min(message.msg_controllen))
}

pub unsafe extern "C" fn recvmsg(fd: c_int, message: *mut msghdr, flags: c_int) -> ssize_t {
    // SAFETY: the caller's message, and everything it points to.
    count(with_endpoint(fd, |socket, nonblocking| unsafe {
        let message = &mut *message;
        let iov = super::fd::vectors(message.msg_iov, message.msg_iovlen)?;
        let mut data = vec![0; iov.iter().map(|v| v.iov_len).sum()];
        let mut received = socket.receive(&mut data, flags, nonblocking)?;
        super::fd::scatter(iov, &data[..received.len])?;
        if !message.msg_name.is_null() {
            give(&received.from, message.msg_name, &mut message.msg_namelen)?;
        }
        let close_on_exec = flags & MSG_CMSG_CLOEXEC != 0;
        message.msg_controllen = give_descriptors(message, &mut received, close_on_exec)?;
        message.msg_flags = received.flags;
        Ok(received.len)
    }))
}

pub unsafe extern "C" fn shutdown(fd: c_int, how: c_int) -> c_int {
    status(with_endpoint(fd, |socket, _| match how {
        SHUT_RD..=SHUT_RDWR => socket.shutdown(how),
        _ => Err(EINVAL),
    }))
}

pub unsafe extern "C" fn getsockname(fd: c_int, out: *mut sockaddr, len: *mut socklen_t) -> c_int {
    // SAFETY: the caller's buffer.
    status(with_endpoint(fd, |socket, _| unsafe {
        give(&socket.name()?, out.cast(), len)
    }))
}

pub unsafe extern "C" fn getpeername(fd: c_int, out: *mut sockaddr, len: *mut socklen_t) -> c_int {
    // SAFETY: the caller's buffer.
    status(with_endpoint(fd, |socket, _| unsafe {
        give(&socket.peer()?, out.cast(), len)
    }))
}

pub unsafe extern "C" fn getsockopt(
    fd: c_int,
    level: c_int,
    name: c_int,
    out: *mut c_void,
    len: *mut socklen_t,
) -> c_int {
    // SAFETY: the caller's buffer.
    status(with_endpoint(fd, |socket, _| unsafe {
        let value = socket.option(level, name)?;
        let room = len.as_mut().ok_or(EFAULT)?;
        let taken = value.len().min(*room as usize);
        super::fd::bytes_mut(out, taken)?.copy_from_slice(&value[..taken]);
        *room = taken as socklen_t;
        Ok(())
    }))
}

pub unsafe extern "C" fn setsockopt(
    fd: c_int,
    level: c_int,
    name: c_int,
    value: *const c_void,
    len: socklen_t,
) -> c_int {
    // SAFETY: the caller's value.
    status(with_endpoint(fd, |socket, _| unsafe {
        socket.set_option(level, name, super::fd::bytes(value, len as usize)?)
    }))
}
