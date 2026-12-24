//! Keeping a moved receive right's descriptors open until its receiver has them.
//!
//! XNU's unix-domain garbage collector only marks from descriptors that are
//! themselves in flight, so it never looks inside the queue of a socket a
//! process simply holds. A descriptor whose only reference is a queued
//! `SCM_RIGHTS` message is taken for an unreachable cycle and its socket is
//! flushed (`SS_CANTRCVMORE`) the next time any unix socket is freed. A port
//! that arrives that way can never receive again.
//!
//! So on such a host the sender keeps its own copies of a moved receive right
//! until the message carrying it is gone from the queue. The message also
//! carries one end of a token pair that nothing claims: the receiver closes it
//! with the rest of the datagram once the right is adopted, and the kernel
//! closes it if the message is discarded unread. Either way the end kept here
//! sees the peer go, and the copies are released.
//!
//! FIXME (ACCURACY): a sender that exits before the message is received takes
//! its copies with it, which reopens the window.

use libc::os::error::ErrorExt;
use libc::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ffi::c_int;
use std::sync::Mutex;

use super::wire::Moved;

/// Whether the host's collector flushes sockets that are only in flight.
pub const NEEDED: bool = cfg!(target_os = "macos");

/// The two ends of a token: `far` travels with the message, `near` stays.
pub struct Token {
    near: OwnedFd,
    far: OwnedFd,
}

impl Token {
    pub fn new() -> std::io::Result<Self> {
        let mut pair = [0 as c_int; 2];
        // SAFETY: a two-element array, as `socketpair` requires.
        if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: descriptors just opened and owned by nothing else.
        let (near, far) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
        for fd in [&near, &far] {
            // SAFETY: a descriptor owned above.
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        Ok(Token { near, far })
    }

    /// The end to put in the message.
    pub fn far(&self) -> c_int {
        self.far.as_raw_fd()
    }
}

struct Held {
    token: OwnedFd,
    moved: Vec<Moved>,
}

struct Registry {
    held: Vec<Held>,
    owner: u32,
    wake: Option<(c_int, c_int)>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    held: Vec::new(),
    owner: 0,
    wake: None,
});

fn lock() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keep `moved` open until the far end of `token` has been closed by whoever
/// ends up with the message it was sent in.
pub fn hold(token: Token, moved: Vec<Moved>) {
    if moved.is_empty() {
        return;
    }
    let Token { near, far } = token;
    drop(far);
    let mut registry = lock();
    if !prepare(&mut registry) {
        moved.into_iter().for_each(Moved::close);
        return;
    }
    registry.held.push(Held { token: near, moved });
    wake(&registry);
}

/// In a fork child: the copies are the parent's to release, not this task's.
pub fn forked() {
    let mut registry = lock();
    release_all(&mut registry);
    if let Some((read, write)) = registry.wake.take() {
        // SAFETY: the parent's wake pipe, inherited and used by nothing here.
        unsafe {
            libc::close(read);
            libc::close(write);
        }
    }
    registry.owner = 0;
}

fn release_all(registry: &mut Registry) {
    for held in registry.held.drain(..) {
        held.moved.into_iter().for_each(Moved::close);
    }
}

fn prepare(registry: &mut Registry) -> bool {
    let me = std::process::id();
    if registry.owner == me && registry.wake.is_some() {
        return true;
    }
    release_all(registry);
    let mut pipe = [0 as c_int; 2];
    // SAFETY: a two-element array, as `pipe` requires.
    if unsafe { libc::pipe(pipe.as_mut_ptr()) } < 0 {
        return false;
    }
    for fd in pipe {
        // SAFETY: descriptors just opened.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let read = pipe[0];
    let started = std::thread::Builder::new()
        .name("mach-handoff".into())
        .spawn(move || run(read, me))
        .is_ok();
    if !started {
        for fd in pipe {
            // SAFETY: the descriptors opened above, never shared.
            unsafe { libc::close(fd) };
        }
        return false;
    }
    registry.owner = me;
    registry.wake = Some((pipe[0], pipe[1]));
    true
}

fn wake(registry: &Registry) {
    if let Some((_, write)) = registry.wake {
        // SAFETY: one byte from a live local to the registry's own pipe.
        unsafe { libc::write(write, [0u8].as_ptr().cast(), 1) };
    }
}

fn run(wake_read: c_int, owner: u32) {
    loop {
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
            polled.extend(registry.held.iter().map(|held| libc::pollfd {
                fd: held.token.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }));
        }
        // SAFETY: `polled` is exactly the live `pollfd`s the count names.
        let rc = unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, -1) };
        if rc < 0 && std::io::Error::last_os_error().errno() != Some(libc::EINTR) {
            return;
        }
        if polled[0].revents != 0 {
            let mut drain = [0u8; 64];
            // SAFETY: a live buffer of the length given.
            while unsafe { libc::read(wake_read, drain.as_mut_ptr().cast(), 64) } > 0 {}
        }
        // Nothing is ever written to a token, so any event means the far end
        // closed. Matched by descriptor: an entry is only removed here.
        let gone: Vec<c_int> = polled[1..]
            .iter()
            .filter(|poll| poll.revents != 0)
            .map(|poll| poll.fd)
            .collect();
        if gone.is_empty() {
            continue;
        }
        let mut registry = lock();
        if registry.owner != owner {
            return;
        }
        let (released, kept) = registry
            .held
            .drain(..)
            .partition(|held| gone.contains(&held.token.as_raw_fd()));
        registry.held = kept;
        drop(registry);
        for held in released {
            held.moved.into_iter().for_each(Moved::close);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mach::wire::{Receiver, send};

    /// Whether a port is still bound at `address`: a send there succeeds.
    fn bound(address: crate::mach::wire::Address) -> bool {
        send(address, b"probe", &[]).is_ok()
    }

    fn wait_unbound(address: crate::mach::wire::Address) -> bool {
        (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            !bound(address)
        })
    }

    #[test]
    fn keeps_a_moved_port_until_its_message_is_received() {
        let destination = Receiver::bind().expect("bind");
        let port = Receiver::bind().expect("bind");
        let address = port.address();
        let moved = port.into_parts();
        let token = Token::new().expect("token");
        send(destination.address(), b"right", &[moved.fd, token.far()]).expect("send");
        hold(token, vec![moved]);

        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            bound(address),
            "released while the message was still queued"
        );

        let message = destination
            .receive(1000)
            .expect("receive")
            .expect("a message");
        drop(message);
        assert!(wait_unbound(address), "kept after the message was received");
    }

    #[test]
    fn releases_a_moved_port_whose_message_is_discarded() {
        let destination = Receiver::bind().expect("bind");
        let port = Receiver::bind().expect("bind");
        let address = port.address();
        let moved = port.into_parts();
        let token = Token::new().expect("token");
        send(destination.address(), b"right", &[moved.fd, token.far()]).expect("send");
        hold(token, vec![moved]);

        drop(destination);
        assert!(
            wait_unbound(address),
            "kept after the message was discarded"
        );
    }

    /// Free a unix socket that has a descriptor in flight on it, which is what
    /// sets XNU's collector off.
    fn run_the_collector() {
        let carrier = Receiver::bind().expect("bind");
        let passenger = Receiver::bind().expect("bind");
        send(carrier.address(), b"x", &[passenger.fd()]).expect("send");
        drop(passenger);
        drop(carrier);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    #[test]
    fn a_moved_port_still_receives_after_the_host_collects() {
        let destination = Receiver::bind().expect("bind");
        let port = Receiver::bind().expect("bind");
        let address = port.address();
        let moved = port.into_parts();
        let token = Token::new().expect("token");
        send(destination.address(), b"right", &[moved.fd, token.far()]).expect("send");
        match NEEDED {
            true => hold(token, vec![moved]),
            false => moved.close(),
        }
        run_the_collector();

        let mut message = destination
            .receive(1000)
            .expect("receive")
            .expect("a message");
        let fd = message.take_fd(0).expect("the moved port");
        drop(message);
        // SAFETY: the descriptor just taken, for the socket bound to `address`.
        let adopted = unsafe { Receiver::adopt(fd, -1, Vec::new(), true, address) };
        send(address, b"after", &[]).expect("send");
        let arrived = adopted.receive(1000).expect("receive").expect("a message");
        assert_eq!(arrived.bytes, b"after");
    }
}
