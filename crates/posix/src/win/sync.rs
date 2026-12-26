//! Waiting on a word of memory, as `futex` does, and the locks built from it.
//!
//! A waiter queues under the word's address and parks on a word of its own thread's.
//! That tells a waker how many it woke, and lets a signal end the wait.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Threading::{WaitOnAddress, WakeByAddressSingle};

use super::errno::{Res, status};
use super::lock::{Deferred, Mutex};
use super::signal::Delivered;
use super::*;

/// Where one thread sleeps until something unparks it.
#[derive(Default)]
pub(crate) struct Parker(AtomicU32);

impl Parker {
    const EMPTY: u32 = 0;
    const TOKEN: u32 = 1;

    /// Sleeps until unparked, or for `time`, or for no reason at all.
    fn park(&self, time: Option<Duration>) {
        let empty = Self::EMPTY;
        // SAFETY: a word that lives through the wait, compared with another.
        unsafe {
            WaitOnAddress(
                self.0.as_ptr().cast(),
                (&raw const empty).cast(),
                size_of::<u32>(),
                super::poll::milliseconds(time),
            )
        };
        // A swap, to see whatever the thread that left the token did first.
        self.0.swap(Self::EMPTY, Ordering::AcqRel);
    }

    pub fn unpark(&self) {
        self.0.store(Self::TOKEN, Ordering::Release);
        // SAFETY: only an address.
        unsafe { WakeByAddressSingle(self.0.as_ptr().cast()) };
    }
}

struct Waiter {
    woken: AtomicBool,
    thread: Arc<super::thread::Thread>,
}

type Queues = HashMap<usize, VecDeque<Arc<Waiter>>>;

const SHARDS: usize = 64;

static WAITING: [Mutex<Option<Queues>>; SHARDS] = [const { Mutex::new(None) }; SHARDS];

fn with_queues<R>(address: usize, f: impl FnOnce(&mut Queues) -> R) -> R {
    // Neighbouring words are often one object's, waited on together.
    let shard = &WAITING[(address >> 2 ^ address >> 8) % SHARDS];
    f(shard.lock().get_or_insert_default())
}

/// How often a wait on memory shared with another process looks at it, since only a
/// waker in this one can end the wait.
const SHARED_INTERVAL: Duration = Duration::from_millis(1);

/// Sleeps while `word` holds `expected`, until woken (`Ok`), until `time` has passed
/// (`ETIMEDOUT`), or until a signal's handler runs here (`EINTR`). A word that already
/// holds something else is `EAGAIN`.
pub fn futex_wait(
    word: &AtomicU32,
    expected: u32,
    time: Option<Duration>,
    shared: bool,
) -> Result<(), c_int> {
    let address = word.as_ptr() as usize;
    let waiter = Arc::new(Waiter {
        woken: AtomicBool::new(false),
        thread: super::thread::current(),
    });
    // Signals are looked for here, so that one whose handler runs is never missed.
    let _deferred = Deferred::new();
    let queued = with_queues(address, |queues| {
        // Under the lock a waker takes, so that a change it announces is either seen
        // here or finds this waiter.
        if word.load(Ordering::SeqCst) != expected {
            return false;
        }
        queues
            .entry(address)
            .or_default()
            .push_back(Arc::clone(&waiter));
        true
    });
    if !queued {
        return Err(EAGAIN);
    }
    let deadline = time.and_then(|time| Instant::now().checked_add(time));
    // Whether the waiter was still queued: if not, someone has woken it.
    let leave = || {
        with_queues(address, |queues| {
            let Some(queue) = queues.get_mut(&address) else {
                return false;
            };
            let at = queue.iter().position(|w| Arc::ptr_eq(w, &waiter));
            at.map(|at| queue.remove(at));
            if queue.is_empty() {
                queues.remove(&address);
            }
            at.is_some()
        })
    };
    loop {
        if waiter.woken.load(Ordering::Acquire) {
            return Ok(());
        }
        if super::signal::pending_here() && leave() {
            return match super::signal::deliver_pending() {
                // As if woken for nothing, which every caller has to expect.
                Delivered::Restarts if time.is_none() => Ok(()),
                _ => Err(EINTR),
            };
        }
        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if left == Some(Duration::ZERO) && leave() {
            return Err(ETIMEDOUT);
        }
        if shared && word.load(Ordering::SeqCst) != expected && leave() {
            return Ok(());
        }
        waiter.thread.parker.park(match shared {
            true => Some(left.map_or(SHARED_INTERVAL, |left| left.min(SHARED_INTERVAL))),
            false => left,
        });
    }
}

/// Wakes up to `count` threads of this process waiting on `word`, and says how many.
pub fn futex_wake(word: *const AtomicU32, count: usize) -> usize {
    let address = word as usize;
    let woken: Vec<Arc<Waiter>> = with_queues(address, |queues| {
        let Some(queue) = queues.get_mut(&address) else {
            return Vec::new();
        };
        let woken: Vec<_> = queue.drain(..count.min(queue.len())).collect();
        if queue.is_empty() {
            queues.remove(&address);
        }
        for waiter in &woken {
            waiter.woken.store(true, Ordering::Release);
        }
        woken
    });
    for waiter in &woken {
        waiter.thread.parker.unpark();
    }
    woken.len()
}

/// Waits out `EINTR`, which none of the locks below report.
fn wait_through(
    word: &AtomicU32,
    expected: u32,
    deadline: Option<Instant>,
    shared: bool,
) -> Res<()> {
    let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    match futex_wait(word, expected, left, shared) {
        Err(ETIMEDOUT) => Err(ETIMEDOUT),
        _ => Ok(()),
    }
}

/// The moment a `CLOCK_REALTIME` deadline names.
unsafe fn deadline_of(at: *const timespec) -> Res<Instant> {
    // SAFETY: the caller's object.
    let at = super::time::duration(unsafe { at.as_ref() }.ok_or(EINVAL)?)?;
    let now = super::time::duration(&super::time::realtime())?;
    Ok(Instant::now() + at.saturating_sub(now))
}

const FREE: u32 = 0;
const HELD: u32 = 1;
const CONTENDED: u32 = 2;

/// All zero is an unlocked `PTHREAD_MUTEX_NORMAL`.
#[repr(C, align(8))]
#[derive(Debug)]
pub struct pthread_mutex_t {
    state: AtomicU32,
    /// The holder, for the kinds that ask.
    owner: AtomicU32,
    depth: u32,
    kind: c_int,
    shared: c_int,
    __size: [u32; 5],
}

pub const PTHREAD_MUTEX_INITIALIZER: pthread_mutex_t = pthread_mutex_t {
    state: AtomicU32::new(FREE),
    owner: AtomicU32::new(0),
    depth: 0,
    kind: PTHREAD_MUTEX_NORMAL,
    shared: 0,
    __size: [0; 5],
};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pthread_mutexattr_t {
    kind: c_int,
    shared: c_int,
}

pub unsafe extern "C" fn pthread_mutexattr_init(attr: *mut pthread_mutexattr_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe {
        attr.write(pthread_mutexattr_t {
            kind: PTHREAD_MUTEX_NORMAL,
            shared: PTHREAD_PROCESS_PRIVATE,
        })
    };
    0
}

pub unsafe extern "C" fn pthread_mutexattr_destroy(_: *mut pthread_mutexattr_t) -> c_int {
    0
}

pub unsafe extern "C" fn pthread_mutexattr_settype(
    attr: *mut pthread_mutexattr_t,
    kind: c_int,
) -> c_int {
    match kind {
        PTHREAD_MUTEX_NORMAL | PTHREAD_MUTEX_RECURSIVE | PTHREAD_MUTEX_ERRORCHECK => {
            // SAFETY: the caller's object.
            unsafe { (*attr).kind = kind };
            0
        }
        _ => EINVAL,
    }
}

pub unsafe extern "C" fn pthread_mutexattr_setpshared(
    attr: *mut pthread_mutexattr_t,
    shared: c_int,
) -> c_int {
    // SAFETY: the caller's object.
    unsafe { (*attr).shared = shared };
    0
}

pub unsafe extern "C" fn pthread_mutex_init(
    mutex: *mut pthread_mutex_t,
    attr: *const pthread_mutexattr_t,
) -> c_int {
    // SAFETY: the caller's objects; the attributes may be null.
    unsafe {
        let mut new = PTHREAD_MUTEX_INITIALIZER;
        if let Some(attr) = attr.as_ref() {
            new.kind = attr.kind;
            new.shared = attr.shared;
        }
        mutex.write(new);
    }
    0
}

pub unsafe extern "C" fn pthread_mutex_destroy(mutex: *mut pthread_mutex_t) -> c_int {
    // SAFETY: the caller's object.
    match unsafe { (*mutex).state.load(Ordering::Relaxed) } {
        FREE => 0,
        _ => EBUSY,
    }
}

/// The lock word's own part of locking.
fn acquire(state: &AtomicU32, deadline: Option<Instant>, shared: bool) -> Res<()> {
    let take = state.compare_exchange(FREE, HELD, Ordering::Acquire, Ordering::Relaxed);
    if take.is_ok() {
        return Ok(());
    }
    // Whoever has waited must assume others still do.
    while state.swap(CONTENDED, Ordering::Acquire) != FREE {
        wait_through(state, CONTENDED, deadline, shared)?;
    }
    Ok(())
}

fn release(state: &AtomicU32) {
    if state.swap(FREE, Ordering::Release) == CONTENDED {
        futex_wake(state, 1);
    }
}

/// What a `try` form does in place of waiting.
#[derive(Clone, Copy, PartialEq)]
enum Wait {
    No,
    Until(Option<Instant>),
}

unsafe fn lock(mutex: *mut pthread_mutex_t, wait: Wait) -> c_int {
    // SAFETY: the caller's object. `depth` is only touched by the holder.
    unsafe {
        let me = super::thread::gettid() as u32;
        let kind = (*mutex).kind;
        if kind != PTHREAD_MUTEX_NORMAL && (*mutex).owner.load(Ordering::Relaxed) == me {
            return match (kind, wait) {
                (PTHREAD_MUTEX_RECURSIVE, _) => {
                    (*mutex).depth += 1;
                    0
                }
                (_, Wait::No) => EBUSY,
                _ => EDEADLK,
            };
        }
        let state = &(*mutex).state;
        let taken = match wait {
            Wait::No => state
                .compare_exchange(FREE, HELD, Ordering::Acquire, Ordering::Relaxed)
                .map(drop)
                .map_err(|_| EBUSY),
            Wait::Until(deadline) => acquire(state, deadline, (*mutex).shared != 0),
        };
        if let Err(errno) = taken {
            return errno;
        }
        (*mutex).owner.store(me, Ordering::Relaxed);
        (*mutex).depth = 1;
        0
    }
}

pub unsafe extern "C" fn pthread_mutex_lock(mutex: *mut pthread_mutex_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe { lock(mutex, Wait::Until(None)) }
}

pub unsafe extern "C" fn pthread_mutex_trylock(mutex: *mut pthread_mutex_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe { lock(mutex, Wait::No) }
}

pub unsafe extern "C" fn pthread_mutex_unlock(mutex: *mut pthread_mutex_t) -> c_int {
    // SAFETY: as in `lock`.
    unsafe {
        if (*mutex).kind != PTHREAD_MUTEX_NORMAL {
            let me = super::thread::gettid() as u32;
            if (*mutex).owner.load(Ordering::Relaxed) != me {
                return EPERM;
            }
            (*mutex).depth -= 1;
            if (*mutex).depth > 0 {
                return 0;
            }
        }
        (*mutex).owner.store(0, Ordering::Relaxed);
        release(&(*mutex).state);
    }
    0
}

/// All zero is a condition nobody waits for.
#[repr(C, align(8))]
#[derive(Debug)]
pub struct pthread_cond_t {
    /// Changes with every signal, which is what a waiter sleeps on.
    sequence: AtomicU32,
    shared: c_int,
    __size: [u32; 10],
}

pub const PTHREAD_COND_INITIALIZER: pthread_cond_t = pthread_cond_t {
    sequence: AtomicU32::new(0),
    shared: 0,
    __size: [0; 10],
};

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct pthread_condattr_t {
    shared: c_int,
}

pub unsafe extern "C" fn pthread_cond_init(
    cond: *mut pthread_cond_t,
    attr: *const pthread_condattr_t,
) -> c_int {
    // SAFETY: the caller's objects; the attributes may be null.
    unsafe {
        let mut new = PTHREAD_COND_INITIALIZER;
        new.shared = attr.as_ref().map_or(0, |attr| attr.shared);
        cond.write(new);
    }
    0
}

pub unsafe extern "C" fn pthread_cond_destroy(_: *mut pthread_cond_t) -> c_int {
    0
}

unsafe fn wait_for(
    cond: *mut pthread_cond_t,
    mutex: *mut pthread_mutex_t,
    deadline: Option<Instant>,
) -> c_int {
    // SAFETY: the caller's objects, with the mutex held.
    unsafe {
        let seen = (*cond).sequence.load(Ordering::Relaxed);
        let unlocked = pthread_mutex_unlock(mutex);
        if unlocked != 0 {
            return unlocked;
        }
        let shared = (*cond).shared != 0;
        let waited = wait_through(&(*cond).sequence, seen, deadline, shared);
        match pthread_mutex_lock(mutex) {
            0 => waited.err().unwrap_or(0),
            errno => errno,
        }
    }
}

pub unsafe extern "C" fn pthread_cond_wait(
    cond: *mut pthread_cond_t,
    mutex: *mut pthread_mutex_t,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { wait_for(cond, mutex, None) }
}

pub unsafe extern "C" fn pthread_cond_timedwait(
    cond: *mut pthread_cond_t,
    mutex: *mut pthread_mutex_t,
    until: *const timespec,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe {
        match deadline_of(until) {
            Ok(deadline) => wait_for(cond, mutex, Some(deadline)),
            Err(errno) => errno,
        }
    }
}

unsafe fn announce(cond: *mut pthread_cond_t, count: usize) -> c_int {
    // SAFETY: the caller's object.
    let sequence = unsafe { &(*cond).sequence };
    sequence.fetch_add(1, Ordering::Release);
    futex_wake(sequence, count);
    0
}

pub unsafe extern "C" fn pthread_cond_signal(cond: *mut pthread_cond_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe { announce(cond, 1) }
}

pub unsafe extern "C" fn pthread_cond_broadcast(cond: *mut pthread_cond_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe { announce(cond, usize::MAX) }
}

/// A semaphore: its count, and whether another process may post it.
#[repr(C, align(8))]
#[derive(Debug)]
pub struct sem_t {
    count: AtomicU32,
    shared: c_int,
    __size: [u32; 6],
}

pub const SEM_FAILED: *mut sem_t = std::ptr::null_mut();
const SEM_VALUE_MAX: u32 = i32::MAX as u32;

pub unsafe extern "C" fn sem_init(sem: *mut sem_t, shared: c_int, count: c_uint) -> c_int {
    if count > SEM_VALUE_MAX {
        return status(Err(EINVAL));
    }
    // SAFETY: the caller's object.
    unsafe {
        sem.write(sem_t {
            count: AtomicU32::new(count),
            shared,
            __size: [0; 6],
        })
    };
    0
}

pub unsafe extern "C" fn sem_destroy(_: *mut sem_t) -> c_int {
    0
}

pub unsafe extern "C" fn sem_post(sem: *mut sem_t) -> c_int {
    // SAFETY: the caller's object.
    let count = unsafe { &(*sem).count };
    let added = count.try_update(Ordering::Release, Ordering::Relaxed, |count| {
        (count < SEM_VALUE_MAX).then(|| count + 1)
    });
    if added.is_ok() {
        // The object may be gone as soon as a waiter sees the count, so only its
        // address is used from here.
        futex_wake(count, 1);
    }
    status(added.map(drop).map_err(|_| EOVERFLOW))
}

fn take(sem: &sem_t) -> bool {
    sem.count
        .try_update(Ordering::Acquire, Ordering::Relaxed, |count| {
            count.checked_sub(1)
        })
        .is_ok()
}

unsafe fn wait_semaphore(sem: *mut sem_t, deadline: Option<Instant>) -> Res<()> {
    // SAFETY: the caller's object.
    let sem = unsafe { &*sem };
    while !take(sem) {
        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        match futex_wait(&sem.count, 0, left, sem.shared != 0) {
            Ok(()) | Err(EAGAIN) => {}
            Err(errno) => return Err(errno),
        }
    }
    Ok(())
}

pub unsafe extern "C" fn sem_wait(sem: *mut sem_t) -> c_int {
    // SAFETY: the caller's object.
    status(unsafe { wait_semaphore(sem, None) })
}

pub unsafe extern "C" fn sem_timedwait(sem: *mut sem_t, until: *const timespec) -> c_int {
    // SAFETY: the caller's objects.
    status(unsafe { deadline_of(until).and_then(|at| wait_semaphore(sem, Some(at))) })
}

pub unsafe extern "C" fn sem_trywait(sem: *mut sem_t) -> c_int {
    // SAFETY: the caller's object.
    status(match take(unsafe { &*sem }) {
        true => Ok(()),
        false => Err(EAGAIN),
    })
}

/// A named semaphore is a page of a shared-memory object of that name.
unsafe fn semaphore_name(name: *const c_char) -> Res<std::ffi::CString> {
    if name.is_null() {
        return Err(EINVAL);
    }
    // SAFETY: the caller's NUL-terminated name.
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_bytes();
    std::ffi::CString::new([b"/sem.", name.strip_prefix(b"/").unwrap_or(name)].concat())
        .map_err(|_| EINVAL)
}

pub unsafe extern "C" fn sem_open(name: *const c_char, flags: c_int, mut args: ...) -> *mut sem_t {
    // SAFETY: the mode and count are passed exactly when one may be made. The mapping
    // is of the object just opened, sized to hold a semaphore.
    let opened = unsafe {
        let (mode, count) = match flags & O_CREAT {
            0 => (0, 0),
            _ => (args.next_arg::<c_uint>(), args.next_arg::<c_uint>()),
        };
        (|| {
            if count > SEM_VALUE_MAX {
                return Err(EINVAL);
            }
            let name = semaphore_name(name)?;
            let errno = || *errno::__errno_location();
            let made = shm_open(name.as_ptr(), O_RDWR | O_EXCL | flags & O_CREAT, mode);
            let (fd, new) = match made {
                fd if fd >= 0 => (fd, flags & O_CREAT != 0),
                _ if errno() == EEXIST && flags & O_EXCL == 0 => {
                    (shm_open(name.as_ptr(), O_RDWR, mode), false)
                }
                fd => (fd, false),
            };
            if fd < 0 {
                return Err(errno());
            }
            let sized = !new || ftruncate(fd, size_of::<sem_t>() as off_t) == 0;
            let at = match sized {
                true => mmap(
                    std::ptr::null_mut(),
                    size_of::<sem_t>(),
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    0,
                ),
                false => MAP_FAILED,
            };
            let failed = errno();
            close(fd);
            if at == MAP_FAILED {
                return Err(failed);
            }
            let sem = at.cast::<sem_t>();
            if new {
                sem_init(sem, 1, count);
            }
            Ok(sem)
        })()
    };
    super::errno::returning(opened, SEM_FAILED)
}

pub unsafe extern "C" fn sem_close(sem: *mut sem_t) -> c_int {
    // SAFETY: a mapping `sem_open` made.
    unsafe { munmap(sem.cast(), size_of::<sem_t>()) }
}

pub unsafe extern "C" fn sem_unlink(name: *const c_char) -> c_int {
    // SAFETY: the caller's name.
    match unsafe { semaphore_name(name) } {
        // SAFETY: a NUL-terminated name.
        Ok(name) => unsafe { shm_unlink(name.as_ptr()) },
        Err(errno) => status(Err(errno)),
    }
}
