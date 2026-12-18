//! BSD syscalls whose arguments are scalars, paths and flat buffers, which
//! forward to the host unchanged once each guest buffer is bounced through a
//! host copy. Each call is described by what its arguments are, rather than
//! written out by hand.

use crate::kernel::Kernel;
use crate::numbers::{bsd, mach};
use crate::syscall::{Args, MAX_BOUNCE, SysResult, copy_in, copy_out, write_length};

const MAXPATHLEN: usize = 1024;

/// `sizeof(struct attrlist)`.
const ATTRLIST_SIZE: u64 = 24;
/// `sizeof(struct statfs)` with 64-bit inodes.
const STATFS64_SIZE: u64 = size_of::<libc::statfs>() as u64;
const RUSAGE_SIZE: u64 = size_of::<libc::rusage>() as u64;
const TIMEVAL_PAIR_SIZE: u64 = 2 * size_of::<libc::timeval>() as u64;
const RLIMIT_SIZE: u64 = size_of::<libc::rlimit>() as u64;
const INT_SIZE: u64 = 4;
const UUID_SIZE: u64 = 16;
const TIMESPEC_SIZE: u64 = size_of::<libc::timespec>() as u64;
const OFF_SIZE: u64 = 8;
/// System V IPC structures, as the kernel copies them for 64-bit callers.
const SEMBUF_SIZE: u64 = 6;
const SHMID_DS_SIZE: u64 = 76;
const MSQID_DS_SIZE: u64 = 116;
/// `long mtype` heads a System V message, before its `msgsz` bytes of text.
const MTYPE_SIZE: u64 = 8;
/// `guardid_t`, the guard a guarded descriptor's calls must present.
const GUARDID_SIZE: u64 = 8;

/// The `proc_info` call that sets the thread's name, among others.
pub(crate) const PROC_INFO_CALL_SETCONTROL: u64 = 5;

/// `_IOC` encoding of an ioctl command: parameter length and direction.
const IOCPARM_SHIFT: u64 = 16;
const IOCPARM_MASK: u64 = 0x1fff;
/// The direction bit of a command whose argument the kernel writes.
const IOC_OUT: u64 = 0x4000_0000;
const IOC_IN: u64 = 0x8000_0000;
const IOC_INOUT: u64 = IOC_IN | IOC_OUT;
const IOC_VOID: u64 = 0x2000_0000;

/// Darwin packs the pointer in `struct ifconf` at four-byte alignment.
const IFCONF_PTR: usize = size_of::<i32>();
const IFCONF_SIZE: usize = IFCONF_PTR + size_of::<u64>();
const SIOCGIFCONF: u64 =
    IOC_INOUT | ((IFCONF_SIZE as u64) << IOCPARM_SHIFT) | (b'i' as u64) << 8 | 36;

#[derive(Clone, Copy)]
enum Len {
    Fixed(u64),
    /// The value of another argument.
    Of(usize),
    /// Another argument times an element size.
    Times(usize, u64),
    /// Another argument plus a fixed header.
    Plus(usize, u64),
    /// The `socklen_t` another argument points to.
    Deref32(usize),
    /// The count another argument points to, times an element size.
    Deref32Times(usize, u64),
}

#[derive(Clone, Copy)]
enum Arg {
    Scalar,
    /// A NUL-terminated string.
    Path,
    In(Len),
    Out(Len),
    InOut(Len),
    /// Written up to the call's return value in bytes.
    OutRet(Len),
    /// As long as the `socklen_t` that argument points to says, and written
    /// up to the length the call leaves there.
    OutSized(usize),
}

use Arg::*;
use Len::*;

struct Call {
    args: &'static [Arg],
    /// Whether the call can wait, so a workqueue thread making it stops
    /// counting against the constrained limit.
    blocks: bool,
}

const fn call(args: &'static [Arg]) -> Option<Call> {
    Some(Call {
        args,
        blocks: false,
    })
}

const fn waits(args: &'static [Arg]) -> Option<Call> {
    Some(Call { args, blocks: true })
}

fn table(number: u32, a: &Args) -> Option<Call> {
    match number {
        bsd::SYS_getattrlist => call(&[Path, In(Fixed(ATTRLIST_SIZE)), Out(Of(3)), Scalar, Scalar]),
        bsd::SYS_fgetattrlist | bsd::SYS_getattrlistbulk => {
            call(&[Scalar, In(Fixed(ATTRLIST_SIZE)), Out(Of(3)), Scalar, Scalar])
        }
        bsd::SYS_getattrlistat => call(&[
            Scalar,
            Path,
            In(Fixed(ATTRLIST_SIZE)),
            Out(Of(4)),
            Scalar,
            Scalar,
        ]),
        bsd::SYS_setattrlist => call(&[Path, In(Fixed(ATTRLIST_SIZE)), In(Of(3)), Scalar, Scalar]),
        bsd::SYS_fsetattrlist => {
            call(&[Scalar, In(Fixed(ATTRLIST_SIZE)), In(Of(3)), Scalar, Scalar])
        }
        bsd::SYS_fstatfs64 => call(&[Scalar, Out(Fixed(STATFS64_SIZE))]),
        bsd::SYS_statfs64 => call(&[Path, Out(Fixed(STATFS64_SIZE))]),
        bsd::SYS_pathconf => call(&[Path, Scalar]),
        bsd::SYS_fpathconf => call(&[Scalar, Scalar]),
        bsd::SYS_getfsstat64 => call(&[Out(Of(1)), Scalar, Scalar]),
        bsd::SYS_getdirentries64 => call(&[Scalar, OutRet(Of(2)), Scalar, Out(Fixed(OFF_SIZE))]),
        // It only reads the buffer, which may be read-only.
        bsd::SYS_proc_info if a.x[0] == PROC_INFO_CALL_SETCONTROL => {
            call(&[Scalar, Scalar, Scalar, Scalar, In(Of(5)), Scalar])
        }
        bsd::SYS_proc_info => call(&[Scalar, Scalar, Scalar, Scalar, InOut(Of(5)), Scalar]),
        bsd::SYS_unlink | bsd::SYS_rmdir | bsd::SYS_shm_unlink => call(&[Path]),
        bsd::SYS_rename | bsd::SYS_symlink | bsd::SYS_link => call(&[Path, Path]),
        bsd::SYS_chmod | bsd::SYS_truncate | bsd::SYS_mkfifo => call(&[Path, Scalar]),
        bsd::SYS_chown | bsd::SYS_lchown => call(&[Path, Scalar, Scalar]),
        bsd::SYS_shm_open => call(&[Path, Scalar, Scalar]),
        // POSIX semaphores are named by handles the kernel never dereferences.
        bsd::SYS_sem_open => call(&[Path, Scalar, Scalar, Scalar]),
        bsd::SYS_sem_unlink => call(&[Path]),
        bsd::SYS_sem_wait | bsd::SYS_sem_wait_nocancel => waits(&[Scalar]),
        bsd::SYS_sem_close | bsd::SYS_sem_trywait | bsd::SYS_sem_post => call(&[Scalar]),
        bsd::SYS_semop => waits(&[Scalar, In(Times(2, SEMBUF_SIZE)), Scalar]),
        // `IPC_RMID` passes no buffer, and a null one passes through.
        bsd::SYS_shmctl => call(&[Scalar, Scalar, InOut(Fixed(SHMID_DS_SIZE))]),
        bsd::SYS_msgctl => call(&[Scalar, Scalar, InOut(Fixed(MSQID_DS_SIZE))]),
        bsd::SYS_msgsnd | bsd::SYS_msgsnd_nocancel => {
            waits(&[Scalar, In(Plus(2, MTYPE_SIZE)), Scalar, Scalar])
        }
        // Written in part (the return value counts text only, after the
        // type), so the rest of the guest's buffer must come back unchanged.
        bsd::SYS_msgrcv | bsd::SYS_msgrcv_nocancel => {
            waits(&[Scalar, InOut(Plus(2, MTYPE_SIZE)), Scalar, Scalar, Scalar])
        }
        bsd::SYS_necp_client_action => {
            call(&[Scalar, Scalar, InOut(Of(3)), Scalar, InOut(Of(5)), Scalar])
        }
        bsd::SYS_necp_session_action => {
            call(&[Scalar, Scalar, In(Of(3)), Scalar, InOut(Of(5)), Scalar])
        }
        bsd::SYS_work_interval_ctl => call(&[Scalar, Scalar, InOut(Of(3)), Scalar]),
        bsd::SYS_guarded_open_np => call(&[Path, In(Fixed(GUARDID_SIZE)), Scalar, Scalar, Scalar]),
        bsd::SYS_guarded_kqueue_np => call(&[In(Fixed(GUARDID_SIZE)), Scalar]),
        bsd::SYS_change_fdguard_np => call(&[
            Scalar,
            In(Fixed(GUARDID_SIZE)),
            Scalar,
            In(Fixed(GUARDID_SIZE)),
            Scalar,
            In(Fixed(INT_SIZE)),
        ]),
        bsd::SYS_guarded_write_np => call(&[Scalar, In(Fixed(GUARDID_SIZE)), In(Of(3)), Scalar]),
        bsd::SYS_guarded_pwrite_np => {
            call(&[Scalar, In(Fixed(GUARDID_SIZE)), In(Of(3)), Scalar, Scalar])
        }
        // A null string frees the id.
        bsd::SYS_kdebug_trace_string => call(&[Scalar, Scalar, Path]),
        bsd::SYS_unlinkat | bsd::SYS_mkdirat => call(&[Scalar, Path, Scalar]),
        bsd::SYS_fchmodat => call(&[Scalar, Path, Scalar, Scalar]),
        bsd::SYS_fchownat => call(&[Scalar, Path, Scalar, Scalar, Scalar]),
        bsd::SYS_renameat => call(&[Scalar, Path, Scalar, Path]),
        bsd::SYS_renameatx_np => call(&[Scalar, Path, Scalar, Path, Scalar]),
        bsd::SYS_linkat => call(&[Scalar, Path, Scalar, Path, Scalar]),
        bsd::SYS_symlinkat => call(&[Path, Scalar, Path]),
        bsd::SYS_readlinkat => call(&[Scalar, Path, OutRet(Of(3)), Scalar]),
        bsd::SYS_utimes => call(&[Path, In(Fixed(TIMEVAL_PAIR_SIZE))]),
        bsd::SYS_futimes => call(&[Scalar, In(Fixed(TIMEVAL_PAIR_SIZE))]),
        bsd::SYS_getxattr => call(&[Path, Path, OutRet(Of(3)), Scalar, Scalar, Scalar]),
        bsd::SYS_fgetxattr => call(&[Scalar, Path, OutRet(Of(3)), Scalar, Scalar, Scalar]),
        bsd::SYS_setxattr => call(&[Path, Path, In(Of(3)), Scalar, Scalar, Scalar]),
        bsd::SYS_fsetxattr => call(&[Scalar, Path, In(Of(3)), Scalar, Scalar, Scalar]),
        bsd::SYS_removexattr => call(&[Path, Path, Scalar]),
        bsd::SYS_fremovexattr => call(&[Scalar, Path, Scalar]),
        bsd::SYS_listxattr => call(&[Path, OutRet(Of(2)), Scalar, Scalar]),
        bsd::SYS_flistxattr => call(&[Scalar, OutRet(Of(2)), Scalar, Scalar]),
        bsd::SYS_getrusage => call(&[Scalar, Out(Fixed(RUSAGE_SIZE))]),
        bsd::SYS_getaudit_addr => call(&[Out(Of(1)), Scalar]),
        bsd::SYS_gethostuuid => call(&[Out(Fixed(UUID_SIZE)), In(Fixed(TIMESPEC_SIZE))]),
        bsd::SYS_fclonefileat => call(&[Scalar, Scalar, Path, Scalar]),
        bsd::SYS_clonefileat => call(&[Scalar, Path, Scalar, Path, Scalar]),
        bsd::SYS_setrlimit => call(&[Scalar, In(Fixed(RLIMIT_SIZE))]),
        bsd::SYS_gettid => call(&[Out(Fixed(INT_SIZE)), Out(Fixed(INT_SIZE))]),
        bsd::SYS_getgroups => call(&[Scalar, Out(Times(0, INT_SIZE))]),
        bsd::SYS_csrctl => call(&[Scalar, InOut(Of(2)), Scalar]),
        bsd::SYS_memorystatus_control => call(&[Scalar, Scalar, Scalar, InOut(Of(4)), Scalar]),
        bsd::SYS_fileport_makeport => call(&[Scalar, Out(Fixed(INT_SIZE))]),

        bsd::SYS_connect | bsd::SYS_connect_nocancel | bsd::SYS_bind => {
            waits(&[Scalar, In(Of(2)), Scalar])
        }
        bsd::SYS_accept | bsd::SYS_accept_nocancel => {
            waits(&[Scalar, OutSized(2), InOut(Fixed(INT_SIZE))])
        }
        bsd::SYS_getsockname | bsd::SYS_getpeername => {
            call(&[Scalar, OutSized(2), InOut(Fixed(INT_SIZE))])
        }
        bsd::SYS_getsockopt => call(&[Scalar, Scalar, Scalar, OutSized(4), InOut(Fixed(INT_SIZE))]),
        bsd::SYS_setsockopt => call(&[Scalar, Scalar, Scalar, In(Of(4)), Scalar]),
        bsd::SYS_sendto | bsd::SYS_sendto_nocancel => {
            waits(&[Scalar, In(Of(2)), Scalar, Scalar, In(Of(5)), Scalar])
        }
        bsd::SYS_recvfrom | bsd::SYS_recvfrom_nocancel => waits(&[
            Scalar,
            OutRet(Of(2)),
            Scalar,
            Scalar,
            OutSized(5),
            InOut(Fixed(INT_SIZE)),
        ]),
        bsd::SYS_getlogin => call(&[Out(Of(1)), Scalar]),
        bsd::SYS_flock => waits(&[Scalar, Scalar]),
        bsd::SYS_fsync
        | bsd::SYS_fsync_nocancel
        | bsd::SYS_ftruncate
        | bsd::SYS_fchmod
        | bsd::SYS_fchown
        | bsd::SYS_umask
        | bsd::SYS_kqueue
        | bsd::SYS_socket
        | bsd::SYS_listen
        | bsd::SYS_shutdown
        | bsd::SYS_fileport_makefd
        | bsd::SYS___disable_threadsignal
        | bsd::SYS_iopolicysys
        | bsd::SYS_semget
        | bsd::SYS_shmget
        | bsd::SYS_msgget
        | bsd::SYS_necp_open
        | bsd::SYS_necp_session_open
        | bsd::SYS_kdebug_trace
        | bsd::SYS_kdebug_trace64 => call(&[Scalar; 6]),
        _ => None,
    }
}

/// Forward `number` if the table describes it, or `None` if it does not.
pub(crate) fn forward(k: &mut Kernel, number: u32, a: &Args) -> Option<SysResult> {
    if number == bsd::SYS_ioctl {
        return Some(ioctl(k, a));
    }
    let mut a = *a;
    let bounded = match number {
        bsd::SYS_sendto
        | bsd::SYS_sendto_nocancel
        | bsd::SYS_guarded_write_np
        | bsd::SYS_guarded_pwrite_np => {
            let i = if matches!(number, bsd::SYS_sendto | bsd::SYS_sendto_nocancel) {
                2
            } else {
                3
            };
            a.x[i] = match write_length(a.int(0), a.x[i], MAX_BOUNCE) {
                Ok(len) => len as u64,
                Err(e) => return Some(Err(e)),
            };
            None
        }
        bsd::SYS_getfsstat64 | bsd::SYS_getaudit_addr => Some(1),
        bsd::SYS_recvfrom
        | bsd::SYS_recvfrom_nocancel
        | bsd::SYS_getdirentries64
        | bsd::SYS_listxattr
        | bsd::SYS_flistxattr => Some(2),
        bsd::SYS_getattrlist
        | bsd::SYS_fgetattrlist
        | bsd::SYS_getattrlistbulk
        | bsd::SYS_getxattr
        | bsd::SYS_fgetxattr
        | bsd::SYS_readlinkat => Some(3),
        bsd::SYS_getattrlistat => Some(4),
        _ => None,
    };
    if let Some(i) = bounded {
        a.x[i] = a.x[i].min(MAX_BOUNCE as u64);
    }
    let call = table(number, &a)?;
    Some(if call.blocks {
        crate::workq::blocking(k, |k| bounce(k, call.args, &a, |h| syscall(number, h)))
    } else {
        bounce(k, call.args, &a, |h| syscall(number, h))
    })
}

fn ioctl(k: &mut Kernel, a: &Args) -> SysResult {
    if let Some(result) = crate::dtrace::ioctl(k, a) {
        return result;
    }
    let command = a.x[1] & u64::from(u32::MAX);
    if command == SIOCGIFCONF {
        let mut ifconf = copy_in(k, a.x[2], IFCONF_SIZE)?;
        let guest = u64::from_ne_bytes(ifconf[IFCONF_PTR..].try_into().unwrap());
        let len = i32::from_ne_bytes(ifconf[..IFCONF_PTR].try_into().unwrap());
        let capacity = usize::try_from(len)
            .map_err(|_| libc::EINVAL)?
            .min(MAX_BOUNCE);
        let mut buf = if guest == 0 {
            Vec::new()
        } else {
            vec![0; capacity]
        };
        if guest != 0 {
            ifconf[..IFCONF_PTR].copy_from_slice(&(capacity as i32).to_ne_bytes());
            ifconf[IFCONF_PTR..].copy_from_slice(&(buf.as_mut_ptr() as u64).to_ne_bytes());
        }
        let mut host = a.x;
        host[2] = ifconf.as_mut_ptr() as u64;
        let ret = syscall(bsd::SYS_ioctl, &host)?;
        let written = i32::from_ne_bytes(ifconf[..IFCONF_PTR].try_into().unwrap()).max(0) as usize;
        if guest != 0 {
            copy_out(k, guest, &buf[..written.min(buf.len())])?;
        }
        copy_out(k, a.x[2], &ifconf[..IFCONF_PTR])?;
        return Ok((ret, 0));
    }

    let len = (command >> IOCPARM_SHIFT) & IOCPARM_MASK;
    let arg = match (command & (IOC_VOID | IOC_INOUT), len) {
        (IOC_VOID | IOC_IN, 0) => Scalar,
        _ if flat_ioctl(command) => match command & IOC_INOUT {
            IOC_IN => In(Fixed(len)),
            IOC_OUT => Out(Fixed(len)),
            IOC_INOUT => InOut(Fixed(len)),
            _ => return Err(libc::ENOTTY),
        },
        // The encoding describes only the outer structure.
        _ => {
            eprintln!("[hv] unimplemented ioctl {command:#x}");
            return Err(libc::ENOTTY);
        }
    };
    bounce(k, &[Scalar, Scalar, arg], a, |h| syscall(bsd::SYS_ioctl, h))
}

fn flat_ioctl(command: u64) -> bool {
    matches!(
        command,
        libc::FIONREAD
            | libc::FIODTYPE
            | libc::FIONBIO
            | libc::FIOASYNC
            | libc::FIOSETOWN
            | libc::FIOGETOWN
            | libc::TIOCGWINSZ
            | libc::TIOCSWINSZ
            | libc::TIOCGPGRP
            | libc::TIOCSPGRP
            | libc::TIOCGETA
            | libc::TIOCSETA
            | libc::TIOCSETAW
            | libc::TIOCSETAF
            | libc::CTLIOCGINFO
    )
}

fn syscall(number: u32, host: &[u64; 8]) -> Result<u64, i32> {
    // SAFETY: `bounce` hands over arguments whose pointers all name host
    // copies at least as large as the call may touch.
    unsafe { crate::sync::host_syscall(number, host) }
}

fn length(k: &mut Kernel, len: Len, a: &Args) -> Result<u64, i32> {
    let n = match len {
        Fixed(n) => n,
        Of(i) => a.x[i],
        Times(i, size) => a.x[i].checked_mul(size).ok_or(libc::EINVAL)?,
        Plus(i, n) => a.x[i].checked_add(n).ok_or(libc::EINVAL)?,
        Deref32(i) | Deref32Times(i, _) if a.x[i] == 0 => 0,
        Deref32(i) => read_u32(k, a.x[i])?,
        Deref32Times(i, size) => read_u32(k, a.x[i])? * size,
    };
    if n > MAX_BOUNCE as u64 {
        return Err(libc::E2BIG);
    }
    Ok(n)
}

fn read_u32(k: &mut Kernel, va: u64) -> Result<u64, i32> {
    let b = copy_in(k, va, INT_SIZE as usize)?;
    Ok(u64::from(u32::from_le_bytes(b.try_into().unwrap())))
}

/// Mach traps whose arguments are scalars, port names and flat buffers.
fn mach_table(trap: u32) -> Option<Call> {
    match trap {
        mach::thread_get_special_reply_port
        | mach::mk_timer_create_trap
        | mach::mk_timer_destroy_trap
        | mach::mk_timer_arm_trap
        | mach::mk_timer_arm_leeway_trap
        | mach::_kernelrpc_mach_port_move_member_trap
        | mach::_kernelrpc_mach_port_insert_member_trap
        | mach::_kernelrpc_mach_port_extract_member_trap => call(&[Scalar; 6]),
        mach::mk_timer_cancel_trap => call(&[Scalar, Out(Fixed(OFF_SIZE))]),
        mach::host_create_mach_voucher_trap => {
            call(&[Scalar, In(Of(2)), Scalar, Out(Fixed(INT_SIZE))])
        }
        mach::mach_voucher_extract_attr_recipe_trap => {
            call(&[Scalar, Scalar, Out(Deref32(3)), InOut(Fixed(INT_SIZE))])
        }
        mach::_kernelrpc_mach_port_request_notification_trap => call(&[
            Scalar,
            Scalar,
            Scalar,
            Scalar,
            Scalar,
            Scalar,
            Out(Fixed(INT_SIZE)),
        ]),
        mach::_kernelrpc_mach_port_type_trap => call(&[Scalar, Scalar, Out(Fixed(INT_SIZE))]),
        mach::_kernelrpc_mach_port_get_attributes_trap => call(&[
            Scalar,
            Scalar,
            Scalar,
            Out(Deref32Times(4, INT_SIZE)),
            InOut(Fixed(INT_SIZE)),
        ]),
        mach::mach_generate_activity_id => call(&[Scalar, Scalar, Out(Fixed(OFF_SIZE))]),
        mach::task_name_for_pid | mach::task_for_pid => {
            call(&[Scalar, Scalar, Out(Fixed(INT_SIZE))])
        }
        mach::clock_sleep_trap => waits(&[Scalar, Scalar, Scalar, Scalar, Out(Fixed(OFF_SIZE))]),
        _ => None,
    }
}

/// Forward Mach trap `trap` if the table describes it, returning its `kern_return_t`.
pub(crate) fn forward_mach(k: &mut Kernel, trap: u32, a: &Args) -> Option<u64> {
    const KERN_SUCCESS: u64 = 0;
    const KERN_INVALID_ADDRESS: u64 = 1;
    let call = mach_table(trap)?;
    let run = |k: &mut Kernel| {
        bounce(k, call.args, a, |host| {
            // SAFETY: as for `host_syscall` in `bounce`.
            let kr = unsafe { crate::sync::host_mach_trap(trap, host) };
            // Out-parameters are only written on success.
            if kr == KERN_SUCCESS {
                Ok(kr)
            } else {
                Err(kr as i32)
            }
        })
    };
    let result = if call.blocks {
        crate::workq::blocking(k, run)
    } else {
        run(k)
    };
    Some(match result {
        Ok((kr, _)) => kr,
        Err(kr) if kr == libc::EFAULT || kr == libc::E2BIG => KERN_INVALID_ADDRESS,
        Err(kr) => kr as u32 as u64,
    })
}

fn bounce(
    k: &mut Kernel,
    args: &[Arg],
    a: &Args,
    call: impl FnOnce(&[u64; 8]) -> Result<u64, i32>,
) -> SysResult {
    let mut host = a.x;
    // Each guest buffer's host copy, with where and how much to copy back.
    let mut buffers: Vec<(usize, Vec<u8>)> = Vec::new();
    for (i, &arg) in args.iter().enumerate() {
        let guest = a.x[i];
        if guest == 0 || matches!(arg, Scalar) {
            continue;
        }
        let buf = match arg {
            Scalar => unreachable!(),
            Path => {
                let mut s = k
                    .space()
                    .read_cstr_bounded(guest, MAXPATHLEN)
                    .map_err(|_| libc::EFAULT)?
                    .ok_or(libc::ENAMETOOLONG)?;
                s.push(0);
                s
            }
            In(len) | InOut(len) => {
                let n = length(k, len, a)?;
                copy_in(k, guest, n as usize)?
            }
            Out(len) | OutRet(len) => vec![0; length(k, len, a)? as usize],
            OutSized(at) => vec![0; length(k, Deref32(at), a)? as usize],
        };
        buffers.push((i, buf));
    }
    for (i, buf) in &mut buffers {
        host[*i] = buf.as_mut_ptr() as u64;
    }
    let ret = call(&host);
    if k.options().trace_syscalls {
        trace_buffers(args, a, &buffers);
    }
    let ret = ret?;
    for (i, buf) in &buffers {
        let n = match args[*i] {
            Out(_) | InOut(_) => buf.len(),
            OutRet(_) => (ret as usize).min(buf.len()),
            OutSized(at) => returned_length(&buffers, at)?.min(buf.len()),
            _ => continue,
        };
        copy_out(k, a.x[*i], &buf[..n])?;
    }
    Ok((ret, 0))
}

/// The `socklen_t` a call left in the bounced copy of argument `at`.
fn returned_length(buffers: &[(usize, Vec<u8>)], at: usize) -> Result<usize, i32> {
    let (_, len) = buffers.iter().find(|(i, _)| *i == at).ok_or(libc::EFAULT)?;
    let len: [u8; INT_SIZE as usize] = len[..].try_into().map_err(|_| libc::EFAULT)?;
    Ok(u32::from_ne_bytes(len) as usize)
}

/// Under `--trace`, the bounced buffers of a forwarded call: paths as text,
/// the start of others as hex, so a call can be replayed on the host.
fn trace_buffers(args: &[Arg], a: &Args, buffers: &[(usize, Vec<u8>)]) {
    const SHOWN: usize = 2048;
    let mut line = String::from("[hv]   buffers:");
    for (i, arg) in args.iter().enumerate() {
        if matches!(arg, Scalar) {
            line += &format!(" x{i}={:#x}", a.x[i]);
        }
    }
    for (i, buf) in buffers {
        match args[*i] {
            Path => line += &format!(" x{i}={:?}", String::from_utf8_lossy(&buf[..buf.len() - 1])),
            _ => {
                let hex: String = buf.iter().take(SHOWN).map(|b| format!("{b:02x}")).collect();
                line += &format!(" x{i}[{}]={hex}", buf.len());
            }
        }
    }
    eprintln!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_name_may_be_read_only() {
        const PROC_INFO_CALL_PIDINFO: u64 = 2;
        let buffer = |call| {
            let mut a = Args { x: [0; 8] };
            a.x[0] = call;
            table(bsd::SYS_proc_info, &a).unwrap().args[4]
        };
        assert!(matches!(buffer(PROC_INFO_CALL_SETCONTROL), In(_)));
        assert!(matches!(buffer(PROC_INFO_CALL_PIDINFO), InOut(_)));
    }
}
