//! `fcntl` record locks, which belong to a process. The host sees one process, the
//! companion, whose locks never conflict with each other, so who holds what among
//! the guest processes is kept here. The companion holds the union of their locks
//! on the host, for host processes to see.
//!
//! FIXME (ACCURACY): the host drops every lock the companion has on a file when the
//! companion closes any descriptor for it. One closed through a guest's table takes
//! them again at once, but a host process can get in between; one the companion
//! opened for itself loses them.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use libc::{F_RDLCK, F_UNLCK, F_WRLCK};

use crate::fd::HostFd;
use crate::kernel::Kernel;
use crate::syscall::{SysResult, copy_in, copy_out};

/// How often a waiter looks again: no one says when a host process lets go, or that
/// a signal came.
const RETRY_PERIOD: Duration = Duration::from_millis(10);

/// A lock to the end of the file, however far that moves.
const TO_END: i64 = i64::MAX;

/// The identity locks are held under: one per descriptor table, as a guest process
/// has one for life. A copy of a table is the same process's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Owner(u64);

impl Default for Owner {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Owner(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// A file's device and inode.
type FileId = (i32, u64);

/// The bytes from the first to just before the second, or [`TO_END`].
type Range = (i64, i64);

#[derive(Clone)]
struct Record {
    owner: Owner,
    pid: i32,
    id: FileId,
    range: Range,
    exclusive: bool,
    /// A descriptor the host let this lock be taken through.
    file: Arc<HostFd>,
}

struct Table {
    records: Vec<Record>,
    /// Who waits for whom, to refuse a wait that would never end.
    waits: Vec<(Owner, Owner)>,
}

static TABLE: Mutex<Table> = Mutex::new(Table {
    records: Vec::new(),
    waits: Vec::new(),
});
/// Signalled when a guest process lets go of a lock.
static RELEASED: Condvar = Condvar::new();

fn table() -> MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

fn overlap(a: Range, b: Range) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// `from` without `hole`.
fn without(from: Range, hole: Range) -> impl Iterator<Item = Range> {
    [(from.0, from.1.min(hole.0)), (from.0.max(hole.1), from.1)]
        .into_iter()
        .filter(|(start, end)| start < end)
}

impl Table {
    /// The first lock of another process that stands in the way of a new one.
    fn conflict(&self, owner: Owner, id: FileId, range: Range, kind: i16) -> Option<&Record> {
        self.records
            .iter()
            .filter(|r| r.id == id && r.owner != owner && overlap(r.range, range))
            .filter(|r| match kind {
                F_WRLCK => true,
                F_RDLCK => r.exclusive,
                _ => false,
            })
            .min_by_key(|r| r.range.0)
    }

    /// Take `range` of the file out of what `owner` holds.
    fn clear(&mut self, owner: Owner, id: FileId, range: Range) {
        let mut kept = Vec::with_capacity(self.records.len());
        for r in self.records.drain(..) {
            if r.owner == owner && r.id == id && overlap(r.range, range) {
                kept.extend(without(r.range, range).map(|range| Record { range, ..r.clone() }));
            } else {
                kept.push(r);
            }
        }
        self.records = kept;
    }

    /// The parts of `range` no process but `owner` holds a lock on.
    fn unshared(&self, owner: Owner, id: FileId, range: Range) -> Vec<Range> {
        let mut parts = vec![range];
        for r in &self.records {
            if r.id == id && r.owner != owner {
                parts = parts
                    .into_iter()
                    .flat_map(|part| without(part, r.range))
                    .collect();
            }
        }
        parts
    }

    /// Whether `owner` waits, through any number of others, for `target`.
    fn waits_for(&self, owner: Owner, target: Owner) -> bool {
        let mut seen = vec![owner];
        let mut next = 0;
        while let Some(&at) = seen.get(next) {
            next += 1;
            for &(waiter, holder) in &self.waits {
                if waiter == at && !seen.contains(&holder) {
                    if holder == target {
                        return true;
                    }
                    seen.push(holder);
                }
            }
        }
        false
    }

    /// Lock or unlock `range`, on the host and then here: no guest process's lock may
    /// stand in the way.
    fn apply(&mut self, owner: Owner, pid: i32, id: FileId, want: &Want) -> Result<(), i32> {
        if want.kind == F_UNLCK {
            let parts = self.unshared(owner, id, want.range);
            for part in parts {
                host_lock(&want.file, part, want.kind)?;
            }
            self.clear(owner, id, want.range);
            RELEASED.notify_all();
            return Ok(());
        }
        host_lock(&want.file, want.range, want.kind)?;
        self.clear(owner, id, want.range);
        let exclusive = want.kind == F_WRLCK;
        self.records.push(Record {
            owner,
            pid,
            id,
            range: want.range,
            exclusive,
            file: want.file.clone(),
        });
        if !exclusive {
            // It may have been exclusive before.
            RELEASED.notify_all();
        }
        Ok(())
    }
}

/// A lock asked for.
struct Want {
    file: Arc<HostFd>,
    range: Range,
    kind: i16,
}

fn host_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// `range` as `struct flock` gives it, from the start of the file.
fn flock_of(range: Range, kind: i16, pid: i32) -> libc::flock {
    libc::flock {
        l_start: range.0,
        l_len: if range.1 == TO_END {
            0
        } else {
            range.1 - range.0
        },
        l_pid: pid,
        l_type: kind,
        l_whence: libc::SEEK_SET as i16,
    }
}

/// Make the companion hold `range` of the file as `kind` says, without waiting.
fn host_lock(file: &HostFd, range: Range, kind: i16) -> Result<(), i32> {
    let lock = flock_of(range, kind, 0);
    // SAFETY: a live `struct flock`.
    match unsafe { libc::fcntl(file.raw(), libc::F_SETLK, &lock) } {
        -1 => Err(host_errno()),
        _ => Ok(()),
    }
}

fn status(file: &HostFd) -> Result<libc::stat, i32> {
    // SAFETY: an all-zero `stat` is valid, and is the out-structure.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        match libc::fstat(file.raw(), &mut st) {
            -1 => Err(host_errno()),
            _ => Ok(st),
        }
    }
}

/// The bytes `lock` names, as xnu's `lf_advlock` works them out.
fn range_of(lock: &libc::flock, base: i64) -> Result<Range, i32> {
    let start = base.checked_add(lock.l_start).ok_or(libc::EOVERFLOW)?;
    let (start, end) = match lock.l_len {
        0 => (start, TO_END),
        len if len > 0 => (start, start.checked_add(len).ok_or(libc::EOVERFLOW)?),
        len => (start.checked_add(len).ok_or(libc::EINVAL)?, start),
    };
    if start < 0 {
        return Err(libc::EINVAL);
    }
    Ok((start, end))
}

/// `fcntl(fd, cmd, struct flock *)` for `F_GETLK`, `F_SETLK` and `F_SETLKW`, on the
/// file `fd` names in the table of `owner`.
pub(crate) fn fcntl(
    k: &mut Kernel,
    owner: Owner,
    file: Arc<HostFd>,
    cmd: i32,
    at: u64,
) -> SysResult {
    let bytes = copy_in(k, at, size_of::<libc::flock>())?;
    // SAFETY: `bytes` is as long as the plain structure read from it.
    let mut lock: libc::flock = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast()) };
    let st = status(&file)?;
    let base = match i32::from(lock.l_whence) {
        libc::SEEK_SET => 0,
        // SAFETY: no pointer arguments.
        libc::SEEK_CUR => match unsafe { libc::lseek(file.raw(), 0, libc::SEEK_CUR) } {
            -1 => return Err(host_errno()),
            at => at,
        },
        libc::SEEK_END => st.st_size,
        _ => return Err(libc::EINVAL),
    };
    let want = Want {
        range: range_of(&lock, base)?,
        kind: lock.l_type,
        file,
    };
    let id = (st.st_dev, st.st_ino);
    if cmd == libc::F_GETLK {
        let conflict = table()
            .conflict(owner, id, want.range, want.kind)
            .map(|r| flock_of(r.range, if r.exclusive { F_WRLCK } else { F_RDLCK }, r.pid));
        match conflict {
            Some(found) => lock = found,
            // The companion's own locks are none to the host: it tells of others'.
            // SAFETY: a live `struct flock`.
            None => {
                if unsafe { libc::fcntl(want.file.raw(), cmd, &mut lock) } == -1 {
                    return Err(host_errno());
                }
            }
        }
        // SAFETY: a plain structure without padding, read as its bytes.
        let bytes = unsafe {
            core::slice::from_raw_parts((&raw const lock).cast::<u8>(), size_of::<libc::flock>())
        };
        copy_out(k, at, bytes)?;
        return Ok((0, 0));
    }
    let pid = k.process.pid;
    match set(owner, pid, id, &want) {
        Err(libc::EAGAIN) if cmd == libc::F_SETLKW => {}
        result => return result.map(|()| (0, 0)),
    }
    // Waits for the lock: the workqueue may need another thread meanwhile.
    let control = k.control.clone();
    crate::workq::blocking(k, |_| {
        wait(owner, pid, id, &want, || {
            control.has_signal() || control.is_ending()
        })
    })
    .map(|()| (0, 0))
}

/// Lock or unlock at once, or fail with `EAGAIN`.
fn set(owner: Owner, pid: i32, id: FileId, want: &Want) -> Result<(), i32> {
    let mut table = table();
    if table.conflict(owner, id, want.range, want.kind).is_some() {
        return Err(libc::EAGAIN);
    }
    table.apply(owner, pid, id, want)
}

/// Lock once no one's lock stands in the way, or until `interrupted`.
fn wait(
    owner: Owner,
    pid: i32,
    id: FileId,
    want: &Want,
    interrupted: impl Fn() -> bool,
) -> Result<(), i32> {
    let mut table = table();
    loop {
        let holder = table
            .conflict(owner, id, want.range, want.kind)
            .map(|r| r.owner);
        if holder.is_none() {
            match table.apply(owner, pid, id, want) {
                // A host process has it.
                Err(libc::EAGAIN) => {}
                result => return result,
            }
        }
        if interrupted() {
            return Err(libc::EINTR);
        }
        if let Some(holder) = holder {
            if table.waits_for(holder, owner) {
                return Err(libc::EDEADLK);
            }
            table.waits.push((owner, holder));
        }
        table = RELEASED
            .wait_timeout(table, RETRY_PERIOD)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        if let Some(holder) = holder
            && let Some(at) = table.waits.iter().position(|&w| w == (owner, holder))
        {
            table.waits.swap_remove(at);
        }
    }
}

/// A descriptor of `owner` for `file` closed, which gives up all its locks on the file.
pub fn closed(owner: Owner, file: Arc<HostFd>) {
    let mut table = table();
    if table.records.is_empty() {
        return;
    }
    let Ok(st) = status(&file) else { return };
    let id = (st.st_dev, st.st_ino);
    if !table.records.iter().any(|r| r.id == id) {
        return;
    }
    let held: Vec<Range> = table
        .records
        .iter()
        .filter(|r| r.owner == owner && r.id == id)
        .map(|r| r.range)
        .collect();
    for range in held {
        for part in table.unshared(owner, id, range) {
            let _ = host_lock(&file, part, F_UNLCK);
        }
    }
    table.clear(owner, id, (0, TO_END));
    // Where this is its last use, the host drops the other processes' locks with it.
    drop(file);
    for r in table.records.iter().filter(|r| r.id == id) {
        let kind = if r.exclusive { F_WRLCK } else { F_RDLCK };
        if let Err(e) = host_lock(&r.file, r.range, kind) {
            eprintln!(
                "[hv] pid {}: a host process took its file lock: errno {e}",
                r.pid
            );
        }
    }
    RELEASED.notify_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fd::{FdTable, Kind};
    use std::os::fd::IntoRawFd;

    const READ: i16 = F_RDLCK;
    const WRITE: i16 = F_WRLCK;
    const UNLOCK: i16 = F_UNLCK;

    /// A process with a lock file open, which the test's end deletes.
    struct Guest {
        fds: FdTable,
        pid: i32,
    }

    struct TempFile(std::path::PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temp(name: &str) -> TempFile {
        let path = std::env::temp_dir().join(format!("rosemary-{name}-{}", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        TempFile(path)
    }

    impl Guest {
        fn new(file: &TempFile, pid: i32) -> Self {
            let mut guest = Guest {
                fds: FdTable::default(),
                pid,
            };
            guest.open(file);
            guest
        }

        fn open(&mut self, file: &TempFile) -> i32 {
            let file = std::fs::File::options()
                .read(true)
                .write(true)
                .open(&file.0)
                .unwrap();
            self.fds
                .install(file.into_raw_fd(), Kind::Plain, None)
                .unwrap()
        }

        fn want(&self, range: Range, kind: i16) -> (FileId, Want) {
            let file = self.fds.file(0).unwrap();
            let st = status(&file).unwrap();
            ((st.st_dev, st.st_ino), Want { file, range, kind })
        }

        fn set(&self, range: Range, kind: i16) -> Result<(), i32> {
            let (id, want) = self.want(range, kind);
            set(self.fds.lock_owner(), self.pid, id, &want)
        }

        fn wait(&self, range: Range, kind: i16) -> Result<(), i32> {
            let (id, want) = self.want(range, kind);
            wait(self.fds.lock_owner(), self.pid, id, &want, || false)
        }
    }

    /// Whether a host process other than this one could take `range` exclusively.
    fn host_can_lock(file: &TempFile, range: Range) -> bool {
        let script = "import fcntl,sys\n\
            f=open(sys.argv[1],'r+')\n\
            try: fcntl.lockf(f,fcntl.LOCK_EX|fcntl.LOCK_NB,int(sys.argv[3]),int(sys.argv[2]))\n\
            except OSError: sys.exit(9)";
        let status = std::process::Command::new("/usr/bin/python3")
            .args(["-c", script])
            .arg(&file.0)
            .args([range.0.to_string(), (range.1 - range.0).to_string()])
            .status()
            .unwrap();
        match status.code() {
            Some(0) => true,
            Some(9) => false,
            other => panic!("python3 ended with {other:?}"),
        }
    }

    #[test]
    fn processes_exclude_each_other_byte_by_byte() {
        let file = temp("locks-exclude");
        let (a, b) = (Guest::new(&file, 1), Guest::new(&file, 2));
        a.set((0, 10), WRITE).unwrap();
        assert_eq!(b.set((9, 12), READ), Err(libc::EAGAIN));
        b.set((10, 12), WRITE).unwrap();
        // Unlocking the middle leaves both ends.
        a.set((3, 6), UNLOCK).unwrap();
        b.set((3, 6), WRITE).unwrap();
        assert_eq!(b.set((2, 3), READ), Err(libc::EAGAIN));
        assert_eq!(b.set((6, 7), READ), Err(libc::EAGAIN));
        // Shared locks share, until one wants more.
        a.set((0, 3), READ).unwrap();
        b.set((0, 3), READ).unwrap();
        assert_eq!(a.set((0, 3), WRITE), Err(libc::EAGAIN));
    }

    #[test]
    fn closing_any_descriptor_for_a_file_drops_only_that_process_s_locks() {
        let file = temp("locks-close");
        let (mut a, mut b) = (Guest::new(&file, 1), Guest::new(&file, 2));
        a.set((0, 1), WRITE).unwrap();
        b.set((5, 6), WRITE).unwrap();
        let second = a.open(&file);
        a.fds.close(second).unwrap();
        b.set((0, 1), WRITE).unwrap();
        // A child's table, which holds no locks, closing the parent's descriptors.
        let mut child = b.fds.fork();
        child.clear();
        assert_eq!(a.set((5, 6), READ), Err(libc::EAGAIN));
        b.fds.clear();
        a.set((0, TO_END), WRITE).unwrap();
    }

    #[test]
    fn a_host_process_sees_the_locks_left() {
        let file = temp("locks-host");
        let (mut a, b) = (Guest::new(&file, 1), Guest::new(&file, 2));
        a.set((0, 4), READ).unwrap();
        b.set((2, 6), READ).unwrap();
        a.set((0, 4), UNLOCK).unwrap();
        assert!(host_can_lock(&file, (0, 2)));
        assert!(!host_can_lock(&file, (2, 6)));
        // The host drops the companion's locks here, and they are taken again.
        a.fds.close(0).unwrap();
        assert!(!host_can_lock(&file, (2, 6)));
    }

    #[test]
    fn a_waiter_gets_the_lock_once_it_is_released() {
        let file = temp("locks-wait");
        let (a, b) = (Guest::new(&file, 1), Guest::new(&file, 2));
        a.set((0, 1), WRITE).unwrap();
        std::thread::scope(|s| {
            let waiter = s.spawn(|| b.wait((0, 1), WRITE));
            std::thread::sleep(RETRY_PERIOD * 3);
            assert!(!waiter.is_finished());
            a.set((0, 1), UNLOCK).unwrap();
            assert_eq!(waiter.join().unwrap(), Ok(()));
        });
        assert_eq!(a.set((0, 1), READ), Err(libc::EAGAIN));
    }

    #[test]
    fn refuses_a_wait_that_would_never_end() {
        let file = temp("locks-deadlock");
        let (a, b) = (Guest::new(&file, 1), Guest::new(&file, 2));
        a.set((0, 1), WRITE).unwrap();
        b.set((1, 2), WRITE).unwrap();
        std::thread::scope(|s| {
            let first = s.spawn(|| {
                let result = a.wait((1, 2), WRITE);
                a.set((0, 2), UNLOCK).unwrap();
                result
            });
            let second = b.wait((0, 1), WRITE);
            b.set((0, 2), UNLOCK).unwrap();
            let results = [first.join().unwrap(), second];
            assert!(results.contains(&Err(libc::EDEADLK)), "{results:?}");
            assert!(results.contains(&Ok(())), "{results:?}");
        });
    }

    #[test]
    fn reads_ranges_as_xnu_does() {
        let lock = |l_start, l_len| libc::flock {
            l_start,
            l_len,
            ..flock_of((0, TO_END), READ, 0)
        };
        assert_eq!(range_of(&lock(5, 0), 10), Ok((15, TO_END)));
        assert_eq!(range_of(&lock(5, 2), 0), Ok((5, 7)));
        assert_eq!(range_of(&lock(5, -5), 0), Ok((0, 5)));
        assert_eq!(range_of(&lock(5, -6), 0), Err(libc::EINVAL));
        assert_eq!(range_of(&lock(i64::MAX, 2), 0), Err(libc::EOVERFLOW));
    }
}
