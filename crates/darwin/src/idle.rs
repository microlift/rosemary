use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Why a guest thread is going idle, which says how soon it will be back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Idle {
    /// A yield: the thread runs again as soon as the scheduler lets it.
    Yield,
    /// A sleep or a block on a lock, condition or semaphore, which can last
    /// for as long as another thread takes to wake it - or forever, if that
    /// thread is waiting on something this one holds.
    Wait,
}

/// The registered hook, as an address. Zero until something registers one.
static HOOK: AtomicUsize = AtomicUsize::new(0);

/// Have `f` run whenever a guest thread sleeps, blocks or yields.
///
/// One hook, replaced rather than chained: there is one caller, and a list
/// would be a lock on a path whose whole point is being cheap.
pub fn on_idle(f: fn(Idle)) {
    HOOK.store(f as usize, Ordering::Release);
}

/// Run the hook, if one is registered. The first thing each shim below does,
/// and what every guest lock does before it parks the thread.
pub(crate) fn reached(idle: Idle) {
    let f = HOOK.load(Ordering::Acquire);
    if f != 0 {
        // SAFETY: `on_idle` stores exactly a `fn(Idle)` and nothing else writes it.
        let f: fn(Idle) = unsafe { std::mem::transmute(f) };
        f(idle);
    }
}

// Each forwards to the host's own after the hook: the sleeping is identical on
// both platforms, and the wrapper exists only for the line above it. `timespec`
// is two 64-bit fields on both, so `nanosleep`'s arguments cross untouched.

unsafe extern "C" fn usleep(micros: u32) -> i32 {
    reached(Idle::Wait);
    // SAFETY: an integer count of microseconds.
    unsafe { libc::usleep(micros) }
}

unsafe extern "C" fn sleep(seconds: u32) -> u32 {
    reached(Idle::Wait);
    // SAFETY: an integer count of seconds.
    unsafe { libc::sleep(seconds) }
}

unsafe extern "C" fn nanosleep(requested: *const libc::timespec, left: *mut libc::timespec) -> i32 {
    reached(Idle::Wait);
    // SAFETY: the guest's own `timespec` pointers, which this does not read.
    unsafe { libc::nanosleep(requested, left) }
}

const PATIENCE: u32 = 200;
const WORKED: Duration = Duration::from_micros(5);
const NAP: Duration = Duration::from_micros(50);

thread_local! {
    static STREAK: Cell<(u32, Option<Instant>)> = const { Cell::new((0, None)) };
}

pub(crate) unsafe extern "C" fn sched_yield() -> i32 {
    reached(Idle::Yield);
    let (yields, last) = STREAK.get();
    let fruitless = last.is_some_and(|at| at.elapsed() < WORKED);

    let yields = if fruitless {
        yields.saturating_add(1)
    } else {
        0
    };

    if yields < PATIENCE {
        unsafe { libc::sched_yield() };
    } else {
        std::thread::sleep(NAP);
    }

    STREAK.set((yields, Some(Instant::now())));
    0
}

exports::exports! {
    functions in crate::library::SYSTEM_C {
        "usleep" => usleep,
        "sleep" => sleep,
        "nanosleep" => nanosleep,
    }
    functions in crate::library::SYSTEM_PTHREAD {
        "sched_yield" => sched_yield,
        "pthread_join" => crate::pthread::join,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu_time() -> Duration {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
        Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    }

    fn work(length: Duration) {
        let start = Instant::now();
        while start.elapsed() < length {
            std::hint::spin_loop();
        }
    }

    #[test]
    fn a_thread_that_only_yields_leaves_the_cpu() {
        let (wall, cpu) = (Instant::now(), cpu_time());
        while wall.elapsed() < Duration::from_millis(500) {
            unsafe { sched_yield() };
        }
        let used = cpu_time() - cpu;
        assert!(used < Duration::from_millis(100), "used {used:?} of 500 ms");
    }

    #[test]
    fn a_thread_that_works_between_yields_never_naps() {
        for _ in 0..PATIENCE * 3 {
            work(WORKED * 2);
            unsafe { sched_yield() };
            assert_eq!(STREAK.get().0, 0);
        }
    }
}
