//! What a task does to its own memory, whoever asked: the caller itself, for
//! `mach_task_self()`, or another process through the server, in which case
//! this runs in the service signal's handler ([`super::service`]).
//!
//! So everything here is async-signal-safe - system calls, atomics and the
//! caller's buffers, no allocation and no locks - and answers with Darwin's
//! `kern_return_t`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use starnix::memory::{self, FaultKind};

use super::kern::*;

/// `VM_PROT_*`, the same bits as `PROT_*` on every host this runs on, but
/// stated rather than relied on.
pub const VM_PROT_READ: i32 = 1;
pub const VM_PROT_WRITE: i32 = 2;
pub const VM_PROT_EXECUTE: i32 = 4;
pub const VM_PROT_ALL: i32 = VM_PROT_READ | VM_PROT_WRITE | VM_PROT_EXECUTE;
/// `VM_PROT_IS_MASK`: whichever of the protections asked for are available,
/// rather than all of them or a failure.
pub const VM_PROT_IS_MASK: i32 = 0x40;
/// `VM_PROT_COPY`: make a private copy to write to. A private mapping here is
/// copied on write already.
const VM_PROT_COPY: i32 = 0x10;

/// `VM_FLAGS_*` that `vm_allocate` answers. `FIXED` is zero: the absence of
/// `ANYWHERE`.
pub const VM_FLAGS_ANYWHERE: i32 = 0x0001;
pub const VM_FLAGS_RANDOM_ADDR: i32 = 0x0008;
pub const VM_FLAGS_OVERWRITE: i32 = 0x4000;
/// `VM_FLAGS_ALIAS_MASK`: the `VM_MAKE_TAG` label, which only feeds `vmmap`'s
/// statistics and has nothing to attach to on this host.
const VM_FLAGS_ALIAS_MASK: i32 = 0xff00_0000u32 as i32;

/// `VM_FLAGS_SUPERPAGE_MASK`: a `SUPERPAGE_SIZE_*` shifted up by
/// `VM_FLAGS_SUPERPAGE_SHIFT`, asking for anonymous memory in superpages.
pub const VM_FLAGS_SUPERPAGE_MASK: i32 = 0x7_0000;
const VM_FLAGS_SUPERPAGE_SHIFT: i32 = 16;
/// `SUPERPAGE_SIZE_ANY`: the one size there is, the length rounded up to it.
const SUPERPAGE_SIZE_ANY: i32 = 1;
const SUPERPAGE_SIZE_2MB: i32 = 2;
/// `SUPERPAGE_SIZE`: xnu's only superpage size, and on x86-64 alone.
const SUPERPAGE_SIZE: u64 = 2 << 20;

/// Changes the protection of `[address, address + len)` to host `PROT_*`
/// bits, answering 0 or an `errno`. The runtime replaces the plain `mprotect`
/// under emulation, where the code cache has a say in what is executable.
pub type ProtectHook = unsafe fn(address: u64, len: u64, prot: i32) -> i32;

/// Told of a write about to be made to `[address, address + len)`, so the
/// runtime can lift any guard of its own on those pages first.
pub type WriteHook = fn(address: u64, len: u64);

static PROTECT: AtomicUsize = AtomicUsize::new(0);
static BEFORE_WRITE: AtomicUsize = AtomicUsize::new(0);

/// Install the runtime's protection change. Must be async-signal-safe.
pub fn set_protect_hook(hook: ProtectHook) {
    PROTECT.store(hook as usize, Ordering::Release);
}

/// Install the runtime's write barrier. Must be async-signal-safe.
pub fn set_write_hook(hook: WriteHook) {
    BEFORE_WRITE.store(hook as usize, Ordering::Release);
}

fn page() -> u64 {
    starnix::system::page_size()
}

/// `[address, address + size)` widened to whole pages, as Mach widens every
/// range it maps, unmaps or protects. `None` when the end overflows.
pub fn pages(address: u64, size: u64) -> Option<(u64, u64)> {
    let mask = page() - 1;
    let start = address & !mask;
    let end = address.checked_add(size)?.checked_add(mask)? & !mask;
    Some((start, end - start))
}

fn fault_code(kind: FaultKind) -> i32 {
    match kind {
        FaultKind::Unmapped => KERN_INVALID_ADDRESS,
        FaultKind::Protection => KERN_PROTECTION_FAILURE,
    }
}

/// Copy `out.len()` bytes from `address`. All or nothing to the caller: a
/// read that stops part-way is a failure, as `vm_map_copyin`'s is.
pub fn read(address: u64, out: &mut [u8]) -> Result<(), i32> {
    if out.is_empty() {
        return Ok(());
    }
    if address.checked_add(out.len() as u64).is_none() {
        return Err(KERN_INVALID_ADDRESS);
    }
    memory::read(address as usize, out).map_err(|fault| fault_code(fault.kind))
}

/// Write `data` at `address`.
///
/// FIXME (ACCURACY): Darwin checks the whole destination before writing any of
/// it. Here the bytes before an unwritable page have been written when the
/// failure is reported.
///
/// # Safety
///
/// Whoever asked has a right to write there: it is guest memory the guest
/// named, and the guest is as entitled to break itself as it is on Darwin.
pub unsafe fn write(address: u64, data: &[u8]) -> Result<(), i32> {
    if data.is_empty() {
        return Ok(());
    }
    if address.checked_add(data.len() as u64).is_none() {
        return Err(KERN_INVALID_ADDRESS);
    }
    match BEFORE_WRITE.load(Ordering::Acquire) {
        0 => {}
        hook => {
            // SAFETY: only ever stored from a `WriteHook`.
            let hook: WriteHook = unsafe { std::mem::transmute::<usize, WriteHook>(hook) };
            hook(address, data.len() as u64);
        }
    }
    // SAFETY: the caller's obligation.
    unsafe { memory::write(address as usize, data) }.map_err(|fault| fault_code(fault.kind))
}

/// `vm_copy` within this task: the source as it was before the call, so an
/// overlapping copy is a `memmove`. A page-sized buffer at a time, from the
/// end that the overlap leaves safe.
///
/// # Safety
///
/// As [`write`].
pub unsafe fn copy(source: u64, size: u64, dest: u64) -> i32 {
    if size == 0 {
        return KERN_SUCCESS;
    }
    if source.checked_add(size).is_none() || dest.checked_add(size).is_none() {
        return KERN_INVALID_ADDRESS;
    }
    let mut buffer = [0u8; 4096];
    let step = buffer.len() as u64;
    let backwards = dest > source && dest < source + size;
    let mut done = 0;
    while done < size {
        let n = (size - done).min(step);
        let at = match backwards {
            true => size - done - n,
            false => done,
        };
        let chunk = &mut buffer[..n as usize];
        if let Err(code) = read(source + at, chunk) {
            return code;
        }
        // SAFETY: the caller's obligation.
        if let Err(code) = unsafe { write(dest + at, chunk) } {
            return code;
        }
        done += n;
    }
    KERN_SUCCESS
}

/// `vm_protect`. `set_maximum` asks to lower the most the range could ever be
/// made, which no host here records.
///
/// FIXME (ACCURACY): a maximum protection is accepted and not kept, so a later
/// `vm_protect` above it succeeds where Darwin's would fail.
pub fn protect(address: u64, size: u64, set_maximum: bool, protection: i32) -> i32 {
    if protection & !(VM_PROT_READ | VM_PROT_WRITE | VM_PROT_EXECUTE | VM_PROT_COPY) != 0 {
        return KERN_INVALID_ARGUMENT;
    }
    let Some((start, len)) = pages(address, size) else {
        return KERN_INVALID_ADDRESS;
    };
    if len == 0 || set_maximum {
        return KERN_SUCCESS;
    }
    let mut prot = libc::PROT_NONE;
    if protection & VM_PROT_READ != 0 {
        prot |= libc::PROT_READ;
    }
    if protection & VM_PROT_WRITE != 0 {
        prot |= libc::PROT_WRITE;
    }
    if protection & VM_PROT_EXECUTE != 0 {
        prot |= libc::PROT_EXEC;
    }
    let errno = match PROTECT.load(Ordering::Acquire) {
        0 => {
            // SAFETY: a protection change the guest asked for on its own pages.
            match unsafe { libc::mprotect(start as *mut c_void, len as usize, prot) } {
                0 => 0,
                _ => starnix::errno::get(),
            }
        }
        hook => {
            // SAFETY: only ever stored from a `ProtectHook`.
            let hook: ProtectHook = unsafe { std::mem::transmute::<usize, ProtectHook>(hook) };
            // SAFETY: as above.
            unsafe { hook(start, len, prot) }
        }
    };
    match errno {
        0 => KERN_SUCCESS,
        libc::EACCES => KERN_PROTECTION_FAILURE,
        libc::ENOMEM => KERN_INVALID_ADDRESS,
        _ => KERN_INVALID_ARGUMENT,
    }
}

/// The `VM_FLAGS_*` [`place`] answers. Purgeable, 4GB-chunk and the rest
/// change what the memory is, and pretending to honour them would hand back
/// something else.
const PLACEMENT_FLAGS: i32 = VM_FLAGS_ANYWHERE
    | VM_FLAGS_RANDOM_ADDR
    | VM_FLAGS_OVERWRITE
    | VM_FLAGS_ALIAS_MASK
    | VM_FLAGS_SUPERPAGE_MASK;

/// The length `vm_map_enter` maps a page-rounded `length` as under `flags`:
/// rounded up to a superpage for `SUPERPAGE_SIZE_ANY`, and refused unless a
/// multiple of one for `SUPERPAGE_SIZE_2MB`. Any superpage is refused to an
/// arm64 task, as xnu has none there.
pub fn superpage_length(flags: i32, length: u64) -> Result<u64, i32> {
    let size = (flags & VM_FLAGS_SUPERPAGE_MASK) >> VM_FLAGS_SUPERPAGE_SHIFT;
    if size == 0 {
        return Ok(length);
    }
    if crate::sysctl::guest_arch() != crate::sysctl::GuestArch::X86_64 {
        return Err(KERN_INVALID_ARGUMENT);
    }
    match size {
        SUPERPAGE_SIZE_ANY => length
            .checked_next_multiple_of(SUPERPAGE_SIZE)
            .ok_or(KERN_INVALID_ARGUMENT),
        SUPERPAGE_SIZE_2MB if length.is_multiple_of(SUPERPAGE_SIZE) => Ok(length),
        _ => Err(KERN_INVALID_ARGUMENT),
    }
}

/// What a mapping [`place`] makes is backed by.
#[derive(Clone, Copy)]
pub enum Backing {
    /// Zero-filled memory, copied into a child on `fork`.
    Private,
    /// Zero-filled memory shared with a child on `fork`.
    Shared,
    /// `fd` from `offset`, shared with every other mapping of it.
    Object { fd: libc::c_int, offset: u64 },
}

/// Map `length` bytes (a page multiple, and a [`superpage_length`]) of
/// `backing` with host protection `prot`, where `flags` and `mask` say:
/// anywhere aligned to `mask`, or at `address`, replacing what is there only
/// with `VM_FLAGS_OVERWRITE`.
///
/// Superpages are zero-filled memory the host reserves as 2 MiB pages, aligned
/// to their size whatever `mask` says and left out of a child on `fork`, as
/// xnu's are.
pub fn place(
    address: u64,
    length: u64,
    mask: u64,
    flags: i32,
    backing: Backing,
    prot: i32,
) -> Result<u64, i32> {
    if flags & !PLACEMENT_FLAGS != 0 {
        return Err(KERN_INVALID_ARGUMENT);
    }
    let superpages = match flags & VM_FLAGS_SUPERPAGE_MASK {
        0 => None,
        _ if !length.is_multiple_of(SUPERPAGE_SIZE) => return Err(KERN_INVALID_ARGUMENT),
        _ => match backing {
            Backing::Object { .. } => return Err(KERN_INVALID_ARGUMENT),
            // A Mac out of contiguous memory refuses the same way.
            _ => Some(starnix::memory::HUGE_2MB.ok_or(KERN_RESOURCE_SHORTAGE)?),
        },
    };
    let mask = match superpages {
        Some(_) => SUPERPAGE_SIZE - 1,
        None => mask,
    };
    // Mach rounds the start up under the mask until it is clear, which is an
    // alignment only when the mask is contiguous low bits.
    let align_mask = mask | (page() - 1);
    if align_mask
        .checked_add(1)
        .is_none_or(|align| !align.is_power_of_two())
    {
        return Err(KERN_INVALID_ARGUMENT);
    }
    let anywhere = flags & VM_FLAGS_ANYWHERE != 0;
    if !anywhere && address & mask != 0 {
        return Err(KERN_NO_SPACE);
    }
    let (sharing, fd, offset) = match (superpages, backing) {
        // Never inherited, so never shared with anything.
        (Some(huge), _) => (libc::MAP_PRIVATE | libc::MAP_ANON | huge.flags, huge.fd, 0),
        (None, Backing::Private) => (libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0),
        (None, Backing::Shared) => (libc::MAP_SHARED | libc::MAP_ANON, -1, 0),
        (None, Backing::Object { fd, offset }) => (libc::MAP_SHARED, fd, offset),
    };
    let Ok(offset) = libc::off_t::try_from(offset) else {
        return Err(KERN_INVALID_ARGUMENT);
    };
    let map = |at: u64, fixed: i32| {
        // SAFETY: a new mapping; `MAP_FIXED` only where the caller asked to
        // replace what is there, or over a reservation made here.
        let mapped = unsafe {
            libc::mmap(
                at as *mut c_void,
                length as usize,
                prot,
                sharing | fixed,
                fd,
                offset,
            )
        };
        match mapped {
            libc::MAP_FAILED if superpages.is_some() => Err(KERN_RESOURCE_SHORTAGE),
            libc::MAP_FAILED => Err(KERN_NO_SPACE),
            mapped => Ok(mapped as u64),
        }
    };
    let placed = map_placed(address, length, mask, flags, prot, map)?;
    match superpages {
        Some(_) => exclude_from_fork(placed, length),
        None => Ok(placed),
    }
}

/// `placed`, left out of a child on `fork`; unmapped if it cannot be.
fn exclude_from_fork(placed: u64, length: u64) -> Result<u64, i32> {
    if starnix::memory::exclude_from_fork(placed as usize, length as usize).is_ok() {
        return Ok(placed);
    }
    // SAFETY: the mapping just made, which nothing else has been told of.
    unsafe { libc::munmap(placed as *mut c_void, length as usize) };
    Err(KERN_FAILURE)
}

/// The placement half of [`place`]: `map(at, fixed)` makes the mapping.
fn map_placed(
    address: u64,
    length: u64,
    mask: u64,
    flags: i32,
    prot: i32,
    map: impl Fn(u64, i32) -> Result<u64, i32>,
) -> Result<u64, i32> {
    let align_mask = mask | (page() - 1);
    let anywhere = flags & VM_FLAGS_ANYWHERE != 0;
    if !anywhere {
        if flags & VM_FLAGS_OVERWRITE != 0 {
            let replace = || map(address, libc::MAP_FIXED);
            return crate::vmmap::changing(address, length, Some(prot), replace, Result::is_ok);
        }
        // A fixed request without `OVERWRITE` must not land anywhere else, and
        // a hint is all `mmap` will take without displacing a neighbour.
        let mapped = map(address, 0)?;
        if mapped != address {
            // SAFETY: the mapping made above, which nothing else has seen.
            unsafe { libc::munmap(mapped as *mut c_void, length as usize) };
            return Err(KERN_NO_SPACE);
        }
        return Ok(mapped);
    }
    if align_mask == page() - 1 {
        return map(0, 0);
    }
    // Reserve enough to find an aligned start in, map over that start, and
    // give back the slack either side.
    let Some(span) = length.checked_add(align_mask) else {
        return Err(KERN_NO_SPACE);
    };
    let Ok(reserved) = starnix::memory::anonymous(span as usize, libc::PROT_NONE) else {
        return Err(KERN_NO_SPACE);
    };
    let reserved = reserved.as_ptr() as u64;
    let aligned = (reserved + align_mask) & !align_mask;
    let placed = map(aligned, libc::MAP_FIXED);
    // SAFETY: the parts of the reservation outside the mapping, or all of it
    // when the mapping failed.
    unsafe {
        match placed {
            Ok(_) => {
                let tail = aligned + length;
                libc::munmap(reserved as *mut c_void, (aligned - reserved) as usize);
                libc::munmap(tail as *mut c_void, (reserved + span - tail) as usize);
            }
            Err(_) => {
                libc::munmap(reserved as *mut c_void, span as usize);
            }
        }
    }
    placed
}

/// `vm_allocate`: zero-filled anonymous memory, anywhere or at `address`.
pub fn allocate(address: u64, size: u64, flags: i32) -> Result<u64, i32> {
    if flags & !PLACEMENT_FLAGS != 0 {
        return Err(KERN_INVALID_ARGUMENT);
    }
    if size == 0 {
        return Ok(0);
    }
    let page = page();
    let Some(length) = size.checked_next_multiple_of(page) else {
        return Err(KERN_INVALID_ARGUMENT);
    };
    let length = superpage_length(flags, length)?;
    let address = match flags & VM_FLAGS_ANYWHERE {
        0 => address & !(page - 1),
        _ => 0,
    };
    let prot = libc::PROT_READ | libc::PROT_WRITE;
    place(address, length, 0, flags, Backing::Private, prot)
}

/// `vm_deallocate`, over whole pages as Mach's is.
///
/// # Safety
///
/// The range is memory whoever asked is done with.
pub unsafe fn deallocate(address: u64, size: u64) -> i32 {
    // Mach accepts a zero-length deallocation and does nothing; `munmap` calls
    // it an error.
    if size == 0 {
        return KERN_SUCCESS;
    }
    let Some((start, len)) = pages(address, size) else {
        return KERN_INVALID_ADDRESS;
    };
    // SAFETY: the caller's obligation.
    let unmap = || unsafe { libc::munmap(start as *mut c_void, len as usize) };
    match crate::vmmap::changing(start, len, None, unmap, |&rc| rc == 0) {
        0 => KERN_SUCCESS,
        _ => KERN_INVALID_ADDRESS,
    }
}

/// Fresh pages to hand a caller `size` bytes in, at the offset into the first
/// page that `address` has: where Mach's out-of-line copy puts the bytes, and
/// what `vm_deallocate(data, size)` frees again.
pub fn out_of_line(address: u64, size: u64) -> Result<(*mut u8, u64), i32> {
    let offset = address & (page() - 1);
    let Some(length) = offset.checked_add(size) else {
        return Err(KERN_INVALID_ARGUMENT);
    };
    let base = allocate(0, length, VM_FLAGS_ANYWHERE).map_err(|_| KERN_RESOURCE_SHORTAGE)?;
    Ok(((base + offset) as *mut u8, base))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ranges_pages_cover_its_ends() {
        let page = page();
        assert_eq!(pages(page + 1, 1), Some((page, page)));
        assert_eq!(pages(page - 1, 2), Some((0, 2 * page)));
        assert_eq!(pages(u64::MAX - 1, 4), None);
    }

    #[test]
    fn copying_forwards_and_backwards_keeps_the_source_as_it_was() {
        let mut bytes: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
        let base = bytes.as_mut_ptr() as u64;
        let before = bytes.clone();
        assert_eq!(unsafe { copy(base, 8_000, base + 1_000) }, KERN_SUCCESS);
        assert_eq!(&bytes[1_000..9_000], &before[..8_000]);
        let before = bytes.clone();
        assert_eq!(unsafe { copy(base + 1_000, 8_000, base) }, KERN_SUCCESS);
        assert_eq!(&bytes[..8_000], &before[1_000..9_000]);
    }

    #[test]
    fn protection_bits_mach_does_not_have_are_refused() {
        assert_eq!(protect(0, 4096, false, 0x40), KERN_INVALID_ARGUMENT);
    }

    const ANY: i32 = SUPERPAGE_SIZE_ANY << VM_FLAGS_SUPERPAGE_SHIFT;
    const TWO_MB: i32 = SUPERPAGE_SIZE_2MB << VM_FLAGS_SUPERPAGE_SHIFT;

    #[test]
    fn superpage_lengths_follow_vm_map_enter() {
        use crate::sysctl::{GuestArch, lock_guest_arch, set_guest_arch};
        let _held = lock_guest_arch(GuestArch::X86_64);
        assert_eq!(superpage_length(0, 4096), Ok(4096));
        assert_eq!(superpage_length(ANY, 4096), Ok(SUPERPAGE_SIZE));
        assert_eq!(superpage_length(TWO_MB, 4096), Err(KERN_INVALID_ARGUMENT));
        assert_eq!(
            superpage_length(TWO_MB, 2 * SUPERPAGE_SIZE),
            Ok(2 * SUPERPAGE_SIZE)
        );
        assert_eq!(
            superpage_length(3 << VM_FLAGS_SUPERPAGE_SHIFT, SUPERPAGE_SIZE),
            Err(KERN_INVALID_ARGUMENT)
        );
        set_guest_arch(GuestArch::Arm64);
        assert_eq!(
            superpage_length(ANY, SUPERPAGE_SIZE),
            Err(KERN_INVALID_ARGUMENT)
        );
        set_guest_arch(GuestArch::X86_64);
    }

    #[test]
    fn superpages_of_a_memory_object_are_refused() {
        let backing = Backing::Object { fd: -1, offset: 0 };
        let flags = VM_FLAGS_ANYWHERE | TWO_MB;
        let placed = place(0, SUPERPAGE_SIZE, 0, flags, backing, libc::PROT_READ);
        assert_eq!(placed, Err(KERN_INVALID_ARGUMENT));
    }

    /// Whether the host has 2 MiB pages to spare is the machine's business, as
    /// contiguous memory is on a Mac; what it hands out must be superpages.
    #[test]
    fn superpages_are_aligned_or_refused_for_want_of_memory() {
        use crate::sysctl::{GuestArch, lock_guest_arch};
        let _held = lock_guest_arch(GuestArch::X86_64);
        match allocate(0, 4096, VM_FLAGS_ANYWHERE | ANY) {
            Ok(placed) => {
                assert!(placed.is_multiple_of(SUPERPAGE_SIZE));
                assert_eq!(unsafe { deallocate(placed, SUPERPAGE_SIZE) }, KERN_SUCCESS);
            }
            Err(code) => assert_eq!(code, KERN_RESOURCE_SHORTAGE),
        }
    }
}
