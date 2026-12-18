//! On non-Apple hosts the guest cleanup chain lives outside host libpthread.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use darwin::pthread::{self, handle, object::size, sync};
use std::sync::atomic::{AtomicBool, Ordering};

#[repr(C)]
struct Cleanup {
    routine: unsafe extern "C" fn(*mut libc::c_void),
    arg: *mut libc::c_void,
    next: *mut Cleanup,
}

static CLEANED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn cleanup(mutex: *mut libc::c_void) {
    CLEANED.store(
        unsafe { sync::mutex_unlock(mutex as u64) } == 0,
        Ordering::Release,
    );
}

extern "C" fn worker(_: u64) -> u64 {
    let mut mutex = [0u64; size::MUTEX / 8];
    let mut cond = [0u64; size::COND / 8];
    let mutex = mutex.as_mut_ptr() as u64;
    let cond = cond.as_mut_ptr() as u64;
    let mut record = Cleanup {
        routine: cleanup,
        arg: mutex as *mut _,
        next: core::ptr::null_mut(),
    };
    // SAFETY: emulate pthread_cleanup_push in the guest's opaque pthread_t.
    // The record and both objects stay live through the cancellation point.
    unsafe {
        let me = handle::pthread_self();
        let head = (me as *mut *mut Cleanup).add(1);
        head.write(&mut record);
        if sync::mutex_init(mutex, 0) == 0
            && sync::cond_init(cond, 0) == 0
            && sync::mutex_lock(mutex) == 0
            && pthread::cancel(me) == 0
        {
            let past = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            sync::cond_timedwait(cond, mutex, (&raw const past) as u64);
        }
        head.write(core::ptr::null_mut());
    }
    0
}

#[test]
fn pending_cancel_runs_guest_cleanup_and_joins_with_darwins_sentinel() {
    let (mut thread, mut result) = (0u64, 0u64);
    // SAFETY: native entry and live output slots. Join once on successful creation.
    unsafe {
        assert_eq!(
            pthread::create((&raw mut thread) as u64, 0, worker as *const () as u64, 0),
            0
        );
        assert_eq!(pthread::join(thread, (&raw mut result) as u64), 0);
    }
    assert_eq!(result, pthread::PTHREAD_CANCELED);
    assert!(CLEANED.load(Ordering::Acquire));
}
