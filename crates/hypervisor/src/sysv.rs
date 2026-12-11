//! System V IPC calls whose arguments are not flat buffers: `semctl`, whose
//! argument means what its command says, and shared memory attachment,
//! which maps host memory into the guest.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::arm::USER_PAGE_SIZE;
use crate::hvf::HvIpa;
use crate::kernel::Kernel;
use crate::numbers::bsd;
use crate::phys::HOST_PAGE;
use crate::space::{ANYWHERE_MIN, Backing};
use crate::syscall::{Args, SysResult, copy_in, copy_out};
use machish::memory::Prot;

/// `semctl` commands whose argument is a buffer.
const IPC_SET: i32 = 1;
const IPC_STAT: i32 = 2;
const GETALL: i32 = 6;
const SETALL: i32 = 9;
/// `struct semid_ds` as the kernel copies it, and its `sem_nsems`.
const SEMID_DS_SIZE: usize = 72;
const SEM_NSEMS: usize = 28;
/// Each semaphore's value in a `GETALL`/`SETALL` array.
const SEMVAL_SIZE: usize = 2;
const SHM_RDONLY: i32 = 0o10000;
const SHM_RND: i32 = 0o20000;
/// `SHMLBA`: attachment addresses are multiples of the page size.
const SHMLBA: u64 = USER_PAGE_SIZE;

fn host_call(number: u32, args: &[u64; 8]) -> Result<u64, i32> {
    // SAFETY: callers pass only scalars and pointers to live host buffers
    // of the sizes the call uses.
    unsafe { crate::sync::host_syscall(number, args) }
}

/// `semctl(semid, semnum, cmd, arg)`.
pub(crate) fn semctl(k: &mut Kernel, a: &Args) -> SysResult {
    let (cmd, arg) = (a.int(2), a.x[3]);
    let mut host = a.x;
    let (mut buf, copy_back) = match cmd {
        IPC_STAT | IPC_SET => (copy_in(k, arg, SEMID_DS_SIZE)?, cmd == IPC_STAT),
        GETALL | SETALL => {
            let mut ds = [0u8; SEMID_DS_SIZE];
            let stat = [
                a.x[0],
                0,
                IPC_STAT as u64,
                ds.as_mut_ptr() as u64,
                0,
                0,
                0,
                0,
            ];
            host_call(bsd::SYS_semctl, &stat)?;
            let nsems = u16::from_le_bytes([ds[SEM_NSEMS], ds[SEM_NSEMS + 1]]) as usize;
            let len = nsems * SEMVAL_SIZE;
            if cmd == SETALL {
                (copy_in(k, arg, len)?, false)
            } else {
                (vec![0; len], true)
            }
        }
        _ => return host_call(bsd::SYS_semctl, &host).map(|r| (r, 0)),
    };
    host[3] = buf.as_mut_ptr() as u64;
    let r = host_call(bsd::SYS_semctl, &host)?;
    if copy_back {
        copy_out(k, arg, &buf)?;
    }
    Ok((r, 0))
}

/// A segment the companion has attached on the host, by id and whether
/// writable: attached once, whatever the guest attaches and detaches.
struct Segment {
    host: u64,
    len: u64,
    /// Its place in guest physical memory, when writable.
    ipa: Option<HvIpa>,
}

static SEGMENTS: Mutex<Option<HashMap<(i32, bool), Segment>>> = Mutex::new(None);

/// `shmat(shmid, addr, flags)`.
///
/// FIXME (ACCURACY): the host attachment outlives the guest's, so the
/// segment counts one attachment more, and a removed segment stays until
/// the process exits. A read-only attachment is a copy refreshed whenever
/// the guest hears from another process, not a live view.
pub(crate) fn shmat(k: &mut Kernel, a: &Args) -> SysResult {
    let (shmid, addr, flags) = (a.int(0), a.x[1], a.int(2));
    let writable = flags & SHM_RDONLY == 0;
    let (host, len, ipa) = {
        let mut segments = SEGMENTS.lock().unwrap();
        let segments = segments.get_or_insert_with(HashMap::new);
        if let Some(s) = segments.get(&(shmid, writable)) {
            (s.host, s.len, s.ipa)
        } else {
            let s = attach_host(k, shmid, writable)?;
            let found = (s.host, s.len, s.ipa);
            segments.insert((shmid, writable), s);
            found
        }
    };
    let mut space = k.space();
    let at = if addr == 0 {
        space
            .find_free(len, SHMLBA, ANYWHERE_MIN)
            .ok_or(libc::ENOMEM)?
    } else {
        let at = if flags & SHM_RND != 0 {
            addr & !(SHMLBA - 1)
        } else {
            addr
        };
        if !at.is_multiple_of(SHMLBA) || !space.is_free(at, len) {
            return Err(libc::EINVAL);
        }
        at
    };
    let prot = Prot {
        read: true,
        write: writable,
        exec: false,
    };
    let backing = match ipa {
        Some(ipa) => Backing::Host { ipa },
        None => Backing::HostCopy { host },
    };
    space.insert(at, len, prot, backing);
    space.add_shm_attachment(at, len);
    Ok((at, 0))
}

fn attach_host(k: &mut Kernel, shmid: i32, writable: bool) -> Result<Segment, i32> {
    // SAFETY: valid out-pointer.
    let mut ds: libc::shmid_ds = unsafe { core::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::shmctl(shmid, libc::IPC_STAT, &mut ds) } != 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL));
    }
    let len = (ds.shm_segsz as u64).next_multiple_of(HOST_PAGE);
    let host_flags = if writable { 0 } else { SHM_RDONLY };
    // SAFETY: the kernel picks the address in our own task.
    let host = unsafe { libc::shmat(shmid, core::ptr::null(), host_flags) };
    if host as isize == -1 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL));
    }
    let ipa = if writable {
        let ptr = core::ptr::NonNull::new(host.cast::<u8>()).unwrap();
        match k.space().phys().insert_host(ptr, len, true) {
            Ok(ipa) => Some(ipa),
            Err(e) => {
                eprintln!("[hv] refusing shmat of segment {shmid}: {e}");
                // SAFETY: the attachment made above, unused.
                unsafe { libc::shmdt(host) };
                return Err(libc::ENOMEM);
            }
        }
    } else {
        None
    };
    Ok(Segment {
        host: host as u64,
        len,
        ipa,
    })
}

/// `shmdt(addr)`.
pub(crate) fn shmdt(k: &mut Kernel, a: &Args) -> SysResult {
    let mut space = k.space();
    let len = space.take_shm_attachment(a.x[0]).ok_or(libc::EINVAL)?;
    space.unmap(a.x[0], len);
    Ok((0, 0))
}
