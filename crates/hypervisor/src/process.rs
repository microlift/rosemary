//! Starting programs. A guest can replace its own image (`execve`), which
//! needs no new host process; it cannot start another process, since that
//! would mean forking the host process or running a second VM. See
//! docs/design/hypervisor-processes.md.

use crate::kernel::{COMMPAGE_BASE, COMMPAGE_RO_BASE, Kernel, PthreadLayout};
use crate::syscall::{Args, SysResult};

/// Upper bound on argument and environment strings, like xnu's `ARG_MAX`.
const ARG_MAX: usize = 1 << 20;
const MAXPATHLEN: usize = 1024;

/// A NULL-terminated guest array of C strings.
fn strings(k: &Kernel, mut at: u64) -> Result<Vec<String>, i32> {
    let mut out = Vec::new();
    let mut total = 0;
    let mut space = k.space();
    while at != 0 {
        let ptr = space.read_u64(at).map_err(|_| libc::EFAULT)?;
        if ptr == 0 {
            break;
        }
        let s = space.read_cstr(ptr, ARG_MAX).map_err(|_| libc::EFAULT)?;
        total += s.len() + 1;
        if total > ARG_MAX {
            return Err(libc::E2BIG);
        }
        out.push(String::from_utf8_lossy(&s).into_owned());
        at += 8;
    }
    Ok(out)
}

/// `execve(path, argv, envp)`: replace this guest's image in place. On
/// success it does not return; the thread starts over in the new image.
pub(crate) fn execve(k: &mut Kernel, a: &Args) -> SysResult {
    let path = k
        .space()
        .read_cstr(a.x[0], MAXPATHLEN)
        .map_err(|_| libc::EFAULT)?;
    let path = String::from_utf8(path).map_err(|_| libc::ENOENT)?;
    let argv = strings(k, a.x[1])?;
    let envp = strings(k, a.x[2])?;
    // Fail what can fail before the old image is gone, as xnu does.
    let c_path = std::ffi::CString::new(path.clone()).map_err(|_| libc::EINVAL)?;
    // SAFETY: a NUL-terminated path.
    if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } != 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EACCES));
    }
    if !std::path::Path::new(&path).is_file() {
        return Err(libc::EACCES);
    }
    // FIXME (ACCURACY): xnu ends a process's other threads at exec; they
    // run on host threads this one cannot stop yet, so exec waits for none.
    if k.process.threads.load(std::sync::atomic::Ordering::Relaxed) > 1 {
        eprintln!("[hv] refusing execve with other guest threads alive");
        return Err(libc::ENOTSUP);
    }
    // FIXME (ACCURACY): close-on-exec descriptors stay open and Mach ports
    // survive, since the companion's own share the same tables.
    let image = {
        let mut space = k.space();
        space.unmap_all_except(&[COMMPAGE_BASE, COMMPAGE_RO_BASE]);
        *k.process.shared_region.lock().unwrap() = None;
        *k.process.pthread.lock().unwrap() = PthreadLayout::default();
        k.process.signals.reset_caught();
        crate::exec::exec(&mut space, &path, &argv, &envp)
    };
    let image = match image {
        Ok(image) => image,
        // Past the point of no return: the old image is gone.
        Err(e) => {
            eprintln!("rosemary-hv: exec of {path} failed: {e}");
            std::process::exit(134);
        }
    };
    if k.options().trace_syscalls {
        eprintln!("[hv] exec {path}: pc {:#x}, sp {:#x}", image.pc, image.sp);
    }
    k.signals.reset_for_exec();
    k.restart_user(image.pc, image.sp);
    Err(crate::syscall::EJUSTRETURN)
}
