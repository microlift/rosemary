//! A signal sent to the whole process. On its own, as any thread may be interrupted.
#![cfg(windows)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use posix::*;

#[test]
fn a_process_signal_goes_to_a_thread_that_runs() {
    static TAKER: AtomicU32 = AtomicU32::new(0);
    extern "C" fn handler(_: c_int, _: *mut siginfo_t, _: *mut c_void) {
        TAKER.store(unsafe { gettid() } as u32, Ordering::SeqCst);
    }
    extern "C" fn nothing(_: *mut c_void) -> *mut c_void {
        std::ptr::null_mut()
    }
    unsafe {
        let mut action: sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as *const () as usize;
        action.sa_flags = SA_SIGINFO;
        assert_eq!(sigaction(SIGUSR1, &action, std::ptr::null_mut()), 0);
        let mut ended = [0; 16];
        for thread in &mut ended {
            pthread_create(thread, std::ptr::null(), nothing, std::ptr::null_mut());
        }
        usleep(100_000);
        let mut set: sigset_t = std::mem::zeroed();
        let mut before: sigset_t = std::mem::zeroed();
        sigaddset(&mut set, SIGUSR1);
        // So that it has to look for another, and there may be none that runs.
        pthread_sigmask(SIG_BLOCK, &set, &mut before);
        kill(getpid(), SIGUSR1);
        pthread_sigmask(SIG_SETMASK, &before, std::ptr::null_mut());
        let start = Instant::now();
        while TAKER.load(Ordering::SeqCst) == 0 {
            assert!(start.elapsed() < Duration::from_secs(5), "nobody took it");
            usleep(1000);
        }
        for thread in ended {
            pthread_join(thread, std::ptr::null_mut());
        }
    }
}
