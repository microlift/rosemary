use std::collections::VecDeque;
use std::ffi::c_int;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use super::{Address, Datagram, Deadline};

pub const DEFAULT_LIMIT: u32 = 5;
pub const MAX_LIMIT: u32 = 1024;
const KERNEL_LIMIT: usize = 65534;
const WORDS: usize = KERNEL_LIMIT.div_ceil(u64::BITS as usize);
// Header v4 adds a receive-owner generation; older mappings must not be
// reinterpreted because their following fields are at different offsets.
const MAGIC: u64 = 0x3451_4d48_4352_5352;
const OWNER: i64 = 0;
const MUTEX: i64 = 1;
const SLOTS: i64 = 8;
const DEATH_RECHECK: Duration = Duration::from_millis(50);

#[repr(C)]
struct Header {
    magic: AtomicU64,
    owner_generation: AtomicU64,
    limit: AtomicU32,
    sequence: AtomicU32,
    next_ticket: AtomicU64,
    occupied: [AtomicU64; WORDS],
    waiting: [AtomicU64; WORDS],
    tickets: [AtomicU64; KERNEL_LIMIT],
    received_sequence: AtomicU32,
    context: AtomicU64,
}

struct State {
    file: File,
    header: NonNull<Header>,
}

// SAFETY: the mapping outlives its users; fields are atomic and changes use an OFD lock.
unsafe impl Send for State {}
// SAFETY: each mutex acquisition opens a distinct file description, including within a process.
unsafe impl Sync for State {}

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: the mapping created by map, with its original length.
        unsafe { libc::munmap(self.header.as_ptr().cast(), size_of::<Header>()) };
    }
}

fn path(address: Address) -> io::Result<PathBuf> {
    Ok(server::location::private_runtime_directory("mach")?.join(format!("{address:016x}.queue")))
}

fn reopen(fd: c_int) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    const PREFIX: &[u8] = b"/proc/self/fd/";
    let mut path_buf = [0u8; 32];
    path_buf[..PREFIX.len()].copy_from_slice(PREFIX);
    let mut digits = [0u8; 12];
    let mut n = fd as u32;
    let mut d_len = 0usize;
    loop {
        digits[d_len] = b'0' + (n % 10) as u8;
        d_len += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for i in 0..d_len {
        path_buf[PREFIX.len() + i] = digits[d_len - 1 - i];
    }
    path_buf[PREFIX.len() + d_len] = 0;
    loop {
        // SAFETY: `path_buf` is a NUL-terminated stack string.
        let opened =
            unsafe { libc::open(path_buf.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC) };
        if opened >= 0 {
            // SAFETY: `open` just returned a fresh owned descriptor.
            return Ok(unsafe { File::from_raw_fd(opened) });
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

fn range_lock(fd: c_int, offset: i64, kind: libc::c_short, wait: bool) -> io::Result<()> {
    let lock = libc::flock {
        l_type: kind,
        l_whence: libc::SEEK_SET as _,
        l_start: offset,
        l_len: 1,
        l_pid: 0,
    };
    loop {
        // SAFETY: a live descriptor and a fully initialized flock.
        if unsafe {
            libc::fcntl(
                fd,
                if wait {
                    libc::F_OFD_SETLKW
                } else {
                    libc::F_OFD_SETLK
                },
                &lock,
            )
        } == 0
        {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

fn locked(fd: c_int, offset: i64) -> io::Result<bool> {
    let mut lock = libc::flock {
        l_type: libc::F_WRLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: offset,
        l_len: 1,
        l_pid: 0,
    };
    // SAFETY: GETLK only writes the initialized flock supplied here.
    if unsafe { libc::fcntl(fd, libc::F_OFD_GETLK, &mut lock) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(lock.l_type != libc::F_UNLCK as _)
}

struct Guard<'a> {
    state: &'a State,
    mutex: File,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let _ = range_lock(self.mutex.as_raw_fd(), MUTEX, libc::F_UNLCK as _, false);
    }
}

impl State {
    fn map(file: File) -> io::Result<Self> {
        let meta = file.metadata()?;
        // SAFETY: getuid has no preconditions.
        if meta.uid() != unsafe { libc::getuid() }
            || meta.mode() & 0o077 != 0
            || meta.len() != size_of::<Header>() as u64
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        // SAFETY: the file has the full mapping length and remains owned by State.
        let memory = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size_of::<Header>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if memory == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file,
            header: NonNull::new(memory.cast()).expect("mmap returned null"),
        })
    }

    fn open(address: Address) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path(address)?)?;
        let state = Self::map(file)?;
        if state.header().magic.load(Ordering::Acquire) != MAGIC {
            return Err(io::Error::from_raw_os_error(libc::ECONNREFUSED));
        }
        Ok(state)
    }

    fn header(&self) -> &Header {
        // SAFETY: map checks the file length; all fields use shared atomics.
        unsafe { self.header.as_ref() }
    }

    fn lock(&self) -> io::Result<Guard<'_>> {
        // dup would share OFD locks and would not exclude threads in this process.
        let mutex = reopen(self.file.as_raw_fd())?;
        range_lock(mutex.as_raw_fd(), MUTEX, libc::F_WRLCK as _, true)?;
        Ok(Guard { state: self, mutex })
    }

    fn alive(&self) -> io::Result<bool> {
        locked(self.file.as_raw_fd(), OWNER)
    }

    fn wake(&self) {
        let sequence = &self.header().sequence;
        sequence.fetch_add(1, Ordering::Release);
        // SAFETY: this aligned shared atomic stays mapped during the syscall.
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                sequence.as_ptr(),
                libc::FUTEX_WAKE,
                c_int::MAX,
            );
        }
    }

    fn wait(&self, sequence: u32, deadline: &Deadline) {
        let duration = deadline
            .remaining()
            .map_or(DEATH_RECHECK, |d| d.min(DEATH_RECHECK));
        let timeout = libc::timespec {
            tv_sec: duration.as_secs() as _,
            tv_nsec: duration.subsec_nanos() as _,
        };
        // OFD release on process death does not increment the futex sequence.
        // SAFETY: the shared atomic and timespec stay live for this bounded wait.
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                self.header().sequence.as_ptr(),
                libc::FUTEX_WAIT,
                sequence,
                &timeout,
            );
        }
    }
}

impl Guard<'_> {
    fn snapshot(&self) -> io::Result<(usize, Option<usize>, usize)> {
        let mut count = 0;
        let mut vacant = None;
        let mut released = 0;
        for word in 0..WORDS {
            let occupied = &self.state.header().occupied[word];
            let waiting = &self.state.header().waiting[word];
            let original = occupied.load(Ordering::Relaxed);
            let original_waiting = waiting.load(Ordering::Relaxed);
            let mut live = original | original_waiting;
            let mut scan = live;
            while scan != 0 {
                let bit = scan.trailing_zeros() as usize;
                let slot = word * u64::BITS as usize + bit;
                if !locked(self.state.file.as_raw_fd(), SLOTS + slot as i64)? {
                    live &= !(1u64 << bit);
                }
                scan &= scan - 1;
            }
            let current = original & live;
            let current_waiting = original_waiting & live;
            if current != original || current_waiting != original_waiting {
                occupied.store(current, Ordering::Relaxed);
                waiting.store(current_waiting, Ordering::Relaxed);
                released += (original & !current).count_ones() as usize;
                self.state.wake();
            }
            count += current.count_ones() as usize;
            if vacant.is_none() && live != u64::MAX {
                let slot = word * u64::BITS as usize + (!live).trailing_zeros() as usize;
                if slot < KERNEL_LIMIT {
                    vacant = Some(slot);
                }
            }
        }
        Ok((count, vacant, released))
    }

    fn live(&self) -> io::Result<(usize, Option<usize>)> {
        let (count, vacant, released) = self.snapshot()?;
        let available =
            (self.state.header().limit.load(Ordering::Relaxed) as usize).saturating_sub(count);
        if self.grant_waiters(available.min(released)) == 0 {
            return Ok((count, vacant));
        }
        let (count, vacant, _) = self.snapshot()?;
        Ok((count, vacant))
    }

    fn grant_waiters(&self, maximum: usize) -> usize {
        let mut granted = 0;
        for _ in 0..maximum {
            let mut oldest = None;
            for (word, waiting) in self.state.header().waiting.iter().enumerate() {
                let mut scan = waiting.load(Ordering::Relaxed);
                while scan != 0 {
                    let bit = scan.trailing_zeros() as usize;
                    let slot = word * u64::BITS as usize + bit;
                    let ticket = self.state.header().tickets[slot].load(Ordering::Relaxed);
                    if oldest.is_none_or(|(_, previous)| ticket < previous) {
                        oldest = Some((slot, ticket));
                    }
                    scan &= scan - 1;
                }
            }
            let Some((slot, _)) = oldest else { break };
            let bit = 1u64 << (slot % u64::BITS as usize);
            let word = slot / u64::BITS as usize;
            self.state.header().waiting[word].fetch_and(!bit, Ordering::Relaxed);
            self.state.header().occupied[word].fetch_or(bit, Ordering::Relaxed);
            granted += 1;
        }
        if granted != 0 {
            self.state.wake();
        }
        granted
    }

    fn reserve(&self, slot: usize) -> io::Result<File> {
        self.lease(slot, false)
    }

    fn lease(&self, slot: usize, waiting: bool) -> io::Result<File> {
        let lease = reopen(self.state.file.as_raw_fd())?;
        range_lock(
            lease.as_raw_fd(),
            SLOTS + slot as i64,
            libc::F_WRLCK as _,
            false,
        )?;
        let header = self.state.header();
        let bits = if waiting {
            &header.waiting
        } else {
            &header.occupied
        };
        if waiting {
            let ticket = header.next_ticket.fetch_add(1, Ordering::Relaxed);
            header.tickets[slot].store(ticket, Ordering::Relaxed);
        }
        bits[slot / u64::BITS as usize]
            .fetch_or(1u64 << (slot % u64::BITS as usize), Ordering::Relaxed);
        Ok(lease)
    }

    fn granted(&self, slot: usize) -> bool {
        self.state.header().occupied[slot / u64::BITS as usize].load(Ordering::Relaxed)
            & (1u64 << (slot % u64::BITS as usize))
            != 0
    }
}

pub struct Receiver {
    address: Address,
    state: State,
    listener: c_int,
    owner: c_int,
    generation: u64,
    owns: AtomicBool,
    accepted: Mutex<VecDeque<OwnedFd>>,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        if self.owner < 0 {
            return;
        }
        // SAFETY: the listener and owner descriptors belong to this receive right.
        unsafe {
            libc::close(self.owner);
            libc::close(self.listener);
        }
        if self.owns.load(Ordering::Acquire) {
            self.state.wake();
            if let Ok(path) = path(self.address) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn duplicate(fd: c_int) -> io::Result<OwnedFd> {
    // SAFETY: F_DUPFD_CLOEXEC creates an independently owned descriptor.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful fcntl result is newly owned.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

fn socket() -> io::Result<OwnedFd> {
    // SAFETY: constant socket arguments; the returned descriptor is newly owned.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

impl Receiver {
    pub fn bind(address: Address) -> io::Result<Self> {
        let path = path(address)?;
        let owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let initialized = (|| {
            owner.set_len(size_of::<Header>() as u64)?;
            range_lock(owner.as_raw_fd(), OWNER, libc::F_WRLCK as _, false)?;
            let state = State::map(reopen(owner.as_raw_fd())?)?;
            state.header().limit.store(DEFAULT_LIMIT, Ordering::Relaxed);
            state.header().owner_generation.store(1, Ordering::Relaxed);
            state.header().magic.store(MAGIC, Ordering::Release);
            let listener = socket()?;
            super::pass_credentials(listener.as_raw_fd())?;
            let (address, len) = super::named(address, ".queue")?;
            // SAFETY: a live socket and a sockaddr whose initialized size is len.
            if unsafe { libc::bind(listener.as_raw_fd(), (&raw const address).cast(), len) } < 0
                || unsafe { libc::listen(listener.as_raw_fd(), MAX_LIMIT as c_int) } < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok((state, listener))
        })();
        match initialized {
            Ok((state, listener)) => Ok(Self {
                address,
                state,
                listener: listener.into_raw_fd(),
                owner: owner.into_raw_fd(),
                generation: 1,
                owns: AtomicBool::new(true),
                accepted: Mutex::default(),
            }),
            Err(error) => {
                let _ = std::fs::remove_file(path);
                Err(error)
            }
        }
    }

    /// # Safety
    /// The descriptors are owned, transferred parts of this address's receive right.
    pub unsafe fn adopt(address: Address, parts: Vec<c_int>) -> io::Result<Self> {
        let [_, owner, ..] = parts.as_slice() else {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        };
        let state = State::map(reopen(*owner)?)?;
        let mut accepted = VecDeque::new();
        match parts.as_slice() {
            [_, _] => {}
            [_, _, head] => accepted.push_back(unsafe { OwnedFd::from_raw_fd(*head) }),
            [_, _, package, _] => {
                while let Some(mut batch) =
                    super::receive_from_with_flags(*package, libc::MSG_DONTWAIT)?
                {
                    if batch.bytes != [1] || batch.fds.is_empty() {
                        return Err(io::Error::from_raw_os_error(libc::EINVAL));
                    }
                    accepted.extend(
                        batch
                            .fds
                            .drain(..)
                            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
                    );
                }
                if accepted.is_empty() {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
            }
            _ => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        }
        if let [_, _, package, sender] = parts.as_slice() {
            // SAFETY: the accepted connections now have their own descriptors.
            unsafe {
                libc::close(*package);
                libc::close(*sender);
            }
        }
        let generation = state.header().owner_generation.load(Ordering::Acquire);
        Ok(Self {
            address,
            state,
            listener: parts[0],
            owner: parts[1],
            generation,
            owns: AtomicBool::new(true),
            accepted: Mutex::new(accepted),
        })
    }

    pub fn take_parts(&mut self) -> io::Result<Vec<c_int>> {
        debug_assert!(self.owns.load(Ordering::Acquire));
        let mut parts = vec![self.listener, self.owner];
        let accepted = self.accepted.get_mut().unwrap_or_else(|e| e.into_inner());
        if accepted.len() > 1 {
            // Bundle the accepted prefix so one right can carry a deep peek
            // without using one SCM_RIGHTS slot per pending message.
            let (package, sender) = UnixDatagram::pair()?;
            super::pass_credentials(package.as_raw_fd())?;
            let descriptors: Vec<_> = accepted.iter().map(AsRawFd::as_raw_fd).collect();
            for batch in descriptors.chunks(super::MAX_FDS) {
                super::send_packet(sender.as_raw_fd(), None, &[1], batch)?;
            }
            // The pair distinguishes the bundle from the single held connection.
            parts.extend([package.into_raw_fd(), sender.into_raw_fd()]);
            accepted.clear();
        } else if let Some(first) = accepted.pop_front() {
            parts.push(first.into_raw_fd());
        }
        self.owner = -1;
        self.listener = -1;
        Ok(parts)
    }

    pub fn transfer(&self) -> io::Result<Self> {
        if !self.owns.load(Ordering::Acquire) {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        // The receive path takes these in the same order. Holding both makes
        // ownership change linear with accepting or consuming a packet.
        let mut accepted = self.accepted.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self.state.lock()?;
        guard.live()?;
        if !self.owns.load(Ordering::Acquire)
            || self.state.header().owner_generation.load(Ordering::Acquire) != self.generation
        {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }

        let listener = duplicate(self.listener)?;
        let owner = duplicate(self.owner)?;
        let state = State::map(reopen(owner.as_raw_fd())?)?;
        let next = self
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EOVERFLOW))?;
        self.state
            .header()
            .owner_generation
            .store(next, Ordering::Release);
        self.owns.store(false, Ordering::Release);
        self.state.wake();

        Ok(Self {
            address: self.address,
            state,
            listener: listener.into_raw_fd(),
            owner: owner.into_raw_fd(),
            generation: next,
            owns: AtomicBool::new(true),
            accepted: Mutex::new(std::mem::take(&mut *accepted)),
        })
    }

    fn require_owner(&self) -> io::Result<()> {
        if !self.owns.load(Ordering::Acquire)
            || self.state.header().owner_generation.load(Ordering::Acquire) != self.generation
        {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        Ok(())
    }

    pub fn limit(&self) -> u32 {
        self.state.header().limit.load(Ordering::Acquire)
    }

    pub fn context(&self) -> u64 {
        self.state.header().context.load(Ordering::Acquire)
    }

    pub fn set_context(&self, context: u64) {
        self.state
            .header()
            .context
            .store(context, Ordering::Release);
    }

    pub fn set_limit(&self, limit: u32) -> io::Result<()> {
        if limit > MAX_LIMIT {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let guard = self.state.lock()?;
        self.require_owner()?;
        guard.live()?;
        let previous = self.state.header().limit.load(Ordering::Relaxed);
        if limit > previous {
            guard.grant_waiters((limit - previous) as usize);
        }
        self.state.header().limit.store(limit, Ordering::Release);
        self.state.wake();
        Ok(())
    }

    fn clear_wake(&self, notify: c_int, guard: &Guard<'_>, head: bool) -> io::Result<()> {
        guard.live()?;
        // Count includes granted senders; only posted connections make a port readable.
        if !head && !super::poll_one(self.listener, 0) {
            let mut byte = 0u8;
            // SAFETY: only the coalesced readiness byte is read, without blocking.
            while unsafe { libc::recv(notify, (&raw mut byte).cast(), 1, libc::MSG_DONTWAIT) } >= 0
            {
            }
        } else {
            compact_notifications(notify)?;
        }
        Ok(())
    }

    pub fn prepare_poll(&self, notify: c_int) -> io::Result<()> {
        let accepted = self.accepted.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self.state.lock()?;
        self.require_owner()?;
        self.clear_wake(notify, &guard, !accepted.is_empty())
    }

    fn accept(&self) -> io::Result<Option<OwnedFd>> {
        // Posting holds the state lock until the packet is queued or fails.
        let fd = unsafe {
            libc::accept4(
                self.listener,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            )
        };
        if fd >= 0 {
            return Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EAGAIN) {
            return Ok(None);
        }
        Err(error)
    }

    fn inspect(connection: &OwnedFd) -> io::Result<Option<(Datagram, OwnedFd)>> {
        let packet = super::receive_from_with_flags(
            connection.as_raw_fd(),
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )?;
        Ok(packet
            .filter(|packet| !packet.bytes.is_empty() && !packet.fds.is_empty())
            .map(|mut packet| {
                // SAFETY: the lease is the first descriptor returned by recvmsg.
                let lease = unsafe { OwnedFd::from_raw_fd(packet.fds.remove(0)) };
                (packet, lease)
            }))
    }

    pub fn peek(&self, notify: c_int, requested: u32) -> io::Result<Option<Datagram>> {
        let mut accepted = self.accepted.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self.state.lock()?;
        self.require_owner()?;
        let first = self
            .state
            .header()
            .received_sequence
            .load(Ordering::Relaxed);
        let sequence = if requested == 0 { first } else { requested };
        let Some(offset) = sequence.checked_sub(first).map(|offset| offset as usize) else {
            return Ok(None);
        };
        if offset >= KERNEL_LIMIT {
            return Ok(None);
        }
        if let Some(connection) = accepted.get(offset) {
            return Ok(Self::inspect(connection)?.map(|(mut packet, _lease)| {
                packet.sequence = sequence;
                packet
            }));
        }
        while let Some(connection) = self.accept()? {
            let Some((mut packet, _lease)) = Self::inspect(&connection)? else {
                continue;
            };
            let position = accepted.len();
            accepted.push_back(connection);
            if position == offset {
                packet.sequence = sequence;
                return Ok(Some(packet));
            }
        }
        self.clear_wake(notify, &guard, !accepted.is_empty())?;
        Ok(None)
    }

    pub fn receive(
        &self,
        notify: c_int,
        cancellation: c_int,
        timeout_ms: i32,
        retain: &impl Fn(&[u8]) -> bool,
    ) -> io::Result<Option<Datagram>> {
        let deadline = Deadline::after(timeout_ms);
        loop {
            match super::poll_any(&[notify, cancellation], deadline.remaining_ms()) {
                Some(1) => return Err(io::Error::from_raw_os_error(libc::ESTALE)),
                Some(0) => {}
                Some(_) => unreachable!(),
                None => return Ok(None),
            }
            let mut accepted = self.accepted.lock().unwrap_or_else(|e| e.into_inner());
            let guard = self.state.lock()?;
            self.require_owner()?;
            if accepted.is_empty()
                && let Some(connection) = self.accept()?
            {
                accepted.push_back(connection);
            }
            if let Some(connection) = accepted.front() {
                if let Some((mut packet, lease)) = Self::inspect(connection)? {
                    // The queued copy holds the slot until this connection is consumed.
                    if !retain(&packet.bytes) {
                        packet.sequence = self
                            .state
                            .header()
                            .received_sequence
                            .fetch_add(1, Ordering::Relaxed);
                        accepted.pop_front();
                        drop(lease);
                        self.clear_wake(notify, &guard, !accepted.is_empty())?;
                        self.state.wake();
                    } else {
                        packet.sequence = self
                            .state
                            .header()
                            .received_sequence
                            .load(Ordering::Relaxed);
                    }
                    return Ok(Some(packet));
                }
                accepted.pop_front();
            }
            self.clear_wake(notify, &guard, !accepted.is_empty())?;
            drop(guard);
            drop(accepted);
            if deadline.remaining_ms() == 0 {
                return Ok(None);
            }
        }
    }
}

fn peek_offset(fd: c_int, offset: c_int) -> io::Result<()> {
    // SAFETY: SO_PEEK_OFF reads one initialized int from this live local.
    if unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEEK_OFF,
            (&raw const offset).cast(),
            size_of::<c_int>() as _,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn compact_notifications(fd: c_int) -> io::Result<()> {
    struct Reset(c_int);
    impl Drop for Reset {
        fn drop(&mut self) {
            let _ = peek_offset(self.0, -1);
        }
    }
    let _reset = Reset(fd);
    let mut byte = 0u8;
    loop {
        // Leave the last byte queued: draining and re-signalling creates a false edge.
        peek_offset(fd, 1)?;
        // SAFETY: the queue mutex excludes other notification readers.
        let next = unsafe {
            libc::recv(
                fd,
                (&raw mut byte).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if next < 0 {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EAGAIN) => return Ok(()),
                Some(libc::EINTR) => continue,
                _ => return Err(io::Error::last_os_error()),
            }
        }
        // SAFETY: another notification follows this one, as checked above.
        unsafe { libc::recv(fd, (&raw mut byte).cast(), 1, libc::MSG_DONTWAIT) };
    }
}

pub fn is_bound(address: Address) -> bool {
    State::open(address).is_ok_and(|state| state.alive().unwrap_or(false))
}

pub fn send(
    address: Address,
    bytes: &[u8],
    fds: &[c_int],
    timeout: Option<u32>,
    bypass: bool,
) -> io::Result<()> {
    let state = State::open(address)?;
    let deadline = Deadline::from_timeout(timeout);
    let mut waiting: Option<(usize, File)> = None;
    loop {
        let guard = state.lock()?;
        if !state.alive()? {
            return Err(io::Error::from_raw_os_error(libc::ECONNREFUSED));
        }
        let (count, slot) = guard.live()?;
        let limit = state.header().limit.load(Ordering::Relaxed) as usize;
        let inherited = waiting
            .as_ref()
            .is_some_and(|(slot, _)| guard.granted(*slot));
        if inherited || (waiting.is_none() && (count < limit || (bypass && count < KERNEL_LIMIT))) {
            let lease = if inherited {
                waiting.take().expect("granted waiter").1
            } else {
                let slot = slot.ok_or_else(|| io::Error::from_raw_os_error(libc::ENOBUFS))?;
                guard.reserve(slot)?
            };
            let sender = socket()?;
            // Publish the arrival before data, under the crash-released mutex.
            super::signal(address)?;
            let (destination, len) = super::named(address, ".queue")?;
            // SAFETY: a live socket and the full sockaddr initialized above.
            if unsafe { libc::connect(sender.as_raw_fd(), (&raw const destination).cast(), len) }
                < 0
            {
                return Err(io::Error::last_os_error());
            }
            let mut carried = Vec::with_capacity(fds.len() + 1);
            carried.push(lease.as_raw_fd());
            carried.extend_from_slice(fds);
            return super::send_packet(sender.as_raw_fd(), None, bytes, &carried);
        }
        if deadline.remaining_ms() == 0 {
            return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
        }
        if count == KERNEL_LIMIT {
            return Err(io::Error::from_raw_os_error(libc::ENOBUFS));
        }
        if waiting.is_none() {
            let slot = slot.ok_or_else(|| io::Error::from_raw_os_error(libc::ENOBUFS))?;
            waiting = Some((slot, guard.lease(slot, true)?));
        }
        // FIXME (ACCURACY): FIFO does not implement turnstile priority selection/donation.
        let sequence = state.header().sequence.load(Ordering::Acquire);
        drop(guard);
        state.wait(sequence, &deadline);
    }
}

#[cfg(test)]
mod tests {
    use super::super::Receiver as Port;
    use super::*;
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Instant;

    fn post(port: &Port, value: u32, timeout: Option<u32>, bypass: bool) -> io::Result<()> {
        send(port.address(), &value.to_ne_bytes(), &[], timeout, bypass)
    }

    fn take(port: &Port) -> u32 {
        let packet = port.receive(1000).unwrap().expect("queued message");
        assert!(packet.fds.is_empty());
        u32::from_ne_bytes(packet.bytes.as_slice().try_into().unwrap())
    }

    #[test]
    fn a_maximum_queue_holds_1024_messages_before_any_receive() {
        let port = Port::bind().unwrap();
        port.set_queue_limit(MAX_LIMIT).unwrap();
        for id in 0..MAX_LIMIT {
            post(&port, id, Some(0), false).unwrap();
        }
        assert_eq!(
            post(&port, 1024, Some(0), false)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ETIMEDOUT)
        );
        for id in 0..MAX_LIMIT {
            assert_eq!(take(&port), id);
        }
        assert!(!port.ready());
        assert!(!super::super::poll_one(port.fd(), 0));
    }

    #[test]
    fn zero_limits_block_normal_sends_but_not_send_once() {
        let port = Port::bind().unwrap();
        assert_eq!(port.queue_limit().unwrap(), DEFAULT_LIMIT);
        port.set_queue_limit(0).unwrap();
        assert_eq!(
            post(&port, 1, Some(0), false).unwrap_err().raw_os_error(),
            Some(libc::ETIMEDOUT)
        );
        post(&port, 2, Some(0), true).unwrap();
        assert_eq!(take(&port), 2);
        assert!(!port.ready());
    }

    #[test]
    fn reducing_a_limit_preserves_messages_and_counts_above_the_new_limit() {
        let port = Port::bind().unwrap();
        for id in 0..DEFAULT_LIMIT {
            post(&port, id, Some(0), false).unwrap();
        }
        port.set_queue_limit(1).unwrap();
        for id in 0..DEFAULT_LIMIT {
            assert_eq!(
                post(&port, 99, Some(0), false).unwrap_err().raw_os_error(),
                Some(libc::ETIMEDOUT)
            );
            assert_eq!(take(&port), id);
        }
        post(&port, 6, Some(0), false).unwrap();
        assert_eq!(take(&port), 6);
    }

    #[test]
    fn send_deadlines_expire_and_receiving_releases_waiting_senders() {
        let port = Arc::new(Port::bind().unwrap());
        port.set_queue_limit(1).unwrap();
        post(&port, 1, Some(0), false).unwrap();
        let started = Instant::now();
        assert_eq!(
            post(&port, 2, Some(40), false).unwrap_err().raw_os_error(),
            Some(libc::ETIMEDOUT)
        );
        assert!(started.elapsed() >= Duration::from_millis(35));
        let next = Arc::clone(&port);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let sender = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            post(&next, 3, Some(2000), false)
        });
        started_rx.recv().unwrap();
        assert_eq!(take(&port), 1);
        sender.join().unwrap().unwrap();
        assert_eq!(take(&port), 3);
    }

    #[test]
    fn raising_a_zero_limit_wakes_a_blocked_sender() {
        let port = Arc::new(Port::bind().unwrap());
        port.set_queue_limit(0).unwrap();
        let other = Arc::clone(&port);
        let sender = std::thread::spawn(move || post(&other, 7, Some(2000), false));
        port.set_queue_limit(1).unwrap();
        sender.join().unwrap().unwrap();
        assert_eq!(take(&port), 7);
    }

    #[test]
    fn peeking_preserves_queue_capacity_rights_and_poll_readiness() {
        let port = Port::bind().unwrap();
        port.set_queue_limit(1).unwrap();
        let file = File::open("/dev/null").unwrap();
        send(
            port.address(),
            b"with a descriptor",
            &[file.as_raw_fd()],
            Some(0),
            false,
        )
        .unwrap();
        for _ in 0..3 {
            let peeked = port.receive_filtered(0, &|_| true).unwrap().unwrap();
            assert_eq!(peeked.bytes, b"with a descriptor");
            assert_eq!(peeked.fds.len(), 1);
            assert_eq!(
                post(&port, 8, Some(0), false).unwrap_err().raw_os_error(),
                Some(libc::ETIMEDOUT)
            );
            assert!(super::super::poll_one(port.fd(), 0));
        }
        let received = port.receive(0).unwrap().unwrap();
        assert_eq!(received.fds.len(), 1);
        assert!(!super::super::poll_one(port.fd(), 0));
        post(&port, 9, Some(0), false).unwrap();
        assert_eq!(take(&port), 9);
    }

    #[test]
    fn concurrent_producers_do_not_overfill_or_lose_messages() {
        let port = Port::bind().unwrap();
        port.set_queue_limit(8).unwrap();
        let mut producers = Vec::new();
        for worker in 0..4 {
            let address = port.address();
            producers.push(std::thread::spawn(move || {
                for id in 0u32..32 {
                    send(
                        address,
                        &(worker * 32 + id).to_ne_bytes(),
                        &[],
                        Some(5000),
                        false,
                    )
                    .unwrap();
                }
            }));
        }
        let mut ids: Vec<_> = (0..128).map(|_| take(&port)).collect();
        for producer in producers {
            producer.join().unwrap();
        }
        ids.sort_unstable();
        assert_eq!(ids, (0..128).collect::<Vec<_>>());
        assert!(!port.ready());
    }

    #[test]
    fn a_granted_waiter_reserves_capacity_without_making_the_port_readable() {
        let port = Port::bind().unwrap();
        port.set_queue_limit(0).unwrap();
        let state = State::open(port.address()).unwrap();
        let waiting = {
            let guard = state.lock().unwrap();
            guard.lease(0, true).unwrap()
        };
        port.set_queue_limit(1).unwrap();
        assert!(state.lock().unwrap().granted(0));
        assert_eq!(
            post(&port, 1, Some(0), false).unwrap_err().raw_os_error(),
            Some(libc::ETIMEDOUT)
        );
        assert!(!port.ready());
        assert!(!super::super::poll_one(port.fd(), 0));
        drop(waiting);
        post(&port, 2, Some(0), false).unwrap();
        assert_eq!(take(&port), 2);
    }

    #[test]
    fn increasing_a_limit_grants_its_delta_even_when_older_messages_exceed_it() {
        let port = Port::bind().unwrap();
        port.set_queue_limit(0).unwrap();
        post(&port, 1, Some(0), true).unwrap();
        post(&port, 2, Some(0), true).unwrap();
        let state = State::open(port.address()).unwrap();
        let (first, second) = {
            let guard = state.lock().unwrap();
            (guard.lease(2, true).unwrap(), guard.lease(3, true).unwrap())
        };
        port.set_queue_limit(1).unwrap();
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.live().unwrap().0, 3);
            assert!(guard.granted(2));
            assert!(!guard.granted(3));
        }
        assert_eq!(take(&port), 1);
        assert_eq!(take(&port), 2);
        assert!(!state.lock().unwrap().granted(3));
        drop(first);
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.live().unwrap().0, 1);
            assert!(guard.granted(3));
        }
        assert!(!port.ready());
        drop(second);
        post(&port, 3, Some(0), false).unwrap();
        assert_eq!(take(&port), 3);
    }

    #[test]
    fn destroying_the_receive_right_releases_a_blocked_sender() {
        let port = Port::bind().unwrap();
        port.set_queue_limit(0).unwrap();
        let address = port.address();
        let sender = std::thread::spawn(move || send(address, b"blocked", &[], Some(2000), false));
        let state = State::open(address).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !state
            .header()
            .waiting
            .iter()
            .any(|word| word.load(Ordering::Relaxed) != 0)
        {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        drop(port);
        assert_eq!(
            sender.join().unwrap().unwrap_err().raw_os_error(),
            Some(libc::ECONNREFUSED)
        );
    }

    #[test]
    fn a_peeked_prefix_and_queue_limits_survive_an_in_transit_receive_right() {
        let mailbox = Port::bind().unwrap();
        let mut port = Port::bind().unwrap();
        port.set_queue_limit(3).unwrap();
        post(&port, 1, Some(0), false).unwrap();
        post(&port, 2, Some(0), false).unwrap();
        let later = port.peek(1).unwrap().unwrap();
        assert_eq!(later.bytes, 2u32.to_ne_bytes());
        assert_eq!(later.sequence, 1);
        let address = port.address();
        let moved = port.take_parts().unwrap();
        assert_eq!(moved.queue.len(), 4);
        let mut fds = vec![moved.fd, moved.senders];
        fds.extend(&moved.queue);
        send(mailbox.address(), b"receive", &fds, Some(0), false).unwrap();
        for fd in fds {
            unsafe { libc::close(fd) };
        }
        assert!(is_bound(address));
        send(address, &3u32.to_ne_bytes(), &[], Some(0), false).unwrap();
        let mut packet = mailbox.receive(0).unwrap().unwrap();
        let fd = packet.take_fd(0).unwrap();
        let listener = packet.take_fd(1).unwrap();
        let parts = (2..6).map(|i| packet.take_fd(i).unwrap()).collect();
        let adopted =
            unsafe { Port::adopt(fd, listener, Vec::new(), true, address, parts) }.unwrap();
        assert_eq!(adopted.queue_limit().unwrap(), 3);
        assert_eq!(take(&adopted), 1);
        assert_eq!(take(&adopted), 2);
        assert_eq!(take(&adopted), 3);
        assert!(!adopted.ready());
    }

    fn child(address: Address, mode: &str) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "mach::wire::queue::tests::queue_exit_child",
            ])
            .env("ROSEMARY_QUEUE_EXIT_ADDRESS", address.to_string())
            .env("ROSEMARY_QUEUE_EXIT_MODE", mode)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn sender_exit_releases_unposted_reservations_and_preserves_posted_packets() {
        let port = Port::bind().unwrap();
        port.set_queue_limit(1).unwrap();
        child(port.address(), "unposted");
        post(&port, 11, Some(0), false).unwrap();
        assert_eq!(take(&port), 11);
        child(port.address(), "posted");
        assert_eq!(
            post(&port, 12, Some(0), false).unwrap_err().raw_os_error(),
            Some(libc::ETIMEDOUT)
        );
        assert_eq!(take(&port), 42);
        post(&port, 13, Some(0), false).unwrap();
        assert_eq!(take(&port), 13);
    }

    #[test]
    #[ignore = "re-executed by the sender-exit test with an isolated child process"]
    fn queue_exit_child() {
        let address = std::env::var("ROSEMARY_QUEUE_EXIT_ADDRESS")
            .unwrap()
            .parse()
            .unwrap();
        if std::env::var("ROSEMARY_QUEUE_EXIT_MODE").unwrap() == "unposted" {
            let state = State::open(address).unwrap();
            let guard = state.lock().unwrap();
            let _lease = guard.reserve(guard.live().unwrap().1.unwrap()).unwrap();
            std::process::exit(0);
        }
        send(address, &42u32.to_ne_bytes(), &[], Some(0), false).unwrap();
        std::process::exit(0);
    }
}
