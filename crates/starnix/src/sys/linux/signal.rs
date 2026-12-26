use core::ffi::{c_int, c_void};

pub use crate::sys::ucontext::*;

pub fn send_to_thread(tid: i32, signo: c_int) -> std::io::Result<()> {
    // SAFETY: plain integers; `tgkill` names this process so a recycled tid
    // in another one is never signalled.
    let rc = unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, signo) };
    match rc {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

pub fn send_to_thread_of(pid: i32, tid: i32, signo: c_int) -> std::io::Result<()> {
    // SAFETY: plain integers; naming the process keeps a recycled tid in
    // another one from being signalled.
    let rc = unsafe { libc::syscall(libc::SYS_tgkill, pid, tid, signo) };
    match rc {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

pub fn queue(pid: i32, signo: c_int, value: usize) -> std::io::Result<()> {
    let value = libc::sigval {
        sival_ptr: value as *mut c_void,
    };
    // SAFETY: plain values.
    match unsafe { libc::sigqueue(pid, signo, value) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// `getdents64` on `/proc/self/task`, straight into a buffer on the stack.
pub fn for_each_thread(each: &mut dyn FnMut(i32)) -> bool {
    // SAFETY: a NUL-terminated literal.
    let fd = unsafe {
        libc::open(
            c"/proc/self/task".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }
    /// `struct linux_dirent64`'s fixed head: inode, offset, record length,
    /// type, then the NUL-terminated name.
    const NAME: usize = 19;
    let mut buffer = [0u8; 2048];
    let ok = loop {
        // SAFETY: a writable buffer of the stated length.
        let n =
            unsafe { libc::syscall(libc::SYS_getdents64, fd, buffer.as_mut_ptr(), buffer.len()) };
        if n <= 0 {
            break n == 0;
        }
        let mut at = 0;
        while at + NAME <= n as usize {
            let length = u16::from_ne_bytes([buffer[at + 16], buffer[at + 17]]) as usize;
            if length == 0 {
                break;
            }
            let name = &buffer[at + NAME..(at + length).min(n as usize)];
            let mut tid: i32 = 0;
            let mut digits = 0;
            for &byte in name.iter().take_while(|byte| **byte != 0) {
                if !byte.is_ascii_digit() {
                    digits = 0;
                    break;
                }
                tid = tid.wrapping_mul(10).wrapping_add(i32::from(byte - b'0'));
                digits += 1;
            }
            if digits > 0 {
                each(tid);
            }
            at += length;
        }
    };
    // SAFETY: the descriptor opened above.
    unsafe { libc::close(fd) };
    ok
}

#[cfg(test)]
mod listing {
    #[test]
    fn lists_this_thread_and_a_second_one() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            tx.send(rustix::thread::gettid().as_raw_nonzero().get())
                .unwrap();
            wait.recv().unwrap();
        });
        let other_tid = rx.recv().unwrap();
        // A pass may skip a live thread while others exit (the kernel resumes
        // the listing by position), so list again as `suspend_task` does.
        let mut seen = Vec::new();
        for _ in 0..8 {
            assert!(super::for_each_thread(&mut |tid| seen.push(tid)));
            if seen.contains(&other_tid) {
                break;
            }
        }
        done.send(()).unwrap();
        other.join().unwrap();
        assert!(seen.contains(&rustix::thread::gettid().as_raw_nonzero().get()));
        assert!(seen.contains(&other_tid));
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::sys::ucontext::machine::SW_BYTES;

    const LOW: [u8; 16] = [0x5a; 16];

    /// Writes `LOW` into `xmm15`'s image, with the software-reserved tail
    /// zeroed as a guest's `x86_FLOAT_STATE64` leaves it.
    extern "C" fn handler(_: c_int, _: *mut libc::siginfo_t, raw: *mut c_void) {
        // SAFETY: the kernel's context for this handler.
        let mut context = unsafe { context(raw) }.expect("a context");
        let image = context.machine.fxsave.as_mut().expect("an FXSAVE image");
        image[400..416].copy_from_slice(&LOW);
        image[SW_BYTES..].fill(0);
        // SAFETY: as above, before the handler returns.
        unsafe { set_context(raw, &context) };
    }

    #[test]
    fn a_written_xmm_register_is_restored_and_its_ymm_half_kept() {
        if !std::arch::is_x86_feature_detected!("avx") {
            return;
        }
        let signo = libc::SIGRTMAX();
        // SAFETY: a handler of this module's own, for a signal nothing else uses.
        unsafe {
            let mut action: libc::sigaction = core::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            action.sa_flags = libc::SA_SIGINFO;
            assert_eq!(libc::sigaction(signo, &action, core::ptr::null_mut()), 0);
        }
        let before = [0xa5u8; 32];
        let mut after = [0u8; 32];
        // SAFETY: `ymm15` is loaded, the signal taken and `ymm15` stored in one
        // block, so nothing between can move it; both buffers are 32 bytes.
        unsafe {
            core::arch::asm!(
                "vmovdqu ymm15, [{before}]",
                "syscall",
                "vmovdqu [{after}], ymm15",
                "vzeroupper",
                before = in(reg) before.as_ptr(),
                after = in(reg) after.as_mut_ptr(),
                inlateout("rax") libc::SYS_tgkill => _,
                in("rdi") libc::getpid(),
                in("rsi") libc::gettid(),
                in("rdx") signo,
                out("rcx") _,
                out("r11") _,
                out("xmm15") _,
            );
        }
        assert_eq!(after[..16], LOW, "the handler's xmm15 was not restored");
        assert_eq!(after[16..], before[16..], "the ymm15 upper half was lost");
    }
}
