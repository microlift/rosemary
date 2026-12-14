//! The task ports guest processes hand each other. Every guest process's own
//! task port is the companion's, which tells a receiver neither whose it is nor
//! whose memory a call on it means. So one sent to another guest process becomes
//! a port of the kernel's that stands for the sender, and calls on that port are
//! answered for it here.
//!
//! FIXME (ACCURACY): a host service is still sent the companion's task port, and
//! so is a guest whose message carries it among out-of-line ports.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::kernel::{Kernel, Process};
use crate::space::Access;
use crate::vm::{KERN_INVALID_ADDRESS, KERN_INVALID_ARGUMENT, KERN_NOT_SUPPORTED, KERN_SUCCESS};

const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_PORT_TYPE_RECEIVE: u32 = 1 << (MACH_PORT_RIGHT_RECEIVE + 16);

/// MIG routines a task port takes besides the `mach_vm` ones `vm` answers.
const MACH_PORT_EXTRACT_RIGHT: u32 = 3215;
const TASK_SUSPEND: u32 = 3407;
const TASK_RESUME: u32 = 3408;
const MACH_VM_WRITE: u32 = 4806;
const MACH_VM_READ_OVERWRITE: u32 = 4808;

/// Where a simple request's arguments start: header, then NDR record.
const SIMPLE_ARGS: usize = 32;
/// `mach_vm_write`'s out-of-line data, and the arguments after it: header, body
/// count, 16-byte descriptor, NDR record.
const WRITE_DATA: usize = 28;
const WRITE_ARGS: usize = 52;
/// Largest piece of memory moved between two processes at a time.
const COPY_CHUNK: u64 = 1 << 20;

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
    fn mach_port_type(task: u32, name: u32, ty: *mut u32) -> i32;
    fn mach_port_extract_right(
        task: u32,
        name: u32,
        disposition: u32,
        right: *mut u32,
        acquired: *mut u32,
    ) -> i32;
}

/// The process each port stands for. The companion holds the receive rights.
static PORTS: Mutex<BTreeMap<u32, i32>> = Mutex::new(BTreeMap::new());

/// What a request to another process's task port is answered with.
pub enum Answer {
    /// A return code, then the routine's out arguments.
    Simple(u32, Vec<u8>),
    /// A right of the given type moved to the caller, with nothing after it.
    Right { name: u32, ty: u32 },
    /// The null port, then the out arguments.
    NullPort(Vec<u8>),
}

/// Whether `name` is a port whose receiver is a guest process.
fn received_by_guest(name: u32) -> bool {
    let mut ty = 0;
    // SAFETY: a valid out-pointer.
    let kr = unsafe { mach_port_type(mach_task_self_, name, &mut ty) };
    kr == 0 && ty & MACH_PORT_TYPE_RECEIVE != 0
}

/// The port to send `destination` in place of the caller's own task port, if a
/// guest process receives there.
pub fn for_message(k: &Kernel, destination: u32) -> Option<u32> {
    if !received_by_guest(destination) {
        return None;
    }
    let pid = k.process.pid;
    let mut ports = PORTS.lock().unwrap();
    if let Some((&port, _)) = ports.iter().find(|(_, p)| **p == pid) {
        return Some(port);
    }
    let mut port = 0;
    // SAFETY: a valid out-pointer.
    if unsafe { mach_port_allocate(mach_task_self_, MACH_PORT_RIGHT_RECEIVE, &mut port) } != 0 {
        return None;
    }
    ports.insert(port, pid);
    Some(port)
}

/// Process `pid` is gone, or a new image took its place: rights to its task port
/// are dead names from here on.
pub fn retire(pid: i32) {
    PORTS.lock().unwrap().retain(|&port, p| {
        if *p == pid {
            // SAFETY: the kernel's own receive right.
            unsafe { mach_port_mod_refs(mach_task_self_, port, MACH_PORT_RIGHT_RECEIVE, -1) };
        }
        *p != pid
    });
}

/// The pid of the process whose task port `port` is.
pub fn pid_of(k: &Kernel, port: u32) -> Option<i32> {
    // SAFETY: reads a process-global constant.
    if port == unsafe { mach_task_self_ } {
        return Some(k.process.pid);
    }
    PORTS.lock().unwrap().get(&port).copied()
}

/// Answer request `id` if `port` is another process's task port.
pub fn answer(
    k: &mut Kernel,
    port: u32,
    id: u32,
    read: impl Fn(&Kernel) -> Option<Vec<u8>>,
) -> Option<Answer> {
    let pid = PORTS.lock().unwrap().get(&port).copied()?;
    let Some(process) = crate::process::lookup(pid) else {
        return Some(Answer::Simple(KERN_INVALID_ARGUMENT, Vec::new()));
    };
    let Some(req) = read(k) else {
        return Some(Answer::Simple(KERN_INVALID_ARGUMENT, Vec::new()));
    };
    let result = match id {
        MACH_PORT_EXTRACT_RIGHT => return Some(extract_right(&req)),
        TASK_SUSPEND => {
            crate::suspend::suspend_all(k, pid);
            Ok(Vec::new())
        }
        TASK_RESUME => crate::suspend::resume_all(pid).map(|()| Vec::new()),
        MACH_VM_READ_OVERWRITE => read_overwrite(k, &process, &req),
        MACH_VM_WRITE => write(k, &process, &req).map(|()| Vec::new()),
        _ => return Some(memory_routine(k, &process, id, &req)),
    };
    Some(match result {
        Ok(args) => Answer::Simple(KERN_SUCCESS, args),
        Err(kr) => Answer::Simple(kr, Vec::new()),
    })
}

/// A routine answered as `process` itself would be.
fn memory_routine(k: &mut Kernel, process: &Arc<Process>, id: u32, req: &[u8]) -> Answer {
    let own = std::mem::replace(&mut k.process, process.clone());
    let answer = if let Some(region) = crate::vm::region(k, id, req) {
        match region {
            Ok(args) => Answer::NullPort(args),
            Err(kr) => Answer::Simple(kr, Vec::new()),
        }
    } else if crate::vm::acts_on_one_task(id)
        && let Some((kr, args)) = crate::vm::routine(k, id, req)
    {
        Answer::Simple(kr, args)
    } else if let Some((kr, args)) = crate::process::task_routine(k, id, req) {
        Answer::Simple(kr, args)
    } else {
        eprintln!("[hv] unimplemented routine {id} on another guest process's task");
        Answer::Simple(KERN_NOT_SUPPORTED, Vec::new())
    };
    k.process = own;
    settle(k, process);
    answer
}

/// Have every vCPU see what was done to `process`'s translations.
fn settle(k: &mut Kernel, process: &Process) {
    if let Err(why) = k.flush_tlb_for(process) {
        eprintln!("[hv] pid {}: TLB flush failed: {why}", process.pid);
    }
}

/// `mach_port_extract_right(name, disposition)`: every guest process's names are
/// the companion's.
fn extract_right(req: &[u8]) -> Answer {
    let (Some(name), Some(disposition)) = (u32_at(req, SIMPLE_ARGS), u32_at(req, SIMPLE_ARGS + 4))
    else {
        return Answer::Simple(KERN_INVALID_ARGUMENT, Vec::new());
    };
    let (mut right, mut ty) = (0, 0);
    // SAFETY: valid out-pointers.
    let kr =
        unsafe { mach_port_extract_right(mach_task_self_, name, disposition, &mut right, &mut ty) };
    match kr {
        0 => Answer::Right { name: right, ty },
        kr => Answer::Simple(kr as u32, Vec::new()),
    }
}

/// `mach_vm_read_overwrite(address, size, data)`: `data` is the caller's memory.
fn read_overwrite(k: &mut Kernel, process: &Process, req: &[u8]) -> Result<Vec<u8>, u32> {
    let arg = |i: usize| u64_at(req, SIMPLE_ARGS + i * 8).ok_or(KERN_INVALID_ARGUMENT);
    let (from, size, to) = (arg(0)?, arg(1)?, arg(2)?);
    let copied = chunks(size).try_for_each(|(at, len)| {
        let mut data = vec![0; len];
        // One space at a time: two processes may be copying from each other.
        process.space().copy_in(from.wrapping_add(at), &mut data)?;
        k.space()
            .copy_out(to.wrapping_add(at), &data, Access::Write)
    });
    settle(k, process);
    copied.map_err(|_| KERN_INVALID_ADDRESS)?;
    Ok(size.to_le_bytes().to_vec())
}

/// `mach_vm_write(address, data)`: `data` is out of line in the caller's memory.
///
/// FIXME (ACCURACY): nothing tells an emulator running in `process` that code it
/// translated changed, if the caller made the pages writable first.
fn write(k: &mut Kernel, process: &Process, req: &[u8]) -> Result<(), u32> {
    let (from, to, size) = (
        u64_at(req, WRITE_DATA).ok_or(KERN_INVALID_ARGUMENT)?,
        u64_at(req, WRITE_ARGS).ok_or(KERN_INVALID_ARGUMENT)?,
        u32_at(req, WRITE_ARGS + 8).ok_or(KERN_INVALID_ARGUMENT)?,
    );
    let copied = chunks(u64::from(size)).try_for_each(|(at, len)| {
        let mut data = vec![0; len];
        k.space().copy_in(from.wrapping_add(at), &mut data)?;
        process
            .space()
            .copy_out(to.wrapping_add(at), &data, Access::Write)
    });
    settle(k, process);
    copied.map_err(|_| KERN_INVALID_ADDRESS)
}

/// The offset and length of each piece of a copy of `size` bytes.
fn chunks(size: u64) -> impl Iterator<Item = (u64, usize)> {
    (0..size)
        .step_by(COPY_CHUNK as usize)
        .map(move |at| (at, COPY_CHUNK.min(size - at) as usize))
}

fn u32_at(req: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(req.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(req: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(req.get(at..at + 8)?.try_into().ok()?))
}
