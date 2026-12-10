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
    /// For memory the host kernel placed in this task on its own, which it
    /// can unmap without the companion's say: the VM object mapped at `host`
    /// when it entered stage 2. See [`PhysMemory::retire_stale`].
    watched_object: Option<u32>,
    /// Whether the host has since unmapped or replaced `host`.
    dead: bool,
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
    /// Host memory that may not enter stage 2: file-backed, possibly
    /// executable, or not wholly mapped.
    NotData(u64),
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
            PhysError::NotData(at) => {
                write!(
                    f,
                    "host memory at {at:#x} is not anonymous, never-executable data"
                )
            }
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
                watched_object: None,
                dead: false,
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

    /// Make `size` bytes of host memory at `host` guest-visible as data,
    /// returning the IPA of its first byte. Both must be host-page aligned.
    ///
    /// Anonymous, never-executable memory only. A file-backed page that is
    /// mapped executable anywhere on the host is typed executable by SPTM,
    /// and Hypervisor.framework inserting it into stage 2 panics the host
    /// kernel instead of failing. Stage 2 never grants execute here either,
    /// and grants write only if `writable`.
    pub fn insert_host(
        &mut self,
        host: NonNull<u8>,
        size: u64,
        writable: bool,
    ) -> Result<HvIpa, PhysError> {
        forbid_exec(host.as_ptr() as u64, size, writable)?;
        check_data_only(host.as_ptr() as u64, size, false)?;
        self.map_region(host, size, writable)
    }

    /// Make a writable shared mapping of a data file at `host` guest-visible,
    /// as `insert_host` does anonymous memory. Opt-in only: it relies on the
    /// file's pages never being typed executable by SPTM, which holds for a
    /// file no process maps executable, and the caller refuses Mach-O files
    /// and files with an execute bit for that reason.
    pub fn insert_host_file(&mut self, host: NonNull<u8>, size: u64) -> Result<HvIpa, PhysError> {
        forbid_exec(host.as_ptr() as u64, size, true)?;
        check_data_only(host.as_ptr() as u64, size, true)?;
        self.map_region(host, size, true)
    }

    fn map_region(
        &mut self,
        host: NonNull<u8>,
        size: u64,
        writable: bool,
    ) -> Result<HvIpa, PhysError> {
        let ipa = self.next_region_ipa;
        // SAFETY: the caller keeps `host` mapped until `remove_host`.
        hvf::check("hv_vm_map(region)", unsafe {
            hvf::hv_vm_map(
                host.as_ptr().cast(),
                ipa,
                size as usize,
                if writable {
                    hvf::HV_MEMORY_READ | hvf::HV_MEMORY_WRITE
                } else {
                    hvf::HV_MEMORY_READ
                },
            )
        })?;
        self.next_region_ipa += size.next_multiple_of(HOST_PAGE);
        self.regions.push(Region {
            ipa,
            host,
            size,
            watched_object: None,
            dead: false,
        });
        Ok(ipa)
    }

    /// Watch region `ipa`, host memory the host kernel mapped into this task
    /// itself, for the host unmapping or replacing it.
    pub fn watch_host(&mut self, ipa: HvIpa) {
        if let Some(r) = self.regions.iter_mut().find(|r| r.ipa == ipa) {
            let at = r.host.as_ptr() as u64;
            r.watched_object = host_region(at)
                .filter(|&(start, _, _)| start <= at)
                .map(|(_, _, info)| info.object_id);
        }
    }

    /// Retire regions whose host memory the host kernel has unmapped or
    /// replaced since they entered stage 2, as IOKit does when a driver frees
    /// memory it mapped into this task. Returns their IPA ranges, which no
    /// guest mapping may use from now on; they stay in stage 2 until
    /// [`remove_host`](Self::remove_host), once no TLB can still reach them.
    pub fn retire_stale(&mut self) -> Vec<(HvIpa, u64)> {
        let mut retired = Vec::new();
        for r in self.regions.iter_mut().filter(|r| !r.dead) {
            let Some(object) = r.watched_object else {
                continue;
            };
            let at = r.host.as_ptr() as u64;
            let same = host_region(at)
                .is_some_and(|(start, _, info)| start <= at && info.object_id == object);
            if !same {
                r.dead = true;
                retired.push((r.ipa, r.size));
            }
        }
        retired
    }

    /// New zeroed host memory of `size` bytes (a host page multiple) to share
    /// with other host processes, which can never be made executable.
    pub fn alloc_host_data(size: u64) -> Result<NonNull<u8>, PhysError> {
        const VM_FLAGS_ANYWHERE: i32 = 1;
        let mut addr = 0u64;
        // SAFETY: allocates in our own task.
        let kr = unsafe { mach_vm_allocate(mach_task_self_, &mut addr, size, VM_FLAGS_ANYWHERE) };
        if kr != KERN_SUCCESS {
            return Err(PhysError::OutOfMemory);
        }
        forbid_exec(addr, size, true)?;
        Ok(NonNull::new(addr as *mut u8).unwrap())
    }

    /// Clip `[start, end)` to the part around `addr` that no stage-2 region
    /// holds, or `None` if one holds `addr` itself.
    pub fn unheld_around(&self, addr: u64, mut start: u64, mut end: u64) -> Option<(u64, u64)> {
        for r in core::iter::once(&self.pool).chain(self.regions.iter().filter(|r| !r.dead)) {
            let (lo, hi) = (r.host.as_ptr() as u64, r.host.as_ptr() as u64 + r.size);
            if lo <= addr && addr < hi {
                return None;
            }
            if hi <= addr {
                start = start.max(hi);
            } else {
                end = end.min(lo);
            }
        }
        Some((start, end))
    }

    /// Whether host memory in `[addr, addr + size)` is already in stage 2.
    pub fn holds_host(&self, addr: u64, size: u64) -> bool {
        let pool = core::iter::once(&self.pool).chain(self.regions.iter().filter(|r| !r.dead));
        pool.into_iter().any(|r| {
            let host = r.host.as_ptr() as u64;
            host < addr + size && addr < host + r.size
        })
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

    /// The host address backing `ipa`. None for a retired region, whose host
    /// address may now hold memory that is not the guest's.
    pub fn host_ptr(&self, ipa: HvIpa) -> Option<*mut u8> {
        let region = core::iter::once(&self.pool)
            .chain(self.regions.iter().filter(|r| !r.dead))
            .find(|r| ipa >= r.ipa && ipa < r.ipa + r.size)?;
        // SAFETY: in bounds of the region's host mapping.
        Some(unsafe { region.host.as_ptr().add((ipa - region.ipa) as usize) })
    }
}

/// `vm_region_submap_short_info_data_64_t`, packed to 4 as in the SDK.
#[repr(C, packed(4))]
#[derive(Default)]
struct RegionInfo {
    protection: i32,
    max_protection: i32,
    inheritance: u32,
    offset: u64,
    user_tag: u32,
    ref_count: u32,
    shadow_depth: u16,
    external_pager: u8,
    share_mode: u8,
    is_submap: u32,
    behavior: i32,
    object_id: u32,
    user_wired_count: u16,
}

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_vm_allocate(task: u32, address: *mut u64, size: u64, flags: i32) -> i32;
    fn mach_vm_protect(task: u32, address: u64, size: u64, set_maximum: i32, prot: i32) -> i32;
    fn mach_vm_read_overwrite(task: u32, address: u64, size: u64, data: u64, out: *mut u64) -> i32;
    fn mach_vm_region_recurse(
        task: u32,
        address: *mut u64,
        size: *mut u64,
        depth: *mut u32,
        info: *mut RegionInfo,
        count: *mut u32,
    ) -> i32;
}

const KERN_SUCCESS: i32 = 0;

/// Copy host memory at `addr` into `buf`, failing (not faulting) if the
/// memory's owner has since unmapped it from this task.
pub fn read_host(addr: u64, buf: &mut [u8]) -> Result<(), i32> {
    let mut done = 0;
    // SAFETY: the kernel checks `addr`; `buf` is writable for its length.
    let kr = unsafe {
        mach_vm_read_overwrite(
            mach_task_self_,
            addr,
            buf.len() as u64,
            buf.as_mut_ptr() as u64,
            &mut done,
        )
    };
    if kr == KERN_SUCCESS && done == buf.len() as u64 {
        Ok(())
    } else {
        Err(kr)
    }
}
const VM_PROT_READ: i32 = 1;
const VM_PROT_WRITE: i32 = 2;
const VM_PROT_EXECUTE: i32 = 4;

/// Lower the maximum protection of `[addr, addr + size)` to read (and write,
/// if `writable`), so no later `mprotect` in this process can make it
/// executable.
fn forbid_exec(addr: u64, size: u64, writable: bool) -> Result<(), PhysError> {
    let max = if writable {
        VM_PROT_READ | VM_PROT_WRITE
    } else {
        VM_PROT_READ
    };
    // SAFETY: only narrows protection of memory the caller owns.
    let kr = unsafe { mach_vm_protect(mach_task_self_, addr, size, 1, max) };
    if kr == KERN_SUCCESS {
        Ok(())
    } else {
        Err(PhysError::NotData(addr))
    }
}

/// The host mapping at or above `addr`: its start, length and details.
fn host_region(addr: u64) -> Option<(u64, u64, RegionInfo)> {
    let (mut start, mut len, mut depth) = (addr, 0u64, 0u32);
    let mut info = RegionInfo::default();
    let mut count = (size_of::<RegionInfo>() / size_of::<u32>()) as u32;
    // SAFETY: out-pointers sized as `count` says, on our own task.
    let kr = unsafe {
        mach_vm_region_recurse(
            mach_task_self_,
            &mut start,
            &mut len,
            &mut depth,
            &mut info,
            &mut count,
        )
    };
    (kr == KERN_SUCCESS).then_some((start, len, info))
}

/// Free ranges of this task's address space within `[from, to)`.
pub fn host_holes(from: u64, to: u64) -> Vec<(u64, u64)> {
    let mut holes = Vec::new();
    let mut at = from;
    while at < to {
        let next = host_region(at).map_or(to, |(start, _, _)| start.min(to));
        if next > at {
            holes.push((at, next));
        }
        match host_region(at) {
            Some((start, len, _)) if start < to => at = start + len,
            _ => break,
        }
    }
    holes
}

/// The host mapping containing `addr`, if it is memory shared with another
/// task and no file's: its start, length and maximum protection's write bit.
pub fn host_shared_data(addr: u64) -> Option<(u64, u64, bool, bool)> {
    const SM_SHARED: u8 = 4;
    const SM_TRUESHARED: u8 = 5;
    const SM_SHARED_ALIASED: u8 = 7;
    let (start, len, info) = host_region(addr)?;
    let shared = matches!(
        info.share_mode,
        SM_SHARED | SM_TRUESHARED | SM_SHARED_ALIASED
    );
    (start <= addr && shared && info.external_pager == 0 && info.is_submap == 0).then_some((
        start,
        len,
        info.protection & VM_PROT_WRITE != 0,
        info.max_protection & VM_PROT_WRITE != 0,
    ))
}

/// Whether the host mapping at `addr` is a private copy (copy-on-write or
/// private), so a snapshot of it is what this task would see until it
/// writes, short of later changes to what it was copied from.
pub fn host_private_copy(addr: u64) -> bool {
    const SM_COW: u8 = 1;
    const SM_PRIVATE: u8 = 2;
    host_region(addr).is_some_and(|(start, _, info)| {
        start <= addr && matches!(info.share_mode, SM_COW | SM_PRIVATE)
    })
}

/// What the host says about the region at `addr`, for diagnostics.
pub fn describe_host_region(addr: u64) -> String {
    let (mut start, mut len, mut depth) = (addr, 0u64, 0u32);
    let mut info = RegionInfo::default();
    let mut count = (size_of::<RegionInfo>() / size_of::<u32>()) as u32;
    // SAFETY: out-pointers sized as `count` says, on our own task.
    let kr = unsafe {
        mach_vm_region_recurse(
            mach_task_self_,
            &mut start,
            &mut len,
            &mut depth,
            &mut info,
            &mut count,
        )
    };
    let RegionInfo {
        protection,
        max_protection,
        share_mode,
        external_pager,
        user_tag,
        is_submap,
        ..
    } = info;
    format!(
        "kr {kr} [{start:#x}, +{len:#x}) prot {protection}/{max_protection} share {share_mode} \
         pager {external_pager} tag {user_tag} submap {is_submap}"
    )
}

/// Refuse host memory in `[addr, addr + size)` unless every region of it is
/// mapped, anonymous (no external pager), and can never be made executable.
/// `file`: whether memory a file backs (shared, not copy-on-write) is allowed.
fn check_data_only(addr: u64, size: u64, file: bool) -> Result<(), PhysError> {
    const VM_REGION_SUBMAP_SHORT_INFO_COUNT_64: u32 =
        (size_of::<RegionInfo>() / size_of::<u32>()) as u32;
    /// `SM_*` share modes. Copy-on-write is refused: its pages may still be
    /// another object's, such as a file's.
    const SM_PRIVATE: u8 = 2;
    const SM_EMPTY: u8 = 3;
    const SM_SHARED: u8 = 4;
    const SM_TRUESHARED: u8 = 5;
    const SM_PRIVATE_ALIASED: u8 = 6;
    const SM_SHARED_ALIASED: u8 = 7;
    let end = addr + size;
    let mut at = addr;
    while at < end {
        let mut start = at;
        let mut len = 0u64;
        let mut depth = 0u32;
        let mut info = RegionInfo::default();
        let mut count = VM_REGION_SUBMAP_SHORT_INFO_COUNT_64;
        // SAFETY: out-pointers sized as `count` says, on our own task.
        let kr = unsafe {
            mach_vm_region_recurse(
                mach_task_self_,
                &mut start,
                &mut len,
                &mut depth,
                &mut info,
                &mut count,
            )
        };
        let anonymous = (info.external_pager == 0 || file)
            && matches!(
                info.share_mode,
                SM_PRIVATE
                    | SM_EMPTY
                    | SM_SHARED
                    | SM_TRUESHARED
                    | SM_PRIVATE_ALIASED
                    | SM_SHARED_ALIASED
            );
        let never_exec = info.max_protection & VM_PROT_EXECUTE == 0;
        if kr != KERN_SUCCESS
            || start > at
            || info.is_submap != 0
            || !anonymous
            || !never_exec
            || maybe_device_memory(&info)
        {
            return Err(PhysError::NotData(at));
        }
        at = start + len;
    }
    Ok(())
}

/// Whether a region may be memory a device such as the GPU also maps.
/// Such pages can carry a type SPTM checks, as executable file pages do (see
/// `insert_host`), and whether stage 2 may take them is unknown, so they are
/// refused. IOKit tags the mappings it makes for drivers; wired memory is
/// what drivers hand to devices.
///
/// `ROSEMARY_HV_GPU_MEMORY=1` lets GPU memory (`VM_MEMORY_IOACCELERATOR`)
/// and the IOKit memory GPU drivers map for notification queues
/// (`VM_MEMORY_IOKIT`) through, to find out whether stage 2 takes it. It
/// may panic the host.
fn maybe_device_memory(info: &RegionInfo) -> bool {
    const VM_MEMORY_IOKIT: u32 = 21;
    const VM_MEMORY_IOSURFACE: u32 = 88;
    const VM_MEMORY_IOACCELERATOR: u32 = 100;
    #[static_init::dynamic]
    static GPU_MEMORY: bool = std::env::var_os("ROSEMARY_HV_GPU_MEMORY").is_some_and(|v| v == "1");
    if *GPU_MEMORY && matches!(info.user_tag, VM_MEMORY_IOACCELERATOR | VM_MEMORY_IOKIT) {
        eprintln!(
            "[hv] passing driver memory (tag {}) to stage 2 (ROSEMARY_HV_GPU_MEMORY)",
            info.user_tag
        );
        return false;
    }
    matches!(
        info.user_tag,
        VM_MEMORY_IOKIT | VM_MEMORY_IOSURFACE | VM_MEMORY_IOACCELERATOR
    ) || info.user_wired_count != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(fd: i32, flags: i32) -> u64 {
        // SAFETY: a fresh mapping the test owns and never unmaps.
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                HOST_PAGE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                flags,
                fd,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    }

    #[test]
    fn accepts_anonymous_data_once_exec_is_forbidden() {
        let addr = map(-1, libc::MAP_ANON | libc::MAP_PRIVATE);
        assert!(
            check_data_only(addr, HOST_PAGE, false).is_err(),
            "max protection still allows exec"
        );
        forbid_exec(addr, HOST_PAGE, true).unwrap();
        check_data_only(addr, HOST_PAGE, false).unwrap();
        // SAFETY: our own mapping; the call must fail.
        let r = unsafe {
            libc::mprotect(
                addr as *mut _,
                HOST_PAGE as usize,
                libc::PROT_READ | libc::PROT_EXEC,
            )
        };
        assert_eq!(r, -1);
    }

    #[test]
    fn refuses_file_backed_memory() {
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let addr = map(std::os::fd::AsRawFd::as_raw_fd(&file), libc::MAP_PRIVATE);
        forbid_exec(addr, HOST_PAGE, true).unwrap();
        assert!(check_data_only(addr, HOST_PAGE, false).is_err());
    }
}
