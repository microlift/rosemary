//! The transport under distributed notifications: what `distnoted` carries
//! between the processes of one login session on a Mac, carried here between
//! the guests of one prefix.
//!
//! Every process that observes binds a datagram socket named for its pid in
//! the prefix's `distnote` directory, next to the process server's socket; a
//! post is one datagram to every socket in there, the poster's own included,
//! because a Mac delivers a process's own distributed posts back to it too.
//! A socket nobody answers on belongs to a process that is gone, and is
//! removed by the first post that finds it so.
//!
//! What a message *is* belongs to Foundation; this moves bytes. `<notify.h>`
//! has a [`Channel`] of its own.
//!
//! FIXME (ACCURACY): make an actual `distnoted` rather than implement it here weirdly

use libc::os::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::Mutex;

/// One kind of message, with its own listeners.
pub struct Channel {
    /// The directory its sockets are in, next to the process server's.
    name: &'static str,
    /// The pid the socket was bound for: a fork child inherits the descriptor
    /// but not the name, and must bind its own.
    listening: Mutex<Option<i32>>,
}

/// Distributed notifications.
static DISTRIBUTED: Channel = Channel::new("distnote");

/// [`Channel::listen`] for distributed notifications.
pub fn listen(deliver: fn(Vec<u8>)) -> bool {
    DISTRIBUTED.listen(deliver)
}

/// [`Channel::post`] for distributed notifications.
pub fn post(message: &[u8]) -> bool {
    DISTRIBUTED.post(message)
}

/// The largest message carried; a datagram socket's default send buffer on
/// Linux is about twice this.
pub const MAX_MESSAGE: usize = 64 * 1024;

impl Channel {
    pub const fn new(name: &'static str) -> Channel {
        Channel {
            name,
            listening: Mutex::new(None),
        }
    }

    /// The prefix's rendezvous directory, or `None` outside any server's reach
    /// - a test binary, or a host with no server configured - where messages
    /// stay inside the process.
    fn directory(&self) -> Option<PathBuf> {
        let _host = crate::syscall::ScopedHostSyscallContext::new();
        Some(server::client::directory()?.join(self.name))
    }

    /// Receive every message posted in this prefix from now on, calling
    /// `deliver` on a thread of this module's with each. Idempotent per
    /// process; false when there is nowhere to listen.
    pub fn listen(&self, deliver: fn(Vec<u8>)) -> bool {
        let pid = std::process::id() as i32;
        let mut listening = self.listening.lock().unwrap_or_else(|e| e.into_inner());
        if *listening == Some(pid) {
            return true;
        }
        let Some(directory) = self.directory() else {
            return false;
        };
        if server::location::prepare(&directory).is_err() {
            return false;
        }
        let path = directory.join(pid.to_string());
        // A stale socket of a process that had this pid before.
        let _ = std::fs::remove_file(&path);
        let Ok(socket) = UnixDatagram::bind(&path) else {
            return false;
        };
        let spawned = std::thread::Builder::new()
            .name(self.name.into())
            .spawn(move || {
                let mut buffer = vec![0u8; MAX_MESSAGE];
                loop {
                    match socket.recv(&mut buffer) {
                        Ok(n) => deliver(buffer[..n].to_vec()),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => return,
                    }
                }
            });
        if spawned.is_err() {
            let _ = std::fs::remove_file(&path);
            return false;
        }
        *listening = Some(pid);
        true
    }

    /// Send `message` to every listener in the prefix. False when there is no
    /// prefix to send in, which leaves delivery to the caller.
    pub fn post(&self, message: &[u8]) -> bool {
        if message.len() > MAX_MESSAGE {
            return false;
        }
        let Some(directory) = self.directory() else {
            return false;
        };
        let Ok(socket) = UnixDatagram::unbound() else {
            return false;
        };
        // A listener that has stopped reading loses this message rather than
        // stalling the poster.
        let _ = socket.set_nonblocking(true);
        let Ok(entries) = std::fs::read_dir(&directory) else {
            // Nobody has listened yet, so there is nobody to tell.
            return true;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if let Err(e) = socket.send_to(message, &path)
                && e.kind() == std::io::ErrorKind::ConnectionRefused
            {
                let _ = std::fs::remove_file(&path);
            }
        }
        true
    }

    /// The number kept for `name`, which every process of the prefix shares;
    /// zero until one is set.
    pub fn state(&self, name: &str) -> u64 {
        self.state_path(name)
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| bytes.try_into().ok())
            .map_or(0, u64::from_ne_bytes)
    }

    /// Set what [`state`](Self::state) reads. False when it cannot be kept.
    pub fn set_state(&self, name: &str, state: u64) -> bool {
        let Some(path) = self.state_path(name) else {
            return false;
        };
        let Some(directory) = path.parent() else {
            return false;
        };
        server::location::prepare(directory).is_ok()
            && std::fs::write(&path, state.to_ne_bytes()).is_ok()
    }

    /// The state's file, whose name spells `name` in hexadecimal: any text may
    /// be a name, and not any text may be a file's.
    fn state_path(&self, name: &str) -> Option<PathBuf> {
        let file: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
        let states = format!("{}-state", self.name);
        Some(self.directory()?.with_file_name(states).join(file))
    }
}
