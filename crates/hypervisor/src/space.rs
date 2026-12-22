//! The guest's virtual address space: stage-1 translation tables at the
//! [`crate::arm::granule`], owned and edited by the host, plus the VM map they
//! are built from.

use core::ptr::NonNull;
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use machish::memory::{AddressSpace, Placement, Prot};
use machish::raw::Word;

use crate::arm::{
    MAX_ASID, MAX_PAGE_SIZE, TLBI_VA_SHIFT, TTBR_ASID_SHIFT, USER_PAGE_SIZE, kernel_half,
    page_size, pte,
};
use crate::frame::MAX_PAGE_INVALIDATIONS;
use crate::hvf::HvIpa;
use crate::phys::{PhysError, PhysMemory};
use crate::slide::SlideInfo;

/// Base of the kernel half (TTBR1), where the vector page lives.
pub const KERNEL_BASE: u64 = kernel_half::BASE;
/// One past a 64-bit image's page zero: a hint below it is not taken, as in
/// xnu. Fixed mappings may still go lower, which is the point.
pub const PAGE_ZERO_END: u64 = 0x1_0000_0000;
/// Where the shared region goes. Everything below is left to mappings that
/// ask for their address: a 32-bit guest's memory, and images that load at
/// fixed addresses just above it (Wine reserves up to `0x2_0000_0000`).
pub const SHARED_REGION_BASE: u64 = 0x3_0000_0000;
/// Lowest address an unhinted allocation picks: above the shared region
/// (`SHARED_REGION_SIZE_ARM64` is 10 GiB) and the main stack.
pub const ANYWHERE_MIN: u64 = 0x6_0000_0000;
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

/// What a forked child gets of a mapping, as `vm_inherit_t` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inherit {
    /// The same memory: writes on either side are seen by both.
    Share,
    /// A copy, made page by page on the first write after the fork.
    Copy,
    /// Nothing: the range is unmapped in the child.
    None,
}

impl Inherit {
    /// `VM_INHERIT_SHARE`, `VM_INHERIT_COPY` and `VM_INHERIT_NONE`.
    pub fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Inherit::Share),
            1 => Some(Inherit::Copy),
            2 => Some(Inherit::None),
            _ => None,
        }
    }

    pub fn raw(self) -> u32 {
        match self {
            Inherit::Share => 0,
            Inherit::Copy => 1,
            Inherit::None => 2,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Vma {
    pub end: u64,
    pub prot: Prot,
    pub backing: Backing,
    pub inherit: Inherit,
    shared: Option<Arc<SharedPages>>,
}

/// Pages first faulted after fork. The mapping keeps a reference even if
/// the only process with a populated leaf exits before another faults.
#[derive(Debug)]
struct SharedPages {
    phys: std::sync::Weak<Mutex<PhysMemory>>,
    pages: Mutex<BTreeMap<u64, HvIpa>>,
}

impl Drop for SharedPages {
    fn drop(&mut self) {
        if let Some(phys) = self.phys.upgrade() {
            let mut phys = phys.lock().unwrap_or_else(|e| e.into_inner());
            for &ipa in self.pages.get_mut().unwrap().values() {
                phys.free_page(ipa);
            }
        }
    }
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

    /// What a new mapping of this backing passes to a child: host memory
    /// is the host's to share, so a child can only share it too.
    fn default_inherit(&self) -> Inherit {
        match self {
            Backing::Anon | Backing::File { .. } => Inherit::Copy,
            Backing::Host { .. } | Backing::HostCopy { .. } => Inherit::Share,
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
    /// Messages in a row after which the guest read the page again before the next.
    streak: u32,
}

/// A `HostCopy` page the latest `drop_host_copies` invalidated, which the
/// guest reading before the next one would extend the streak of.
struct CooledPage {
    va: u64,
    streak: u32,
}

/// Most `HostCopy` pages refreshed in place after each message; each costs
/// a copy whether or not the guest reads it again.
const MAX_HOT_HOST_COPIES: usize = 8;
/// How many messages a hot `HostCopy` page stays hot before it is
/// invalidated again, to be made hot only if the guest reads it again.
const HOT_HOST_COPY_ROUNDS: u64 = 256;
/// How many messages in a row the guest must read a `HostCopy` page after
/// before it is refreshed in place: one read less often costs less as a
/// fault on each read than as a copy after every message.
const HOT_HOST_COPY_STREAK: u32 = 4;

/// Physical memory every guest process's space draws from. Taken only
/// briefly, and only while holding no other space's lock than one's own.
pub type SharedPhys = Arc<Mutex<PhysMemory>>;

/// ASIDs in use, by the address spaces holding them.
static ASIDS: Mutex<Vec<bool>> = Mutex::new(Vec::new());

fn alloc_asid() -> Option<u16> {
    let mut used = ASIDS.lock().unwrap();
    used.resize(usize::from(MAX_ASID) + 1, false);
    // ASID 0 stays unused, so a zero TTBR0 tag never names a process.
    let free = (1..=MAX_ASID).find(|&a| !used[usize::from(a)])?;
    used[usize::from(free)] = true;
    Some(free)
}

/// Give back an ASID once no TLB holds a translation tagged with it.
pub fn free_asid(asid: u16) {
    ASIDS.lock().unwrap()[usize::from(asid)] = false;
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
    phys: SharedPhys,
    /// The user half's root table; 0 once the space is torn down.
    ttbr0: HvIpa,
    /// The kernel half's root table, which every space shares.
    ttbr1: HvIpa,
    asid: u16,
    has_run: bool,
    vmas: BTreeMap<u64, Vma>,
    /// Live translations changed or removed since the last invalidation.
    stale_tlb: StaleTlb,
    /// Whether `stale_tlb` is nonempty, read without the space's lock on
    /// every return to EL0 by the threads of the process that owns it.
    stale_pending: Arc<AtomicBool>,
    /// Populated pages of `HostCopy` mappings, which `drop_host_copies`
    /// refreshes or invalidates.
    host_copies: Vec<HostCopyPage>,
    /// Pages the latest `drop_host_copies` invalidated.
    cooled_host_copies: Vec<CooledPage>,
    /// Calls to `drop_host_copies`, which demotes every hot page now and then.
    host_copy_rounds: u64,
    /// `MACH_VM_RANGE_FIXED` ranges from `mach_vm_range_create`, which
    /// anywhere placement never uses.
    fixed_ranges: Vec<(u64, u64)>,
    /// Purgeable allocations by start: their end and `VM_PURGABLE_*` state.
    purgeable: BTreeMap<u64, (u64, u32)>,
    /// Pages threads wait on in the host (`ulock`, `psynch`) by host
    /// address, with how many: a fork leaves them where they are.
    pinned: HashMap<u64, u32>,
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

pub(crate) fn page_range(start: u64, size: u64) -> Option<(u64, u64)> {
    let end = start
        .checked_add(size)?
        .checked_next_multiple_of(page_size())?;
    (end <= user_end()).then(|| (page_down(start), end))
}

impl Drop for GuestSpace {
    fn drop(&mut self) {
        if !self.has_run {
            self.teardown();
            let stale = self.take_stale_tlb();
            self.reclaim(stale.freed);
            free_asid(self.asid);
        }
    }
}

impl GuestSpace {
    /// The first space of a VM, which owns the kernel half's tables.
    pub fn new(phys: PhysMemory) -> Result<Self, PhysError> {
        let phys = Arc::new(Mutex::new(phys));
        let ttbr1 = phys.lock().unwrap().alloc_host_page()?;
        Self::with_kernel_half(phys, ttbr1)
    }

    /// An empty space for another guest process: its own user half, the
    /// same kernel half and physical memory.
    pub fn sibling(&self) -> Result<Self, PhysError> {
        Self::with_kernel_half(self.phys.clone(), self.ttbr1)
    }

    fn with_kernel_half(phys: SharedPhys, ttbr1: HvIpa) -> Result<Self, PhysError> {
        let asid = alloc_asid().ok_or(PhysError::OutOfMemory)?;
        let ttbr0 = match phys.lock().unwrap().alloc_page() {
            Ok(ipa) => ipa,
            Err(e) => {
                free_asid(asid);
                return Err(e);
            }
        };
        Ok(GuestSpace {
            phys,
            ttbr0,
            ttbr1,
            asid,
            has_run: false,
            vmas: BTreeMap::new(),
            stale_tlb: StaleTlb::default(),
            stale_pending: Arc::default(),
            host_copies: Vec::new(),
            cooled_host_copies: Vec::new(),
            host_copy_rounds: 0,
            fixed_ranges: Vec::new(),
            purgeable: BTreeMap::new(),
            shm_attachments: BTreeMap::new(),
            last_touch: crate::stats::Event::FaultResolved,
            pinned: HashMap::new(),
        })
    }

    /// Once a vCPU can cache translations, reclaim through teardown and a TLB flush.
    pub(crate) fn mark_running(&mut self) {
        self.has_run = true;
    }

    pub(crate) fn has_run(&self) -> bool {
        self.has_run
    }

    /// The physical memory behind every guest space.
    pub fn phys(&self) -> MutexGuard<'_, PhysMemory> {
        // A thread that panicked holding the lock has already ended the process.
        self.phys.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// TTBR0_EL1 for the threads of this space: its root table, tagged
    /// with its ASID.
    pub fn ttbr0(&self) -> u64 {
        self.ttbr0 | (u64::from(self.asid) << TTBR_ASID_SHIFT)
    }

    pub fn asid(&self) -> u16 {
        self.asid
    }

    /// Set while this space owes a TLB invalidation.
    pub fn stale_flag(&self) -> Arc<AtomicBool> {
        self.stale_pending.clone()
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
        self.stale_pending.store(true, Ordering::Release);
    }

    /// Note that every translation may have changed, as after exec.
    pub fn invalidate_all(&mut self) {
        self.stale_tlb.pages.clear();
        self.stale_tlb.all = true;
        self.stale_pending.store(true, Ordering::Release);
    }

    /// Take the invalidations owed, for the caller to broadcast and then
    /// [`reclaim`](Self::reclaim) the pages they free.
    pub fn take_stale_tlb(&mut self) -> StaleTlb {
        self.stale_pending.store(false, Ordering::Release);
        std::mem::take(&mut self.stale_tlb)
    }

    /// Owe a full invalidation in place of one that was taken and not done,
    /// with the pages it was to free.
    pub fn owe_all(&mut self, freed: Vec<HvIpa>) {
        self.invalidate_all();
        self.stale_tlb.freed.extend(freed);
    }

    /// Return pages a completed broadcast of their invalidations freed.
    pub fn reclaim(&mut self, freed: Vec<HvIpa>) {
        let mut phys = self.phys();
        for ipa in freed {
            phys.free_page(ipa);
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
        assert!(code.len() as u64 <= kernel_half::PAGE_SIZE);
        let host = self.map_kernel_page(va, pte::AP_EL1_RO)?;
        // SAFETY: a fresh page of `PAGE_SIZE` bytes.
        unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), host.as_ptr(), code.len()) };
        Ok(())
    }

    /// Map one zeroed page at `va` in the kernel half for EL1 to write,
    /// never to execute. Returns where the host reaches it.
    pub fn map_kernel_data(&mut self, va: u64) -> Result<NonNull<u8>, Fault> {
        self.map_kernel_page(va, pte::AP_EL1_RW | pte::PXN)
    }

    fn map_kernel_page(&mut self, va: u64, access: u64) -> Result<NonNull<u8>, Fault> {
        let index = (va - KERNEL_BASE) / kernel_half::PAGE_SIZE;
        if index >= kernel_half::ENTRIES {
            return Err(Fault::OutOfMemory);
        }
        let mut phys = self.phys();
        let ipa = phys.alloc_host_page().map_err(|_| Fault::OutOfMemory)?;
        let host = NonNull::new(phys.host_ptr(ipa).unwrap()).unwrap();
        let entry = (ipa & pte::ADDR_MASK)
            | pte::VALID
            | pte::TABLE_OR_PAGE
            | pte::ATTR_NORMAL
            | pte::SH_INNER
            | pte::AF
            | pte::UXN
            | access;
        let table = phys.host_ptr(self.ttbr1).unwrap() as *mut u64;
        // SAFETY: the kernel half's one table, `ENTRIES` long.
        unsafe { table.add(index as usize).write(entry) };
        Ok(host)
    }

    /// The level-3 slot for `va`, creating intermediate tables if `create`.
    fn walk(&mut self, va: u64, create: bool) -> Result<Option<*mut u64>, Fault> {
        let mut table = self.ttbr0;
        if table == 0 {
            // Torn down: the process is exiting.
            return Err(Fault::Unmapped(va));
        }
        let granule = crate::arm::granule();
        let leaf_shift = crate::arm::page_shift();
        let mut phys = self.phys();
        for shift in granule.level_shifts() {
            let index = ((va >> shift) as usize) & (crate::arm::table_entries() - 1);
            let host = phys.host_ptr(table).expect("table outside guest memory") as *mut u64;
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
            let next = phys.alloc_page().map_err(|_| Fault::OutOfMemory)?;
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
            | pte::NG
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
        if prot.write {
            e |= pte::WRITTEN;
        }
        e
    }

    /// `entry` with its access bits made `prot`, still copy-on-write if it was.
    fn leaf_kept(entry: u64, prot: Prot) -> u64 {
        let written = entry & pte::WRITTEN;
        if entry & pte::COW == 0 {
            return Self::leaf(entry & pte::ADDR_MASK, prot) | written;
        }
        let read_only = Prot {
            write: false,
            ..prot
        };
        Self::leaf(entry & pte::ADDR_MASK, read_only) | pte::COW | written
    }

    /// Give the leaf at `page` a page of its own, as the first write to a
    /// page shared copy-on-write does. Returns the page's IPA.
    fn break_cow(
        &mut self,
        page: u64,
        slot: *mut u64,
        entry: u64,
        prot: Prot,
    ) -> Result<HvIpa, Fault> {
        let old = entry & pte::ADDR_MASK;
        let ipa = if self.phys().is_shared(old) {
            let mut phys = self.phys();
            let new = phys.alloc_page().map_err(|_| Fault::OutOfMemory)?;
            let (from, to) = (phys.host_ptr(old).unwrap(), phys.host_ptr(new).unwrap());
            // SAFETY: two distinct pool pages of page_size() bytes.
            unsafe { core::ptr::copy_nonoverlapping(from, to, page_size() as usize) };
            drop(phys);
            // Others still map it; its reference goes once no TLB holds it.
            self.release_page(page, old);
            new
        } else {
            self.invalidate(page);
            old
        };
        // FIXME (ACCURACY): the output address changes without
        // break-before-make; other vCPUs of the process may still read the
        // old page through their TLB until this thread's return to EL0
        // broadcasts the invalidation.
        // SAFETY: the live level-3 slot `touch` found.
        unsafe { slot.write(Self::leaf(ipa, prot) | pte::WRITTEN) };
        Ok(ipa)
    }

    /// Every nonzero leaf in `[start, end)`, with its address, found by
    /// descending only through valid tables.
    fn leaves(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        if self.ttbr0 != 0 {
            let shifts: Vec<u32> = crate::arm::granule().level_shifts().collect();
            self.collect_leaves(self.ttbr0, &shifts, 0, start, end, &mut out);
        }
        out
    }

    fn collect_leaves(
        &self,
        table: HvIpa,
        shifts: &[u32],
        base: u64,
        start: u64,
        end: u64,
        out: &mut Vec<(u64, u64)>,
    ) {
        let shift = shifts[0];
        let entries = crate::arm::table_entries() as u64;
        let host = self
            .phys()
            .host_ptr(table)
            .expect("table outside guest memory") as *const u64;
        let span = 1u64 << shift;
        let first = (start.max(base) - base) >> shift;
        for i in first..entries {
            let va = base + i * span;
            if va >= end {
                break;
            }
            // SAFETY: tables are whole pool pages; `i` is below `table_entries()`.
            let entry = unsafe { host.add(i as usize).read() };
            if shifts.len() == 1 {
                if entry != 0 {
                    out.push((va, entry));
                }
            } else if entry & pte::VALID != 0 {
                self.collect_leaves(entry & pte::ADDR_MASK, &shifts[1..], va, start, end, out);
            }
        }
    }

    /// The user half's table pages below `table`, `table` included.
    fn collect_tables(&self, table: HvIpa, levels: usize, out: &mut Vec<HvIpa>) {
        out.push(table);
        if levels == 1 {
            return;
        }
        let host = self
            .phys()
            .host_ptr(table)
            .expect("table outside guest memory") as *const u64;
        for i in 0..crate::arm::table_entries() {
            // SAFETY: as in `collect_leaves`.
            let entry = unsafe { host.add(i).read() };
            if entry & pte::VALID != 0 {
                self.collect_tables(entry & pte::ADDR_MASK, levels - 1, out);
            }
        }
    }

    /// A child's space as fork leaves it: every mapping as its inheritance
    /// says, private pages shared copy-on-write in both spaces. The caller
    /// must keep this space's threads out of guest code until every vCPU
    /// has dropped the translations this makes read-only.
    pub fn fork(&mut self) -> Result<GuestSpace, PhysError> {
        let mut child = self.sibling()?;
        child.fixed_ranges = self.fixed_ranges.clone();
        child.purgeable = self.purgeable.clone();
        child.shm_attachments = self.shm_attachments.clone();
        let vmas: Vec<(u64, Vma)> = self.vmas.iter().map(|(&s, v)| (s, v.clone())).collect();
        for (start, vma) in vmas {
            if vma.inherit == Inherit::None {
                continue;
            }
            self.share_into(&mut child, start, &vma, false)?;
        }
        Ok(child)
    }

    /// Give `child` the mapping `vma` at `start` and its populated pages, as
    /// `vma.inherit` says. With `pristine`, a writable copied mapping passes
    /// on no pages: the child reads its own from the backing, unchanged by
    /// anything this space wrote.
    fn share_into(
        &mut self,
        child: &mut GuestSpace,
        start: u64,
        vma: &Vma,
        pristine: bool,
    ) -> Result<(), PhysError> {
        let copy = vma.inherit == Inherit::Copy;
        let mut inherited = vma.clone();
        if vma.inherit == Inherit::Share
            && matches!(vma.backing, Backing::Anon)
            && vma.shared.is_none()
        {
            let shared = Arc::new(SharedPages {
                phys: Arc::downgrade(&self.phys),
                pages: Mutex::new(BTreeMap::new()),
            });
            self.vmas.get_mut(&start).unwrap().shared = Some(shared.clone());
            inherited.shared = Some(shared);
        } else if copy && let Some(shared) = inherited.shared.take() {
            // minherit changed to COPY. Include pages only a sibling has touched.
            let pages: Vec<_> = shared
                .pages
                .lock()
                .unwrap()
                .range(start..vma.end)
                .map(|(&va, _)| va)
                .collect();
            for va in pages {
                self.touch(va, Access::Load)
                    .map_err(|_| PhysError::OutOfMemory)?;
            }
        }
        child.vmas.insert(start, inherited);
        // A writable file mapping, and any page of one that was written, is
        // read afresh, as exec would map it.
        // FIXME (ACCURACY): anonymous memory in the shared region holds
        // what this process made of it, not what was first mapped there.
        let reread =
            pristine && copy && vma.prot.write && matches!(vma.backing, Backing::File { .. });
        if matches!(vma.backing, Backing::HostCopy { .. }) || reread {
            return Ok(());
        }
        for (va, entry) in self.leaves(start, vma.end) {
            if entry & pte::VALID == 0 {
                continue;
            }
            if pristine
                && copy
                && entry & pte::WRITTEN != 0
                && matches!(vma.backing, Backing::File { .. })
            {
                // Read afresh from the file in the child, as it was mapped.
                continue;
            }
            if copy && (vma.shared.is_some() || self.pinned.contains_key(&va)) {
                // Neither a waiter nor an existing shared mapping can follow
                // the parent to a new page on a copy-on-write fault.
                let slot = child
                    .walk(va, true)
                    .map_err(|_| PhysError::OutOfMemory)?
                    .ok_or(PhysError::OutOfMemory)?;
                let leaf_prot = vma.backing.leaf_prot(vma.prot);
                let copy_ipa = {
                    let mut phys = self.phys();
                    let old = entry & pte::ADDR_MASK;
                    let new = phys.alloc_page()?;
                    let (from, to) = (phys.host_ptr(old).unwrap(), phys.host_ptr(new).unwrap());
                    // SAFETY: two distinct pool pages of page_size() bytes.
                    unsafe { core::ptr::copy_nonoverlapping(from, to, page_size() as usize) };
                    new
                };
                // SAFETY: a live level-3 slot of the child, which no vCPU runs yet.
                unsafe { slot.write(Self::leaf(copy_ipa, leaf_prot) | (entry & pte::WRITTEN)) };
                continue;
            }
            let shared_entry = if vma.inherit == Inherit::Share && entry & pte::COW != 0 {
                // A previous private fork must stay isolated from this shared pair.
                let ipa = self
                    .touch(va, Access::Load)
                    .map_err(|_| PhysError::OutOfMemory)?;
                Self::leaf(ipa, vma.backing.leaf_prot(vma.prot)) | pte::WRITTEN
            } else if copy && entry & pte::COW == 0 {
                let leaf_prot = vma.backing.leaf_prot(vma.prot);
                let cow = Self::leaf(
                    entry & pte::ADDR_MASK,
                    Prot {
                        write: false,
                        ..leaf_prot
                    },
                ) | pte::COW
                    | (entry & pte::WRITTEN);
                if let Ok(Some(slot)) = self.walk(va, false) {
                    // SAFETY: live level-3 slot; the caller flushes before
                    // this space's threads run again.
                    unsafe { slot.write(cow) };
                }
                self.invalidate_all();
                cow
            } else {
                entry
            };
            let slot = child
                .walk(va, true)
                .map_err(|_| PhysError::OutOfMemory)?
                .ok_or(PhysError::OutOfMemory)?;
            // SAFETY: a live level-3 slot of the child, which no vCPU runs yet.
            unsafe { slot.write(shared_entry) };
            self.phys().share_page(shared_entry & pte::ADDR_MASK);
        }
        Ok(())
    }

    /// Keep the page holding `va` where it is while a thread waits on it
    /// by host address, breaking copy-on-write first if it may be written.
    pub fn pin(&mut self, va: u64) -> Result<HvIpa, Fault> {
        let page = self
            .touch(va, Access::Write)
            .or_else(|_| self.touch(va, Access::Read))?;
        *self.pinned.entry(page_down(va)).or_default() += 1;
        Ok(page)
    }

    pub fn unpin(&mut self, va: u64) {
        let page = page_down(va);
        if let Some(count) = self.pinned.get_mut(&page) {
            *count -= 1;
            if *count == 0 {
                self.pinned.remove(&page);
            }
        }
    }

    /// Give `child`, a new process's empty space, this space's mappings
    /// starting in `[start, end)` and the pages behind them that no write
    /// here can have changed: what exec would map there afresh.
    pub fn share_pristine(
        &mut self,
        child: &mut GuestSpace,
        start: u64,
        end: u64,
    ) -> Result<(), PhysError> {
        let vmas: Vec<(u64, Vma)> = self
            .vmas
            .range(start..end)
            .map(|(&s, v)| (s, v.clone()))
            .collect();
        for (at, vma) in vmas {
            self.share_into(child, at, &vma, true)?;
        }
        Ok(())
    }

    /// Unmap everything and free the user half's tables, as a process's
    /// exit does. The pages go back to the pool, and the ASID may be
    /// reused, once a flush has taken the invalidations this leaves owed.
    pub fn teardown(&mut self) {
        self.unmap_all_except(&[]);
        if self.ttbr0 == 0 {
            return;
        }
        let mut tables = Vec::new();
        self.collect_tables(
            self.ttbr0,
            crate::arm::granule().level_shifts().count(),
            &mut tables,
        );
        self.stale_tlb.freed.extend(tables);
        self.invalidate_all();
        self.ttbr0 = 0;
    }

    /// The VMA containing `va`, with its start.
    pub fn vma_at(&self, va: u64) -> Option<(u64, Vma)> {
        let (&start, vma) = self.vmas.range(..=va).next_back()?;
        (va < vma.end).then(|| (start, vma.clone()))
    }

    /// Whether `va` is an address the guest could read, as opposed to an
    /// integer: nothing maps the low 4 GiB unless the guest asked for it.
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

    /// Whether VMAs cover every byte of `[start, end)`, with no gap.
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
        start >= PAGE_ZERO_END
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
                backing: tail_backing,
                ..vma
            },
        );
    }

    /// Insert a mapping over a range the caller has checked or cleared.
    pub fn insert(&mut self, start: u64, size: u64, prot: Prot, backing: Backing) {
        debug_assert!(!self.overlaps(start, start + size));
        let inherit = backing.default_inherit();
        self.vmas.insert(
            start,
            Vma {
                end: start + size,
                prot,
                backing,
                inherit,
                shared: None,
            },
        );
    }

    /// Change what a forked child gets of every mapping in `[start, start+size)`.
    pub fn set_inherit(&mut self, start: u64, size: u64, inherit: Inherit) -> Result<(), Fault> {
        let (start, end) = (page_down(start), page_up(start + size));
        if !self.covers(start, end) {
            return Err(Fault::Unmapped(start));
        }
        self.split(start);
        self.split(end);
        for (_, vma) in self.vmas.range_mut(start..end) {
            // Host memory can only be shared (see `default_inherit`).
            if inherit == Inherit::Copy
                && matches!(vma.backing, Backing::Host { .. } | Backing::HostCopy { .. })
            {
                continue;
            }
            vma.inherit = inherit;
        }
        Ok(())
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
        let Some((start, end)) = page_range(start, size).filter(|_| size != 0) else {
            return;
        };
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

    /// Whether [`relocate`](Self::relocate) can move `[start, end)`: pages a
    /// fork shares are found by their address in every process sharing them.
    pub fn relocatable(&self, start: u64, end: u64) -> bool {
        self.vmas
            .range(..end)
            .rev()
            .take_while(|(_, vma)| vma.end > start)
            .all(|(_, vma)| vma.shared.is_none())
    }

    /// Move the mappings in `[src, end)` and their pages to `dst`, as xnu
    /// moves map entries: no page is copied, and copy-on-write stays as it
    /// was. The range must be [`relocatable`](Self::relocatable) and the
    /// destination free.
    pub fn relocate(&mut self, src: u64, end: u64, dst: u64) -> Result<(), Fault> {
        debug_assert!(self.relocatable(src, end) && self.is_free(dst, end - src));
        // Every table first, so running out of pool pages changes nothing.
        self.prepare_relocation(src, end, dst)?;
        let leaves = self.leaves(src, end);
        self.split(src);
        self.split(end);
        let moved: Vec<(u64, Vma)> = self
            .vmas
            .range(src..end)
            .map(|(&s, v)| (s, v.clone()))
            .collect();
        for (start, mut vma) in moved {
            self.vmas.remove(&start);
            vma.end = dst + (vma.end - src);
            self.vmas.insert(dst + (start - src), vma);
        }
        for (va, entry) in leaves {
            if let (Ok(Some(from)), Ok(Some(to))) =
                (self.walk(va, false), self.walk(dst + (va - src), false))
            {
                // SAFETY: live level-3 slots; the destination's was empty.
                unsafe {
                    from.write(0);
                    to.write(entry);
                }
            }
            if entry & pte::VALID != 0 {
                self.invalidate(va);
            }
        }
        for page in &mut self.host_copies {
            if (src..end).contains(&page.va) {
                page.va = dst + (page.va - src);
            }
        }
        for page in &mut self.cooled_host_copies {
            if (src..end).contains(&page.va) {
                page.va = dst + (page.va - src);
            }
        }
        // Records are split where the range is, as the mappings were: the
        // parts outside it stay where they are.
        let purgeable: Vec<(u64, (u64, u32))> = self
            .purgeable
            .range(..end)
            .filter(|&(_, &(record_end, _))| record_end > src)
            .map(|(&s, &v)| (s, v))
            .collect();
        for (start, (record_end, state)) in purgeable {
            self.purgeable.remove(&start);
            if start < src {
                self.purgeable.insert(start, (src, state));
            }
            if record_end > end {
                self.purgeable.insert(end, (record_end, state));
            }
            let (from, to) = (start.max(src), record_end.min(end));
            self.purgeable
                .insert(dst + (from - src), (dst + (to - src), state));
        }
        let attached: Vec<(u64, u64)> = self
            .shm_attachments
            .range(src..end)
            .map(|(&s, &len)| (s, len))
            .collect();
        for (at, len) in attached {
            self.shm_attachments.remove(&at);
            self.shm_attachments.insert(dst + (at - src), len);
        }
        Ok(())
    }

    /// Make the page tables [`relocate`](Self::relocate) needs to move
    /// `[src, end)` to `dst`, so that it cannot then run out of pool pages.
    /// Unmapping keeps tables, so they survive clearing the destination.
    pub fn prepare_relocation(&mut self, src: u64, end: u64, dst: u64) -> Result<(), Fault> {
        for (va, _) in self.leaves(src, end) {
            self.walk(dst + (va - src), true)?
                .ok_or(Fault::OutOfMemory)?;
        }
        Ok(())
    }

    /// Unmap guest mappings of host memory the host has since unmapped or
    /// replaced, so the next touch faults and adopts what is there now.
    /// Returns the retired regions' IPAs, still in stage 2.
    pub fn retire_stale_host(&mut self) -> Vec<(HvIpa, u64)> {
        let retired = self.phys().retire_stale();
        self.unmap_retired(&retired);
        retired
    }

    /// Unmap every guest mapping of the retired host regions `retired`.
    pub fn unmap_retired(&mut self, retired: &[(HvIpa, u64)]) {
        if retired.is_empty() {
            return;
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
        self.cooled_host_copies
            .retain(|p| p.va < start || p.va >= end);
        // Only the leaves that exist: a mapping can span gigabytes, most of
        // it never touched.
        for (va, entry) in self.leaves(start, end) {
            let Ok(Some(slot)) = self.walk(va, false) else {
                continue;
            };
            // SAFETY: live level-3 slot.
            unsafe { slot.write(0) };
            // A nonzero invalid leaf is a host copy's retained page.
            if free {
                self.release_page(va, entry & pte::ADDR_MASK);
            } else if entry & pte::VALID != 0 {
                self.invalidate(va);
            }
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
        // Read since the previous message or not, they are too late now.
        self.cooled_host_copies.clear();
        for page in pages {
            if page.hot && keep_hot {
                let host = self.phys().host_ptr(page.ipa).unwrap();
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
                    self.cooled_host_copies.push(CooledPage {
                        va: page.va,
                        streak: page.streak,
                    });
                }
            }
        }
    }

    /// Note a `HostCopy` page `touch` just filled. One the guest reads again
    /// after every message is cheaper to refresh in place than to fault on.
    fn note_host_copy(&mut self, va: u64, ipa: HvIpa, host: u64) {
        let streak = match self.cooled_host_copies.iter().position(|p| p.va == va) {
            Some(i) => self
                .cooled_host_copies
                .swap_remove(i)
                .streak
                .saturating_add(1),
            None => 0,
        };
        self.host_copies.push(HostCopyPage {
            va,
            ipa,
            host,
            hot: streak >= HOT_HOST_COPY_STREAK,
            streak,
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
        let (start, end) = page_range(start, size).ok_or(Fault::Unmapped(start))?;
        if size == 0 {
            return Ok(());
        }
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
                        let new = Self::leaf_kept(entry, leaf_prot);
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
            if entry & pte::COW != 0 && matches!(access, Access::Write | Access::Load) {
                return self.break_cow(page, slot, entry, prot);
            }
            if access == Access::Load && entry & pte::WRITTEN == 0 {
                // SAFETY: live level-3 slot; a software bit no TLB caches.
                unsafe { slot.write(entry | pte::WRITTEN) };
            }
            return Ok(entry & pte::ADDR_MASK);
        }
        self.last_touch = match &vma.backing {
            Backing::Anon => crate::stats::Event::FaultAnon,
            Backing::File { .. } => crate::stats::Event::FaultFile,
            Backing::Host { .. } => crate::stats::Event::FaultHost,
            Backing::HostCopy { .. } => crate::stats::Event::FaultHostCopy,
        };
        let ipa = match &vma.backing {
            Backing::Anon if let Some(shared) = &vma.shared => {
                let mut pages = shared.pages.lock().unwrap();
                let mut phys = self.phys();
                let ipa = match pages.entry(page) {
                    std::collections::btree_map::Entry::Occupied(e) => *e.get(),
                    std::collections::btree_map::Entry::Vacant(e) => {
                        *e.insert(phys.alloc_page().map_err(|_| Fault::OutOfMemory)?)
                    }
                };
                phys.share_page(ipa);
                ipa
            }
            Backing::Anon => self.phys().alloc_page().map_err(|_| Fault::OutOfMemory)?,
            Backing::File {
                file,
                offset,
                slide: None,
            } => {
                let ipa = self.phys().alloc_page().map_err(|_| Fault::OutOfMemory)?;
                // SAFETY: a fresh pool page of page_size() bytes.
                let buf = unsafe {
                    core::slice::from_raw_parts_mut(
                        self.phys().host_ptr(ipa).unwrap(),
                        page_size() as usize,
                    )
                };
                if read_full(file, offset + (page - start), buf).is_err() {
                    self.phys().free_page(ipa);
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
                    self.phys().alloc_page().map_err(|_| Fault::OutOfMemory)?
                };
                // SAFETY: a fresh pool page of page_size() bytes.
                let buf = unsafe {
                    core::slice::from_raw_parts_mut(
                        self.phys().host_ptr(ipa).unwrap(),
                        page_size() as usize,
                    )
                };
                if crate::phys::read_host(host + (page - start), buf).is_err() {
                    // SAFETY: as above; the page is no longer this leaf's.
                    unsafe { slot.write(0) };
                    if entry != 0 {
                        self.release_page(page, ipa);
                    } else {
                        self.phys().free_page(ipa);
                    }
                    return Err(Fault::Io(va));
                }
                self.note_host_copy(page, ipa, host + (page - start));
                ipa
            }
        };
        let written = if matches!(access, Access::Write | Access::Load) {
            pte::WRITTEN
        } else {
            0
        };
        // SAFETY: as above.
        unsafe { slot.write(Self::leaf(ipa, prot) | written) };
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
                let ipa = self.phys().alloc_page().map_err(|_| Fault::OutOfMemory)?;
                // SAFETY: a fresh pool page of page_size() bytes.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        chunk.as_ptr(),
                        self.phys().host_ptr(ipa).unwrap(),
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
            if !untouched
                || !matches!(vma.backing, Backing::Anon)
                || vma
                    .shared
                    .as_ref()
                    .is_some_and(|shared| shared.pages.lock().unwrap().contains_key(&page_down(at)))
            {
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
                .phys()
                .host_ptr(ipa + (at & (page_size() - 1)))
                .ok_or(Fault::Unmapped(at))?;
            f(host, done, n);
            done += n;
        }
        Ok(())
    }

    /// A NUL-terminated string at `va`, up to `max` bytes.
    pub fn read_cstr(&mut self, va: u64, max: usize) -> Result<Vec<u8>, Fault> {
        self.read_cstr_bounded(va, max)?
            .ok_or(Fault::Protection(va))
    }

    /// Returns `None` when the readable prefix contains no NUL within `max` bytes.
    pub(crate) fn read_cstr_bounded(
        &mut self,
        va: u64,
        max: usize,
    ) -> Result<Option<Vec<u8>>, Fault> {
        let mut out = Vec::new();
        let mut byte = [0u8];
        while out.len() < max {
            let at = va
                .checked_add(out.len() as u64)
                .ok_or(Fault::Unmapped(va))?;
            self.copy_in(at, &mut byte)?;
            if byte[0] == 0 {
                return Ok(Some(out));
            }
            out.push(byte[0]);
        }
        Ok(None)
    }

    pub fn read_u64(&mut self, va: u64) -> Result<u64, Fault> {
        let mut b = [0u8; 8];
        self.copy_in(va, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// The aligned word at `va`, read in one access: guest threads may be
    /// storing to it as it is read.
    pub fn load_word(&mut self, va: u64) -> Result<u64, Fault> {
        Ok(self.word(va, Access::Read)?.load(Ordering::SeqCst))
    }

    /// Store the aligned word at `va` in one access.
    pub fn store_word(&mut self, va: u64, value: u64) -> Result<(), Fault> {
        self.word(va, Access::Write)?.store(value, Ordering::SeqCst);
        Ok(())
    }

    fn word(&mut self, va: u64, access: Access) -> Result<&AtomicU64, Fault> {
        assert!(va.is_multiple_of(8), "unaligned guest word at {va:#x}");
        let ipa = self.touch(va, access)?;
        let host = self
            .phys()
            .host_ptr(ipa + (va & (page_size() - 1)))
            .ok_or(Fault::Unmapped(va))?;
        // SAFETY: an aligned word of a guest page, which stays mapped while
        // the space is borrowed.
        Ok(unsafe { AtomicU64::from_ptr(host.cast()) })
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
