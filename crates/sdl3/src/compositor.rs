//! One lock for every request sequence that ends in a commit of an SDL
//! window's `wl_surface`.
//!
//! A present is several requests on that surface - acquire point, attach,
//! damage, frame callback, commit - and libwayland orders only single
//! requests. A commit from another thread landing inside a present commits
//! half of it: under explicit sync that is an acquire point with no buffer, a
//! protocol error that closes the display connection. SDL commits the surface
//! itself on show, hide, maximize, fullscreen, pointer warps and some
//! configure events, and Rosemary presents from Metal workers and guest GL
//! threads, so both sides take this lock.
//!
//! Re-entrant on one thread: SDL dispatches window events, and with them hit
//! test callbacks, inside calls that already hold it.

use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::sync::{Mutex, MutexGuard, TryLockError};

pub(crate) static COMMITS: Mutex<()> = Mutex::new(());

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    /// The lock while SDL's event pump is this thread's outermost holder, for
    /// [`outside_pump`] to release. `ManuallyDrop` needs no destructor, so a
    /// guard still works while the thread's other locals are destroyed.
    static PUMP: Cell<Option<ManuallyDrop<MutexGuard<'static, ()>>>> = const { Cell::new(None) };
}

/// Held for as long as a sequence of surface requests must not be split.
pub struct Guard {
    _held: Option<MutexGuard<'static, ()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        DEPTH.with(|depth| depth.set(depth.get() - 1));
        if DEPTH.get() == 0 {
            drop(PUMP.take().map(ManuallyDrop::into_inner));
        }
    }
}

/// Hold across any call that may commit an SDL window's surface: a WSI
/// present, an EGL swap, or an SDL call that commits or dispatches events.
pub fn guard() -> Guard {
    let outer = DEPTH.with(|depth| {
        let outer = depth.get() == 0;
        depth.set(depth.get() + 1);
        outer
    });
    Guard {
        _held: outer.then(|| COMMITS.lock().unwrap_or_else(|e| e.into_inner())),
    }
}

/// The lock if it is free now, or this thread's already, without waiting.
pub fn try_guard() -> Option<Guard> {
    let outer = DEPTH.with(|depth| depth.get() == 0);
    let held = if outer {
        match COMMITS.try_lock() {
            Ok(held) => Some(held),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => return None,
        }
    } else {
        None
    };
    DEPTH.with(|depth| depth.set(depth.get() + 1));
    Some(Guard { _held: held })
}

/// [`guard`] for a call that only services SDL's events, which
/// [`outside_pump`] may release.
pub(crate) fn pump_guard() -> Guard {
    held_by_pump(guard())
}

/// [`pump_guard`], without waiting for another thread.
pub(crate) fn try_pump_guard() -> Option<Guard> {
    try_guard().map(held_by_pump)
}

fn held_by_pump(mut guard: Guard) -> Guard {
    if let Some(held) = guard._held.take() {
        PUMP.set(Some(ManuallyDrop::new(held)));
    }
    guard
}

/// Run `body`, which may wait for a presenting thread, with the lock released
/// if the event pump is its only holder. Any other holder may be partway
/// through a sequence, and keeps it.
// FIXME (ACCURACY): under another holder, such as a call that maps or resizes a
// window, `body` hangs if it waits for a thread that presents.
// FIXME (ACCURACY): SDL's Wayland pump can itself show a window, such as a
// popup whose parent was just mapped, and dispatches events until that window
// is configured. A present to it from a `body` run there would be too early.
pub(crate) fn outside_pump<T>(body: impl FnOnce() -> T) -> T {
    let held = if DEPTH.get() == 1 { PUMP.take() } else { None };
    let Some(held) = held else {
        return body();
    };
    DEPTH.set(0);
    drop(ManuallyDrop::into_inner(held));
    let done = body();
    // The pump's own guard gives this hold back.
    std::mem::forget(pump_guard());
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_guard_never_waits_on_another_thread() {
        // The lock is the whole process's, and other tests take it.
        if !crate::isolated::run_here() {
            return;
        }
        let held = guard();
        let other = std::thread::spawn(|| try_guard().is_none()).join().unwrap();
        assert!(other, "another thread got the lock this one holds");
        assert!(try_guard().is_some(), "this thread holds it already");
        drop(held);
        let free = std::thread::spawn(|| try_guard().is_some()).join().unwrap();
        assert!(free, "a free lock was refused");
    }

    #[test]
    fn a_thread_can_take_the_lock_it_holds() {
        let outer = guard();
        let inner = guard();
        drop(inner);
        drop(outer);
        // Released: another thread can take it now.
        std::thread::spawn(|| drop(guard())).join().unwrap();
    }

    #[test]
    fn another_thread_waits_for_the_holder() {
        let held = guard();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _guard = guard();
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "a second thread took a held lock"
        );
        drop(held);
        rx.recv().unwrap();
        waiter.join().unwrap();
    }
}
