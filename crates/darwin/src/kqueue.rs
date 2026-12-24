#[cfg(any(target_os = "linux", windows))]
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use static_init::dynamic;

use crate::mach::space::{self, Name};
use crate::mach::wire::Receiver;

#[cfg(any(
    target_os = "linux",
    windows,
    target_os = "freebsd",
    target_os = "macos"
))]
mod sources;
/// Only these have the host objects these filters are built on,
/// so elsewhere they stay refused.
#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "freebsd",
    target_os = "macos"
)))]
mod sources {
    use super::Kevent;
    use std::ffi::c_int;

    pub(super) const FILTERS: [i16; 0] = [];

    pub(super) enum Source {}

    impl Source {
        pub(super) fn open(_: &Kevent) -> Result<Self, c_int> {
            Err(libc::EINVAL)
        }
        pub(super) fn touch(&mut self, _: &Kevent) -> Result<Option<Self>, c_int> {
            match *self {}
        }
        pub(super) fn fd(&self) -> c_int {
            match *self {}
        }
        pub(super) fn forced_flags(&self) -> u16 {
            match *self {}
        }
        pub(super) fn collect(&mut self) {
            match *self {}
        }
        pub(super) fn pending(&self) -> bool {
            match *self {}
        }
        pub(super) fn take(&mut self, _: Kevent, _: u16) -> Option<Kevent> {
            match *self {}
        }
    }
}

/// `struct kevent`, which the guest both fills in and reads back.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Kevent {
    pub ident: usize,
    pub filter: i16,
    pub flags: u16,
    pub fflags: u32,
    pub data: isize,
    pub udata: usize,
}

const _: () = {
    assert!(size_of::<Kevent>() == 32);
    assert!(std::mem::offset_of!(Kevent, filter) == 8);
    assert!(std::mem::offset_of!(Kevent, data) == 16);
    assert!(std::mem::offset_of!(Kevent, udata) == 24);
};

/// The most events one host wait is asked for.
const HOST_WAIT_BATCH: usize = 1024;

const EVFILT_READ: i16 = -1;
const EVFILT_WRITE: i16 = -2;
/// Answered by `sources`, which only Linux and the BSDs have.
#[cfg_attr(
    not(any(
        target_os = "linux",
        windows,
        target_os = "freebsd",
        target_os = "macos"
    )),
    allow(dead_code)
)]
const EVFILT_VNODE: i16 = -4;
#[cfg_attr(
    not(any(
        target_os = "linux",
        windows,
        target_os = "freebsd",
        target_os = "macos"
    )),
    allow(dead_code)
)]
const EVFILT_PROC: i16 = -5;
const EVFILT_SIGNAL: i16 = -6;
#[cfg_attr(
    not(any(
        target_os = "linux",
        windows,
        target_os = "freebsd",
        target_os = "macos"
    )),
    allow(dead_code)
)]
const EVFILT_TIMER: i16 = -7;
const EVFILT_MACHPORT: i16 = -8;
const EVFILT_USER: i16 = -10;
const EVFILT_SOCK: i16 = -13;

const EV_ADD: u16 = 0x0001;
const EV_DELETE: u16 = 0x0002;
const EV_ENABLE: u16 = 0x0004;
const EV_DISABLE: u16 = 0x0008;
const EV_ONESHOT: u16 = 0x0010;
const EV_CLEAR: u16 = 0x0020;
const EV_RECEIPT: u16 = 0x0040;
const EV_DISPATCH: u16 = 0x0080;
const EV_ERROR: u16 = 0x4000;
const EV_EOF: u16 = 0x8000;

/// `NOTE_TRIGGER`, the one `fflags` bit `EVFILT_USER` acts on.
const NOTE_TRIGGER: u32 = 0x0100_0000;

/// The `EVFILT_SOCK` conditions, from `<sys/event.h>`. Only a host whose
/// backend observes them reads the ones `kevent` itself does not.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
const NOTE_READCLOSED: u32 = 0x0000_0002;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
const NOTE_WRITECLOSED: u32 = 0x0000_0004;
const NOTE_CONNECTED: u32 = 0x0000_0800;
const NOTE_DISCONNECTED: u32 = 0x0000_1000;

/// `SOCKEV_*`, the connection state an `EVFILT_SOCK` event carries in `data`.
const SOCKEV_CONNECTED: isize = 0x1;
const SOCKEV_DISCONNECTED: isize = 0x2;

/// `MACH_RCV_MSG` in an `EVFILT_MACHPORT` registration's `fflags`: receive the
/// message into the buffer the `ext` words name as the event fires.
const MACH_RCV_MSG: u32 = 0x0000_0002;

/// What one `EV_ADD` recorded.
#[derive(Clone, Copy)]
struct Registration {
    ident: usize,
    filter: i16,
    flags: u16,
    fflags: u32,
    udata: usize,
    enabled: bool,
    /// `EVFILT_SIGNAL`: how many deliveries of the signal were already
    /// reported, or happened before the registration. `EVFILT_SOCK`: the
    /// conditions already reported, which Darwin reports once each.
    seen: u64,
    /// `kevent64`'s `ext` words, handed back in every event. A Mach port
    /// registration receiving its message reads them as the buffer.
    ext: [u64; 2],
}

impl Registration {
    /// The event to hand back when this registration fires.
    ///
    /// `NOTE_TRIGGER` is cleared: it is the caller's *request*, and a caller
    /// that read it back in a delivered event would see its own trigger as a
    /// property of the event.
    fn fired(&self) -> Kevent {
        Kevent {
            ident: self.ident,
            filter: self.filter,
            flags: 0,
            fflags: self.fflags & !NOTE_TRIGGER,
            data: 0,
            udata: self.udata,
        }
    }
}

impl Registration {
    /// `event`, made from this registration, as `kevent64` hands it back.
    fn fired64(&self, event: Kevent) -> Kevent64 {
        Kevent64 {
            ident: event.ident as u64,
            filter: event.filter,
            flags: event.flags,
            fflags: event.fflags,
            data: event.data as i64,
            udata: event.udata as u64,
            ext: self.ext,
        }
    }
}

/// The event an `EVFILT_MACHPORT` registration fires with for a message
/// waiting on `member`. With `MACH_RCV_MSG` the message is received into the
/// buffer `ext` names: `fflags` is the receive's result and `ext[1]` the bytes
/// it filled. `None` if another receiver took the message first.
fn port_event(registration: &Registration, member: Name) -> Option<Kevent64> {
    let mut event = registration.fired();
    if registration.fflags & MACH_RCV_MSG == 0 {
        event.data = member as isize;
        return Some(registration.fired64(event));
    }
    let [buffer, size] = registration.ext;
    let size = u32::try_from(size).unwrap_or(u32::MAX);
    // SAFETY: the guest registered `ext` as a buffer of `ext[1]` bytes.
    let (result, filled) = unsafe {
        crate::mach::msg::receive_waiting(
            buffer as *mut u8,
            size,
            member,
            registration.fflags as i32,
        )
    }?;
    event.fflags = result as u32;
    let mut event = registration.fired64(event);
    event.ext[1] = u64::from(filled);
    Some(event)
}

/// Keyed filter first, so the few signal and port registrations a wait
/// scans are a range rather than a pass over every descriptor's.
type Registrations = BTreeMap<(i16, usize), Registration>;

/// The filters that watch a descriptor's readiness.
const READINESS_FILTERS: [i16; 3] = [EVFILT_READ, EVFILT_WRITE, EVFILT_SOCK];

/// Every registration of one filter, in ident order.
fn of_filter(registrations: &Registrations, filter: i16) -> impl Iterator<Item = &Registration> {
    registrations
        .range((filter, usize::MIN)..=(filter, usize::MAX))
        .map(|(_, registration)| registration)
}

struct Queue<B: ReadinessBackend> {
    registrations: Registrations,
    /// The Mach receive sockets the backend watches for `EV_CLEAR`
    /// `EVFILT_MACHPORT` registrations, by descriptor. Holding the receiver
    /// keeps the descriptor open, so its number cannot be reused while the
    /// host still watches it.
    port_watch: HashMap<c_int, Arc<Receiver>>,
    /// Triggered `EVFILT_USER` idents, in the order they were triggered, and
    /// the set form of the same thing - a second trigger before the first is
    /// delivered is one event, not two.
    triggered: VecDeque<usize>,
    triggered_set: HashSet<usize>,
    /// The host objects behind timer, vnode and process registrations, whose
    /// descriptors the backend watches through `watch_port`.
    sources: HashMap<(i16, usize), sources::Source>,
    backend: Arc<B>,
}

impl<B: ReadinessBackend> Drop for Queue<B> {
    fn drop(&mut self) {
        for registration in of_filter(&self.registrations, EVFILT_SIGNAL) {
            let _ = self.backend.watch_signal(registration.ident as i32, false);
        }
    }
}

impl<B: ReadinessBackend> Queue<B> {
    fn new(backend: B) -> Self {
        Self {
            registrations: Registrations::new(),
            port_watch: HashMap::new(),
            triggered: VecDeque::new(),
            triggered_set: HashSet::new(),
            sources: HashMap::new(),
            backend: Arc::new(backend),
        }
    }
}

/// What a descriptor is watched for, as `POLLIN`/`POLLOUT` bits: `level` for
/// plain registrations, `edge` for `EV_CLEAR` ones.
///
/// Edges come from the host's own edge triggering. Rebuilding them from level
/// readiness would lose the data that arrives after a caller drains a
/// descriptor and before its next `kevent`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Interest {
    level: i16,
    edge: i16,
}

/// Where a ready descriptor was reported from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The private wakeup channel.
    Wake,
    Level,
    Edge,
    /// A Mach receive socket of an `EV_CLEAR` `EVFILT_MACHPORT`, or a source's
    /// host descriptor; never one of the guest's descriptors.
    Port,
}

/// A ready descriptor reported by one concrete host readiness mechanism.
#[derive(Clone, Copy)]
struct Ready {
    fd: c_int,
    revents: i16,
    source: Source,
}

/// The host-specific part of a kqueue. `Queue<B>` is monomorphized with the
/// selected backend; this is deliberately not a trait object or a run-time
/// host capability choice.
trait ReadinessBackend: Sized {
    fn new() -> Result<(Self, c_int), c_int>;
    fn wake(&self);
    /// The descriptor `wake` writes, for a signal handler to write.
    fn wake_descriptor(&self) -> c_int;
    fn drain_wake(&self);
    /// Whether the host can report edges, which `EV_CLEAR` needs.
    const EDGE: bool;
    fn update(&self, fd: c_int, before: Interest, after: Interest) -> Result<(), c_int>;
    /// Watch, or stop watching, a Mach receive socket or a source's host
    /// descriptor for edges.
    fn watch_port(&self, fd: c_int, watch: bool) -> Result<(), c_int>;
    /// `ports` are Mach receive sockets that end the wait when readable but
    /// are never reported: `kevent` asks the ports themselves afterwards.
    fn wait(
        &self,
        queue: c_int,
        ports: &[c_int],
        capacity: usize,
        timeout: c_int,
    ) -> Result<Vec<Ready>, c_int>;
    /// The edge interest bit that wakes an `EVFILT_SOCK` registration, or 0
    /// where the host cannot observe the conditions it reports.
    const SOCKET_STATE: i16 = 0;
    /// The `NOTE_*` conditions that hold on socket `fd` now.
    fn socket_conditions(_: c_int) -> u32 {
        0
    }
    /// Start or stop watching Darwin signal `darwin`. Errors are host `errno`s.
    ///
    /// FIXME (ACCURACY): rebuilt from the signal handler, so a signal blocked
    /// in every thread is not seen until it is unblocked. Darwin reports it
    /// when it is generated and leaves it pending.
    fn watch_signal(&self, darwin: i32, watch: bool) -> Result<(), c_int> {
        match watch {
            true => {
                register_waker(self.wake_descriptor())?;
                crate::signal::observe(darwin, true)
            }
            false => crate::signal::observe(darwin, false),
        }
    }
    /// How many times `darwin` has been generated while watched.
    fn signals(&self, darwin: i32) -> u64 {
        crate::signal::delivered(darwin)
    }
}

/// The portable reconstruction of a readiness set. It remains the complete
/// implementation on hosts with neither epoll nor a Darwin kqueue.
#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "freebsd"
)))]
struct PollBackend {
    /// Private rather than the guest's descriptor: a duplicate keeps the queue
    /// alive after the guest closes the number it was created under.
    wake: c_int,
    /// The `POLLIN`/`POLLOUT` interest of each watched descriptor.
    levels: Mutex<HashMap<c_int, i16>>,
}

#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "freebsd"
)))]
impl Drop for PollBackend {
    fn drop(&mut self) {
        forget_waker(self.wake);
        unsafe { libc::close(self.wake) };
    }
}

#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "freebsd"
)))]
impl ReadinessBackend for PollBackend {
    fn new() -> Result<(Self, c_int), c_int> {
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake < 0 {
            return Err(crate::errno::get());
        }
        let backend = Self {
            wake,
            levels: Mutex::new(HashMap::new()),
        };
        // FIXME (ACCURACY): the guest's descriptor only names the queue. It
        // never polls readable, where Darwin's does while events are pending.
        let queue = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if queue < 0 {
            let errno = crate::errno::get();
            drop(backend);
            return Err(errno);
        }
        Ok((backend, queue))
    }

    fn wake(&self) {
        wake_fd(self.wake)
    }
    fn wake_descriptor(&self) -> c_int {
        self.wake
    }
    fn drain_wake(&self) {
        drain_fd(self.wake)
    }
    // `poll` has no edges, and an `EV_CLEAR` answered with level readiness
    // spins a caller that only reads on a change.
    const EDGE: bool = false;
    fn update(&self, fd: c_int, _: Interest, after: Interest) -> Result<(), c_int> {
        if after.edge != 0 {
            return Err(libc::EINVAL);
        }
        let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
        match after.level {
            0 => levels.remove(&fd),
            level => levels.insert(fd, level),
        };
        Ok(())
    }
    fn watch_port(&self, _: c_int, _: bool) -> Result<(), c_int> {
        Err(libc::EINVAL)
    }

    fn wait(
        &self,
        _: c_int,
        ports: &[c_int],
        _: usize,
        timeout: c_int,
    ) -> Result<Vec<Ready>, c_int> {
        let mut watched: Vec<libc::pollfd> = std::iter::once((self.wake, libc::POLLIN))
            .chain(
                self.levels
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .map(|(fd, events)| (*fd, *events)),
            )
            .map(|(fd, events)| libc::pollfd {
                fd,
                events,
                revents: 0,
            })
            .collect();
        let registered = watched.len();
        watched.extend(ports.iter().map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        }));
        let ready =
            unsafe { libc::poll(watched.as_mut_ptr(), watched.len() as libc::nfds_t, timeout) };
        if ready < 0 {
            return Err(crate::errno::get());
        }
        Ok(watched
            .into_iter()
            .take(registered)
            .filter(|entry| entry.revents != 0)
            .map(|entry| Ready {
                fd: entry.fd,
                revents: entry.revents,
                source: match entry.fd == self.wake {
                    true => Source::Wake,
                    false => Source::Level,
                },
            })
            .collect())
    }
}

#[cfg(any(target_os = "linux", windows))]
struct EpollBackend {
    epoll: c_int,
    /// A second epoll holding the `EPOLLET` entries, itself watched by
    /// `epoll`: one epoll entry per descriptor cannot be level for one filter
    /// and edge for the other.
    edge: c_int,
    wake: c_int,
    /// Descriptors epoll refuses (regular files), which `poll` watches
    /// instead, with their `POLLIN`/`POLLOUT` interest.
    poll_only: Mutex<HashMap<c_int, i16>>,
}

#[cfg(any(target_os = "linux", windows))]
impl Drop for EpollBackend {
    fn drop(&mut self) {
        // This is the private wakeup descriptor, never the guest-visible
        // kqueue descriptor (which the guest owns and may already have closed).
        forget_waker(self.wake);
        unsafe {
            libc::close(self.wake);
            libc::close(self.edge);
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
impl EpollBackend {
    const WAKE_TOKEN: u64 = u64::MAX;
    /// The token `edge` itself is registered in `epoll` under.
    const EDGE_TOKEN: u64 = u64::MAX - 1;
    /// Set in an `edge` entry's token for a Mach receive socket.
    const PORT_BIT: u64 = 1 << 32;

    fn ctl(epoll: c_int, op: c_int, fd: c_int, events: u32, token: u64) -> Result<(), c_int> {
        let mut event = libc::epoll_event { events, u64: token };
        if unsafe { libc::epoll_ctl(epoll, op, fd, &raw mut event) } < 0 {
            Err(crate::errno::get())
        } else {
            Ok(())
        }
    }

    fn events(interest: i16) -> u32 {
        ((interest & libc::POLLIN != 0) as u32 * libc::EPOLLIN as u32)
            | ((interest & libc::POLLOUT != 0) as u32 * libc::EPOLLOUT as u32)
            | ((interest & libc::POLLRDHUP != 0) as u32 * libc::EPOLLRDHUP as u32)
    }

    /// Whether `fd` has ever had a peer. `SO_PEERNAME` still names it after
    /// the connection ends, where `getpeername` does not, and names nothing
    /// on a socket that was never connected - which this host reports hung up.
    fn had_peer(fd: c_int) -> bool {
        // Zero bytes: the option refuses a buffer longer than the address.
        let mut len: libc::socklen_t = 0;
        let mut unused = 0u8;
        // SAFETY: a zero-length buffer and its length.
        unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERNAME,
                (&raw mut unused).cast(),
                &mut len,
            ) == 0
        }
    }

    /// Move `fd`'s entry in `epoll` from `before` to `after`.
    fn diff(epoll: c_int, fd: c_int, before: i16, after: i16, extra: u32) -> Result<(), c_int> {
        let events = Self::events(after) | extra;
        let result = match (before != 0, after != 0) {
            (false, true) => Self::ctl(epoll, libc::EPOLL_CTL_ADD, fd, events, fd as u64),
            (true, true) => Self::ctl(epoll, libc::EPOLL_CTL_MOD, fd, events, fd as u64),
            (true, false) => Self::ctl(epoll, libc::EPOLL_CTL_DEL, fd, 0, 0),
            (false, false) => Ok(()),
        };
        match result {
            // Closing a watched FD removes it from epoll. Keep Darwin's
            // deletion semantics even if the host has already done that work.
            Err(errno) if after == 0 && matches!(errno, libc::ENOENT | libc::EBADF) => Ok(()),
            other => other,
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
impl ReadinessBackend for EpollBackend {
    fn new() -> Result<(Self, c_int), c_int> {
        let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll < 0 {
            return Err(crate::errno::get());
        }
        let edge = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if edge < 0 {
            let errno = crate::errno::get();
            unsafe { libc::close(epoll) };
            return Err(errno);
        }
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake < 0 {
            let errno = crate::errno::get();
            unsafe {
                libc::close(edge);
                libc::close(epoll);
            }
            return Err(errno);
        }
        // From here `Drop` closes `wake` and `edge`; only the guest-visible
        // epoll needs closing by hand on failure.
        let backend = Self {
            epoll,
            edge,
            wake,
            poll_only: Mutex::new(HashMap::new()),
        };
        let registered = Self::ctl(
            epoll,
            libc::EPOLL_CTL_ADD,
            wake,
            libc::EPOLLIN as u32,
            Self::WAKE_TOKEN,
        )
        .and_then(|()| {
            Self::ctl(
                epoll,
                libc::EPOLL_CTL_ADD,
                edge,
                libc::EPOLLIN as u32,
                Self::EDGE_TOKEN,
            )
        });
        if let Err(errno) = registered {
            drop(backend);
            unsafe { libc::close(epoll) };
            return Err(errno);
        }
        Ok((backend, epoll))
    }

    fn wake(&self) {
        wake_fd(self.wake)
    }
    fn wake_descriptor(&self) -> c_int {
        self.wake
    }
    fn drain_wake(&self) {
        drain_fd(self.wake)
    }

    const EDGE: bool = true;
    const SOCKET_STATE: i16 = libc::POLLRDHUP;

    // FIXME (ACCURACY): a reset is `NOTE_READCLOSED | NOTE_DISCONNECTED`
    // without `NOTE_CONNRESET`, since telling it apart means reading - and
    // clearing - the socket's pending error; and only a hangup wakes a queue,
    // so `NOTE_CONNECTED` is reported alongside another condition, never alone.
    // Darwin's other conditions are its own network stack's and never occur.
    fn socket_conditions(fd: c_int) -> u32 {
        let mut probe = libc::pollfd {
            fd,
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // SAFETY: one `pollfd` this function owns, and no wait.
        if unsafe { libc::poll(&raw mut probe, 1, 0) } < 0 {
            return 0;
        }
        let mut conditions = 0;
        if probe.revents & libc::POLLRDHUP != 0 {
            conditions |= NOTE_READCLOSED;
        }
        if probe.revents & libc::POLLHUP != 0 && Self::had_peer(fd) {
            conditions |= NOTE_WRITECLOSED | NOTE_DISCONNECTED;
        } else {
            // SAFETY: zero is a valid `sockaddr_storage`.
            let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            // SAFETY: a `sockaddr_storage` this function owns, with its size.
            if unsafe { libc::getpeername(fd, (&raw mut addr).cast(), &mut len) } == 0 {
                conditions |= NOTE_CONNECTED;
            }
        }
        conditions
    }

    fn update(&self, fd: c_int, before: Interest, after: Interest) -> Result<(), c_int> {
        if before.edge != after.edge {
            match Self::diff(self.edge, fd, before.edge, after.edge, libc::EPOLLET as u32) {
                // A regular file, which epoll refuses. It is always ready, so
                // it has no edges to report; refused rather than reported
                // once and then never.
                Err(libc::EPERM) => return Err(libc::EINVAL),
                other => other?,
            }
        }
        if before.level == after.level {
            return Ok(());
        }
        let mut poll_only = self.poll_only.lock().unwrap_or_else(|e| e.into_inner());
        if let Entry::Occupied(mut entry) = poll_only.entry(fd) {
            match after.level {
                0 => {
                    entry.remove();
                }
                level => {
                    entry.insert(level);
                }
            }
            return Ok(());
        }
        match Self::diff(self.epoll, fd, before.level, after.level, 0) {
            Err(errno) if before.level == 0 && errno == libc::EPERM => {
                poll_only.insert(fd, after.level);
                Ok(())
            }
            other => other,
        }
    }

    fn watch_port(&self, fd: c_int, watch: bool) -> Result<(), c_int> {
        let token = fd as u64 | Self::PORT_BIT;
        let events = (libc::EPOLLIN | libc::EPOLLET) as u32;
        match watch {
            true => Self::ctl(self.edge, libc::EPOLL_CTL_ADD, fd, events, token),
            false => match Self::ctl(self.edge, libc::EPOLL_CTL_DEL, fd, 0, 0) {
                Err(libc::ENOENT | libc::EBADF) => Ok(()),
                other => other,
            },
        }
    }

    fn wait(
        &self,
        queue: c_int,
        ports: &[c_int],
        capacity: usize,
        timeout: c_int,
    ) -> Result<Vec<Ready>, c_int> {
        let mut result = Vec::new();
        let mut watched = vec![libc::pollfd {
            fd: queue,
            events: libc::POLLIN,
            revents: 0,
        }];
        watched.extend(
            self.poll_only
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(fd, events)| libc::pollfd {
                    fd: *fd,
                    events: *events,
                    revents: 0,
                }),
        );
        if watched.len() == 1 && ports.is_empty() {
            return self.wait_epoll(queue, capacity, timeout);
        }
        let registered = watched.len();
        watched.extend(ports.iter().map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        }));
        if unsafe { libc::poll(watched.as_mut_ptr(), watched.len() as libc::nfds_t, timeout) } < 0 {
            return Err(crate::errno::get());
        }
        for entry in watched[..registered].iter().skip(1) {
            if entry.revents != 0 {
                result.push(Ready {
                    fd: entry.fd,
                    revents: entry.revents,
                    source: Source::Level,
                });
            }
        }
        if watched[0].revents != 0 {
            result.extend(self.wait_epoll(
                queue,
                capacity.saturating_sub(result.len()).max(1),
                0,
            )?);
        }
        Ok(result)
    }
}

#[cfg(any(target_os = "linux", windows))]
impl EpollBackend {
    fn wait_epoll(
        &self,
        queue: c_int,
        capacity: usize,
        timeout: c_int,
    ) -> Result<Vec<Ready>, c_int> {
        // One slot more than the caller wants, so the wakeup or the edge
        // epoll cannot crowd out a ready descriptor.
        let mut result = Vec::new();
        for event in Self::collect(queue, capacity + 1, timeout)? {
            match event.u64 {
                Self::WAKE_TOKEN => result.push(Ready {
                    fd: self.wake,
                    revents: libc::POLLIN,
                    source: Source::Wake,
                }),
                Self::EDGE_TOKEN => {
                    for edge in Self::collect(self.edge, capacity.max(1), 0)? {
                        result.push(Ready {
                            fd: edge.u64 as u32 as c_int,
                            revents: epoll_revents(edge.events),
                            source: match edge.u64 & Self::PORT_BIT != 0 {
                                true => Source::Port,
                                false => Source::Edge,
                            },
                        });
                    }
                }
                token => result.push(Ready {
                    fd: token as c_int,
                    revents: epoll_revents(event.events),
                    source: Source::Level,
                }),
            }
        }
        Ok(result)
    }

    fn collect(
        epoll: c_int,
        capacity: usize,
        timeout: c_int,
    ) -> Result<Vec<libc::epoll_event>, c_int> {
        let mut events = vec![libc::epoll_event { events: 0, u64: 0 }; capacity];
        let count =
            unsafe { libc::epoll_wait(epoll, events.as_mut_ptr(), events.len() as c_int, timeout) };
        if count < 0 {
            return Err(crate::errno::get());
        }
        events.truncate(count as usize);
        Ok(events)
    }
}

#[cfg(any(target_os = "linux", windows))]
fn epoll_revents(events: u32) -> i16 {
    ((events & libc::EPOLLIN as u32 != 0) as i16 * libc::POLLIN)
        | ((events & libc::EPOLLOUT as u32 != 0) as i16 * libc::POLLOUT)
        | ((events & libc::EPOLLERR as u32 != 0) as i16 * libc::POLLERR)
        | ((events & libc::EPOLLHUP as u32 != 0) as i16 * libc::POLLHUP)
        | ((events & libc::EPOLLRDHUP as u32 != 0) as i16 * libc::POLLRDHUP)
}

/// The host's own kqueue. Guest signals are emulated, so `EVFILT_SIGNAL` and
/// `EVFILT_USER` stay in `Queue`; the host queue only answers readiness, and
/// is what the guest holds, so polling it reports watched descriptors.
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
struct KqueueBackend {
    kqueue: c_int,
    /// A pipe rather than `EVFILT_USER`, so a signal handler can wake the
    /// queue with a plain `write` through `WAKER_FDS`.
    wake_read: c_int,
    wake_write: c_int,
    /// What the host's `EVFILT_SIGNAL` has reported, per Darwin signal.
    generated: [std::sync::atomic::AtomicU64; 32],
    /// Write watches the host refused, by descriptor.
    #[cfg(target_os = "freebsd")]
    widowed: Mutex<HashMap<c_int, Widowed>>,
}

/// A pipe end FreeBSD will not watch for writing because its reader is gone.
/// Darwin registers it, and it stays writable with EOF for good, so it is
/// reported without the host: every wait for a plain registration, once for
/// an `EV_CLEAR` one.
#[cfg(target_os = "freebsd")]
struct Widowed {
    edge: bool,
    pending: bool,
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
impl Drop for KqueueBackend {
    fn drop(&mut self) {
        // The host queue is the guest-visible descriptor and the guest's to
        // close; only the private pipe is ours.
        forget_waker(self.wake_write);
        unsafe {
            libc::close(self.wake_read);
            libc::close(self.wake_write);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
impl KqueueBackend {
    /// The `udata` each host registration carries, so a reported event says
    /// which kind of registration it came from.
    const WAKE_TOKEN: usize = usize::MAX;
    const LEVEL_TOKEN: usize = 0;
    const EDGE_TOKEN: usize = 1;
    const PORT_TOKEN: usize = 2;
    const SIGNAL_TOKEN: usize = 3;

    /// What the widowed write watches report now, consuming each edge.
    #[cfg(target_os = "freebsd")]
    fn take_widowed(&self) -> Vec<Ready> {
        let mut widowed = self.widowed.lock().unwrap_or_else(|e| e.into_inner());
        widowed
            .iter_mut()
            .filter_map(|(fd, watch)| {
                (!watch.edge || std::mem::take(&mut watch.pending)).then(|| Ready {
                    fd: *fd,
                    revents: libc::POLLOUT | libc::POLLHUP,
                    source: match watch.edge {
                        true => Source::Edge,
                        false => Source::Level,
                    },
                })
            })
            .collect()
    }

    fn change(&self, fd: c_int, filter: i16, flags: u16, token: usize) -> Result<(), c_int> {
        let change = host_kevent(fd as usize, filter, flags, token);
        let result = unsafe {
            libc::kevent(
                self.kqueue,
                &raw const change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if result < 0 {
            Err(crate::errno::get())
        } else {
            Ok(())
        }
    }
}

/// A host `kevent` for `ident`'s `filter`, carrying `token` as its `udata`.
/// The host's `struct kevent` has more fields on some hosts than others.
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn host_kevent(ident: usize, filter: i16, flags: u16, token: usize) -> libc::kevent {
    // SAFETY: zero is a valid `kevent`; the fields that matter are set below.
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    event.ident = ident;
    event.filter = filter;
    event.flags = flags;
    event.udata = token as *mut c_void;
    event
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn cloexec_nonblocking(fd: c_int) -> Result<(), c_int> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0
            || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0
            || libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
        {
            return Err(crate::errno::get());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
impl ReadinessBackend for KqueueBackend {
    fn new() -> Result<(Self, c_int), c_int> {
        let kqueue = unsafe { libc::kqueue() };
        if kqueue < 0 {
            return Err(crate::errno::get());
        }
        let mut ends = [0 as c_int; 2];
        if unsafe { libc::pipe(ends.as_mut_ptr()) } < 0 {
            let errno = crate::errno::get();
            unsafe { libc::close(kqueue) };
            return Err(errno);
        }
        // From here `Drop` closes the pipe; only the queue needs closing by
        // hand on failure.
        let backend = Self {
            kqueue,
            wake_read: ends[0],
            wake_write: ends[1],
            generated: [const { std::sync::atomic::AtomicU64::new(0) }; 32],
            #[cfg(target_os = "freebsd")]
            widowed: Mutex::new(HashMap::new()),
        };
        let wake = host_kevent(
            backend.wake_read as usize,
            libc::EVFILT_READ,
            libc::EV_ADD,
            Self::WAKE_TOKEN,
        );
        // `O_NONBLOCK` on a kqueue is `ENOTTY`, and it is never read directly.
        let cloexec = match unsafe { libc::fcntl(kqueue, libc::F_SETFD, libc::FD_CLOEXEC) } {
            0 => Ok(()),
            _ => Err(crate::errno::get()),
        };
        let registered = cloexec
            .and_then(|()| cloexec_nonblocking(backend.wake_read))
            .and_then(|()| cloexec_nonblocking(backend.wake_write))
            .and_then(|()| {
                let result = unsafe {
                    libc::kevent(
                        kqueue,
                        &raw const wake,
                        1,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null(),
                    )
                };
                if result < 0 {
                    Err(crate::errno::get())
                } else {
                    Ok(())
                }
            });
        if let Err(errno) = registered {
            drop(backend);
            unsafe { libc::close(kqueue) };
            return Err(errno);
        }
        Ok((backend, kqueue))
    }

    fn wake(&self) {
        wake_fd(self.wake_write)
    }
    fn wake_descriptor(&self) -> c_int {
        self.wake_write
    }
    fn drain_wake(&self) {
        drain_fd(self.wake_read)
    }

    const EDGE: bool = true;

    fn update(&self, fd: c_int, before: Interest, after: Interest) -> Result<(), c_int> {
        /// `None` for unwatched, else whether the filter is edge-triggered.
        fn mode(interest: Interest, bit: i16) -> Option<bool> {
            match (interest.edge & bit != 0, interest.level & bit != 0) {
                (true, _) => Some(true),
                (false, true) => Some(false),
                (false, false) => None,
            }
        }
        for (bit, filter) in [
            (libc::POLLIN, libc::EVFILT_READ),
            (libc::POLLOUT, libc::EVFILT_WRITE),
        ] {
            let (was, now) = (mode(before, bit), mode(after, bit));
            if was == now {
                continue;
            }
            // Deleted and added again rather than modified, so the host
            // re-reads `EV_CLEAR` and the token rather than keeping the old.
            if was.is_some() {
                #[cfg(target_os = "freebsd")]
                if filter == libc::EVFILT_WRITE {
                    self.widowed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&fd);
                }
                // Closing a watched descriptor removes its filters. Keep
                // Darwin's deletion semantics even if the host already has.
                match self.change(fd, filter, libc::EV_DELETE, 0) {
                    Err(errno) if !matches!(errno, libc::ENOENT | libc::EBADF) => {
                        return Err(errno);
                    }
                    _ => {}
                }
            }
            if let Some(edge) = now {
                let (flags, token) = match edge {
                    true => (libc::EV_ADD | libc::EV_CLEAR, Self::EDGE_TOKEN),
                    false => (libc::EV_ADD, Self::LEVEL_TOKEN),
                };
                match self.change(fd, filter, flags, token) {
                    #[cfg(target_os = "freebsd")]
                    Err(libc::EPIPE) if filter == libc::EVFILT_WRITE => {
                        let widowed = Widowed {
                            edge,
                            pending: true,
                        };
                        self.widowed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(fd, widowed);
                        self.wake();
                    }
                    other => other?,
                }
            }
        }
        Ok(())
    }

    fn watch_port(&self, fd: c_int, watch: bool) -> Result<(), c_int> {
        match watch {
            true => self.change(
                fd,
                libc::EVFILT_READ,
                libc::EV_ADD | libc::EV_CLEAR,
                Self::PORT_TOKEN,
            ),
            false => match self.change(fd, libc::EVFILT_READ, libc::EV_DELETE, 0) {
                Err(libc::ENOENT | libc::EBADF) => Ok(()),
                other => other,
            },
        }
    }

    /// The host's own `EVFILT_SIGNAL`, which fires as Darwin's does: when a
    /// signal is sent to the process, whether it is blocked or ignored.
    fn watch_signal(&self, darwin: i32, watch: bool) -> Result<(), c_int> {
        let host = crate::signal::signal_to_host(darwin).ok_or(libc::EINVAL)?;
        match watch {
            true => self.change(host, libc::EVFILT_SIGNAL, libc::EV_ADD, Self::SIGNAL_TOKEN),
            false => match self.change(host, libc::EVFILT_SIGNAL, libc::EV_DELETE, 0) {
                Err(libc::ENOENT) => Ok(()),
                other => other,
            },
        }
    }

    fn signals(&self, darwin: i32) -> u64 {
        self.generated[darwin as usize & 31].load(Ordering::Acquire)
    }

    fn wait(
        &self,
        queue: c_int,
        ports: &[c_int],
        capacity: usize,
        mut timeout: c_int,
    ) -> Result<Vec<Ready>, c_int> {
        #[cfg(target_os = "freebsd")]
        let widowed = self.take_widowed();
        #[cfg(target_os = "freebsd")]
        if !widowed.is_empty() {
            timeout = 0;
        }
        // The ports' sockets are not in the host queue (a port set's members
        // can change under a registration), so wait on both with `poll` - a
        // kqueue descriptor polls readable while it has events - and then
        // collect from the host queue without waiting.
        if !ports.is_empty() && timeout != 0 {
            let mut watched: Vec<libc::pollfd> = std::iter::once(queue)
                .chain(ports.iter().copied())
                .map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            if unsafe { libc::poll(watched.as_mut_ptr(), watched.len() as libc::nfds_t, timeout) }
                < 0
            {
                return Err(crate::errno::get());
            }
            timeout = 0;
        }
        let wait = libc::timespec {
            tv_sec: (timeout / 1000) as libc::time_t,
            tv_nsec: (timeout % 1000) as libc::c_long * 1_000_000,
        };
        let timeout = match timeout < 0 {
            true => std::ptr::null(),
            false => &raw const wait,
        };
        // One slot more than the caller wants, so the wakeup cannot crowd
        // out a ready descriptor.
        let mut events = vec![host_kevent(0, 0, 0, 0); capacity + 1];
        let count = unsafe {
            libc::kevent(
                queue,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as c_int,
                timeout,
            )
        };
        if count < 0 {
            return Err(crate::errno::get());
        }
        // The host reports each filter on its own; `kevent` matches every
        // registration on a descriptor against one entry, so fold them.
        #[cfg(target_os = "freebsd")]
        let mut result = widowed;
        #[cfg(not(target_os = "freebsd"))]
        let mut result: Vec<Ready> = Vec::new();
        for event in events.iter().take(count as usize) {
            if event.udata as usize == Self::SIGNAL_TOKEN {
                if let Some(darwin) = crate::signal::signal_from_host(event.ident as c_int) {
                    self.generated[darwin as usize & 31]
                        .fetch_add(event.data as u64, Ordering::AcqRel);
                }
                continue;
            }
            let source = match event.udata as usize {
                Self::WAKE_TOKEN => Source::Wake,
                Self::EDGE_TOKEN => Source::Edge,
                Self::PORT_TOKEN => Source::Port,
                _ => Source::Level,
            };
            let fd = event.ident as c_int;
            let mut revents = match event.filter {
                libc::EVFILT_READ => libc::POLLIN,
                libc::EVFILT_WRITE => libc::POLLOUT,
                _ => 0,
            };
            if event.flags & libc::EV_EOF != 0 {
                revents |= libc::POLLHUP;
            }
            if event.flags & libc::EV_ERROR != 0 {
                revents = match event.data as c_int {
                    libc::EBADF => libc::POLLNVAL,
                    _ => libc::POLLERR,
                };
            }
            match result
                .iter_mut()
                .find(|r| source != Source::Wake && r.source == source && r.fd == fd)
            {
                Some(existing) => existing.revents |= revents,
                None => result.push(Ready {
                    fd,
                    revents,
                    source,
                }),
            }
        }
        Ok(result)
    }
}

#[cfg(any(target_os = "linux", windows))]
type SelectedBackend = EpollBackend;
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
type SelectedBackend = KqueueBackend;
#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "freebsd"
)))]
type SelectedBackend = PollBackend;

fn queues() -> &'static Mutex<HashMap<c_int, Arc<Mutex<Queue<SelectedBackend>>>>> {
    #[dynamic]
    static QUEUES: Mutex<HashMap<c_int, Arc<Mutex<Queue<SelectedBackend>>>>> = Default::default();
    &QUEUES
}

fn queue_of(fd: c_int) -> Option<Arc<Mutex<Queue<SelectedBackend>>>> {
    queues()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&fd)
        .cloned()
}

/// `int kqueue(void)`
pub extern "C" fn kqueue() -> c_int {
    let Ok((backend, fd)) = SelectedBackend::new() else {
        return -1;
    };
    // A queue still under this number lost its descriptor to a close that
    // bypassed Darwin's `close`, so it is gone.
    queues()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(fd, Arc::new(Mutex::new(Queue::new(backend))));
    fd
}

/// A kqueue descriptor was duplicated: `to` now names the queue `from` does,
/// and no longer whatever it named before.
pub fn duplicate(from: c_int, to: c_int) {
    if from == to {
        return;
    }
    let replaced = {
        let mut map = queues().lock().unwrap_or_else(|e| e.into_inner());
        match map.get(&from).cloned() {
            Some(queue) => map.insert(to, queue),
            None => map.remove(&to),
        }
    };
    // Outside the table lock: the last reference tears the backend down.
    drop(replaced);
}

/// `fd` is closing, so the queue it named loses that descriptor.
pub fn forget(fd: c_int) {
    let removed = queues()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&fd);
    // Outside the table lock, as in `duplicate`.
    drop(removed);
}

/// Wake a `kevent` blocked on `queue`.
fn wake_fd(queue: c_int) {
    let one: u64 = 1;
    // SAFETY: an eventfd or non-blocking pipe this module created, and eight
    // bytes to write. A full pipe is already a pending wakeup.
    unsafe { libc::write(queue, (&raw const one).cast::<c_void>(), size_of::<u64>()) };
}

/// The wakeup descriptors of queues that watch signals. A signal handler may
/// take no lock, so this is a fixed table it can scan.
const WAKERS: usize = 64;
static WAKER_FDS: [AtomicI32; WAKERS] = [const { AtomicI32::new(-1) }; WAKERS];

fn register_waker(fd: c_int) -> Result<(), c_int> {
    if WAKER_FDS
        .iter()
        .any(|slot| slot.load(Ordering::Acquire) == fd)
    {
        return Ok(());
    }
    for slot in &WAKER_FDS {
        if slot
            .compare_exchange(-1, fd, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Ok(());
        }
    }
    Err(libc::ENOMEM)
}

/// Before the descriptor closes, so its number is not written once it names
/// something else.
fn forget_waker(fd: c_int) {
    for slot in &WAKER_FDS {
        let _ = slot.compare_exchange(fd, -1, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Stop waking `state` for signals once it watches none, so the table does
/// not fill with queues that only ever watched one briefly.
fn release_signal_waker<B: ReadinessBackend>(state: &Queue<B>) {
    if of_filter(&state.registrations, EVFILT_SIGNAL)
        .next()
        .is_none()
    {
        forget_waker(state.backend.wake_descriptor());
    }
}

/// A watched signal arrived: wake every queue that watches signals, and let
/// each decide whether it is theirs. Async-signal-safe.
pub(crate) fn signalled() {
    for slot in &WAKER_FDS {
        let fd = slot.load(Ordering::Acquire);
        if fd >= 0 {
            wake_fd(fd);
        }
    }
}

/// Drain the wakeup channel, which is level-triggered and would otherwise
/// return from every later `poll` at once.
fn drain_fd(queue: c_int) {
    let mut value: u64 = 0;
    // SAFETY: as [`wake`]; the descriptor is non-blocking, so this ends with
    // `EAGAIN` rather than waiting.
    while unsafe { libc::read(queue, (&raw mut value).cast::<c_void>(), size_of::<u64>()) } > 0 {}
}

/// Apply one change, answering with the `errno` it failed with.
///
/// The number is **Darwin's**: it reaches the guest as an `EV_ERROR` event's
/// `data`, which is a value rather than the `errno` slot, so nothing later
/// translates it.
fn apply<B: ReadinessBackend>(state: &mut Queue<B>, change: &Kevent) -> Result<(), c_int> {
    let sourced = sources::FILTERS.contains(&change.filter);
    if !sourced
        && !matches!(
            change.filter,
            EVFILT_READ
                | EVFILT_WRITE
                | EVFILT_USER
                | EVFILT_SIGNAL
                | EVFILT_MACHPORT
                | EVFILT_SOCK
        )
        || (change.filter == EVFILT_SOCK && B::SOCKET_STATE == 0)
    {
        return Err(crate::errno::from_host(libc::EINVAL));
    }
    let key = (change.filter, change.ident);

    if change.flags & EV_DELETE != 0 {
        if !state.registrations.contains_key(&key) {
            return Err(crate::errno::from_host(libc::ENOENT));
        }
        set_registration(state, key, None)?;
        drop_source(state, key);
        if change.filter == EVFILT_USER && state.triggered_set.remove(&change.ident) {
            state.triggered.retain(|ident| *ident != change.ident);
        }
        if change.filter == EVFILT_SIGNAL {
            let _ = state.backend.watch_signal(change.ident as i32, false);
            release_signal_waker(state);
        }
        return Ok(());
    }

    if change.flags & EV_ADD != 0
        && change.flags & EV_CLEAR != 0
        && matches!(change.filter, EVFILT_READ | EVFILT_WRITE | EVFILT_MACHPORT)
        && !B::EDGE
    {
        return Err(crate::errno::from_host(libc::EINVAL));
    }

    if sourced {
        return apply_source(state, change);
    }

    let existing = state.registrations.get(&key).copied();
    let next = if change.flags & EV_ADD != 0 {
        // A readiness filter names a descriptor, and one that is not open is
        // `EBADF` at registration rather than at the first `poll` - which is
        // where BSD reports it, and the only place a caller looks.
        let mut seen = 0;
        if change.filter == EVFILT_SIGNAL {
            let darwin =
                i32::try_from(change.ident).map_err(|_| crate::errno::from_host(libc::EINVAL))?;
            seen = match existing {
                Some(existing) => existing.seen,
                None => {
                    state
                        .backend
                        .watch_signal(darwin, true)
                        .map_err(crate::errno::from_host)?;
                    state.backend.signals(darwin)
                }
            };
        } else if change.filter == EVFILT_MACHPORT {
            let name =
                Name::try_from(change.ident).map_err(|_| crate::errno::from_host(libc::EINVAL))?;
            if space::receiver(name).is_none() && space::members(name).is_none() {
                return Err(crate::errno::from_host(libc::EINVAL));
            }
        } else if change.filter != EVFILT_USER {
            let fd =
                c_int::try_from(change.ident).map_err(|_| crate::errno::from_host(libc::EBADF))?;
            if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
                return Err(crate::errno::from_host(crate::errno::get()));
            }
            if change.filter == EVFILT_SOCK {
                // SAFETY: zero is a valid `stat`, which `fstat` overwrites.
                let mut status: libc::stat = unsafe { std::mem::zeroed() };
                let is_socket = unsafe { libc::fstat(fd, &raw mut status) } == 0
                    && status.st_mode & libc::S_IFMT == libc::S_IFSOCK;
                if !is_socket {
                    return Err(crate::errno::from_host(libc::EINVAL));
                }
                seen = existing.map_or(0, |existing| existing.seen);
            }
        }
        Registration {
            ident: change.ident,
            filter: change.filter,
            flags: change.flags,
            fflags: change.fflags,
            udata: change.udata,
            enabled: change.flags & EV_DISABLE == 0,
            seen,
            ext: [0; 2],
        }
    } else {
        let Some(mut registration) = existing else {
            return Err(crate::errno::from_host(libc::ENOENT));
        };
        if change.flags & EV_ENABLE != 0 {
            registration.enabled = true;
        }
        if change.flags & EV_DISABLE != 0 {
            registration.enabled = false;
        }
        registration
    };

    set_registration(state, key, Some(next))?;
    if change.filter == EVFILT_MACHPORT
        && let Err(errno) = sync_ports(&mut state.port_watch, &*state.backend, &state.registrations)
    {
        put(&mut state.registrations, key, existing);
        return Err(errno);
    }
    if change.filter == EVFILT_USER
        && change.fflags & NOTE_TRIGGER != 0
        && next.enabled
        && state.triggered_set.insert(change.ident)
    {
        state.triggered.push_back(change.ident);
        state.backend.wake();
    }
    Ok(())
}

/// `apply` for a filter whose registration owns a host object.
fn apply_source<B: ReadinessBackend>(state: &mut Queue<B>, change: &Kevent) -> Result<(), c_int> {
    let key = (change.filter, change.ident);
    let Some(existing) = state.registrations.get(&key).copied() else {
        if change.flags & EV_ADD == 0 {
            return Err(crate::errno::from_host(libc::ENOENT));
        }
        let source = sources::Source::open(change).map_err(crate::errno::from_host)?;
        return watch_source(state, change, source);
    };
    if change.flags & EV_ADD == 0 {
        let mut registration = existing;
        if change.flags & EV_ENABLE != 0 {
            registration.enabled = true;
        }
        if change.flags & EV_DISABLE != 0 {
            registration.enabled = false;
        }
        put(&mut state.registrations, key, Some(registration));
        return Ok(());
    }
    let replacement = match state.sources.get_mut(&key) {
        Some(source) => source.touch(change).map_err(crate::errno::from_host)?,
        None => None,
    };
    match replacement {
        Some(source) => watch_source(state, change, source),
        None => {
            let forced = state.sources.get(&key).map_or(0, |s| s.forced_flags());
            put(
                &mut state.registrations,
                key,
                Some(registration(change, forced)),
            );
            Ok(())
        }
    }
}

/// What `change` registers, with the `flags` its filter forces on it.
fn registration(change: &Kevent, forced: u16) -> Registration {
    Registration {
        ident: change.ident,
        filter: change.filter,
        flags: change.flags | forced,
        fflags: change.fflags,
        udata: change.udata,
        enabled: change.flags & EV_DISABLE == 0,
        seen: 0,
        ext: [0; 2],
    }
}

/// Register `source` for `change`, replacing and unwatching any source the
/// registration had.
fn watch_source<B: ReadinessBackend>(
    state: &mut Queue<B>,
    change: &Kevent,
    source: sources::Source,
) -> Result<(), c_int> {
    let key = (change.filter, change.ident);
    state
        .backend
        .watch_port(source.fd(), true)
        .map_err(crate::errno::from_host)?;
    let forced = source.forced_flags();
    drop_source(state, key);
    state.sources.insert(key, source);
    put(
        &mut state.registrations,
        key,
        Some(registration(change, forced)),
    );
    Ok(())
}

/// Stop watching, and close, the host object behind `key`'s registration.
fn drop_source<B: ReadinessBackend>(state: &mut Queue<B>, key: (i16, usize)) {
    if let Some(source) = state.sources.remove(&key) {
        let _ = state.backend.watch_port(source.fd(), false);
    }
}

/// Store `value` under `key`, or remove the entry for `None`; the previous one.
fn put(
    registrations: &mut Registrations,
    key: (i16, usize),
    value: Option<Registration>,
) -> Option<Registration> {
    match value {
        Some(registration) => registrations.insert(key, registration),
        None => registrations.remove(&key),
    }
}

/// `put`, and move the backend's interest in the registration's descriptor
/// with it. A refusal from the backend leaves the entry as it was, so a
/// failed change has no effect.
fn set_registration<B: ReadinessBackend>(
    state: &mut Queue<B>,
    key: (i16, usize),
    value: Option<Registration>,
) -> Result<Option<Registration>, c_int> {
    let (filter, ident) = key;
    if !READINESS_FILTERS.contains(&filter) {
        return Ok(put(&mut state.registrations, key, value));
    }
    let fd = c_int::try_from(ident).map_err(|_| crate::errno::from_host(libc::EBADF))?;
    let before = interest_for::<B>(&state.registrations, fd);
    let previous = put(&mut state.registrations, key, value);
    let after = interest_for::<B>(&state.registrations, fd);
    if let Err(errno) = state.backend.update(fd, before, after) {
        put(&mut state.registrations, key, previous);
        return Err(crate::errno::from_host(errno));
    }
    Ok(previous)
}

/// Whether a registration is answered from the backend's edges. Darwin reports
/// each `EVFILT_SOCK` condition once, with or without `EV_CLEAR`.
fn edge_triggered(registration: &Registration) -> bool {
    registration.flags & EV_CLEAR != 0 || registration.filter == EVFILT_SOCK
}

/// The enabled registrations watching descriptor `fd`'s readiness.
fn watching(registrations: &Registrations, fd: c_int) -> impl Iterator<Item = &Registration> {
    READINESS_FILTERS
        .iter()
        .filter_map(move |filter| registrations.get(&(*filter, fd as usize)))
        .filter(|registration| registration.enabled)
}

fn interest_for<B: ReadinessBackend>(registrations: &Registrations, fd: c_int) -> Interest {
    watching(registrations, fd).fold(Interest::default(), |mut interest, registration| {
        let bit = match registration.filter {
            EVFILT_READ => libc::POLLIN,
            EVFILT_WRITE => libc::POLLOUT,
            EVFILT_SOCK => B::SOCKET_STATE,
            _ => 0,
        };
        match edge_triggered(registration) {
            true => interest.edge |= bit,
            false => interest.level |= bit,
        }
        interest
    })
}

/// Point the backend's port watches at the receive rights the enabled
/// `EV_CLEAR` `EVFILT_MACHPORT` registrations name now.
///
/// Run after every change to one of them, so a re-enabled registration is
/// watched afresh - which reports a message already waiting, as Darwin's
/// `EV_ENABLE` does - and before every wait, since a port set's members
/// change without telling the queue.
fn sync_ports<B: ReadinessBackend>(
    watch: &mut HashMap<c_int, Arc<Receiver>>,
    backend: &B,
    registrations: &Registrations,
) -> Result<(), c_int> {
    let wanted: HashMap<c_int, Arc<Receiver>> = of_filter(registrations, EVFILT_MACHPORT)
        .filter(|r| r.enabled && r.flags & EV_CLEAR != 0)
        .flat_map(|r| receivers(r.ident as Name))
        .map(|(_, port)| (port.fd(), port))
        .collect();
    // Removed while `watch` still holds the receiver, so the descriptor named
    // is still the socket that was watched.
    watch.retain(|fd, port| {
        let keep = wanted
            .get(fd)
            .is_some_and(|wanted| Arc::ptr_eq(wanted, port));
        if !keep {
            let _ = backend.watch_port(*fd, false);
        }
        keep
    });
    for (fd, port) in wanted {
        if watch.contains_key(&fd) {
            continue;
        }
        backend
            .watch_port(fd, true)
            .map_err(crate::errno::from_host)?;
        watch.insert(fd, port);
    }
    Ok(())
}

/// The `poll` timeout in milliseconds, or -1 for "wait forever".
///
/// Rounded **up**: a caller asking for half a millisecond asked to wait, and a
/// zero here would make its wait a poll.
fn timeout_ms(timeout: *const libc::timespec) -> Result<c_int, c_int> {
    // SAFETY: null or the caller's `struct timespec`, whose layout is the same
    // two 64-bit words on both platforms.
    let Some(timeout) = (unsafe { timeout.as_ref() }) else {
        return Ok(-1);
    };
    if timeout.tv_sec < 0 || !(0..1_000_000_000).contains(&timeout.tv_nsec) {
        return Err(crate::errno::from_host(libc::EINVAL));
    }
    let ms = (timeout.tv_sec as i64)
        .saturating_mul(1000)
        .saturating_add((timeout.tv_nsec as i64 + 999_999) / 1_000_000);
    Ok(ms.min(c_int::MAX as i64) as c_int)
}

/// What is left of a wait until `deadline`, in `poll`'s milliseconds: `-1`
/// for no deadline.
fn remaining_ms(deadline: Option<Instant>) -> c_int {
    let Some(deadline) = deadline else {
        return -1;
    };
    let left = deadline.saturating_duration_since(Instant::now());
    // Rounded up, as `timeout_ms` does: never back before the deadline.
    const NANOS_PER_MS: u128 = 1_000_000;
    left.as_nanos()
        .div_ceil(NANOS_PER_MS)
        .min(c_int::MAX as u128) as c_int
}

/// How many bytes can be read from `fd`, which is what `EVFILT_READ` reports as
/// its `data` and what a caller sizes its next read from.
fn readable_bytes(fd: c_int) -> isize {
    let mut bytes: c_int = 0;
    // SAFETY: `FIONREAD` writes one `int` through the pointer it is given.
    match unsafe { libc::ioctl(fd, libc::FIONREAD, &raw mut bytes) } {
        0 => bytes as isize,
        _ => 0,
    }
}

/// What `kevent` and `kevent64` share: apply `changes`, then wait as `timeout`
/// says for up to `capacity` events. Fails with a host errno.
///
/// `errors_only` is `KEVENT_FLAG_ERROR_EVENTS`: report the changes' errors
/// and receipts, and never wait.
fn run(
    queue: c_int,
    changes: &[Kevent64],
    capacity: usize,
    timeout: *const libc::timespec,
    errors_only: bool,
) -> Result<Vec<Kevent64>, c_int> {
    let Some(state) = queue_of(queue) else {
        return Err(libc::EBADF);
    };
    // Grown as events arrive: `nevents` is only how much room the caller has,
    // and reserving all of it up front would abort on a large one.
    let mut out: Vec<Kevent64> = Vec::new();

    {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut unreported = None;
        for change in changes {
            let failure = apply(&mut state, &narrow(change)).err();
            if failure.is_none()
                && change.flags & EV_ADD != 0
                && let Some(registration) = state
                    .registrations
                    .get_mut(&(change.filter, change.ident as usize))
            {
                registration.ext = change.ext;
            }
            // A failed change is an `EV_ERROR` event while there is room for
            // one, and the batch goes on; only a failure with nowhere to go
            // fails the call. `EV_RECEIPT` asks for that event on success too,
            // which is how a caller finds out which change was rejected.
            if failure.is_none() && change.flags & EV_RECEIPT == 0 {
                continue;
            }
            if out.len() < capacity {
                out.push(Kevent64 {
                    flags: change.flags | EV_ERROR,
                    data: failure.unwrap_or(0).into(),
                    ..*change
                });
            } else if failure.is_some() {
                unreported = failure;
            }
        }
        if let Some(errno) = unreported {
            return Err(crate::errno::to_host(errno));
        }
    }
    if capacity == 0 || !out.is_empty() || errors_only {
        return Ok(out);
    }

    let deadline = match timeout_ms(timeout) {
        Ok(-1) => None,
        Ok(ms) => Some(Instant::now() + Duration::from_millis(ms as u64)),
        Err(errno) => return Err(crate::errno::to_host(errno)),
    };
    // A wakeup can find nothing to report (a signal another registration
    // watches, or one already collected); Darwin returns empty only once the
    // timeout has run out.
    loop {
        // Held for the whole wait so no socket closes, and its number is reused,
        // while `poll` watches it.
        let ports = {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            let state = &mut *state;
            if let Err(errno) =
                sync_ports(&mut state.port_watch, &*state.backend, &state.registrations)
            {
                return Err(crate::errno::to_host(errno));
            }
            watched_ports(&state.registrations)
        };
        let triggered = {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            collect_sources(&mut state);
            !state.triggered.is_empty()
                || signals_pending(&state)
                || sources_pending(&state)
                || ports.iter().any(|port| port.ready())
        };
        // Something is already waiting, so this is a collection rather than a wait.
        let wait = match triggered {
            true => 0,
            false => remaining_ms(deadline),
        };
        let ready = {
            let state = state.lock().unwrap_or_else(|e| e.into_inner());
            let backend = Arc::clone(&state.backend);
            drop(state);
            let port_fds: Vec<c_int> = ports.iter().map(|port| port.fd()).collect();
            // The host queue keeps what one wait leaves unread, so a huge
            // `nevents` need not size the host buffer.
            let batch = capacity.min(HOST_WAIT_BATCH);
            match backend.wait(queue, &port_fds, batch, wait) {
                Ok(ready) => ready,
                Err(errno) => return Err(errno),
            }
        };

        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if ready.iter().any(|entry| entry.source == Source::Wake) {
            state.backend.drain_wake();
        }

        // The user events first: a program triggers one to be told to stop, and a
        // busy descriptor must not keep that behind it.
        while out.len() < capacity {
            let Some(ident) = state.triggered.pop_front() else {
                break;
            };
            state.triggered_set.remove(&ident);
            if let Some(registration) = state.registrations.get(&(EVFILT_USER, ident))
                && registration.enabled
            {
                out.push(registration.fired64(registration.fired()));
            }
        }

        let signals: Vec<(i16, usize)> = of_filter(&state.registrations, EVFILT_SIGNAL)
            .map(|r| (r.filter, r.ident))
            .collect();
        for key in signals {
            if out.len() == capacity {
                break;
            }
            let count = state.backend.signals(key.1 as i32);
            let Some(registration) = state.registrations.get_mut(&key) else {
                continue;
            };
            if !registration.enabled || count <= registration.seen {
                continue;
            }
            let mut event = registration.fired();
            event.data = (count - registration.seen) as isize;
            registration.seen = count;
            out.push(registration.fired64(event));
            let (ident, flags) = (registration.ident, registration.flags);
            if flags & EV_ONESHOT != 0 {
                state.registrations.remove(&key);
                let _ = state.backend.watch_signal(ident as i32, false);
                release_signal_waker(&state);
            } else if flags & EV_DISPATCH != 0 {
                registration.enabled = false;
            }
        }

        let machports: Vec<(i16, usize)> = of_filter(&state.registrations, EVFILT_MACHPORT)
            .map(|r| (r.filter, r.ident))
            .collect();
        for key in machports {
            if out.len() == capacity {
                break;
            }
            let Some(registration) = state.registrations.get_mut(&key) else {
                continue;
            };
            // An `EV_CLEAR` registration fires on an arrival, from the backend.
            if !registration.enabled || registration.flags & EV_CLEAR != 0 {
                continue;
            }
            // Darwin names the member the message waits on, not the set.
            let Some(member) = receivers(registration.ident as Name)
                .into_iter()
                .find(|(_, port)| port.ready())
                .map(|(name, _)| name)
            else {
                continue;
            };
            let Some(event) = port_event(registration, member) else {
                continue;
            };
            out.push(event);
            if registration.flags & EV_DISPATCH != 0 {
                registration.enabled = false;
            }
            if registration.flags & EV_ONESHOT != 0 {
                state.registrations.remove(&key);
            }
        }

        let mut ports_changed = false;
        for entry in &ready {
            if out.len() == capacity || entry.source != Source::Port {
                continue;
            }
            let Some(port) = state.port_watch.get(&entry.fd).cloned() else {
                continue;
            };
            let firing: Vec<Registration> = of_filter(&state.registrations, EVFILT_MACHPORT)
                .filter(|r| r.enabled && r.flags & EV_CLEAR != 0)
                .copied()
                .collect();
            for registration in firing {
                let key = (registration.filter, registration.ident);
                if out.len() == capacity {
                    break;
                }
                let Some(member) = receivers(registration.ident as Name)
                    .into_iter()
                    .find(|(_, member)| Arc::ptr_eq(member, &port))
                    .map(|(name, _)| name)
                else {
                    continue;
                };
                let Some(event) = port_event(&registration, member) else {
                    continue;
                };
                out.push(event);
                if registration.flags & EV_ONESHOT != 0 {
                    state.registrations.remove(&key);
                    ports_changed = true;
                } else if registration.flags & EV_DISPATCH != 0 {
                    if let Some(registration) = state.registrations.get_mut(&key) {
                        registration.enabled = false;
                    }
                    ports_changed = true;
                }
            }
        }
        if ports_changed {
            let state = &mut *state;
            let _ = sync_ports(&mut state.port_watch, &*state.backend, &state.registrations);
        }

        collect_sources(&mut state);
        let mut sourced: Vec<(i16, usize)> = state.sources.keys().copied().collect();
        sourced.sort_unstable();
        for key in sourced {
            if out.len() == capacity {
                break;
            }
            let Some(registration) = state.registrations.get(&key).copied() else {
                continue;
            };
            if !registration.enabled {
                continue;
            }
            let Some(event) = state
                .sources
                .get_mut(&key)
                .and_then(|source| source.take(registration.fired(), registration.flags))
            else {
                continue;
            };
            out.push(registration.fired64(event));
            if (registration.flags | event.flags) & EV_ONESHOT != 0 {
                state.registrations.remove(&key);
                drop_source(&mut state, key);
            } else if registration.flags & EV_DISPATCH != 0
                && let Some(registration) = state.registrations.get_mut(&key)
            {
                registration.enabled = false;
            }
        }

        for entry in ready {
            if out.len() == capacity || entry.revents == 0 {
                continue;
            }
            // A level entry answers the plain registrations on the descriptor and
            // an edge entry the `EV_CLEAR` ones, so a hangup the level side keeps
            // reporting does not re-fire an edge registration.
            let edge = match entry.source {
                Source::Level => false,
                Source::Edge => true,
                Source::Wake | Source::Port => continue,
            };
            let firing: Vec<Registration> = watching(&state.registrations, entry.fd)
                .filter(|r| edge_triggered(r) == edge)
                .copied()
                .collect();
            for registration in firing {
                let key = (registration.filter, registration.ident);
                if out.len() == capacity {
                    break;
                }
                let mut event = registration.fired();
                if registration.filter == EVFILT_SOCK {
                    let now = SelectedBackend::socket_conditions(entry.fd);
                    let reported = now & registration.fflags;
                    if reported as u64 & !registration.seen == 0 {
                        continue;
                    }
                    if let Some(registration) = state.registrations.get_mut(&key) {
                        registration.seen |= reported as u64;
                    }
                    event.fflags = reported;
                    event.data = match now {
                        now if now & NOTE_DISCONNECTED != 0 => SOCKEV_DISCONNECTED,
                        now if now & NOTE_CONNECTED != 0 => SOCKEV_CONNECTED,
                        _ => 0,
                    };
                } else {
                    let wanted = match registration.filter {
                        EVFILT_READ => libc::POLLIN,
                        EVFILT_WRITE => libc::POLLOUT,
                        _ => continue,
                    };
                    // The three conditions `poll` reports whether or not they were
                    // asked for. A hangup or an error is readiness as far as kqueue
                    // is concerned - the read that follows is what reports it.
                    if entry.revents & (wanted | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)
                        == 0
                    {
                        continue;
                    }
                    if entry.revents & libc::POLLNVAL != 0 {
                        event.flags |= EV_ERROR;
                        event.data = crate::errno::from_host(libc::EBADF) as isize;
                    } else {
                        if entry.revents & libc::POLLHUP != 0 {
                            event.flags |= EV_EOF;
                        }
                        if registration.filter == EVFILT_READ {
                            event.data = readable_bytes(entry.fd);
                        }
                    }
                }
                out.push(registration.fired64(event));
                // `EV_ONESHOT` deletes the registration once it has fired and
                // `EV_DISPATCH` disables it until it is enabled again. Both are how
                // a caller avoids being handed the same readiness on every turn.
                if registration.flags & EV_ONESHOT != 0 {
                    let before = interest_for::<SelectedBackend>(&state.registrations, entry.fd);
                    state.registrations.remove(&key);
                    let after = interest_for::<SelectedBackend>(&state.registrations, entry.fd);
                    let _ = state.backend.update(entry.fd, before, after);
                } else if registration.flags & EV_DISPATCH != 0 {
                    let before = interest_for::<SelectedBackend>(&state.registrations, entry.fd);
                    if let Some(registration) = state.registrations.get_mut(&key) {
                        registration.enabled = false;
                    }
                    let after = interest_for::<SelectedBackend>(&state.registrations, entry.fd);
                    let _ = state.backend.update(entry.fd, before, after);
                }
            }
        }
        if !out.is_empty() || wait == 0 {
            break;
        }
    }
    Ok(out)
}

/// `int kevent(int kq, const struct kevent *changelist, int nchanges,
/// struct kevent *eventlist, int nevents, const struct timespec *timeout)`
///
/// # Safety
///
/// `changes` holds `nchanges` events and `events` has room for `nevents`.
pub unsafe extern "C" fn kevent(
    queue: c_int,
    changes: *const Kevent,
    nchanges: c_int,
    events: *mut Kevent,
    nevents: c_int,
    timeout: *const libc::timespec,
) -> c_int {
    if nchanges < 0
        || nevents < 0
        || (nchanges != 0 && changes.is_null())
        || (nevents != 0 && events.is_null())
    {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    let changes = match nchanges {
        0 => &[][..],
        // SAFETY: the caller states there are `nchanges` of them.
        n => unsafe { std::slice::from_raw_parts(changes, n as usize) },
    };
    let changes: Vec<Kevent64> = changes.iter().map(widen).collect();
    match run(queue, &changes, nevents as usize, timeout, false) {
        Ok(out) => {
            for (i, event) in out.iter().enumerate() {
                // SAFETY: the caller states there is room for `nevents`, and
                // `out` never grows past that.
                unsafe { events.add(i).write(narrow(event)) };
            }
            out.len() as c_int
        }
        Err(errno) => {
            crate::errno::set(errno);
            -1
        }
    }
}

/// `struct kevent64_s`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Kevent64 {
    pub ident: u64,
    pub filter: i16,
    pub flags: u16,
    pub fflags: u32,
    pub data: i64,
    pub udata: u64,
    pub ext: [u64; 2],
}

const _: () = {
    assert!(size_of::<Kevent64>() == 48);
    assert!(std::mem::offset_of!(Kevent64, ext) == 32);
};

/// `KEVENT_FLAG_IMMEDIATE`: a zero timeout, whatever `timeout` says.
const KEVENT_FLAG_IMMEDIATE: u32 = 0x1;
/// `KEVENT_FLAG_ERROR_EVENTS`: report only the changes' errors, without waiting.
const KEVENT_FLAG_ERROR_EVENTS: u32 = 0x2;

/// A `kevent64` change as `kevent`'s, without the `ext` words, which `run`
/// keeps on the registration.
fn narrow(change: &Kevent64) -> Kevent {
    Kevent {
        ident: change.ident as usize,
        filter: change.filter,
        flags: change.flags,
        fflags: change.fflags,
        data: change.data as isize,
        udata: change.udata as usize,
    }
}

fn widen(event: &Kevent) -> Kevent64 {
    Kevent64 {
        ident: event.ident as u64,
        filter: event.filter,
        flags: event.flags,
        fflags: event.fflags,
        data: event.data as i64,
        udata: event.udata as u64,
        ext: [0; 2],
    }
}

/// `int kevent64(int kq, const struct kevent64_s *changelist, int nchanges,
/// struct kevent64_s *eventlist, int nevents, unsigned int flags,
/// const struct timespec *timeout)`
///
/// # Safety
///
/// As [`kevent`].
pub unsafe extern "C" fn kevent64(
    queue: c_int,
    changes: *const Kevent64,
    nchanges: c_int,
    events: *mut Kevent64,
    nevents: c_int,
    flags: u32,
    timeout: *const libc::timespec,
) -> c_int {
    static IMMEDIATE: libc::timespec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if nchanges < 0
        || nevents < 0
        || (nchanges != 0 && changes.is_null())
        || (nevents != 0 && events.is_null())
        || flags & !(KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS) != 0
    {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    let changes = match nchanges {
        0 => &[][..],
        // SAFETY: the caller states there are `nchanges` of them.
        n => unsafe { std::slice::from_raw_parts(changes, n as usize) },
    };
    let timeout = match flags & KEVENT_FLAG_IMMEDIATE {
        0 => timeout,
        _ => &raw const IMMEDIATE,
    };
    let errors_only = flags & KEVENT_FLAG_ERROR_EVENTS != 0;
    match run(queue, changes, nevents as usize, timeout, errors_only) {
        Ok(out) => {
            for (i, event) in out.iter().enumerate() {
                // SAFETY: the caller states there is room for `nevents`, and
                // `out` never grows past that.
                unsafe { events.add(i).write(*event) };
            }
            out.len() as c_int
        }
        Err(errno) => {
            crate::errno::set(errno);
            -1
        }
    }
}

/// The receive rights an `EVFILT_MACHPORT` registration on `name` watches:
/// the port itself, or every member of a port set, by name.
///
/// Resolved on every call rather than at registration, because Mach lets a
/// set gain and lose members while a kqueue watches it.
fn receivers(name: Name) -> Vec<(Name, Arc<Receiver>)> {
    if let Some(port) = space::receiver(name) {
        return vec![(name, port)];
    }
    space::members(name)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|member| space::receiver(member).map(|port| (member, port)))
        .collect()
}

/// Every receive right an enabled level-triggered `EVFILT_MACHPORT`
/// registration watches.
fn watched_ports(registrations: &Registrations) -> Vec<Arc<Receiver>> {
    of_filter(registrations, EVFILT_MACHPORT)
        .filter(|r| r.enabled && r.flags & EV_CLEAR == 0)
        .flat_map(|r| receivers(r.ident as Name))
        .map(|(_, port)| port)
        .collect()
}

/// Read what each source's host object has reported since the last look.
fn collect_sources<B: ReadinessBackend>(state: &mut Queue<B>) {
    for source in state.sources.values_mut() {
        source.collect();
    }
}

/// Whether an enabled registration's source has an event to report.
fn sources_pending<B: ReadinessBackend>(state: &Queue<B>) -> bool {
    state.sources.iter().any(|(key, source)| {
        source.pending()
            && state
                .registrations
                .get(key)
                .is_some_and(|registration| registration.enabled)
    })
}

/// Whether an enabled signal registration has deliveries it has not reported.
fn signals_pending<B: ReadinessBackend>(state: &Queue<B>) -> bool {
    of_filter(&state.registrations, EVFILT_SIGNAL)
        .any(|r| r.enabled && state.backend.signals(r.ident as i32) > r.seen)
}

/// `kevent_qos`, whose workloop and output-buffer flags this queue has no
/// equivalent of.
pub const REFUSED: &[&str] = &["kevent_qos"];

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "kqueue" => kqueue,
        "kevent" => kevent,
        "kevent64" => kevent64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zero timeout, which makes `kevent` a collection rather than a wait.
    static NO_WAIT: libc::timespec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };

    /// Held while a test starts a child, and by a test that needs to see a
    /// descriptor's last close: until the child execs it holds a copy of every
    /// descriptor, close-on-exec or not.
    static CHILD_START: Mutex<()> = Mutex::new(());

    pub(super) fn child_start() -> std::sync::MutexGuard<'static, ()> {
        CHILD_START.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A pipe, as the two descriptors a readiness test needs. Close-on-exec,
    /// so a child another test starts does not hold an end open.
    fn pipe() -> (c_int, c_int) {
        let mut ends = [0 as c_int; 2];
        // SAFETY: a live array of two `int`, then the two descriptors it got.
        unsafe {
            assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
            for end in ends {
                libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        (ends[0], ends[1])
    }

    /// The case the client needs: a descriptor is registered, nothing is ready,
    /// a byte arrives, and the *same* registration reports how much there is.
    #[test]
    fn a_readable_descriptor_is_reported_with_the_bytes_waiting() {
        let queue = kqueue();
        assert!(queue >= 0);
        let (read_end, write_end) = pipe();
        let add = Kevent {
            ident: read_end as usize,
            filter: EVFILT_READ,
            flags: EV_ADD,
            udata: 0xbeef,
            ..Kevent::default()
        };
        let mut got = [Kevent::default(); 4];
        // SAFETY: one change and room for four events.
        unsafe {
            assert_eq!(
                kevent(
                    queue,
                    &raw const add,
                    1,
                    got.as_mut_ptr(),
                    4,
                    &raw const NO_WAIT
                ),
                0,
                "nothing is ready yet"
            );
            assert_eq!(libc::write(write_end, c"hello".as_ptr().cast(), 5), 5);
            assert_eq!(
                kevent(
                    queue,
                    std::ptr::null(),
                    0,
                    got.as_mut_ptr(),
                    4,
                    &raw const NO_WAIT
                ),
                1
            );
            libc::close(read_end);
            libc::close(write_end);
            crate::net::descriptor::close(queue);
        }
        assert_eq!(got[0].ident, read_end as usize);
        assert_eq!(got[0].filter, EVFILT_READ);
        assert_eq!(got[0].udata, 0xbeef);
        assert_eq!(got[0].data, 5, "five bytes are waiting");
    }

    #[cfg(any(
        target_os = "linux",
        windows,
        target_os = "macos",
        target_os = "freebsd"
    ))]
    #[test]
    fn queue_descriptor_is_readable_when_a_watched_descriptor_is_ready() {
        let queue = kqueue();
        let (read_end, write_end) = pipe();
        let add = Kevent {
            ident: read_end as usize,
            filter: EVFILT_READ,
            flags: EV_ADD,
            ..Kevent::default()
        };
        let mut got = [Kevent::default(); 1];
        // SAFETY: the descriptors and event buffers belong to this test.
        unsafe {
            assert_eq!(
                kevent(
                    queue,
                    &raw const add,
                    1,
                    got.as_mut_ptr(),
                    1,
                    &raw const NO_WAIT
                ),
                0
            );
            assert_eq!(libc::write(write_end, c"x".as_ptr().cast(), 1), 1);
            let mut watched = libc::pollfd {
                fd: queue,
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(libc::poll(&raw mut watched, 1, 0), 1);
            assert_ne!(watched.revents & libc::POLLIN, 0);
            assert_eq!(
                kevent(
                    queue,
                    std::ptr::null(),
                    0,
                    got.as_mut_ptr(),
                    1,
                    &raw const NO_WAIT
                ),
                1
            );
            libc::close(read_end);
            libc::close(write_end);
            crate::net::descriptor::close(queue);
        }
    }

    /// epoll refuses regular files, so Linux answers them with `poll`.
    #[cfg(any(
        target_os = "linux",
        windows,
        target_os = "macos",
        target_os = "freebsd"
    ))]
    #[test]
    fn a_regular_file_is_reported_readable() {
        use libc::os::fd::AsRawFd;

        let queue = kqueue();
        let file = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/src/kqueue.rs"))
            .expect("this Rust source file");
        let add = Kevent {
            ident: file.as_raw_fd() as usize,
            filter: EVFILT_READ,
            flags: EV_ADD,
            ..Kevent::default()
        };
        let mut got = [Kevent::default(); 1];
        // SAFETY: one valid change and one event slot.
        let n = unsafe {
            kevent(
                queue,
                &raw const add,
                1,
                got.as_mut_ptr(),
                1,
                &raw const NO_WAIT,
            )
        };
        assert_eq!(n, 1);
        assert_eq!(got[0].ident, file.as_raw_fd() as usize);
        // SAFETY: this test's queue descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// A closed writer is readiness with `EV_EOF`, reported once even when the
    /// reader also watches for writability.
    #[test]
    fn a_hangup_is_reported_once_with_eof() {
        let queue = kqueue();
        let (read_end, write_end) = pipe();
        let changes = [EVFILT_READ, EVFILT_WRITE].map(|filter| Kevent {
            ident: read_end as usize,
            filter,
            flags: EV_ADD,
            ..Kevent::default()
        });
        let mut got = [Kevent::default(); 4];
        // SAFETY: two changes and room for four events.
        unsafe {
            libc::close(write_end);
            let n = kevent(
                queue,
                changes.as_ptr(),
                2,
                got.as_mut_ptr(),
                4,
                &raw const NO_WAIT,
            );
            let reads = got[..n.max(0) as usize]
                .iter()
                .filter(|event| event.filter == EVFILT_READ)
                .collect::<Vec<_>>();
            assert_eq!(reads.len(), 1);
            assert_eq!(reads[0].flags & EV_EOF, EV_EOF);
            libc::close(read_end);
            crate::net::descriptor::close(queue);
        }
    }

    /// A pipe whose reader is gone is writable with `EV_EOF`, and an
    /// `EV_CLEAR` watch on it is told once.
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    #[test]
    fn a_widowed_pipe_is_writable_with_eof() {
        let queue = kqueue();
        let (read_end, write_end) = pipe();
        let change = Kevent {
            ident: write_end as usize,
            filter: EVFILT_WRITE,
            flags: EV_ADD | EV_CLEAR,
            ..Kevent::default()
        };
        let mut got = [Kevent::default(); 2];
        // SAFETY: one change and room for two events.
        unsafe {
            libc::close(read_end);
            let n = kevent(queue, &change, 1, got.as_mut_ptr(), 2, &raw const NO_WAIT);
            assert_eq!(n, 1);
            assert_eq!(got[0].filter, EVFILT_WRITE);
            assert_eq!(got[0].flags & EV_EOF, EV_EOF);
            let n = kevent(
                queue,
                std::ptr::null(),
                0,
                got.as_mut_ptr(),
                2,
                &raw const NO_WAIT,
            );
            assert_eq!(n, 0, "an edge is reported once");
            libc::close(write_end);
            crate::net::descriptor::close(queue);
        }
    }

    /// `EVFILT_USER` is what a program wakes its own I/O thread with, and the
    /// trigger has to survive being set from another thread while `kevent` is
    /// blocked with no timeout.
    #[test]
    fn a_user_event_wakes_a_wait_that_had_no_timeout() {
        let queue = kqueue();
        let add = Kevent {
            ident: 42,
            filter: EVFILT_USER,
            flags: EV_ADD | EV_ENABLE,
            udata: 7,
            ..Kevent::default()
        };
        let mut got = [Kevent::default(); 1];
        // SAFETY: one change and room for one event.
        unsafe {
            assert_eq!(
                kevent(
                    queue,
                    &raw const add,
                    1,
                    got.as_mut_ptr(),
                    1,
                    &raw const NO_WAIT
                ),
                0
            );
        }
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let fire = Kevent {
                ident: 42,
                filter: EVFILT_USER,
                fflags: NOTE_TRIGGER,
                ..Kevent::default()
            };
            // SAFETY: one change and no room for events, which applies it and
            // returns.
            unsafe {
                kevent(
                    queue,
                    &raw const fire,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            }
        });
        // SAFETY: no changes, room for one event, and a null timeout - which is
        // the wait the trigger has to break.
        let n = unsafe {
            kevent(
                queue,
                std::ptr::null(),
                0,
                got.as_mut_ptr(),
                1,
                std::ptr::null(),
            )
        };
        assert_eq!(trigger.join().expect("the trigger thread"), 0);
        assert_eq!(n, 1);
        assert_eq!(got[0].ident, 42);
        assert_eq!(got[0].udata, 7);
        assert_eq!(
            got[0].fflags & NOTE_TRIGGER,
            0,
            "the caller's request is not handed back as a property of the event"
        );
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// Applies `change` and collects what is ready, without waiting.
    fn collect(queue: c_int, change: Option<&Kevent>) -> (c_int, Kevent) {
        let mut got = [Kevent::default(); 1];
        // SAFETY: at most one change, room for one event, and no wait.
        let n = unsafe {
            kevent(
                queue,
                change.map_or(std::ptr::null(), |c| c as *const Kevent),
                change.is_some() as c_int,
                got.as_mut_ptr(),
                1,
                &raw const NO_WAIT,
            )
        };
        (n, got[0])
    }

    /// Sends this process `host`, delivered before this returns.
    fn send_self(host: c_int) {
        // A macOS queue sees what is sent to the process, never to one thread.
        // Elsewhere the handler does the counting, and only a signal to this
        // thread is sure to have run it by now.
        // SAFETY: the caller has made sure the signal is harmless.
        unsafe {
            if cfg!(target_os = "macos") {
                libc::kill(libc::getpid(), host);
            } else {
                libc::pthread_kill(libc::pthread_self(), host);
            }
        }
    }

    /// A signal whose default action is to do nothing is still reported, with
    /// the number of deliveries since the last report.
    #[test]
    fn a_signal_event_counts_deliveries_of_an_ignored_by_default_signal() {
        use crate::signal::signum::SIGWINCH;
        let queue = kqueue();
        let add = Kevent {
            ident: SIGWINCH as usize,
            filter: EVFILT_SIGNAL,
            flags: EV_ADD | EV_ENABLE,
            udata: 9,
            ..Kevent::default()
        };
        assert_eq!(collect(queue, Some(&add)).0, 0, "nothing delivered yet");
        let host = crate::signal::signal_to_host(SIGWINCH).expect("a host signal");
        send_self(host);
        send_self(host);
        let (n, event) = collect(queue, None);
        assert_eq!(n, 1);
        assert_eq!(event.ident, SIGWINCH as usize);
        assert_eq!(event.filter, EVFILT_SIGNAL);
        assert_eq!(event.data, 2);
        assert_eq!(event.udata, 9);
        assert_eq!(collect(queue, None).0, 0, "reported once");
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// `SIG_IGN` does not hide a signal from the queue, and removing the last
    /// registration puts the disposition back, so the signal stays ignored.
    #[test]
    fn a_signal_event_sees_an_ignored_signal_and_restores_the_disposition() {
        use crate::signal::signum::SIGUSR2;
        let host = crate::signal::signal_to_host(SIGUSR2).expect("a host signal");
        // SAFETY: SIG_IGN is a value, not a function.
        unsafe { crate::signal::signal(SIGUSR2, 1) };
        let queue = kqueue();
        let mut change = Kevent {
            ident: SIGUSR2 as usize,
            filter: EVFILT_SIGNAL,
            flags: EV_ADD,
            ..Kevent::default()
        };
        assert_eq!(collect(queue, Some(&change)).0, 0);
        send_self(host);
        let (n, event) = collect(queue, None);
        assert_eq!((n, event.data), (1, 1));

        change.flags = EV_DELETE;
        assert_eq!(collect(queue, Some(&change)).0, 0);
        // SAFETY: the disposition is SIG_IGN again, or this kills the test.
        unsafe { libc::kill(libc::getpid(), host) };
        assert_eq!(collect(queue, None).0, 0);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    const BLOCKED_WATCHER: &str = "ROSEMARY_KQUEUE_TEST_BLOCKED_WATCHER";
    const BLOCKED_WATCHER_REPORT: c_int = libc::STDERR_FILENO;

    /// launchd blocks the signals it watches. Darwin reports one when it is
    /// generated, rather than once it is unblocked.
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    #[test]
    fn a_signal_event_reports_a_signal_blocked_in_every_thread() {
        use libc::os::fd::{FromRawFd, OwnedFd};
        use libc::os::process::CommandExt;
        let host =
            crate::signal::signal_to_host(crate::signal::signum::SIGHUP).expect("a host signal");
        let (report_read, report_write) = pipe();
        let start = child_start();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "kqueue::tests::blocked_watcher_child"])
            .env(BLOCKED_WATCHER, "1")
            // SAFETY: the write end, owned from here on.
            .stderr(unsafe { OwnedFd::from_raw_fd(report_write) });
        // SAFETY: async-signal-safe calls on a local set. Inherited across
        // `exec`, so every thread of the child has it blocked.
        unsafe {
            command.pre_exec(move || {
                let mut blocked: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut blocked);
                libc::sigaddset(&mut blocked, host);
                libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, std::ptr::null_mut());
                Ok(())
            })
        };
        let mut child = command.spawn().expect("the test binary");
        drop(start);
        let mut byte = 0u8;
        // SAFETY: this test's own pipe and child.
        unsafe {
            assert_eq!(libc::read(report_read, (&raw mut byte).cast(), 1), 1);
            assert_eq!(libc::kill(child.id() as libc::pid_t, host), 0);
            libc::close(report_read);
        }
        let status = child.wait().expect("the child");
        assert_eq!(status.code(), Some(0), "reported, and not delivered");
    }

    /// The watcher for the test above. It exits 0 once the signal is reported.
    /// Blocked, the signal is never delivered: delivered, it would end the
    /// process before then.
    #[test]
    fn blocked_watcher_child() {
        if std::env::var_os(BLOCKED_WATCHER).is_none() {
            return;
        }
        use crate::signal::signum::SIGHUP;
        let queue = kqueue();
        let add = Kevent {
            ident: SIGHUP as usize,
            filter: EVFILT_SIGNAL,
            flags: EV_ADD,
            ..Kevent::default()
        };
        assert_eq!(collect(queue, Some(&add)).0, 0);
        let timeout = libc::timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        let mut got = [Kevent::default(); 1];
        // SAFETY: no changes, room for one event, then this process's exit.
        unsafe {
            libc::write(BLOCKED_WATCHER_REPORT, c"r".as_ptr().cast(), 1);
            let n = kevent(
                queue,
                std::ptr::null(),
                0,
                got.as_mut_ptr(),
                1,
                &raw const timeout,
            );
            let reported = n == 1 && got[0].ident == SIGHUP as usize && got[0].data == 1;
            libc::_exit(!reported as c_int);
        }
    }

    /// `SIGCHLD`, which is what `opend` watches: a child exiting is reported.
    #[test]
    #[cfg_attr(windows, ignore = "no shell")]
    fn a_signal_event_reports_a_child_exiting() {
        use crate::signal::signum::SIGCHLD;
        let queue = kqueue();
        let add = Kevent {
            ident: SIGCHLD as usize,
            filter: EVFILT_SIGNAL,
            flags: EV_ADD,
            ..Kevent::default()
        };
        assert_eq!(collect(queue, Some(&add)).0, 0);
        let start = child_start();
        let mut child = std::process::Command::new("true").spawn().expect("true");
        drop(start);
        child.wait().expect("the child");
        let mut got = [Kevent::default(); 1];
        let timeout = libc::timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        // SAFETY: no changes, room for one event.
        let n = unsafe {
            kevent(
                queue,
                std::ptr::null(),
                0,
                got.as_mut_ptr(),
                1,
                &raw const timeout,
            )
        };
        assert_eq!(n, 1);
        assert!(got[0].data >= 1);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// How many stops [`a_signal_event_sees_every_stop_of_a_default_stop_signal`]
    /// sends.
    const STOPS: isize = 2;

    /// Marks the process running [`stop_watcher_child`].
    #[cfg(not(windows))]
    const STOP_WATCHER: &str = "ROSEMARY_KQUEUE_TEST_STOP_WATCHER";

    /// Where [`stop_watcher_child`] reports: stderr, which the test harness
    /// leaves alone when nothing fails.
    #[cfg(not(windows))]
    const STOP_WATCHER_REPORT: c_int = libc::STDERR_FILENO;

    /// A watched stop signal still stops the process, and the watch survives
    /// the stop: a job-control shell sees every ^Z, not only the first.
    #[cfg(not(windows))]
    #[test]
    #[cfg_attr(
        target_os = "freebsd",
        ignore = "FreeBSD discards stop signals without job control; run from a job-control shell"
    )]
    fn a_signal_event_sees_every_stop_of_a_default_stop_signal() {
        use libc::os::fd::{FromRawFd, OwnedFd};
        use libc::os::process::CommandExt;
        let host =
            crate::signal::signal_to_host(crate::signal::signum::SIGTSTP).expect("a host signal");
        let (report_read, report_write) = pipe();
        let start = child_start();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "kqueue::tests::stop_watcher_child"])
            .env(STOP_WATCHER, "1")
            // SAFETY: the write end, owned from here on.
            .stderr(unsafe { OwnedFd::from_raw_fd(report_write) })
            // A group of its own, with this process outside it: the kernel
            // discards stop signals sent to an orphaned group.
            .process_group(0)
            .spawn()
            .expect("the test binary");
        drop(start);
        let pid = child.id() as libc::pid_t;
        let mut byte = 0u8;
        let mut status = 0;
        // SAFETY: this test's own pipe and child.
        unsafe {
            assert_eq!(libc::read(report_read, (&raw mut byte).cast(), 1), 1);
            for _ in 0..STOPS {
                assert_eq!(libc::kill(pid, host), 0);
                assert_eq!(libc::waitpid(pid, &mut status, libc::WUNTRACED), pid);
                assert!(libc::WIFSTOPPED(status));
                assert_eq!(libc::WSTOPSIG(status), host, "stopped by the signal itself");
                assert_eq!(libc::kill(pid, libc::SIGCONT), 0);
                assert_eq!(libc::read(report_read, (&raw mut byte).cast(), 1), 1);
            }
            libc::close(report_read);
        }
        let status = child.wait().expect("the child");
        assert_eq!(status.code().map(|code| code as isize), Some(STOPS));
    }

    /// The watcher for the test above, in a process of its own: it reports
    /// once ready and once per event, and exits with the number of stops seen.
    #[cfg(not(windows))]
    #[test]
    fn stop_watcher_child() {
        if std::env::var_os(STOP_WATCHER).is_none() {
            return;
        }
        let report = STOP_WATCHER_REPORT;
        let queue = kqueue();
        let add = Kevent {
            ident: crate::signal::signum::SIGTSTP as usize,
            filter: EVFILT_SIGNAL,
            flags: EV_ADD,
            ..Kevent::default()
        };
        let timeout = libc::timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        let mut got = [Kevent::default(); 1];
        let mut seen = 0;
        // SAFETY: one change, room for one event, then this process's exit.
        unsafe {
            kevent(
                queue,
                &raw const add,
                1,
                got.as_mut_ptr(),
                0,
                &raw const NO_WAIT,
            );
            libc::write(report, c"r".as_ptr().cast(), 1);
            while seen < STOPS {
                match kevent(
                    queue,
                    std::ptr::null(),
                    0,
                    got.as_mut_ptr(),
                    1,
                    &raw const timeout,
                ) {
                    0 => break,
                    1 => {
                        seen += got[0].data;
                        libc::write(report, c"e".as_ptr().cast(), 1);
                    }
                    _ => continue,
                }
            }
            libc::_exit(seen as c_int);
        }
    }

    /// A wakeup for a signal another queue watches is not an event, and the
    /// wait goes on until its timeout.
    #[test]
    fn a_wait_outlasts_a_signal_another_queue_watches() {
        // Signals no other test raises in this process, so nothing else
        // reaches the queue that waits.
        use crate::signal::signum::{SIGCONT, SIGIO};
        const WAIT: Duration = Duration::from_millis(300);
        let watching = |signal: i32| {
            let queue = kqueue();
            let add = Kevent {
                ident: signal as usize,
                filter: EVFILT_SIGNAL,
                flags: EV_ADD,
                ..Kevent::default()
            };
            assert_eq!(collect(queue, Some(&add)).0, 0);
            queue
        };
        let waiting = watching(SIGIO);
        let other = watching(SIGCONT);
        let host = crate::signal::signal_to_host(SIGCONT).expect("a host signal");
        let raiser = std::thread::spawn(move || {
            std::thread::sleep(WAIT / 4);
            // SAFETY: continuing a running process does nothing.
            unsafe { libc::kill(libc::getpid(), host) };
        });
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: WAIT.as_nanos() as i64,
        };
        let mut got = [Kevent::default(); 1];
        let started = Instant::now();
        // SAFETY: no changes, room for one event.
        let n = unsafe {
            kevent(
                waiting,
                std::ptr::null(),
                0,
                got.as_mut_ptr(),
                1,
                &raw const timeout,
            )
        };
        raiser.join().unwrap();
        assert_eq!(n, 0);
        assert!(
            started.elapsed() >= WAIT,
            "returned after {:?}",
            started.elapsed()
        );
        // SAFETY: this test's own descriptors.
        unsafe {
            crate::net::descriptor::close(waiting);
            crate::net::descriptor::close(other);
        }
    }

    /// A filter this module cannot answer is refused, and `EV_RECEIPT` is how
    /// the caller finds out which change it was.
    #[test]
    fn an_unsupported_filter_is_refused_by_number() {
        let queue = kqueue();
        const EVFILT_FS: i16 = -9;
        let add = Kevent {
            ident: 1,
            filter: EVFILT_FS,
            flags: EV_ADD | EV_RECEIPT,
            ..Kevent::default()
        };
        let mut got = [Kevent::default(); 1];
        // SAFETY: one change and room for one event.
        let n = unsafe {
            kevent(
                queue,
                &raw const add,
                1,
                got.as_mut_ptr(),
                1,
                &raw const NO_WAIT,
            )
        };
        assert_eq!(n, 1);
        assert_eq!(got[0].flags & EV_ERROR, EV_ERROR);
        assert_eq!(got[0].data as i32, crate::errno::from_host(libc::EINVAL));
        // Without `EV_RECEIPT` the failure is still an event while there is
        // room for one, and fails the whole call only when there is not.
        let add = Kevent {
            flags: EV_ADD,
            ..add
        };
        got = [Kevent::default(); 1];
        // SAFETY: one change, then room for one event and for none.
        unsafe {
            assert_eq!(
                kevent(
                    queue,
                    &raw const add,
                    1,
                    got.as_mut_ptr(),
                    1,
                    &raw const NO_WAIT
                ),
                1
            );
            assert_eq!(got[0].flags & EV_ERROR, EV_ERROR);
            assert_eq!(
                kevent(
                    queue,
                    &raw const add,
                    1,
                    std::ptr::null_mut(),
                    0,
                    &raw const NO_WAIT
                ),
                -1
            );
        }
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// A descriptor that is not a queue is `EBADF` rather than a queue with
    /// nothing in it.
    #[test]
    fn a_descriptor_that_is_not_a_queue_is_refused() {
        let mut got = [Kevent::default(); 1];
        // SAFETY: standard input is open and is not a kqueue.
        let n = unsafe {
            kevent(
                0,
                std::ptr::null(),
                0,
                got.as_mut_ptr(),
                1,
                &raw const NO_WAIT,
            )
        };
        assert_eq!(n, -1);
        assert_eq!(crate::errno::get(), libc::EBADF);
    }

    /// A receive right in a fresh port set, which is how Crashpad's handshake
    /// server watches its port.
    fn port_in_set() -> (Name, Name) {
        let (mut set, mut port) = (space::MACH_PORT_NULL, space::MACH_PORT_NULL);
        // SAFETY: live locals for the out-parameters.
        unsafe {
            space::mach_port_allocate(space::TASK_SELF, space::RIGHT_PORT_SET, &mut set);
            space::mach_port_allocate(space::TASK_SELF, space::RIGHT_RECEIVE, &mut port);
        }
        assert_eq!(
            space::mach_port_insert_member(space::TASK_SELF, port, set),
            0
        );
        (set, port)
    }

    /// Send an empty message with `id` to the receive right `port`.
    fn post(port: Name, id: i32) {
        let mut header = [0u32; 6];
        header[1] = size_of_val(&header) as u32;
        header[2] = port;
        header[5] = id as u32;
        // SAFETY: a whole header-only message of the size it states.
        let rc = unsafe {
            crate::mach::msg::mach_msg(
                header.as_mut_ptr().cast(),
                1,
                size_of_val(&header) as u32,
                0,
                space::MACH_PORT_NULL,
                0,
                space::MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, 0);
    }

    /// Watch `name` with `EV_CLEAR`, as Crashpad does.
    fn watch_machport(queue: c_int, name: Name) -> c_int {
        watch(queue, name as usize, EVFILT_MACHPORT, EV_ADD | EV_CLEAR)
    }

    /// Apply one change carrying `udata` 9, answering what `kevent` did.
    fn watch(queue: c_int, ident: usize, filter: i16, flags: u16) -> c_int {
        let add = Kevent {
            ident,
            filter,
            flags,
            udata: 9,
            ..Kevent::default()
        };
        // SAFETY: one change and no room for events.
        unsafe {
            kevent(
                queue,
                &raw const add,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        }
    }

    /// Crashpad's `ChildPortHandshake` registers its port set this way and
    /// aborts on any failure.
    #[test]
    fn a_message_on_a_port_set_member_is_reported_with_the_member_name() {
        let queue = kqueue();
        let (set, port) = port_in_set();
        assert_eq!(watch_machport(queue, set), 0);
        let mut got = [Kevent::default(); 1];
        // SAFETY: room for one event.
        unsafe {
            assert_eq!(
                kevent(
                    queue,
                    std::ptr::null(),
                    0,
                    got.as_mut_ptr(),
                    1,
                    &raw const NO_WAIT
                ),
                0,
                "nothing is queued yet"
            );
            post(port, 7);
            assert_eq!(
                kevent(
                    queue,
                    std::ptr::null(),
                    0,
                    got.as_mut_ptr(),
                    1,
                    &raw const NO_WAIT
                ),
                1
            );
        }
        assert_eq!(got[0].ident, set as usize);
        assert_eq!(got[0].filter, EVFILT_MACHPORT);
        assert_eq!(got[0].udata, 9);
        assert_eq!(got[0].data, port as isize, "the member, not the set");
        space::destroy(set);
        space::destroy(port);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    #[test]
    fn a_message_wakes_a_wait_on_a_port_set_that_had_no_timeout() {
        let queue = kqueue();
        let (set, port) = port_in_set();
        assert_eq!(watch_machport(queue, set), 0);
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            post(port, 1);
        });
        let mut got = [Kevent::default(); 1];
        // SAFETY: room for one event and a null timeout.
        let n = unsafe {
            kevent(
                queue,
                std::ptr::null(),
                0,
                got.as_mut_ptr(),
                1,
                std::ptr::null(),
            )
        };
        sender.join().expect("the sending thread");
        assert_eq!(n, 1);
        assert_eq!(got[0].filter, EVFILT_MACHPORT);
        assert_eq!(got[0].data, port as isize);
        space::destroy(set);
        space::destroy(port);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// Chromium's `MessagePumpKqueue` is woken this way: the wakeup message
    /// is received into its buffer as the event fires, so it fires once.
    #[test]
    fn a_receiving_machport_filter_takes_the_message_into_its_buffer() {
        /// `sizeof(mach_msg_header_t)` and the default trailer.
        const RECEIVED: u64 = 24 + 8;
        let queue = kqueue();
        let mut port = space::MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        unsafe { space::mach_port_allocate(space::TASK_SELF, space::RIGHT_RECEIVE, &mut port) };
        let mut buffer = [0u32; 32];
        let add = Kevent64 {
            ident: u64::from(port),
            filter: EVFILT_MACHPORT,
            flags: EV_ADD,
            fflags: MACH_RCV_MSG,
            data: 0,
            udata: 9,
            ext: [buffer.as_mut_ptr() as u64, size_of_val(&buffer) as u64],
        };
        let wait = |changes: &[Kevent64]| {
            let mut got = [Kevent64 { ext: [0; 2], ..add }; 1];
            // SAFETY: the changes given, and room for one event.
            let n = unsafe {
                kevent64(
                    queue,
                    changes.as_ptr(),
                    changes.len() as c_int,
                    got.as_mut_ptr(),
                    1,
                    0,
                    &raw const NO_WAIT,
                )
            };
            (n, got[0])
        };
        assert_eq!(wait(&[add]).0, 0, "nothing is queued yet");

        post(port, 7);
        let (n, got) = wait(&[]);
        assert_eq!(n, 1);
        assert_eq!((got.ident, got.udata), (u64::from(port), 9));
        assert_eq!(got.fflags, 0, "the receive succeeded");
        assert_eq!(got.ext, [add.ext[0], RECEIVED]);
        assert_eq!(buffer[5], 7, "the message id");
        assert_eq!(wait(&[]).0, 0, "the message was taken");

        space::destroy(port);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    #[test]
    fn a_machport_filter_on_a_name_without_a_receive_right_is_refused() {
        let queue = kqueue();
        assert_eq!(watch_machport(queue, 0xdead_0003), -1);
        assert_eq!(crate::errno::get(), libc::EINVAL);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// Netty's registration: the peer's half of a connection closing, which
    /// is reported once per condition even without `EV_CLEAR`.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn a_socket_event_reports_each_closing_condition_once() {
        use libc::os::fd::AsRawFd;
        const NOTE_CONNRESET: u32 = 0x1;
        let (local, peer) = libc::os::net::UnixStream::pair().unwrap();
        let queue = kqueue();
        let add = Kevent {
            ident: local.as_raw_fd() as usize,
            filter: EVFILT_SOCK,
            flags: EV_ADD,
            fflags: NOTE_CONNRESET | NOTE_READCLOSED | NOTE_DISCONNECTED,
            ..Kevent::default()
        };
        assert_eq!(collect(queue, Some(&add)).0, 0, "nothing has closed");

        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let (n, got) = collect(queue, None);
        assert_eq!(
            (n, got.filter, got.fflags),
            (1, EVFILT_SOCK, NOTE_READCLOSED)
        );
        assert_eq!(got.data, SOCKEV_CONNECTED);
        assert_eq!(collect(queue, None).0, 0, "and only once");

        let start = child_start();
        drop(peer);
        let (n, got) = collect(queue, None);
        drop(start);
        assert_eq!(n, 1);
        assert_eq!(got.fflags, NOTE_READCLOSED | NOTE_DISCONNECTED);
        assert_eq!(got.data, SOCKEV_DISCONNECTED);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// Netty registers a client socket before it connects; this host reports
    /// such a socket hung up, and Darwin reports nothing.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn a_socket_that_never_connected_is_not_disconnected() {
        // SAFETY: a TCP socket of this test's own making.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
        assert!(fd >= 0);
        let queue = kqueue();
        let add = Kevent {
            ident: fd as usize,
            filter: EVFILT_SOCK,
            flags: EV_ADD,
            fflags: NOTE_READCLOSED | NOTE_WRITECLOSED | NOTE_DISCONNECTED,
            ..Kevent::default()
        };
        assert_eq!(collect(queue, Some(&add)).0, 0);
        // SAFETY: this test's own descriptors.
        unsafe {
            libc::close(fd);
            crate::net::descriptor::close(queue);
        }
    }

    #[test]
    fn a_socket_event_on_a_pipe_is_refused() {
        let (read_end, write_end) = pipe();
        let queue = kqueue();
        assert_eq!(watch(queue, read_end as usize, EVFILT_SOCK, EV_ADD), -1);
        assert_eq!(crate::errno::get(), libc::EINVAL);
        // SAFETY: this test's own descriptors.
        unsafe {
            libc::close(read_end);
            libc::close(write_end);
            crate::net::descriptor::close(queue);
        }
    }

    /// Crashpad's handshake watches its pipe this way and blocks until
    /// something changes; a level answer would make that wait a spin.
    #[test]
    fn a_writable_pipe_under_ev_clear_is_reported_once() {
        let queue = kqueue();
        let (read_end, write_end) = pipe();
        assert_eq!(
            watch(queue, write_end as usize, EVFILT_WRITE, EV_ADD | EV_CLEAR),
            0
        );
        assert_eq!(collect(queue, None).0, 1, "writable when registered");
        assert_eq!(collect(queue, None).0, 0, "and not again until it changes");
        // SAFETY: this test's own descriptors.
        let start = child_start();
        unsafe {
            libc::close(read_end);
            assert_eq!(
                collect(queue, None).0,
                1,
                "the reader going away is a change"
            );
            drop(start);
            libc::close(write_end);
            crate::net::descriptor::close(queue);
        }
    }

    #[test]
    fn a_readable_descriptor_under_ev_clear_fires_again_only_when_more_arrives() {
        let queue = kqueue();
        let (read_end, write_end) = pipe();
        assert_eq!(
            watch(queue, read_end as usize, EVFILT_READ, EV_ADD | EV_CLEAR),
            0
        );
        assert_eq!(collect(queue, None).0, 0);
        // SAFETY: this test's own descriptors.
        unsafe {
            assert_eq!(libc::write(write_end, c"x".as_ptr().cast(), 1), 1);
            let (n, event) = collect(queue, None);
            assert_eq!((n, event.data), (1, 1));
            assert_eq!(
                collect(queue, None).0,
                0,
                "the byte is still there, unchanged"
            );
            assert_eq!(libc::write(write_end, c"y".as_ptr().cast(), 1), 1);
            let (n, event) = collect(queue, None);
            assert_eq!((n, event.data), (1, 2));
            libc::close(read_end);
            libc::close(write_end);
            crate::net::descriptor::close(queue);
        }
    }

    /// Without `EV_CLEAR` the same descriptor keeps reporting.
    #[test]
    fn a_readable_descriptor_without_ev_clear_keeps_firing() {
        let queue = kqueue();
        let (read_end, write_end) = pipe();
        assert_eq!(watch(queue, read_end as usize, EVFILT_READ, EV_ADD), 0);
        // SAFETY: this test's own descriptors.
        unsafe {
            assert_eq!(libc::write(write_end, c"x".as_ptr().cast(), 1), 1);
            assert_eq!(collect(queue, None).0, 1);
            assert_eq!(collect(queue, None).0, 1);
            libc::close(read_end);
            libc::close(write_end);
            crate::net::descriptor::close(queue);
        }
    }

    /// libdispatch's pairing: fire once, stay quiet while disabled, and on
    /// `EV_ENABLE` report what is still waiting.
    #[test]
    fn re_enabling_an_ev_clear_dispatch_registration_reports_what_is_waiting() {
        let queue = kqueue();
        let (read_end, write_end) = pipe();
        assert_eq!(
            watch(
                queue,
                read_end as usize,
                EVFILT_READ,
                EV_ADD | EV_CLEAR | EV_DISPATCH
            ),
            0
        );
        // SAFETY: this test's own descriptors.
        unsafe {
            assert_eq!(libc::write(write_end, c"x".as_ptr().cast(), 1), 1);
            assert_eq!(collect(queue, None).0, 1);
            assert_eq!(libc::write(write_end, c"y".as_ptr().cast(), 1), 1);
            assert_eq!(collect(queue, None).0, 0, "disabled by the delivery");
            assert_eq!(watch(queue, read_end as usize, EVFILT_READ, EV_ENABLE), 0);
            let (n, event) = collect(queue, None);
            assert_eq!((n, event.data), (1, 2));
            libc::close(read_end);
            libc::close(write_end);
            crate::net::descriptor::close(queue);
        }
    }

    #[test]
    fn a_port_under_ev_clear_fires_once_per_arrival() {
        let queue = kqueue();
        let (set, port) = port_in_set();
        assert_eq!(watch_machport(queue, set), 0);
        post(port, 1);
        let (n, event) = collect(queue, None);
        assert_eq!((n, event.data), (1, port as isize));
        assert_eq!(
            collect(queue, None).0,
            0,
            "the message is still queued, unchanged"
        );
        post(port, 2);
        assert_eq!(collect(queue, None).0, 1);
        space::destroy(set);
        space::destroy(port);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    #[test]
    fn a_port_without_ev_clear_fires_while_a_message_waits() {
        let queue = kqueue();
        let (set, port) = port_in_set();
        assert_eq!(watch(queue, set as usize, EVFILT_MACHPORT, EV_ADD), 0);
        post(port, 1);
        assert_eq!(collect(queue, None).0, 1);
        assert_eq!(collect(queue, None).0, 1);
        space::destroy(set);
        space::destroy(port);
        // SAFETY: this test's own descriptor.
        unsafe { crate::net::descriptor::close(queue) };
    }

    /// A descriptor closed through Darwin's `close`, which is what keeps the
    /// queue table in step.
    struct Descriptor(c_int);

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: this test's own descriptor.
            unsafe { crate::net::descriptor::close(self.0) };
        }
    }

    fn user_event(ident: usize, flags: u16, fflags: u32, udata: usize) -> Kevent {
        Kevent {
            ident,
            filter: EVFILT_USER,
            flags,
            fflags,
            udata,
            ..Kevent::default()
        }
    }

    /// Apply `change` without collecting anything.
    fn change(queue: c_int, change: &Kevent) -> c_int {
        // SAFETY: one change and no room for events.
        unsafe {
            kevent(
                queue,
                change,
                1,
                std::ptr::null_mut(),
                0,
                &raw const NO_WAIT,
            )
        }
    }

    fn wakes_on_signals(queue: &Arc<Mutex<Queue<SelectedBackend>>>) -> bool {
        let wake = queue.lock().unwrap().backend.wake_descriptor();
        WAKER_FDS
            .iter()
            .any(|slot| slot.load(Ordering::Acquire) == wake)
    }

    /// mio's waker registers `EVFILT_USER` on an `F_DUPFD_CLOEXEC` copy of
    /// its selector and expects the selector to see the trigger.
    #[test]
    fn a_duplicated_queue_shares_its_registrations() {
        let queue = Descriptor(kqueue());
        // SAFETY: integer descriptors and an integer argument.
        let (copied, cloned) = unsafe {
            (
                Descriptor(crate::net::descriptor::dup(queue.0)),
                Descriptor(crate::fcntl::entry::fcntl(
                    queue.0,
                    crate::fcntl::cmd::F_DUPFD_CLOEXEC,
                    0,
                )),
            )
        };
        assert!(copied.0 >= 0 && cloned.0 >= 0);

        assert_eq!(
            change(copied.0, &user_event(0, EV_ADD | EV_CLEAR, 0, 0x42)),
            0
        );
        assert_eq!(change(cloned.0, &user_event(0, 0, NOTE_TRIGGER, 0)), 0);
        let (n, event) = collect(queue.0, None);
        assert_eq!(n, 1);
        assert_eq!(event.udata, 0x42);
    }

    #[test]
    fn dup2_onto_a_queue_replaces_it_with_the_source_queue() {
        let source = Descriptor(kqueue());
        let target = Descriptor(kqueue());
        assert_eq!(
            change(source.0, &user_event(1, EV_ADD | EV_CLEAR, 0, 0x1111)),
            0
        );
        assert_eq!(
            change(target.0, &user_event(2, EV_ADD | EV_CLEAR, 0, 0x2222)),
            0
        );

        // SAFETY: two integer descriptors.
        assert_eq!(
            unsafe { crate::net::descriptor::dup2(source.0, target.0) },
            target.0
        );
        // The target's own registration went with the queue it named.
        assert_eq!(change(target.0, &user_event(2, 0, NOTE_TRIGGER, 0)), -1);
        assert_eq!(crate::errno::get(), libc::ENOENT);

        assert_eq!(change(target.0, &user_event(1, 0, NOTE_TRIGGER, 0)), 0);
        let (n, event) = collect(source.0, None);
        assert_eq!(n, 1);
        assert_eq!(event.udata, 0x1111);
    }

    #[test]
    fn dup2_of_another_file_onto_a_queue_leaves_no_queue_behind() {
        let (read, write) = pipe();
        let (read, write) = (Descriptor(read), Descriptor(write));
        let queue = Descriptor(kqueue());
        // SAFETY: two integer descriptors.
        assert_eq!(
            unsafe { crate::net::descriptor::dup2(read.0, queue.0) },
            queue.0
        );
        let (n, _) = collect(queue.0, None);
        assert_eq!(n, -1);
        assert_eq!(crate::errno::get(), libc::EBADF);
        drop(write);
    }

    #[test]
    fn a_queue_outlives_its_first_descriptor_while_a_duplicate_is_open() {
        let queue = Descriptor(kqueue());
        let held = queue_of(queue.0).expect("queue registered");
        let signal = Kevent {
            ident: crate::signal::signum::SIGWINCH as usize,
            filter: EVFILT_SIGNAL,
            flags: EV_ADD,
            ..Kevent::default()
        };
        assert_eq!(change(queue.0, &signal), 0);
        assert_eq!(
            change(queue.0, &user_event(0, EV_ADD | EV_CLEAR, 0, 0x42)),
            0
        );
        // SAFETY: an integer descriptor.
        let copied = Descriptor(unsafe { crate::net::descriptor::dup(queue.0) });
        drop(queue);

        // A host that reports signals itself never wakes a queue from a handler.
        assert_eq!(
            wakes_on_signals(&held),
            !cfg!(any(target_os = "macos", target_os = "freebsd"))
        );
        assert_eq!(change(copied.0, &user_event(0, 0, NOTE_TRIGGER, 0)), 0);
        let (n, event) = collect(copied.0, None);
        assert_eq!(n, 1);
        assert_eq!(event.udata, 0x42);

        drop(copied);
        // The table let go, so dropping `held` tears the queue down.
        assert_eq!(Arc::strong_count(&held), 1);
    }

    // A host that reports signals itself never wakes a queue from a handler.
    #[cfg(not(any(target_os = "macos", target_os = "freebsd")))]
    #[test]
    fn deleting_the_last_signal_registration_stops_signal_wakeups() {
        let queue = Descriptor(kqueue());
        let held = queue_of(queue.0).expect("queue registered");
        let mut signal = Kevent {
            ident: crate::signal::signum::SIGWINCH as usize,
            filter: EVFILT_SIGNAL,
            flags: EV_ADD,
            ..Kevent::default()
        };
        assert!(!wakes_on_signals(&held));
        assert_eq!(change(queue.0, &signal), 0);
        assert!(wakes_on_signals(&held));
        signal.flags = EV_DELETE;
        assert_eq!(change(queue.0, &signal), 0);
        assert!(!wakes_on_signals(&held));
    }

    /// epoll refuses edges on a regular file, and the refused `EV_CLEAR`
    /// must not take the level registration it would have replaced with it.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn a_refused_change_leaves_the_registration_it_would_replace() {
        use libc::os::fd::AsRawFd;

        let queue = Descriptor(kqueue());
        let file = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/src/kqueue.rs"))
            .expect("this Rust source file");
        let mut read = Kevent {
            ident: file.as_raw_fd() as usize,
            filter: EVFILT_READ,
            flags: EV_ADD,
            ..Kevent::default()
        };
        assert_eq!(change(queue.0, &read), 0);
        read.flags = EV_ADD | EV_CLEAR;
        assert_eq!(change(queue.0, &read), -1);

        // Level-triggered still: reported on every collection.
        for _ in 0..2 {
            let (n, event) = collect(queue.0, None);
            assert_eq!(n, 1);
            assert_eq!(event.ident, file.as_raw_fd() as usize);
        }
    }

    /// A user event and a descriptor share an ident space only by number.
    #[test]
    fn deleting_a_descriptor_registration_keeps_a_user_trigger_with_its_number() {
        let queue = Descriptor(kqueue());
        let (reader, writer) = pipe();
        assert_eq!(
            change(queue.0, &user_event(reader as usize, EV_ADD, 0, 0x7)),
            0
        );
        assert_eq!(
            change(queue.0, &user_event(reader as usize, 0, NOTE_TRIGGER, 0)),
            0
        );
        let mut read = Kevent {
            ident: reader as usize,
            filter: EVFILT_READ,
            flags: EV_ADD,
            ..Kevent::default()
        };
        assert_eq!(change(queue.0, &read), 0);
        read.flags = EV_DELETE;
        assert_eq!(change(queue.0, &read), 0);

        let (n, event) = collect(queue.0, None);
        assert_eq!(n, 1);
        assert_eq!((event.filter, event.udata), (EVFILT_USER, 0x7));
        // SAFETY: this test's pipe.
        unsafe {
            libc::close(reader);
            libc::close(writer);
        }
    }

    /// Thousands of registrations, as an event loop with many connections
    /// has, and a trigger among them reports just that event.
    #[test]
    fn a_trigger_among_many_registrations_reports_only_its_event() {
        const REGISTRATIONS: usize = 10_000;
        let queue = Descriptor(kqueue());
        for ident in 0..REGISTRATIONS {
            assert_eq!(change(queue.0, &user_event(ident, EV_ADD, 0, ident)), 0);
        }
        let last = REGISTRATIONS - 1;
        assert_eq!(change(queue.0, &user_event(last, 0, NOTE_TRIGGER, 0)), 0);

        let (n, event) = collect(queue.0, None);
        assert_eq!(n, 1);
        assert_eq!((event.ident, event.udata), (last, last));
        assert_eq!(collect(queue.0, None).0, 0);
    }

    fn user_event64(flags: u16, fflags: u32, udata: u64) -> Kevent64 {
        Kevent64 {
            ident: 1,
            filter: EVFILT_USER,
            flags,
            fflags,
            udata,
            ..Kevent64::default()
        }
    }

    /// `kevent64` with up to one event out, as `KEVENT_FLAG_*` `flags` say.
    fn kevent64_one(queue: c_int, changes: &[Kevent64], flags: u32) -> (c_int, Kevent64) {
        let mut event = Kevent64::default();
        // SAFETY: `changes` as long as stated and room for one event.
        let n = unsafe {
            kevent64(
                queue,
                changes.as_ptr(),
                changes.len() as c_int,
                &raw mut event,
                1,
                flags,
                &raw const NO_WAIT,
            )
        };
        (n, event)
    }

    /// Chromium's and Firefox's message pumps wake themselves this way.
    #[test]
    fn kevent64_delivers_a_triggered_user_event() {
        let queue = Descriptor(kqueue());
        let add = user_event64(EV_ADD | EV_CLEAR, 0, 0x42);
        assert_eq!(kevent64_one(queue.0, &[add], 0).0, 0);
        let trigger = user_event64(0, NOTE_TRIGGER, 0);
        let (n, event) = kevent64_one(queue.0, &[trigger], KEVENT_FLAG_IMMEDIATE);
        assert_eq!(n, 1);
        assert_eq!(
            (event.ident, event.filter, event.udata),
            (1, EVFILT_USER, 0x42)
        );
        assert_eq!(event.ext, [0; 2]);
    }

    #[test]
    fn kevent64_error_events_report_receipts_without_collecting() {
        let queue = Descriptor(kqueue());
        let add = user_event64(EV_ADD | EV_RECEIPT, NOTE_TRIGGER, 0);
        let (n, event) = kevent64_one(queue.0, &[add], KEVENT_FLAG_ERROR_EVENTS);
        assert_eq!(n, 1);
        assert_eq!((event.flags & EV_ERROR, event.data), (EV_ERROR, 0));
        // The trigger is still pending for the next collection.
        assert_eq!(kevent64_one(queue.0, &[], KEVENT_FLAG_IMMEDIATE).0, 1);
    }

    #[test]
    fn kevent64_rejects_unknown_flags() {
        let queue = Descriptor(kqueue());
        let add = user_event64(EV_ADD, 0, 0);
        assert_eq!(kevent64_one(queue.0, &[add], 0x8).0, -1);
        assert_eq!(crate::errno::get(), libc::EINVAL);
    }

    /// XNU keeps a registration's `ext` words and hands them back.
    #[test]
    fn kevent64_returns_the_ext_words_registered() {
        let queue = Descriptor(kqueue());
        let mut add = user_event64(EV_ADD | EV_CLEAR, 0, 0);
        add.ext = [0x1234, 0x5678];
        assert_eq!(kevent64_one(queue.0, &[add], 0).0, 0);
        let trigger = user_event64(0, NOTE_TRIGGER, 0);
        let (n, event) = kevent64_one(queue.0, &[trigger], KEVENT_FLAG_IMMEDIATE);
        assert_eq!(n, 1);
        assert_eq!(event.ext, [0x1234, 0x5678]);
    }

    /// Firefox's timer thread waits this way: a one-shot deadline in
    /// microseconds whose `ext[1]` is a coalescing leeway, which a timer may
    /// honour by firing exactly on time.
    #[test]
    fn a_kevent64_timer_with_leeway_fires_once() {
        const NOTE_USECONDS: u32 = 0x0000_0002;
        const NOTE_LEEWAY: u32 = 0x0000_0010;
        const NOTE_CRITICAL: u32 = 0x0000_0020;
        let queue = Descriptor(kqueue());
        let timer = Kevent64 {
            ident: 2,
            filter: EVFILT_TIMER,
            flags: EV_ADD | EV_ONESHOT,
            fflags: NOTE_USECONDS | NOTE_LEEWAY | NOTE_CRITICAL,
            data: 2_000,
            ext: [0, 500],
            ..Kevent64::default()
        };
        // No room for an event: the timer may well have fired already.
        // SAFETY: one change and no events.
        let n = unsafe {
            kevent64(
                queue.0,
                &raw const timer,
                1,
                std::ptr::null_mut(),
                0,
                0,
                std::ptr::null(),
            )
        };
        assert_eq!(n, 0);
        let limit = libc::timespec {
            tv_sec: 2,
            tv_nsec: 0,
        };
        let mut event = Kevent64::default();
        // SAFETY: no changes and room for one event.
        let n = unsafe {
            kevent64(
                queue.0,
                std::ptr::null(),
                0,
                &raw mut event,
                1,
                0,
                &raw const limit,
            )
        };
        assert_eq!(n, 1);
        assert_eq!((event.ident, event.filter), (2, EVFILT_TIMER));
        // Darwin counts every interval that passed before the event was read.
        assert!(event.data >= 1);
        let remove = Kevent64 {
            flags: EV_DELETE,
            ..timer
        };
        let (n, error) = kevent64_one(queue.0, &[remove], 0);
        assert_eq!(n, 1);
        assert_eq!(
            (error.flags & EV_ERROR, error.data),
            (EV_ERROR, i64::from(libc::ENOENT)),
            "the one-shot timer is gone"
        );
    }
}
