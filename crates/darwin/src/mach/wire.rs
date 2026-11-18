#[cfg(not(target_os = "linux"))]
use std::collections::VecDeque;
use std::ffi::c_int;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
#[cfg(not(target_os = "linux"))]
use std::os::{fd::AsRawFd, unix::net::UnixDatagram};
#[cfg(not(target_os = "linux"))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "linux")]
mod queue;

/// The rendezvous address of a port's transport.
pub type Address = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCredentials {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// A datagram as it crossed, with any rights that travelled with it still as
/// descriptors.
pub struct Datagram {
    pub bytes: Vec<u8>,
    pub fds: Vec<c_int>,
    pub peer: Option<PeerCredentials>,
    pub sequence: u32,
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
    #[cfg(not(target_os = "linux"))]
    fn try_clone(&self) -> std::io::Result<Self> {
        let mut copy = Self {
            bytes: self.bytes.clone(),
            fds: Vec::new(),
            peer: self.peer,
            sequence: self.sequence,
        };
        for &fd in &self.fds {
            // SAFETY: F_DUPFD_CLOEXEC creates a new descriptor owned by copy.
            let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
            if new < 0 {
                return Err(std::io::Error::last_os_error());
            }
            copy.fds.push(new);
        }
        Ok(copy)
    }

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

/// A fresh, unused port address.
pub fn fresh_address() -> Address {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        // Never zero: zero is `MACH_PORT_NULL`'s address and a null send right
        // must not be indistinguishable from a real one.
        let id = u64::from_ne_bytes(bytes);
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

/// BSD hosts bind a filesystem socket in Rosemary's private runtime directory.
#[cfg(not(target_os = "linux"))]
fn socket_path(address: Address) -> std::io::Result<std::path::PathBuf> {
    Ok(server::location::private_runtime_directory("mach")?.join(format!("{address:016x}")))
}

#[cfg(not(target_os = "linux"))]
fn senders_path(address: Address) -> std::io::Result<std::path::PathBuf> {
    Ok(
        server::location::private_runtime_directory("mach")?
            .join(format!("{address:016x}.senders")),
    )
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
    use std::os::unix::ffi::OsStrExt;
    let mut addr: libc::sockaddr_un = unsafe { core::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(std::io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as _;
    }
    let len = core::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    addr.sun_len = len as u8;
    Ok((addr, len as libc::socklen_t))
}

/// Whether anything still holds the receive right for `address`.
///
/// Asked by the name server, which has to tell a service that is running from
/// one whose process died without unregistering. A datagram `connect` is the
/// cheap way to find out: it fails with `ECONNREFUSED` when nothing is bound
/// and sends nothing when it succeeds, so a live holder never sees it.
#[cfg(target_os = "linux")]
pub fn is_bound(address: Address) -> bool {
    queue::is_bound(address)
}

#[cfg(not(target_os = "linux"))]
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
    pub queue: Vec<c_int>,
}

/// A persistent wakeup for every thread still waiting through an old receive
/// owner. Unlike the port's message notification, this is never drained: every
/// waiter must observe that its right moved.
struct Cancellation {
    read: c_int,
    write: c_int,
}

impl Cancellation {
    fn new() -> std::io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: constant eventfd flags; the returned descriptor is owned.
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            return Ok(Self {
                read: fd,
                write: fd,
            });
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut pipe = [-1; 2];
            // SAFETY: a two-element output array.
            if unsafe { libc::pipe(pipe.as_mut_ptr()) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            for fd in pipe {
                // SAFETY: descriptors just returned by pipe.
                unsafe {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    let flags = libc::fcntl(fd, libc::F_GETFL);
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
            Ok(Self {
                read: pipe[0],
                write: pipe[1],
            })
        }
    }

    fn signal(&self) {
        let value = 1u64;
        loop {
            // eventfd requires eight bytes; a pipe accepts the same payload.
            // SAFETY: the owned write descriptor and a live scalar.
            let written = unsafe {
                libc::write(
                    self.write,
                    (&raw const value).cast(),
                    core::mem::size_of_val(&value),
                )
            };
            if written >= 0 {
                return;
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                // A full counter/pipe is already persistently readable.
                Some(libc::EAGAIN) => return,
                _ => return,
            }
        }
    }
}

impl Drop for Cancellation {
    fn drop(&mut self) {
        // SAFETY: descriptors owned by this cancellation object.
        unsafe {
            libc::close(self.read);
            if self.write != self.read {
                libc::close(self.write);
            }
        }
    }
}

fn duplicate(fd: c_int) -> std::io::Result<OwnedFd> {
    // SAFETY: F_DUPFD_CLOEXEC creates an independently owned descriptor.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the successful fcntl result is newly owned.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

/// The end of a port that messages arrive at: a receive right.
pub struct Receiver {
    fd: c_int,
    /// The listener send rights to this port hold a claim on, or `-1` when it
    /// could not be made - in which case no-senders is never reported.
    senders: c_int,
    address: Address,
    active: AtomicBool,
    cancellation: Cancellation,
    #[cfg(target_os = "linux")]
    queue: Option<queue::Receiver>,
    #[cfg(not(target_os = "linux"))]
    held: Mutex<VecDeque<Datagram>>,
    #[cfg(not(target_os = "linux"))]
    sequence: std::sync::atomic::AtomicU32,
    #[cfg(not(target_os = "linux"))]
    context: std::sync::atomic::AtomicU64,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let active = self.active.load(Ordering::Acquire);
        // SAFETY: this type's own descriptor. A transfer duplicates it before
        // revoking this owner, so closing the old copy cannot close the new one.
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
        }
        if self.senders >= 0 {
            if active {
                // Before the close, so the registry never polls a reused number.
                for claim in super::senders::untrack(self.address)
                    .map(|taken| taken.claims)
                    .unwrap_or_default()
                {
                    // SAFETY: a claim the registry accepted and handed back.
                    unsafe { libc::close(claim) };
                }
            }
            // SAFETY: this owner's copy of the listener.
            unsafe { libc::close(self.senders) };
        }
        #[cfg(not(target_os = "linux"))]
        if active {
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
            let address = fresh_address();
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
                #[cfg(target_os = "linux")]
                let queue = match queue::Receiver::bind(address) {
                    Ok(queue) => queue,
                    Err(error) => {
                        // SAFETY: the notification socket has not been shared.
                        unsafe { libc::close(fd) };
                        return Err(error);
                    }
                };
                let senders = listen_for_senders(address);
                let cancellation = match Cancellation::new() {
                    Ok(cancellation) => cancellation,
                    Err(error) => {
                        // The queue owns its descriptors and removes its path.
                        #[cfg(target_os = "linux")]
                        drop(queue);
                        // SAFETY: neither socket has been shared or registered.
                        unsafe {
                            libc::close(fd);
                            if senders >= 0 {
                                libc::close(senders);
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        for path in [socket_path(address), senders_path(address)]
                            .into_iter()
                            .flatten()
                        {
                            let _ = std::fs::remove_file(path);
                        }
                        return Err(error);
                    }
                };
                if senders >= 0 {
                    super::senders::track(address, senders, true, Vec::new());
                }
                return Ok(Receiver {
                    fd,
                    senders,
                    address,
                    active: AtomicBool::new(true),
                    cancellation,
                    #[cfg(target_os = "linux")]
                    queue: Some(queue),
                    #[cfg(not(target_os = "linux"))]
                    held: Mutex::default(),
                    #[cfg(not(target_os = "linux"))]
                    sequence: std::sync::atomic::AtomicU32::new(0),
                    #[cfg(not(target_os = "linux"))]
                    context: std::sync::atomic::AtomicU64::new(0),
                });
            }
            let taken = std::io::Error::last_os_error();
            // SAFETY: the descriptor opened above, which nothing else holds.
            unsafe { libc::close(fd) };
            if taken.raw_os_error() != Some(libc::EADDRINUSE) {
                return Err(taken);
            }
        }
        Err(std::io::Error::other("no free Mach port address"))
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
        queue_parts: Vec<c_int>,
    ) -> std::io::Result<Self> {
        let cancellation = match Cancellation::new() {
            Ok(cancellation) => cancellation,
            Err(error) => {
                // SAFETY: adoption owns every descriptor it was handed.
                for descriptor in [fd, senders].into_iter().chain(claims).chain(queue_parts) {
                    if descriptor >= 0 {
                        unsafe { libc::close(descriptor) };
                    }
                }
                return Err(error);
            }
        };
        #[cfg(target_os = "linux")]
        let queue = match unsafe { queue::Receiver::adopt(address, queue_parts.clone()) } {
            Ok(queue) => queue,
            Err(error) => {
                // SAFETY: these transferred descriptors have not been adopted.
                for descriptor in [fd, senders].into_iter().chain(claims).chain(queue_parts) {
                    if descriptor >= 0 {
                        unsafe { libc::close(descriptor) };
                    }
                }
                return Err(error);
            }
        };
        #[cfg(not(target_os = "linux"))]
        let (held, sequence, context) = match unpack_portable_queue(&queue_parts) {
            Ok(parts) => parts,
            Err(error) => {
                // SAFETY: none of the incoming descriptors were handed on.
                for descriptor in [fd, senders].into_iter().chain(claims).chain(queue_parts) {
                    if descriptor >= 0 {
                        unsafe { libc::close(descriptor) };
                    }
                }
                return Err(error);
            }
        };
        if senders >= 0 {
            super::senders::track(address, senders, complete, claims);
        } else {
            for claim in claims {
                // SAFETY: descriptors handed over to this call.
                unsafe { libc::close(claim) };
            }
        }
        Ok(Receiver {
            fd,
            senders,
            address,
            active: AtomicBool::new(true),
            cancellation,
            #[cfg(target_os = "linux")]
            queue: Some(queue),
            #[cfg(not(target_os = "linux"))]
            held: Mutex::new(held),
            #[cfg(not(target_os = "linux"))]
            sequence: std::sync::atomic::AtomicU32::new(sequence),
            #[cfg(not(target_os = "linux"))]
            context: std::sync::atomic::AtomicU64::new(context),
        })
    }

    pub fn address(&self) -> Address {
        self.address
    }

    pub fn fd(&self) -> c_int {
        self.fd
    }

    pub fn cancellation_fd(&self) -> c_int {
        self.cancellation.read
    }

    /// Reassign this transport to a new receive owner while revoking every
    /// outstanding waiter through the old owner.
    pub fn transfer(&self) -> std::io::Result<Self> {
        if !self.active.load(Ordering::Acquire) {
            return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
        }

        let fd = duplicate(self.fd)?;
        let senders = (self.senders >= 0)
            .then(|| duplicate(self.senders))
            .transpose()?;
        let cancellation = Cancellation::new()?;

        #[cfg(target_os = "linux")]
        let queue = self
            .queue
            .as_ref()
            .expect("live receive queue")
            .transfer()?;

        #[cfg(not(target_os = "linux"))]
        let (held, sequence, context) = {
            let mut old = self.held.lock().unwrap_or_else(|e| e.into_inner());
            if !self.active.load(Ordering::Acquire) {
                return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
            }
            self.active.store(false, Ordering::Release);
            (
                Mutex::new(std::mem::take(&mut *old)),
                self.sequence.load(Ordering::Acquire),
                self.context.load(Ordering::Acquire),
            )
        };

        let taken = (self.senders >= 0)
            .then(|| super::senders::untrack(self.address))
            .flatten();
        #[cfg(target_os = "linux")]
        self.active.store(false, Ordering::Release);
        self.cancellation.signal();

        let senders_fd = senders.map_or(-1, IntoRawFd::into_raw_fd);
        if senders_fd >= 0 {
            super::senders::track(
                self.address,
                senders_fd,
                taken.as_ref().is_some_and(|taken| taken.complete),
                taken.map(|taken| taken.claims).unwrap_or_default(),
            );
        }

        Ok(Self {
            fd: fd.into_raw_fd(),
            senders: senders_fd,
            address: self.address,
            active: AtomicBool::new(true),
            cancellation,
            #[cfg(target_os = "linux")]
            queue: Some(queue),
            #[cfg(not(target_os = "linux"))]
            held,
            #[cfg(not(target_os = "linux"))]
            sequence: std::sync::atomic::AtomicU32::new(sequence),
            #[cfg(not(target_os = "linux"))]
            context: std::sync::atomic::AtomicU64::new(context),
        })
    }

    pub fn context(&self) -> u64 {
        #[cfg(target_os = "linux")]
        return self.queue.as_ref().expect("live receive queue").context();
        #[cfg(not(target_os = "linux"))]
        self.context.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn set_context(&self, context: u64) {
        #[cfg(target_os = "linux")]
        self.queue
            .as_ref()
            .expect("live receive queue")
            .set_context(context);
        #[cfg(not(target_os = "linux"))]
        self.context
            .store(context, std::sync::atomic::Ordering::Release);
    }

    /// Release the transport to the caller after packaging any peeked prefix.
    pub fn take_parts(&mut self) -> std::io::Result<Moved> {
        debug_assert!(self.active.load(Ordering::Acquire));
        #[cfg(target_os = "linux")]
        let queue = self
            .queue
            .as_mut()
            .expect("live receive queue")
            .take_parts()?;
        #[cfg(not(target_os = "linux"))]
        let queue = self.pack_portable_queue()?;
        let taken = match self.senders >= 0 {
            true => super::senders::untrack(self.address),
            false => None,
        };
        self.active.store(false, Ordering::Release);
        Ok(Moved {
            fd: std::mem::replace(&mut self.fd, -1),
            senders: std::mem::replace(&mut self.senders, -1),
            complete: taken.as_ref().is_some_and(|t| t.complete),
            claims: taken.map(|t| t.claims).unwrap_or_default(),
            queue,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn pack_portable_queue(&mut self) -> std::io::Result<Vec<c_int>> {
        let held = self.held.get_mut().unwrap_or_else(|e| e.into_inner());
        let sequence = *self.sequence.get_mut();
        let context = *self.context.get_mut();
        if held.is_empty() && sequence == 0 && context == 0 {
            return Ok(Vec::new());
        }
        let (package, sender) = UnixDatagram::pair()?;
        let mut metadata = [0u8; 12];
        metadata[..4].copy_from_slice(&sequence.to_le_bytes());
        metadata[4..].copy_from_slice(&context.to_le_bytes());
        send_packet(sender.as_raw_fd(), None, &metadata, &[])?;
        for packet in &*held {
            send_packet(sender.as_raw_fd(), None, &packet.bytes, &packet.fds)?;
        }
        held.clear();
        Ok(vec![package.into_raw_fd()])
    }

    pub fn queue_limit(&self) -> std::io::Result<u32> {
        #[cfg(target_os = "linux")]
        return Ok(self.queue.as_ref().expect("live receive queue").limit());
        #[cfg(not(target_os = "linux"))]
        Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
    }

    pub fn set_queue_limit(&self, limit: u32) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        return self
            .queue
            .as_ref()
            .expect("live receive queue")
            .set_limit(limit);
        #[cfg(not(target_os = "linux"))]
        {
            let _ = limit;
            Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
        }
    }

    /// Make room for subsequent arrival notifications without changing readiness.
    pub fn prepare_poll(&self) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        return self
            .queue
            .as_ref()
            .expect("live receive queue")
            .prepare_poll(self.fd);
        #[cfg(not(target_os = "linux"))]
        Ok(())
    }

    /// Whether a message is waiting, without removing it from the queue.
    pub fn ready(&self) -> bool {
        self.receive_filtered(0, &|_| true)
            .is_ok_and(|message| message.is_some())
    }

    pub fn receive(&self, timeout_ms: i32) -> std::io::Result<Option<Datagram>> {
        self.receive_filtered(timeout_ms, &|_| false)
    }

    /// Inspect an absolute receive sequence, counting zero as the head.
    pub fn peek(&self, sequence: u32) -> std::io::Result<Option<Datagram>> {
        #[cfg(target_os = "linux")]
        return self
            .queue
            .as_ref()
            .expect("live receive queue")
            .peek(self.fd, sequence);
        #[cfg(not(target_os = "linux"))]
        {
            let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            if !self.active.load(Ordering::Acquire) {
                return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
            }
            let first = self.sequence.load(Ordering::Relaxed);
            let sequence = if sequence == 0 { first } else { sequence };
            let Some(offset) = sequence.checked_sub(first).map(|offset| offset as usize) else {
                return Ok(None);
            };
            while held.len() <= offset {
                let Some(packet) = receive_from_with_flags(self.fd, libc::MSG_DONTWAIT)? else {
                    return Ok(None);
                };
                held.push_back(packet);
            }
            held[offset].try_clone().map(|mut packet| {
                packet.sequence = sequence;
                Some(packet)
            })
        }
    }

    /// A retained packet stays in the kernel, including its carried rights.
    pub fn receive_filtered(
        &self,
        timeout_ms: i32,
        retain: &impl Fn(&[u8]) -> bool,
    ) -> std::io::Result<Option<Datagram>> {
        #[cfg(target_os = "linux")]
        return self.queue.as_ref().expect("live receive queue").receive(
            self.fd,
            self.cancellation.read,
            timeout_ms,
            retain,
        );
        #[cfg(not(target_os = "linux"))]
        {
            let deadline = Deadline::after(timeout_ms);
            loop {
                if !self.active.load(Ordering::Acquire) {
                    return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
                }
                let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
                if held.is_empty() {
                    drop(held);
                    match poll_any(&[self.fd, self.cancellation.read], deadline.remaining_ms()) {
                        Some(1) => {
                            return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
                        }
                        Some(0) => {}
                        Some(_) => unreachable!(),
                        None => return Ok(None),
                    }
                    held = self.held.lock().unwrap_or_else(|e| e.into_inner());
                    if !self.active.load(Ordering::Acquire) {
                        return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
                    }
                    if held.is_empty()
                        && let Some(packet) = receive_from_with_flags(self.fd, libc::MSG_DONTWAIT)?
                    {
                        held.push_back(packet);
                    }
                }
                let Some(message) = held.front() else {
                    if deadline.remaining_ms() == 0 {
                        return Ok(None);
                    }
                    continue;
                };
                if retain(&message.bytes) {
                    return message.try_clone().map(|mut message| {
                        message.sequence = self.sequence.load(std::sync::atomic::Ordering::Relaxed);
                        Some(message)
                    });
                }
                return Ok(held.pop_front().map(|mut message| {
                    message.sequence = self
                        .sequence
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    message
                }));
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn unpack_portable_queue(parts: &[c_int]) -> std::io::Result<(VecDeque<Datagram>, u32, u64)> {
    let mut held = VecDeque::new();
    let invalid = || std::io::Error::from_raw_os_error(libc::EINVAL);
    let [package] = parts else {
        return if parts.is_empty() {
            Ok((held, 0, 0))
        } else {
            Err(invalid())
        };
    };
    let metadata = receive_from_with_flags(*package, libc::MSG_DONTWAIT)?.ok_or_else(invalid)?;
    if metadata.bytes.len() != 12 || !metadata.fds.is_empty() {
        return Err(invalid());
    }
    let sequence = u32::from_le_bytes(metadata.bytes[..4].try_into().unwrap());
    let context = u64::from_le_bytes(metadata.bytes[4..].try_into().unwrap());
    while let Some(packet) = receive_from_with_flags(*package, libc::MSG_DONTWAIT)? {
        held.push_back(packet);
    }
    // SAFETY: the caller passed ownership and all records are now unpacked.
    unsafe { libc::close(*package) };
    Ok((held, sequence, context))
}

pub fn receive_owner_changed(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESTALE)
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

    pub fn from_timeout(timeout: Option<u32>) -> Self {
        Self(
            timeout
                .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms as u64)),
        )
    }

    pub fn remaining(&self) -> Option<std::time::Duration> {
        self.0
            .map(|at| at.saturating_duration_since(std::time::Instant::now()))
    }

    /// What is left, rounded up so poll does not expire a deadline early.
    pub fn remaining_ms(&self) -> i32 {
        self.remaining().map_or(-1, |duration| {
            duration
                .as_nanos()
                .div_ceil(1_000_000)
                .min(i32::MAX as u128) as i32
        })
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
pub fn claim(address: Address) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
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
    Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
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
    match fd < 0 {
        true => Err(std::io::Error::last_os_error()),
        false => Ok(fd),
    }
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
        if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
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
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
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
    unsafe { libc::CMSG_SPACE(((MAX_FDS + 1) * core::mem::size_of::<c_int>()) as u32) as usize }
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

/// Send `bytes` to `destination`, moving `fds` with it.
///
/// The descriptors are *not* closed here: a caller that moved a right closes its
/// own copy once the send has succeeded, and one that failed still holds the
/// right it was asked to move.
pub fn send(destination: Address, bytes: &[u8], fds: &[c_int]) -> std::io::Result<()> {
    send_with_options(destination, bytes, fds, None, false)
}

pub fn send_with_options(
    destination: Address,
    bytes: &[u8],
    fds: &[c_int],
    timeout: Option<u32>,
    bypass: bool,
) -> std::io::Result<()> {
    if fds.len() > MAX_FDS {
        return Err(std::io::Error::from_raw_os_error(libc::EMSGSIZE));
    }
    #[cfg(target_os = "linux")]
    return queue::send(destination, bytes, fds, timeout, bypass);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (timeout, bypass);
        let sender = socket()?;
        let destination = sockaddr(destination)?;
        let result = send_packet(sender, Some(destination), bytes, fds);
        // SAFETY: this sending socket is not shared.
        unsafe { libc::close(sender) };
        result
    }
}

#[cfg(target_os = "linux")]
fn signal(address: Address) -> std::io::Result<()> {
    let sender = socket()?;
    let result = send_packet(sender, Some(sockaddr(address)?), &[1], &[]);
    // SAFETY: this notification socket is not shared.
    unsafe { libc::close(sender) };
    match result {
        Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => Ok(()),
        result => result,
    }
}

fn send_packet(
    sender: c_int,
    destination: Option<(libc::sockaddr_un, libc::socklen_t)>,
    bytes: &[u8],
    fds: &[c_int],
) -> std::io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut _,
        iov_len: bytes.len(),
    };
    let mut control = vec![0u8; control_len()];
    // SAFETY: `msghdr` is a plain C structure; zeroing it is what the header's
    // own examples do before filling in the fields used below.
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    if let Some((ref addr, len)) = destination {
        msg.msg_name = (addr as *const libc::sockaddr_un).cast_mut().cast();
        msg.msg_namelen = len;
    }
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;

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

    loop {
        // SAFETY: `msg` describes `bytes` and the control block above, both
        // still live.
        let sent = unsafe { libc::sendmsg(sender, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
        if sent >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(error);
    }
}

/// Take one datagram from `fd`, with any descriptors that came with it.
///
/// `None` when nothing was waiting or the datagram was refused by [`admit`].
fn receive_from_with_flags(fd: c_int, extra_flags: c_int) -> std::io::Result<Option<Datagram>> {
    let mut bytes = vec![0u8; MAX_MESSAGE + 512];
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
        let rc = unsafe { libc::recvmsg(fd, &mut msg, flags | extra_flags) };
        if rc >= 0 {
            break rc as usize;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => return Ok(None),
            _ => return Err(error),
        }
    };

    // SAFETY: `msg` was just filled in by `recvmsg`.
    let Some((fds, peer)) = (unsafe { admit(&msg) }) else {
        return Ok(None);
    };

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
    if msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        for fd in fds {
            unsafe { libc::close(fd) };
        }
        return Err(std::io::Error::from_raw_os_error(libc::EMSGSIZE));
    }
    bytes.truncate(received);
    Ok(Some(Datagram {
        bytes,
        fds,
        peer,
        sequence: 0,
    }))
}

/// The descriptors in a received control block and the sender's credentials, or
/// `None` - with every descriptor closed - when the sender may not reach this
/// process's ports.
///
/// # Safety
///
/// `msg`'s control block is a well-formed sequence of `cmsghdr`, as `recvmsg`
/// leaves it, and any `SCM_RIGHTS` in it are descriptors this process owns.
unsafe fn admit(msg: &libc::msghdr) -> Option<(Vec<c_int>, Option<PeerCredentials>)> {
    let mut fds = Vec::new();
    #[cfg(target_os = "linux")]
    let mut sender = None;
    #[cfg(not(target_os = "linux"))]
    let sender = None;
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
                    let credentials = credentials.read_unaligned();
                    sender = Some(PeerCredentials {
                        pid: credentials.pid,
                        uid: credentials.uid,
                        gid: credentials.gid,
                    });
                }
                _ => {}
            }
            cmsg = libc::CMSG_NXTHDR(msg, cmsg);
        }
    }
    // Missing credentials are refused too: `SO_PASSCRED` is set before the port
    // is bound, so only a truncated control block arrives without them.
    #[cfg(target_os = "linux")]
    if !sender.is_some_and(|peer| same_user(peer.uid)) {
        for fd in fds {
            // SAFETY: a descriptor that just arrived and was never handed on.
            unsafe { libc::close(fd) };
        }
        return None;
    }
    Some((fds, sender))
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
            error.raw_os_error(),
            Some(libc::ECONNREFUSED | libc::ENOENT)
        ));
    }

    #[test]
    fn a_receive_with_a_timeout_gives_up_rather_than_waiting() {
        let port = Receiver::bind().expect("bind");
        let started = std::time::Instant::now();
        assert!(port.receive(50).expect("receive").is_none());
        assert!(started.elapsed() >= std::time::Duration::from_millis(40));
    }

    #[test]
    fn transferring_a_receive_right_wakes_every_old_waiter_and_preserves_state() {
        let port = std::sync::Arc::new(Receiver::bind().expect("bind"));
        port.set_queue_limit(9).expect("limit");
        port.set_context(0x1234_5678_9abc_def0);

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
        let waiters: Vec<_> = (0..4)
            .map(|_| {
                let port = std::sync::Arc::clone(&port);
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    port.receive(-1)
                })
            })
            .collect();
        barrier.wait();

        let moved = port.transfer().expect("transfer");
        for waiter in waiters {
            let error = match waiter.join().expect("waiter") {
                Err(error) => error,
                Ok(_) => panic!("an old waiter consumed from the moved right"),
            };
            assert!(receive_owner_changed(&error));
        }
        assert_eq!(moved.queue_limit().expect("limit"), 9);
        assert_eq!(moved.context(), 0x1234_5678_9abc_def0);
        send(moved.address(), b"peeked across transfer", &[]).expect("send");
        moved
            .receive_filtered(0, &|_| true)
            .expect("peek")
            .expect("peeked message");
        let moved_again = moved.transfer().expect("second transfer");
        let error = match moved.receive(0) {
            Err(error) => error,
            Ok(_) => panic!("the intermediate owner was not revoked"),
        };
        assert!(receive_owner_changed(&error));
        assert_eq!(
            moved_again
                .receive(0)
                .expect("receive")
                .expect("peeked message")
                .bytes,
            b"peeked across transfer"
        );
        send(moved_again.address(), b"new owner", &[]).expect("send");
        assert_eq!(
            moved_again
                .receive(1000)
                .expect("receive")
                .expect("new message")
                .bytes,
            b"new owner"
        );
    }

    /// The property the whole design rests on: a receive right is a descriptor,
    /// so passing the descriptor passes the right - the adopting end answers on
    /// the same address the sender was bound to.
    #[test]
    fn a_receive_right_survives_being_passed_as_a_descriptor() {
        let mailbox = Receiver::bind().expect("mailbox");
        let mut moved = Receiver::bind().expect("the right being moved");
        let address = moved.address();

        let moved = moved.take_parts().expect("package the receive right");
        let (fd, senders) = (moved.fd, moved.senders);
        let mut fds = vec![fd];
        fds.extend_from_slice(&moved.queue);
        send(mailbox.address(), b"carrying a right", &fds).expect("send");
        // SAFETY: the sender's own copies, no longer used - the kernel holds the
        // in-flight reference until the receive below.
        unsafe {
            libc::close(fd);
            libc::close(senders);
            for fd in moved.queue {
                libc::close(fd);
            }
        }

        assert!(is_bound(address));
        send(address, b"sent while the right is in transit", &[]).expect("in-transit send");
        let mut message = mailbox.receive(1000).expect("receive").expect("a message");
        let carried = message.take_fd(0).expect("a right came with it");
        // SAFETY: the descriptor just received, bound to `address`.
        let queue = (1..message.fds.len())
            .map(|i| message.take_fd(i).unwrap())
            .collect();
        let adopted = unsafe { Receiver::adopt(carried, -1, Vec::new(), true, address, queue) }
            .expect("adopt");
        assert_eq!(adopted.address(), address);

        let in_transit = adopted
            .receive(1000)
            .expect("receive")
            .expect("in-transit message");
        assert_eq!(in_transit.bytes, b"sent while the right is in transit");
        send(address, b"to the new holder", &[]).expect("send to the moved right");
        let arrived = adopted.receive(1000).expect("receive").expect("a message");
        assert_eq!(arrived.bytes, b"to the new holder");
    }

    #[test]
    fn a_message_too_large_for_the_caller_is_kept_for_the_next_receive() {
        let port = Receiver::bind().expect("bind");
        send(port.address(), b"first", &[]).expect("send");
        let _preview = port
            .receive_filtered(1000, &|_| true)
            .expect("receive")
            .expect("a message");
        assert!(port.ready());
        let again = port.receive(0).expect("receive").expect("the held message");
        assert_eq!(again.bytes, b"first");
    }

    /// A control block as `recvmsg` would leave it: `uid`'s credentials, when
    /// given, then `fds` as `SCM_RIGHTS`.
    #[cfg(target_os = "linux")]
    fn admit_crafted(
        uid: Option<libc::uid_t>,
        fds: &[c_int],
    ) -> Option<(Vec<c_int>, Option<PeerCredentials>)> {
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
        // SAFETY: these getters have no pointer arguments or preconditions.
        let me = unsafe {
            PeerCredentials {
                pid: libc::getpid(),
                uid: libc::getuid(),
                gid: libc::getgid(),
            }
        };
        let admitted = admit_crafted(Some(me.uid), &[fd]);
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
