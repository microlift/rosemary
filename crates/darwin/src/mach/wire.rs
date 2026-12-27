use libc::os::error::ErrorExt;
use libc::os::fd::OwnedFd;
use std::ffi::c_int;
use std::sync::{Arc, Mutex};

/// A port's address: the socket name is derived from it and nothing
/// else, so this is the whole of a send right's contents.
pub type Address = u64;

/// A datagram as it crossed, with any rights that travelled with it still as
/// descriptors.
pub struct Datagram {
    pub bytes: Vec<u8>,
    pub fds: Vec<c_int>,
    /// The sending process's host pid, where the host's kernel vouches for it.
    pub sender: Option<i32>,
}

impl Drop for Datagram {
    /// Any right that was received and never claimed is destroyed, which is what
    /// Mach does with the rights in a message a receiver discards.
    fn drop(&mut self) {
        for fd in self.fds.drain(..) {
            // SAFETY: a descriptor this process received and has not handed on.
            unsafe { libc::close(fd) };
        }
    }
}

impl Datagram {
    /// Take the descriptor at `index`, leaving nothing behind for [`Drop`].
    pub fn take_fd(&mut self, index: usize) -> Option<c_int> {
        let slot = self.fds.get_mut(index)?;
        match *slot {
            -1 => None,
            fd => {
                *slot = -1;
                Some(fd)
            }
        }
    }
}

/// The largest message this transport carries.
///
/// A unix datagram's real limit is the socket buffer, which is tunable and not
/// worth guessing at; this is a ceiling of our own so that an absurd
/// `msgh_size` is refused by name rather than truncated by the kernel. Mach's
/// own inline limit is of the same order.
pub const MAX_MESSAGE: usize = 64 * 1024;

/// Set in the address of a task's control port and in no other.
///
/// Such an address can be worked out rather than having to be handed over, so
/// the sockets live apart: a sandbox can close them without closing the ports
/// a process was given.
pub const CONTROL: Address = 1 << 63;

/// A fresh, unused port address.
pub fn fresh_address() -> Address {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        // Never zero: zero is `MACH_PORT_NULL`'s address and a null send right
        // must not be indistinguishable from a real one.
        let id = u64::from_ne_bytes(bytes) & !CONTROL;
        if id != 0 {
            return id;
        }
    }
    // The kernel declining to answer is not a reason to hand out a colliding
    // name, so fall back to something still unique within this host and boot:
    // the process, the thread, and a counter.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = crate::process::host_self() as u64;
    (pid << 32) | count
}

/// The abstract socket name for `address`, and its length.
///
/// Abstract names have no permissions and are listed in `/proc/net/unix`, so
/// neither the uid nor the random address keeps another user out; the sender's
/// credentials are checked on every receive instead (see [`admit`]).
#[cfg(target_os = "linux")]
fn sockaddr(address: Address) -> std::io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    named(address, "")
}

/// The listener a port's send rights hold a claim on, beside the port itself.
#[cfg(target_os = "linux")]
fn senders_sockaddr(address: Address) -> std::io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    named(address, ".senders")
}

#[cfg(target_os = "linux")]
fn named(address: Address, suffix: &str) -> std::io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let mut addr: libc::sockaddr_un = unsafe { core::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let uid = unsafe { libc::getuid() };
    let name = format!("rosemary.mach.{uid}.{address:016x}{suffix}");
    // The leading NUL is the abstract namespace; the name is what follows it and
    // is *not* NUL-terminated, so the length has to be exact.
    let bytes = name.as_bytes();
    for (slot, byte) in addr.sun_path[1..].iter_mut().zip(bytes) {
        *slot = *byte as _;
    }
    let len = core::mem::size_of::<libc::sa_family_t>() + 1 + bytes.len();
    Ok((addr, len as libc::socklen_t))
}

/// Other hosts bind a filesystem socket in Rosemary's private runtime directory.
#[cfg(not(target_os = "linux"))]
fn socket_path(address: Address) -> std::io::Result<std::path::PathBuf> {
    Ok(directory(address)?.join(format!("{address:016x}")))
}

#[cfg(not(target_os = "linux"))]
fn senders_path(address: Address) -> std::io::Result<std::path::PathBuf> {
    Ok(directory(address)?.join(format!("{address:016x}.senders")))
}

/// Checked once: a directory that is this user's alone stays so, and every send asks.
#[cfg(not(target_os = "linux"))]
fn directory(address: Address) -> std::io::Result<&'static std::path::Path> {
    use std::{path::PathBuf, sync::OnceLock};
    static PORTS: OnceLock<PathBuf> = OnceLock::new();
    static CONTROLS: OnceLock<PathBuf> = OnceLock::new();
    let (directory, name) = match address & CONTROL {
        0 => (&PORTS, server::location::PORTS),
        _ => (&CONTROLS, server::location::CONTROL_PORTS),
    };
    match directory.get() {
        Some(directory) => Ok(directory),
        None => {
            let made = server::location::private_runtime_directory(name)?;
            Ok(directory.get_or_init(|| made))
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn sockaddr(address: Address) -> std::io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    at_path(socket_path(address)?)
}

#[cfg(not(target_os = "linux"))]
fn senders_sockaddr(address: Address) -> std::io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    at_path(senders_path(address)?)
}

#[cfg(not(target_os = "linux"))]
fn at_path(path: std::path::PathBuf) -> std::io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    use libc::os::ffi::OsStrExt;
    let mut addr: libc::sockaddr_un = unsafe { core::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(libc::os::error::from_errno(libc::ENAMETOOLONG));
    }
    for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as _;
    }
    let len = core::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    // Windows' is laid out as Linux's, which has no length.
    #[cfg(not(windows))]
    {
        addr.sun_len = len as u8;
    }
    Ok((addr, len as libc::socklen_t))
}

/// Whether anything still holds the receive right for `address`.
///
/// Asked by the name server, which has to tell a service that is running from
/// one whose process died without unregistering. A datagram `connect` is the
/// cheap way to find out: it fails with `ECONNREFUSED` when nothing is bound
/// and sends nothing when it succeeds, so a live holder never sees it.
pub fn is_bound(address: Address) -> bool {
    let Ok((addr, len)) = sockaddr(address) else {
        return false;
    };
    let Ok(fd) = socket() else { return false };
    // SAFETY: a socket this call just opened, and an address whose length is
    // computed from the name written into it.
    let rc = unsafe { libc::connect(fd, (&raw const addr).cast(), len) };
    // SAFETY: the descriptor opened above, which nothing else holds.
    unsafe { libc::close(fd) };
    rc == 0
}

/// A receive right taken apart to be sent to another process.
pub struct Moved {
    pub fd: c_int,
    pub senders: c_int,
    pub claims: Vec<c_int>,
    pub complete: bool,
}

impl Moved {
    /// Let go of this process's copies once they have been sent.
    pub fn close(self) {
        // SAFETY: descriptors this value owns and nothing else refers to.
        unsafe {
            libc::close(self.fd);
            if self.senders >= 0 {
                libc::close(self.senders);
            }
            for claim in self.claims {
                libc::close(claim);
            }
        }
    }
}

/// The end of a port that messages arrive at: a receive right.
pub struct Receiver {
    fd: c_int,
    /// The listener send rights to this port hold a claim on, or `-1` when it
    /// could not be made - in which case no-senders is never reported.
    senders: c_int,
    address: Address,
    /// Held between looking at a message and taking it, so the one taken is
    /// the one that was looked at.
    taking: Mutex<()>,
}

/// What [`Receiver::receive_if`] found.
pub enum Arrival {
    Message(Datagram),
    /// The bytes of a message the caller would not take, which is still queued
    /// for whoever receives next.
    Left(Vec<u8>),
}

impl Drop for Receiver {
    fn drop(&mut self) {
        // SAFETY: this type's own descriptor, not shared with any other value:
        // a `Receiver` is only ever reached through an `Arc`.
        unsafe { libc::close(self.fd) };
        if self.senders >= 0 {
            // Before the close, so the registry never polls a reused number.
            for claim in super::senders::untrack(self.address)
                .map(|taken| taken.claims)
                .unwrap_or_default()
            {
                // SAFETY: a claim the registry accepted and handed back.
                unsafe { libc::close(claim) };
            }
            // SAFETY: as above, this type's own listener.
            unsafe { libc::close(self.senders) };
        }
        #[cfg(not(target_os = "linux"))]
        {
            let paths = [socket_path(self.address), senders_path(self.address)];
            for path in paths.into_iter().flatten() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl Receiver {
    /// Bind a new port. The address it answers on is fresh and unused.
    pub fn bind() -> std::io::Result<Self> {
        // Retried because two processes can draw the same address, however
        // unlikely - and the failure mode of not retrying is one run receiving
        // another's messages, which no caller could diagnose.
        for _ in 0..8 {
            if let Some(port) = Self::bind_address(fresh_address())? {
                return Ok(port);
            }
        }
        Err(std::io::Error::other("no free Mach port address"))
    }

    /// Bind a port at `address`, which only this process may own: one left
    /// behind by a process that is gone is replaced.
    pub fn bind_at(address: Address) -> std::io::Result<Self> {
        if let Some(port) = Self::bind_address(address)? {
            return Ok(port);
        }
        #[cfg(not(target_os = "linux"))]
        {
            for path in [socket_path(address), senders_path(address)]
                .into_iter()
                .flatten()
            {
                let _ = std::fs::remove_file(path);
            }
            if let Some(port) = Self::bind_address(address)? {
                return Ok(port);
            }
        }
        Err(libc::os::error::from_errno(libc::EADDRINUSE))
    }

    /// `None` when `address` is taken.
    fn bind_address(address: Address) -> std::io::Result<Option<Self>> {
        // Something may have cleaned it away since it was last seen.
        #[cfg(not(target_os = "linux"))]
        server::location::prepare(directory(address)?)?;
        let (addr, len) = sockaddr(address)?;
        let fd = socket()?;
        #[cfg(target_os = "linux")]
        if let Err(error) = pass_credentials(fd) {
            // SAFETY: the descriptor opened above, which nothing else holds.
            unsafe { libc::close(fd) };
            return Err(error);
        }
        // SAFETY: a socket this call just opened, and an address whose
        // length is computed from the name written into it.
        let rc = unsafe { libc::bind(fd, (&raw const addr).cast(), len) };
        if rc == 0 {
            let senders = listen_for_senders(address);
            if senders >= 0 {
                super::senders::track(address, senders, true, Vec::new());
            }
            return Ok(Some(Receiver {
                fd,
                senders,
                address,
                taking: Mutex::new(()),
            }));
        }
        let taken = std::io::Error::last_os_error();
        // SAFETY: the descriptor opened above, which nothing else holds.
        unsafe { libc::close(fd) };
        match taken.errno() == Some(libc::EADDRINUSE) {
            true => Ok(None),
            false => Err(taken),
        }
    }

    /// Adopt a receive right that arrived in a message: the descriptor is the
    /// same socket the sender had bound, so this end answers on the same
    /// address.
    ///
    /// `senders` is the listener that travelled with it, or `-1`, and `claims`
    /// the claims its old owner had accepted - the senders it already has.
    /// `complete` is false when some of those could not be carried.
    ///
    /// # Safety
    ///
    /// `fd` is an owned descriptor for the socket bound to `address`, and
    /// `senders` and `claims` are owned descriptors for its listener (or `-1`)
    /// and the claims on it.
    pub unsafe fn adopt(
        fd: c_int,
        senders: c_int,
        claims: Vec<c_int>,
        complete: bool,
        address: Address,
    ) -> Self {
        if senders >= 0 {
            super::senders::track(address, senders, complete, claims);
        } else {
            for claim in claims {
                // SAFETY: descriptors handed over to this call.
                unsafe { libc::close(claim) };
            }
        }
        Receiver {
            fd,
            senders,
            address,
            taking: Mutex::new(()),
        }
    }

    pub fn address(&self) -> Address {
        self.address
    }

    pub fn fd(&self) -> c_int {
        self.fd
    }

    /// Give up the descriptors - the port, its listener (`-1` if it has none)
    /// and the claims accepted on it - so they can be sent to another process.
    ///
    /// The `Receiver` must be dropped without closing after this, which is why
    /// it consumes the value.
    pub fn into_parts(self) -> Moved {
        let taken = match self.senders >= 0 {
            true => super::senders::untrack(self.address),
            false => None,
        };
        let moved = Moved {
            fd: self.fd,
            senders: self.senders,
            complete: taken.as_ref().is_some_and(|t| t.complete),
            claims: taken.map(|t| t.claims).unwrap_or_default(),
        };
        core::mem::forget(self);
        moved
    }

    /// Whether a message is waiting, without taking it.
    pub fn ready(&self) -> bool {
        poll_one(self.fd, 0)
    }

    /// The bytes of the next message, which stays queued.
    pub fn peek(&self) -> std::io::Result<Option<Vec<u8>>> {
        let _taking = self.taking.lock().unwrap_or_else(|e| e.into_inner());
        peek_from(self.fd)
    }

    /// Take the next message, or `None` if none arrived within `timeout_ms`.
    ///
    /// `timeout_ms` of `-1` waits forever, which is what a `mach_msg` without
    /// `MACH_RCV_TIMEOUT` asks for.
    pub fn receive(&self, timeout_ms: i32) -> std::io::Result<Option<Datagram>> {
        Ok(match self.receive_if(timeout_ms, None)? {
            Some(Arrival::Message(message)) => Some(message),
            _ => None,
        })
    }

    /// [`receive`](Self::receive), leaving a message `takes` turns down where
    /// it is: another thread may be waiting for it on the same port.
    pub fn receive_if(
        &self,
        timeout_ms: i32,
        takes: Option<&dyn Fn(&[u8]) -> bool>,
    ) -> std::io::Result<Option<Arrival>> {
        // A refused datagram is not the message the caller waits for, so the
        // wait resumes with whatever time is left.
        let deadline = Deadline::after(timeout_ms);
        loop {
            if !poll_one(self.fd, deadline.remaining_ms()) {
                return Ok(None);
            }
            let _taking = self.taking.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(takes) = takes
                && let Some(bytes) = peek_from(self.fd)?
                && !takes(&bytes)
            {
                return Ok(Some(Arrival::Left(bytes)));
            }
            if let Some(message) = receive_from(self.fd)? {
                return Ok(Some(Arrival::Message(message)));
            }
        }
    }
}

/// Have the kernel attach the sender's credentials to every datagram `fd`
/// receives. Set before `bind`, so nothing can arrive without them; the option
/// belongs to the socket and so travels with a moved receive right.
#[cfg(target_os = "linux")]
fn pass_credentials(fd: c_int) -> std::io::Result<()> {
    let on: c_int = 1;
    // SAFETY: an `int` option read from a live local of that size.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&raw const on).cast(),
            core::mem::size_of::<c_int>() as libc::socklen_t,
        )
    };
    match rc {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Whether a peer with `uid` may reach this process's ports. Only the same
/// user: on Linux the names are visible to, and reachable by, everyone.
#[cfg(target_os = "linux")]
pub(super) fn same_user(uid: libc::uid_t) -> bool {
    // SAFETY: `getuid` cannot fail.
    uid == unsafe { libc::getuid() }
}

/// When a wait of `timeout_ms` that may be resumed has to end.
pub struct Deadline(Option<std::time::Instant>);

impl Deadline {
    /// `timeout_ms` of `-1` never ends.
    pub fn after(timeout_ms: i32) -> Self {
        let duration =
            std::time::Duration::from_millis(u64::try_from(timeout_ms).ok().unwrap_or(0));
        Deadline((timeout_ms >= 0).then(|| std::time::Instant::now() + duration))
    }

    /// What is left, in the form `poll` takes.
    pub fn remaining_ms(&self) -> i32 {
        match self.0 {
            None => -1,
            Some(at) => at
                .saturating_duration_since(std::time::Instant::now())
                .as_millis()
                .min(i32::MAX as u128) as i32,
        }
    }
}

/// Bind and listen on the sender-tracking socket for `address`, or `-1`.
fn listen_for_senders(address: Address) -> c_int {
    let Ok((addr, len)) = senders_sockaddr(address) else {
        return -1;
    };
    let Ok(fd) = stream_socket() else { return -1 };
    // SAFETY: a socket opened above, and an address whose length is computed
    // from the name written into it.
    let bound = unsafe { libc::bind(fd, (&raw const addr).cast(), len) } == 0
        && unsafe { libc::listen(fd, 1024) } == 0;
    if !bound {
        // SAFETY: the descriptor opened above, which nothing else holds.
        unsafe { libc::close(fd) };
        return -1;
    }
    fd
}

/// Take a claim on the port at `address`: it counts as a sender for as long as
/// the descriptor stays open, in this process or - once sent - another.
///
/// `None` when the port is gone or does not track senders, which is also when
/// there is nothing for the claim to keep alive.
pub fn claim(address: Address) -> Option<libc::os::fd::OwnedFd> {
    use libc::os::fd::FromRawFd;
    let (addr, len) = senders_sockaddr(address).ok()?;
    let fd = stream_socket().ok()?;
    // SAFETY: a socket opened above. Non-blocking, so that a full backlog is a
    // refusal here rather than a wait on a port that is not accepting.
    let rc = unsafe { libc::connect(fd, (&raw const addr).cast(), len) };
    if rc < 0 {
        // SAFETY: the descriptor opened above, which nothing else holds.
        unsafe { libc::close(fd) };
        return None;
    }
    // SAFETY: an open descriptor this call owns.
    Some(unsafe { libc::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// A non-blocking, close-on-exec stream socket.
fn stream_socket() -> std::io::Result<c_int> {
    #[cfg(not(target_os = "macos"))]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    #[cfg(target_os = "macos")]
    let kind = libc::SOCK_STREAM;
    // SAFETY: a plain socket call with constant arguments.
    let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(target_os = "macos")]
    // SAFETY: the descriptor opened above.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    Ok(fd)
}

/// A socket suitable for a port: datagrams, close-on-exec.
///
/// `SOCK_CLOEXEC` because a port must not leak into a process that was never
/// given the right - a `posix_spawn` of an unrelated program would otherwise
/// inherit every port this process holds.
fn socket() -> std::io::Result<c_int> {
    // SAFETY: a plain socket call with constant arguments.
    #[cfg(not(target_os = "macos"))]
    let kind = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC;
    #[cfg(target_os = "macos")]
    let kind = libc::SOCK_DGRAM;
    let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    #[cfg(target_os = "macos")]
    if fd >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        let error = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(error);
    }
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(target_os = "macos")]
    if let Err(error) = make_room(fd) {
        // SAFETY: the descriptor opened above, which nothing else holds.
        unsafe { libc::close(fd) };
        return Err(error);
    }
    Ok(fd)
}

/// XNU starts a datagram socket with room to send 2 KB and to queue 4, which is
/// less than one message may be.
#[cfg(target_os = "macos")]
fn make_room(fd: c_int) -> std::io::Result<()> {
    /// A message, the pid in front of it and the control data beside it.
    const SEND: c_int = 2 * MAX_MESSAGE as c_int;
    const RECEIVE: c_int = 16 * MAX_MESSAGE as c_int;
    for (option, room) in [(libc::SO_SNDBUF, SEND), (libc::SO_RCVBUF, RECEIVE)] {
        // SAFETY: an `int` option read from a live local of that size.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                (&raw const room).cast(),
                core::mem::size_of::<c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Wait for `fd` to have a datagram. `timeout_ms` of `-1` waits forever.
fn poll_one(fd: c_int, timeout_ms: i32) -> bool {
    let mut entry = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one live `struct pollfd`, and the count matches.
        let rc = unsafe { libc::poll(&mut entry, 1, timeout_ms) };
        if rc < 0 && std::io::Error::last_os_error().errno() == Some(libc::EINTR) {
            // A signal is not a timeout. Restarting with the original timeout
            // can wait longer than asked; waking a `mach_msg` early would be
            // read as `MACH_RCV_TIMED_OUT`, which is the worse answer.
            continue;
        }
        return rc > 0;
    }
}

/// Wait for any of `fds` and answer with the index of the first that is ready.
///
/// This is what a port *set* receives on: Mach's set has no queue of its own, it
/// just names the members whose queues to look at.
pub fn poll_any(fds: &[c_int], timeout_ms: i32) -> Option<usize> {
    let mut entries: Vec<libc::pollfd> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    if entries.is_empty() {
        return None;
    }
    loop {
        // SAFETY: `entries` is exactly the number of live `struct pollfd` the
        // count names.
        let rc = unsafe {
            libc::poll(
                entries.as_mut_ptr(),
                entries.len() as libc::nfds_t,
                timeout_ms,
            )
        };
        if rc < 0 {
            if std::io::Error::last_os_error().errno() == Some(libc::EINTR) {
                continue;
            }
            return None;
        }
        if rc == 0 {
            return None;
        }
        return entries.iter().position(|e| e.revents & libc::POLLIN != 0);
    }
}

/// The largest number of rights one message can carry.
///
/// Mach has no such limit; `SCM_RIGHTS` does. Every right but a send-once one
/// travels with at least one descriptor, so no message carries more rights than
/// descriptors, and a fixed bound keeps the receive path from allocating on a
/// count the sender chose.
pub const MAX_RIGHTS: usize = MAX_FDS;

/// The most descriptors one message can carry, just under the kernel's limit of
/// 253 for one `SCM_RIGHTS`. A receive right is the port, its listener and the
/// claims on it; a send right is one claim.
pub const MAX_FDS: usize = 252;

fn control_len() -> usize {
    // SAFETY: `CMSG_SPACE` is arithmetic on its argument.
    unsafe { libc::CMSG_SPACE((MAX_FDS * core::mem::size_of::<c_int>()) as u32) as usize }
}

/// Room for the rights and, on Linux, the sender's `SCM_CREDENTIALS`.
fn receive_control_len() -> usize {
    #[cfg(target_os = "linux")]
    // SAFETY: `CMSG_SPACE` is arithmetic on its argument.
    let credentials =
        unsafe { libc::CMSG_SPACE(core::mem::size_of::<libc::ucred>() as u32) as usize };
    #[cfg(not(target_os = "linux"))]
    let credentials = 0;
    control_len() + credentials
}

/// Bytes in front of every datagram for the sender's own host pid, on hosts
/// whose kernel attaches no credentials to a Unix datagram.
///
/// FIXME (ACCURACY): the pid is the sender's word rather than the kernel's,
/// so a trailer's audit token is only as true as the process that sent it.
#[cfg(target_os = "linux")]
const STATED_PID: usize = 0;
#[cfg(not(target_os = "linux"))]
const STATED_PID: usize = core::mem::size_of::<i32>();

fn stated_pid() -> [u8; STATED_PID] {
    #[cfg(target_os = "linux")]
    return [];
    #[cfg(not(target_os = "linux"))]
    // SAFETY: no arguments.
    unsafe { libc::getpid() }.to_ne_bytes()
}

/// What a send does about a destination with no room for its message.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Full {
    /// Wait for room, on a host whose sockets can.
    Wait,
    /// Fail with `EAGAIN` or `ENOBUFS`.
    Refuse,
}

/// A sending socket for `destination` alone.
///
/// A datagram nobody has read is charged to the socket that sent it, so one
/// port nobody drains can fill the shared socket, and Mach blocks only the
/// senders to that port.
fn sender_for(destination: Address) -> std::io::Result<Arc<OwnedFd>> {
    use libc::os::fd::FromRawFd;
    /// Past this the least recently used goes. What it sent stays queued.
    const KEPT: usize = 64;
    static SENDERS: Mutex<Vec<(Address, Arc<OwnedFd>)>> = Mutex::new(Vec::new());

    let mut senders = SENDERS.lock().unwrap_or_else(|e| e.into_inner());
    let entry = match senders.iter().position(|(to, _)| *to == destination) {
        Some(at) => senders.remove(at),
        None => {
            if senders.len() >= KEPT {
                senders.remove(0);
            }
            // SAFETY: a socket just made, which nothing else owns.
            let made = unsafe { OwnedFd::from_raw_fd(socket()?) };
            (destination, Arc::new(made))
        }
    };
    let sender = entry.1.clone();
    senders.push(entry);
    Ok(sender)
}

/// Send `bytes` to `destination`, moving `fds` with it.
///
/// The descriptors are *not* closed here: a caller that moved a right closes its
/// own copy once the send has succeeded, and one that failed still holds the
/// right it was asked to move.
pub fn send(destination: Address, bytes: &[u8], fds: &[c_int]) -> std::io::Result<()> {
    send_unless(destination, bytes, fds, Full::Wait)
}

/// [`send`], with `full` saying what to do when there is no room.
pub fn send_unless(
    destination: Address,
    bytes: &[u8],
    fds: &[c_int],
    full: Full,
) -> std::io::Result<()> {
    use libc::os::fd::AsRawFd;
    /// One sending socket for the whole process.
    ///
    /// Unbound: a reply travels to a port named inside the message, never back
    /// to the source address of the datagram, so this end never needs a name.
    /// `sendmsg` is atomic per datagram, so the descriptor is shared freely.
    static SENDER: std::sync::OnceLock<Option<c_int>> = std::sync::OnceLock::new();

    let Some(sender) = *SENDER.get_or_init(|| socket().ok()) else {
        return Err(std::io::Error::other("no Mach sending socket"));
    };
    if fds.len() > MAX_FDS {
        return Err(libc::os::error::from_errno(libc::EMSGSIZE));
    }

    let (addr, addr_len) = sockaddr(destination)?;
    let stated = stated_pid();
    let mut iov = [
        libc::iovec {
            iov_base: stated.as_ptr() as *mut _,
            iov_len: stated.len(),
        },
        libc::iovec {
            iov_base: bytes.as_ptr() as *mut _,
            iov_len: bytes.len(),
        },
    ];
    let mut control = vec![0u8; control_len()];
    // SAFETY: `msghdr` is a plain C structure; zeroing it is what the header's
    // own examples do before filling in the fields used below.
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_name = (&raw const addr) as *mut _;
    msg.msg_namelen = addr_len;
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = iov.len() as _;

    if !fds.is_empty() {
        let payload = fds.len() * core::mem::size_of::<c_int>();
        // SAFETY: `control` is `control_len()` bytes, which is `CMSG_SPACE` for
        // the largest payload allowed, and `fds.len()` is within that.
        unsafe {
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(payload as u32) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(payload as u32) as _;
            core::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                payload,
            );
        }
    }

    let mut own: Option<Arc<OwnedFd>> = None;
    loop {
        let (from, flags) = match &own {
            None => (sender, libc::MSG_DONTWAIT),
            Some(own) if full == Full::Refuse => (own.as_raw_fd(), libc::MSG_DONTWAIT),
            Some(own) => (own.as_raw_fd(), 0),
        };
        // SAFETY: `msg` describes `bytes` and the control block above, both
        // still live.
        let sent = unsafe { libc::sendmsg(from, &msg, flags) };
        if sent >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        match error.errno() {
            Some(libc::EINTR) => continue,
            // Which of the shared socket and the destination is full is not
            // said, and only the destination's fullness is the caller's.
            Some(libc::EAGAIN) if own.is_none() => own = Some(sender_for(destination)?),
            // Not this datagram's: XNU connects the shared socket to each
            // destination for the length of a send, and one closing meanwhile
            // leaves its reset pending for whichever send comes next.
            Some(libc::ECONNRESET) => continue,
            _ => return Err(error),
        }
    }
}

/// Take one datagram from `fd`, with any descriptors that came with it.
///
/// `None` when nothing was waiting or the datagram was refused by [`admit`].
fn receive_from(fd: c_int) -> std::io::Result<Option<Datagram>> {
    let mut bytes = vec![0u8; STATED_PID + MAX_MESSAGE];
    let mut control = vec![0u8; receive_control_len()];
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: as in [`send`].
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = control.len() as _;

    let received = loop {
        // SAFETY: `msg` describes `bytes` and `control`, both live and of the
        // lengths recorded in it.
        #[cfg(not(target_os = "macos"))]
        let flags = libc::MSG_CMSG_CLOEXEC;
        #[cfg(target_os = "macos")]
        let flags = 0;
        let rc = unsafe { libc::recvmsg(fd, &mut msg, flags) };
        if rc >= 0 {
            break rc as usize;
        }
        let error = std::io::Error::last_os_error();
        match error.errno() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(None),
            _ => return Err(error),
        }
    };

    // SAFETY: `msg` was just filled in by `recvmsg`.
    let Some((fds, sender)) = (unsafe { admit(&msg) }) else {
        return Ok(None);
    };
    // No message is ever empty, so this is a socket shut for reading - which
    // `poll` reports ready forever.
    if received == 0 && fds.is_empty() && at_end(fd) {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }

    #[cfg(target_os = "macos")]
    for &fd in &fds {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            let error = std::io::Error::last_os_error();
            for fd in fds {
                unsafe { libc::close(fd) };
            }
            return Err(error);
        }
    }
    bytes.truncate(received);
    #[cfg(not(target_os = "linux"))]
    if bytes.len() < STATED_PID {
        for fd in fds {
            // SAFETY: a descriptor that just arrived and was never handed on.
            unsafe { libc::close(fd) };
        }
        return Ok(None);
    }
    #[cfg(not(target_os = "linux"))]
    let sender = sender.or(Some(i32::from_ne_bytes(
        bytes[..STATED_PID].try_into().expect("checked length"),
    )));
    bytes.drain(..STATED_PID);
    Ok(Some(Datagram { bytes, fds, sender }))
}

/// The bytes of the datagram [`receive_from`] would take next from `fd`.
///
/// `None` when nothing is waiting, or when it would be refused by [`admit`],
/// in which case it is taken off the queue.
fn peek_from(fd: c_int) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = vec![0u8; STATED_PID + MAX_MESSAGE];
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: as in [`send`].
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    // Only Linux says who sent it there. XNU's peek would copy out the rights
    // as the kernel holds them, not as descriptors.
    #[cfg(target_os = "linux")]
    let mut control = vec![0u8; receive_control_len()];
    #[cfg(target_os = "linux")]
    {
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len() as _;
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
    let received = loop {
        // SAFETY: `msg` describes live buffers of the lengths recorded in it.
        let rc = unsafe { libc::recvmsg(fd, &mut msg, flags) };
        if rc >= 0 {
            break rc as usize;
        }
        let error = std::io::Error::last_os_error();
        match error.errno() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(None),
            _ => return Err(error),
        }
    };
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `msg` was just filled in by `recvmsg`.
        let Some((fds, _)) = (unsafe { admit(&msg) }) else {
            receive_from(fd)?;
            return Ok(None);
        };
        for fd in fds {
            // SAFETY: this peek's own copies; the queued message keeps its own.
            unsafe { libc::close(fd) };
        }
    }
    // Too short to be a message, or the end of a socket shut for reading;
    // `receive_from` tells the two apart.
    if received <= STATED_PID {
        return Ok(None);
    }
    bytes.truncate(received);
    bytes.drain(..STATED_PID);
    Ok(Some(bytes))
}

/// Whether `fd` reads as at its end: nothing queued, and no waiting either.
fn at_end(fd: c_int) -> bool {
    let mut byte = 0u8;
    // SAFETY: one byte into a live local, without waiting or consuming.
    let rc = unsafe {
        libc::recv(
            fd,
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    rc == 0
}

/// The descriptors in a received control block and the sender's host pid, or
/// `None` - with every descriptor closed - when the sender may not reach this
/// process's ports.
///
/// # Safety
///
/// `msg`'s control block is a well-formed sequence of `cmsghdr`, as `recvmsg`
/// leaves it, and any `SCM_RIGHTS` in it are descriptors this process owns.
unsafe fn admit(msg: &libc::msghdr) -> Option<(Vec<c_int>, Option<i32>)> {
    let mut fds = Vec::new();
    #[cfg(target_os = "linux")]
    let mut sender: Option<libc::ucred> = None;
    // SAFETY: the caller's control block.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(msg);
        while !cmsg.is_null() {
            let payload = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
            match ((*cmsg).cmsg_level, (*cmsg).cmsg_type) {
                (libc::SOL_SOCKET, libc::SCM_RIGHTS) => {
                    let count = payload / core::mem::size_of::<c_int>();
                    let data = libc::CMSG_DATA(cmsg).cast::<c_int>();
                    for i in 0..count {
                        fds.push(data.add(i).read_unaligned());
                    }
                }
                #[cfg(target_os = "linux")]
                (libc::SOL_SOCKET, libc::SCM_CREDENTIALS)
                    if payload >= core::mem::size_of::<libc::ucred>() =>
                {
                    let credentials = libc::CMSG_DATA(cmsg).cast::<libc::ucred>();
                    sender = Some(credentials.read_unaligned());
                }
                _ => {}
            }
            cmsg = libc::CMSG_NXTHDR(msg, cmsg);
        }
    }
    // Missing credentials are refused too: `SO_PASSCRED` is set before the port
    // is bound, so only a truncated control block arrives without them.
    #[cfg(target_os = "linux")]
    let Some(sender) = sender.filter(|sender| same_user(sender.uid)) else {
        for fd in fds {
            // SAFETY: a descriptor that just arrived and was never handed on.
            unsafe { libc::close(fd) };
        }
        return None;
    };
    #[cfg(target_os = "linux")]
    return Some((fds, Some(sender.pid)));
    #[cfg(not(target_os = "linux"))]
    Some((fds, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_sent_to_a_bound_port_arrives_whole() {
        let port = Receiver::bind().expect("bind");
        send(port.address(), b"hello", &[]).expect("send");
        let message = port.receive(1000).expect("receive").expect("a message");
        assert_eq!(message.bytes, b"hello");
        assert!(message.fds.is_empty());
    }

    /// Nothing bound to an address is the same event as a dead port, and it has
    /// to be reported rather than silently dropped: it is how a client learns
    /// the other end is gone.
    #[test]
    fn a_send_to_an_address_nobody_holds_fails() {
        let error = send(fresh_address(), b"x", &[]).expect_err("no such port");
        assert!(matches!(
            error.errno(),
            Some(libc::ECONNREFUSED | libc::ENOENT)
        ));
    }

    /// Ports closing while others send must not fail a send to a live one,
    /// although every send goes through the same socket.
    #[test]
    fn a_port_closing_elsewhere_does_not_fail_a_send_to_a_live_one() {
        const SENDS: usize = 50_000;
        let live = Receiver::bind().expect("bind");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let churn = fresh_address();
        let workers: Vec<_> = (0..2)
            .map(|worker| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        match worker {
                            0 => drop(Receiver::bind_at(churn)),
                            _ => drop(send(churn, b"x", &[])),
                        }
                    }
                })
            })
            .collect();
        let mut failures = Vec::new();
        for _ in 0..SENDS {
            if let Err(error) = send(live.address(), b"x", &[]) {
                failures.push(error.errno());
            }
            // Keep the live port's queue from filling.
            while live.receive(0).expect("receive").is_some() {}
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(failures, [], "errnos of failed sends to a live port");
    }

    #[test]
    fn a_receive_with_a_timeout_gives_up_rather_than_waiting() {
        let port = Receiver::bind().expect("bind");
        let started = std::time::Instant::now();
        assert!(port.receive(50).expect("receive").is_none());
        assert!(started.elapsed() >= std::time::Duration::from_millis(40));
    }

    /// The property the whole design rests on: a receive right is a descriptor,
    /// so passing the descriptor passes the right - the adopting end answers on
    /// the same address the sender was bound to.
    #[test]
    fn a_receive_right_survives_being_passed_as_a_descriptor() {
        let mailbox = Receiver::bind().expect("mailbox");
        let moved = Receiver::bind().expect("the right being moved");
        let address = moved.address();

        let mut moved = Some(moved.into_parts());
        let fd = moved.as_ref().unwrap().fd;
        send(mailbox.address(), b"carrying a right", &[fd]).expect("send");
        // The kernel holds the in-flight reference, except where `handoff` has to.
        if !crate::mach::handoff::NEEDED {
            moved.take().unwrap().close();
        }

        let mut message = mailbox.receive(1000).expect("receive").expect("a message");
        if let Some(moved) = moved {
            moved.close();
        }
        let carried = message.take_fd(0).expect("a right came with it");
        // SAFETY: the descriptor just received, bound to `address`.
        let adopted = unsafe { Receiver::adopt(carried, -1, Vec::new(), true, address) };
        assert_eq!(adopted.address(), address);

        send(address, b"to the new holder", &[]).expect("send to the moved right");
        let arrived = adopted.receive(1000).expect("receive").expect("a message");
        assert_eq!(arrived.bytes, b"to the new holder");
    }

    #[test]
    fn a_message_too_large_for_the_caller_is_kept_for_the_next_receive() {
        let port = Receiver::bind().expect("bind");
        send(port.address(), b"first", &[]).expect("send");
        let refuse: &dyn Fn(&[u8]) -> bool = &|bytes| {
            assert_eq!(bytes, b"first");
            false
        };
        let left = port.receive_if(1000, Some(refuse)).expect("receive");
        assert!(matches!(left, Some(Arrival::Left(bytes)) if bytes == b"first"));
        assert!(port.ready());
        assert_eq!(port.peek().expect("peek").as_deref(), Some(&b"first"[..]));
        let again = port.receive(0).expect("receive").expect("the same message");
        assert_eq!(again.bytes, b"first");
    }

    /// A control block as `recvmsg` would leave it: `uid`'s credentials, when
    /// given, then `fds` as `SCM_RIGHTS`.
    #[cfg(target_os = "linux")]
    fn admit_crafted(uid: Option<libc::uid_t>, fds: &[c_int]) -> Option<(Vec<c_int>, Option<i32>)> {
        let mut control = vec![0u8; receive_control_len()];
        // SAFETY: as in [`send`].
        let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = control.len() as _;
        let rights = core::mem::size_of_val(fds);
        let credentials = core::mem::size_of::<libc::ucred>();
        // SAFETY: `control` has room for one credentials block and up to
        // `MAX_FDS` rights; each header is written inside it.
        unsafe {
            let mut used = 0;
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            if let Some(uid) = uid {
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_CREDENTIALS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(credentials as u32) as _;
                let sender = libc::ucred {
                    pid: libc::getpid(),
                    uid,
                    gid: libc::getgid(),
                };
                libc::CMSG_DATA(cmsg)
                    .cast::<libc::ucred>()
                    .write_unaligned(sender);
                used += libc::CMSG_SPACE(credentials as u32) as usize;
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(rights as u32) as _;
            core::ptr::copy_nonoverlapping(fds.as_ptr().cast(), libc::CMSG_DATA(cmsg), rights);
            used += libc::CMSG_SPACE(rights as u32) as usize;
            msg.msg_controllen = used as _;
            admit(&msg)
        }
    }

    #[cfg(target_os = "linux")]
    fn open_descriptor() -> c_int {
        // SAFETY: a plain socket call with constant arguments.
        unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) }
    }

    #[cfg(target_os = "linux")]
    fn is_open(fd: c_int) -> bool {
        // SAFETY: `F_GETFD` only queries the descriptor table.
        unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_datagram_from_another_user_is_dropped_with_its_rights() {
        let fd = open_descriptor();
        // SAFETY: `getuid` cannot fail.
        let other = unsafe { libc::getuid() }.wrapping_add(1);
        assert!(admit_crafted(Some(other), &[fd]).is_none());
        assert!(!is_open(fd), "the right it carried was closed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_datagram_without_credentials_is_dropped() {
        let fd = open_descriptor();
        assert!(admit_crafted(None, &[fd]).is_none());
        assert!(!is_open(fd));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_datagram_from_this_user_keeps_its_rights() {
        let fd = open_descriptor();
        // SAFETY: `getuid` cannot fail.
        let admitted = admit_crafted(Some(unsafe { libc::getuid() }), &[fd]);
        // SAFETY: `getpid` cannot fail.
        let me = unsafe { libc::getpid() };
        assert_eq!(
            admitted,
            Some((vec![fd], Some(me))),
            "the rights and the sender"
        );
        // SAFETY: the descriptor opened above, handed back by `admit`.
        unsafe { libc::close(fd) };
    }

    /// The credentials the kernel attaches are what lets a real message in.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_port_receives_credentials_with_every_datagram() {
        let port = Receiver::bind().expect("bind");
        let mut on: c_int = 0;
        let mut len = core::mem::size_of::<c_int>() as libc::socklen_t;
        // SAFETY: an `int` out-parameter of the length given.
        let rc = unsafe {
            libc::getsockopt(
                port.fd(),
                libc::SOL_SOCKET,
                libc::SO_PASSCRED,
                (&raw mut on).cast(),
                &mut len,
            )
        };
        assert_eq!((rc, on), (0, 1));
    }
}
