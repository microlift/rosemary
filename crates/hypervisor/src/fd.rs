//! Per-process descriptor tables. Every guest process lives in the one
//! companion process, so a guest descriptor names an entry of its process's
//! table, which holds a host descriptor of the companion's. Entries that a
//! fork made share one host descriptor. A `dup` has its own host descriptor
//! for the same open file, so kqueue can register each descriptor separately.
//!
//! A syscall whose arguments include a descriptor must say which in
//! [`fd_args`], or translate them itself; one that makes a descriptor must
//! install the host's in the caller's table. An untranslated number would
//! reach whatever host descriptor has it, the companion's own included.

use std::os::fd::RawFd;
use std::sync::{Arc, Mutex};

use crate::kernel::Kernel;
use crate::numbers::bsd;
use crate::syscall::{Args, SysResult, copy_in, copy_out};

/// `AT_FDCWD`, which the `*at` calls take for the current directory and
/// which passes through untranslated, as does -1 for "no descriptor".
const AT_FDCWD: i32 = -2;
const NO_FD: i32 = -1;

/// `GUARD_DUP`: a guarded descriptor that may not be duplicated.
const GUARD_DUP: u32 = 1 << 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Plain,
    /// Not inherited across fork, as xnu's `fdt_fork` drops kqueues.
    Kqueue,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Guard {
    pub id: u64,
    pub flags: u32,
}

/// A host descriptor one or more guest entries name.
#[derive(Debug)]
pub struct HostFd {
    fd: RawFd,
    kind: Kind,
    /// A guarded descriptor can only be closed with its guard.
    guard: Mutex<Option<Guard>>,
}

unsafe extern "C" {
    fn guarded_close_np(fd: libc::c_int, guard: *const u64) -> libc::c_int;
}

impl HostFd {
    pub fn new(fd: RawFd, kind: Kind, guard: Option<Guard>) -> Arc<Self> {
        Arc::new(HostFd {
            fd,
            kind,
            guard: Mutex::new(guard),
        })
    }

    pub fn raw(&self) -> RawFd {
        self.fd
    }

    fn duplicate(&self) -> Result<Arc<Self>, i32> {
        // SAFETY: self keeps the descriptor live.
        let fd = unsafe { libc::fcntl(self.fd, libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(host_errno());
        }
        Ok(Self::new(fd, self.kind, None))
    }

    pub fn guard(&self) -> Option<Guard> {
        *self.guard.lock().unwrap()
    }

    pub fn set_guard(&self, guard: Option<Guard>) {
        *self.guard.lock().unwrap() = guard;
    }
}

impl Drop for HostFd {
    fn drop(&mut self) {
        // SAFETY: the descriptor is this value's alone; a guarded one must be
        // closed with its guard, or the host kills the companion.
        unsafe {
            match *self.guard.get_mut().unwrap() {
                Some(guard) => guarded_close_np(self.fd, &guard.id),
                None => libc::close(self.fd),
            }
        };
    }
}

#[derive(Clone, Debug)]
struct Slot {
    file: Arc<HostFd>,
    cloexec: bool,
}

/// One guest process's descriptors.
#[derive(Clone, Default, Debug)]
pub struct FdTable {
    slots: Vec<Option<Slot>>,
    limit: NofileLimit,
    lock_owner: crate::locks::Owner,
}

/// `_RLIMIT_POSIX_FLAG`, which libc ors into the resource; xnu ignores it.
const RLIMIT_POSIX_FLAG: i32 = 0x1000;

/// A process's `RLIMIT_NOFILE`. It is the guest's own and not the
/// companion's, whose host table also holds descriptors of its own (file
/// mappings, kqueues, the VM's) that xnu would never charge to the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NofileLimit {
    cur: u64,
    max: u64,
}

impl NofileLimit {
    /// The companion's host limit as it stands.
    fn host() -> Self {
        let mut rl = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a live `struct rlimit`.
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) };
        NofileLimit {
            cur: rl.rlim_cur,
            max: rl.rlim_max,
        }
    }

    /// Most descriptors the process may hold: xnu stores any soft limit but
    /// enforces at most `kern.maxfilesperproc`.
    fn descriptors(self) -> usize {
        usize::try_from(self.cur.min(max_files_per_proc())).unwrap_or(usize::MAX)
    }

    /// `setrlimit(RLIMIT_NOFILE)` as xnu's `dosetrlimit` checks it.
    fn set(&mut self, new: NofileLimit) -> Result<(), i32> {
        if new.cur > new.max {
            return Err(libc::EINVAL);
        }
        // SAFETY: no arguments.
        if new.max > self.max && unsafe { libc::geteuid() } != 0 {
            return Err(libc::EPERM);
        }
        *self = new;
        Ok(())
    }
}

impl Default for NofileLimit {
    fn default() -> Self {
        NofileLimit::host()
    }
}

fn max_files_per_proc() -> u64 {
    #[static_init::dynamic]
    static MAX: u64 = read_max_files_per_proc();
    *MAX
}

fn read_max_files_per_proc() -> u64 {
    const NAME: &std::ffi::CStr = c"kern.maxfilesperproc";
    let mut max: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name and an int-sized out buffer.
    let r = unsafe {
        libc::sysctlbyname(
            NAME.as_ptr(),
            (&raw mut max).cast(),
            &mut len,
            core::ptr::null_mut(),
            0,
        )
    };
    // Unreadable, the soft limit alone bounds the table.
    match r {
        0 => u64::try_from(max).unwrap_or(0),
        _ => u64::MAX,
    }
}

/// Give the companion's own host table room up to the system's per-process
/// ceiling. Call after [`FdTable::inherited`] has taken the guest's limit.
pub fn raise_host_limit() {
    let host = NofileLimit::host();
    let rl = libc::rlimit {
        rlim_cur: host.max.min(max_files_per_proc()).max(host.cur),
        rlim_max: host.max,
    };
    // SAFETY: a live `struct rlimit`. Failure leaves the old limit, which
    // the guest's own accounting does not depend on.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rl) };
}

impl FdTable {
    /// The initial process's table: every descriptor the companion was
    /// started with. Standard input, output and error are duplicates, so
    /// the companion keeps its own whatever the guest closes.
    pub fn inherited() -> Self {
        let mut table = FdTable::default();
        // Find them all before duplicating any: a duplicate takes the
        // lowest free number, which the scan would then adopt as the guest's.
        let live: Vec<(RawFd, i32)> = (0..table.limit.descriptors() as RawFd)
            // SAFETY: queries a descriptor that may not exist.
            .map(|fd| (fd, unsafe { libc::fcntl(fd, libc::F_GETFD) }))
            .filter(|&(_, flags)| flags != -1)
            .collect();
        for (fd, flags) in live {
            let host = if fd <= libc::STDERR_FILENO {
                // SAFETY: duplicates a live descriptor.
                let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
                if dup == -1 {
                    continue;
                }
                dup
            } else {
                fd
            };
            table.put(
                fd as usize,
                Slot {
                    file: HostFd::new(host, Kind::Plain, None),
                    cloexec: flags & libc::FD_CLOEXEC != 0,
                },
            );
        }
        table
    }

    fn put(&mut self, at: usize, slot: Slot) {
        if self.slots.len() <= at {
            self.slots.resize(at + 1, None);
        }
        self.vacate(at);
        self.slots[at] = Some(slot);
    }

    /// Free entry `at`, if it is in use: every close of a descriptor comes here.
    fn vacate(&mut self, at: usize) {
        if let Some(slot) = self.slots[at].take() {
            crate::locks::closed(self.lock_owner, slot.file);
        }
    }

    /// Whom the process's record locks belong to.
    pub fn lock_owner(&self) -> crate::locks::Owner {
        self.lock_owner
    }

    fn slot(&self, guest: i32) -> Result<&Slot, i32> {
        usize::try_from(guest)
            .ok()
            .and_then(|i| self.slots.get(i)?.as_ref())
            .ok_or(libc::EBADF)
    }

    pub fn file(&self, guest: i32) -> Result<Arc<HostFd>, i32> {
        Ok(self.slot(guest)?.file.clone())
    }

    #[cfg(test)]
    pub fn host(&self, guest: i32) -> Result<RawFd, i32> {
        Ok(self.slot(guest)?.file.raw())
    }

    /// Translate an argument that may also be `AT_FDCWD` or -1.
    fn translate(&self, guest: i32) -> Result<Option<Arc<HostFd>>, i32> {
        match guest {
            AT_FDCWD | NO_FD => Ok(None),
            _ => self.file(guest).map(Some),
        }
    }

    /// The guest descriptor naming `host`, to report a host event.
    pub fn guest_of(&self, host: RawFd) -> Option<i32> {
        self.slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.file.raw() == host))
            .map(|i| i as i32)
    }

    fn lowest_free(&self, min: usize) -> Result<usize, i32> {
        let at = (min..)
            .find(|&i| self.slots.get(i).is_none_or(Option::is_none))
            .unwrap();
        if at >= self.limit.descriptors() {
            return Err(libc::EMFILE);
        }
        Ok(at)
    }

    /// Install `file` at the lowest free descriptor, at least `min`.
    pub fn install_file(
        &mut self,
        file: Arc<HostFd>,
        cloexec: bool,
        min: usize,
    ) -> Result<i32, i32> {
        let at = self.lowest_free(min)?;
        self.put(at, Slot { file, cloexec });
        Ok(at as i32)
    }

    /// Take ownership of a new host descriptor and give it the lowest free
    /// guest descriptor. On failure the host descriptor is closed.
    pub fn install(&mut self, host: RawFd, kind: Kind, guard: Option<Guard>) -> Result<i32, i32> {
        self.install_file(HostFd::new(host, kind, guard), false, 0)
    }

    /// `close`: free the descriptor. The host's closes with its last entry.
    pub fn close(&mut self, guest: i32) -> Result<(), i32> {
        let slot = self.slot(guest)?;
        if slot.file.guard().is_some() {
            // xnu raises EXC_GUARD here; refusing keeps the host's descriptor,
            // which only a guarded close may close.
            eprintln!("[hv] refusing close of guarded descriptor {guest}");
            return Err(libc::EPERM);
        }
        self.vacate(guest as usize);
        Ok(())
    }

    /// `guarded_close_np`: close a descriptor whose guard is `id`.
    pub fn guarded_close(&mut self, guest: i32, id: u64) -> Result<(), i32> {
        match self.slot(guest)?.file.guard() {
            Some(guard) if guard.id == id => {
                self.vacate(guest as usize);
                Ok(())
            }
            _ => Err(libc::EPERM),
        }
    }

    /// `dup` and `fcntl(F_DUPFD)`: another descriptor for the same open file.
    pub fn dup(&mut self, guest: i32, min: usize, cloexec: bool) -> Result<i32, i32> {
        let file = self.slot(guest)?.file.clone();
        if file.guard().is_some_and(|g| g.flags & GUARD_DUP != 0) {
            eprintln!("[hv] refusing dup of guarded descriptor {guest}");
            return Err(libc::EPERM);
        }
        let at = self.lowest_free(min)?;
        self.put(
            at,
            Slot {
                file: file.duplicate()?,
                cloexec,
            },
        );
        Ok(at as i32)
    }

    /// `dup2(from, to)`: `to` names what `from` does, closing what it named.
    pub fn dup2(&mut self, from: i32, to: i32) -> Result<i32, i32> {
        let file = self.slot(from)?.file.clone();
        let to_index = usize::try_from(to).map_err(|_| libc::EBADF)?;
        if to_index >= self.limit.descriptors() {
            return Err(libc::EBADF);
        }
        if from == to {
            return Ok(to);
        }
        if file.guard().is_some_and(|g| g.flags & GUARD_DUP != 0) {
            return Err(libc::EPERM);
        }
        if self.slot(to).is_ok_and(|s| s.file.guard().is_some()) {
            return Err(libc::EPERM);
        }
        self.put(
            to_index,
            Slot {
                file: file.duplicate()?,
                cloexec: false,
            },
        );
        Ok(to)
    }

    pub fn cloexec(&self, guest: i32) -> Result<bool, i32> {
        Ok(self.slot(guest)?.cloexec)
    }

    pub fn set_cloexec(&mut self, guest: i32, cloexec: bool) -> Result<(), i32> {
        self.slot(guest)?;
        self.slots[guest as usize].as_mut().unwrap().cloexec = cloexec;
        Ok(())
    }

    /// The table a forked child starts with: every entry but kqueues and
    /// guarded descriptors, which xnu closes on fork.
    pub fn fork(&self) -> FdTable {
        let slots = self
            .slots
            .iter()
            .map(|s| {
                s.as_ref()
                    .filter(|s| s.file.kind != Kind::Kqueue && s.file.guard().is_none())
                    .cloned()
            })
            .collect();
        FdTable {
            slots,
            limit: self.limit,
            lock_owner: Default::default(),
        }
    }

    /// exec's close of close-on-exec descriptors. Guarded descriptors are
    /// close-on-exec in xnu whatever their flag says.
    pub fn close_on_exec(&mut self) {
        for at in 0..self.slots.len() {
            if self.slots[at]
                .as_ref()
                .is_some_and(|s| s.cloexec || s.file.guard().is_some())
            {
                self.vacate(at);
            }
        }
    }

    /// `POSIX_SPAWN_CLOEXEC_DEFAULT`: close every descriptor not in `keep`.
    pub fn retain_only(&mut self, keep: &[i32]) {
        for at in 0..self.slots.len() {
            if !keep.contains(&(at as i32)) {
                self.vacate(at);
            }
        }
    }

    /// Drop every entry, as a process's exit does.
    pub fn clear(&mut self) {
        (0..self.slots.len()).for_each(|at| self.vacate(at));
        self.slots.clear();
    }

    pub fn is_open(&self, guest: i32) -> bool {
        self.slot(guest).is_ok()
    }
}

/// kevent filters whose ident is a descriptor, and where a `struct kevent`
/// and a `struct kevent_qos_s` both keep ident and filter.
const EVFILT_READ: i16 = -1;
const EVFILT_WRITE: i16 = -2;
const EVFILT_VNODE: i16 = -4;
const EVFILT_EXCEPT: i16 = -15;
const KEV_IDENT: usize = 0;
const KEV_FILTER: usize = 8;

fn names_fd(event: &[u8]) -> bool {
    let filter = i16::from_le_bytes([event[KEV_FILTER], event[KEV_FILTER + 1]]);
    matches!(
        filter,
        EVFILT_READ | EVFILT_WRITE | EVFILT_VNODE | EVFILT_EXCEPT
    )
}

fn ident(event: &[u8]) -> u64 {
    u64::from_le_bytes(event[KEV_IDENT..KEV_IDENT + 8].try_into().unwrap())
}

/// `SOL_SOCKET` control messages carrying descriptors: `struct cmsghdr`
/// (length, level, type), then the descriptors, each message 4-byte aligned.
const SOL_SOCKET: i32 = 0xffff;
const SCM_RIGHTS: i32 = 1;
const CMSG_HEADER: usize = 12;
const CMSG_ALIGN: usize = 4;

impl FdTable {
    /// Translate the descriptor idents of `events`, each `size` bytes, to
    /// the host's.
    pub fn knotes_to_host(&self, events: &mut [u8], size: usize) -> Result<Vec<Arc<HostFd>>, i32> {
        let mut files = Vec::new();
        for e in events.chunks_mut(size).filter(|e| names_fd(e)) {
            let guest = i32::try_from(ident(e)).map_err(|_| libc::EBADF)?;
            let file = self.file(guest)?;
            e[KEV_IDENT..KEV_IDENT + 8].copy_from_slice(&(file.raw() as u64).to_le_bytes());
            files.push(file);
        }
        Ok(files)
    }

    /// Translate the descriptor idents of events the host returned back.
    pub fn knotes_to_guest(&self, events: &mut [u8], size: usize) {
        for e in events.chunks_mut(size).filter(|e| names_fd(e)) {
            if let Some(guest) = i32::try_from(ident(e)).ok().and_then(|h| self.guest_of(h)) {
                e[KEV_IDENT..KEV_IDENT + 8].copy_from_slice(&(guest as u64).to_le_bytes());
            }
        }
    }

    /// Translate the descriptors `sendmsg` passes in `control` to the host's.
    pub fn rights_to_host(&self, control: &mut [u8]) -> Result<Vec<Arc<HostFd>>, i32> {
        let mut files = Vec::new();
        for_rights(control, |fd| {
            let file = self.file(fd)?;
            let host = file.raw();
            files.push(file);
            Ok(host)
        })?;
        Ok(files)
    }

    /// Install the descriptors `recvmsg` received in `control`, as the
    /// guest's; with `cloexec` (`MSG_CMSG_CLOEXEC`) close-on-exec.
    pub fn install_rights(&mut self, control: &mut [u8], cloexec: bool) -> Result<(), i32> {
        for_rights(control, |fd| {
            let guest = self.install(fd, Kind::Plain, None)?;
            self.set_cloexec(guest, cloexec)?;
            Ok(guest)
        })
    }
}

/// Replace each descriptor in the `SCM_RIGHTS` messages of `control` with
/// what `f` makes of it.
fn for_rights(control: &mut [u8], mut f: impl FnMut(i32) -> Result<i32, i32>) -> Result<(), i32> {
    let i32_at = |b: &[u8], at: usize| i32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    let mut at = 0;
    while at + CMSG_HEADER <= control.len() {
        let len = i32_at(control, at) as u32 as usize;
        if len < CMSG_HEADER || at + len > control.len() {
            break;
        }
        if i32_at(control, at + 4) == SOL_SOCKET && i32_at(control, at + 8) == SCM_RIGHTS {
            for fd_at in (at + CMSG_HEADER..at + len).step_by(4) {
                let fd = f(i32_at(control, fd_at))?;
                control[fd_at..fd_at + 4].copy_from_slice(&fd.to_le_bytes());
            }
        }
        at += len.next_multiple_of(CMSG_ALIGN);
    }
    Ok(())
}

/// The arguments of BSD call `number` that name descriptors, translated
/// before the call is made. Calls that make, close or duplicate
/// descriptors, and those whose descriptors sit in memory, translate their
/// own and are not listed.
pub fn fd_args(number: u32) -> &'static [usize] {
    match number {
        bsd::SYS_read
        | bsd::SYS_read_nocancel
        | bsd::SYS_pread
        | bsd::SYS_pread_nocancel
        | bsd::SYS_write
        | bsd::SYS_write_nocancel
        | bsd::SYS_writev
        | bsd::SYS_writev_nocancel
        | bsd::SYS_pwrite
        | bsd::SYS_pwrite_nocancel
        | bsd::SYS_lseek
        | bsd::SYS_fpathconf
        | bsd::SYS_fstat64
        | bsd::SYS_fstatat64
        | bsd::SYS_faccessat
        | bsd::SYS_openat
        | bsd::SYS_openat_nocancel
        | bsd::SYS_sendmsg
        | bsd::SYS_sendmsg_nocancel
        | bsd::SYS_recvmsg
        | bsd::SYS_recvmsg_nocancel
        | bsd::SYS_fgetattrlist
        | bsd::SYS_getattrlistbulk
        | bsd::SYS_getattrlistat
        | bsd::SYS_fsetattrlist
        | bsd::SYS_fstatfs64
        | bsd::SYS_getdirentries64
        | bsd::SYS_necp_client_action
        | bsd::SYS_necp_session_action
        | bsd::SYS_change_fdguard_np
        | bsd::SYS_guarded_write_np
        | bsd::SYS_guarded_pwrite_np
        | bsd::SYS_unlinkat
        | bsd::SYS_mkdirat
        | bsd::SYS_fchmodat
        | bsd::SYS_fchownat
        | bsd::SYS_readlinkat
        | bsd::SYS_futimes
        | bsd::SYS_fgetxattr
        | bsd::SYS_fsetxattr
        | bsd::SYS_fremovexattr
        | bsd::SYS_flistxattr
        | bsd::SYS_fileport_makeport
        | bsd::SYS_ioctl
        | bsd::SYS_connect
        | bsd::SYS_connect_nocancel
        | bsd::SYS_bind
        | bsd::SYS_accept
        | bsd::SYS_accept_nocancel
        | bsd::SYS_getsockname
        | bsd::SYS_getpeername
        | bsd::SYS_getsockopt
        | bsd::SYS_setsockopt
        | bsd::SYS_sendto
        | bsd::SYS_sendto_nocancel
        | bsd::SYS_recvfrom
        | bsd::SYS_recvfrom_nocancel
        | bsd::SYS_fsync
        | bsd::SYS_fsync_nocancel
        | bsd::SYS_flock
        | bsd::SYS_ftruncate
        | bsd::SYS_fchmod
        | bsd::SYS_fchown
        | bsd::SYS_listen
        | bsd::SYS_shutdown
        | bsd::SYS_kevent
        | bsd::SYS_kevent_qos => &[0],
        bsd::SYS_renameat | bsd::SYS_renameatx_np | bsd::SYS_linkat | bsd::SYS_clonefileat => {
            &[0, 2]
        }
        bsd::SYS_fclonefileat => &[0, 1],
        bsd::SYS_symlinkat => &[1],
        _ => &[],
    }
}

/// Whether BSD call `number` returns a new host descriptor in x0, which
/// must be installed in the caller's table, and of what kind.
pub fn returns_fd(number: u32) -> Option<Kind> {
    match number {
        bsd::SYS_open
        | bsd::SYS_open_nocancel
        | bsd::SYS_openat
        | bsd::SYS_openat_nocancel
        | bsd::SYS_socket
        | bsd::SYS_accept
        | bsd::SYS_accept_nocancel
        | bsd::SYS_shm_open
        | bsd::SYS_fileport_makefd
        | bsd::SYS_necp_open
        | bsd::SYS_necp_session_open => Some(Kind::Plain),
        bsd::SYS_kqueue => Some(Kind::Kqueue),
        _ => None,
    }
}

/// `fcntl` commands answered from the table alone.
const F_DUPFD: i32 = 0;
const F_GETFD: i32 = 1;
const F_SETFD: i32 = 2;
const F_DUPFD_CLOEXEC: i32 = 67;
/// `struct pollfd`: descriptor, events, returned events.
const POLLFD_SIZE: usize = 8;
const POLLNVAL: i16 = 0x20;
const POLL_REVENTS: usize = 6;
/// An `fd_set` is a bitmap in 32-bit words.
const NFDBITS: usize = 32;

fn ok_fd(guest: i32) -> (u64, u64) {
    (guest as u64, 0)
}

fn host_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// Read a guard id the guest passed by pointer.
fn guard_id(k: &mut Kernel, at: u64) -> Result<u64, i32> {
    let bytes = copy_in(k, at, size_of::<u64>())?;
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

/// The BSD calls that work on the caller's descriptor table itself, or
/// `None` if `number` is not one.
pub(crate) fn call(k: &mut Kernel, number: u32, a: &Args) -> Option<SysResult> {
    let process = k.process.clone();
    let mut fds = process.fds.lock().unwrap();
    Some(match number {
        bsd::SYS_close | bsd::SYS_close_nocancel => fds.close(a.int(0)).map(|()| (0, 0)),
        bsd::SYS_dup => fds.dup(a.int(0), 0, false).map(ok_fd),
        bsd::SYS_dup2 => fds.dup2(a.int(0), a.int(1)).map(ok_fd),
        bsd::SYS_ioctl => match a.x[1] {
            cmd @ (libc::FIOCLEX | libc::FIONCLEX) => fds
                .set_cloexec(a.int(0), cmd == libc::FIOCLEX)
                .map(|()| (0, 0)),
            _ => return None,
        },
        bsd::SYS_fcntl | bsd::SYS_fcntl_nocancel => match a.int(1) {
            cmd @ (F_DUPFD | F_DUPFD_CLOEXEC) => {
                let min = usize::try_from(a.int(2)).map_err(|_| libc::EINVAL);
                min.and_then(|min| fds.dup(a.int(0), min, cmd == F_DUPFD_CLOEXEC))
                    .map(ok_fd)
            }
            F_GETFD => fds
                .cloexec(a.int(0))
                .map(|c| (if c { libc::FD_CLOEXEC as u64 } else { 0 }, 0)),
            F_SETFD => fds
                .set_cloexec(a.int(0), a.int(2) & libc::FD_CLOEXEC != 0)
                .map(|()| (0, 0)),
            cmd @ (libc::F_GETLK | libc::F_SETLK | libc::F_SETLKW) => {
                let (file, owner) = (fds.file(a.int(0)), fds.lock_owner());
                drop(fds);
                file.and_then(|file| crate::locks::fcntl(k, owner, file, cmd, a.x[2]))
            }
            _ => return None,
        },
        bsd::SYS_pipe => {
            let mut pipe = [0; 2];
            // SAFETY: valid out-array of two.
            if unsafe { libc::pipe(pipe.as_mut_ptr()) } != 0 {
                return Some(Err(host_errno()));
            }
            // Both descriptors come back in registers, x0 and x1.
            let read = fds.install(pipe[0], Kind::Plain, None);
            let write = fds.install(pipe[1], Kind::Plain, None);
            match (read, write) {
                (Ok(r), Ok(w)) => Ok((r as u64, w as u64)),
                (Ok(r), Err(e)) | (Err(e), Ok(r)) => {
                    let _ = fds.close(r);
                    Err(e)
                }
                (Err(e), Err(_)) => Err(e),
            }
        }
        bsd::SYS_socketpair => {
            let mut pair = [0; 2];
            // SAFETY: valid out-array of two.
            if unsafe { libc::socketpair(a.int(0), a.int(1), a.int(2), pair.as_mut_ptr()) } != 0 {
                return Some(Err(host_errno()));
            }
            let first = fds.install(pair[0], Kind::Plain, None);
            let second = fds.install(pair[1], Kind::Plain, None);
            let (first, second) = match (first, second) {
                (Ok(f), Ok(s)) => (f, s),
                (Ok(f), Err(e)) | (Err(e), Ok(f)) => {
                    let _ = fds.close(f);
                    return Some(Err(e));
                }
                (Err(e), Err(_)) => return Some(Err(e)),
            };
            drop(fds);
            let mut out = first.to_le_bytes().to_vec();
            out.extend_from_slice(&second.to_le_bytes());
            copy_out(k, a.x[3], &out).map(|()| (0, 0))
        }
        bsd::SYS_guarded_close_np => {
            drop(fds);
            guard_id(k, a.x[1]).and_then(|id| {
                process.fds.lock().unwrap().guarded_close(a.int(0), id)?;
                Ok((0, 0))
            })
        }
        bsd::SYS_poll | bsd::SYS_poll_nocancel => {
            drop(fds);
            crate::workq::blocking(k, |k| poll(k, number, a))
        }
        bsd::SYS_select | bsd::SYS_select_nocancel => {
            drop(fds);
            crate::workq::blocking(k, |k| select(k, number, a))
        }
        _ => return None,
    })
}

/// Translate the descriptor arguments of BSD call `number` to the host's
/// before it is made.
pub(crate) fn translate_args(
    k: &Kernel,
    number: u32,
    a: &mut Args,
) -> Result<[Option<Arc<HostFd>>; 8], i32> {
    let mut files = std::array::from_fn(|_| None);
    let fds = k.process.fds.lock().unwrap();
    let extra: &[usize] = match number {
        bsd::SYS_fcntl | bsd::SYS_fcntl_nocancel => &[0],
        // An anonymous mapping's descriptor argument is a VM tag.
        bsd::SYS_mmap if a.int(3) & libc::MAP_ANON == 0 => &[4],
        _ => &[],
    };
    for &i in fd_args(number).iter().chain(extra) {
        let guest = a.int(i);
        let file = fds.translate(guest)?;
        a.x[i] = i64::from(file.as_ref().map_or(guest, |file| file.raw())) as u64;
        files[i] = file;
    }
    Ok(files)
}

/// Install the host descriptor a successful call `number` made in the
/// caller's table, answering with the guest's instead. `a` are the
/// guest's arguments, before translation.
pub(crate) fn install_result(
    k: &mut Kernel,
    number: u32,
    a: &Args,
    result: SysResult,
) -> SysResult {
    let Ok((host, x1)) = result else {
        return result;
    };
    let (kind, guard) = match number {
        bsd::SYS_guarded_open_np => (Kind::Plain, Some((a.x[1], a.x[2]))),
        bsd::SYS_guarded_kqueue_np => (Kind::Kqueue, Some((a.x[0], a.x[1]))),
        bsd::SYS_change_fdguard_np => {
            let guard = match a.x[3] {
                0 => None,
                at => Some(Guard {
                    id: guard_id(k, at)?,
                    flags: a.x[4] as u32,
                }),
            };
            k.process
                .fds
                .lock()
                .unwrap()
                .file(a.int(0))?
                .set_guard(guard);
            return result;
        }
        _ => match returns_fd(number) {
            Some(kind) => (kind, None),
            None => return result,
        },
    };
    let host = host as RawFd;
    let guard = match guard {
        Some((at, flags)) => match guard_id(k, at) {
            Ok(id) => Some(Guard {
                id,
                flags: flags as u32,
            }),
            Err(e) => {
                // SAFETY: the call's new descriptor, which nothing else has.
                unsafe { libc::close(host) };
                return Err(e);
            }
        },
        None => None,
    };
    // Whatever made it decided whether it closes on exec.
    // SAFETY: queries the call's new descriptor.
    let cloexec = unsafe { libc::fcntl(host, libc::F_GETFD) } & libc::FD_CLOEXEC != 0;
    let file = HostFd::new(host, kind, guard);
    let guest = k
        .process
        .fds
        .lock()
        .unwrap()
        .install_file(file, cloexec, 0)?;
    Ok((guest as u64, x1))
}

/// Whether a `getrlimit`/`setrlimit` resource is `RLIMIT_NOFILE`, which each
/// process keeps in its descriptor table.
pub(crate) fn is_nofile(resource: i32) -> bool {
    resource & !RLIMIT_POSIX_FLAG == libc::RLIMIT_NOFILE
}

const RLIMIT_SIZE: usize = size_of::<libc::rlimit>();

/// `getrlimit(RLIMIT_NOFILE, rlp)`.
pub(crate) fn getrlimit(k: &mut Kernel, a: &Args) -> SysResult {
    let limit = k.process.fds.lock().unwrap().limit;
    let mut out = [0u8; RLIMIT_SIZE];
    out[..8].copy_from_slice(&limit.cur.to_le_bytes());
    out[8..].copy_from_slice(&limit.max.to_le_bytes());
    copy_out(k, a.x[1], &out)?;
    Ok((0, 0))
}

/// `getdtablesize()`: the descriptors the process may hold.
pub(crate) fn getdtablesize(k: &mut Kernel) -> SysResult {
    let limit = k.process.fds.lock().unwrap().limit;
    Ok((limit.descriptors() as u64, 0))
}

/// `setrlimit(RLIMIT_NOFILE, rlp)`.
pub(crate) fn setrlimit(k: &mut Kernel, a: &Args) -> SysResult {
    let bytes = copy_in(k, a.x[1], RLIMIT_SIZE)?;
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let new = NofileLimit {
        cur: word(0),
        max: word(8),
    };
    k.process.fds.lock().unwrap().limit.set(new)?;
    Ok((0, 0))
}

/// `poll(fds, nfds, timeout)`, on the host's descriptors.
fn poll(k: &mut Kernel, number: u32, a: &Args) -> SysResult {
    let count = usize::try_from(a.x[1]).map_err(|_| libc::EINVAL)?;
    let guest = copy_in(
        k,
        a.x[0],
        count.checked_mul(POLLFD_SIZE).ok_or(libc::EINVAL)?,
    )?;
    let mut host = guest.clone();
    let mut invalid = Vec::new();
    let mut files = Vec::new();
    {
        let fds = k.process.fds.lock().unwrap();
        for (i, p) in host.chunks_mut(POLLFD_SIZE).enumerate() {
            let fd = i32::from_le_bytes(p[..4].try_into().unwrap());
            // Negative descriptors are skipped by the host as by xnu.
            if fd < 0 {
                continue;
            }
            match fds.file(fd) {
                Ok(file) => {
                    p[..4].copy_from_slice(&file.raw().to_le_bytes());
                    files.push(file);
                }
                Err(_) => {
                    p[..4].copy_from_slice(&(-1i32).to_le_bytes());
                    invalid.push(i);
                }
            }
        }
    }
    let timeout = if invalid.is_empty() { a.x[2] } else { 0 };
    let args = [host.as_mut_ptr() as u64, a.x[1], timeout, 0, 0, 0, 0, 0];
    // SAFETY: a host array of `count` pollfds.
    let mut n = unsafe { crate::sync::host_syscall(number, &args) }?;
    let mut out = guest;
    let mut invalid = invalid.into_iter().peekable();
    for (i, (o, h)) in out
        .chunks_mut(POLLFD_SIZE)
        .zip(host.chunks(POLLFD_SIZE))
        .enumerate()
    {
        let revents = if invalid.next_if_eq(&i).is_some() {
            n += 1;
            POLLNVAL
        } else {
            i16::from_le_bytes([h[POLL_REVENTS], h[POLL_REVENTS + 1]])
        };
        o[POLL_REVENTS..].copy_from_slice(&revents.to_le_bytes());
    }
    copy_out(k, a.x[0], &out)?;
    Ok((n, 0))
}

/// `select(nfds, readfds, writefds, errorfds, timeout)`, on the host's
/// descriptors.
fn select(k: &mut Kernel, number: u32, a: &Args) -> SysResult {
    let nfds = usize::try_from(a.int(0)).map_err(|_| libc::EINVAL)?;
    if nfds > k.process.fds.lock().unwrap().limit.descriptors() {
        return Err(libc::EINVAL);
    }
    let words = nfds.div_ceil(NFDBITS);
    let mut guest_sets = [None, None, None];
    let mut wanted = Vec::new();
    for (i, set) in guest_sets.iter_mut().enumerate() {
        let at = a.x[1 + i];
        if at == 0 {
            continue;
        }
        let bytes = copy_in(k, at, words * 4)?;
        let bits: Vec<u32> = bytes
            .chunks(4)
            .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
            .collect();
        for fd in 0..nfds {
            if bits[fd / NFDBITS] & (1 << (fd % NFDBITS)) != 0 {
                wanted.push((i, fd as i32));
            }
        }
        *set = Some(bits);
    }
    let mut pairs = Vec::with_capacity(wanted.len());
    {
        let fds = k.process.fds.lock().unwrap();
        for (set, guest) in wanted {
            pairs.push((set, guest, fds.file(guest)?));
        }
    }
    let host_nfds = pairs
        .iter()
        .map(|(_, _, h)| h.raw() as usize + 1)
        .max()
        .unwrap_or(0);
    let host_words = host_nfds.div_ceil(NFDBITS).max(1);
    let mut host_sets: [Vec<u32>; 3] = std::array::from_fn(|_| vec![0; host_words]);
    for (set, _, file) in &pairs {
        let h = file.raw() as usize;
        host_sets[*set][h / NFDBITS] |= 1 << (h % NFDBITS);
    }
    let mut timeout = match a.x[4] {
        0 => None,
        at => Some(copy_in(k, at, size_of::<libc::timeval>())?),
    };
    let set_ptr = |i: usize, sets: &mut [Vec<u32>; 3]| {
        if guest_sets[i].is_some() {
            sets[i].as_mut_ptr() as u64
        } else {
            0
        }
    };
    let args = [
        host_nfds as u64,
        set_ptr(0, &mut host_sets),
        set_ptr(1, &mut host_sets),
        set_ptr(2, &mut host_sets),
        timeout.as_mut().map_or(0, |t| t.as_mut_ptr() as u64),
        0,
        0,
        0,
    ];
    // SAFETY: host bitmaps covering `host_nfds` and a host timeval.
    let n = unsafe { crate::sync::host_syscall(number, &args) }?;
    for (i, set) in guest_sets.iter_mut().enumerate() {
        let Some(bits) = set else { continue };
        bits.fill(0);
        for (_, guest, file) in pairs.iter().filter(|(s, _, _)| *s == i) {
            let (guest, h) = (*guest as usize, file.raw() as usize);
            if host_sets[i][h / NFDBITS] & (1 << (h % NFDBITS)) != 0 {
                bits[guest / NFDBITS] |= 1 << (guest % NFDBITS);
            }
        }
        let bytes: Vec<u8> = bits.iter().flat_map(|w| w.to_le_bytes()).collect();
        copy_out(k, a.x[1 + i], &bytes)?;
    }
    Ok((n, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_pipe() -> (RawFd, RawFd) {
        let mut fds = [0; 2];
        // SAFETY: valid out-array of two.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    /// A non-blocking duplicate of a pipe's read end, whose reads tell
    /// whether every descriptor for the write end is closed, whatever
    /// other tests reuse its number for.
    fn reader(r: RawFd) -> RawFd {
        // SAFETY: duplicates a live descriptor and sets its flags.
        unsafe {
            let probe = libc::dup(r);
            libc::fcntl(probe, libc::F_SETFL, libc::O_NONBLOCK);
            probe
        }
    }

    /// Whether the write end is closed now, or soon: a process another test
    /// spawned inherits these descriptors, and holds them until it exits.
    fn writer_closes(probe: RawFd) -> bool {
        const PATIENCE_MS: libc::c_int = 30_000;
        let mut poll = libc::pollfd {
            fd: probe,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live `pollfd`.
        unsafe { libc::poll(&mut poll, 1, PATIENCE_MS) };
        writer_closed(probe)
    }

    fn writer_closed(probe: RawFd) -> bool {
        let mut byte = 0u8;
        // SAFETY: reads at most one byte into a local.
        unsafe { libc::read(probe, (&raw mut byte).cast(), 1) == 0 }
    }

    #[test]
    fn installs_at_lowest_free_descriptor() {
        let (r, w) = host_pipe();
        let probe = reader(r);
        let mut t = FdTable::default();
        assert_eq!(t.install(r, Kind::Plain, None), Ok(0));
        assert_eq!(t.install(w, Kind::Plain, None), Ok(1));
        t.close(0).unwrap();
        let (r2, w2) = host_pipe();
        assert_eq!(t.install(r2, Kind::Plain, None), Ok(0));
        assert_eq!(t.host(0), Ok(r2));
        assert_eq!(t.host(7), Err(libc::EBADF));
        assert!(!writer_closed(probe));
        drop(t);
        assert!(writer_closes(probe));
        // SAFETY: closes descriptors this test owns.
        unsafe {
            libc::close(probe);
            libc::close(w2);
        }
    }

    #[test]
    fn the_guest_descriptor_limit_is_its_own_rlimit() {
        let (r, w) = host_pipe();
        let mut t = FdTable {
            limit: NofileLimit { cur: 1, max: 1 },
            ..FdTable::default()
        };
        assert_eq!(t.install(r, Kind::Plain, None), Ok(0));
        assert_eq!(t.install(w, Kind::Plain, None), Err(libc::EMFILE));
        assert_eq!(t.dup2(0, 1), Err(libc::EBADF));
        assert_eq!(t.fork().limit, t.limit);
    }

    #[test]
    fn setrlimit_nofile_keeps_xnus_rules() {
        let mut limit = NofileLimit {
            cur: 256,
            max: 1000,
        };
        assert_eq!(
            limit.set(NofileLimit {
                cur: 1001,
                max: 1000
            }),
            Err(libc::EINVAL)
        );
        // SAFETY: no arguments.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                limit.set(NofileLimit { cur: 1, max: 2000 }),
                Err(libc::EPERM)
            );
        }
        assert_eq!(limit.set(NofileLimit { cur: 500, max: 600 }), Ok(()));
        assert_eq!(limit, NofileLimit { cur: 500, max: 600 });
        // Any soft limit is stored; at most the system ceiling is enforced.
        let mut open = NofileLimit {
            cur: 0,
            max: u64::MAX,
        };
        open.set(NofileLimit {
            cur: u64::MAX,
            max: u64::MAX,
        })
        .unwrap();
        assert_eq!(
            open.descriptors() as u64,
            max_files_per_proc().min(usize::MAX as u64)
        );
    }

    #[test]
    fn events_name_the_registered_duplicate() {
        const KEVENT_SIZE: usize = 32;
        let (r, w) = host_pipe();
        let mut fds = FdTable::default();
        let original = fds.install(r, Kind::Plain, None).unwrap();
        fds.install(w, Kind::Plain, None).unwrap();
        let duplicate = fds.dup(original, 0, false).unwrap();
        let mut event = [0; KEVENT_SIZE];
        event[..8].copy_from_slice(&(duplicate as u64).to_le_bytes());
        event[KEV_FILTER..KEV_FILTER + 2].copy_from_slice(&EVFILT_READ.to_le_bytes());
        let files = fds.knotes_to_host(&mut event, KEVENT_SIZE).unwrap();
        assert_ne!(files[0].raw(), fds.host(original).unwrap());
        fds.knotes_to_guest(&mut event, KEVENT_SIZE);
        assert_eq!(ident(&event), duplicate as u64);
    }

    #[test]
    fn host_descriptor_closes_with_its_last_entry() {
        let (r, w) = host_pipe();
        let probe = reader(r);
        let mut t = FdTable::default();
        t.install(r, Kind::Plain, None).unwrap();
        t.install(w, Kind::Plain, None).unwrap();
        let mut child = t.fork();
        assert_eq!(t.dup2(1, 5), Ok(5));
        t.close(1).unwrap();
        child.close(1).unwrap();
        assert!(!writer_closed(probe), "entry 5 still names it");
        t.close(5).unwrap();
        assert!(writer_closes(probe));
        // SAFETY: closes a descriptor this test owns.
        unsafe { libc::close(probe) };
    }

    #[test]
    fn fork_drops_kqueues_and_exec_drops_cloexec() {
        // SAFETY: returns a new descriptor.
        let kq = unsafe { libc::kqueue() };
        let (r, w) = host_pipe();
        let mut t = FdTable::default();
        t.install(kq, Kind::Kqueue, None).unwrap();
        t.install(r, Kind::Plain, None).unwrap();
        t.install(w, Kind::Plain, None).unwrap();
        t.set_cloexec(2, true).unwrap();
        let mut child = t.fork();
        assert!(!child.is_open(0) && child.is_open(1) && child.is_open(2));
        child.close_on_exec();
        assert!(child.is_open(1) && !child.is_open(2));
        assert_eq!(t.dup(1, 0, false), Ok(3));
    }

    #[test]
    fn translate_passes_at_fdcwd_through() {
        let t = FdTable::default();
        assert!(matches!(t.translate(AT_FDCWD), Ok(None)));
        assert!(matches!(t.translate(NO_FD), Ok(None)));
        assert!(matches!(t.translate(3), Err(libc::EBADF)));
    }
}
