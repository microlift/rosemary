//! Waiting for descriptors to become ready.
//!
//! A wait asks every object how ready it is and sleeps until one says it changed: the
//! objects this layer keeps in memory set the waiting thread's own event, and the ones
//! Windows keeps have a handle to wait on beside it. Whatever wakes the thread is only
//! a reason to ask again.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

use super::errno::{Res, returning};
use super::fd::Description;
use super::lock::{Deferred, Held, Mutex};
use super::signal::Delivered;
use super::*;

/// How long a wait goes without asking again about something another process may
/// change without saying so.
const UNANNOUNCED: Duration = Duration::from_millis(5);

/// `WaitForMultipleObjects` takes this many handles.
const MAX_HANDLES: usize = 64;

/// An event one thread waits on.
pub(crate) struct Event(pub(super) HANDLE);

// SAFETY: an event may be set and waited on from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Default for Event {
    fn default() -> Self {
        // SAFETY: an unnamed event that resets as it wakes its one waiter.
        Event(unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) })
    }
}

impl Event {
    pub fn set(&self) {
        // SAFETY: a live event.
        unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: this event's own handle, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// How often there was news for a reader and for a writer.
pub(crate) type News = [u64; 2];

/// The threads waiting for one object to change.
#[derive(Default)]
pub(crate) struct Watchers {
    waiting: Mutex<Vec<Arc<Event>>>,
    news: [AtomicU64; 2],
}

/// Which of [`News`] conditions `events` are about.
const DIRECTIONS: [c_short; 2] = [POLLIN | POLLHUP | POLLERR, POLLOUT | POLLHUP | POLLERR];

impl Watchers {
    pub const fn new() -> Self {
        Watchers {
            waiting: Mutex::new(Vec::new()),
            news: [AtomicU64::new(0), AtomicU64::new(0)],
        }
    }

    fn lock(&self) -> Held<std::sync::MutexGuard<'_, Vec<Arc<Event>>>> {
        self.waiting.lock()
    }

    fn add(&self, event: &Arc<Event>) {
        self.lock().push(Arc::clone(event));
    }

    fn remove(&self, event: &Arc<Event>) {
        let mut watching = self.lock();
        if let Some(at) = watching.iter().position(|e| Arc::ptr_eq(e, event)) {
            watching.swap_remove(at);
        }
    }

    /// Says the object changed. Call it after the change, holding no lock that
    /// answering `readiness` takes.
    pub fn notify(&self) {
        self.notify_of(POLLIN | POLLOUT);
    }

    /// [`Self::notify`] of a change that can only have made `events` hold.
    pub fn notify_of(&self, events: c_short) {
        self.renew(events);
        for event in self.lock().iter() {
            event.set();
        }
    }
}

impl Watchers {
    /// Makes `events` news to a wait for edges the next time they hold, or if they do.
    pub fn renew(&self, events: c_short) {
        for (news, of) in self.news.iter().zip(DIRECTIONS) {
            if events & of != 0 {
                news.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    pub fn news(&self) -> News {
        [0, 1].map(|i| self.news[i].load(Ordering::Acquire))
    }
}

/// The conditions in `ready` that `now` has news of since `then`.
pub(crate) fn news_of(ready: c_short, then: News, now: News) -> c_short {
    (0..2)
        .filter(|&i| then[i] != now[i])
        .fold(0, |out, i| out | ready & DIRECTIONS[i])
}

/// `POLLERR`, `POLLHUP` and `POLLNVAL` are reported whether asked for or not.
pub(crate) const UNASKED: c_short = POLLERR | POLLHUP | POLLNVAL;

/// Something being waited for, and the conditions wanted of it.
pub(crate) type Wanted<'a> = (&'a dyn super::fd::Object, c_short);

/// Whatever holds of `wanted` now, in its order.
fn ready(wanted: &[Wanted<'_>]) -> Vec<c_short> {
    wanted
        .iter()
        .map(|(object, events)| object.readiness() & (events | UNASKED))
        .collect()
}

/// What to wait on for an object to change.
#[derive(Default)]
struct Signals<'a> {
    handles: Vec<HANDLE>,
    watchers: Vec<&'a Watchers>,
    ask_again: bool,
}

impl<'a> Signals<'a> {
    fn add(&mut self, object: &'a dyn super::fd::Object) {
        let changes = object.changes();
        self.watchers.extend(changes.watchers);
        self.ask_again |= changes.unannounced;
        match changes.handle {
            Some(handle) if self.handles.len() < MAX_HANDLES => self.handles.push(handle),
            Some(_) => self.ask_again = true,
            None => {}
        }
    }
}

/// What ended a [`sleep_on`].
pub(crate) enum Woken<T> {
    Found(T),
    /// Something changed, which `look` found nothing in.
    Changed,
    TimedOut,
}

/// Sleeps until one of `objects` changes or `deadline` passes, unless `look` finds what
/// is waited for once their changes are being listened for. Fails with `EINTR` when a
/// signal's handler ran on this thread meanwhile.
///
/// Signals must be deferred since before the caller last looked.
pub(crate) fn sleep_on<'a, T>(
    objects: impl Iterator<Item = &'a dyn super::fd::Object>,
    deadline: Option<Instant>,
    restarts: bool,
    look: impl Fn() -> Option<T>,
) -> Res<Woken<T>> {
    let event = Arc::clone(&super::thread::current().wake);
    let mut signals = Signals {
        handles: vec![event.0],
        ..Default::default()
    };
    let parts: Vec<(&dyn super::fd::Object, Vec<Arc<Description>>)> =
        objects.map(|object| (object, object.parts())).collect();
    for (object, parts) in &parts {
        signals.add(*object);
        parts.iter().for_each(|part| signals.add(&*part.object));
    }
    signals.watchers.iter().for_each(|w| w.add(&event));
    let result = loop {
        // After registering, so that a change since the last look is not missed.
        if let Some(found) = look() {
            break Ok(Woken::Found(found));
        }
        match super::signal::deliver_pending() {
            Delivered::Nothing => {}
            Delivered::Restarts if restarts => break Ok(Woken::Changed),
            _ => break Err(EINTR),
        }
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        if left == Some(Duration::ZERO) {
            break Ok(Woken::TimedOut);
        }
        let slice = match signals.ask_again {
            true => Some(left.map_or(UNANNOUNCED, |left| left.min(UNANNOUNCED))),
            false => left,
        };
        // SAFETY: handles that live as long as the objects borrowed here.
        let woken = unsafe {
            WaitForMultipleObjects(
                signals.handles.len() as u32,
                signals.handles.as_ptr(),
                0,
                milliseconds(slice),
            )
        };
        match woken as usize {
            0 => break Ok(look().map_or(Woken::Changed, Woken::Found)),
            at if at < signals.handles.len() => {
                if let Some(found) = look() {
                    break Ok(Woken::Found(found));
                }
                // One that stays set, a finished process say, has told all it will.
                // SAFETY: as above, and no wait.
                if unsafe { WaitForSingleObject(signals.handles[at], 0) } == WAIT_OBJECT_0 {
                    let handle = signals.handles.swap_remove(at);
                    // A console's stays set for a key let go of, too, until that is read.
                    signals.ask_again |= super::file::is_console(handle);
                }
            }
            _ => {}
        }
    };
    signals.watchers.iter().for_each(|w| w.remove(&event));
    result
}

/// Waits until something in `wanted` is ready or `deadline` passes, and says what is.
/// Fails as [`sleep_on`] does.
pub(crate) fn wait(
    wanted: &[Wanted<'_>],
    deadline: Option<Instant>,
    restarts: bool,
) -> Res<Vec<c_short>> {
    // Signals are looked for in `sleep_on`, so that one whose handler runs is never missed.
    let _deferred = Deferred::new();
    let look = || {
        let now = ready(wanted);
        now.iter().any(|&r| r != 0).then_some(now)
    };
    if let Some(now) = look() {
        return Ok(now);
    }
    loop {
        if deadline.is_some_and(|d| d <= Instant::now()) {
            return Ok(vec![0; wanted.len()]);
        }
        let objects = wanted.iter().map(|&(object, _)| object);
        match sleep_on(objects, deadline, restarts, look)? {
            Woken::Found(now) => return Ok(now),
            Woken::Changed => {}
            Woken::TimedOut => return Ok(vec![0; wanted.len()]),
        }
    }
}

/// A Win32 timeout no shorter than `time`.
pub(crate) fn milliseconds(time: Option<Duration>) -> u32 {
    match time {
        None => INFINITE,
        Some(time) => time
            .as_nanos()
            .div_ceil(1_000_000)
            .min(u128::from(INFINITE - 1)) as u32,
    }
}

/// Blocks until `object` meets any of `events`, for a call that would block.
pub(crate) fn block_on(
    object: &dyn super::fd::Object,
    events: c_short,
    deadline: Option<Instant>,
) -> Res<()> {
    // A call with a time limit does not start again: the limit would too.
    match wait(&[(object, events)], deadline, deadline.is_none())?[0] {
        0 => Err(EAGAIN),
        _ => Ok(()),
    }
}

fn poll_until(fds: &mut [pollfd], deadline: Option<Instant>) -> Res<c_int> {
    let open: Vec<Option<Arc<Description>>> = fds
        .iter()
        .map(|p| (p.fd >= 0).then(|| super::fd::get(p.fd).ok()).flatten())
        .collect();
    let mut invalid = 0;
    let mut wanted = Vec::new();
    let mut index = Vec::new();
    for (at, (poll, description)) in fds.iter_mut().zip(&open).enumerate() {
        poll.revents = 0;
        match description {
            Some(description) => {
                wanted.push((&*description.object, poll.events));
                index.push(at);
            }
            None if poll.fd >= 0 => {
                poll.revents = POLLNVAL;
                invalid += 1;
            }
            None => {}
        }
    }
    let deadline = match invalid {
        0 => deadline,
        _ => Some(Instant::now()),
    };
    for (at, revents) in index.into_iter().zip(wait(&wanted, deadline, false)?) {
        fds[at].revents = revents;
    }
    Ok(fds.iter().filter(|p| p.revents != 0).count() as c_int)
}

pub unsafe extern "C" fn poll(fds: *mut pollfd, count: nfds_t, timeout: c_int) -> c_int {
    let deadline = u64::try_from(timeout)
        .ok()
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    // SAFETY: the caller's array of `count`.
    let fds = match count {
        0 => &mut [],
        count => unsafe { std::slice::from_raw_parts_mut(fds, count as usize) },
    };
    returning(poll_until(fds, deadline), -1)
}

/// The time `timeout` leaves, `None` for a null one.
///
/// # Safety
/// `timeout` must be null or readable.
pub(crate) unsafe fn after(timeout: *const timespec) -> Res<Option<Instant>> {
    // SAFETY: the caller's promise.
    let Some(timeout) = (unsafe { timeout.as_ref() }) else {
        return Ok(None);
    };
    Ok(Instant::now().checked_add(super::time::duration(timeout)?))
}

fn select_until(count: c_int, sets: [*mut fd_set; 3], deadline: Option<Instant>) -> Res<c_int> {
    const EVENTS: [c_short; 3] = [POLLIN, POLLOUT, POLLPRI];
    /// What makes each set's descriptors selectable, as Linux has it.
    const MEANT: [c_short; 3] = [POLLIN | POLLHUP | POLLERR, POLLOUT | POLLERR, POLLPRI];
    let count = usize::try_from(count).map_err(|_| EINVAL)?;
    if count > FD_SETSIZE {
        return Err(EINVAL);
    }
    let member = |set: *mut fd_set, fd: usize| {
        // SAFETY: the caller's set, or null.
        !set.is_null() && unsafe { FD_ISSET(fd as c_int, set) }
    };
    let mut fds: Vec<pollfd> = (0..count)
        .filter_map(|fd| {
            let events = (0..3)
                .filter(|&i| member(sets[i], fd))
                .fold(0, |events, i| events | EVENTS[i]);
            (events != 0).then_some(pollfd {
                fd: fd as c_int,
                events,
                revents: 0,
            })
        })
        .collect();
    poll_until(&mut fds, deadline)?;
    if fds.iter().any(|p| p.revents & POLLNVAL != 0) {
        return Err(EBADF);
    }
    let mut found = 0;
    for (i, &set) in sets.iter().enumerate().filter(|(_, set)| !set.is_null()) {
        // SAFETY: the caller's set.
        unsafe { FD_ZERO(set) };
        for poll in &fds {
            if poll.events & EVENTS[i] != 0 && poll.revents & MEANT[i] != 0 {
                // SAFETY: as above, and a descriptor below `FD_SETSIZE`.
                unsafe { FD_SET(poll.fd, set) };
                found += 1;
            }
        }
    }
    Ok(found)
}

pub unsafe extern "C" fn select(
    count: c_int,
    read: *mut fd_set,
    write: *mut fd_set,
    except: *mut fd_set,
    timeout: *mut timeval,
) -> c_int {
    // SAFETY: the caller's timeout, or null.
    let timeout = unsafe { timeout.as_ref() }.map(|t| timespec {
        tv_sec: t.tv_sec,
        tv_nsec: t.tv_usec * 1000,
    });
    let timeout = timeout.as_ref().map_or(std::ptr::null(), |t| t as *const _);
    // SAFETY: a local or null.
    let deadline = unsafe { after(timeout) };
    returning(
        deadline.and_then(|d| select_until(count, [read, write, except], d)),
        -1,
    )
}

pub unsafe extern "C" fn pselect(
    count: c_int,
    read: *mut fd_set,
    write: *mut fd_set,
    except: *mut fd_set,
    timeout: *const timespec,
    mask: *const sigset_t,
) -> c_int {
    // SAFETY: the caller's timeout and mask, or null.
    unsafe {
        let _mask = super::signal::TemporaryMask::set(mask.as_ref());
        returning(
            after(timeout).and_then(|d| select_until(count, [read, write, except], d)),
            -1,
        )
    }
}

fn bit(fd: c_int) -> (usize, u64) {
    (fd as usize / 64, 1 << (fd as usize % 64))
}

pub unsafe fn FD_ZERO(set: *mut fd_set) {
    // SAFETY: the caller's set.
    unsafe { (*set).fds_bits = [0; FD_SETSIZE / 64] };
}

pub unsafe fn FD_SET(fd: c_int, set: *mut fd_set) {
    let (word, bit) = bit(fd);
    // SAFETY: the caller's set, and a descriptor below `FD_SETSIZE`.
    unsafe { (*set).fds_bits[word] |= bit };
}

pub unsafe fn FD_CLR(fd: c_int, set: *mut fd_set) {
    let (word, bit) = bit(fd);
    // SAFETY: as in `FD_SET`.
    unsafe { (*set).fds_bits[word] &= !bit };
}

pub unsafe fn FD_ISSET(fd: c_int, set: *const fd_set) -> bool {
    let (word, bit) = bit(fd);
    // SAFETY: as in `FD_SET`.
    unsafe { (*set).fds_bits[word] & bit != 0 }
}
