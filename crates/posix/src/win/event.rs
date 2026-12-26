//! Counters and timers that descriptors refer to: `eventfd` and `timerfd`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_MANUAL_RESET, CreateWaitableTimerExW, SetWaitableTimer, TIMER_ALL_ACCESS,
    WaitForSingleObject,
};

use super::errno::{Res, check, last, returning, status};
use super::fd::{Changes, Object, get, open_object};
use super::lock::{Held, Mutex};
use super::poll::{Watchers, block_on};
use super::*;

const COUNTER: usize = size_of::<u64>();

struct Counter {
    count: AtomicU64,
    one_at_a_time: bool,
    watchers: Watchers,
}

impl Object for Counter {
    fn read(&self, out: &mut [u8], nonblocking: bool) -> Res<usize> {
        let out = out.first_chunk_mut::<COUNTER>().ok_or(EINVAL)?;
        loop {
            let taken = self
                .count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |count| match count {
                    0 => None,
                    count if self.one_at_a_time => Some(count - 1),
                    _ => Some(0),
                });
            match taken {
                Ok(count) => {
                    *out = if self.one_at_a_time { 1 } else { count }.to_ne_bytes();
                    if count >= u64::MAX - 1 {
                        self.watchers.notify_of(POLLOUT);
                    }
                    return Ok(COUNTER);
                }
                Err(_) if nonblocking => return Err(EAGAIN),
                Err(_) => block_on(self, POLLIN, None)?,
            }
        }
    }

    fn write(&self, data: &[u8], nonblocking: bool) -> Res<usize> {
        let add = u64::from_ne_bytes(*data.first_chunk::<COUNTER>().ok_or(EINVAL)?);
        if add == u64::MAX {
            return Err(EINVAL);
        }
        loop {
            let added = self
                .count
                .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    count.checked_add(add).filter(|&sum| sum != u64::MAX)
                });
            match added {
                Ok(_) => {
                    self.watchers.notify_of(POLLIN);
                    return Ok(COUNTER);
                }
                Err(_) if nonblocking => return Err(EAGAIN),
                Err(_) => block_on(self, POLLOUT, None)?,
            }
        }
    }

    fn readiness(&self) -> c_short {
        let count = self.count.load(Ordering::Acquire);
        let readable = if count > 0 { POLLIN | POLLRDNORM } else { 0 };
        let writable = if count < u64::MAX - 1 {
            POLLOUT | POLLWRNORM
        } else {
            0
        };
        readable | writable
    }

    fn changes(&self) -> Changes<'_> {
        Changes {
            watchers: Some(&self.watchers),
            ..Default::default()
        }
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(0o600))
    }
}

pub unsafe extern "C" fn eventfd(initial: c_uint, flags: c_int) -> c_int {
    let counter = Counter {
        count: AtomicU64::new(u64::from(initial)),
        one_at_a_time: flags & EFD_SEMAPHORE != 0,
        watchers: Watchers::new(),
    };
    let flags = flags & (EFD_NONBLOCK | EFD_CLOEXEC);
    returning(open_object(counter, flags | O_RDWR), -1)
}

/// When a timer goes off, on its own clock.
#[derive(Default)]
struct Schedule {
    next: Option<Duration>,
    period: Duration,
}

pub(crate) struct Timer {
    handle: HANDLE,
    clock: clockid_t,
    schedule: Mutex<Schedule>,
    watchers: Watchers,
}

// SAFETY: a timer's handle may be used from any thread.
unsafe impl Send for Timer {}
unsafe impl Sync for Timer {}

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: this timer's own handle, closed once.
        unsafe { CloseHandle(self.handle) };
    }
}

impl Timer {
    fn now(&self) -> Res<Duration> {
        super::time::duration(&super::time::read_clock(self.clock)?)
    }

    fn schedule(&self) -> Held<std::sync::MutexGuard<'_, Schedule>> {
        self.schedule.lock()
    }

    /// Has Windows signal the handle when `schedule` next goes off.
    fn arm(&self, schedule: &Schedule) -> Res<()> {
        let left = match schedule.next {
            Some(next) => next.saturating_sub(self.now()?),
            None => Duration::MAX,
        };
        /// Windows' unit, negative for a time from now.
        const UNIT: u128 = 100;
        let due = -(left.as_nanos().div_ceil(UNIT).min(i64::MAX as u128) as i64);
        // SAFETY: a due time, no period and no routine to call.
        check(unsafe { SetWaitableTimer(self.handle, &due, 0, None, std::ptr::null(), 0) })
    }

    fn set(&self, value: &itimerspec, absolute: bool) -> Res<itimerspec> {
        let first = super::time::duration(&value.it_value)?;
        let period = super::time::duration(&value.it_interval)?;
        let now = self.now()?;
        let mut schedule = self.schedule();
        let before = itimerspec {
            it_interval: super::time::timespec_of(schedule.period),
            it_value: super::time::timespec_of(
                schedule
                    .next
                    .map_or(Duration::ZERO, |next| next.saturating_sub(now)),
            ),
        };
        *schedule = Schedule {
            next: match (first, absolute) {
                (Duration::ZERO, _) => None,
                (first, true) => Some(first),
                (first, false) => Some(now + first),
            },
            period,
        };
        self.arm(&schedule)?;
        drop(schedule);
        self.watchers.notify();
        Ok(before)
    }

    fn expired(&self) -> bool {
        // SAFETY: a live handle, and no wait.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }
}

impl Object for Timer {
    fn read(&self, out: &mut [u8], nonblocking: bool) -> Res<usize> {
        let out = out.first_chunk_mut::<COUNTER>().ok_or(EINVAL)?;
        loop {
            let mut schedule = self.schedule();
            let now = self.now()?;
            if let Some(next) = schedule.next.filter(|&next| next <= now) {
                let extra = match schedule.period {
                    Duration::ZERO => {
                        schedule.next = None;
                        0
                    }
                    period => {
                        let extra = (now - next).as_nanos() / period.as_nanos();
                        let nanos = period.as_nanos() * (extra + 1);
                        schedule.next = Some(next + Duration::from_nanos(nanos as u64));
                        extra as u64
                    }
                };
                self.arm(&schedule)?;
                // It may come round again before anyone looks.
                self.watchers.renew(POLLIN);
                *out = (extra + 1).to_ne_bytes();
                return Ok(COUNTER);
            }
            if self.expired() {
                // Windows' clock got there a moment before this one did.
                self.arm(&schedule)?;
            }
            drop(schedule);
            match nonblocking {
                true => return Err(EAGAIN),
                false => block_on(self, POLLIN, None)?,
            }
        }
    }

    fn readiness(&self) -> c_short {
        let schedule = self.schedule();
        let due = match (schedule.next, self.now()) {
            (Some(next), Ok(now)) => next <= now,
            _ => false,
        };
        if !due && self.expired() {
            // As in `read`.
            let _ = self.arm(&schedule);
        }
        if due { POLLIN | POLLRDNORM } else { 0 }
    }

    fn changes(&self) -> Changes<'_> {
        Changes {
            watchers: Some(&self.watchers),
            handle: Some(self.handle),
            ..Default::default()
        }
    }

    fn stat(&self) -> Res<stat> {
        Ok(super::file::special(0o600))
    }

    fn as_timer(&self) -> Option<&Timer> {
        Some(self)
    }
}

pub unsafe extern "C" fn timerfd_create(clock: clockid_t, flags: c_int) -> c_int {
    // SAFETY: an unnamed timer. High resolution is asked for first, and is newer.
    let handle = unsafe {
        const HIGH_RESOLUTION: u32 = 2;
        let make = |flags| {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                flags | CREATE_WAITABLE_TIMER_MANUAL_RESET,
                TIMER_ALL_ACCESS,
            )
        };
        let handle = make(HIGH_RESOLUTION);
        if handle.is_null() { make(0) } else { handle }
    };
    if handle.is_null() {
        return returning(Err(last()), -1);
    }
    let timer = Timer {
        handle,
        clock,
        schedule: Mutex::default(),
        watchers: Watchers::new(),
    };
    let opened = super::time::read_clock(clock)
        .and_then(|_| open_object(timer, flags & (TFD_NONBLOCK | TFD_CLOEXEC) | O_RDWR));
    returning(opened, -1)
}

pub unsafe extern "C" fn timerfd_settime(
    fd: c_int,
    flags: c_int,
    value: *const itimerspec,
    before: *mut itimerspec,
) -> c_int {
    status(get(fd).and_then(|d| {
        let timer = d.object.as_timer().ok_or(EINVAL)?;
        // SAFETY: the caller's structures, or null.
        unsafe {
            let was = timer.set(
                value.as_ref().ok_or(EFAULT)?,
                flags & TFD_TIMER_ABSTIME != 0,
            )?;
            if let Some(before) = before.as_mut() {
                *before = was;
            }
        }
        Ok(())
    }))
}
