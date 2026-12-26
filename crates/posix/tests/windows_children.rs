//! What a child leaves behind. On its own, as it counts the process's handles.
#![cfg(windows)]

use std::ffi::{CStr, CString, c_void};
use std::sync::atomic::{AtomicU32, Ordering};

use posix::*;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::CreateEventW;

/// Set for the copies this test starts of itself.
const CHILD: &CStr = c"POSIX_TEST_IS_CHILD=1";
static ENDED: AtomicU32 = AtomicU32::new(0);

extern "C" fn on_child(_: c_int, _: *mut siginfo_t, _: *mut c_void) {
    ENDED.fetch_add(1, Ordering::SeqCst);
}

fn start() -> pid_t {
    let program = CString::new(std::env::current_exe().unwrap().to_str().unwrap()).unwrap();
    let argv = [program.as_ptr().cast_mut(), std::ptr::null_mut()];
    let variables: Vec<CString> = std::env::vars()
        .map(|(name, value)| CString::new(format!("{name}={value}")).unwrap())
        .chain([CHILD.to_owned()])
        .collect();
    let mut envp: Vec<_> = variables.iter().map(|v| v.as_ptr().cast_mut()).collect();
    envp.push(std::ptr::null_mut());
    let mut pid = 0;
    let none = std::ptr::null();
    let status = unsafe {
        posix_spawn(
            &mut pid,
            program.as_ptr(),
            std::ptr::null(),
            none,
            argv.as_ptr(),
            envp.as_ptr(),
        )
    };
    assert_eq!(status, 0);
    pid
}

/// The highest of many handles made at once, which rises by those left open. Wine does
/// not count a process's handles.
fn highest_handle() -> usize {
    let made: Vec<_> = (0..64)
        .map(|_| unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) })
        .collect();
    let highest = made.iter().map(|&handle| handle as usize).max().unwrap();
    for handle in made {
        unsafe { CloseHandle(handle) };
    }
    highest
}

fn run_one() {
    let before = ENDED.load(Ordering::SeqCst);
    let pid = start();
    let mut status = 0;
    unsafe {
        while waitpid(pid, &mut status, 0) != pid {
            assert_eq!(*__errno_location(), EINTR);
        }
        assert!(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        // Reaped or not, it is told of.
        for _ in 0..5000 {
            if ENDED.load(Ordering::SeqCst) != before {
                return;
            }
            usleep(1000);
        }
    }
    panic!("no SIGCHLD");
}

#[test]
fn a_reaped_child_leaves_nothing_open() {
    if std::env::var_os("POSIX_TEST_IS_CHILD").is_some() {
        return;
    }
    unsafe {
        let mut action: sigaction = std::mem::zeroed();
        action.sa_sigaction = on_child as *const () as usize;
        action.sa_flags = SA_SIGINFO;
        assert_eq!(sigaction(SIGCHLD, &action, std::ptr::null_mut()), 0);
    }
    // What the first few make stays, such as the thread pool.
    (0..3).for_each(|_| run_one());
    let before = highest_handle();
    const MORE: usize = 12;
    (0..MORE).for_each(|_| run_one());
    unsafe { usleep(50_000) };
    /// What handles are multiples of.
    const STEP: usize = 4;
    let left = highest_handle().saturating_sub(before) / STEP;
    assert!(left < MORE / 2, "{left} handles left by {MORE} children");
}
