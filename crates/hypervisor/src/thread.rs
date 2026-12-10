//! `bsdthread_register`, `bsdthread_create` and `bsdthread_terminate`, after
//! libpthread's `kern/kern_support.c`.
//!
//! Each guest thread is a host thread running its own vCPU, so the guest
//! thread's port is the host thread's, and Mach calls on it (suspend, resume,
//! QoS, `thread_info`) reach the thread that actually runs it.

use std::sync::mpsc;

use machish::memory::Prot;

use crate::hvf::sys;
use crate::kernel::{Kernel, PthreadLayout, Stop};
use crate::space::Backing;
use crate::syscall::{Args, SysResult, copy_in, copy_out};

/// `struct _pthread_registration_data`, packed.
const REGISTRATION_SIZE: usize = 56;
const REG_VERSION: usize = 0;
const REG_MAIN_QOS: usize = 16;
const REG_TSD_OFFSET: usize = 24;
const REG_MACH_THREAD_SELF_OFFSET: usize = 32;
const REG_STACK_ADDR_HINT: usize = 36;
const REG_MUTEX_DEFAULT_POLICY: usize = 44;

/// `PTHREAD_FEATURE_SUPPORTED`: what xnu reports, so libpthread and libdispatch
/// take the paths they take on macOS. Workqueue calls this kernel lacks fail
/// loudly as unimplemented syscalls.
const PTHREAD_FEATURE_DISPATCHFUNC: u64 = 0x01;
const PTHREAD_FEATURE_FINEPRIO: u64 = 0x02;
const PTHREAD_FEATURE_BSDTHREADCTL: u64 = 0x04;
const PTHREAD_FEATURE_SETSELF: u64 = 0x08;
const PTHREAD_FEATURE_QOS_MAINTENANCE: u64 = 0x10;
const PTHREAD_FEATURE_KEVENT: u64 = 0x40;
const PTHREAD_FEATURE_WORKLOOP: u64 = 0x80;
const PTHREAD_FEATURE_COOPERATIVE_WORKQ: u64 = 0x100;
const PTHREAD_FEATURE_QOS_DEFAULT: u64 = 0x4000_0000;
const PTHREAD_FEATURE_SUPPORTED: u64 = PTHREAD_FEATURE_DISPATCHFUNC
    | PTHREAD_FEATURE_FINEPRIO
    | PTHREAD_FEATURE_BSDTHREADCTL
    | PTHREAD_FEATURE_SETSELF
    | PTHREAD_FEATURE_QOS_MAINTENANCE
    | PTHREAD_FEATURE_QOS_DEFAULT
    | PTHREAD_FEATURE_KEVENT
    | PTHREAD_FEATURE_WORKLOOP
    | PTHREAD_FEATURE_COOPERATIVE_WORKQ;

/// `bsdthread_create` flags.
/// `bsdthread_ctl` commands.
const BSDTHREAD_CTL_QOS_OVERRIDE_START: u64 = 0x40;
const BSDTHREAD_CTL_QOS_OVERRIDE_END: u64 = 0x80;
const BSDTHREAD_CTL_SET_SELF: u64 = 0x100;
const BSDTHREAD_CTL_QOS_OVERRIDE_RESET: u64 = 0x200;
const BSDTHREAD_CTL_QOS_OVERRIDE_DISPATCH: u64 = 0x400;
const BSDTHREAD_CTL_QOS_DISPATCH_ASYNCHRONOUS_OVERRIDE_ADD: u64 = 0x401;
const BSDTHREAD_CTL_QOS_DISPATCH_ASYNCHRONOUS_OVERRIDE_RESET: u64 = 0x402;
const BSDTHREAD_CTL_QOS_DISPATCH_ASYNCHRONOUS_OVERRIDE_REMOVE: u64 = 0x403;
const BSDTHREAD_CTL_QOS_MAX_PARALLELISM: u64 = 0x800;
const BSDTHREAD_CTL_WORKQ_ALLOW_KILL: u64 = 0x1000;
const BSDTHREAD_CTL_WORKQ_ALLOW_SIGMASK: u64 = 0x4000;

const PTHREAD_START_CUSTOM: u64 = 0x0100_0000;
const PTHREAD_START_SETSCHED: u64 = 0x0200_0000;
const PTHREAD_START_QOSCLASS: u64 = 0x0800_0000;
const PTHREAD_START_TSD_BASE_SET: u64 = 0x1000_0000;
const PTHREAD_START_SUSPENDED: u64 = 0x2000_0000;

/// `_pthread_unspecified_priority()`.
const PTHREAD_PRIORITY_UNSPECIFIED: u64 = 0;

/// `UL_UNFAIR_LOCK | ULF_WAKE_ALL | ULF_WAKE_ALLOW_NON_OWNER`, as xnu's
/// `uthread_joiner_wake` wakes a joiner.
const JOINER_WAKE: u32 = 2 | 0x100 | 0x400;
/// Port names always have their low generation bits set, which a 4-byte
/// aligned ulock word never does; xnu tells the two apart the same way.
const PORT_NAME_LOW_BITS: u64 = 0x3;

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_thread_self() -> u32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn semaphore_signal(semaphore: u32) -> i32;
    fn thread_suspend(thread: u32) -> i32;
    fn __ulock_wake(operation: u32, addr: *mut u8, wake_value: u64) -> i32;
}

fn field<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
    b[at..at + N].try_into().unwrap()
}

/// `bsdthread_register(threadstart, wqthread, pthsize, data, data_size, dispatchqueue_offset)`.
pub fn register(k: &mut Kernel, a: &Args) -> SysResult {
    let (data_ptr, data_size) = (a.x[3], a.x[4] as usize);
    if data_ptr == 0 || data_size < REGISTRATION_SIZE.min(8) {
        return Err(libc::EINVAL);
    }
    let len = data_size.min(REGISTRATION_SIZE);
    let mut data = copy_in(k, data_ptr, len)?;
    data.resize(REGISTRATION_SIZE, 0);
    if u64::from_le_bytes(field(&data, REG_VERSION)) != data_size as u64 {
        return Err(libc::EINVAL);
    }
    *k.process.pthread.lock().unwrap() = PthreadLayout {
        thread_start: a.x[0],
        wq_thread: a.x[1],
        pthread_size: a.x[2] as u32,
        tsd_offset: u32::from_le_bytes(field(&data, REG_TSD_OFFSET)),
        mach_thread_self_offset: u32::from_le_bytes(field(&data, REG_MACH_THREAD_SELF_OFFSET)),
    };

    data[REG_VERSION..REG_VERSION + 8].copy_from_slice(&(REGISTRATION_SIZE as u64).to_le_bytes());
    // FIXME (ACCURACY): xnu reports the main thread's QoS when one is set.
    data[REG_MAIN_QOS..REG_MAIN_QOS + 8]
        .copy_from_slice(&PTHREAD_PRIORITY_UNSPECIFIED.to_le_bytes());
    // Thread stacks go just above the main stack, below the shared region.
    data[REG_STACK_ADDR_HINT..REG_STACK_ADDR_HINT + 8]
        .copy_from_slice(&crate::exec::USER_STACK_TOP.to_le_bytes());
    data[REG_MUTEX_DEFAULT_POLICY..REG_MUTEX_DEFAULT_POLICY + 4]
        .copy_from_slice(&host_mutex_default_policy().to_le_bytes());
    copy_out(k, data_ptr, &data[..len])?;
    Ok((PTHREAD_FEATURE_SUPPORTED, 0))
}

/// The host's `kern.pthread_mutex_default_policy`, which xnu hands every process.
fn host_mutex_default_policy() -> u32 {
    let mut policy: u32 = 0;
    let mut size = size_of::<u32>();
    // SAFETY: valid out-pointers sized as passed.
    let r = unsafe {
        libc::sysctlbyname(
            c"kern.pthread_mutex_default_policy".as_ptr(),
            (&raw mut policy).cast(),
            &mut size,
            core::ptr::null_mut(),
            0,
        )
    };
    if r == 0 { policy } else { 0 }
}

/// `bsdthread_create(func, func_arg, stack, pthread, flags)`: start a host
/// thread with its own vCPU at libpthread's `thread_start`.
pub fn create(k: &mut Kernel, a: &Args) -> SysResult {
    let (func, func_arg, stack, pthread, flags) = (a.x[0], a.x[1], a.x[2], a.x[3], a.x[4]);
    if flags & PTHREAD_START_CUSTOM == 0 {
        return Err(libc::EINVAL);
    }
    let layout = *k.process.pthread.lock().unwrap();
    if layout.thread_start == 0 {
        return Err(libc::EINVAL);
    }
    if flags & (PTHREAD_START_SETSCHED | PTHREAD_START_QOSCLASS) != 0 && k.options().trace_syscalls
    {
        // FIXME (ACCURACY): the requested policy or QoS is not applied to the host thread.
        eprintln!("[hv] bsdthread_create: ignoring scheduling flags {flags:#x}");
    }

    let process = k.process.clone();
    let signals = k.signals.inherited();
    let (started, port) = mpsc::channel::<Result<u32, i32>>();
    let spawn = std::thread::Builder::new()
        .name("guest thread".into())
        .spawn(move || {
            let mut thread = match Kernel::new_thread(process) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("[hv] bsdthread_create: {e}");
                    let _ = started.send(Err(libc::EAGAIN));
                    return;
                }
            };
            thread.signals = signals;
            // SAFETY: returns a send right to this host thread, which the
            // guest owns from here and releases in bsdthread_terminate.
            let kport = unsafe { mach_thread_self() };
            let suspended = flags & PTHREAD_START_SUSPENDED != 0;
            let mut flags = flags & !PTHREAD_START_SUSPENDED;
            if layout.tsd_offset != 0 {
                let tsd = pthread + u64::from(layout.tsd_offset);
                thread.vcpu.set_sys(sys::TPIDRRO_EL0, tsd);
                flags |= PTHREAD_START_TSD_BASE_SET;
                if layout.mach_thread_self_offset != 0 {
                    let slot = tsd + u64::from(layout.mach_thread_self_offset);
                    if copy_out(&mut thread, slot, &u64::from(kport).to_le_bytes()).is_err() {
                        let _ = started.send(Err(libc::EFAULT));
                        return;
                    }
                }
            }
            let _ = started.send(Ok(kport));
            if suspended {
                // The creator resumes it with thread_resume on its port.
                // SAFETY: suspends the calling thread through its own port.
                unsafe { thread_suspend(kport) };
            }
            let regs = [pthread, u64::from(kport), func, func_arg, stack, flags];
            thread.enter_user(layout.thread_start, stack, &regs);
            finish(thread.run());
        });
    if spawn.is_err() {
        return Err(libc::EAGAIN);
    }
    match port.recv() {
        Ok(Ok(_)) => Ok((pthread, 0)),
        Ok(Err(errno)) => Err(errno),
        Err(_) => Err(libc::EAGAIN),
    }
}

/// End the host side of a guest thread once its vCPU stops.
fn finish(stop: Stop) {
    match stop {
        Stop::ThreadExited => {}
        Stop::Exited(code) => std::process::exit(code),
        Stop::Crashed(why) => {
            eprintln!("rosemary-hv: {why}");
            std::process::exit(134);
        }
    }
}

/// `bsdthread_terminate(stackaddr, freesize, kport, sem_or_ulock)`.
pub fn terminate(k: &mut Kernel, a: &Args) -> Stop {
    let (stack, free_size, kport, sem_or_ulock) = (a.x[0], a.x[1], a.x[2] as u32, a.x[3]);
    if stack != 0 && free_size != 0 {
        let mut space = k.space();
        space.unmap(stack, free_size);
        if k.is_main {
            // xnu keeps the main thread's stack reserved but discardable.
            space.insert(stack, free_size, Prot::NONE, Backing::Anon);
        }
    }
    if let Err(why) = k.flush_tlb_now() {
        return Stop::Crashed(why);
    }
    let joiner = sem_or_ulock & PORT_NAME_LOW_BITS != PORT_NAME_LOW_BITS;
    if sem_or_ulock != 0 && joiner {
        if let Ok(word) = crate::sync::host_address(k, sem_or_ulock) {
            // SAFETY: wakes waiters on a live host word; nothing is written.
            unsafe { __ulock_wake(JOINER_WAKE, word as *mut u8, 0) };
        }
    } else if sem_or_ulock != 0 {
        // SAFETY: the guest's semaphore name is the host process's.
        unsafe { semaphore_signal(sem_or_ulock as u32) };
    }
    if kport != 0 {
        // SAFETY: releases the guest's right to this thread's port.
        unsafe { mach_port_deallocate(mach_task_self_, kport) };
    }
    Stop::ThreadExited
}

/// `bsdthread_ctl(cmd, arg1, arg2, arg3)`.
pub(crate) fn ctl(a: &Args) -> SysResult {
    let forward = |args: &[u64; 8]| {
        // SAFETY: these commands take scalars and port names only, and the
        // guest thread is the host thread making the call.
        unsafe { crate::sync::host_syscall(crate::numbers::bsd::SYS_bsdthread_ctl, args) }
            .map(|n| (n, 0))
    };
    match a.x[0] {
        // (cmd, qos, flags, 0): a query on the host's CPUs.
        // (cmd, qos, flags, 0): a query on the host's CPUs.
        BSDTHREAD_CTL_QOS_MAX_PARALLELISM => forward(&a.x),
        // FIXME (ACCURACY): QoS, overrides and vouchers a thread adopts are
        // accepted and not applied, so guest threads run at the companion's
        // own priority. Applying them means forwarding workqueue-flavoured
        // thread controls to host threads xnu does not see as workqueue
        // threads, which is left until it is shown to be safe.
        BSDTHREAD_CTL_QOS_OVERRIDE_START
        | BSDTHREAD_CTL_QOS_OVERRIDE_END
        | BSDTHREAD_CTL_QOS_OVERRIDE_RESET
        | BSDTHREAD_CTL_QOS_OVERRIDE_DISPATCH
        | BSDTHREAD_CTL_QOS_DISPATCH_ASYNCHRONOUS_OVERRIDE_ADD
        | BSDTHREAD_CTL_QOS_DISPATCH_ASYNCHRONOUS_OVERRIDE_RESET
        | BSDTHREAD_CTL_QOS_DISPATCH_ASYNCHRONOUS_OVERRIDE_REMOVE
        | BSDTHREAD_CTL_SET_SELF => Ok((0, 0)),
        // FIXME (ACCURACY): workqueue threads may always be signalled; no
        // signal reaches a guest thread yet.
        BSDTHREAD_CTL_WORKQ_ALLOW_KILL | BSDTHREAD_CTL_WORKQ_ALLOW_SIGMASK => Ok((0, 0)),
        cmd => {
            eprintln!("[hv] unimplemented bsdthread_ctl command {cmd:#x}");
            Err(libc::ENOTSUP)
        }
    }
}
