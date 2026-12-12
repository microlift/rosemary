//! The host process standing in for a guest process the guest started:
//! `rosemary-hv --stub`, which runs no guest code. The guest process takes
//! its pid, so the pid is unique on the host and names a process that ends
//! with the guest's status. Signals the host sends it are passed to the
//! companion, which delivers them to the guest process.
//!
//! It also sends the guest process's messages to host services, for
//! [`crate::relay`].
//!
//! The companion and a stub share a socket: the companion writes the guest's
//! wait status when it exits, and the stub writes the number of each signal
//! it catches. See "The stub" in docs/design/hypervisor-processes.md.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::relay::Relay;

/// The argument that starts `rosemary-hv` as a stub.
pub const STUB_FLAG: &str = "--stub";
/// The descriptor a stub finds its socket at.
const STUB_SOCKET_FD: i32 = 3;
/// `TASK_AUDIT_TOKEN` and `TASK_AUDIT_TOKEN_COUNT`.
const TASK_AUDIT_TOKEN: u32 = 15;
pub const AUDIT_TOKEN_WORDS: usize = 8;

unsafe extern "C" {
    static mach_task_self_: u32;
    fn task_name_for_pid(target: u32, pid: libc::c_int, name: *mut u32) -> libc::c_int;
    fn task_info(task: u32, flavor: u32, info: *mut u32, count: *mut u32) -> libc::c_int;
    fn mach_port_deallocate(task: u32, name: u32) -> libc::c_int;
}

/// The audit token of host process `pid`.
fn audit_token_of(pid: i32) -> Result<[u32; AUDIT_TOKEN_WORDS], i32> {
    let mut name = 0;
    // SAFETY: valid out-pointer; a name port grants no control of the task.
    if unsafe { task_name_for_pid(mach_task_self_, pid, &mut name) } != 0 {
        return Err(libc::ESRCH);
    }
    let mut token = [0u32; AUDIT_TOKEN_WORDS];
    let mut count = AUDIT_TOKEN_WORDS as u32;
    // SAFETY: an out-array of `count` words.
    let kr = unsafe { task_info(name, TASK_AUDIT_TOKEN, token.as_mut_ptr(), &mut count) };
    // SAFETY: drops the right taken above.
    unsafe { mach_port_deallocate(mach_task_self_, name) };
    if kr != 0 {
        return Err(libc::ESRCH);
    }
    Ok(token)
}

/// `POSIX_SPAWN_CLOEXEC_DEFAULT`: the stub inherits only its socket.
const POSIX_SPAWN_CLOEXEC_DEFAULT: libc::c_short = 0x4000;
const NSIG: i32 = 32;

/// Signals a stub leaves alone: those that cannot be caught, the one its
/// own lack of children raises, and job control, which the companion's
/// process group already gets.
fn passes_on(signo: i32) -> bool {
    !matches!(
        signo,
        libc::SIGKILL
            | libc::SIGSTOP
            | libc::SIGCHLD
            | libc::SIGCONT
            | libc::SIGTSTP
            | libc::SIGTTIN
            | libc::SIGTTOU
    )
}

/// A running stub, seen from the companion.
pub struct Stub {
    pid: i32,
    socket: UnixStream,
    /// The stub's audit token, which is the guest process's identity.
    audit_token: [u32; AUDIT_TOKEN_WORDS],
}

impl Stub {
    /// Start a stub for the guest program at `path`, named so in `ps`, that sends
    /// the program's messages to the host.
    pub fn spawn(path: &str) -> Result<(Self, Relay), i32> {
        let companion = std::env::current_exe().map_err(|_| libc::ENOENT)?;
        Self::spawn_from(&companion, path)
    }

    /// As [`spawn`](Self::spawn), with the companion's executable at `exe`.
    pub fn spawn_from(exe: &Path, path: &str) -> Result<(Self, Relay), i32> {
        let (ours, theirs) =
            UnixStream::pair().map_err(|e| e.raw_os_error().unwrap_or(libc::EAGAIN))?;
        let cstr = |s: &str| std::ffi::CString::new(s).map_err(|_| libc::EINVAL);
        let exe = cstr(exe.to_str().ok_or(libc::ENOENT)?)?;
        let args = [cstr("rosemary-hv")?, cstr(STUB_FLAG)?, cstr(path)?];
        let mut argv: Vec<*mut libc::c_char> = args.iter().map(|a| a.as_ptr().cast_mut()).collect();
        argv.push(core::ptr::null_mut());
        let envp: [*mut libc::c_char; 1] = [core::ptr::null_mut()];
        let mut pid = 0;
        // SAFETY: the attribute and action objects are initialized before
        // use and destroyed after; every string outlives the call.
        let (r, relay) = unsafe {
            let mut actions: libc::posix_spawn_file_actions_t = core::ptr::null_mut();
            let mut attr: libc::posix_spawnattr_t = core::ptr::null_mut();
            libc::posix_spawn_file_actions_init(&mut actions);
            libc::posix_spawnattr_init(&mut attr);
            libc::posix_spawn_file_actions_adddup2(
                &mut actions,
                theirs.as_raw_fd(),
                STUB_SOCKET_FD,
            );
            let mut all: libc::sigset_t = 0;
            libc::sigfillset(&mut all);
            let mut none: libc::sigset_t = 0;
            libc::sigemptyset(&mut none);
            libc::posix_spawnattr_setsigdefault(&mut attr, &all);
            libc::posix_spawnattr_setsigmask(&mut attr, &none);
            libc::posix_spawnattr_setflags(
                &mut attr,
                POSIX_SPAWN_CLOEXEC_DEFAULT
                    | libc::POSIX_SPAWN_SETSIGDEF as libc::c_short
                    | libc::POSIX_SPAWN_SETSIGMASK as libc::c_short,
            );
            let relay = Relay::for_spawn(&mut attr);
            let r = match relay {
                Ok(_) => libc::posix_spawn(
                    &mut pid,
                    exe.as_ptr(),
                    &actions,
                    &attr,
                    argv.as_ptr(),
                    envp.as_ptr(),
                ),
                Err(e) => e,
            };
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attr);
            (r, relay)
        };
        drop(theirs);
        if r != 0 {
            return Err(r);
        }
        let audit_token = audit_token_of(pid).inspect_err(|_| {
            // The stub ends once its socket closes; reap it.
            let mut status = 0;
            // SAFETY: shuts our end so the stub exits, then reaps our own child.
            unsafe {
                libc::shutdown(ours.as_raw_fd(), libc::SHUT_RDWR);
                libc::waitpid(pid, &mut status, 0);
            }
        })?;
        let stub = Stub {
            pid,
            socket: ours,
            audit_token,
        };
        Ok((stub, relay?))
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn audit_token(&self) -> [u32; AUDIT_TOKEN_WORDS] {
        self.audit_token
    }

    /// Pass each signal the stub catches to `deliver`, on a thread of its
    /// own, until the stub exits; then reap it.
    pub fn forward_signals(&self, deliver: impl Fn(i32) + Send + 'static) -> Result<(), i32> {
        let mut socket = self.socket.try_clone().map_err(|_| libc::EAGAIN)?;
        let pid = self.pid;
        std::thread::Builder::new()
            .name("guest process stub".into())
            .spawn(move || {
                let mut signo = [0u8; 4];
                while socket.read_exact(&mut signo).is_ok() {
                    deliver(i32::from_le_bytes(signo));
                }
                let mut status = 0;
                // SAFETY: reaps our own child, which has closed its socket.
                while unsafe { libc::waitpid(pid, &mut status, 0) } == -1
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                {
                }
            })
            .map(|_| ())
            .map_err(|_| libc::EAGAIN)
    }

    /// Make the stub exit as the guest process did, with wait status `status`.
    pub fn finish(self, status: i32) {
        let mut socket = self.socket;
        // A stub that is gone already has nothing left to say it with.
        let _ = socket.write_all(&status.to_le_bytes());
    }
}

/// `rosemary-hv --stub`: wait for the guest's status and end with it,
/// passing caught signals on meanwhile.
pub fn main() -> ! {
    // SAFETY: the companion put the socket here; nothing else owns it.
    let socket = unsafe { OwnedFd::from_raw_fd(STUB_SOCKET_FD) };
    let mut socket = UnixStream::from(socket);
    for signo in 1..NSIG {
        if passes_on(signo) {
            // SAFETY: installs an async-signal-safe handler.
            unsafe { libc::signal(signo, on_signal as *const () as libc::sighandler_t) };
        }
    }
    if let Err(kr) = crate::relay::serve() {
        eprintln!("rosemary-hv: a stub cannot send its guest's messages ({kr:#x})");
    }
    let mut status = [0u8; 4];
    loop {
        match socket.read_exact(&mut status) {
            Ok(()) => exit_as(i32::from_le_bytes(status)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // The companion is gone, and the guest process with it.
            Err(_) => std::process::exit(1),
        }
    }
}

extern "C" fn on_signal(signo: libc::c_int) {
    let bytes = signo.to_le_bytes();
    // SAFETY: write(2) is async-signal-safe; a short write loses one signal.
    unsafe { libc::write(STUB_SOCKET_FD, bytes.as_ptr().cast(), bytes.len()) };
}

/// End this process as one with wait status `status` would have ended.
pub fn exit_as(status: i32) -> ! {
    let signo = status & 0x7f;
    if signo == 0 {
        std::process::exit((status >> 8) & 0xff);
    }
    // SAFETY: restores the default action and raises the signal at ourselves.
    unsafe {
        libc::signal(signo, libc::SIG_DFL);
        let mut set: libc::sigset_t = 0;
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, signo);
        libc::sigprocmask(libc::SIG_UNBLOCK, &set, core::ptr::null_mut());
        libc::kill(libc::getpid(), signo);
    }
    std::process::exit(128 + signo);
}
