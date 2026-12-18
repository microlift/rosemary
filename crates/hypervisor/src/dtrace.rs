//! The DTrace helper device, through which dyld registers the DOF (USDT
//! probe descriptions) of each image it loads. xnu keeps a process's DOF
//! unread until DTrace is first used ("lazy" DOF), checking only how many
//! there are; this keeps the same table.
//!
//! FIXME (ACCURACY): host DTrace never sees guest DOF, as if lazy DOF were
//! never processed, so guest USDT probes cannot be enabled.

use std::sync::Mutex;

use crate::kernel::Kernel;
use crate::syscall::{Args, SysResult, copy_in, copy_out};

const DTRACEHELPER_PATH: &std::ffi::CStr = c"/dev/dtracehelper";
/// `_IOW('h', 4, user_addr_t)` and `_IO('h', 2)`.
const DTRACEHIOC_ADDDOF: u64 = 0x8008_6804;
const DTRACEHIOC_REMOVE: u64 = 0x2000_6802;

/// `dof_ioctl_data_t`: a count, then that many `dof_helper_t`s (module
/// name, load address, DOF address), each DOF address replaced by the
/// generation the kernel assigned it.
const DOF_COUNT_SIZE: usize = 8;
const DOF_HELPER_SIZE: usize = 80;
const DOF_HELPER_DOF: usize = 72;
/// Most DOF a process may hold, as `dtrace_lazy_dofs_add` allows.
const MAX_DOFS: usize = 1024;

/// A process's registered DOF by generation, oldest first.
#[derive(Default)]
pub struct Helpers(Mutex<Vec<u64>>);

impl Helpers {
    /// A forked child's copy of the parent's.
    pub fn inherit(&self) -> Self {
        Helpers(Mutex::new(self.0.lock().unwrap().clone()))
    }

    /// Forget them, as exec does with the old image's.
    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

#[static_init::dynamic]
static HELPER_DEVICE: Option<libc::dev_t> = {
    // SAFETY: valid path and out-pointer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    (unsafe { libc::stat(DTRACEHELPER_PATH.as_ptr(), &mut st) } == 0).then_some(st.st_rdev)
};

fn is_helper_device(host_fd: i32) -> bool {
    // SAFETY: valid out-pointer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    let found = unsafe { libc::fstat(host_fd, &mut st) } == 0;
    found && st.st_mode & libc::S_IFMT == libc::S_IFCHR && Some(st.st_rdev) == *HELPER_DEVICE
}

/// Answer the helper device's ioctls, given the host descriptor in `a`, or
/// `None` for any other command or descriptor.
pub(crate) fn ioctl(k: &mut Kernel, a: &Args) -> Option<SysResult> {
    let command = a.x[1] & u64::from(u32::MAX);
    if !matches!(command, DTRACEHIOC_ADDDOF | DTRACEHIOC_REMOVE) || !is_helper_device(a.int(0)) {
        return None;
    }
    let result = if command == DTRACEHIOC_ADDDOF {
        add(k, a.x[2])
    } else {
        remove(k, a.int(2))
    };
    Some(result.map(|()| (0, 0)))
}

fn read_u64(k: &mut Kernel, at: u64) -> Result<u64, i32> {
    Ok(read_le(&copy_in(k, at, 8)?, 0))
}

/// `DTRACEHIOC_ADDDOF`: `arg` points to the address of a `dof_ioctl_data_t`.
fn add(k: &mut Kernel, arg: u64) -> Result<(), i32> {
    let at = read_u64(k, arg)?;
    let count = usize::try_from(read_u64(k, at)?).map_err(|_| libc::EINVAL)?;
    if count == 0 || count > MAX_DOFS {
        return Err(libc::EINVAL);
    }
    let mut data = copy_in(k, at, DOF_COUNT_SIZE + count * DOF_HELPER_SIZE)?;
    // The guest may have changed it since it was first read.
    if read_le(&data, 0) != count as u64 {
        return Err(libc::EINVAL);
    }
    {
        let mut dofs = k.process.dtrace.0.lock().unwrap();
        if dofs.len() + count > MAX_DOFS {
            return Err(libc::EINVAL);
        }
        let next = dofs.last().map_or(1, |g| g + 1);
        let helpers = data[DOF_COUNT_SIZE..].as_chunks_mut::<DOF_HELPER_SIZE>().0;
        for (generation, helper) in (next..).zip(helpers) {
            helper[DOF_HELPER_DOF..].copy_from_slice(&generation.to_le_bytes());
            dofs.push(generation);
        }
    }
    // They stay registered even if the generations cannot be written back.
    copy_out(k, at, &data)
}

fn read_le(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

/// `DTRACEHIOC_REMOVE`: unregister the DOF of `generation`.
fn remove(k: &mut Kernel, generation: i32) -> Result<(), i32> {
    let mut dofs = k.process.dtrace.0.lock().unwrap();
    // xnu compares generations as ints.
    let i = dofs
        .iter()
        .position(|&g| g as i32 == generation)
        .ok_or(libc::EINVAL)?;
    dofs.remove(i);
    Ok(())
}
