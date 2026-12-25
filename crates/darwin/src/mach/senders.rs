use libc::os::error::ErrorExt;
use libc::os::fd::IntoRawFd;
use std::ffi::c_int;
use std::sync::Mutex;

use super::wire::Address;

// A close in another thread may leave poll asleep on the old descriptor.
const WAKE_CHECK_INTERVAL_MS: c_int = 1000;

struct Request {
    notify: Address,
    sync: u32,
}

/// A dead-name request: `claim` is a duplicate of the send right's own claim on
/// the port, which its receiver's end closes when the port goes away.
struct Death {
    id: u64,
    name: u32,
    address: Address,
    claim: c_int,
    notify: Address,
}

/// A dead-name request on a send right, withdrawn when it is dropped. A right
/// that goes away with one still outstanding is reported as deleted.
pub struct DeathRequest {
    id: u64,
    notify: Address,
}

impl DeathRequest {
    /// Where the notification was to go; none is sent.
    pub fn withdraw(self) -> Address {
        let notify = self.notify;
        forget_death(self.id, false);
        std::mem::forget(self);
        notify
    }
}

impl Drop for DeathRequest {
    fn drop(&mut self) {
        forget_death(self.id, true);
    }
}

fn forget_death(id: u64, deleted: bool) {
    let mut registry = lock();
    let Some(at) = registry.deaths.iter().position(|d| d.id == id) else {
        return;
    };
    let death = registry.deaths.swap_remove(at);
    // SAFETY: the duplicate this registry made and still owns.
    unsafe { libc::close(death.claim) };
    if deleted {
        registry
            .outgoing
            .push((death.notify, super::space::NOTIFY_PORT_DELETED, death.name));
    }
    wake(&registry);
}

/// Report the port behind the send right `name` going away to `notify`, given
/// the right's `claim` on it. `None` when it cannot be watched.
pub fn watch_death(
    name: u32,
    address: Address,
    claim: c_int,
    notify: Address,
) -> Option<DeathRequest> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let mut registry = lock();
    if !prepare(&mut registry) {
        return None;
    }
    // SAFETY: the caller's open descriptor.
    let claim = unsafe { libc::fcntl(claim, libc::F_DUPFD_CLOEXEC, 0) };
    if claim < 0 {
        return None;
    }
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    registry.deaths.push(Death {
        id,
        name,
        address,
        claim,
        notify,
    });
    wake(&registry);
    Some(DeathRequest { id, notify })
}

struct Entry {
    address: Address,
    listener: c_int,
    claims: Vec<c_int>,
    made: u32,
    complete: bool,
    request: Option<Request>,
}

struct WakeFd {
    fd: c_int,
    identity: (libc::dev_t, libc::ino_t),
    access: c_int,
}

impl WakeFd {
    fn new(fd: c_int) -> Option<Self> {
        let identity = Self::identity(fd)?;
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return None;
        }
        Some(Self {
            fd,
            identity,
            access: flags & libc::O_ACCMODE,
        })
    }

    fn identity(fd: c_int) -> Option<(libc::dev_t, libc::ino_t)> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } < 0 {
            return None;
        }
        let stat = unsafe { stat.assume_init() };
        Some((stat.st_dev, stat.st_ino))
    }

    fn is_current(&self) -> bool {
        let flags = unsafe { libc::fcntl(self.fd, libc::F_GETFL) };
        flags >= 0
            && flags & libc::O_ACCMODE == self.access
            && Self::identity(self.fd) == Some(self.identity)
    }

    fn close_if_current(self) {
        // The guest may have closed and reused either descriptor number.
        if self.is_current() {
            unsafe { libc::close(self.fd) };
        }
    }
}

struct Registry {
    entries: Vec<Entry>,
    deaths: Vec<Death>,
    /// Notifications for the watching thread to send, as the port to tell, the
    /// message's id and its word.
    outgoing: Vec<(Address, i32, u32)>,
    owner: u32,
    wake: Option<[WakeFd; 2]>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    entries: Vec::new(),
    deaths: Vec::new(),
    outgoing: Vec::new(),
    owner: 0,
    wake: None,
});

fn lock() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

fn prepare(registry: &mut Registry) -> bool {
    let me = std::process::id();
    if registry.owner == me && registry.wake.is_some() {
        return true;
    }
    if registry.owner != me {
        // A fork child keeps the Receivers' listeners, but they are no longer watched.
        for entry in registry.entries.drain(..) {
            for claim in entry.claims {
                // SAFETY: a descriptor this registry accepted and still owns.
                unsafe { libc::close(claim) };
            }
        }
        for death in registry.deaths.drain(..) {
            // SAFETY: as above.
            unsafe { libc::close(death.claim) };
        }
        registry.outgoing.clear();
        if let Some(wake) = registry.wake.take() {
            for fd in wake {
                fd.close_if_current();
            }
        }
    } else {
        // Discard closed descriptors before pipe() can reuse their numbers.
        for entry in &mut registry.entries {
            if entry.listener >= 0 && !is_open(entry.listener) {
                entry.listener = -1;
                entry.complete = false;
            }
            entry.claims.retain(|&fd| is_open(fd));
        }
        registry.deaths.retain(|death| is_open(death.claim));
    }
    let mut pipe = [0 as c_int; 2];
    // SAFETY: a two-element array, as `pipe` requires.
    if unsafe { libc::pipe(pipe.as_mut_ptr()) } < 0 {
        return false;
    }
    let [Some(read), Some(write)] = pipe.map(WakeFd::new) else {
        for fd in pipe {
            unsafe { libc::close(fd) };
        }
        return false;
    };
    let wake_read = read.fd;
    let started = std::thread::Builder::new()
        .name("mach-senders".into())
        .spawn(move || run(wake_read, me))
        .is_ok();
    if !started {
        for fd in pipe {
            // SAFETY: the descriptors opened above, never shared.
            unsafe { libc::close(fd) };
        }
        return false;
    }
    registry.owner = me;
    registry.wake = Some([read, write]);
    true
}

fn is_open(fd: c_int) -> bool {
    unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
}

fn wake(registry: &Registry) {
    if let Some([_, write]) = &registry.wake {
        unsafe { libc::write(write.fd, [0u8].as_ptr().cast(), 1) };
    }
}

/// What a port was owed when it stopped being tracked here.
pub struct Taken {
    /// Claims accepted and still open, now owned by the caller.
    pub claims: Vec<c_int>,
    pub complete: bool,
}

/// Start accepting claims on `listener`, which is bound for `address`, with
/// `claims` already accepted by whoever held the port before.
pub fn track(address: Address, listener: c_int, complete: bool, claims: Vec<c_int>) {
    let mut registry = lock();
    if !prepare(&mut registry) {
        for claim in claims {
            // SAFETY: descriptors handed over to this call.
            unsafe { libc::close(claim) };
        }
        return;
    }
    registry.entries.push(Entry {
        address,
        listener,
        made: claims.len() as u32,
        claims,
        complete,
        request: None,
    });
    wake(&registry);
}

pub fn untrack(address: Address) -> Option<Taken> {
    let mut registry = lock();
    let at = registry.entries.iter().position(|e| e.address == address)?;
    let entry = registry.entries.swap_remove(at);
    wake(&registry);
    Some(Taken {
        claims: entry.claims,
        complete: entry.complete,
    })
}

pub fn request(address: Address, notify: Option<Address>, sync: u32) -> bool {
    let mut registry = lock();
    let me = std::process::id();
    if registry.owner != me || !prepare(&mut registry) {
        return false;
    }
    let Some(entry) = registry.entries.iter_mut().find(|e| e.address == address) else {
        return false;
    };
    if notify.is_some() && !entry.complete {
        return false;
    }
    entry.request = notify.map(|notify| Request { notify, sync });
    wake(&registry);
    true
}

fn run(wake_read: c_int, owner: u32) {
    enum What {
        Wake,
        Listener(Address, c_int),
        Claim(Address, c_int),
        Death(u64),
    }
    loop {
        let mut what = vec![What::Wake];
        let mut polled = vec![libc::pollfd {
            fd: wake_read,
            events: libc::POLLIN,
            revents: 0,
        }];
        {
            let registry = lock();
            if registry.owner != owner {
                return;
            }
            for entry in &registry.entries {
                what.push(What::Listener(entry.address, entry.listener));
                polled.push(libc::pollfd {
                    fd: entry.listener,
                    events: libc::POLLIN,
                    revents: 0,
                });
                for &claim in &entry.claims {
                    what.push(What::Claim(entry.address, claim));
                    polled.push(libc::pollfd {
                        fd: claim,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
            }
            for death in &registry.deaths {
                what.push(What::Death(death.id));
                polled.push(libc::pollfd {
                    fd: death.claim,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        // SAFETY: `polled` is exactly the live `pollfd`s the count names.
        let rc = unsafe {
            libc::poll(
                polled.as_mut_ptr(),
                polled.len() as libc::nfds_t,
                WAKE_CHECK_INTERVAL_MS,
            )
        };
        if rc < 0 && std::io::Error::last_os_error().errno() == Some(libc::EINTR) {
            continue;
        }

        let mut due = Vec::new();
        let mut died = Vec::new();
        {
            let mut registry = lock();
            if registry.owner != owner {
                return;
            }
            let wake_events = polled[0].revents;
            let wake_broken = wake_events & (libc::POLLNVAL | libc::POLLHUP | libc::POLLERR) != 0
                || (rc == 0 || wake_events != 0)
                    && registry
                        .wake
                        .as_ref()
                        .is_some_and(|wake| wake.iter().any(|fd| !fd.is_current()));
            if rc < 0 || wake_broken {
                if let Some(wake) = registry.wake.take() {
                    for fd in wake {
                        fd.close_if_current();
                    }
                }
                // A registration may already have tried to wake this thread.
                if wake_broken && prepare(&mut registry) {
                    wake(&registry);
                }
                return;
            }
            if rc == 0 {
                continue;
            }
            for (item, poll) in what.iter().zip(&polled) {
                if poll.revents == 0 {
                    continue;
                }
                match item {
                    What::Wake => {
                        let mut drain = [0u8; 64];
                        // SAFETY: a live buffer of the length given.
                        while unsafe { libc::read(wake_read, drain.as_mut_ptr().cast(), 64) } > 0 {}
                    }
                    What::Listener(address, fd) => {
                        // Looked up again: the entry may have gone, and its
                        // descriptor number been reused, while this poll waited.
                        let Some(entry) = registry
                            .entries
                            .iter_mut()
                            .find(|e| e.address == *address && e.listener == *fd)
                        else {
                            continue;
                        };
                        if poll.revents & libc::POLLNVAL != 0 {
                            entry.listener = -1;
                            entry.complete = false;
                            continue;
                        }
                        loop {
                            // SAFETY: the registry's own listener; no peer
                            // address is wanted.
                            let claim = unsafe { accept(*fd) };
                            let Some(claim) = claim else { break };
                            entry.claims.push(claim);
                            entry.made = entry.made.saturating_add(1);
                        }
                    }
                    What::Claim(address, fd) => {
                        let Some(entry) = registry
                            .entries
                            .iter_mut()
                            .find(|e| e.address == *address && e.claims.contains(fd))
                        else {
                            continue;
                        };
                        if closed(*fd) {
                            entry.claims.retain(|c| c != fd);
                            // SAFETY: a claim this registry accepted.
                            unsafe { libc::close(*fd) };
                        }
                    }
                    What::Death(id) => {
                        let Some(at) = registry.deaths.iter().position(|d| d.id == *id) else {
                            continue;
                        };
                        let death = &mut registry.deaths[at];
                        if !closed(death.claim) {
                            continue;
                        }
                        // SAFETY: the duplicate this registry made.
                        unsafe { libc::close(death.claim) };
                        // A port that moved to another task may have left
                        // claims behind, so a closed one does not say it is gone.
                        match super::wire::claim(death.address) {
                            Some(claim) => death.claim = claim.into_raw_fd(),
                            None => died.push(registry.deaths.swap_remove(at)),
                        }
                    }
                }
            }
            due.append(&mut registry.outgoing);
            for entry in &mut registry.entries {
                let ready = matches!(
                    &entry.request,
                    Some(request) if entry.complete
                        && entry.claims.is_empty()
                        && entry.made > request.sync
                );
                if ready && let Some(request) = entry.request.take() {
                    due.push((request.notify, super::space::NOTIFY_NO_SENDERS, entry.made));
                }
            }
        }
        for death in died {
            // The name is dead before anyone is told so.
            super::space::port_died(death.name, death.address);
            due.push((death.notify, super::space::NOTIFY_DEAD_NAME, death.name));
        }
        for (notify, id, word) in due {
            super::msg::deliver_notification(notify, id, word);
        }
    }
}

/// Accept one pending claim without waiting.
///
/// # Safety
///
/// `listener` is a listening socket.
unsafe fn accept(listener: c_int) -> Option<c_int> {
    loop {
        // SAFETY: the caller's listener.
        let fd = unsafe { accept_any(listener) }?;
        // A claim from another user would hold off no-senders forever.
        if !peer_is_this_user(fd) {
            // SAFETY: the descriptor just accepted, never handed on.
            unsafe { libc::close(fd) };
            continue;
        }
        return Some(fd);
    }
}

/// Accept one pending connection from anyone without waiting.
///
/// # Safety
///
/// `listener` is a listening socket.
unsafe fn accept_any(listener: c_int) -> Option<c_int> {
    #[cfg(not(target_os = "macos"))]
    // SAFETY: the caller's listener; null address pointers are allowed.
    let fd = unsafe {
        libc::accept4(
            listener,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        )
    };
    #[cfg(target_os = "macos")]
    // SAFETY: the caller's listener; null address pointers are allowed.
    let fd = unsafe { libc::accept(listener, core::ptr::null_mut(), core::ptr::null_mut()) };
    if fd < 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: the descriptor just accepted.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    Some(fd)
}

/// Whether the process that connected `fd` runs as this user.
#[cfg(target_os = "linux")]
fn peer_is_this_user(fd: c_int) -> bool {
    // SAFETY: `ucred` is plain integers.
    let mut credentials: libc::ucred = unsafe { core::mem::zeroed() };
    let mut len = core::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: a `ucred` out-parameter of the length given.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut len,
        )
    };
    rc == 0 && super::wire::same_user(credentials.uid)
}

/// Elsewhere the listener is a socket in this user's private runtime
/// directory, which no other user can reach.
#[cfg(not(target_os = "linux"))]
fn peer_is_this_user(_: c_int) -> bool {
    true
}

/// Whether the holder end of a claim has gone. Nothing is ever written to a
/// claim, so anything but "would block" means it closed.
fn closed(fd: c_int) -> bool {
    let mut byte = 0u8;
    loop {
        // SAFETY: one byte into a live local, on a non-blocking descriptor.
        let rc = unsafe { libc::recv(fd, (&raw mut byte).cast(), 1, libc::MSG_DONTWAIT) };
        if rc > 0 {
            continue;
        }
        if rc == 0 {
            return true;
        }
        let error = std::io::Error::last_os_error().errno();
        return !matches!(error, Some(libc::EAGAIN) | Some(libc::EINTR));
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use crate::mach::wire;
    use libc::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    const CLOSED_ENDS: &str = "ROSEMARY_MACH_SENDERS_TEST_CLOSED_ENDS";

    #[test]
    fn notifications_resume_after_the_wake_pipe_closes() {
        for ends in ["writer", "both"] {
            // Closing the global wake pipe must not disrupt other Mach tests.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "mach::senders::restart_tests::restart_child"])
                .env(CLOSED_ENDS, ends)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{ends}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn restart_child() {
        let Ok(ends) = std::env::var(CLOSED_ENDS) else {
            return;
        };
        let existing = wire::Receiver::bind().unwrap();
        let notify = wire::Receiver::bind().unwrap();
        assert!(request(existing.address(), Some(notify.address()), 0));
        let null = std::fs::File::options()
            .write(true)
            .open("/dev/null")
            .unwrap();
        let reused = {
            let registry = lock();
            let [read, write] = registry.wake.as_ref().unwrap();
            if ends == "both" {
                assert_eq!(unsafe { libc::close(read.fd) }, 0);
            }
            // Replace the closed writer's number before the worker can retire it.
            assert_eq!(unsafe { libc::dup2(null.as_raw_fd(), write.fd) }, write.fd);
            unsafe { OwnedFd::from_raw_fd(write.fd) }
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while !lock()
            .wake
            .as_ref()
            .is_some_and(|[_, write]| write.fd != reused.as_raw_fd())
        {
            assert!(Instant::now() < deadline, "the wake pipe was not replaced");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            WakeFd::identity(reused.as_raw_fd()),
            WakeFd::identity(null.as_raw_fd()),
            "the replacement descriptor was closed"
        );

        // The old request must survive, and the new worker must also watch new ports.
        drop(wire::claim(existing.address()).expect("a claim on the existing port"));
        assert!(
            notify.receive(2000).unwrap().is_some(),
            "the existing request was lost"
        );
        let new_port = wire::Receiver::bind().unwrap();
        assert!(request(new_port.address(), Some(notify.address()), 0));
        drop(wire::claim(new_port.address()).expect("a claim on the new port"));
        assert!(
            notify.receive(2000).unwrap().is_some(),
            "the new request was not delivered"
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn senders_ticks() -> u64 {
        let read = |task: &std::path::Path, file| {
            std::fs::read_to_string(task.join(file)).unwrap_or_default()
        };
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .flatten()
            .map(|task| task.path())
            .filter(|task| read(task, "comm").trim() == "mach-senders")
            .map(|task| cpu_ticks(&read(&task, "stat")))
            .sum()
    }

    fn cpu_ticks(stat: &str) -> u64 {
        let (_, fields) = stat.rsplit_once(')').unwrap();
        let times = fields.split_whitespace().skip(11).take(2);
        times.map(|time| time.parse::<u64>().unwrap()).sum()
    }

    #[test]
    fn a_listener_closed_under_the_thread_does_not_spin_it() {
        let mut pipe = [0 as c_int; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let address = 0x5eed_0000_0000_0001;
        track(address, pipe[0], true, Vec::new());
        unsafe {
            libc::close(pipe[0]);
            libc::close(pipe[1]);
        }
        assert!(request(address, None, 0));
        std::thread::sleep(std::time::Duration::from_millis(100));
        let before = senders_ticks();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let spent = senders_ticks() - before;
        untrack(address);
        assert!(spent < 10, "mach-senders used {spent} ticks in 500 ms");
    }
}
