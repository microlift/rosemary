//! Guest physical memory: a lazily committed RAM pool plus host mappings
//! (files, shared memory) inserted at their own IPAs.

use core::ptr::NonNull;

use crate::arm::PAGE_SIZE;
use crate::hvf::{self, HvError, HvIpa};

/// Where the RAM pool starts in guest physical space. Nonzero so a stray IPA of
/// zero is a stage-2 fault rather than a read of the first page table.
const POOL_IPA: HvIpa = 0x4000_0000;
/// Stage-2 mappings are made at the host's page size.
pub const HOST_PAGE: u64 = 0x4000;

/// A host region visible to the guest at `ipa`.
struct Region {
    ipa: HvIpa,
    host: NonNull<u8>,
    size: u64,
}

// SAFETY: the pool and regions are host mappings this value owns outright;
// nothing about them is tied to the thread that created them.
unsafe impl Send for PhysMemory {}

pub struct PhysMemory {
    pool: Region,
    /// Bump pointer into the pool, in bytes from its start.
    pool_used: u64,
    free_pages: Vec<HvIpa>,
    /// Host mappings outside the pool, sorted by IPA.
    regions: Vec<Region>,
    next_region_ipa: HvIpa,
}

#[derive(Debug)]
pub enum PhysError {
    Hv(HvError),
    OutOfMemory,
    Host(std::io::Error),
}

impl From<HvError> for PhysError {
    fn from(e: HvError) -> Self {
        PhysError::Hv(e)
    }
}

impl std::fmt::Display for PhysError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PhysError::Hv(e) => e.fmt(f),
            PhysError::OutOfMemory => f.write_str("guest physical memory exhausted"),
            PhysError::Host(e) => write!(f, "host mapping failed: {e}"),
        }
    }
}

impl PhysMemory {
    /// Reserve `pool_size` bytes of host memory for guest RAM and map it at
    /// [`POOL_IPA`]. The host commits pages only as the guest touches them.
    pub fn new(pool_size: u64) -> Result<Self, PhysError> {
        // SAFETY: anonymous private mapping; no existing memory is affected.
        let host = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                pool_size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if host == libc::MAP_FAILED {
            return Err(PhysError::Host(std::io::Error::last_os_error()));
        }
        // SAFETY: `host` is a fresh mapping of `pool_size` bytes owned by us.
        hvf::check("hv_vm_map(pool)", unsafe {
            hvf::hv_vm_map(host, POOL_IPA, pool_size as usize, hvf::HV_MEMORY_RWX)
        })?;
        Ok(PhysMemory {
            pool: Region {
                ipa: POOL_IPA,
                host: NonNull::new(host.cast()).expect("mmap returned null"),
                size: pool_size,
            },
            pool_used: 0,
            free_pages: Vec::new(),
            regions: Vec::new(),
            next_region_ipa: POOL_IPA + pool_size,
        })
    }

    /// A zeroed 4 KiB page from the pool.
    pub fn alloc_page(&mut self) -> Result<HvIpa, PhysError> {
        if let Some(ipa) = self.free_pages.pop() {
            // SAFETY: a pool page is PAGE_SIZE bytes of our own mapping.
            unsafe { core::ptr::write_bytes(self.host_ptr(ipa).unwrap(), 0, PAGE_SIZE as usize) };
            return Ok(ipa);
        }
        if self.pool_used + PAGE_SIZE > self.pool.size {
            return Err(PhysError::OutOfMemory);
        }
        let ipa = self.pool.ipa + self.pool_used;
        self.pool_used += PAGE_SIZE;
        Ok(ipa)
    }

    /// Return a pool page. Pages of host regions are not pool pages and are
    /// released with their region.
    pub fn free_page(&mut self, ipa: HvIpa) {
        if self.pool_contains(ipa) {
            self.free_pages.push(ipa);
        }
    }

    fn pool_contains(&self, ipa: HvIpa) -> bool {
        ipa >= self.pool.ipa && ipa < self.pool.ipa + self.pool.size
    }

    /// Make `size` bytes of host memory at `host` guest-visible, returning the
    /// IPA of its first byte. Both must be host-page aligned.
    ///
    /// Anonymous memory only. A file-backed page that is mapped executable
    /// anywhere on the host is typed executable by SPTM, and Hypervisor.framework
    /// inserting it into stage 2 panics the host kernel instead of failing.
    pub fn insert_host(
        &mut self,
        host: NonNull<u8>,
        size: u64,
        flags: u64,
    ) -> Result<HvIpa, PhysError> {
        let ipa = self.next_region_ipa;
        // SAFETY: the caller keeps `host` mapped until `remove_host`.
        hvf::check("hv_vm_map(region)", unsafe {
            hvf::hv_vm_map(host.as_ptr().cast(), ipa, size as usize, flags)
        })?;
        self.next_region_ipa += size.next_multiple_of(HOST_PAGE);
        self.regions.push(Region { ipa, host, size });
        Ok(ipa)
    }

    /// Undo [`insert_host`](Self::insert_host). The host memory stays mapped.
    pub fn remove_host(&mut self, ipa: HvIpa) -> Result<(), PhysError> {
        let Some(i) = self.regions.iter().position(|r| r.ipa == ipa) else {
            return Ok(());
        };
        let r = self.regions.remove(i);
        // FIXME (ACCURACY): IPA space of removed regions is never reused.
        hvf::check("hv_vm_unmap", unsafe {
            hvf::hv_vm_unmap(r.ipa, r.size as usize)
        })?;
        Ok(())
    }

    /// The host address backing `ipa`.
    pub fn host_ptr(&self, ipa: HvIpa) -> Option<*mut u8> {
        let region = core::iter::once(&self.pool)
            .chain(self.regions.iter())
            .find(|r| ipa >= r.ipa && ipa < r.ipa + r.size)?;
        // SAFETY: in bounds of the region's host mapping.
        Some(unsafe { region.host.as_ptr().add((ipa - region.ipa) as usize) })
    }
}
