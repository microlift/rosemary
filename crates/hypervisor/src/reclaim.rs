//! Deferred reclamation (`mach_vm_reclaim`): a task's ring of regions
//! libmalloc has freed but kept mapped, which the kernel deallocates or
//! lets go of when the task flushes or resizes it. Guest threads and the
//! kernel share the ring's indices without a lock: the guest enters regions
//! at the tail, and the kernel claims entries by raising `busy` before it
//! reclaims them and moves `head` past them.
//!
//! FIXME (ACCURACY): xnu also trims a ring from accounting updates and under
//! memory pressure; here entries are reclaimed only on flush and resize, so
//! memory freed into the ring stays resident until then.

use std::sync::Mutex;
use std::sync::atomic::{Ordering, fence};

use machish::memory::Prot;

use crate::arm::USER_PAGE_SIZE;
use crate::kernel::Kernel;
use crate::space::GuestSpace;
use crate::vm::{KERN_INVALID_ARGUMENT, KERN_NO_SPACE, VM_FLAGS_ANYWHERE};

const KERN_FAILURE: u32 = 5;
const KERN_MEMORY_ERROR: u32 = 10;
const KERN_ABORTED: u32 = 14;
const KERN_INVALID_TASK: u32 = 16;
const KERN_INVALID_VALUE: u32 = 18;
const KERN_NOT_FOUND: u32 = 56;
/// `err_vm_reclaim(6)`: `err_system(err_vm) | err_sub(1)`, then the code.
const VM_RECLAIM_RESOURCE_SHORTAGE: u32 = 0x2000_4006;

/// `struct mach_vm_reclaim_ring_s` as macOS 27's libsystem_kernel lays it
/// out (xnu-12377 put the entries at 0x70).
const RING_HEAD: u64 = 0x58;
const RING_BUSY: u64 = 0x60;
const RING_TAIL: u64 = 0x68;
const RING_ENTRIES: u64 = 0x80;
/// `struct mach_vm_reclaim_entry_s`: address, 32-bit size, behavior.
const ENTRY_SIZE: u64 = 16;
const ENTRY_LEN: usize = 8;
const ENTRY_BEHAVIOR: usize = 12;
/// `mach_vm_reclaim_action_t`.
const VM_RECLAIM_FREE: u8 = 1;
const VM_RECLAIM_DEALLOCATE: u8 = 2;

/// `VM_RECLAIM_MAX_BUFFER_SIZE`.
const MAX_RING_SIZE: u64 = 128 << 20;
/// `kReclaimChunkSize`: the most entries the kernel holds busy at once.
const CHUNK: u64 = 16;
/// `vm_reclaim_sampling_period_ns`.
const SAMPLING_PERIOD_NS: u64 = 10_000_000_000;

#[static_init::dynamic]
static SAMPLING_PERIOD_ABS: u64 = {
    let mut tb = [0u32; 2];
    // SAFETY: valid out-pointer to `{numer, denom}`.
    unsafe { mach_timebase_info(&mut tb) };
    SAMPLING_PERIOD_NS * u64::from(tb[1]) / u64::from(tb[0])
};

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
}

/// When the guest should next report its ring's size, which every call
/// hands back. The guest's mach time is the host's.
fn next_sample() -> u64 {
    // SAFETY: no preconditions.
    let now = unsafe { mach_absolute_time() };
    now + *SAMPLING_PERIOD_ABS
}

#[derive(Clone, Copy)]
struct Ring {
    addr: u64,
    /// What was mapped, for the largest capacity asked for.
    size: u64,
    /// The capacity entry ids wrap at.
    len: u32,
}

/// A process's ring, once it has one.
#[derive(Default)]
pub struct Buffer(Mutex<Option<Ring>>);

impl Buffer {
    /// A forked child's: the same ring, which fork copies.
    pub fn inherit(&self) -> Self {
        Buffer(Mutex::new(*self.0.lock().unwrap()))
    }

    /// Forget it, as exec does with the old image's.
    pub fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }
}

/// The ring's size rounded up to whole pages: its fields, then `len` entries.
fn ring_size(len: u32) -> u64 {
    (RING_ENTRIES + u64::from(len) * ENTRY_SIZE).next_multiple_of(USER_PAGE_SIZE)
}

/// `mach_vm_deferred_reclamation_buffer_allocate`: map a zeroed ring that
/// can grow to `max_len` entries, returning its address and the first
/// sample time.
pub fn allocate(k: &mut Kernel, len: u32, max_len: u32) -> Result<(u64, u64), u32> {
    if len == 0 || max_len < len {
        return Err(KERN_INVALID_ARGUMENT);
    }
    let size = ring_size(max_len);
    if size > MAX_RING_SIZE {
        return Err(KERN_NO_SPACE);
    }
    let process = k.process.clone();
    let mut buffer = process.reclaim.0.lock().unwrap();
    if buffer.is_some() {
        return Err(VM_RECLAIM_RESOURCE_SHORTAGE);
    }
    // FIXME (ACCURACY): xnu maps the ring permanent, so the guest cannot
    // unmap it, and tags it VM_MEMORY_MALLOC; the space tracks neither.
    let addr = crate::vm::map(k, 0, size, 0, VM_FLAGS_ANYWHERE, Prot::RW)?;
    *buffer = Some(Ring { addr, size, len });
    Ok((addr, next_sample()))
}

/// `mach_vm_deferred_reclamation_buffer_flush`: reclaim up to `count`
/// entries, returning their bytes and the next sample time.
pub fn flush(k: &Kernel, count: u32) -> Result<(u64, u64), u32> {
    let buffer = k.process.reclaim.0.lock().unwrap();
    let ring = buffer.ok_or(KERN_INVALID_ARGUMENT)?;
    let mut space = k.space();
    let (mut entries, mut bytes) = (0, 0);
    while entries < u64::from(count) {
        let (n, b) = reclaim_chunk(&mut space, &ring, (u64::from(count) - entries).min(CHUNK))?;
        if n == 0 {
            break;
        }
        entries += n;
        bytes += b;
    }
    Ok((bytes, next_sample()))
}

/// `mach_vm_deferred_reclamation_buffer_resize`: reclaim every entry, as
/// ids would alias differently in the new capacity, then take `len`.
pub fn resize(k: &Kernel, len: u32) -> Result<(u64, u64), u32> {
    if len == 0 {
        return Err(KERN_INVALID_ARGUMENT);
    }
    let mut buffer = k.process.reclaim.0.lock().unwrap();
    let ring = buffer.as_mut().ok_or(KERN_INVALID_TASK)?;
    if ring_size(len) > ring.size {
        return Err(KERN_NO_SPACE);
    }
    let mut space = k.space();
    let mut bytes = 0;
    loop {
        let (n, b) = reclaim_chunk(&mut space, ring, CHUNK)?;
        bytes += b;
        if n == 0 {
            break;
        }
    }
    ring.len = len;
    Ok((bytes, next_sample()))
}

/// `mach_vm_deferred_reclamation_buffer_query`: the ring's address and
/// size, both 0 if there is none.
pub fn query(k: &Kernel) -> (u64, u64) {
    k.process
        .reclaim
        .0
        .lock()
        .unwrap()
        .map_or((0, 0), |ring| (ring.addr, ring.size))
}

/// `mach_vm_reclaim_update_kernel_accounting_trap`: the bytes the kernel
/// reclaimed on its own since the last update, and the next sample time.
pub fn update_accounting(k: &Kernel) -> Result<(u64, u64), u32> {
    match *k.process.reclaim.0.lock().unwrap() {
        Some(_) => Ok((0, next_sample())),
        None => Err(KERN_NOT_FOUND),
    }
}

/// Reclaim up to `max` entries from the ring's head, as xnu's
/// `reclaim_chunk` does, returning how many and their bytes.
///
/// FIXME (ACCURACY): where xnu ends the process with `EXC_GUARD` (a corrupt
/// index, an unreadable ring, a gap in a region to deallocate, an unknown
/// behavior), this only returns xnu's error.
fn reclaim_chunk(space: &mut GuestSpace, ring: &Ring, max: u64) -> Result<(u64, u64), u32> {
    let load = |space: &mut GuestSpace, field| {
        space
            .load_word(ring.addr + field)
            .map_err(|_| KERN_MEMORY_ERROR)
    };
    let busy = load(space, RING_BUSY)?;
    let head = load(space, RING_HEAD)?;
    let mut tail = load(space, RING_TAIL)?;
    if busy < head || busy - head > CHUNK {
        return Err(KERN_FAILURE);
    }
    // The guest is moving the tail back to cancel an entry.
    if tail < head {
        return Err(KERN_ABORTED);
    }
    let store = |space: &mut GuestSpace, field, value| {
        space
            .store_word(ring.addr + field, value)
            .map_err(|_| KERN_MEMORY_ERROR)
    };
    // Claim entries, backing off from any the guest takes back meanwhile.
    let mut n = tail - head;
    loop {
        n = n.min(max);
        if n == 0 {
            break;
        }
        store(space, RING_BUSY, head + n)?;
        fence(Ordering::SeqCst);
        let new_tail = load(space, RING_TAIL)?;
        if new_tail >= head + n {
            break;
        }
        tail = new_tail;
        if tail < head {
            store(space, RING_BUSY, head)?;
            return Err(KERN_ABORTED);
        }
        n = tail - head;
        if n == 0 {
            store(space, RING_BUSY, head)?;
        }
    }
    let mut bytes = 0;
    for id in head..head + n {
        let mut entry = [0u8; ENTRY_SIZE as usize];
        let at = ring.addr + RING_ENTRIES + id % u64::from(ring.len) * ENTRY_SIZE;
        space
            .copy_in(at, &mut entry)
            .map_err(|_| KERN_MEMORY_ERROR)?;
        let addr = u64::from_le_bytes(entry[..8].try_into().unwrap());
        let len = u32::from_le_bytes(entry[ENTRY_LEN..ENTRY_LEN + 4].try_into().unwrap());
        // A cancelled entry, left zeroed.
        if addr == 0 || len == 0 {
            continue;
        }
        reclaim_region(space, addr, u64::from(len), entry[ENTRY_BEHAVIOR])?;
        bytes += u64::from(len);
    }
    store(space, RING_HEAD, head + n)?;
    Ok((n, bytes))
}

fn reclaim_region(space: &mut GuestSpace, addr: u64, len: u64, behavior: u8) -> Result<(), u32> {
    let start = addr & !(USER_PAGE_SIZE - 1);
    let end = addr
        .checked_add(len)
        .and_then(|end| end.checked_next_multiple_of(USER_PAGE_SIZE))
        .ok_or(KERN_INVALID_VALUE)?;
    match behavior {
        VM_RECLAIM_DEALLOCATE if space.covers(start, end) => {
            space.unmap(start, end - start);
            Ok(())
        }
        // `VM_BEHAVIOR_REUSABLE` only lets the kernel drop the contents,
        // which keeping them satisfies.
        VM_RECLAIM_FREE => Ok(()),
        _ => Err(KERN_INVALID_VALUE),
    }
}
