//! Syscalls taken at EL0: forwarded to the host with guest buffers bounced
//! through the kernel, except for the ones that act on the guest's own
//! address space or thread state.

use std::ffi::{CStr, CString};

use machish::memory::Prot;

use crate::hvf::sys;
use crate::kernel::{Kernel, Stop};
use crate::numbers::{bsd, mach};
use crate::space::{ANYWHERE_MIN, Access, Backing, Fault, GuestSpace, Inherit, SHARED_REGION_BASE};

/// arm64 xnu's platform syscall: `x16` holds this and `x3` the call.
const PLATFORM_SYSCALL: u64 = 0x8000_0000;
/// `thread_set_tsd_base`, the platform call setting TPIDRRO_EL0.
const PLATFORM_SET_TSD_BASE: u64 = 2;

const MAXPATHLEN: usize = 1024;

/// <sys/fcntl.h> code-signing commands the libc crate does not carry.
const F_ADDFILESIGS: i32 = 61;
const F_ADDFILESIGS_RETURN: i32 = 97;
const F_CHECK_LV: i32 = 98;
/// `struct radvisory`: an offset and a count, read-ahead advice.
const F_RDADVISE: i32 = 44;
const RADVISORY_SIZE: usize = 16;
const F_ADDSIGS: i32 = 59;
const F_GETPROTECTIONCLASS: i32 = 63;
/// `IOV_MAX`: the most `iovec`s one call takes.
const IOV_MAX: usize = 1024;
const IOVEC_SIZE: usize = 16;
/// `recvmsg` flag: received descriptors are close-on-exec.
const MSG_CMSG_CLOEXEC: i32 = 0x40000;
/// Upper bound on one bounced buffer, so a bogus length cannot exhaust the host.
pub(crate) const MAX_BOUNCE: usize = 64 << 20;

const KERN_SUCCESS: u64 = 0;
const KERN_INVALID_ADDRESS: u64 = 1;
const KERN_INVALID_ARGUMENT: u64 = 4;
const MACH_SEND_INVALID_DEST: u64 = 0x1000_0003;

pub(crate) type SysResult = Result<(u64, u64), i32>;

/// xnu's `EJUSTRETURN`: the call already set the thread's registers, so no
/// result is written back.
pub(crate) const EJUSTRETURN: i32 = -2;

#[derive(Clone, Copy)]
pub(crate) struct Args {
    pub x: [u64; 8],
}

impl Args {
    pub fn int(&self, i: usize) -> i32 {
        self.x[i] as i32
    }
}

fn host_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// Convert a host libc `-1`-on-error return.
fn host(ret: i64) -> SysResult {
    if ret == -1 {
        Err(host_errno())
    } else {
        Ok((ret as u64, 0))
    }
}

pub(crate) fn copy_in(k: &mut Kernel, ptr: u64, len: usize) -> Result<Vec<u8>, i32> {
    if len > MAX_BOUNCE {
        return Err(libc::E2BIG);
    }
    let mut buf = vec![0; len];
    k.space().copy_in(ptr, &mut buf).map_err(|_| libc::EFAULT)?;
    Ok(buf)
}

pub(crate) fn copy_out(k: &mut Kernel, ptr: u64, data: &[u8]) -> Result<(), i32> {
    k.space()
        .copy_out(ptr, data, Access::Write)
        .map_err(|_| libc::EFAULT)
}

fn path(k: &mut Kernel, ptr: u64) -> Result<CString, i32> {
    let bytes = k
        .space()
        .read_cstr(ptr, MAXPATHLEN)
        .map_err(|_| libc::EFAULT)?;
    CString::new(bytes).map_err(|_| libc::EINVAL)
}

fn out_buffer(len: u64) -> Result<Vec<u8>, i32> {
    let len = usize::try_from(len).map_err(|_| libc::EINVAL)?;
    if len > MAX_BOUNCE {
        return Err(libc::E2BIG);
    }
    Ok(vec![0; len])
}

use crate::vm::prot_from_bits;

/// A `mach_vm_map`-style trap: the address is read from and written back to
/// guest memory at `addr_ptr`.
fn vm_map_trap(k: &mut Kernel, addr_ptr: u64, size: u64, mask: u64, flags: u64, prot: Prot) -> u64 {
    let at = if flags & crate::vm::VM_FLAGS_ANYWHERE != 0 {
        0
    } else {
        match k.space().read_u64(addr_ptr) {
            Ok(at) => at,
            Err(_) => return KERN_INVALID_ADDRESS,
        }
    };
    match crate::vm::map(k, at, size, mask, flags, prot) {
        Ok(at) if copy_out(k, addr_ptr, &at.to_le_bytes()).is_ok() => KERN_SUCCESS,
        Ok(_) => KERN_INVALID_ADDRESS,
        Err(kr) => u64::from(kr),
    }
}

/// Service the `svc #0x80` that trapped. `None` resumes the guest.
pub fn dispatch(k: &mut Kernel) -> Option<Stop> {
    let number = k.vcpu.reg(16);
    let timer = crate::stats::start();
    crate::stacks::plant_probes(k);
    crate::stacks::note(k, Some(number));
    let args = Args {
        x: core::array::from_fn(|i| k.vcpu.reg(i as u32)),
    };
    let stop = dispatch_inner(k, number, args);
    crate::stacks::note(k, None);
    crate::stats::syscall(number, timer);
    if may_deliver(number, &args) {
        refresh_host_copies(k);
    }
    stop
}

/// Have the guest read afresh whatever shared memory a service may have
/// updated before it sent the message or event now being delivered.
pub(crate) fn refresh_host_copies(k: &Kernel) {
    let timer = crate::stats::start();
    k.space().drop_host_copies();
    crate::stats::event(crate::stats::Event::DropHostCopies, timer);
}

/// The size of the `svc` a call is made with.
const SVC_SIZE: u64 = 4;

/// `__pthread_canceled` actions.
const PTHREAD_CANCEL_TEST: i32 = 0;
const PTHREAD_CANCEL_ENABLE: i32 = 1;
const PTHREAD_CANCEL_DISABLE: i32 = 2;

/// xnu's `MADV_ZERO`: zero the range, as libmalloc does before reusing it.
const MADV_ZERO: i32 = 11;

/// Whether call `number` can hand its caller a Mach message or event. One
/// that only sends, or only takes back errors, cannot. A workqueue thread's
/// come with its upcall instead.
fn may_deliver(number: u64, args: &Args) -> bool {
    let signed = number as i32;
    if signed < 0 {
        return signed.unsigned_abs() == mach::mach_msg2_trap
            && args.x[1] & crate::mach_msg::MACH_RCV_MSG != 0;
    }
    signed as u32 == bsd::SYS_kevent_qos
        && args.x[4] != 0
        && args.x[7] as u32 & crate::kevent::KEVENT_FLAG_ERROR_EVENTS == 0
}

fn dispatch_inner(k: &mut Kernel, number: u64, mut a: Args) -> Option<Stop> {
    if crate::suspend::may_block(number) {
        k.control.publish(&k.vcpu);
    }
    if number == PLATFORM_SYSCALL {
        let result = platform(k, &a);
        k.set_syscall_result(result);
        return None;
    }
    let signed = number as i32;
    if signed < 0 {
        let trap = signed.unsigned_abs();
        crate::stacks::backtrace_if_asked(k, || names::mach(trap));
        let kr = match crate::sync::forward_mach(k, trap, &a) {
            Some(kr) => kr,
            None => match crate::forward::forward_mach(k, trap, &a) {
                Some(kr) => kr,
                None => mach_trap(k, trap, &a),
            },
        };
        if k.options().trace_syscalls {
            eprintln!(
                "[hv] {} mach {} -> {kr:#x}",
                k.process.pid,
                names::mach(trap)
            );
        }
        // Mach traps return a kern_return_t in x0 and no error flag.
        k.vcpu.set_reg(0, kr);
        return None;
    }
    let mut number = signed as u32;
    if number == bsd::SYS_syscall {
        number = a.x[0] as u32;
        a.x.copy_within(1.., 0);
    }
    crate::stacks::backtrace_if_asked(k, || names::bsd(number));
    if number == bsd::SYS_exit {
        return Some(Stop::Exited(a.int(0)));
    }
    if matches!(
        number,
        bsd::SYS_terminate_with_payload | bsd::SYS_abort_with_payload
    ) {
        return Some(Stop::Crashed(abort_reason(k, number, &a)));
    }
    if number == bsd::SYS_bsdthread_terminate {
        return Some(crate::thread::terminate(k, &a));
    }
    crate::process::apply_cwd(k);
    crate::process::apply_priority(k);
    let result = if let Some(result) = crate::process::call(k, number, &a) {
        result
    } else if let Some(result) = crate::fd::call(k, number, &a) {
        result
    } else {
        // The call gets the host's descriptors; what it made is recorded
        // against the guest's.
        let guest_args = a;
        match crate::fd::translate_args(k, number, &mut a) {
            Err(e) => Err(e),
            Ok(_files) => {
                let result = bsd(k, number, &a)?;
                crate::fd::install_result(k, number, &guest_args, result)
            }
        }
    };
    if k.options().trace_syscalls {
        eprintln!(
            "[hv] {} {}({:#x}, {:#x}, {:#x}, {:#x}) -> {result:x?}",
            k.process.pid,
            names::bsd(number),
            a.x[0],
            a.x[1],
            a.x[2],
            a.x[3]
        );
    }
    k.control.set_blocked(k.signals.mask());
    if result == Err(libc::EINTR) && crate::signal::restarts(k, number) {
        // The registers still hold the call; its `svc` is one instruction back.
        let after = k.vcpu.sys(sys::ELR_EL1);
        k.vcpu.set_sys(sys::ELR_EL1, after - SVC_SIZE);
    } else if result != Err(EJUSTRETURN) {
        k.set_syscall_result(result);
    }
    None
}

/// Make BSD call `number` with the host's descriptors. `None` if the
/// thread was handed new work and its registers are already set.
fn bsd(k: &mut Kernel, number: u32, a: &Args) -> Option<SysResult> {
    let a = *a;
    Some(match number {
        bsd::SYS_bsdthread_register => crate::thread::register(k, &a),
        bsd::SYS_bsdthread_create => crate::thread::create(k, &a),
        bsd::SYS_bsdthread_ctl => crate::thread::ctl(&a),
        bsd::SYS_workq_open => crate::workq::open(k),
        bsd::SYS_kevent_qos => crate::kevent::kevent_qos_call(k, &a),
        bsd::SYS_kevent_id => crate::workloop::kevent_id(k, &a),
        bsd::SYS_kqueue_workloop_ctl => crate::workloop::workloop_ctl(k, &a),
        // `None`: the thread was handed new work and its registers are already set.
        bsd::SYS_workq_kernreturn => crate::workq::kernreturn(k, &a)?,
        bsd::SYS_sendmsg | bsd::SYS_sendmsg_nocancel => {
            crate::workq::blocking(k, |k| message(k, a.int(0), a.x[1], a.int(2), false))
        }
        bsd::SYS_recvmsg | bsd::SYS_recvmsg_nocancel => {
            crate::workq::blocking(k, |k| message(k, a.int(0), a.x[1], a.int(2), true))
        }
        bsd::SYS_getrlimit if crate::fd::is_nofile(a.int(0)) => crate::fd::getrlimit(k, &a),
        bsd::SYS_setrlimit if crate::fd::is_nofile(a.int(0)) => crate::fd::setrlimit(k, &a),
        bsd::SYS_getdtablesize => crate::fd::getdtablesize(k),
        _ if crate::sync::waits(number) => {
            crate::workq::blocking(k, |k| crate::sync::forward(k, number, &a).unwrap())
        }
        _ => match crate::sync::forward(k, number, &a) {
            Some(result) => result,
            None => match crate::forward::forward(k, number, &a) {
                Some(result) => result,
                None => bsd_call(k, number, &a),
            },
        },
    })
}

fn platform(k: &mut Kernel, a: &Args) -> SysResult {
    match a.x[3] {
        PLATFORM_SET_TSD_BASE => {
            k.vcpu.set_sys(sys::TPIDRRO_EL0, a.x[0]);
            Ok((0, 0))
        }
        call => {
            eprintln!("[hv] unimplemented platform syscall {call}");
            Err(libc::ENOSYS)
        }
    }
}

fn bsd_call(k: &mut Kernel, number: u32, a: &Args) -> SysResult {
    // SAFETY (all `libc` calls below): every pointer handed to the host is a
    // bounce buffer or C string owned by this frame, sized as passed.
    unsafe {
        match number {
            bsd::SYS_read | bsd::SYS_read_nocancel => {
                let mut buf = out_buffer(a.x[2].min(MAX_BOUNCE as u64))?;
                let n = crate::workq::blocking(k, |_| {
                    host(libc::read(a.int(0), buf.as_mut_ptr().cast(), buf.len()) as i64)
                })?;
                copy_out(k, a.x[1], &buf[..n.0 as usize])?;
                Ok(n)
            }
            bsd::SYS_pread | bsd::SYS_pread_nocancel => {
                let mut buf = out_buffer(a.x[2].min(MAX_BOUNCE as u64))?;
                let n = crate::workq::blocking(k, |_| {
                    host(
                        libc::pread(a.int(0), buf.as_mut_ptr().cast(), buf.len(), a.x[3] as i64)
                            as i64,
                    )
                })?;
                copy_out(k, a.x[1], &buf[..n.0 as usize])?;
                Ok(n)
            }
            bsd::SYS_write | bsd::SYS_write_nocancel => {
                let buf = copy_in(k, a.x[1], write_length(a.int(0), a.x[2], MAX_BOUNCE)?)?;
                crate::workq::blocking(k, |_| {
                    host(libc::write(a.int(0), buf.as_ptr().cast(), buf.len()) as i64)
                })
            }
            bsd::SYS_writev | bsd::SYS_writev_nocancel => writev(k, a.int(0), a.x[1], a.x[2]),
            bsd::SYS_pwrite | bsd::SYS_pwrite_nocancel => {
                let buf = copy_in(k, a.x[1], a.x[2].min(MAX_BOUNCE as u64) as usize)?;
                crate::workq::blocking(k, |_| {
                    host(
                        libc::pwrite(a.int(0), buf.as_ptr().cast(), buf.len(), a.x[3] as i64)
                            as i64,
                    )
                })
            }
            bsd::SYS_open | bsd::SYS_open_nocancel => {
                let p = path(k, a.x[0])?;
                crate::workq::blocking(k, |_| {
                    host(i64::from(libc::open(
                        p.as_ptr(),
                        a.int(1),
                        a.x[2] as libc::c_uint,
                    )))
                })
            }
            bsd::SYS_openat | bsd::SYS_openat_nocancel => {
                let p = path(k, a.x[1])?;
                crate::workq::blocking(k, |_| {
                    host(i64::from(libc::openat(
                        a.int(0),
                        p.as_ptr(),
                        a.int(2),
                        a.x[3] as libc::c_uint,
                    )))
                })
            }
            bsd::SYS_shared_region_check_np => match { *k.process.shared_region.lock().unwrap() } {
                Some(region) => {
                    copy_out(k, a.x[0], &region.base.to_le_bytes())?;
                    Ok((0, 0))
                }
                None => Err(libc::EINVAL),
            },
            bsd::SYS_shared_region_map_and_slide_2_np => shared_region_map(k, a),
            bsd::SYS_fsgetpath => {
                const FSID_SIZE: usize = 8;
                let mut fsid = copy_in(k, a.x[2], FSID_SIZE)?;
                let mut buf = out_buffer(a.x[1])?;
                let n = fsgetpath(
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    fsid.as_mut_ptr().cast(),
                    a.x[3],
                );
                let n = host(n as i64)?;
                copy_out(k, a.x[0], &buf[..n.0 as usize])?;
                Ok(n)
            }
            bsd::SYS_access => {
                let p = path(k, a.x[0])?;
                host(i64::from(libc::access(p.as_ptr(), a.int(1))))
            }
            bsd::SYS_mkdir => {
                let p = path(k, a.x[0])?;
                host(i64::from(libc::mkdir(p.as_ptr(), a.x[1] as libc::mode_t)))
            }
            bsd::SYS_lseek => host(libc::lseek(a.int(0), a.x[1] as i64, a.int(2))),
            bsd::SYS_faccessat => {
                let p = path(k, a.x[1])?;
                host(i64::from(libc::faccessat(
                    a.int(0),
                    p.as_ptr(),
                    a.int(2),
                    a.int(3),
                )))
            }
            bsd::SYS_stat64 | bsd::SYS_lstat64 => {
                let p = path(k, a.x[0])?;
                let mut st: libc::stat = core::mem::zeroed();
                let r = if number == bsd::SYS_stat64 {
                    libc::stat(p.as_ptr(), &mut st)
                } else {
                    libc::lstat(p.as_ptr(), &mut st)
                };
                host(i64::from(r))?;
                copy_out(k, a.x[1], as_bytes(&st))?;
                Ok((0, 0))
            }
            bsd::SYS_fstat64 => {
                let mut st: libc::stat = core::mem::zeroed();
                host(i64::from(libc::fstat(a.int(0), &mut st)))?;
                copy_out(k, a.x[1], as_bytes(&st))?;
                Ok((0, 0))
            }
            bsd::SYS_fstatat64 => {
                let p = path(k, a.x[1])?;
                let mut st: libc::stat = core::mem::zeroed();
                host(i64::from(libc::fstatat(
                    a.int(0),
                    p.as_ptr(),
                    &mut st,
                    a.int(3),
                )))?;
                copy_out(k, a.x[2], as_bytes(&st))?;
                Ok((0, 0))
            }
            bsd::SYS_readlink => {
                let p = path(k, a.x[0])?;
                let mut buf = out_buffer(a.x[2])?;
                let n =
                    host(libc::readlink(p.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) as i64)?;
                copy_out(k, a.x[1], &buf[..n.0 as usize])?;
                Ok(n)
            }
            bsd::SYS_fcntl | bsd::SYS_fcntl_nocancel => fcntl(k, a),
            bsd::SYS_getuid => Ok((u64::from(libc::getuid()), 0)),
            bsd::SYS_geteuid => Ok((u64::from(libc::geteuid()), 0)),
            bsd::SYS_getgid => Ok((u64::from(libc::getgid()), 0)),
            bsd::SYS_getegid => Ok((u64::from(libc::getegid()), 0)),
            bsd::SYS_issetugid => Ok((libc::issetugid() as u64, 0)),
            bsd::SYS_thread_selfid => {
                let mut tid = 0u64;
                libc::pthread_threadid_np(0 as libc::pthread_t, &mut tid);
                Ok((tid, 0))
            }
            // (tv, tz, mach_absolute_time out): the guest's mach time is the
            // host's, so both are read together as xnu does.
            bsd::SYS_gettimeofday => {
                let mut tv: libc::timeval = core::mem::zeroed();
                let mut mach_time = 0u64;
                // The raw call fills both out-pointers from one clock read.
                #[allow(deprecated)]
                host(i64::from(libc::syscall(
                    bsd::SYS_gettimeofday as i32,
                    &mut tv,
                    core::ptr::null_mut::<libc::c_void>(),
                    &mut mach_time,
                )))?;
                if a.x[0] != 0 {
                    copy_out(k, a.x[0], as_bytes(&tv))?;
                }
                if a.x[2] != 0 {
                    copy_out(k, a.x[2], &mach_time.to_le_bytes())?;
                }
                // xnu also returns the time in x0/x1, which libsystem's wrapper reads.
                Ok((tv.tv_sec as u64, tv.tv_usec as u64))
            }
            bsd::SYS_getentropy => {
                let mut buf = out_buffer(a.x[1])?;
                host(i64::from(libc::getentropy(
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )))?;
                copy_out(k, a.x[0], &buf)?;
                Ok((0, 0))
            }
            bsd::SYS_getrlimit => {
                let mut rl: libc::rlimit = core::mem::zeroed();
                host(i64::from(libc::getrlimit(a.int(0), &mut rl)))?;
                copy_out(k, a.x[1], as_bytes(&rl))?;
                Ok((0, 0))
            }
            bsd::SYS_sysctl => sysctl(k, a),
            bsd::SYS_sysctlbyname => sysctlbyname(k, a),
            bsd::SYS_csops | bsd::SYS_csops_audittoken => forward_csops(k, number, a),
            bsd::SYS_mmap => mmap(k, a),
            bsd::SYS_munmap => {
                let [start, size, ..] = a.x;
                if size == 0 || !start.is_multiple_of(crate::arm::page_size()) {
                    return Err(libc::EINVAL);
                }
                crate::space::page_range(start, size).ok_or(libc::EINVAL)?;
                k.space().unmap(start, size);
                Ok((0, 0))
            }
            bsd::SYS_mprotect => {
                if !a.x[0].is_multiple_of(crate::arm::page_size()) {
                    return Err(libc::EINVAL);
                }
                crate::space::page_range(a.x[0], a.x[1]).ok_or(libc::EINVAL)?;
                k.space()
                    .protect(a.x[0], a.x[1], prot_from_bits(a.int(2)))
                    .map_err(|_| libc::ENOMEM)?;
                Ok((0, 0))
            }
            // Other advice only lets the kernel discard contents, which
            // keeping them satisfies.
            bsd::SYS_madvise if a.int(2) == MADV_ZERO => match k.space().zero(a.x[0], a.x[1]) {
                Ok(()) => Ok((0, 0)),
                Err(Fault::Unmapped(_)) => Err(libc::ENOMEM),
                Err(_) => Err(libc::EINVAL),
            },
            bsd::SYS_madvise => Ok((0, 0)),
            bsd::SYS_mlock => wire(k, a.x[0], a.x[1], true),
            bsd::SYS_semctl => crate::sysv::semctl(k, a),
            bsd::SYS_shmat => crate::sysv::shmat(k, a),
            bsd::SYS_shmdt => crate::sysv::shmdt(k, a),
            bsd::SYS_persona => persona(k, a),
            bsd::SYS_proc_rlimit_control => proc_rlimit_control(k, a),
            bsd::SYS_kevent => kevent(k, a),
            // Only processes Rosetta translates have it; the guest is native.
            bsd::SYS_crossarch_trap => Err(libc::ENOTSUP),
            bsd::SYS_munlock => wire(k, a.x[0], a.x[1], false),
            // No mapping writes back to a file (writable MAP_SHARED is refused), so
            // there is nothing to flush; what is left is xnu's ENOMEM for a hole.
            bsd::SYS_msync | bsd::SYS_msync_nocancel => {
                let (start, len) = (a.x[0], a.x[1]);
                if start % crate::arm::page_size() != 0 {
                    return Err(libc::EINVAL);
                }
                let end = start.checked_add(len).ok_or(libc::EINVAL)?;
                if k.space().covers(start, end) {
                    Ok((0, 0))
                } else {
                    Err(libc::ENOMEM)
                }
            }
            bsd::SYS_sigaction => crate::signal::sigaction(k, a),
            bsd::SYS_sigprocmask | bsd::SYS___pthread_sigmask => crate::signal::sigprocmask(k, a),
            bsd::SYS_sigaltstack => crate::signal::sigaltstack(k, a),
            bsd::SYS_sigreturn => crate::signal::sigreturn(k, a),
            bsd::SYS_sigsuspend | bsd::SYS_sigsuspend_nocancel => crate::signal::sigsuspend(k, a),
            bsd::SYS___pthread_kill => crate::suspend::pthread_kill(k, a.int(0) as u32, a.int(1)),
            // Nothing marks a thread canceled (`__pthread_markcancel` is not
            // implemented), so the test finds no cancellation pending.
            bsd::SYS___pthread_canceled => match a.int(0) {
                PTHREAD_CANCEL_TEST => Err(libc::EINVAL),
                PTHREAD_CANCEL_ENABLE | PTHREAD_CANCEL_DISABLE => Ok((0, 0)),
                _ => Err(libc::EINVAL),
            },
            bsd::SYS___mac_syscall => crate::mac::dispatch(k, a),
            bsd::SYS_kdebug_typefilter | bsd::SYS_kdebug_trace_string | bsd::SYS_kdebug_trace64 => {
                Err(libc::ENOTSUP)
            }
            _ => {
                eprintln!("[hv] unimplemented syscall {}", names::bsd(number));
                Err(libc::ENOSYS)
            }
        }
    }
}

fn as_bytes<T>(v: &T) -> &[u8] {
    // SAFETY: plain-old-data host structures, read as their bytes.
    unsafe { core::slice::from_raw_parts((v as *const T).cast(), size_of::<T>()) }
}

fn fcntl(k: &mut Kernel, a: &Args) -> SysResult {
    /// `struct fsignatures`, whose `fs_blob_start` is a file offset for these commands.
    const FSIGNATURES_SIZE: usize = 56;
    /// `struct fchecklv`; its message pointer is replaced by null.
    const FCHECKLV_SIZE: usize = 24;
    const FCHECKLV_MESSAGE: usize = 16;
    let (fd, cmd) = (a.int(0), a.int(1));
    // SAFETY: as in `bsd_call`.
    unsafe {
        match cmd {
            libc::F_GETPATH => {
                let mut buf = [0u8; MAXPATHLEN];
                host(i64::from(libc::fcntl(fd, cmd, buf.as_mut_ptr())))?;
                let len = buf.iter().position(|&b| b == 0).unwrap_or(MAXPATHLEN - 1) + 1;
                copy_out(k, a.x[2], &buf[..len])?;
                Ok((0, 0))
            }
            F_ADDFILESIGS_RETURN | F_ADDFILESIGS => {
                let mut s = copy_in(k, a.x[2], FSIGNATURES_SIZE)?;
                let r = host(i64::from(libc::fcntl(fd, cmd, s.as_mut_ptr())))?;
                copy_out(k, a.x[2], &s)?;
                Ok(r)
            }
            F_RDADVISE => {
                let mut advice = copy_in(k, a.x[2], RADVISORY_SIZE)?;
                host(i64::from(libc::fcntl(fd, cmd, advice.as_mut_ptr())))
            }
            F_CHECK_LV => {
                let mut s = copy_in(k, a.x[2], FCHECKLV_SIZE)?;
                s[FCHECKLV_MESSAGE..].fill(0);
                host(i64::from(libc::fcntl(fd, cmd, s.as_mut_ptr())))
            }
            libc::F_GETFD
            | libc::F_SETFD
            | libc::F_GETFL
            | libc::F_SETFL
            | libc::F_DUPFD
            | libc::F_DUPFD_CLOEXEC
            | libc::F_RDAHEAD
            | libc::F_NOCACHE
            | libc::F_FULLFSYNC
            | F_ADDSIGS
            | libc::F_SETNOSIGPIPE
            | libc::F_GETNOSIGPIPE
            | F_GETPROTECTIONCLASS => host(i64::from(libc::fcntl(fd, cmd, a.x[2] as libc::c_int))),
            _ => {
                eprintln!("[hv] unimplemented fcntl command {cmd}");
                Err(libc::EINVAL)
            }
        }
    }
}

/// A record-oriented socket must send its whole message in one call.
pub(crate) fn write_length(fd: i32, len: u64, capacity: usize) -> Result<usize, i32> {
    if len <= capacity as u64 {
        return Ok(len as usize);
    }
    let mut kind = 0i32;
    let mut size = size_of::<i32>() as libc::socklen_t;
    // SAFETY: the two output pointers name local values of the requested sizes.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut kind as *mut i32).cast(),
            &mut size,
        )
    };
    if rc == 0 && kind != libc::SOCK_STREAM {
        return Err(libc::EMSGSIZE);
    }
    Ok(capacity)
}

/// `writev(fd, iov, count)`: the guest's buffers are bounced, and the host
/// call made with an `iovec` array naming them, so the write stays one call.
fn writev(k: &mut Kernel, fd: i32, iov: u64, count: u64) -> SysResult {
    let count = usize::try_from(count).map_err(|_| libc::EINVAL)?;
    if count == 0 || count > IOV_MAX {
        return Err(libc::EINVAL);
    }
    let raw = copy_in(k, iov, count * IOVEC_SIZE)?;
    let mut total = 0usize;
    let mut buffers = Vec::with_capacity(count);
    for entry in raw.chunks(IOVEC_SIZE) {
        let base = u64::from_le_bytes(entry[..8].try_into().unwrap());
        let requested = u64::from_le_bytes(entry[8..].try_into().unwrap());
        let len = write_length(fd, requested, MAX_BOUNCE - total)?;
        total += len;
        buffers.push(copy_in(k, base, len)?);
        if len as u64 != requested {
            break;
        }
    }
    let host_iov: Vec<libc::iovec> = buffers
        .iter()
        .map(|b| libc::iovec {
            iov_base: b.as_ptr().cast_mut().cast(),
            iov_len: b.len(),
        })
        .collect();
    crate::workq::blocking(k, |_| {
        // SAFETY: every iovec names a live bounce buffer of its length.
        host(unsafe { libc::writev(fd, host_iov.as_ptr(), host_iov.len() as i32) } as i64)
    })
}

/// `struct msghdr` for 64-bit callers: name, namelen, iov, iovlen,
/// control, controllen, flags.
const MSGHDR_SIZE: usize = 48;
const MSG_NAMELEN: usize = 8;
const MSG_IOV: usize = 16;
const MSG_IOVLEN: usize = 24;
const MSG_CONTROL: usize = 32;
const MSG_CONTROLLEN: usize = 40;
const MSG_FLAGS: usize = 44;

/// `sendmsg`/`recvmsg(fd, msg, flags)`: the name, every iovec and the
/// control buffer are bounced. Translate descriptors carried in `SCM_RIGHTS`.
fn message(k: &mut Kernel, fd: i32, msg: u64, flags: i32, receive: bool) -> SysResult {
    let hdr = copy_in(k, msg, MSGHDR_SIZE)?;
    let u64_at = |at: usize| u64::from_le_bytes(hdr[at..at + 8].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(hdr[at..at + 4].try_into().unwrap());
    let (name, control) = (u64_at(0), u64_at(MSG_CONTROL));
    let (iov, count) = (u64_at(MSG_IOV), u32_at(MSG_IOVLEN) as usize);
    if count > IOV_MAX {
        return Err(libc::EMSGSIZE);
    }
    let bounce = |k: &mut Kernel, at: u64, len: usize| -> Result<Vec<u8>, i32> {
        if at == 0 || len == 0 {
            Ok(Vec::new())
        } else if receive {
            out_buffer(len as u64)
        } else {
            copy_in(k, at, len)
        }
    };
    let mut name_buf = bounce(k, name, u32_at(MSG_NAMELEN) as usize)?;
    let mut control_buf = bounce(k, control, u32_at(MSG_CONTROLLEN) as usize)?;
    let raw = copy_in(k, iov, count * IOVEC_SIZE)?;
    let mut guest_iov = Vec::with_capacity(count);
    let mut buffers = Vec::with_capacity(count);
    let mut total = 0usize;
    for entry in raw.chunks(IOVEC_SIZE) {
        let base = u64::from_le_bytes(entry[..8].try_into().unwrap());
        let requested = u64::from_le_bytes(entry[8..].try_into().unwrap());
        let capacity = MAX_BOUNCE - total;
        let len = if receive {
            requested.min(capacity as u64) as usize
        } else {
            write_length(fd, requested, capacity)?
        };
        if len != 0 && base == 0 {
            return Err(libc::EFAULT);
        }
        total += len;
        guest_iov.push((base, len));
        buffers.push(bounce(k, base, len)?);
        if len as u64 != requested {
            break;
        }
    }
    let mut host_iov: Vec<libc::iovec> = buffers
        .iter_mut()
        .map(|b| libc::iovec {
            iov_base: b.as_mut_ptr().cast(),
            iov_len: b.len(),
        })
        .collect();
    let ptr_or_null = |b: &mut Vec<u8>| {
        if b.is_empty() {
            core::ptr::null_mut()
        } else {
            b.as_mut_ptr().cast()
        }
    };
    // SAFETY: zero is a valid `msghdr`; every field is set below.
    let mut host_msg: libc::msghdr = unsafe { core::mem::zeroed() };
    host_msg.msg_name = ptr_or_null(&mut name_buf);
    host_msg.msg_namelen = name_buf.len() as libc::socklen_t;
    host_msg.msg_iov = host_iov.as_mut_ptr();
    host_msg.msg_iovlen = host_iov.len() as i32;
    host_msg.msg_control = ptr_or_null(&mut control_buf);
    host_msg.msg_controllen = control_buf.len() as libc::socklen_t;
    if !receive {
        let _files = k
            .process
            .fds
            .lock()
            .unwrap()
            .rights_to_host(&mut control_buf)?;
        // SAFETY: every pointer in `host_msg` names a live bounce buffer.
        return host(unsafe { libc::sendmsg(fd, &host_msg, flags) } as i64);
    }
    // SAFETY: as above.
    let n = host(unsafe { libc::recvmsg(fd, &mut host_msg, flags) } as i64)?;
    let mut left = n.0 as usize;
    for ((base, len), buf) in guest_iov.iter().zip(&buffers) {
        let done = left.min(*len);
        if done > 0 {
            copy_out(k, *base, &buf[..done])?;
        }
        left -= done;
    }
    let namelen = (host_msg.msg_namelen as usize).min(name_buf.len());
    let controllen = (host_msg.msg_controllen as usize).min(control_buf.len());
    k.process.fds.lock().unwrap().install_rights(
        &mut control_buf[..controllen],
        flags & MSG_CMSG_CLOEXEC != 0,
    )?;
    if namelen > 0 {
        copy_out(k, name, &name_buf[..namelen])?;
    }
    if controllen > 0 {
        copy_out(k, control, &control_buf[..controllen])?;
    }
    copy_out(k, msg + MSG_NAMELEN as u64, &(namelen as u32).to_le_bytes())?;
    copy_out(
        k,
        msg + MSG_CONTROLLEN as u64,
        &(controllen as u32).to_le_bytes(),
    )?;
    copy_out(k, msg + MSG_FLAGS as u64, &host_msg.msg_flags.to_le_bytes())?;
    Ok(n)
}

/// Run a host sysctl with bounced old/new buffers and the guest's `oldlenp`.
fn sysctl_common(
    k: &mut Kernel,
    oldp: u64,
    oldlenp: u64,
    newp: u64,
    newlen: u64,
    call: impl FnOnce(*mut libc::c_void, *mut usize, *mut libc::c_void, usize) -> i32,
) -> SysResult {
    let mut oldlen = if oldp != 0 && oldlenp != 0 {
        k.space()
            .read_u64(oldlenp)
            .map_err(|_| libc::EFAULT)?
            .min(MAX_BOUNCE as u64) as usize
    } else {
        0
    };
    let mut old = out_buffer(oldlen as u64)?;
    let mut new = if newp != 0 {
        copy_in(k, newp, newlen as usize)?
    } else {
        Vec::new()
    };
    let r = call(
        if oldp != 0 {
            old.as_mut_ptr().cast()
        } else {
            core::ptr::null_mut()
        },
        if oldlenp != 0 {
            &mut oldlen
        } else {
            core::ptr::null_mut()
        },
        if newp != 0 {
            new.as_mut_ptr().cast()
        } else {
            core::ptr::null_mut()
        },
        new.len(),
    );
    let errno = (r == -1).then(host_errno);
    // ENOMEM still reports the needed length.
    if oldlenp != 0 {
        copy_out(k, oldlenp, &(oldlen as u64).to_le_bytes())?;
    }
    if let Some(e) = errno {
        return Err(e);
    }
    if oldp != 0 {
        copy_out(k, oldp, &old[..oldlen.min(old.len())])?;
    }
    Ok((0, 0))
}

fn sysctl(k: &mut Kernel, a: &Args) -> SysResult {
    const CTL_MAXNAME: u64 = 12;
    let namelen = a.x[1];
    if namelen > CTL_MAXNAME {
        return Err(libc::EINVAL);
    }
    let raw = copy_in(k, a.x[0], namelen as usize * 4)?;
    let mut name: Vec<libc::c_int> = raw
        .chunks(4)
        .map(|c| i32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    if let Some(own) = HvSysctl::ALL.iter().find(|s| name == s.oid()) {
        return own.call(k, a.x[2], a.x[3], a.x[4], a.x[5]);
    }
    if name == SYSCTL_NAME2OID && a.x[4] != 0 {
        let wanted = copy_in(k, a.x[4], a.x[5] as usize)?;
        let wanted = wanted.strip_suffix(&[0]).unwrap_or(&wanted);
        if let Some(own) = HvSysctl::named(wanted) {
            let oid: Vec<u8> = own.oid().iter().flat_map(|c| c.to_le_bytes()).collect();
            return copy_old(k, a.x[2], a.x[3], &oid);
        }
    }
    if name.first() == Some(&libc::CTL_KERN) && name.get(1) == Some(&libc::KERN_USRSTACK64) {
        eprintln!("[hv] FIXME: kern.usrstack64 reports the host's stack");
    }
    // SAFETY: all pointers are bounce buffers sized as passed.
    sysctl_common(k, a.x[2], a.x[3], a.x[4], a.x[5], |o, ol, n, nl| unsafe {
        libc::sysctl(name.as_mut_ptr(), name.len() as u32, o, ol, n, nl)
    })
}

fn sysctlbyname(k: &mut Kernel, a: &Args) -> SysResult {
    let name = copy_in(k, a.x[0], a.x[1] as usize)?;
    if let Some(own) = HvSysctl::named(&name) {
        return own.call(k, a.x[2], a.x[3], a.x[4], a.x[5]);
    }
    let name = CString::new(name).map_err(|_| libc::EINVAL)?;
    // SAFETY: all pointers are bounce buffers sized as passed.
    sysctl_common(k, a.x[2], a.x[3], a.x[4], a.x[5], |o, ol, n, nl| unsafe {
        libc::sysctlbyname(name.as_ptr(), o, ol, n, nl)
    })
}

/// `sysctl.name2oid`, through which libc's `sysctlbyname` looks a name up.
const SYSCTL_NAME2OID: [libc::c_int; 2] = [0, 3];
/// A top-level number past xnu's `CTL_MAXID`, so no host sysctl can share it.
const CTL_ROSEMARY: libc::c_int = 0x100;
const ROSEMARY_HV: libc::c_int = 1;

/// The sysctls only this kernel has, each by its last OID component.
#[derive(Clone, Copy)]
enum HvSysctl {
    Tso = 1,
    PageSize = 2,
}

impl HvSysctl {
    const ALL: [HvSysctl; 2] = [HvSysctl::Tso, HvSysctl::PageSize];

    fn name(self) -> &'static CStr {
        match self {
            HvSysctl::Tso => starnix::ordering::HV_TSO_SYSCTL,
            HvSysctl::PageSize => starnix::system::HV_PAGE_SIZE_SYSCTL,
        }
    }

    fn named(name: &[u8]) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name().to_bytes() == name)
    }

    fn oid(self) -> [libc::c_int; 3] {
        [CTL_ROSEMARY, ROSEMARY_HV, self as libc::c_int]
    }

    fn call(self, k: &mut Kernel, oldp: u64, oldlenp: u64, newp: u64, newlen: u64) -> SysResult {
        match self {
            HvSysctl::Tso => tso_sysctl(k, oldp, oldlenp, newp, newlen),
            HvSysctl::PageSize if newp != 0 => Err(libc::EPERM),
            HvSysctl::PageSize => {
                let size = crate::arm::page_size() as i32;
                copy_old(k, oldp, oldlenp, &size.to_le_bytes())
            }
        }
    }
}

/// Answer a read-only sysctl with `value`, as xnu's `SYSCTL_OUT` does.
fn copy_old(k: &mut Kernel, oldp: u64, oldlenp: u64, value: &[u8]) -> SysResult {
    if oldlenp == 0 {
        return Ok((0, 0));
    }
    let oldlen = k.space().read_u64(oldlenp).map_err(|_| libc::EFAULT)? as usize;
    copy_out(k, oldlenp, &(value.len() as u64).to_le_bytes())?;
    if oldp != 0 {
        if oldlen < value.len() {
            return Err(libc::ENOMEM);
        }
        copy_out(k, oldp, value)?;
    }
    Ok((0, 0))
}

/// `rosemary.hv.tso`: this thread's memory model, as `ACTLR_EL1.EnTSO` of its vCPU.
/// Every guest thread has its own vCPU, so this is per thread, as on Linux.
fn tso_sysctl(k: &mut Kernel, oldp: u64, oldlenp: u64, newp: u64, newlen: u64) -> SysResult {
    const INT: usize = size_of::<i32>();
    let actlr = k.vcpu.sys(sys::ACTLR_EL1);
    let current = i32::from(actlr & crate::arm::ACTLR_ENTSO != 0);
    copy_old(k, oldp, oldlenp, &current.to_le_bytes())?;
    if newp != 0 {
        if newlen as usize != INT {
            return Err(libc::EINVAL);
        }
        let new = i32::from_le_bytes(copy_in(k, newp, INT)?.try_into().unwrap());
        let actlr = match new {
            0 => actlr & !crate::arm::ACTLR_ENTSO,
            1 => actlr | crate::arm::ACTLR_ENTSO,
            _ => return Err(libc::EINVAL),
        };
        k.vcpu
            .try_set_sys(sys::ACTLR_EL1, actlr)
            .map_err(|_| libc::ENOTSUP)?;
    }
    Ok((0, 0))
}

unsafe extern "C" {
    fn fsgetpath(buf: *mut libc::c_char, size: usize, fsid: *mut libc::c_void, objid: u64)
    -> isize;
    fn csops(
        pid: libc::pid_t,
        ops: u32,
        useraddr: *mut libc::c_void,
        usersize: usize,
    ) -> libc::c_int;
    fn csops_audittoken(
        pid: libc::pid_t,
        ops: u32,
        useraddr: *mut libc::c_void,
        usersize: usize,
        token: *mut libc::c_void,
    ) -> libc::c_int;
}

fn forward_csops(k: &mut Kernel, number: u32, a: &Args) -> SysResult {
    const AUDIT_TOKEN_SIZE: usize = 32;
    let mut buf = if a.x[2] != 0 {
        copy_in(k, a.x[2], a.x[3] as usize)?
    } else {
        Vec::new()
    };
    let ptr = if a.x[2] != 0 {
        buf.as_mut_ptr().cast()
    } else {
        core::ptr::null_mut()
    };
    // SAFETY: bounce buffers sized as passed.
    let r = unsafe {
        if number == bsd::SYS_csops {
            csops(a.int(0), a.x[1] as u32, ptr, buf.len())
        } else {
            let mut token = copy_in(k, a.x[4], AUDIT_TOKEN_SIZE)?;
            csops_audittoken(
                a.int(0),
                a.x[1] as u32,
                ptr,
                buf.len(),
                token.as_mut_ptr().cast(),
            )
        }
    };
    let errno = (r == -1).then(host_errno);
    if a.x[2] != 0 {
        copy_out(k, a.x[2], &buf)?;
    }
    errno.map_or(Ok((r as u64, 0)), Err)
}

/// Choose where a new mapping of `size` bytes goes. The caller inserts it
/// under the same lock, so no other thread can take the range in between.
/// Where a new mapping of `size` bytes goes, and its size there. A fixed one keeps
/// the translation granule; one the kernel places is in user space's pages.
fn place(space: &mut GuestSpace, hint: u64, size: u64, fixed: bool) -> Result<(u64, u64), i32> {
    if fixed {
        if !hint.is_multiple_of(crate::arm::page_size()) {
            return Err(libc::EINVAL);
        }
        crate::space::page_range(hint, size).ok_or(libc::ENOMEM)?;
        space.unmap(hint, size);
        return Ok((hint, size));
    }
    let size = size
        .checked_next_multiple_of(crate::arm::USER_PAGE_SIZE)
        .ok_or(libc::ENOMEM)?;
    if hint != 0 && hint.is_multiple_of(crate::arm::USER_PAGE_SIZE) && space.hint_ok(hint, size) {
        return Ok((hint, size));
    }
    let at = space
        .find_free(size, crate::arm::USER_PAGE_SIZE, ANYWHERE_MIN)
        .ok_or(libc::ENOMEM)?;
    Ok((at, size))
}

fn mmap(k: &mut Kernel, a: &Args) -> SysResult {
    let (addr, len, prot_bits, flags, fd, off) =
        (a.x[0], a.x[1], a.int(2), a.int(3), a.int(4), a.x[5]);
    if len == 0 || off % crate::arm::page_size() != 0 {
        return Err(libc::EINVAL);
    }
    let size = len
        .checked_next_multiple_of(crate::arm::page_size())
        .ok_or(libc::ENOMEM)?;
    if size > crate::space::user_end() {
        return Err(libc::ENOMEM);
    }
    if flags & libc::MAP_FIXED != 0 {
        if !addr.is_multiple_of(crate::arm::page_size()) {
            return Err(libc::EINVAL);
        }
        crate::space::page_range(addr, size).ok_or(libc::ENOMEM)?;
    }
    let prot = prot_from_bits(prot_bits);
    if flags & libc::MAP_ANON != 0 {
        let mut space = k.space();
        let (at, size) = place(&mut space, addr, size, flags & libc::MAP_FIXED != 0)?;
        space.insert(at, size, prot, Backing::Anon);
        if flags & libc::MAP_SHARED != 0 {
            space
                .set_inherit(at, size, Inherit::Share)
                .expect("a mapping just made");
        }
        return Ok((at, 0));
    }

    if flags & libc::MAP_SHARED != 0 && prot.write {
        if shared_files_allowed() {
            return map_shared_file(k, addr, size, prot, flags, fd, off);
        }
        // Pages are copies (see `Backing::File`), so writes would never reach the file.
        eprintln!("[hv] refusing writable MAP_SHARED file mapping");
        return Err(libc::ENOTSUP);
    }
    if !is_regular_file(fd)? {
        return map_copy(k, addr, size, prot, flags, fd, off);
    }
    if flags & libc::MAP_SHARED != 0
        && !prot.exec
        && let Some(ipa) = SharedFile::find(&file_status(fd)?, off, size)
    {
        let mut space = k.space();
        let (at, size) = place(&mut space, addr, size, flags & libc::MAP_FIXED != 0)?;
        space.insert(at, size, prot, Backing::Host { ipa });
        return Ok((at, 0));
    }
    // FIXME (ACCURACY): a read-only MAP_SHARED mapping of a file no guest maps
    // writable does not see later changes to it, since its pages are copied on
    // first touch.
    let file = dup_file(fd)?;
    let mut space = k.space();
    let (at, size) = place(&mut space, addr, size, flags & libc::MAP_FIXED != 0)?;
    space.insert(
        at,
        size,
        prot,
        Backing::File {
            file,
            offset: off,
            slide: None,
        },
    );
    Ok((at, 0))
}

/// `ROSEMARY_HV_SHARED_FILES=1`: map writable `MAP_SHARED` data files into
/// stage 2 (see `PhysMemory::insert_host_file`) instead of refusing them.
fn shared_files_allowed() -> bool {
    #[static_init::dynamic]
    static ALLOWED: bool = std::env::var_os("ROSEMARY_HV_SHARED_FILES").is_some_and(|v| v == "1");
    *ALLOWED
}

/// A part of a data file in guest physical space, which every shared mapping of
/// it can use. Its host mapping is kept, so the file keeps its inode number.
struct SharedFile {
    device: libc::dev_t,
    inode: libc::ino_t,
    range: core::ops::Range<u64>,
    ipa: crate::hvf::HvIpa,
}

static SHARED_FILES: std::sync::Mutex<Vec<SharedFile>> = std::sync::Mutex::new(Vec::new());

impl SharedFile {
    /// Where `size` bytes at `off` of the file `st` describes are.
    fn find(st: &libc::stat, off: u64, size: u64) -> Option<crate::hvf::HvIpa> {
        let end = off.checked_add(size)?;
        let files = SHARED_FILES.lock().unwrap();
        let file = files.iter().find(|f| {
            (f.device, f.inode) == (st.st_dev, st.st_ino)
                && f.range.start <= off
                && end <= f.range.end
        })?;
        Some(file.ipa + (off - file.range.start))
    }
}

fn file_status(fd: i32) -> Result<libc::stat, i32> {
    // SAFETY: a zeroed `struct stat` is a valid out-buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: valid out-pointer.
    host(i64::from(unsafe { libc::fstat(fd, &mut st) }))?;
    Ok(st)
}

/// A writable shared mapping of a data file: the host maps the file and
/// stage 2 maps the host's pages, so writes reach the file and other
/// processes mapping it.
fn map_shared_file(
    k: &mut Kernel,
    addr: u64,
    size: u64,
    prot: Prot,
    flags: i32,
    fd: i32,
    off: u64,
) -> SysResult {
    use crate::phys::HOST_PAGE;
    const MACHO_MAGICS: [u32; 6] = [
        0xfeed_face,
        0xfeed_facf,
        0xcefa_edfe,
        0xcffa_edfe,
        0xcafe_babe,
        0xbeba_feca,
    ];
    let refuse = |k: &Kernel, why: &str| {
        eprintln!(
            "[hv] refusing writable MAP_SHARED file mapping: {why}; from:{}",
            k.guest_backtrace()
        );
        Err(libc::ENOTSUP)
    };
    let st = file_status(fd)?;
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        let kind = format!("not a regular file (mode {:#o})", st.st_mode & libc::S_IFMT);
        return refuse(k, &kind);
    }
    if st.st_mode & (libc::S_IXUSR | libc::S_IXGRP | libc::S_IXOTH) != 0 {
        return refuse(k, "the file is executable");
    }
    let mut magic = [0u8; 4];
    // SAFETY: four writable bytes.
    let n = unsafe { libc::pread(fd, magic.as_mut_ptr().cast(), 4, 0) };
    if n == 4 && MACHO_MAGICS.contains(&u32::from_be_bytes(magic)) {
        return refuse(k, "the file is a Mach-O image");
    }
    if !off.is_multiple_of(HOST_PAGE) {
        return refuse(k, "offset is not host-page aligned");
    }
    let host_size = size.next_multiple_of(HOST_PAGE);
    let end = off.checked_add(host_size).ok_or(libc::EINVAL)?;
    // SAFETY: a new shared mapping in our own task, kept for the guest's use.
    let host_addr = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            host_size as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            off as libc::off_t,
        )
    };
    if host_addr == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL));
    }
    let host_ptr = core::ptr::NonNull::new(host_addr.cast::<u8>()).unwrap();
    let mut space = k.space();
    let inserted = space.phys().insert_host_file(host_ptr, host_size);
    let ipa = match inserted {
        Ok(ipa) => ipa,
        Err(e) => {
            // SAFETY: the mapping made above, unused.
            unsafe { libc::munmap(host_addr, host_size as usize) };
            drop(space);
            return refuse(k, &e.to_string());
        }
    };
    SHARED_FILES.lock().unwrap().push(SharedFile {
        device: st.st_dev,
        inode: st.st_ino,
        range: off..end,
        ipa,
    });
    let (at, size) = place(&mut space, addr, size, flags & libc::MAP_FIXED != 0)?;
    // FIXME (ACCURACY): the host mapping and its stage-2 region are kept
    // after the guest unmaps it, as for other host regions.
    space.insert(at, size, prot, Backing::Host { ipa });
    if k.options().trace_syscalls {
        eprintln!("[hv] shared file mapping {fd} +{off:#x}, {size:#x} bytes at {at:#x}");
    }
    Ok((at, 0))
}

/// `mlock` and `munlock`: populate the guest's pages and wire, or unwire,
/// the host pages behind them, which is what keeps them resident.
fn wire(k: &mut Kernel, addr: u64, len: u64, lock: bool) -> SysResult {
    use crate::arm::page_size;
    let start = addr & !(page_size() - 1);
    let end = addr
        .checked_add(len)
        .ok_or(libc::EINVAL)?
        .next_multiple_of(page_size());
    let mut space = k.space();
    if !space.covers(start, end) {
        return Err(libc::ENOMEM);
    }
    for page in (start..end).step_by(page_size() as usize) {
        let ipa = space.touch(page, Access::Load).map_err(|_| libc::ENOMEM)?;
        let host = space.phys().host_ptr(ipa).ok_or(libc::ENOMEM)?;
        // SAFETY: one live pool or shared host page.
        let r = unsafe {
            if lock {
                libc::mlock(host.cast(), page_size() as usize)
            } else {
                libc::munlock(host.cast(), page_size() as usize)
            }
        };
        // Unwiring a page this range never wired is not the guest's error.
        if r != 0 && lock {
            return Err(host_errno());
        }
    }
    Ok((0, 0))
}

fn host_call(number: u32, args: &[u64; 8]) -> SysResult {
    // SAFETY: callers pass only scalars and pointers to live host buffers
    // of the sizes the call uses.
    unsafe { crate::sync::host_syscall(number, args) }.map(|r| (r, 0))
}

/// `persona(op, flags, info, ids, &idlen, path)`, for the operations that
/// read the calling process's persona or a persona's info.
fn persona(k: &mut Kernel, a: &Args) -> SysResult {
    const PERSONA_OP_GET: u64 = 4;
    const PERSONA_OP_INFO: u64 = 5;
    const PERSONA_OP_PIDINFO: u64 = 6;
    /// `struct kpersona_info` by version; v2 adds `persona_uid`.
    const PERSONA_INFO_V1: u32 = 1;
    const PERSONA_INFO_V2: u32 = 2;
    const KPERSONA_INFO_V1_SIZE: usize = 344;
    const KPERSONA_INFO_V2_SIZE: usize = 348;
    const UID_SIZE: usize = 4;
    /// More ids than any persona operation returns.
    const MAX_IDS: u64 = 128;
    let (op, info, ids, idlen_ptr) = (a.x[0], a.x[2], a.x[3], a.x[4]);
    if !matches!(op, PERSONA_OP_GET | PERSONA_OP_INFO | PERSONA_OP_PIDINFO) {
        eprintln!("[hv] unimplemented persona operation {op}");
        return Err(libc::ENOTSUP);
    }
    let idlen = u64::from_le_bytes(copy_in(k, idlen_ptr, 8)?.try_into().unwrap());
    if idlen == 0 || idlen > MAX_IDS {
        return Err(libc::EINVAL);
    }
    let mut id_buf = copy_in(k, ids, idlen as usize * UID_SIZE)?;
    let mut host_idlen = idlen;
    let mut info_buf = Vec::new();
    if op != PERSONA_OP_GET {
        let version = u32::from_le_bytes(copy_in(k, info, 4)?.try_into().unwrap());
        let size = match version {
            PERSONA_INFO_V1 => KPERSONA_INFO_V1_SIZE,
            PERSONA_INFO_V2 => KPERSONA_INFO_V2_SIZE,
            _ => return Err(libc::EINVAL),
        };
        info_buf = copy_in(k, info, size)?;
    }
    let host = [
        op,
        a.x[1],
        if info_buf.is_empty() {
            0
        } else {
            info_buf.as_mut_ptr() as u64
        },
        id_buf.as_mut_ptr() as u64,
        &raw mut host_idlen as u64,
        0,
        0,
        0,
    ];
    let r = host_call(bsd::SYS_persona, &host)?;
    let n = host_idlen.min(idlen) as usize * UID_SIZE;
    copy_out(k, ids, &id_buf[..n])?;
    copy_out(k, idlen_ptr, &host_idlen.to_le_bytes())?;
    if !info_buf.is_empty() {
        copy_out(k, info, &info_buf)?;
    }
    Ok(r)
}

/// `proc_rlimit_control(pid, flavor, arg)`: `arg` is a pointer only for the
/// wakeups monitor, whose `{flags, rate}` goes both ways.
fn proc_rlimit_control(k: &mut Kernel, a: &Args) -> SysResult {
    const RLIMIT_WAKEUPS_MONITOR: u64 = 1;
    const WAKEUPMON_SIZE: usize = 8;
    if a.x[1] != RLIMIT_WAKEUPS_MONITOR {
        return host_call(bsd::SYS_proc_rlimit_control, &a.x);
    }
    let mut monitor = copy_in(k, a.x[2], WAKEUPMON_SIZE)?;
    let mut host = a.x;
    host[2] = monitor.as_mut_ptr() as u64;
    let r = host_call(bsd::SYS_proc_rlimit_control, &host)?;
    copy_out(k, a.x[2], &monitor)?;
    Ok(r)
}

/// `kevent(kq, changelist, nchanges, eventlist, nevents, timeout)` on a
/// host kqueue. A `struct kevent` carries no pointer the kernel follows.
fn kevent(k: &mut Kernel, a: &Args) -> SysResult {
    const KEVENT_SIZE: usize = 32;
    let (nchanges, nevents) = (a.int(2), a.int(4));
    if !(0..=crate::kevent::MAX_EVENTS as i32).contains(&nchanges)
        || !(0..=crate::kevent::MAX_EVENTS as i32).contains(&nevents)
    {
        return Err(libc::EINVAL);
    }
    let mut changes = copy_in(k, a.x[1], nchanges as usize * KEVENT_SIZE)?;
    let mut events = vec![0u8; nevents as usize * KEVENT_SIZE];
    let mut timeout = if a.x[5] != 0 {
        copy_in(k, a.x[5], size_of::<libc::timespec>())?
    } else {
        Vec::new()
    };
    let _files = k
        .process
        .fds
        .lock()
        .unwrap()
        .knotes_to_host(&mut changes, KEVENT_SIZE)?;
    let mut host = a.x;
    host[1] = changes.as_mut_ptr() as u64;
    host[3] = events.as_mut_ptr() as u64;
    host[5] = if timeout.is_empty() {
        0
    } else {
        timeout.as_mut_ptr() as u64
    };
    let r = if nevents > 0 {
        crate::workq::blocking(k, |_| host_call(bsd::SYS_kevent, &host))
    } else {
        host_call(bsd::SYS_kevent, &host)
    }?;
    let events = &mut events[..r.0 as usize * KEVENT_SIZE];
    k.process
        .fds
        .lock()
        .unwrap()
        .knotes_to_guest(events, KEVENT_SIZE);
    copy_out(k, a.x[3], events)?;
    Ok(r)
}

fn is_regular_file(fd: i32) -> Result<bool, i32> {
    // SAFETY: valid out-pointer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    host(i64::from(unsafe { libc::fstat(fd, &mut st) }))?;
    Ok(st.st_mode & libc::S_IFMT == libc::S_IFREG)
}

/// Map what a descriptor that cannot be read at an offset (a POSIX shared
/// memory object) holds, as a copy taken now.
///
/// FIXME (ACCURACY): a read-only `MAP_SHARED` mapping does not see later
/// writes through other mappings of the object.
fn map_copy(
    k: &mut Kernel,
    addr: u64,
    size: u64,
    prot: Prot,
    flags: i32,
    fd: i32,
    off: u64,
) -> SysResult {
    // SAFETY: a new read-only host mapping, unmapped below.
    let host_map = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            size as usize,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            off as i64,
        )
    };
    if host_map == libc::MAP_FAILED {
        return Err(host_errno());
    }
    // SAFETY: the mapping holds `size` readable bytes.
    let data = unsafe { core::slice::from_raw_parts(host_map.cast::<u8>(), size as usize) };
    let mut space = k.space();
    let placed = place(&mut space, addr, size, flags & libc::MAP_FIXED != 0);
    let result = placed.and_then(|(at, mapped)| {
        space.insert(at, mapped, prot, Backing::Anon);
        space
            .copy_out(at, data, Access::Load)
            .map(|()| (at, 0))
            .map_err(|_| libc::ENOMEM)
    });
    // SAFETY: unmapping the mapping made above.
    unsafe { libc::munmap(host_map, size as usize) };
    result
}

/// `shared_region_map_and_slide_2_np`: map the shared cache's files where
/// dyld asks, rebasing their pointers by each file's slide as pages populate.
fn shared_region_map(k: &mut Kernel, a: &Args) -> SysResult {
    /// `struct shared_file_np`: fd, mapping count, slide.
    const FILE_SIZE: usize = 12;
    /// `struct shared_file_mapping_slide_np`.
    const MAPPING_SIZE: usize = 48;
    const PROT_MASK: i32 = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
    /// Where xnu puts the region, and so the address caches are linked at.
    const SHARED_REGION_BASE_ARM64: u64 = 0x1_8000_0000;
    // Held throughout, so a second caller sees the region mapped or not at all.
    let shared_region = k.process.clone();
    let mut shared_region = shared_region.shared_region.lock().unwrap();
    if shared_region.is_some() {
        return Err(libc::EEXIST);
    }
    let (files_count, mappings_count) = (a.x[0] as usize, a.x[2] as usize);
    let files = copy_in(k, a.x[1], files_count * FILE_SIZE)?;
    let mappings = copy_in(k, a.x[3], mappings_count * MAPPING_SIZE)?;
    let word = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let half = |b: &[u8], o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());

    // Map every file first: the slide info is read from the region just mapped.
    let mut next = 0usize;
    let mut base = None;
    // What dyld mapped, which a spawned process is handed as it is.
    let mut extent = (u64::MAX, 0);
    let mut slid = Vec::new();
    let mut region_slide = None;
    for f in files.chunks(FILE_SIZE) {
        let (fd, count, file_slide) = (
            half(f, 0) as i32,
            half(f, 4) as usize,
            u64::from(half(f, 8)),
        );
        // dyld sets the slide on the first file only; the whole region moves
        // by it, from this kernel's base for the region rather than xnu's.
        // dyld asks where the cache landed afterwards.
        let slide = *region_slide
            .get_or_insert(file_slide + (SHARED_REGION_BASE - SHARED_REGION_BASE_ARM64));
        if fd == -1 {
            // No file: dyld's dynamic data, copied from its memory at the "file offset".
            for m in mappings.chunks(MAPPING_SIZE).skip(next).take(count) {
                let (address, size, source) = (word(m, 0), word(m, 8), word(m, 16));
                let prot = prot_from_bits(half(m, 44) as i32 & PROT_MASK);
                let data = copy_in(k, source, size as usize)?;
                let at = address + slide;
                base.get_or_insert(at);
                extent = (extent.0.min(at), extent.1.max(at + size));
                k.space().unmap(at, size);
                k.space().insert(at, size, prot, Backing::Anon);
                k.space()
                    .copy_out(at, &data, Access::Load)
                    .map_err(|_| libc::ENOMEM)?;
            }
            next += count;
            continue;
        }
        let host_fd = k.process.fds.lock().unwrap().file(fd)?;
        let file = dup_file(host_fd.raw())?;
        for m in mappings.chunks(MAPPING_SIZE).skip(next).take(count) {
            let (address, size, offset) = (word(m, 0), word(m, 8), word(m, 16));
            let (slide_size, slide_start) = (word(m, 24), word(m, 32));
            let prot = prot_from_bits(half(m, 44) as i32 & PROT_MASK);
            let at = address + slide;
            base.get_or_insert(at);
            extent = (extent.0.min(at), extent.1.max(at + size));
            k.space().unmap(at, size);
            k.space().insert(
                at,
                size,
                prot,
                Backing::File {
                    file: file.clone(),
                    offset,
                    slide: None,
                },
            );
            if slide_size != 0 {
                slid.push((
                    at,
                    size,
                    prot,
                    file.clone(),
                    offset,
                    slide,
                    slide_start,
                    slide_size,
                ));
            }
        }
        next += count;
    }
    if next != mappings_count {
        return Err(libc::EINVAL);
    }
    for (at, size, prot, file, offset, slide, slide_start, slide_size) in slid {
        // An unslid address inside the cache's own mappings.
        let slide_start = slide_start + slide;
        let bytes = copy_in(k, slide_start, slide_size as usize).inspect_err(|_| {
            eprintln!("[hv] shared cache slide info unreadable at {slide_start:#x}+{slide_size:#x} (slide {slide:#x})");
        })?;
        let info = crate::slide::SlideInfo::parse(&bytes, slide, offset).map_err(|e| {
            eprintln!("[hv] shared cache slide info rejected: {e:?}");
            libc::EINVAL
        })?;
        k.space().unmap(at, size);
        k.space().insert(
            at,
            size,
            prot,
            Backing::File {
                file,
                offset,
                slide: Some(std::sync::Arc::new(info)),
            },
        );
    }
    if k.options().trace_syscalls {
        eprintln!("[hv] shared cache mapped, base {base:x?}");
    }
    *shared_region = base.map(|base| crate::kernel::SharedRegion {
        base,
        start: extent.0,
        end: extent.1,
    });
    Ok((0, 0))
}

/// Keep the guest's descriptor's file open for the mapping's lifetime. Every
/// mapping of one file shares one host descriptor, as xnu's share one vnode
/// reference and no descriptor at all.
fn dup_file(fd: i32) -> Result<std::sync::Arc<std::fs::File>, i32> {
    use std::collections::HashMap;
    use std::os::fd::FromRawFd;
    use std::sync::{Arc, Mutex, Weak};

    static MAPPED: Mutex<Option<HashMap<(i32, u64), Weak<std::fs::File>>>> = Mutex::new(None);

    // SAFETY: a zeroed `struct stat` is a valid out-buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::fstat(fd, &mut st) } == -1 {
        return Err(host_errno());
    }
    let key = (st.st_dev, st.st_ino);
    let mut mapped = MAPPED.lock().unwrap_or_else(|e| e.into_inner());
    let mapped = mapped.get_or_insert_with(HashMap::new);
    if let Some(file) = mapped.get(&key).and_then(Weak::upgrade) {
        return Ok(file);
    }
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` returns a new descriptor we own, or -1.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup == -1 {
        return Err(host_errno());
    }
    // SAFETY: `dup` is a fresh descriptor owned by nothing else.
    let file = Arc::new(unsafe { std::fs::File::from_raw_fd(dup) });
    mapped.retain(|_, file| file.strong_count() > 0);
    mapped.insert(key, Arc::downgrade(&file));
    Ok(file)
}

/// What a VM trap on a task not the caller's returns: for another guest process's,
/// that the caller is to send the request as a message, as xnu does.
fn other_task(k: &Kernel, port: u64) -> u64 {
    match crate::task_port::pid_of(k, port as u32) {
        Some(_) => MACH_SEND_INVALID_DEST,
        None => KERN_INVALID_ARGUMENT,
    }
}

fn mach_trap(k: &mut Kernel, trap: u32, a: &Args) -> u64 {
    // SAFETY: host Mach calls on the companion's own task, which is the guest's task.
    unsafe {
        let task_self = u64::from(mach_task_self_);
        match trap {
            mach::task_self_trap => task_self,
            mach::thread_self_trap => u64::from(mach_thread_self()),
            mach::host_self_trap => u64::from(mach_host_self()),
            mach::mach_reply_port => u64::from(mach_reply_port()),
            // (target, *address, size, flags)
            mach::_kernelrpc_mach_vm_allocate_trap => {
                if a.x[0] != task_self {
                    return other_task(k, a.x[0]);
                }
                vm_map_trap(k, a.x[1], a.x[2], 0, a.x[3], Prot::RW)
            }
            mach::_kernelrpc_mach_vm_deallocate_trap => {
                if a.x[0] != task_self {
                    return other_task(k, a.x[0]);
                }
                crate::vm::deallocate(k, a.x[1], a.x[2]);
                KERN_SUCCESS
            }
            mach::_kernelrpc_mach_port_deallocate_trap => {
                let kr = mach_port_deallocate(a.x[0] as u32, a.x[1] as u32);
                crate::iokit::forget_if_gone(a.x[1] as u32);
                u64::from(kr as u32)
            }
            mach::_kernelrpc_mach_port_mod_refs_trap => {
                let kr =
                    mach_port_mod_refs(a.x[0] as u32, a.x[1] as u32, a.x[2] as u32, a.x[3] as i32);
                crate::iokit::forget_if_gone(a.x[1] as u32);
                u64::from(kr as u32)
            }
            // (target, *address, size, mask, flags, cur_protection)
            mach::_kernelrpc_mach_vm_map_trap => {
                if a.x[0] != task_self {
                    return other_task(k, a.x[0]);
                }
                let prot = crate::vm::prot_from_bits(a.int(5));
                vm_map_trap(k, a.x[1], a.x[2], a.x[3], a.x[4], prot)
            }
            // (target, address, size, set_maximum, new_protection)
            // (target, address, control, *state)
            mach::_kernelrpc_mach_vm_purgable_control_trap => {
                if a.x[0] != task_self {
                    return other_task(k, a.x[0]);
                }
                let Ok(state) = copy_in(k, a.x[3], 4) else {
                    return KERN_INVALID_ADDRESS;
                };
                let state = u32::from_le_bytes(state.try_into().unwrap());
                match crate::vm::purgable_control(k, a.x[1], a.int(2) as u32, state) {
                    Ok(state) if copy_out(k, a.x[3], &state.to_le_bytes()).is_ok() => KERN_SUCCESS,
                    Ok(_) => KERN_INVALID_ADDRESS,
                    Err(kr) => u64::from(kr),
                }
            }
            mach::_kernelrpc_mach_vm_protect_trap => {
                if a.x[0] != task_self {
                    return other_task(k, a.x[0]);
                }
                match crate::vm::protect(k, a.x[1], a.x[2], a.x[3] != 0, a.int(4)) {
                    Ok(()) => KERN_SUCCESS,
                    Err(kr) => u64::from(kr),
                }
            }
            mach::_kernelrpc_mach_port_construct_trap => port_construct(k, a),
            mach::mach_msg2_trap => crate::workq::blocking(k, |k| crate::mach_msg::trap(k, &a.x)),
            mach::_kernelrpc_mach_port_destruct_trap => {
                let kr = mach_port_destruct(a.x[0] as u32, a.x[1] as u32, a.x[2] as i32, a.x[3]);
                crate::iokit::forget_if_gone(a.x[1] as u32);
                u64::from(kr as u32)
            }
            mach::_kernelrpc_mach_port_allocate_trap => {
                let mut name = 0u32;
                let kr = mach_port_allocate(a.x[0] as u32, a.x[1] as u32, &mut name);
                if kr == 0 && copy_out(k, a.x[2], &name.to_le_bytes()).is_err() {
                    return KERN_INVALID_ADDRESS;
                }
                u64::from(kr as u32)
            }
            mach::_kernelrpc_mach_port_insert_right_trap => u64::from(mach_port_insert_right(
                a.x[0] as u32,
                a.x[1] as u32,
                a.x[2] as u32,
                a.x[3] as u32,
            ) as u32),
            mach::_kernelrpc_mach_port_guard_trap => {
                u64::from(
                    mach_port_guard(a.x[0] as u32, a.x[1] as u32, a.x[2], a.x[3] as i32) as u32,
                )
            }
            mach::_kernelrpc_mach_port_unguard_trap => {
                u64::from(mach_port_unguard(a.x[0] as u32, a.x[1] as u32, a.x[2]) as u32)
            }
            mach::pid_for_task => {
                let (port, mut pid) = (a.x[0] as u32, -1);
                let kr = match crate::task_port::pid_of(k, port) {
                    Some(guest) => {
                        pid = guest;
                        KERN_SUCCESS
                    }
                    None => u64::from(pid_for_task(port, &mut pid) as u32),
                };
                if copy_out(k, a.x[1], &pid.to_le_bytes()).is_err() {
                    return KERN_INVALID_ADDRESS;
                }
                kr
            }
            mach::mach_timebase_info_trap => {
                let mut tb = [0u32; 2];
                mach_timebase_info(&mut tb);
                if copy_out(k, a.x[0], as_bytes(&tb)).is_err() {
                    return KERN_INVALID_ADDRESS;
                }
                KERN_SUCCESS
            }
            mach::iokit_user_client_trap => crate::iokit::user_client_trap(k, &a.x),
            // (target, *bytes_reclaimed, *next_sample)
            mach::mach_vm_reclaim_update_kernel_accounting_trap => {
                if a.x[0] != task_self {
                    return MACH_SEND_INVALID_DEST;
                }
                if a.x[1] == 0 || a.x[2] == 0 {
                    return KERN_INVALID_ARGUMENT;
                }
                match crate::reclaim::update_accounting(k) {
                    Ok((bytes, next)) => {
                        // xnu ignores a failed copyout here.
                        let _ = copy_out(k, a.x[1], &bytes.to_le_bytes());
                        let _ = copy_out(k, a.x[2], &next.to_le_bytes());
                        KERN_SUCCESS
                    }
                    Err(kr) => u64::from(kr),
                }
            }
            _ => {
                eprintln!("[hv] unimplemented mach trap {}", names::mach(trap));
                MACH_SEND_INVALID_DEST
            }
        }
    }
}

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_thread_self() -> u32;
    fn mach_host_self() -> u32;
    /// Fills `{numer, denom}`.
    fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn mach_reply_port() -> u32;
    fn pid_for_task(task: u32, pid: *mut i32) -> i32;
    fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
    fn mach_port_construct(task: u32, options: *mut u8, context: u64, name: *mut u32) -> i32;
    fn mach_port_destruct(task: u32, name: u32, srdelta: i32, guard: u64) -> i32;
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    fn mach_port_insert_right(task: u32, name: u32, poly: u32, poly_poly: u32) -> i32;
    fn mach_port_guard(task: u32, name: u32, guard: u64, strict: i32) -> i32;
    fn mach_port_unguard(task: u32, name: u32, guard: u64) -> i32;
}

/// `mach_port_construct`, with the guest's `mach_port_options_t` bounced.
fn port_construct(k: &mut Kernel, a: &Args) -> u64 {
    /// `sizeof(mach_port_options_t)`: flags, limits, then a 16-byte union.
    const OPTIONS_SIZE: usize = 24;
    /// `MPO_SERVICE_PORT`: the union then holds a pointer the host cannot follow.
    const MPO_SERVICE_PORT: u32 = 0x400;
    let Ok(mut options) = copy_in(k, a.x[1], OPTIONS_SIZE) else {
        return KERN_INVALID_ADDRESS;
    };
    let flags = u32::from_le_bytes(options[..4].try_into().unwrap());
    if flags & MPO_SERVICE_PORT != 0 {
        eprintln!("[hv] unimplemented mach_port_construct with MPO_SERVICE_PORT");
        return KERN_INVALID_ARGUMENT;
    }
    if k.process.relay.get().is_some() {
        let flags = crate::relay::constructible_flags(flags);
        options[..4].copy_from_slice(&flags.to_le_bytes());
    }
    let mut name = 0u32;
    // SAFETY: `options` is a bounce buffer of the structure's full size.
    let kr = unsafe { mach_port_construct(a.x[0] as u32, options.as_mut_ptr(), a.x[2], &mut name) };
    if kr == 0 && copy_out(k, a.x[3], &name.to_le_bytes()).is_err() {
        return KERN_INVALID_ADDRESS;
    }
    u64::from(kr as u32)
}

fn abort_reason(k: &mut Kernel, number: u32, a: &Args) -> String {
    // terminate_with_payload has a leading pid argument that abort_with_payload lacks.
    let base = if number == bsd::SYS_terminate_with_payload {
        1
    } else {
        0
    };
    let (namespace, code, message) = (a.x[base], a.x[base + 1], a.x[base + 4]);
    let text = k
        .space()
        .read_cstr(message, 4096)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    format!("guest aborted (namespace {namespace}, code {code:#x}): {text}")
}

/// Names for diagnostics, read from the generated table rather than repeated here.
pub(crate) mod names {
    const TABLE: &str = include_str!("../../darwin/src/syscall/numbers.rs");

    fn find(module: &str, prefix: &str, number: u32) -> String {
        let Some(start) = TABLE.find(&format!("pub mod {module} {{")) else {
            return number.to_string();
        };
        let body = &TABLE[start..];
        let body = &body[..body.find("\n}").unwrap_or(body.len())];
        let suffix = format!(": u32 = {number};");
        body.lines()
            .find(|l| l.trim_end().ends_with(&suffix))
            .and_then(|l| l.trim().strip_prefix("pub const "))
            .and_then(|l| l.split(':').next())
            .map(|n| n.trim_start_matches(prefix).to_string())
            .unwrap_or_else(|| number.to_string())
    }

    pub fn bsd(number: u32) -> String {
        find("bsd", "SYS_", number)
    }

    pub fn mach(number: u32) -> String {
        find("mach", "", number)
    }
}
