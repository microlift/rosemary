//! The locks of `fcntl` and `flock`, which bind only those that ask for them.
//!
//! Windows' own keep every other handle from the bytes they cover, so these cover
//! bytes no file has. It also releases only exactly what was locked, and has no way to
//! make a shared lock exclusive, so what an open file holds is noted here and is
//! released and taken again in the pieces a change leaves.
//!
//! FIXME (ACCURACY): Windows holds a lock by handle, so one process's locks on a file
//! conflict through two descriptors and closing one leaves the other's. Between a
//! release and what is taken in its place another process may take the bytes, which
//! ends in `ENOLCK`. Offsets past `LAST - AWAY` are one byte.

use std::ops::Range;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_LOCK_VIOLATION, GetLastError, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
};

use super::errno::{Res, check, last};
use super::file::overlapped;
use super::lock::Mutex;
use super::*;

/// Where the first byte's lock is.
const AWAY: u64 = 1 << 62;
/// The end of what may be locked; Windows takes offsets as signed.
const LAST: u64 = i64::MAX as u64;

/// What `flock` locks, which Linux keeps apart from `fcntl`'s.
const WHOLE: Range<u64> = AWAY - 1..AWAY;

/// What stands for the bytes `range` of a file.
pub(crate) fn away(range: Range<u64>) -> Res<Range<u64>> {
    let place = |at: u64| AWAY + at.min(LAST - AWAY);
    let range = place(range.start)..place(range.end);
    match range.is_empty() {
        true => Err(EOVERFLOW),
        false => Ok(range),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Shared,
    Exclusive,
}

#[derive(Clone, PartialEq, Eq)]
struct Lock {
    range: Range<u64>,
    kind: Kind,
}

impl Lock {
    fn overlaps(&self, range: &Range<u64>) -> bool {
        self.range.start < range.end && range.start < self.range.end
    }

    /// The part of this within `range`.
    fn within(&self, range: &Range<u64>) -> Lock {
        Lock {
            range: self.range.start.max(range.start)..self.range.end.min(range.end),
            kind: self.kind,
        }
    }

    /// The parts of this outside `range`.
    fn outside(&self, range: &Range<u64>) -> impl Iterator<Item = Lock> + use<> {
        let kind = self.kind;
        [
            self.range.start..self.range.end.min(range.start),
            self.range.start.max(range.end)..self.range.end,
        ]
        .into_iter()
        .filter(|range| !range.is_empty())
        .map(move |range| Lock { range, kind })
    }

    fn len(&self) -> (u32, u32) {
        let len = self.range.end - self.range.start;
        (len as u32, (len >> 32) as u32)
    }
}

/// What one open file has locked, exactly as Windows was asked for it.
struct Held {
    handle: HANDLE,
    locks: Vec<Lock>,
}

impl Held {
    /// Takes `lock`, or fails with `EAGAIN` if another's is in the way.
    fn take(&mut self, lock: Lock) -> Res<()> {
        let exclusive = match lock.kind {
            Kind::Shared => 0,
            Kind::Exclusive => LOCKFILE_EXCLUSIVE_LOCK,
        };
        let (low, high) = lock.len();
        let mut position = overlapped(lock.range.start);
        // SAFETY: an offset that outlives the call, which does not wait.
        unsafe {
            let flags = exclusive | LOCKFILE_FAIL_IMMEDIATELY;
            if LockFileEx(self.handle, flags, 0, low, high, &mut position) == 0 {
                return Err(match GetLastError() {
                    ERROR_LOCK_VIOLATION | ERROR_IO_PENDING => EAGAIN,
                    _ => last(),
                });
            }
        }
        self.locks.push(lock);
        Ok(())
    }

    /// Takes back what was held a moment ago.
    fn retake(&mut self, lock: Lock) -> Res<()> {
        self.take(lock).map_err(|_| ENOLCK)
    }

    fn release(&mut self, lock: &Lock) -> Res<()> {
        let (low, high) = lock.len();
        let mut position = overlapped(lock.range.start);
        // SAFETY: as in `take`.
        check(unsafe { UnlockFileEx(self.handle, 0, low, high, &mut position) })?;
        // The first, as Windows releases an exclusive lock before a shared one over it.
        if let Some(at) = self.locks.iter().position(|held| held == lock) {
            self.locks.remove(at);
        }
        Ok(())
    }

    /// Makes `want` `flock`'s lock on the whole file. That is the open file's, which may
    /// have been locked by way of another handle or object than this one, so what is
    /// noted here does not say all. As on Linux the old lock goes before a new is taken.
    fn set_whole(&mut self, want: Option<Kind>) -> Res<()> {
        let noted = self.overlapping(&WHOLE).pop();
        if want.is_some() && noted.map(|lock| lock.kind) == want {
            return Ok(());
        }
        let mut position = overlapped(WHOLE.start);
        // SAFETY: as in `take`. It fails once there is nothing left to release.
        while unsafe { UnlockFileEx(self.handle, 0, 1, 0, &mut position) } != 0 {}
        self.locks.retain(|lock| lock.range != WHOLE);
        want.map_or(Ok(()), |kind| self.take(Lock { range: WHOLE, kind }))
    }

    fn overlapping(&self, range: &Range<u64>) -> Vec<Lock> {
        let over = self.locks.iter().filter(|lock| lock.overlaps(range));
        over.cloned().collect()
    }

    /// Makes `want` what is held of `range`.
    fn set(&mut self, range: Range<u64>, want: Option<Kind>) -> Res<()> {
        let old = self.overlapping(&range);
        if let Some(kind) = want
            && old.iter().any(|lock| {
                lock.kind == kind && lock.range.start <= range.start && range.end <= lock.range.end
            })
        {
            return Ok(());
        }
        let new = want.map(|kind| Lock {
            range: range.clone(),
            kind,
        });
        let rest = old.iter().flat_map(|lock| lock.outside(&range));
        // A shared lock may be taken over one's own, and so before that is released.
        let (early, late): (Vec<_>, Vec<_>) = new
            .into_iter()
            .chain(rest)
            .partition(|lock| lock.kind == Kind::Shared);
        for lock in early {
            self.take(lock)?;
        }
        for lock in &old {
            self.release(lock)?;
        }
        // What was held goes first, and what is new last.
        for lock in late.into_iter().rev() {
            if !(want == Some(Kind::Exclusive) && lock.range == range) {
                self.retake(lock)?;
            } else if let Err(errno) = self.take(lock) {
                for lock in &old {
                    self.retake(lock.within(&range))?;
                }
                return Err(errno);
            }
        }
        Ok(())
    }

    /// Whether another's lock would keep this from having `kind` of `range`.
    fn is_refused(&mut self, range: Range<u64>, kind: Kind) -> Res<bool> {
        let mut old = self.overlapping(&range);
        old.sort_by_key(|lock| lock.range.start);
        let mut from = range.start;
        let mut gaps = Vec::new();
        for lock in &old {
            gaps.push(from..lock.range.start.max(from));
            from = from.max(lock.range.end);
        }
        gaps.push(from..range.end.max(from));
        for range in gaps.into_iter().filter(|range| !range.is_empty()) {
            if self.is_refused_free(Lock { range, kind })? {
                return Ok(true);
            }
        }
        // Another may share what this shares.
        for lock in old.iter().filter(|lock| lock.kind == Kind::Shared) {
            if kind == Kind::Exclusive {
                self.release(lock)?;
                let part = lock.within(&range).range;
                let refused = self.is_refused_free(Lock { range: part, kind });
                self.retake(lock.clone())?;
                if refused? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// [`Self::is_refused`] of a range none of which is held.
    fn is_refused_free(&mut self, lock: Lock) -> Res<bool> {
        match self.take(lock.clone()) {
            Ok(()) => self.release(&lock).map(|()| false),
            Err(EAGAIN) => Ok(true),
            Err(errno) => Err(errno),
        }
    }
}

pub(crate) struct Locks(Mutex<Held>);

impl Locks {
    pub fn new(handle: HANDLE) -> Self {
        Locks(Mutex::new(Held {
            handle,
            locks: Vec::new(),
        }))
    }

    /// Makes `want` what is held of `range`, or fails with `EAGAIN`.
    pub fn set(&self, range: Range<u64>, want: Option<Kind>) -> Res<()> {
        self.0.lock().set(range, want)
    }

    /// `flock`: makes `want` what is held of the whole file, or fails with `EAGAIN`.
    pub fn set_whole(&self, want: Option<Kind>) -> Res<()> {
        self.0.lock().set_whole(want)
    }

    /// Calls `set` until nobody else's lock is in the way.
    ///
    /// Asks again and again, as Windows' own wait would keep every other thread from
    /// the file meanwhile, the one that is to unlock it included, and ends for no signal.
    pub fn wait(&self, set: impl Fn(&Self) -> Res<()>) -> Res<()> {
        const FIRST: Duration = Duration::from_millis(1);
        const LONGEST: Duration = Duration::from_millis(20);
        let mut pause = FIRST;
        loop {
            match set(self) {
                Err(EAGAIN) => {}
                result => return result,
            }
            super::poll::wait(&[], Some(Instant::now() + pause), true)?;
            pause = (pause * 2).min(LONGEST);
        }
    }

    pub fn is_refused(&self, range: Range<u64>, kind: Kind) -> Res<bool> {
        self.0.lock().is_refused(range, kind)
    }
}
