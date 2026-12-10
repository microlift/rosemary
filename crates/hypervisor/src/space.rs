//! The guest's virtual address space: stage-1 translation tables at the
//! [`crate::arm::granule`], owned and edited by the host, plus the VM map they
//! are built from.

use std::collections::BTreeMap;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use machish::memory::{AddressSpace, Placement, Prot};
use machish::raw::Word;

use crate::arm::{MAX_PAGE_SIZE, TLBI_VA_SHIFT, USER_PAGE_SIZE, page_size, pte};
use crate::hvf::HvIpa;
use crate::phys::{PhysError, PhysMemory};
use crate::slide::SlideInfo;

/// Base of the kernel half (TTBR1), where the vector page lives.
pub const KERNEL_BASE: u64 = 0xffff_ff80_0000_0000;
/// Lowest address an unhinted allocation picks: above a 64-bit image's 4 GiB
/// page zero. Fixed mappings may still go lower, which is the point.
pub const ANYWHERE_MIN: u64 = 0x1_0000_0000;
/// One past the highest user address TTBR0 translates.
pub fn user_end() -> u64 {
    1 << crate::arm::va_bits()
}
/// One past the guest's own allocations. The companion reserves everything
/// free below this before it allocates anything, so memory the host maps
/// into this task later (the RAM pool, or a service mapping memory into us)
/// lands above it, never on a guest mapping. See [`crate::vm::adopt`].
pub const GUEST_ZONE_END: u64 = 0x7000_0000_0000;

static ZERO_PAGE: [u8; MAX_PAGE_SIZE as usize] = [0; MAX_PAGE_SIZE as usize];

#[derive(Clone, Debug)]
pub enum Backing {
    /// Zero-fill pages from the RAM pool, allocated on first touch.
    Anon,
    /// Pool pages filled from `file` at `offset` (for the region's first page) on first touch.
    ///
    /// Copied, never mapped: a host page-cache page of a signed binary is typed
    /// executable by SPTM, and inserting one into a stage-2 table panics the
    /// host kernel (`VIOLATION_ILLEGAL_MAPPING_TYPE`).
    File {
        file: Arc<std::fs::File>,
        offset: u64,
        /// Shared cache slide info rebasing the pointers in these pages.
        slide: Option<Arc<SlideInfo>>,
    },
    /// Host memory already in guest physical space; the region's first page is at `ipa`.
    /// Only for anonymous host memory, for the reason given on `File`.
    Host { ipa: HvIpa },
    /// Read-only host shared memory, which Hypervisor.framework will not map:
    /// pool pages copied from the region's first byte at `host` on touch.
    /// [`GuestSpace::drop_host_copies`] invalidates them whenever the guest
    /// may have been told the memory changed, so the next touch copies it
    /// afresh. An invalidated leaf keeps its page's address, and the page
    /// stays this mapping's until it is unmapped: a vCPU still reading it
    /// through a stale TLB entry then sees old contents, never reused memory.
    HostCopy { host: u64 },
}

#[derive(Clone, Debug)]
pub struct Vma {
    pub end: u64,
    pub prot: Prot,
    pub backing: Backing,
}

impl Backing {
    /// What a leaf of this backing may allow of `prot`. Host memory is
    /// shared data: never executable, whatever the guest asked. A copy of
    /// read-only memory lives in pool pages, so it may be code (another
    /// process's compiler output), but is read-only, since writes to it
    /// would be silently lost at the next refresh.
    fn leaf_prot(&self, prot: Prot) -> Prot {
        match self {
            Backing::Host { .. } => Prot {
                exec: false,
                ..prot
            },
            Backing::HostCopy { .. } => Prot {
                write: false,
                ..prot
            },
            _ => prot,
        }
    }
}

/// Why a guest access could not be satisfied.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Nothing is mapped at the address.
    Unmapped(u64),
    /// Mapped, but the access is not permitted.
    Protection(u64),
    /// Guest physical memory ran out.
    OutOfMemory,
    /// Reading the backing file failed.
    Io(u64),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
    /// A kernel write that ignores user protection, as when loading an image.
    Load,
}

/// A populated page of a `HostCopy` mapping and the host memory it copies.
struct HostCopyPage {
    va: u64,
    ipa: HvIpa,
    host: u64,
    /// Refreshed in place rather than invalidated.
    hot: bool,
}

/// Most `HostCopy` pages refreshed in place after each message; each costs
/// a copy whether or not the guest reads it again.
const MAX_HOT_HOST_COPIES: usize = 8;
/// How many messages a hot `HostCopy` page stays hot before it is
/// invalidated again, to be made hot only if the guest reads it again.
const HOT_HOST_COPY_ROUNDS: u64 = 256;

/// Past this many pages, invalidating the whole TLB is cheaper.
const MAX_PAGE_INVALIDATIONS: usize = 64;

/// Whether any [`GuestSpace`] owes a TLB invalidation; checked without its
/// lock on every return to EL0. One VM exists per process.
static STALE_TLB_PENDING: AtomicBool = AtomicBool::new(false);

pub fn stale_tlb_pending() -> bool {
    STALE_TLB_PENDING.load(Ordering::Acquire)
}

/// Translations whose TLB entries must go: page numbers (VA >> 12), or all.
#[derive(Default)]
pub struct StaleTlb {
    pub pages: Vec<u64>,
    pub all: bool,
    /// Pool pages these translations reached, which go back to the pool
    /// only once every vCPU has dropped them, as xnu frees after the
    /// shootdown. Each one's page is in `pages`, or `all` is set.
    pub freed: Vec<HvIpa>,
}

impl StaleTlb {
    pub fn is_empty(&self) -> bool {
        !self.all && self.pages.is_empty()
    }
}

pub struct GuestSpace {
    pub phys: PhysMemory,
    ttbr0: HvIpa,
    ttbr1: HvIpa,
    vmas: BTreeMap<u64, Vma>,
    /// Live translations changed or removed since the last invalidation.
    stale_tlb: StaleTlb,
    /// Populated pages of `HostCopy` mappings, which `drop_host_copies`
    /// refreshes or invalidates.
    host_copies: Vec<HostCopyPage>,
    /// Calls to `drop_host_copies`, which demotes every hot page now and then.
    host_copy_rounds: u64,
    /// `MACH_VM_RANGE_FIXED` ranges from `mach_vm_range_create`, which
    /// anywhere placement never uses.
    fixed_ranges: Vec<(u64, u64)>,
    /// Purgeable allocations by start: their end and `VM_PURGABLE_*` state.
    purgeable: BTreeMap<u64, (u64, u32)>,
    /// System V shared memory attachments by address: their length.
    shm_attachments: BTreeMap<u64, u64>,
    /// What the last successful `touch` had to do, for `ROSEMARY_HV_STATS`.
    last_touch: crate::stats::Event,
}

fn page_down(v: u64) -> u64 {
    v & !(page_size() - 1)
}

fn page_up(v: u64) -> u64 {
    v.next_multiple_of(page_size())
}

impl GuestSpace {
    pub fn new(mut phys: PhysMemory) -> Result<Self, PhysError> {
        let ttbr0 = phys.alloc_page()?;
        let ttbr1 = phys.alloc_page()?;
        Ok(GuestSpace {
            phys,
            ttbr0,
            ttbr1,
            vmas: BTreeMap::new(),
            stale_tlb: StaleTlb::default(),
            host_copies: Vec::new(),
            host_copy_rounds: 0,
            fixed_ranges: Vec::new(),
            purgeable: BTreeMap::new(),
            shm_attachments: BTreeMap::new(),
            last_touch: crate::stats::Event::FaultResolved,
        })
    }

    pub fn ttbr0(&self) -> HvIpa {
        self.ttbr0
    }

    pub fn ttbr1(&self) -> HvIpa {
        self.ttbr1
    }

    pub fn last_touch(&self) -> crate::stats::Event {
        self.last_touch
    }

    /// Note that the live translation of `va` changed, so every vCPU's TLB
    /// must drop it before the guest relies on the change.
    fn invalidate(&mut self, va: u64) {
        if !self.stale_tlb.all {
            if self.stale_tlb.pages.len() == MAX_PAGE_INVALIDATIONS {
                self.stale_tlb.pages.clear();
                self.stale_tlb.all = true;
            } else {
                self.stale_tlb.pages.push(va >> TLBI_VA_SHIFT);
            }
        }
        STALE_TLB_PENDING.store(true, Ordering::Release);
    }

    /// Note that every translation may have changed, as after exec.
    pub fn invalidate_all(&mut self) {
        self.stale_tlb.pages.clear();
        self.stale_tlb.all = true;
        STALE_TLB_PENDING.store(true, Ordering::Release);
    }

    /// Take the invalidations owed, for the caller to broadcast and then
    /// [`reclaim`](Self::reclaim) the pages they free.
    pub fn take_stale_tlb(&mut self) -> StaleTlb {
        STALE_TLB_PENDING.store(false, Ordering::Release);
        std::mem::take(&mut self.stale_tlb)
    }

    /// Return pages a completed broadcast of their invalidations freed.
    pub fn reclaim(&mut self, freed: Vec<HvIpa>) {
        for ipa in freed {
            self.phys.free_page(ipa);
        }
    }

    /// Free the pool page `ipa` the leaf at `va` held, once no TLB can reach
    /// it. An invalid leaf is invalidated again too: its own invalidation
    /// may still be owed, or in flight on a vCPU that has not finished.
    fn release_page(&mut self, va: u64, ipa: HvIpa) {
        self.invalidate(va);
        self.stale_tlb.freed.push(ipa);
    }

    /// Map one EL1-only page of kernel text at `va` in the kernel half.
    pub fn map_kernel_text(&mut self, va: u64, code: &[u8]) -> Result<(), Fault> {
        assert!(va >= KERNEL_BASE && code.len() as u64 <= page_size());
        let ipa = self.phys.alloc_page().map_err(|_| Fault::OutOfMemory)?;
        let host = self.phys.host_ptr(ipa).unwrap();
        // SAFETY: a fresh pool page of page_size() bytes.
        unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), host, code.len()) };
        const AP_EL1_RO: u64 = 0b10 << 6;
        let entry = (ipa & pte::ADDR_MASK)
            | pte::VALID
            | pte::TABLE_OR_PAGE
            | pte::ATTR_NORMAL
            | pte::SH_INNER
            | pte::AF
            | pte::UXN
            | AP_EL1_RO;
        let slot = self.walk(va, true)?.ok_or(Fault::OutOfMemory)?;
        // SAFETY: `walk` returned a live level-3 slot.
        unsafe { slot.write(entry) };
        Ok(())
    }

    /// The level-3 slot for `va`, creating intermediate tables if `create`.
    fn walk(&mut self, va: u64, create: bool) -> Result<Option<*mut u64>, Fault> {
        let mut table = if va >= KERNEL_BASE {
            self.ttbr1
        } else {
            self.ttbr0
        };
        let granule = crate::arm::granule();
        let leaf_shift = crate::arm::page_shift();
        for shift in granule.level_shifts() {
            let index = ((va >> shift) as usize) & (crate::arm::table_entries() - 1);
            let host = self
                .phys
                .host_ptr(table)
                .expect("table outside guest memory") as *mut u64;
            // SAFETY: tables are whole pool pages; `index` is below `table_entries()`.
            let slot = unsafe { host.add(index) };
            if shift == leaf_shift {
                return Ok(Some(slot));
            }
            // SAFETY: as above.
            let entry = unsafe { slot.read() };
            if entry & pte::VALID != 0 {
                table = entry & pte::ADDR_MASK;
                continue;
            }
            if !create {
                return Ok(None);
            }
            let next = self.phys.alloc_page().map_err(|_| Fault::OutOfMemory)?;
            // SAFETY: as above.
            unsafe { slot.write(next | pte::VALID | pte::TABLE_OR_PAGE) };
            table = next;
        }
        unreachable!()
    }

    fn leaf(ipa: HvIpa, prot: Prot) -> u64 {
        let mut e = (ipa & pte::ADDR_MASK)
            | pte::VALID
            | pte::TABLE_OR_PAGE
            | pte::ATTR_NORMAL
            | pte::SH_INNER
            | pte::AF
            | pte::PXN;
        // PROT_NONE keeps the page, visible only to EL1, so its contents survive.
        e |= if prot == Prot::NONE {
            pte::AP_EL1_RW
        } else if prot.write {
            pte::AP_RW
        } else {
            pte::AP_RO
        };
        if !prot.exec {
            e |= pte::UXN;
        }
        e
    }

    /// The VMA containing `va`, with its start.
    pub fn vma_at(&self, va: u64) -> Option<(u64, Vma)> {
        let (&start, vma) = self.vmas.range(..=va).next_back()?;
        (va < vma.end).then(|| (start, vma.clone()))
    }

    /// Whether VMAs cover every byte of `[start, end)`, with no gap.
    /// Whether `va` is an address the guest could read, as opposed to an
    /// integer: `__PAGEZERO` maps the low 4 GiB with no access.
    pub fn is_guest_pointer(&self, va: u64) -> bool {
        self.vma_at(va).is_some_and(|(_, vma)| vma.prot.read)
    }

    /// Clip `[start, end)` to the unmapped gap around `va`, or `None` if a
    /// mapping covers `va`.
    pub fn gap_around(&self, va: u64, start: u64, end: u64) -> Option<(u64, u64)> {
        if self.vma_at(va).is_some() {
            return None;
        }
        let below = self.vmas.range(..=va).next_back().map_or(0, |(_, v)| v.end);
        let above = self.vma_after(va).map_or(u64::MAX, |(s, _)| s);
        Some((start.max(below), end.min(above)))
    }

    /// The first mapping starting above `va`.
    pub fn vma_after(&self, va: u64) -> Option<(u64, Vma)> {
        self.vmas
            .range(va + 1..)
            .next()
            .map(|(&s, v)| (s, v.clone()))
    }

    pub fn covers(&self, start: u64, end: u64) -> bool {
        let mut at = start;
        while at < end {
            match self.vma_at(at) {
                Some((_, vma)) => at = vma.end,
                None => return false,
            }
        }
        true
    }

    fn overlaps(&self, start: u64, end: u64) -> bool {
        if let Some((_, v)) = self.vmas.range(..start).next_back()
            && v.end > start
        {
            return true;
        }
        self.vmas.range(start..end).next().is_some()
    }

    /// The lowest free range of `size` bytes at or above `min` and in the
    /// guest's zone, aligned to `align` and at least to [`USER_PAGE_SIZE`].
    pub fn find_free(&self, size: u64, align: u64, min: u64) -> Option<u64> {
        let align = align.max(USER_PAGE_SIZE);
        let mut cand = min.next_multiple_of(align);
        loop {
            for (&start, vma) in self.vmas.range(..) {
                if vma.end <= cand {
                    continue;
                }
                if start >= cand.checked_add(size)? {
                    break;
                }
                cand = vma.end.next_multiple_of(align);
            }
            match self.in_fixed_range(cand, cand.checked_add(size)?) {
                Some(max) => cand = max.next_multiple_of(align),
                None => break,
            }
        }
        (cand.checked_add(size)? <= GUEST_ZONE_END).then_some(cand)
    }

    /// Whether a hinted allocation may go at `start`: in the guest's zone.
    pub fn hint_ok(&self, start: u64, size: u64) -> bool {
        start >= ANYWHERE_MIN
            && start
                .checked_add(size)
                .is_some_and(|end| end <= GUEST_ZONE_END)
            && self.is_free(start, size)
            && self.in_fixed_range(start, start + size).is_none()
    }

    pub fn is_free(&self, start: u64, size: u64) -> bool {
        start.checked_add(size).is_some_and(|end| end <= user_end())
            && !self.overlaps(start, start + size)
    }

    /// Split the VMA spanning `at`, if any, so a VMA boundary falls there.
    fn split(&mut self, at: u64) {
        let Some((start, vma)) = self.vma_at(at) else {
            return;
        };
        if start == at {
            return;
        }
        let tail_backing = match vma.backing {
            Backing::Anon => Backing::Anon,
            Backing::File {
                file,
                offset,
                slide,
            } => Backing::File {
                file,
                offset: offset + (at - start),
                slide,
            },
            Backing::Host { ipa } => Backing::Host {
                ipa: ipa + (at - start),
            },
            Backing::HostCopy { host } => Backing::HostCopy {
                host: host + (at - start),
            },
        };
        self.vmas.get_mut(&start).unwrap().end = at;
        self.vmas.insert(
            at,
            Vma {
                end: vma.end,
                prot: vma.prot,
                backing: tail_backing,
            },
        );
    }

    /// Insert a mapping over a range the caller has checked or cleared.
    pub fn insert(&mut self, start: u64, size: u64, prot: Prot, backing: Backing) {
        debug_assert!(!self.overlaps(start, start + size));
        self.vmas.insert(
            start,
            Vma {
                end: start + size,
                prot,
                backing,
            },
        );
    }

    /// Remove every user mapping except those starting in `keep`, as exec
    /// replaces an image.
    pub fn unmap_all_except(&mut self, keep: &[u64]) {
        let doomed: Vec<(u64, u64)> = self
            .vmas
            .iter()
            .filter(|(start, _)| !keep.contains(start))
            .map(|(&start, vma)| (start, vma.end - start))
            .collect();
        for (start, size) in doomed {
            self.unmap(start, size);
        }
        // A new image gets a new map, without the old one's ranges.
        self.fixed_ranges.clear();
    }

    /// Remove every mapping in `[start, start+size)`.
    pub fn unmap(&mut self, start: u64, size: u64) {
        let (start, end) = (page_down(start), page_up(start + size));
        self.split(start);
        self.split(end);
        let doomed: Vec<(u64, Vma)> = self
            .vmas
            .range(start..end)
            .map(|(&s, v)| (s, v.clone()))
            .collect();
        for (s, vma) in doomed {
            self.vmas.remove(&s);
            self.clear_leaves(s, vma.end, !matches!(vma.backing, Backing::Host { .. }));
        }
        self.purgeable.retain(|&s, _| s < start || s >= end);
        self.shm_attachments.retain(|&s, _| s < start || s >= end);
    }

    /// Unmap guest mappings of host memory the host has since unmapped or
    /// replaced, so the next touch faults and adopts what is there now.
    /// Returns the retired regions' IPAs, still in stage 2.
    pub fn retire_stale_host(&mut self) -> Vec<HvIpa> {
        let retired = self.phys.retire_stale();
        if retired.is_empty() {
            return Vec::new();
        }
        let doomed: Vec<(u64, u64)> = self
            .vmas
            .iter()
            .filter_map(|(&start, vma)| match vma.backing {
                Backing::Host { ipa }
                    if retired.iter().any(|&(at, len)| ipa >= at && ipa < at + len) =>
                {
                    Some((start, vma.end - start))
                }
                _ => None,
            })
            .collect();
        for (start, len) in doomed {
            self.unmap(start, len);
        }
        retired.into_iter().map(|(ipa, _)| ipa).collect()
    }

    /// Reserve `MACH_VM_RANGE_FIXED` ranges, unless one overlaps another or
    /// a range already reserved.
    pub fn add_fixed_ranges(&mut self, ranges: &[(u64, u64)]) -> bool {
        let all: Vec<_> = self.fixed_ranges.iter().chain(ranges).collect();
        let disjoint = all
            .iter()
            .enumerate()
            .all(|(i, a)| all[i + 1..].iter().all(|b| a.1 <= b.0 || b.1 <= a.0));
        if disjoint {
            self.fixed_ranges.extend_from_slice(ranges);
        }
        disjoint
    }

    fn in_fixed_range(&self, start: u64, end: u64) -> Option<u64> {
        self.fixed_ranges
            .iter()
            .find(|&&(min, max)| start < max && min < end)
            .map(|&(_, max)| max)
    }

    pub fn set_purgeable(&mut self, start: u64, size: u64) {
        const VM_PURGABLE_NONVOLATILE: u32 = 0;
        self.purgeable
            .insert(start, (start + size, VM_PURGABLE_NONVOLATILE));
    }

    /// The state of the purgeable allocation holding `va`, if any.
    pub fn purgeable_state(&mut self, va: u64) -> Option<&mut u32> {
        let mapped = self.vma_at(va).is_some();
        let (_, (end, state)) = self.purgeable.range_mut(..=va).next_back()?;
        (mapped && va < *end).then_some(state)
    }

    /// How many of the 4 KiB pages in `[start, end)` are populated.
    pub fn resident_pages(&mut self, start: u64, end: u64) -> u64 {
        (start..end)
            .step_by(page_size() as usize)
            .filter(|&va| {
                // SAFETY: a live level-3 slot, only read.
                matches!(self.walk(va, false), Ok(Some(slot)) if unsafe { slot.read() } & pte::VALID != 0)
            })
            .count() as u64
    }

    pub fn add_shm_attachment(&mut self, at: u64, len: u64) {
        self.shm_attachments.insert(at, len);
    }

    /// Forget the System V attachment at `at`, returning its length.
    pub fn take_shm_attachment(&mut self, at: u64) -> Option<u64> {
        self.shm_attachments.remove(&at)
    }

    /// Remove the live translations in `[start, end)`, returning their pool
    /// pages to the pool if `free` (they are not borrowed host memory).
    fn clear_leaves(&mut self, start: u64, end: u64, free: bool) {
        self.host_copies.retain(|p| p.va < start || p.va >= end);
        let mut va = start;
        while va < end {
            if let Ok(Some(slot)) = self.walk(va, false) {
                // SAFETY: live level-3 slot.
                let entry = unsafe { slot.read() };
                // A nonzero invalid leaf is a host copy's retained page.
                if entry != 0 {
                    // SAFETY: as above.
                    unsafe { slot.write(0) };
                    if free {
                        self.release_page(va, entry & pte::ADDR_MASK);
                    } else if entry & pte::VALID != 0 {
                        self.invalidate(va);
                    }
                }
            }
            va += page_size();
        }
    }

    /// Make every page copied from read-only host shared memory show the
    /// memory as it is now: pages the guest keeps reading again are copied
    /// afresh in place, the others are invalidated so the next touch copies.
    ///
    /// FIXME (ACCURACY): called when a Mach message or event reaches the
    /// guest, which is when a service answering a request has updated such
    /// memory; a change made with no message to this process is seen only
    /// after the next one.
    pub fn drop_host_copies(&mut self) {
        let pages = std::mem::take(&mut self.host_copies);
        // Now and then every page must prove again that the guest reads it.
        self.host_copy_rounds += 1;
        let keep_hot = !self.host_copy_rounds.is_multiple_of(HOT_HOST_COPY_ROUNDS);
        for page in pages {
            if page.hot && keep_hot {
                let host = self.phys.host_ptr(page.ipa).unwrap();
                // SAFETY: a pool page of page_size() bytes, owned by this leaf.
                let buf = unsafe { core::slice::from_raw_parts_mut(host, page_size() as usize) };
                if crate::phys::read_host(page.host, buf).is_ok() {
                    self.host_copies.push(page);
                    continue;
                }
            }
            if let Ok(Some(slot)) = self.walk(page.va, false) {
                // SAFETY: live level-3 slot.
                let entry = unsafe { slot.read() };
                if entry & pte::VALID != 0 {
                    // The page stays with the leaf for the next touch to refill.
                    // SAFETY: as above.
                    unsafe { slot.write(entry & !pte::VALID) };
                    self.invalidate(page.va);
                }
            }
        }
    }

    /// Note a `HostCopy` page `touch` just filled. One filled before and
    /// invalidated is one the guest keeps reading: refreshing it in place
    /// is cheaper than a fault after every message.
    fn note_host_copy(&mut self, va: u64, ipa: HvIpa, host: u64, refilled: bool) {
        self.host_copies.push(HostCopyPage {
            va,
            ipa,
            host,
            hot: refilled,
        });
        let hot = self.host_copies.iter().filter(|p| p.hot).count();
        if hot > MAX_HOT_HOST_COPIES
            && let Some(oldest) = self.host_copies.iter_mut().find(|p| p.hot)
        {
            oldest.hot = false;
        }
    }

    /// Change the protection of every mapping in `[start, start+size)`.
    pub fn protect(&mut self, start: u64, size: u64, prot: Prot) -> Result<(), Fault> {
        let (start, end) = (page_down(start), page_up(start + size));
        let mut va = start;
        while va < end {
            if self.vma_at(va).is_none() {
                return Err(Fault::Unmapped(va));
            }
            va = self.vma_at(va).unwrap().1.end;
        }
        self.split(start);
        self.split(end);
        let starts: Vec<u64> = self.vmas.range(start..end).map(|(&s, _)| s).collect();
        for s in starts {
            let vma = self.vmas.get_mut(&s).unwrap();
            vma.prot = prot;
            let vma_end = vma.end;
            let mut va = s;
            while va < vma_end {
                if let Ok(Some(slot)) = self.walk(va, false) {
                    // SAFETY: live level-3 slot.
                    let entry = unsafe { slot.read() };
                    if entry & pte::VALID != 0 {
                        let leaf_prot = self.vmas[&s].backing.leaf_prot(prot);
                        let new = Self::leaf(entry & pte::ADDR_MASK, leaf_prot);
                        if new != entry {
                            // SAFETY: as above.
                            unsafe { slot.write(new) };
                            self.invalidate(va);
                        }
                    }
                }
                va += page_size();
            }
        }
        Ok(())
    }

    /// Resolve a guest access to `va`, populating the page on first touch.
    /// Returns the IPA of the page.
    pub fn touch(&mut self, va: u64, access: Access) -> Result<HvIpa, Fault> {
        let page = page_down(va);
        let (start, vma) = self.vma_at(page).ok_or(Fault::Unmapped(va))?;
        let prot = vma.backing.leaf_prot(vma.prot);
        let allowed = match access {
            Access::Read => prot.read || prot.write || prot.exec,
            Access::Write => prot.write,
            Access::Execute => prot.exec,
            Access::Load => true,
        };
        if !allowed {
            return Err(Fault::Protection(va));
        }
        let slot = self.walk(page, true)?.ok_or(Fault::OutOfMemory)?;
        // SAFETY: live level-3 slot.
        let entry = unsafe { slot.read() };
        if entry & pte::VALID != 0 {
            self.last_touch = crate::stats::Event::FaultResolved;
            return Ok(entry & pte::ADDR_MASK);
        }
        self.last_touch = match &vma.backing {
            Backing::Anon => crate::stats::Event::FaultAnon,
            Backing::File { .. } => crate::stats::Event::FaultFile,
            Backing::Host { .. } => crate::stats::Event::FaultHost,
            Backing::HostCopy { .. } => crate::stats::Event::FaultHostCopy,
        };
        let ipa = match &vma.backing {
            Backing::Anon => self.phys.alloc_page().map_err(|_| Fault::OutOfMemory)?,
            Backing::File {
                file,
                offset,
                slide: None,
            } => {
                let ipa = self.phys.alloc_page().map_err(|_| Fault::OutOfMemory)?;
                // SAFETY: a fresh pool page of page_size() bytes.
                let buf = unsafe {
                    core::slice::from_raw_parts_mut(
                        self.phys.host_ptr(ipa).unwrap(),
                        page_size() as usize,
                    )
                };
                if read_full(file, offset + (page - start), buf).is_err() {
                    self.phys.free_page(ipa);
                    return Err(Fault::Io(va));
                }
                ipa
            }
            Backing::File {
                file,
                offset,
                slide: Some(info),
            } => return self.populate_slid(page, start, &vma, file, offset + (page - start), info),
            Backing::Host { ipa } => ipa + (page - start),
            Backing::HostCopy { host } => {
                let ipa = if entry != 0 {
                    entry & pte::ADDR_MASK
                } else {
                    self.phys.alloc_page().map_err(|_| Fault::OutOfMemory)?
                };
                // SAFETY: a fresh pool page of page_size() bytes.
                let buf = unsafe {
                    core::slice::from_raw_parts_mut(
                        self.phys.host_ptr(ipa).unwrap(),
                        page_size() as usize,
                    )
                };
                if crate::phys::read_host(host + (page - start), buf).is_err() {
                    // SAFETY: as above; the page is no longer this leaf's.
                    unsafe { slot.write(0) };
                    if entry != 0 {
                        self.release_page(page, ipa);
                    } else {
                        self.phys.free_page(ipa);
                    }
                    return Err(Fault::Io(va));
                }
                self.note_host_copy(page, ipa, host + (page - start), entry != 0);
                ipa
            }
        };
        // SAFETY: as above.
        unsafe { slot.write(Self::leaf(ipa, prot)) };
        Ok(ipa)
    }

    /// Populate every 4 KiB page of the slide page holding file offset `at`
    /// that falls in this VMA, since a rebase chain can cross guest pages.
    fn populate_slid(
        &mut self,
        page: u64,
        start: u64,
        vma: &Vma,
        file: &std::fs::File,
        at: u64,
        info: &SlideInfo,
    ) -> Result<HvIpa, Fault> {
        let index = (at - info.mapping_offset) / info.page_size;
        let slide_page = info.mapping_offset + index * info.page_size;
        let mut buf = vec![0u8; info.page_size as usize];
        read_full(file, slide_page, &mut buf).map_err(|_| Fault::Io(page))?;
        info.apply(index as usize, &mut buf);
        let first_va = page - (at - slide_page);
        let mut wanted = None;
        for (i, chunk) in buf.chunks(page_size() as usize).enumerate() {
            let va = first_va + i as u64 * page_size();
            if va < start || va >= vma.end {
                continue;
            }
            let slot = self.walk(va, true)?.ok_or(Fault::OutOfMemory)?;
            // SAFETY: live level-3 slot.
            let entry = unsafe { slot.read() };
            let ipa = if entry & pte::VALID != 0 {
                entry & pte::ADDR_MASK
            } else {
                let ipa = self.phys.alloc_page().map_err(|_| Fault::OutOfMemory)?;
                // SAFETY: a fresh pool page of page_size() bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        chunk.as_ptr(),
                        self.phys.host_ptr(ipa).unwrap(),
                        chunk.len(),
                    )
                };
                // SAFETY: as above.
                unsafe { slot.write(Self::leaf(ipa, vma.prot)) };
                ipa
            };
            if va == page {
                wanted = Some(ipa);
            }
        }
        wanted.ok_or(Fault::Unmapped(page))
    }

    /// Copy guest memory at `va` into `out`.
    pub fn copy_in(&mut self, va: u64, out: &mut [u8]) -> Result<(), Fault> {
        self.each_chunk(va, out.len(), Access::Read, |host, off, len| {
            // SAFETY: `host` points at `len` bytes of one guest page.
            unsafe { core::ptr::copy_nonoverlapping(host, out[off..].as_mut_ptr(), len) }
        })
    }

    /// Zero `[va, va + len)` as `MADV_ZERO` does: the guest must be able to
    /// write it, and anonymous pages never touched are left alone since they
    /// read as zero already.
    pub fn zero(&mut self, va: u64, len: u64) -> Result<(), Fault> {
        let end = va.checked_add(len).ok_or(Fault::Unmapped(va))?;
        let mut at = va;
        while at < end {
            let n = (page_size() - (at & (page_size() - 1))).min(end - at);
            let (_, vma) = self.vma_at(at).ok_or(Fault::Unmapped(at))?;
            if !vma.prot.write {
                return Err(Fault::Protection(at));
            }
            let untouched = match self.walk(page_down(at), false)? {
                // SAFETY: live level-3 slot.
                Some(slot) => (unsafe { slot.read() } & pte::VALID) == 0,
                None => true,
            };
            if !(untouched && matches!(vma.backing, Backing::Anon)) {
                self.copy_out(at, &ZERO_PAGE[..n as usize], Access::Write)?;
            }
            at += n;
        }
        Ok(())
    }

    /// Copy `data` into guest memory at `va` under `access` rules.
    pub fn copy_out(&mut self, va: u64, data: &[u8], access: Access) -> Result<(), Fault> {
        self.each_chunk(va, data.len(), access, |host, off, len| {
            // SAFETY: `host` points at `len` bytes of one guest page.
            unsafe { core::ptr::copy_nonoverlapping(data[off..].as_ptr(), host, len) }
        })
    }

    fn each_chunk(
        &mut self,
        va: u64,
        len: usize,
        access: Access,
        mut f: impl FnMut(*mut u8, usize, usize),
    ) -> Result<(), Fault> {
        let mut done = 0usize;
        while done < len {
            let at = va.checked_add(done as u64).ok_or(Fault::Unmapped(va))?;
            let in_page = (page_size() - (at & (page_size() - 1))) as usize;
            let n = in_page.min(len - done);
            let ipa = self.touch(at, access)?;
            let host = self
                .phys
                .host_ptr(ipa + (at & (page_size() - 1)))
                .ok_or(Fault::Unmapped(at))?;
            f(host, done, n);
            done += n;
        }
        Ok(())
    }

    /// A NUL-terminated string at `va`, up to `max` bytes.
    pub fn read_cstr(&mut self, va: u64, max: usize) -> Result<Vec<u8>, Fault> {
        let mut out = Vec::new();
        let mut byte = [0u8];
        while out.len() < max {
            self.copy_in(va + out.len() as u64, &mut byte)?;
            if byte[0] == 0 {
                return Ok(out);
            }
            out.push(byte[0]);
        }
        Err(Fault::Protection(va))
    }

    pub fn read_u64(&mut self, va: u64) -> Result<u64, Fault> {
        let mut b = [0u8; 8];
        self.copy_in(va, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }
}

/// Fill `buf` from `file` at `at`; bytes past end of file stay zero, as a
/// host mapping would read them.
fn read_full(file: &std::fs::File, at: u64, buf: &mut [u8]) -> std::io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], at + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl AddressSpace for GuestSpace {
    fn reserve(
        &mut self,
        size: usize,
        align: usize,
        placement: Placement,
    ) -> machish::Result<Word> {
        let size = page_up(size as u64);
        let at = match placement {
            Placement::Fixed(a) if self.is_free(a, size) => a,
            Placement::Fixed(_) => return Err(machish::Error::Memory("fixed range is occupied")),
            Placement::Preferred(a) if self.hint_ok(a, size) => a,
            _ => self
                .find_free(size, align as u64, ANYWHERE_MIN)
                .ok_or(machish::Error::Memory("guest address space exhausted"))?,
        };
        self.insert(at, size, Prot::RW, Backing::Anon);
        Ok(at)
    }

    fn write(&mut self, addr: Word, data: &[u8]) -> machish::Result<()> {
        self.copy_out(addr, data, Access::Load)
            .map_err(|_| machish::Error::Memory("write outside guest mappings"))
    }

    fn read(&self, _addr: Word, _out: &mut [u8]) -> machish::Result<()> {
        // Reads populate pages, which needs `&mut self`; the exec path never reads back.
        Err(machish::Error::Memory(
            "read-back is unsupported in guest space",
        ))
    }

    fn protect(&mut self, addr: Word, len: usize, prot: Prot) -> machish::Result<()> {
        GuestSpace::protect(self, addr, len as u64, prot)
            .map_err(|_| machish::Error::Memory("protect outside guest mappings"))
    }

    fn protect_granularity(&self) -> u64 {
        page_size()
    }
}
