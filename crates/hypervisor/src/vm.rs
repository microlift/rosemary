//! A task's address space as Mach names it: `mach_vm_*`, whether reached by
//! a trap or by a MIG message to the task port. Both must act on the guest's
//! space; sent to the host, they would act on the companion's own.

use crate::kernel::Kernel;
use crate::space::{ANYWHERE_MIN, Backing, GUEST_ZONE_END};
use machish::memory::Prot;

pub const KERN_SUCCESS: u32 = 0;
pub const KERN_INVALID_ADDRESS: u32 = 1;
pub const KERN_NO_SPACE: u32 = 3;
pub const KERN_INVALID_ARGUMENT: u32 = 4;
pub const KERN_NOT_SUPPORTED: u32 = 46;
pub const VM_FLAGS_ANYWHERE: u64 = 0x1;
pub const VM_FLAGS_OVERWRITE: u64 = 0x4000;
/// `MEMORY_OBJECT_NULL`: anonymous zero-fill memory.
const MEMORY_OBJECT_NULL: u32 = 0;

pub fn prot_from_bits(bits: i32) -> Prot {
    Prot {
        read: bits & libc::PROT_READ != 0,
        write: bits & libc::PROT_WRITE != 0,
        exec: bits & libc::PROT_EXEC != 0,
    }
}

fn prot_bits(p: Prot) -> i32 {
    (if p.read { libc::PROT_READ } else { 0 })
        | (if p.write { libc::PROT_WRITE } else { 0 })
        | (if p.exec { libc::PROT_EXEC } else { 0 })
}

/// Map guest range `[src, src + size)` again at `at` (or wherever `flags`
/// allow), shared or (with `copy`) as a copy, returning where and with what
/// protection: the most every source mapping allows.
fn remap(
    k: &mut Kernel,
    at: u64,
    size: u64,
    mask: u64,
    flags: u64,
    src: u64,
    copy: bool,
) -> Result<(u64, Prot), u32> {
    use crate::arm::PAGE_SIZE;
    let (src, end) = (
        src & !(PAGE_SIZE - 1),
        (src + size).next_multiple_of(PAGE_SIZE),
    );
    let pieces = |k: &Kernel| -> Result<Vec<(u64, u64, u64, crate::space::Vma)>, u32> {
        let space = k.space();
        let mut out = Vec::new();
        let mut va = src;
        while va < end {
            let (start, vma) = space.vma_at(va).ok_or(KERN_INVALID_ADDRESS)?;
            let piece_end = vma.end.min(end);
            out.push((va, piece_end, start, vma));
            va = piece_end;
        }
        Ok(out)
    };
    // Shared anonymous memory must be one set of pages under both ranges.
    if !copy {
        for (va, piece_end, _, vma) in pieces(k)? {
            if matches!(vma.backing, Backing::Anon) {
                share(k, va, piece_end - va)?;
            }
        }
    }
    let pieces = pieces(k)?;
    let prot = pieces.iter().fold(Prot::RWX, |p, (_, _, _, v)| Prot {
        read: p.read && v.prot.read,
        write: p.write && v.prot.write,
        exec: p.exec && v.prot.exec,
    });
    let mut contents = Vec::new();
    if copy {
        contents = vec![0u8; (end - src) as usize];
        let mut space = k.space();
        for (va, piece_end, _, vma) in &pieces {
            if matches!(vma.backing, Backing::Anon) && vma.prot != Prot::NONE {
                let range = (va - src) as usize..(piece_end - src) as usize;
                space
                    .copy_in(*va, &mut contents[range])
                    .map_err(|_| KERN_INVALID_ADDRESS)?;
            }
        }
    }
    let at = map(k, at, end - src, mask, flags, Prot::NONE)?;
    let mut space = k.space();
    space.unmap(at, end - src);
    for (va, piece_end, start, vma) in pieces {
        let dest = at + (va - src);
        let backing = match vma.backing {
            Backing::Anon => Backing::Anon,
            // FIXME (ACCURACY): pages written through a private file
            // mapping are read from the file again, not carried over.
            Backing::File {
                file,
                offset,
                slide,
            } => Backing::File {
                file,
                offset: offset + (va - start),
                slide,
            },
            Backing::Host { ipa } => Backing::Host {
                ipa: ipa + (va - start),
            },
            Backing::HostCopy { host } => Backing::HostCopy {
                host: host + (va - start),
            },
        };
        let anon = matches!(backing, Backing::Anon);
        space.insert(dest, piece_end - va, vma.prot, backing);
        if anon {
            let range = (va - src) as usize..(piece_end - src) as usize;
            space
                .copy_out(dest, &contents[range], crate::space::Access::Load)
                .map_err(|_| KERN_NO_SPACE)?;
        }
    }
    Ok((at, prot))
}

/// Map anonymous memory, at `at` or (with `VM_FLAGS_ANYWHERE`) wherever
/// `mask` allows, returning its address.
pub fn map(
    k: &mut Kernel,
    at: u64,
    size: u64,
    mask: u64,
    flags: u64,
    prot: Prot,
) -> Result<u64, u32> {
    let anywhere = flags & VM_FLAGS_ANYWHERE != 0;
    let size = size.next_multiple_of(if anywhere {
        crate::arm::USER_PAGE_SIZE
    } else {
        crate::arm::PAGE_SIZE
    });
    let mut space = k.space();
    let at = if anywhere {
        let align = (mask + 1).max(crate::arm::PAGE_SIZE);
        space
            .find_free(size, align, ANYWHERE_MIN)
            .ok_or(KERN_NO_SPACE)?
    } else {
        if flags & VM_FLAGS_OVERWRITE != 0 {
            space.unmap(at, size);
        } else if !space.is_free(at, size) {
            return Err(KERN_NO_SPACE);
        }
        at
    };
    space.insert(at, size, prot, Backing::Anon);
    Ok(at)
}

pub fn deallocate(k: &mut Kernel, at: u64, size: u64) {
    k.space().unmap(at, size);
}

pub fn protect(
    k: &mut Kernel,
    at: u64,
    size: u64,
    set_maximum: bool,
    prot: i32,
) -> Result<(), u32> {
    // FIXME (ACCURACY): maximum protection is not tracked, so lowering it is
    // accepted without effect.
    if set_maximum {
        return Ok(());
    }
    k.space()
        .protect(at, size, prot_from_bits(prot))
        .map_err(|_| KERN_INVALID_ADDRESS)
}

/// `mach_vm` MIG routine ids.
const MACH_VM_ALLOCATE: u32 = 4800;
const MACH_VM_DEALLOCATE: u32 = 4801;
const MACH_VM_PROTECT: u32 = 4802;
const MACH_VM_COPY: u32 = 4807;
const MACH_VM_MAP: u32 = 4811;
const MACH_VM_REMAP: u32 = 4813;
const MACH_MAKE_MEMORY_ENTRY: u32 = 4817;
/// The `mach_vm` (4800) and older `vm_map` (3800) subsystems.
const MACH_VM_SUBSYSTEM: core::ops::Range<u32> = 4800..4900;
const VM_MAP_SUBSYSTEM: core::ops::Range<u32> = 3800..3900;

/// Where a simple request's arguments start: header, then NDR record.
const SIMPLE_ARGS: usize = 32;
/// `mach_vm_map`'s are after its one port descriptor (memory object): header,
/// body count, 12-byte descriptor, NDR record.
const MAP_ARGS: usize = 48;
const MAP_OBJECT_NAME: usize = 28;
/// `_mach_make_memory_entry`'s (parent entry; size, offset, permission),
/// laid out as `mach_vm_map`'s.
const ENTRY_PARENT_NAME: usize = 28;
const ENTRY_ARGS: usize = 48;

/// Answer a `mach_vm` or `vm_map` request to the guest's task, given the
/// request, with the return code and the reply's arguments after it.
/// `None` if `id` is no VM routine.
pub fn routine(k: &mut Kernel, id: u32, req: &[u8]) -> Option<(u32, Vec<u8>)> {
    if !MACH_VM_SUBSYSTEM.contains(&id) && !VM_MAP_SUBSYSTEM.contains(&id) {
        return None;
    }
    let u32_at = |at: usize| {
        req.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let u64_at = |at: usize| {
        req.get(at..at + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    };
    let a = SIMPLE_ARGS;
    let result = match id {
        // (address, size, flags) -> address
        MACH_VM_ALLOCATE => (|| {
            let (at, size, flags) = (u64_at(a)?, u64_at(a + 8)?, u32_at(a + 16)?);
            Some(
                map(k, at, size, 0, u64::from(flags), Prot::RW).map(|at| at.to_le_bytes().to_vec()),
            )
        })(),
        // (address, size)
        MACH_VM_DEALLOCATE => (|| {
            deallocate(k, u64_at(a)?, u64_at(a + 8)?);
            Some(Ok(Vec::new()))
        })(),
        // (address, size, set_maximum, new_protection)
        MACH_VM_PROTECT => (|| {
            let (at, size, max, prot) =
                (u64_at(a)?, u64_at(a + 8)?, u32_at(a + 16)?, u32_at(a + 20)?);
            Some(protect(k, at, size, max != 0, prot as i32).map(|()| Vec::new()))
        })(),
        // (object; address, size, mask, flags, offset, copy, cur, max, inheritance) -> address
        // (source_address, size, dest_address): both must be mapped, the
        // source readable and the destination writable.
        MACH_VM_COPY => (|| {
            let (src, size, dest) = (u64_at(a)?, u64_at(a + 8)?, u64_at(a + 16)?);
            let mut data = vec![0u8; usize::try_from(size).ok()?];
            let mut space = k.space();
            let copied = space
                .copy_in(src, &mut data)
                .and_then(|()| space.copy_out(dest, &data, crate::space::Access::Write));
            Some(
                copied
                    .map(|()| Vec::new())
                    .map_err(|_| KERN_INVALID_ADDRESS),
            )
        })(),
        // (src_task; target_address, size, mask, flags, src_address, copy,
        // inheritance) -> target_address, cur_protection, max_protection
        MACH_VM_REMAP => (|| {
            let m = MAP_ARGS;
            let (at, size, mask, flags) =
                (u64_at(m)?, u64_at(m + 8)?, u64_at(m + 16)?, u32_at(m + 24)?);
            let (src, copy) = (u64_at(m + 28)?, u32_at(m + 36)? != 0);
            // SAFETY: reads a process-global constant.
            if u32_at(MAP_OBJECT_NAME)? != unsafe { mach_task_self_ } {
                eprintln!("[hv] unimplemented mach_vm_remap from another task");
                return Some(Err(KERN_NOT_SUPPORTED));
            }
            Some(
                remap(k, at, size, mask, u64::from(flags), src, copy).map(|(at, prot)| {
                    let bits = prot_bits(prot);
                    let mut out = at.to_le_bytes().to_vec();
                    out.extend(bits.to_le_bytes());
                    out.extend(bits.to_le_bytes());
                    out
                }),
            )
        })(),
        MACH_VM_MAP => (|| {
            let m = MAP_ARGS;
            let (at, size, mask, flags) =
                (u64_at(m)?, u64_at(m + 8)?, u64_at(m + 16)?, u32_at(m + 24)?);
            let (offset, cur, max) = (u64_at(m + 28)?, u32_at(m + 40)?, u32_at(m + 44)?);
            let prot = prot_from_bits(cur as i32);
            let flags = u64::from(flags);
            let mapped = match u32_at(MAP_OBJECT_NAME)? {
                MEMORY_OBJECT_NULL => map(k, at, size, mask, flags, prot),
                object => {
                    let max = prot_from_bits(max as i32);
                    map_entry(k, object, offset, at, size, mask, flags, prot, max)
                }
            };
            Some(mapped.map(|at| at.to_le_bytes().to_vec()))
        })(),
        _ => {
            eprintln!("[hv] unimplemented VM routine {id} on the guest's task");
            Some(Err(KERN_NOT_SUPPORTED))
        }
    };
    Some(match result {
        Some(Ok(args)) => (KERN_SUCCESS, args),
        Some(Err(kr)) => (kr, Vec::new()),
        None => (KERN_INVALID_ARGUMENT, Vec::new()),
    })
}

/// Answer `_mach_make_memory_entry`, whose reply carries a port and so is a
/// complex message: the port's name and the entry's size, or an error.
pub fn make_memory_entry(k: &mut Kernel, id: u32, req: &[u8]) -> Option<Result<(u32, u64), u32>> {
    if id != MACH_MAKE_MEMORY_ENTRY {
        return None;
    }
    let u32_at = |at: usize| {
        req.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let u64_at = |at: usize| {
        req.get(at..at + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    };
    let e = ENTRY_ARGS;
    let (Some(parent), Some(size), Some(offset), Some(permission)) = (
        u32_at(ENTRY_PARENT_NAME),
        u64_at(e),
        u64_at(e + 8),
        u32_at(e + 16),
    ) else {
        return Some(Err(KERN_INVALID_ARGUMENT));
    };
    // Data only: no entry the guest makes can map executable anywhere.
    let permission = permission & !(VM_PROT_EXECUTE as u32);
    // With a parent entry, or creating a new object, the address is no
    // address in this task, and the host can make the entry as asked.
    if parent != 0 || permission & MAP_MEM_NAMED_CREATE != 0 {
        return Some(host_entry(size, offset, permission, parent));
    }
    Some(share(k, offset, size).and_then(|host| host_entry(size, host, permission, 0)))
}

/// `VM_PROT_EXECUTE` and the `MAP_MEM_*` flags a permission carries.
const VM_PROT_EXECUTE: i32 = 4;
const MAP_MEM_NAMED_CREATE: u32 = 0x02_0000;

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_make_memory_entry_64(
        task: u32,
        size: *mut u64,
        offset: u64,
        permission: i32,
        handle: *mut u32,
        parent: u32,
    ) -> i32;
    fn mach_vm_map(
        task: u32,
        address: *mut u64,
        size: u64,
        mask: u64,
        flags: i32,
        object: u32,
        offset: u64,
        copy: i32,
        cur: i32,
        max: i32,
        inheritance: u32,
    ) -> i32;
}

/// A host memory entry, its port named alike in the guest.
fn host_entry(size: u64, offset: u64, permission: u32, parent: u32) -> Result<(u32, u64), u32> {
    let (mut size, mut handle) = (size, 0u32);
    // SAFETY: out-pointers to locals; acts on host objects only.
    let kr = unsafe {
        mach_make_memory_entry_64(
            mach_task_self_,
            &mut size,
            offset,
            permission as i32,
            &mut handle,
            parent,
        )
    };
    if kr != 0 {
        return Err(kr as u32);
    }
    Ok((handle, size))
}

/// The host address of guest range `[at, at + size)`, moving the range onto
/// host memory first if it is still in the RAM pool, so another process can
/// share it.
fn share(k: &mut Kernel, at: u64, size: u64) -> Result<u64, u32> {
    use crate::arm::PAGE_SIZE;
    let start = at & !(PAGE_SIZE - 1);
    let end = (at + size).next_multiple_of(PAGE_SIZE);
    let mut space = k.space();
    let Some((vma_start, vma)) = space.vma_at(start) else {
        return Err(KERN_INVALID_ADDRESS);
    };
    if vma.end < end {
        // FIXME (ACCURACY): an entry spanning several mappings is refused.
        eprintln!("[hv] unimplemented memory entry across mappings at {at:#x}");
        return Err(KERN_INVALID_ARGUMENT);
    }
    match vma.backing {
        Backing::Host { ipa } => {
            let host = space
                .phys
                .host_ptr(ipa + (start - vma_start))
                .ok_or(KERN_INVALID_ADDRESS)?;
            return Ok(host as u64 + (at - start));
        }
        Backing::HostCopy { host } => return Ok(host + (at - vma_start)),
        Backing::Anon => {}
        Backing::File { .. } => {
            eprintln!("[hv] unimplemented memory entry of a file mapping at {at:#x}");
            return Err(KERN_NOT_SUPPORTED);
        }
    }
    // The whole mapping moves, so the guest never sees part of it stale.
    let len = vma.end - vma_start;
    let mut contents = vec![0u8; len as usize];
    if vma.prot.read {
        space
            .copy_in(vma_start, &mut contents)
            .map_err(|_| KERN_INVALID_ADDRESS)?;
    }
    let host_len = len.next_multiple_of(crate::phys::HOST_PAGE);
    let host = crate::phys::PhysMemory::alloc_host_data(host_len).map_err(|_| KERN_NO_SPACE)?;
    // SAFETY: fresh host memory of `host_len >= len` bytes.
    unsafe { core::ptr::copy_nonoverlapping(contents.as_ptr(), host.as_ptr(), contents.len()) };
    let ipa = space.phys.insert_host(host, host_len, true).map_err(|e| {
        eprintln!("[hv] could not share guest memory at {at:#x}: {e}");
        KERN_NO_SPACE
    })?;
    space.unmap(vma_start, len);
    space.insert(vma_start, len, vma.prot, Backing::Host { ipa });
    Ok(host.as_ptr() as u64 + (at - vma_start))
}

/// Map host memory entry `object` into the guest: into the companion first,
/// as data only, then into stage 2 and the guest's space.
#[allow(clippy::too_many_arguments)]
fn map_entry(
    k: &mut Kernel,
    object: u32,
    offset: u64,
    at: u64,
    size: u64,
    mask: u64,
    flags: u64,
    prot: Prot,
    max: Prot,
) -> Result<u64, u32> {
    const VM_FLAGS_ANYWHERE: i32 = 1;
    const VM_INHERIT_NONE: u32 = 2;
    let data = |p: Prot| {
        (if p.read { libc::PROT_READ } else { 0 }) | (if p.write { libc::PROT_WRITE } else { 0 })
    };
    let host_len = size.next_multiple_of(crate::phys::HOST_PAGE);
    let mut host = 0u64;
    // SAFETY: maps into our own task; neither protection includes execute.
    let kr = unsafe {
        mach_vm_map(
            mach_task_self_,
            &mut host,
            host_len,
            0,
            VM_FLAGS_ANYWHERE,
            object,
            offset,
            0,
            data(prot),
            data(max),
            VM_INHERIT_NONE,
        )
    };
    if kr != 0 {
        return Err(kr as u32);
    }
    let host = core::ptr::NonNull::new(host as *mut u8).unwrap();
    let inserted = k.space().phys.insert_host(host, host_len, max.write);
    let at = map(k, at, size, mask, flags, prot)?;
    let len = size.next_multiple_of(crate::arm::PAGE_SIZE);
    let prot = Prot {
        exec: false,
        ..prot
    };
    if k.options().trace_syscalls {
        eprintln!(
            "[hv] memory entry {object:#x} +{offset:#x}, {size:#x} bytes at {at:#x} {prot:?}/{max:?}: {}",
            crate::phys::describe_host_region(host.as_ptr() as u64)
        );
    }
    match inserted {
        Ok(ipa) => {
            let mut space = k.space();
            space.unmap(at, len);
            space.insert(at, len, prot, Backing::Host { ipa });
        }
        // Memory stage 2 cannot take (a file's pages, or memory
        // Hypervisor.framework will not map read-only) is copied instead.
        // Read-only memory is copied on touch, and again after the guest
        // hears from the memory's owner.
        Err(e) if !max.write => {
            let mut space = k.space();
            space.unmap(at, len);
            let host = host.as_ptr() as u64;
            space.insert(at, len, prot, Backing::HostCopy { host });
            if k.options().trace_syscalls {
                eprintln!("[hv] read-only memory entry {object:#x} copied on touch: {e}");
            }
        }
        // A writable private copy is the guest's own from here on.
        // FIXME (ACCURACY): it misses later writes to the file it came from
        // in pages the guest has not written.
        Err(e) if crate::phys::host_private_copy(host.as_ptr() as u64) => {
            if prot.read {
                // SAFETY: `host` maps at least `size` readable bytes.
                let data = unsafe { core::slice::from_raw_parts(host.as_ptr(), size as usize) };
                let _ = k.space().copy_out(at, data, crate::space::Access::Load);
            }
            unmap_host(host.as_ptr() as u64, host_len);
            if k.options().trace_syscalls {
                eprintln!("[hv] copied read-only memory entry {object:#x}: {e}");
            }
        }
        Err(e) => {
            eprintln!(
                "[hv] refusing to map memory entry {object:#x} of {size:#x} bytes: {e}; {}",
                crate::phys::describe_host_region(host.as_ptr() as u64)
            );
            unmap_host(host.as_ptr() as u64, host_len);
            deallocate(k, at, len);
            return Err(KERN_NOT_SUPPORTED);
        }
    }
    Ok(at)
}

fn unmap_host(addr: u64, size: u64) {
    unsafe extern "C" {
        fn mach_vm_deallocate(task: u32, address: u64, size: u64) -> i32;
    }
    // SAFETY: a mapping this module made in our own task and no longer uses.
    unsafe { mach_vm_deallocate(mach_task_self_, addr, size) };
}

/// Reserve, with no access, every free range of this task below
/// [`GUEST_ZONE_END`], so nothing the host maps into the companion from now
/// on can land where the guest maps its own memory.
pub fn reserve_guest_zone() {
    const VM_FLAGS_FIXED: i32 = 0;
    const VM_PROT_NONE: i32 = 0;
    const VM_INHERIT_NONE: u32 = 2;
    for (start, end) in crate::phys::host_holes(ANYWHERE_MIN, GUEST_ZONE_END) {
        let mut at = start;
        // SAFETY: claims free address space in our own task.
        let kr = unsafe {
            mach_vm_map(
                mach_task_self_,
                &mut at,
                end - start,
                0,
                VM_FLAGS_FIXED,
                MEMORY_OBJECT_NULL,
                0,
                0,
                VM_PROT_NONE,
                VM_PROT_NONE,
                VM_INHERIT_NONE,
            )
        };
        // Below the task's lowest address nothing can be mapped anyway.
        if kr != 0 && kr as u32 != KERN_INVALID_ADDRESS {
            eprintln!(
                "rosemary-hv: could not reserve [{start:#x}, {end:#x}) for the guest: {kr:#x}"
            );
        }
    }
}

/// Make memory a host service mapped into this task visible to the guest at
/// the same address, as it would be in a task of the guest's own: `va` is
/// above the guest's zone, unmapped in the guest, and in shared memory that
/// is not a file's and not yet in stage 2. Returns whether it did.
pub fn adopt(k: &mut Kernel, va: u64) -> bool {
    if va < GUEST_ZONE_END {
        return false;
    }
    let Some((start, len, writable, max_writable)) = crate::phys::host_shared_data(va) else {
        return false;
    };
    let mut space = k.space();
    if space.phys.holds_host(start, len) || !space.is_free(start, len) {
        return false;
    }
    let host = core::ptr::NonNull::new(start as *mut u8).unwrap();
    let prot = Prot {
        read: true,
        write: writable,
        exec: false,
    };
    let shared = space.phys.insert_host(host, len, max_writable);
    let how = if shared.is_ok() {
        "shared"
    } else {
        "copied on touch"
    };
    match shared {
        Ok(ipa) => space.insert(start, len, prot, Backing::Host { ipa }),
        // As in `map_entry`, read-only memory stage 2 cannot take is copied
        // on touch.
        Err(_) if !max_writable => {
            space.insert(start, len, prot, Backing::HostCopy { host: start });
        }
        Err(e) => {
            eprintln!(
                "[hv] refusing host memory at {va:#x} for the guest: {e}; {}",
                crate::phys::describe_host_region(start)
            );
            return false;
        }
    }
    if k.options().trace_syscalls {
        eprintln!("[hv] adopted host memory [{start:#x}, +{len:#x}) at {va:#x} ({how})");
    }
    true
}
