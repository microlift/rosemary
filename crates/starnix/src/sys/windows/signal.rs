use core::ffi::{c_int, c_void};

pub use crate::sys::ucontext::*;

fn result(rc: c_int) -> std::io::Result<()> {
    match rc {
        0 => Ok(()),
        _ => Err(libc::os::error::last()),
    }
}

pub fn send_to_thread(tid: i32, signo: c_int) -> std::io::Result<()> {
    send_to_thread_of(crate::process::me(), tid, signo)
}

pub fn send_to_thread_of(pid: i32, tid: i32, signo: c_int) -> std::io::Result<()> {
    result(libc::tgkill(pid, tid, signo))
}

pub fn queue(pid: i32, signo: c_int, value: usize) -> std::io::Result<()> {
    let value = libc::sigval {
        sival_ptr: value as *mut c_void,
    };
    // SAFETY: plain values.
    result(unsafe { libc::sigqueue(pid, signo, value) })
}

/// Only threads that `libc` knows can be signalled, and so only those are given.
pub fn for_each_thread(each: &mut dyn FnMut(i32)) -> bool {
    libc::thread_ids().into_iter().for_each(each);
    true
}
