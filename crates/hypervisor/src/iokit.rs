//! IOKit MIG routines and user client traps that carry an address in the
//! caller's address space for the kernel to read or write. The kernel
//! resolves it in the companion's host task, where guest addresses mean
//! nothing, so the address is swapped for a host buffer, copied back after
//! the call.

use crate::kernel::Kernel;
use crate::space::Access;

/// `io_registry_entry_get_property_bin_buf`.
const IO_REGISTRY_ENTRY_GET_PROPERTY_BIN_BUF: u32 = 2889;
/// Header, then the NDR record.
const ARGS: usize = 24 + 8;
/// An inline MIG string: offset and count words, then the bytes padded to 4.
const STRING_WORDS: usize = 8;
const OPTIONS_SIZE: usize = 4;
/// `buf` and `bufsize`, both 64-bit, end the request.
const BUF_ARGS_SIZE: usize = 16;
/// Largest buffer bounced, so a bogus size cannot exhaust the host.
const MAX_BUF: u64 = 16 << 20;

/// The IOKit MIG subsystem, whose routines can map driver memory into
/// this task or unmap it.
const IOKIT_SUBSYSTEM: core::ops::Range<u32> = 2800..3000;

pub fn is_iokit(id: u32) -> bool {
    IOKIT_SUBSYSTEM.contains(&id)
}

/// `io_connect_method`: after the selector come the scalar and inband
/// inputs (each a count then that many elements, packed), then the
/// out-of-line input's address and size, the inband and scalar output
/// counts, and the out-of-line output's address and size.
const IO_CONNECT_METHOD: u32 = 2865;
const MAX_SCALARS: usize = 16;
const MAX_INBAND: usize = 4096;
const SCALAR_SIZE: usize = 8;

/// Guest buffers the kernel reads or writes through host stand-ins.
#[derive(Default)]
pub struct Bounce(Vec<Buffer>);

struct Buffer {
    guest: u64,
    host: Vec<u8>,
    /// Whether the kernel writes it, so it is copied back.
    output: bool,
}

/// Rewrite request `msg` (message id `id`) to use host buffers, returning
/// what to copy back once the kernel has handled it.
pub fn prepare(k: &mut Kernel, id: u32, msg: &mut [u8]) -> Option<Bounce> {
    let fields = match id {
        IO_REGISTRY_ENTRY_GET_PROPERTY_BIN_BUF => property_bin_buf_fields(msg)?,
        IO_CONNECT_METHOD => connect_method_fields(msg)?,
        _ => return None,
    };
    let mut bounce = Bounce::default();
    for (at, output) in fields {
        let guest = u64::from_le_bytes(msg[at..at + 8].try_into().unwrap());
        let size = u64::from_le_bytes(msg[at + 8..at + 16].try_into().unwrap());
        if guest == 0 || size == 0 {
            continue;
        }
        if size > MAX_BUF {
            return None;
        }
        // Start from the guest's bytes, so those the kernel does not write
        // are left as they were when copied back.
        let mut host = vec![0u8; size as usize];
        k.space().copy_in(guest, &mut host).ok()?;
        msg[at..at + 8].copy_from_slice(&(host.as_ptr() as u64).to_le_bytes());
        bounce.0.push(Buffer {
            guest,
            host,
            output,
        });
    }
    Some(bounce)
}

fn u32_at(msg: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(msg.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// Where `buf` and `bufsize` sit: after two inline strings and the options.
fn property_bin_buf_fields(msg: &[u8]) -> Option<Vec<(usize, bool)>> {
    let mut at = ARGS;
    for _ in 0..2 {
        at += STRING_WORDS + u32_at(msg, at + 4)?.next_multiple_of(4);
    }
    at += OPTIONS_SIZE;
    // Only the exact layout: anything else is some other service's message
    // that happens to share the id.
    (msg.len() == at + BUF_ARGS_SIZE).then(|| vec![(at, true)])
}

/// Where the out-of-line input and output address/size pairs sit.
fn connect_method_fields(msg: &[u8]) -> Option<Vec<(usize, bool)>> {
    const SELECTOR: usize = 4;
    const COUNT: usize = 4;
    const ADDRESS_AND_SIZE: usize = 16;
    let mut at = ARGS + SELECTOR;
    let scalars = u32_at(msg, at)?;
    at += COUNT + scalars.checked_mul(SCALAR_SIZE)?;
    let inband = u32_at(msg, at)?;
    at += COUNT + inband.next_multiple_of(4);
    let input = at;
    at += ADDRESS_AND_SIZE + 2 * COUNT;
    let output = at;
    at += ADDRESS_AND_SIZE;
    (scalars <= MAX_SCALARS && inband <= MAX_INBAND && msg.len() == at)
        .then(|| vec![(input, false), (output, true)])
}

impl Bounce {
    /// The output buffers the kernel wrote.
    pub fn outputs(&self) -> impl Iterator<Item = &[u8]> {
        self.0
            .iter()
            .filter(|b| b.output)
            .map(|b| b.host.as_slice())
    }

    /// The kernel handles a kobject call while sending, so its writes are
    /// done once the send succeeds.
    pub fn finish(self, k: &mut Kernel) {
        for buffer in self.0.into_iter().filter(|b| b.output) {
            let _ = k
                .space()
                .copy_out(buffer.guest, &buffer.host, Access::Write);
        }
    }
}

/// `IOGPUCommandQueueSubmitCommandBuffers`' fast path: `(connect, 0,
/// queue id, record size, record, result)`, one submission record of at
/// most `MAX_SUBMISSION` bytes in and a 32-bit result out.
const IOGPU_SUBMIT_TRAP: u64 = 0;
const MAX_SUBMISSION: u64 = 0x40;
/// `IOGPUResourceSetPurgeable`: `(connect, 3, resource id, new state,
/// old state)`, the old state a 64-bit word written back.
const IOGPU_SET_PURGEABLE_TRAP: u64 = 3;
/// `ioGPUResourceFinalize`: `(connect, 1, resource id)`.
const IOGPU_RESOURCE_FINALIZE_TRAP: u64 = 1;
/// `IOGPUResourceGroupUpdateResources`: `(connect, 4, group, added count,
/// added)`, `(connect, 5, group, removed count, removed)` and `(connect, 6,
/// group, added count, added, removed count, removed)`. A list of one is
/// passed inline, a longer one by address: added resources are 32-bit ids,
/// removed ones 64-bit words (inline as two halves). Longer lists than
/// `MAX_GROUP_UPDATE` go through `io_connect_method` instead.
const IOGPU_GROUP_ADD_TRAP: u64 = 4;
const IOGPU_GROUP_REMOVE_TRAP: u64 = 5;
const IOGPU_GROUP_UPDATE_TRAP: u64 = 6;
const MAX_GROUP_UPDATE: u64 = 0x100;
const GROUP_ADDED_SIZE: u64 = 4;
const GROUP_REMOVED_SIZE: u64 = 8;
/// `IOSurfaceClientSignalEvent`: `(connect, 10, surface id, options, event
/// port, value)`.
const IOSURFACE_SIGNAL_EVENT_TRAP: u64 = 10;
const KIO_RETURN_BAD_ARGUMENT: u64 = 0xe000_02c2;

/// `io_service_open_extended` and `io_service_close`.
const IO_SERVICE_OPEN_EXTENDED: u32 = 2862;
const IO_SERVICE_CLOSE: u32 = 2816;
/// The open reply: header, descriptor count, the connection's port
/// descriptor (name first), NDR record, then the `kern_return_t`.
const OPEN_REPLY_CONNECTION: usize = 24 + 4;
const OPEN_REPLY_RESULT: usize = OPEN_REPLY_CONNECTION + 12 + 8;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;

/// The drivers whose traps' layouts are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Driver {
    Iogpu,
    Surface,
}

const DRIVER_CLASSES: [(Driver, &core::ffi::CStr); 2] = [
    (Driver::Iogpu, c"IOGPU"),
    (Driver::Surface, c"IOSurfaceRoot"),
];

/// Connections to drivers in [`DRIVER_CLASSES`]. A connection's port cannot
/// name its service (`IOConnectGetService` is unsupported on IOGPU's), so
/// they are noted as they are opened.
static CONNECTIONS: std::sync::Mutex<Vec<(u32, Driver)>> = std::sync::Mutex::new(Vec::new());

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOObjectConformsTo(object: u32, class: *const core::ffi::c_char) -> u32;
}

/// `IOSurfaceClientSignalEvent`'s value register.
const SIGNAL_EVENT_VALUE: usize = 5;

/// Whether an argument register of `x`, other than those `unchecked`, holds
/// an address in the guest's memory.
fn names_guest_memory(k: &Kernel, x: &[u64; 8], unchecked: &[usize]) -> bool {
    let space = k.space();
    (2..x.len()).any(|i| !unchecked.contains(&i) && space.is_guest_pointer(x[i]))
}

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_port_type(task: u32, name: u32, ty: *mut u32) -> i32;
}

/// Forget `name` as a connection once the caller holds no right under it,
/// so that the name, handed out again, is not taken for one.
pub fn forget_if_gone(name: u32) {
    let mut connections = CONNECTIONS.lock().unwrap();
    if !connections.iter().any(|&(c, _)| c == name) {
        return;
    }
    let mut ty = 0;
    // SAFETY: a valid out-pointer.
    if unsafe { mach_port_type(mach_task_self_, name, &mut ty) } != 0 {
        connections.retain(|&(c, _)| c != name);
    }
}

/// An `io_service_open_extended` on a known driver's service, whose reply
/// names a connection to note.
pub struct DriverOpen(Driver);

/// Watch the IOKit message `id` to `remote` for connections opening and
/// closing.
pub fn watch_connections(id: u32, remote: u32) -> Option<DriverOpen> {
    match id {
        IO_SERVICE_OPEN_EXTENDED => DRIVER_CLASSES
            .iter()
            // SAFETY: a bad name only makes the call return false.
            .find(|(_, class)| unsafe { IOObjectConformsTo(remote, class.as_ptr()) } != 0)
            .map(|&(driver, _)| DriverOpen(driver)),
        IO_SERVICE_CLOSE => {
            CONNECTIONS.lock().unwrap().retain(|&(c, _)| c != remote);
            None
        }
        _ => None,
    }
}

impl DriverOpen {
    /// Note the connection a successful reply `msg` carries.
    pub fn finish(self, msg: &[u8]) {
        let word = |at: usize| {
            msg.get(at..at + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        if word(0).is_some_and(|bits| bits & MACH_MSGH_BITS_COMPLEX != 0)
            && word(OPEN_REPLY_RESULT) == Some(0)
            && let Some(connection) = word(OPEN_REPLY_CONNECTION)
        {
            CONNECTIONS.lock().unwrap().push((connection, self.0));
        }
    }
}

fn driver(connect: u32) -> Option<Driver> {
    let connections = CONNECTIONS.lock().unwrap();
    connections
        .iter()
        .find(|&&(c, _)| c == connect)
        .map(|&(_, d)| d)
}

/// Service `iokit_user_client_trap`. Its arguments mean what the user
/// client says, so pointer arguments, which the kernel resolves in the
/// companion's host task, are only bounced for traps whose layout is known;
/// any other trap with arguments in guest memory is refused.
///
/// A trap's only output is a status or a scalar, never an address, so no
/// trap can show the guest memory the driver mapped where it freed other
/// memory; [`crate::watch`] retires what it frees.
pub fn user_client_trap(k: &mut Kernel, x: &[u64; 8]) -> u64 {
    let (connect, index) = (x[0] as u32, x[1]);
    let driver = driver(connect);
    let iogpu = driver == Some(Driver::Iogpu);
    // Scalars only, but still refused if one names guest memory: a
    // connection is known only by its name, which may since mean another.
    if (iogpu && index == IOGPU_RESOURCE_FINALIZE_TRAP)
        || (driver == Some(Driver::Surface) && index == IOSURFACE_SIGNAL_EVENT_TRAP)
    {
        // The event's value is a 64-bit counter, which may look like anything.
        let unchecked: &[usize] = match index {
            IOSURFACE_SIGNAL_EVENT_TRAP => &[SIGNAL_EVENT_VALUE],
            _ => &[],
        };
        if names_guest_memory(k, x, unchecked) {
            return KIO_RETURN_BAD_ARGUMENT;
        }
        // SAFETY: no argument names guest memory.
        return unsafe {
            crate::sync::host_mach_trap(crate::numbers::mach::iokit_user_client_trap, x)
        };
    }
    if iogpu
        && matches!(
            index,
            IOGPU_GROUP_ADD_TRAP | IOGPU_GROUP_REMOVE_TRAP | IOGPU_GROUP_UPDATE_TRAP
        )
    {
        return group_update(k, x);
    }
    if index == IOGPU_SUBMIT_TRAP && iogpu {
        let (size, record, result) = (x[3], x[4], x[5]);
        if size > MAX_SUBMISSION {
            return KIO_RETURN_BAD_ARGUMENT;
        }
        let mut submission = [0u8; MAX_SUBMISSION as usize];
        let submission = &mut submission[..size as usize];
        if k.space().copy_in(record, submission).is_err() {
            return KIO_RETURN_BAD_ARGUMENT;
        }
        let mut out = 0u32;
        let mut args = *x;
        args[4] = submission.as_ptr() as u64;
        args[5] = if result == 0 { 0 } else { &raw mut out as u64 };
        // SAFETY: both pointers name live host buffers of the sizes the trap uses.
        let kr = unsafe {
            crate::sync::host_mach_trap(crate::numbers::mach::iokit_user_client_trap, &args)
        };
        if result != 0 {
            let _ = k
                .space()
                .copy_out(result, &out.to_le_bytes(), Access::Write);
        }
        return kr;
    }
    if index == IOGPU_SET_PURGEABLE_TRAP && iogpu && x[4] != 0 {
        let mut old = 0u64;
        let mut args = *x;
        args[4] = &raw mut old as u64;
        // SAFETY: the one pointer names a live host word.
        let kr = unsafe {
            crate::sync::host_mach_trap(crate::numbers::mach::iokit_user_client_trap, &args)
        };
        let _ = k.space().copy_out(x[4], &old.to_le_bytes(), Access::Write);
        return kr;
    }
    if x[2..].iter().any(|&p| k.space().is_guest_pointer(p)) {
        let driver = driver.map_or("an unknown driver".into(), |d| format!("{d:?}"));
        eprintln!(
            "[hv] refusing iokit_user_client_trap {index} on {driver} with guest memory arguments"
        );
        return KIO_RETURN_BAD_ARGUMENT;
    }
    // SAFETY: no argument names guest memory, so none is a guest pointer.
    unsafe { crate::sync::host_mach_trap(crate::numbers::mach::iokit_user_client_trap, x) }
}

/// An IOGPU resource group update, its lists longer than one bounced.
fn group_update(k: &mut Kernel, x: &[u64; 8]) -> u64 {
    // Each list's count and address registers, and its element size.
    let lists: &[(usize, usize, u64)] = match x[1] {
        IOGPU_GROUP_ADD_TRAP => &[(3, 4, GROUP_ADDED_SIZE)],
        IOGPU_GROUP_REMOVE_TRAP => &[(3, 4, GROUP_REMOVED_SIZE)],
        _ => &[(3, 4, GROUP_ADDED_SIZE), (5, 6, GROUP_REMOVED_SIZE)],
    };
    let mut args = *x;
    let mut buffers = Vec::new();
    let mut bounced = Vec::new();
    for &(count, list, size) in lists {
        let count = x[count];
        if count > MAX_GROUP_UPDATE {
            return KIO_RETURN_BAD_ARGUMENT;
        }
        if count > 1 {
            let mut buffer = vec![0u8; (count * size) as usize];
            if k.space().copy_in(x[list], &mut buffer).is_err() {
                return KIO_RETURN_BAD_ARGUMENT;
            }
            args[list] = buffer.as_ptr() as u64;
            buffers.push(buffer);
            bounced.push(list);
        }
    }
    if names_guest_memory(k, x, &bounced) {
        return KIO_RETURN_BAD_ARGUMENT;
    }
    // SAFETY: every list address names a live host copy of the guest's list.
    unsafe { crate::sync::host_mach_trap(crate::numbers::mach::iokit_user_client_trap, &args) }
}
