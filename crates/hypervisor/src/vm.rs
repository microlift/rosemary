//! A task's address space as Mach names it: `mach_vm_*`, whether reached by
//! a trap or by a MIG message to the task port. Both must act on the guest's
//! space; sent to the host, they would act on the companion's own.

use crate::kernel::Kernel;
use crate::phys::PhysError;
use crate::space::{ANYWHERE_MIN, Backing, GUEST_ZONE_END, Inherit, PAGE_ZERO_END};
use machish::memory::Prot;

pub const KERN_SUCCESS: u32 = 0;
pub const KERN_INVALID_ADDRESS: u32 = 1;
pub const KERN_NO_SPACE: u32 = 3;
pub const KERN_INVALID_ARGUMENT: u32 = 4;
const KERN_RESOURCE_SHORTAGE: u32 = 6;
pub const KERN_NOT_SUPPORTED: u32 = 46;
pub const VM_FLAGS_ANYWHERE: u64 = 0x1;
pub const VM_FLAGS_OVERWRITE: u64 = 0x4000;
const VM_FLAGS_PURGABLE: u64 = 0x2;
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
    let (src, end) = crate::space::page_range(src, size).ok_or(KERN_INVALID_ADDRESS)?;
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
    if copy {
        let len = end - src;
        let overlaps = flags & VM_FLAGS_ANYWHERE == 0
            && flags & VM_FLAGS_OVERWRITE != 0
            && at < end
            && at.saturating_add(len) > src;
        // Only an overlapping overwrite needs the entire snapshot before mapping.
        let mut buf = Vec::new();
        if overlaps {
            buf.try_reserve_exact(len as usize)
                .map_err(|_| KERN_RESOURCE_SHORTAGE)?;
            buf.resize(len as usize, 0);
            k.space()
                .copy_in(src, &mut buf)
                .map_err(|_| KERN_INVALID_ADDRESS)?;
        } else {
            buf.resize(crate::arm::page_size() as usize, 0);
        }
        let at = map(k, at, len, mask, flags, Prot::NONE)?;
        let mut space = k.space();
        for off in (0..len).step_by(buf.len()) {
            if !overlaps && space.copy_in(src + off, &mut buf).is_err() {
                space.unmap(at, len);
                return Err(KERN_INVALID_ADDRESS);
            }
            if space
                .copy_out(at + off, &buf, crate::space::Access::Load)
                .is_err()
            {
                space.unmap(at, len);
                return Err(KERN_RESOURCE_SHORTAGE);
            }
        }
        for (va, piece_end, _, vma) in pieces {
            space
                .protect(at + (va - src), piece_end - va, vma.prot)
                .map_err(|_| KERN_INVALID_ADDRESS)?;
        }
        return Ok((at, prot));
    }
    let at = map(k, at, end - src, mask, flags, Prot::NONE)?;
    let mut space = k.space();
    space.unmap(at, end - src);
    for (va, piece_end, start, vma) in pieces {
        let dest = at + (va - src);
        let backing = match vma.backing {
            Backing::Anon => return Err(KERN_INVALID_ADDRESS),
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
        space.insert(dest, piece_end - va, vma.prot, backing);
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
        crate::arm::page_size()
    });
    let mut space = k.space();
    let at = if anywhere {
        let align = (mask + 1).max(crate::arm::page_size());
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
    if flags & VM_FLAGS_PURGABLE != 0 {
        space.set_purgeable(at, size);
    }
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
const MACH_VM_INHERIT: u32 = 4803;
const MACH_VM_COPY: u32 = 4807;
const MACH_VM_MAP: u32 = 4811;
const MACH_VM_REMAP: u32 = 4813;
const MACH_VM_REGION: u32 = 4816;
const MACH_MAKE_MEMORY_ENTRY: u32 = 4817;
const MACH_VM_PURGABLE_CONTROL: u32 = 4818;
const MACH_VM_DEFERRED_RECLAMATION_BUFFER_ALLOCATE: u32 = 4822;
const MACH_VM_DEFERRED_RECLAMATION_BUFFER_FLUSH: u32 = 4823;
const MACH_VM_RANGE_CREATE: u32 = 4825;
const MACH_VM_DEFERRED_RECLAMATION_BUFFER_RESIZE: u32 = 4826;
const MACH_VM_DEFERRED_RECLAMATION_BUFFER_QUERY: u32 = 4828;
const MACH_VM_REALLOCATE: u32 = 4829;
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

/// Whether [`routine`] answers `id` from the target task's memory alone, with no
/// port or address of the caller's.
pub fn acts_on_one_task(id: u32) -> bool {
    matches!(
        id,
        MACH_VM_ALLOCATE
            | MACH_VM_DEALLOCATE
            | MACH_VM_PROTECT
            | MACH_VM_INHERIT
            | MACH_VM_COPY
            | MACH_VM_REALLOCATE
    )
}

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
        // (address, size, new_inheritance)
        MACH_VM_INHERIT => (|| {
            let (at, size, inherit) = (u64_at(a)?, u64_at(a + 8)?, u32_at(a + 16)?);
            Some(inherit_range(k, at, size, inherit).map(|()| Vec::new()))
        })(),
        // (object; address, size, mask, flags, offset, copy, cur, max, inheritance) -> address
        // (source_address, size, dest_address): both must be mapped, the
        // source readable and the destination writable.
        MACH_VM_COPY => (|| {
            let (src, size, dest) = (u64_at(a)?, u64_at(a + 8)?, u64_at(a + 16)?);
            let mut space = k.space();
            let range_mapped = |at: u64| {
                at.checked_add(size)
                    .is_some_and(|end| end <= crate::space::user_end() && space.covers(at, end))
            };
            if size != 0 && (!range_mapped(src) || !range_mapped(dest)) {
                return Some(Err(KERN_INVALID_ADDRESS));
            }
            // FIXME (ACCURACY): large copies need a page snapshot instead of a bounce buffer.
            if size > crate::syscall::MAX_BOUNCE as u64 {
                return Some(Err(KERN_RESOURCE_SHORTAGE));
            }
            let mut data = Vec::new();
            if data.try_reserve_exact(size as usize).is_err() {
                return Some(Err(KERN_RESOURCE_SHORTAGE));
            }
            data.resize(size as usize, 0);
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
        // (address, control, state) -> state
        MACH_VM_PURGABLE_CONTROL => (|| {
            let (at, control, state) = (u64_at(a)?, u32_at(a + 8)?, u32_at(a + 12)?);
            Some(purgable_control(k, at, control, state).map(|s| s.to_le_bytes().to_vec()))
        })(),
        // (src, src_size, dst, dst_size, align_mask, options, flags) -> dst
        MACH_VM_REALLOCATE => (|| {
            let r = Reallocation {
                src: u64_at(a)?,
                src_size: u64_at(a + 8)?,
                dst: u64_at(a + 16)?,
                dst_size: u64_at(a + 24)?,
                mask: u64_at(a + 32)?,
                options: u32_at(a + 40)?,
                flags: u64::from(u32_at(a + 44)?),
            };
            Some(reallocate(k, &r).map(|at| at.to_le_bytes().to_vec()))
        })(),
        // (len, max_len) -> address, next sample time
        MACH_VM_DEFERRED_RECLAMATION_BUFFER_ALLOCATE => (|| {
            let (len, max_len) = (u32_at(a)?, u32_at(a + 4)?);
            Some(crate::reclaim::allocate(k, len, max_len).map(words))
        })(),
        // (num_entries_to_reclaim) -> bytes_reclaimed, next sample time
        MACH_VM_DEFERRED_RECLAMATION_BUFFER_FLUSH => {
            u32_at(a).map(|count| crate::reclaim::flush(k, count).map(words))
        }
        // (new_len) -> bytes_reclaimed, next sample time
        MACH_VM_DEFERRED_RECLAMATION_BUFFER_RESIZE => {
            u32_at(a).map(|len| crate::reclaim::resize(k, len).map(words))
        }
        // () -> address, size
        MACH_VM_DEFERRED_RECLAMATION_BUFFER_QUERY => Some(Ok(words(crate::reclaim::query(k)))),
        // (flavor, recipes: count, then bytes)
        MACH_VM_RANGE_CREATE => (|| {
            let (flavor, count) = (u32_at(a)?, u32_at(a + 4)? as usize);
            let recipes = req.get(a + 8..a + 8 + count)?;
            Some(range_create(k, flavor, recipes).map(|()| Vec::new()))
        })(),
        MACH_VM_MAP => (|| {
            let m = MAP_ARGS;
            let (at, size, mask, flags) =
                (u64_at(m)?, u64_at(m + 8)?, u64_at(m + 16)?, u32_at(m + 24)?);
            let (offset, copy) = (u64_at(m + 28)?, u32_at(m + 36)? != 0);
            let (cur, max) = (u32_at(m + 40)?, u32_at(m + 44)?);
            let inherit = u32_at(m + 48)?;
            let prot = prot_from_bits(cur as i32);
            let flags = u64::from(flags);
            let mapped = match u32_at(MAP_OBJECT_NAME)? {
                MEMORY_OBJECT_NULL => map(k, at, size, mask, flags, prot),
                object => {
                    let max = prot_from_bits(max as i32);
                    map_entry(k, object, offset, copy, at, size, mask, flags, prot, max)
                }
            };
            let mapped = mapped.and_then(|at| {
                inherit_range(k, at, size, inherit)?;
                Ok(at)
            });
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

/// Two words of reply arguments.
fn words((a, b): (u64, u64)) -> Vec<u8> {
    [a.to_le_bytes(), b.to_le_bytes()].concat()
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
    use crate::arm::page_size;
    let start = at & !(page_size() - 1);
    let end = (at + size).next_multiple_of(page_size());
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
                .phys()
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
    let ipa = space
        .phys()
        .insert_host(host, host_len, true)
        .map_err(|e| {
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
    copy: bool,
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
            i32::from(copy),
            data(prot),
            data(max),
            VM_INHERIT_NONE,
        )
    };
    if kr != 0 {
        return Err(kr as u32);
    }
    let host = core::ptr::NonNull::new(host as *mut u8).unwrap();
    let inserted = k.space().phys().insert_host(host, host_len, max.write);
    let at = map(k, at, size, mask, flags, prot)?;
    let len = size.next_multiple_of(crate::arm::page_size());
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
    for (start, end) in crate::phys::host_holes(PAGE_ZERO_END, GUEST_ZONE_END) {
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
    // Another thread faulting on the same region adopted it first.
    if space.vma_at(va).is_some() {
        return true;
    }
    // xnu merges a new mapping into the entry of an adjacent one of the same
    // object, so part of the host region may be in the guest already.
    let Some((start, end)) = space
        .gap_around(va, start, start + len)
        .and_then(|(s, e)| space.phys().unheld_around(va, s, e))
    else {
        return false;
    };
    let len = end - start;
    let host = core::ptr::NonNull::new(start as *mut u8).unwrap();
    let prot = Prot {
        read: true,
        write: writable,
        exec: false,
    };
    // Memory the host may replace is shared only while it can be watched,
    // and the companion reaches it through a view that cannot change under
    // the guest before it is retired.
    let watched = crate::watch::HostMapping::capture(start, len, max_writable)
        .and_then(|mapping| Some((mapping.view()?, mapping)));
    let shared = match watched {
        Some((view, mapping)) => space
            .phys()
            .insert_host_viewed(host, len, max_writable, view)
            .map(|ipa| (ipa, mapping)),
        None => Err(PhysError::Unwatchable(start)),
    };
    let how = if shared.is_ok() {
        "shared"
    } else {
        "copied on touch"
    };
    match shared {
        Ok((ipa, mapping)) => {
            crate::watch::add(ipa, mapping);
            space.insert(start, len, prot, Backing::Host { ipa });
        }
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

/// Drop host memory [`crate::watch`] found the host kernel has unmapped or
/// replaced behind the guest's back from the guest and from stage 2. Every
/// vCPU's TLB is flushed between the two, so none can still reach the old pages.
pub fn retire_stale_host(k: &mut Kernel) {
    if crate::watch::stale_pending() {
        retire_stale_host_now(k);
    }
}

/// As [`retire_stale_host`], also waiting for any other thread that is at it,
/// for a caller about to give the guest an address the host has mapped anew:
/// a region taken off the queue may still be mapped there.
pub fn retire_stale_host_now(k: &mut Kernel) {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let turn = TURN.lock().unwrap();
    if !crate::watch::stale_pending() {
        return;
    }
    let timer = crate::stats::start();
    let retired = k.space().retire_stale_host();
    // A fork shares host memory, so other processes may map it too.
    for process in crate::process::all() {
        if !std::sync::Arc::ptr_eq(&process, &k.process) {
            process.space().unmap_retired(&retired);
        }
    }
    drop(turn);
    crate::stats::event(crate::stats::Event::RetireStale, timer);
    if retired.is_empty() {
        return;
    }
    if let Err(why) = k.flush_tlb_now() {
        // Left in stage 2: leaked, but nothing can reach it.
        eprintln!(
            "[hv] keeping {} stale host regions in stage 2: {why}",
            retired.len()
        );
        return;
    }
    let space = k.space();
    for (ipa, _) in retired {
        if let Err(e) = space.phys().remove_host(ipa) {
            eprintln!("[hv] could not remove stale host region at IPA {ipa:#x}: {e}");
        }
    }
}

/// Set what a forked child gets of [at, at + size), as `mach_vm_inherit`
/// and `minherit` do.
pub fn inherit_range(k: &Kernel, at: u64, size: u64, raw: u32) -> Result<(), u32> {
    let inherit = Inherit::from_raw(raw).ok_or(KERN_INVALID_ARGUMENT)?;
    k.space()
        .set_inherit(at, size, inherit)
        .map_err(|_| KERN_INVALID_ADDRESS)
}

/// The options `mach_vm_reallocate` takes; without this one the source is unmapped.
const VM_REALLOCATE_ZERO_FILL_SOURCE: u32 = 0x1;
/// `VM_FLAGS_ALIAS_MASK`: the VM tag, which is not tracked.
const VM_FLAGS_ALIAS_MASK: u64 = 0xff00_0000;

struct Reallocation {
    src: u64,
    src_size: u64,
    dst: u64,
    dst_size: u64,
    mask: u64,
    options: u32,
    flags: u64,
}

/// `mach_vm_reallocate`: move the pages of `[src, src + src_size)` to the
/// start of `dst_size` bytes at `dst` or, with `VM_FLAGS_ANYWHERE`, in place
/// if the space after the source is free and else wherever `mask` allows.
/// Returns where. The rest is zero-filled, with the source's first mapping's
/// protection and inheritance; the source is left unmapped or zero-filled.
fn reallocate(k: &mut Kernel, r: &Reallocation) -> Result<u64, u32> {
    use crate::arm::USER_PAGE_SIZE;
    let anywhere = r.flags & VM_FLAGS_ANYWHERE != 0;
    let aligned = |v: u64| v.is_multiple_of(USER_PAGE_SIZE);
    let valid = r.options & !VM_REALLOCATE_ZERO_FILL_SOURCE == 0
        && r.flags & !(VM_FLAGS_ANYWHERE | VM_FLAGS_OVERWRITE | VM_FLAGS_ALIAS_MASK) == 0
        && aligned(r.src)
        && aligned(r.src_size)
        && aligned(r.dst_size)
        && (anywhere || aligned(r.dst))
        && r.src_size != 0
        && r.dst_size >= r.src_size
        && r.src.checked_add(r.dst_size).is_some();
    if !valid {
        return Err(KERN_INVALID_ARGUMENT);
    }
    let end = r.src + r.src_size;
    let grow = r.dst_size - r.src_size;
    let mut space = k.space();
    if end > crate::space::user_end() || !space.covers(r.src, end) {
        return Err(KERN_INVALID_ADDRESS);
    }
    let first = space.vma_at(r.src).unwrap().1;
    let extend =
        |space: &mut crate::space::GuestSpace, at: u64, len: u64, from: &crate::space::Vma| {
            if len != 0 {
                space.insert(at, len, from.prot, Backing::Anon);
                space.set_inherit(at, len, from.inherit).unwrap();
            }
        };
    if anywhere && r.src & r.mask == 0 && (grow == 0 || space.hint_ok(end, grow)) {
        extend(&mut space, end, grow, &first);
        return Ok(r.src);
    }
    if !space.relocatable(r.src, end) {
        eprintln!(
            "[hv] unimplemented mach_vm_reallocate of memory a fork shares at {:#x}",
            r.src
        );
        return Err(KERN_NOT_SUPPORTED);
    }
    let dst = if anywhere {
        let align = (r.mask + 1).max(USER_PAGE_SIZE);
        space
            .find_free(r.dst_size, align, ANYWHERE_MIN)
            .ok_or(KERN_NO_SPACE)?
    } else {
        let dst_end = r
            .dst
            .checked_add(r.dst_size)
            .filter(|&e| e <= crate::space::user_end())
            .ok_or(KERN_INVALID_ADDRESS)?;
        if r.dst & r.mask != 0 {
            return Err(KERN_INVALID_ADDRESS);
        }
        if r.flags & VM_FLAGS_OVERWRITE == 0 {
            if !space.is_free(r.dst, r.dst_size) {
                return Err(KERN_NO_SPACE);
            }
        } else if r.dst < end && r.src < dst_end {
            return Err(KERN_INVALID_ADDRESS);
        } else {
            // Before the unmap, so a shortage leaves the destination as it was.
            space
                .prepare_relocation(r.src, end, r.dst)
                .map_err(|_| KERN_RESOURCE_SHORTAGE)?;
            space.unmap(r.dst, r.dst_size);
        }
        r.dst
    };
    let mut source = Vec::new();
    if r.options & VM_REALLOCATE_ZERO_FILL_SOURCE != 0 {
        let mut va = r.src;
        while va < end {
            let vma = space.vma_at(va).unwrap().1;
            let piece_end = vma.end.min(end);
            source.push((va, piece_end - va, vma));
            va = piece_end;
        }
    }
    space
        .relocate(r.src, end, dst)
        .map_err(|_| KERN_RESOURCE_SHORTAGE)?;
    extend(&mut space, dst + r.src_size, grow, &first);
    for (at, len, vma) in source {
        extend(&mut space, at, len, &vma);
    }
    Ok(dst)
}

/// `vm_purgable_t` controls and `VM_PURGABLE_*` states.
const VM_PURGABLE_SET_STATE: u32 = 0;
const VM_PURGABLE_GET_STATE: u32 = 1;
const VM_PURGABLE_PURGE_ALL: u32 = 2;
const VM_PURGABLE_STATE_MASK: u32 = 3;
/// The state, volatile group, behavior and ordering bits a caller may set.
const VM_PURGABLE_ALL_MASKS: u32 = 0x0000_1fff;

/// `mach_vm_purgable_control` on the guest's task, returning the state the
/// call reports: the old one when setting.
///
/// FIXME (ACCURACY): volatile memory is never purged, so no allocation is
/// ever reported `VM_PURGABLE_EMPTY`; xnu may purge it under pressure.
pub fn purgable_control(k: &mut Kernel, at: u64, control: u32, state: u32) -> Result<u32, u32> {
    if control == VM_PURGABLE_PURGE_ALL {
        return Ok(state);
    }
    let mut space = k.space();
    let current = space.purgeable_state(at).ok_or(KERN_INVALID_ARGUMENT)?;
    match control {
        VM_PURGABLE_GET_STATE => Ok(*current),
        VM_PURGABLE_SET_STATE if state & !VM_PURGABLE_ALL_MASKS == 0 => {
            let old = *current;
            *current = state & VM_PURGABLE_STATE_MASK;
            Ok(old)
        }
        _ => Err(KERN_INVALID_ARGUMENT),
    }
}

/// `MACH_VM_RANGE_FLAVOR_V1` and its 24-byte recipe: flags (48 bits), range
/// tag and VM tag packed in one word, then the range's bounds.
const MACH_VM_RANGE_FLAVOR_V1: u32 = 1;
const RANGE_RECIPE_SIZE: usize = 24;
const RANGE_FLAGS_MASK: u64 = (1 << 48) - 1;
const RANGE_TAG_SHIFT: u64 = 48;
const RANGE_TAG_MASK: u64 = 0xff;
/// The only tag a task may create: VA for its own fixed allocations.
const MACH_VM_RANGE_FIXED: u64 = 2;

/// `mach_vm_range_create`: delegate ranges of the guest's VA to it, which
/// anywhere placement then avoids.
///
/// FIXME (ACCURACY): a recipe's VM tag is not applied, as VM tags are not
/// tracked.
fn range_create(k: &mut Kernel, flavor: u32, recipes: &[u8]) -> Result<(), u32> {
    use crate::arm::USER_PAGE_SIZE;
    if flavor != MACH_VM_RANGE_FLAVOR_V1
        || recipes.is_empty()
        || !recipes.len().is_multiple_of(RANGE_RECIPE_SIZE)
    {
        return Err(KERN_INVALID_ARGUMENT);
    }
    let word = |r: &[u8], at: usize| u64::from_le_bytes(r[at..at + 8].try_into().unwrap());
    let mut ranges = Vec::new();
    for r in recipes.chunks(RANGE_RECIPE_SIZE) {
        let packed = word(r, 0);
        let (min, max) = (word(r, 8), word(r, 16));
        let valid = packed & RANGE_FLAGS_MASK == 0
            && (packed >> RANGE_TAG_SHIFT) & RANGE_TAG_MASK == MACH_VM_RANGE_FIXED
            && min < max
            && min.is_multiple_of(USER_PAGE_SIZE)
            && max.is_multiple_of(USER_PAGE_SIZE)
            && min >= PAGE_ZERO_END
            && max <= GUEST_ZONE_END;
        if !valid {
            return Err(KERN_INVALID_ARGUMENT);
        }
        ranges.push((min, max));
    }
    if !k.space().add_fixed_ranges(&ranges) {
        return Err(KERN_INVALID_ARGUMENT);
    }
    Ok(())
}

/// `vm_region_flavor_t`s, and how many `int`s each one's info fills.
const VM_REGION_BASIC_INFO_64: u32 = 9;
const VM_REGION_BASIC_INFO: u32 = 10;
const VM_REGION_TOP_INFO: u32 = 12;
const VM_REGION_EXTENDED_INFO: u32 = 13;
const BASIC_INFO_64_COUNT: u32 = 9;
const BASIC_INFO_COUNT: u32 = 8;
const TOP_INFO_COUNT: u32 = 5;
const EXTENDED_INFO_COUNT: u32 = 9;
/// Older callers ask for extended info without `pages_reusable`.
const EXTENDED_INFO_COUNT_LEGACY: u32 = 8;
const VM_INHERIT_COPY: u32 = 1;
const VM_PROT_ALL: u32 = 7;
/// `SM_*` share modes.
const SM_COW: u8 = 1;
const SM_PRIVATE: u8 = 2;
const SM_EMPTY: u8 = 3;
const SM_SHARED: u8 = 4;

/// Answer `mach_vm_region`, whose reply carries a port (the null object
/// name) and so is a complex message: the region's address and size, then
/// the info count and info. `None` if `id` is another routine.
///
/// FIXME (ACCURACY): maximum protection, inheritance, wiring and VM tags are
/// not tracked, so regions report `VM_PROT_ALL`, `VM_INHERIT_COPY`, no
/// wiring and tag 0; resident counts are in 16 KiB pages any part of which
/// is populated.
pub fn region(k: &mut Kernel, id: u32, req: &[u8]) -> Option<Result<Vec<u8>, u32>> {
    use crate::arm::USER_PAGE_SIZE;
    if id != MACH_VM_REGION {
        return None;
    }
    let a = SIMPLE_ARGS;
    let (Some(at), Some(flavor), Some(count)) = (
        req.get(a..a + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap())),
        req.get(a + 8..a + 12)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap())),
        req.get(a + 12..a + 16)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap())),
    ) else {
        return Some(Err(KERN_INVALID_ARGUMENT));
    };
    let mut space = k.space();
    let found = space.vma_at(at).or_else(|| space.vma_after(at));
    let Some((start, vma)) = found else {
        return Some(Err(KERN_INVALID_ADDRESS));
    };
    let size = vma.end - start;
    let resident = (start..vma.end)
        .step_by(USER_PAGE_SIZE as usize)
        .filter(|&p| space.resident_pages(p, (p + USER_PAGE_SIZE).min(vma.end)) != 0)
        .count() as u32;
    let shared = matches!(vma.backing, Backing::Host { .. } | Backing::HostCopy { .. });
    let (offset, share_mode) = match &vma.backing {
        Backing::File { offset, .. } => (*offset, SM_COW),
        _ if shared => (0, SM_SHARED),
        _ if resident == 0 => (0, SM_EMPTY),
        _ => (0, SM_PRIVATE),
    };
    let prot = prot_bits(vma.prot) as u32;
    let mut words: Vec<u32> = match flavor {
        VM_REGION_BASIC_INFO_64 if count >= BASIC_INFO_64_COUNT => vec![
            prot,
            VM_PROT_ALL,
            VM_INHERIT_COPY,
            u32::from(shared),
            0,
            offset as u32,
            (offset >> 32) as u32,
            0,
            0,
        ],
        VM_REGION_BASIC_INFO if count >= BASIC_INFO_COUNT => vec![
            prot,
            VM_PROT_ALL,
            VM_INHERIT_COPY,
            u32::from(shared),
            0,
            offset as u32,
            0,
            0,
        ],
        VM_REGION_TOP_INFO if count >= TOP_INFO_COUNT => {
            let (private, shared_resident) = if shared { (0, resident) } else { (resident, 0) };
            // An object id only needs to tell objects apart.
            let obj_id = (start / USER_PAGE_SIZE) as u32;
            vec![obj_id, 1, private, shared_resident, u32::from(share_mode)]
        }
        VM_REGION_EXTENDED_INFO if count >= EXTENDED_INFO_COUNT_LEGACY => {
            let external_pager = u8::from(matches!(vma.backing, Backing::File { .. }));
            let packed = u32::from(external_pager) << 16 | u32::from(share_mode) << 24;
            let mut w = vec![prot, 0, resident, 0, 0, 0, 1, packed];
            if count >= EXTENDED_INFO_COUNT {
                w.push(0);
            }
            w
        }
        _ => return Some(Err(KERN_INVALID_ARGUMENT)),
    };
    words.truncate(count as usize);
    let mut out = start.to_le_bytes().to_vec();
    out.extend(size.to_le_bytes());
    out.extend((words.len() as u32).to_le_bytes());
    for w in words {
        out.extend(w.to_le_bytes());
    }
    Some(Ok(out))
}
