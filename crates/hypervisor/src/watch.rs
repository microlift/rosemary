//! Host memory the host kernel mapped into this task on its own and may
//! unmap or replace without the companion's say, as IOKit does when a
//! driver frees memory it mapped (IOGPU does so when the GPU is done with a
//! resource, at no call of ours). Such a region in stage 2 still shows the
//! guest the old memory, which must not outlive the host's mapping.
//!
//! A sweeper thread compares what each watched region's host addresses map
//! now with what they mapped when the region entered stage 2, off every lock
//! vCPUs take, and queues the ones that changed; a vCPU retires them on its
//! next exit. A guest can only reach memory mapped at a recycled address
//! after learning the address, so IOKit replies carrying an address in a
//! watched region check it at once. A thread that checks must find every
//! changed region still watched, queued or being retired, whatever other
//! threads do meanwhile, or it takes the new address back to the guest while
//! the old memory is still there. Until a region is retired, the companion
//! reaches it through a [`HostView`], which shows what the guest still sees.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::hvf::HvIpa;
use crate::phys::{HostIdentity, HostObjectRef, HostView, host_identity};
use crate::space::PAGE_ZERO_END;

/// How often the sweeper looks. It bounds how long the guest can still see
/// memory a driver freed with no call from this process.
const SWEEP_PERIOD: Duration = Duration::from_millis(5);
/// The sweeper idles at least this many times as long as its last sweep
/// took, so it never takes more than a twentieth of a core: each region
/// costs a Mach call, and a game can have a thousand watched.
///
/// FIXME (ACCURACY): past ~200 watched regions this stretches the bound
/// beyond [`SWEEP_PERIOD`].
const SWEEP_IDLE_RATIO: u32 = 19;

/// What host memory at `[host, host + size)` was when it was captured.
pub struct HostMapping {
    host: u64,
    size: u64,
    identity: HostIdentity,
    /// Keeps the object's id from naming a later object while it is compared.
    held: HostObjectRef,
}

impl HostMapping {
    /// What is mapped at `[host, host + size)` now. Capture it before the
    /// memory enters stage 2, so a change in between reads as stale.
    ///
    /// For memory shared with another mapping: holding part of a private
    /// object gives this task's mapping a copy, which this refuses.
    pub fn capture(host: u64, size: u64, writable: bool) -> Option<Self> {
        let identity = host_identity(host, size)?;
        let held = HostObjectRef::take(host, size, writable)?;
        // Changed while taking the reference: what is held may not be what is mapped.
        (host_identity(host, size)? == identity).then_some(HostMapping {
            host,
            size,
            identity,
            held,
        })
    }

    /// A mapping of the captured memory that stays what it was, for the
    /// companion to reach it through while the guest may still see it.
    pub fn view(&self) -> Option<HostView> {
        let view = self.held.map()?;
        // Anything else, such as a copy, would not follow the memory.
        (host_identity(view.addr(), self.size) == Some(self.identity)).then_some(view)
    }

    fn is_current(&self) -> bool {
        crate::stats::count(crate::stats::Event::RetirePollRegion);
        host_identity(self.host, self.size) == Some(self.identity)
    }
}

struct Watched {
    ipa: HvIpa,
    mapping: HostMapping,
}

/// Watched regions by host address, so a reply's addresses find theirs
/// without a pass over all of them.
struct Index {
    by_host: BTreeMap<(u64, HvIpa), Arc<Watched>>,
    /// No region is larger, which bounds how far below an address a region
    /// overlapping it can start.
    longest: u64,
}

impl Index {
    const fn new() -> Self {
        Index {
            by_host: BTreeMap::new(),
            longest: 0,
        }
    }

    /// The regions overlapping host `[start, end)`.
    fn overlapping(&self, start: u64, end: u64) -> impl Iterator<Item = &Arc<Watched>> {
        let lowest = start.saturating_sub(self.longest);
        self.by_host
            .range((lowest, 0)..(end, 0))
            .map(|(_, w)| w)
            .filter(move |w| start < w.mapping.host + w.mapping.size)
    }

    /// Where the highest watched region ends.
    fn end(&self) -> Option<u64> {
        let (&(last, _), _) = self.by_host.last_key_value()?;
        self.overlapping(last, u64::MAX)
            .map(|w| w.mapping.host + w.mapping.size)
            .max()
    }
}

/// Regions watched and regions found stale; [`WATCH`] is the process's.
struct Watch {
    watched: Mutex<Index>,
    /// Regions found stale and not yet retired, by IPA. Locked after `watched`.
    stale: Mutex<Vec<HvIpa>>,
    /// Whether `stale` is nonempty; changed only with it locked.
    pending: AtomicBool,
}

static WATCH: Watch = Watch::new();

/// Watch the region at `ipa` for its host memory changing from `mapping`.
pub fn add(ipa: HvIpa, mapping: HostMapping) {
    WATCH.add(ipa, mapping);
    start_sweeper();
}

/// Whether any region is waiting to be retired. Cheap enough for every exit.
pub fn stale_pending() -> bool {
    WATCH.stale_pending()
}

/// Take the regions waiting to be retired.
pub fn take_stale() -> Vec<HvIpa> {
    WATCH.take_stale()
}

/// Check the watched regions overlapping the host mapping at each 64-bit
/// value in `bytes`, as a reply that hands the guest an address does.
pub fn check_addresses_in(bytes: &[u8]) {
    WATCH.check_addresses_in(bytes);
}

fn start_sweeper() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::Builder::new()
        .name("stale host memory sweeper".into())
        .spawn(|| {
            let mut idle = SWEEP_PERIOD;
            loop {
                std::thread::sleep(idle);
                crate::stats::count(crate::stats::Event::RetireSweep);
                let started = Instant::now();
                WATCH.sweep();
                idle = SWEEP_PERIOD.max(started.elapsed() * SWEEP_IDLE_RATIO);
            }
        })
        .expect("spawning the stale host memory sweeper");
}

impl Watch {
    const fn new() -> Self {
        Watch {
            watched: Mutex::new(Index::new()),
            stale: Mutex::new(Vec::new()),
            pending: AtomicBool::new(false),
        }
    }

    fn add(&self, ipa: HvIpa, mapping: HostMapping) {
        let key = (mapping.host, ipa);
        let watched = Arc::new(Watched { ipa, mapping });
        {
            let mut index = self.watched.lock().unwrap();
            index.longest = index.longest.max(watched.mapping.size);
            index.by_host.insert(key, watched.clone());
        }
        // A reply checked since the capture could not find this region.
        self.check(&[watched]);
    }

    fn stale_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    fn take_stale(&self) -> Vec<HvIpa> {
        let mut stale = self.stale.lock().unwrap();
        self.pending.store(false, Ordering::Release);
        std::mem::take(&mut *stale)
    }

    fn snapshot(&self) -> Vec<Arc<Watched>> {
        self.watched
            .lock()
            .unwrap()
            .by_host
            .values()
            .cloned()
            .collect()
    }

    fn sweep(&self) {
        self.check(&self.snapshot());
    }

    /// Check `candidates`, stop watching those that changed and queue them.
    fn check(&self, candidates: &[Arc<Watched>]) {
        let changed: Vec<&Arc<Watched>> = candidates
            .iter()
            .filter(|w| !w.mapping.is_current())
            .collect();
        if changed.is_empty() {
            return;
        }
        // Only the check that stops watching a region queues it, so one two
        // checks find at once is queued once. Both under the one lock, so
        // that no other check finds it neither watched nor queued.
        let mut index = self.watched.lock().unwrap();
        let mut stale = self.stale.lock().unwrap();
        let queued = stale.len();
        for w in changed {
            let key = (w.mapping.host, w.ipa);
            if index
                .by_host
                .get(&key)
                .is_some_and(|now| Arc::ptr_eq(now, w))
            {
                index.by_host.remove(&key);
                stale.push(w.ipa);
            }
        }
        if stale.len() != queued {
            crate::stats::count(crate::stats::Event::RetireFound);
            self.pending.store(true, Ordering::Release);
        }
    }

    fn check_addresses_in(&self, bytes: &[u8]) {
        let mut values: Vec<u64> = {
            let index = self.watched.lock().unwrap();
            let Some(hi) = index.end() else {
                return;
            };
            // Structures pack 64-bit fields at 4-byte alignment. Page zero
            // is never mapped, so smaller values cannot be addresses.
            // FIXME (ACCURACY): a new mapping is taken to start at most a
            // region's length below the region it replaced, so each lookup
            // below costs a Mach call only for values near a region.
            (0..bytes.len().saturating_sub(7))
                .step_by(4)
                .map(|at| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()))
                .filter(|&value| {
                    (PAGE_ZERO_END..hi).contains(&value)
                        && index
                            .overlapping(value, value.saturating_add(index.longest + 1))
                            .next()
                            .is_some()
                })
                .collect()
        };
        values.sort_unstable();
        values.dedup();
        // A new mapping can start below the region it replaced and cover
        // only part of it, so the address may be outside every region.
        // Values inside an extent already found need no second lookup.
        let mut extents: Vec<(u64, u64)> = Vec::new();
        for value in values {
            if extents.last().is_some_and(|&(_, end)| value < end) {
                continue;
            }
            extents.push(crate::phys::host_extent_at(value).unwrap_or((value, value + 1)));
        }
        let mut candidates: Vec<Arc<Watched>> = Vec::new();
        {
            let index = self.watched.lock().unwrap();
            for &(start, end) in &extents {
                for w in index.overlapping(start, end) {
                    if !candidates.iter().any(|c| Arc::ptr_eq(c, w)) {
                        candidates.push(w.clone());
                    }
                }
            }
        }
        if !candidates.is_empty() {
            self.check(&candidates);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::time::Instant;

    use super::*;
    use crate::phys::HOST_PAGE;

    /// Map `[at, at + size)` afresh as touched shared anonymous memory, as
    /// a driver maps its buffers: at `at` exactly, or anywhere for zero.
    fn map_shared(at: u64, size: u64) -> u64 {
        let fixed = if at == 0 { 0 } else { libc::MAP_FIXED };
        // SAFETY: a new mapping, or one replacing a test's own mapping.
        let p = unsafe {
            libc::mmap(
                at as *mut _,
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_SHARED | fixed,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        for page in (0..size).step_by(HOST_PAGE as usize) {
            // SAFETY: inside the mapping just made.
            unsafe { *(p as *mut u8).add(page as usize) = 1 };
        }
        p as u64
    }

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_vm_remap(
            target: u32,
            address: *mut u64,
            size: u64,
            mask: u64,
            flags: i32,
            source: u32,
            source_address: u64,
            copy: i32,
            cur: *mut i32,
            max: *mut i32,
            inheritance: u32,
        ) -> i32;
    }

    /// Map `[at, at + size)` a second time elsewhere, as memory a driver
    /// shares with this task is mapped in the driver too. Returns where.
    fn alias(at: u64, size: u64) -> u64 {
        const VM_FLAGS_ANYWHERE: i32 = 1;
        const VM_INHERIT_NONE: u32 = 2;
        let (mut to, mut cur, mut max) = (0u64, 0, 0);
        // SAFETY: maps existing memory of our own task at a new address.
        let kr = unsafe {
            mach_vm_remap(
                mach_task_self_,
                &mut to,
                size,
                0,
                VM_FLAGS_ANYWHERE,
                mach_task_self_,
                at,
                0,
                &mut cur,
                &mut max,
                VM_INHERIT_NONE,
            )
        };
        assert_eq!(kr, 0);
        to
    }

    /// Replace the memory at `at` twice in place, which makes xnu give the
    /// new object the freed original's id nearly always.
    fn recycle(at: u64, size: u64) {
        map_shared(at, size);
        map_shared(at, size);
    }

    /// Watch new driver-like memory, whose other mapping then goes away, as
    /// the driver's does when it frees the memory.
    fn watch_new(watch: &Watch, ipa: HvIpa, size: u64) -> u64 {
        let host = map_shared(0, size);
        let driver = alias(host, size);
        watch.add(ipa, HostMapping::capture(host, size, true).unwrap());
        // SAFETY: the test's own second mapping.
        assert_eq!(unsafe { libc::munmap(driver as *mut _, size as usize) }, 0);
        host
    }

    #[test]
    fn keeps_unchanged_regions() {
        let watch = Watch::new();
        watch_new(&watch, 0x1000, HOST_PAGE);
        watch.sweep();
        assert!(!watch.stale_pending());
        assert!(watch.take_stale().is_empty());
    }

    /// Repeated, since whether an id is recycled depends on what else the
    /// process allocates meanwhile.
    #[test]
    fn retires_region_whose_object_id_was_recycled() {
        const ROUNDS: usize = 64;
        for _ in 0..ROUNDS {
            let watch = Watch::new();
            let host = watch_new(&watch, 0x1000, HOST_PAGE);
            recycle(host, HOST_PAGE);
            watch.sweep();
            assert!(watch.stale_pending());
            assert_eq!(watch.take_stale(), [0x1000]);
            assert!(!watch.stale_pending());
        }
    }

    #[test]
    fn retires_region_whose_tail_was_replaced() {
        let watch = Watch::new();
        let host = watch_new(&watch, 0x1000, 2 * HOST_PAGE);
        map_shared(host + HOST_PAGE, HOST_PAGE);
        watch.sweep();
        assert_eq!(watch.take_stale(), [0x1000]);
    }

    #[test]
    fn queues_a_region_once_across_sweeps() {
        let watch = Watch::new();
        let host = watch_new(&watch, 0x1000, HOST_PAGE);
        recycle(host, HOST_PAGE);
        watch.sweep();
        watch.sweep();
        assert_eq!(watch.take_stale(), [0x1000]);
        watch.sweep();
        assert!(!watch.stale_pending());
    }

    fn read(at: u64) -> u8 {
        // SAFETY: a byte of a live test mapping.
        unsafe { (at as *const u8).read_volatile() }
    }

    fn write(at: u64, value: u8) {
        // SAFETY: a byte of a live, writable test mapping.
        unsafe { (at as *mut u8).write_volatile(value) }
    }

    /// Captured driver-like memory at `host` and a view of it.
    fn viewed(writable: bool) -> (u64, HostMapping, HostView) {
        let host = map_shared(0, HOST_PAGE);
        alias(host, HOST_PAGE);
        let mapping = HostMapping::capture(host, HOST_PAGE, writable).unwrap();
        let view = mapping.view().unwrap();
        (host, mapping, view)
    }

    #[test]
    fn view_shares_the_memory_both_ways() {
        let (host, _mapping, view) = viewed(true);
        write(host + 8, 0x5a);
        assert_eq!(read(view.addr() + 8), 0x5a);
        write(view.addr() + 9, 0xa5);
        assert_eq!(read(host + 9), 0xa5);
    }

    #[test]
    fn view_keeps_showing_the_captured_memory_once_replaced() {
        let (host, mapping, view) = viewed(true);
        write(host + 8, 0x5a);
        recycle(host, HOST_PAGE);
        assert_eq!(read(host + 8), 0);
        assert_eq!(read(view.addr() + 8), 0x5a);
        assert!(!mapping.is_current());
    }

    #[test]
    fn read_only_view_follows_the_memory_and_refuses_writes() {
        let (host, _mapping, view) = viewed(false);
        write(host + 8, 0x5a);
        assert_eq!(read(view.addr() + 8), 0x5a);
        // SAFETY: changes protection of the test's own view only; must fail.
        let r = unsafe {
            libc::mprotect(
                view.addr() as *mut _,
                HOST_PAGE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        assert_eq!(r, -1);
    }

    #[test]
    fn view_is_never_executable() {
        let (_, _, view) = viewed(true);
        // SAFETY: as above.
        let r = unsafe {
            libc::mprotect(
                view.addr() as *mut _,
                HOST_PAGE as usize,
                libc::PROT_READ | libc::PROT_EXEC,
            )
        };
        assert_eq!(r, -1);
    }

    /// What makes holding the object necessary: unheld, a later object gets a
    /// freed one's id. How many are freed in between depends on xnu's per-CPU
    /// caches, so this looks for any of them.
    #[test]
    fn unheld_object_ids_are_recycled() {
        const ATTEMPTS: usize = 1024;
        let host = map_shared(0, HOST_PAGE);
        let mut freed = Vec::new();
        let recycled = (0..ATTEMPTS).any(|_| {
            freed.push(host_identity(host, HOST_PAGE).unwrap());
            map_shared(host, HOST_PAGE);
            freed.contains(&host_identity(host, HOST_PAGE).unwrap())
        });
        assert!(recycled);
    }

    #[test]
    fn refuses_to_capture_a_range_two_mappings_hold() {
        let host = map_shared(0, 2 * HOST_PAGE);
        alias(host, 2 * HOST_PAGE);
        map_shared(host + HOST_PAGE, HOST_PAGE);
        assert!(HostMapping::capture(host, 2 * HOST_PAGE, true).is_none());
        assert!(HostMapping::capture(host, HOST_PAGE, true).is_some());
    }

    #[test]
    fn reply_naming_a_recycled_address_retires_it_at_once() {
        let watch = Watch::new();
        let host = watch_new(&watch, 0x1000, 2 * HOST_PAGE);
        let kept = watch_new(&watch, 0x2000, HOST_PAGE);
        recycle(host, 2 * HOST_PAGE);
        // A 64-bit field at 4-byte alignment, pointing inside the region.
        let mut reply = vec![0u8; 4];
        reply.extend_from_slice(&(host + 0x10).to_le_bytes());
        reply.extend_from_slice(&kept.to_le_bytes());
        watch.check_addresses_in(&reply);
        assert_eq!(watch.take_stale(), [0x1000]);
    }

    /// A driver that frees a buffer can map a larger one starting below
    /// it, so the reply names an address no watched region holds.
    #[test]
    fn reply_naming_a_mapping_that_starts_below_a_region_retires_it() {
        let watch = Watch::new();
        let below = map_shared(0, 2 * HOST_PAGE);
        let host = below + HOST_PAGE;
        map_shared(host, HOST_PAGE);
        let driver = alias(host, HOST_PAGE);
        watch.add(0x1000, HostMapping::capture(host, HOST_PAGE, true).unwrap());
        // SAFETY: the test's own second mapping.
        assert_eq!(
            unsafe { libc::munmap(driver as *mut _, HOST_PAGE as usize) },
            0
        );
        map_shared(below, 2 * HOST_PAGE);
        watch.check_addresses_in(&below.to_le_bytes());
        assert_eq!(watch.take_stale(), [0x1000]);
    }

    /// The new mapping starts inside the region, above where it begins.
    #[test]
    fn reply_naming_a_mapping_that_replaced_a_regions_tail_retires_it() {
        let watch = Watch::new();
        let host = watch_new(&watch, 0x1000, 2 * HOST_PAGE);
        let tail = host + HOST_PAGE;
        map_shared(tail, HOST_PAGE);
        watch.check_addresses_in(&tail.to_le_bytes());
        assert_eq!(watch.take_stale(), [0x1000]);
    }

    #[test]
    fn reply_without_a_watched_address_checks_nothing() {
        let watch = Watch::new();
        let host = watch_new(&watch, 0x1000, HOST_PAGE);
        recycle(host, HOST_PAGE);
        watch.check_addresses_in(&(host + HOST_PAGE).to_le_bytes());
        watch.check_addresses_in(&host.to_le_bytes()[..7]);
        assert!(!watch.stale_pending());
    }

    /// As a driver can replace memory between the capture and the watch.
    #[test]
    fn a_region_replaced_before_it_is_watched_is_retired() {
        let watch = Watch::new();
        let host = map_shared(0, HOST_PAGE);
        let driver = alias(host, HOST_PAGE);
        let mapping = HostMapping::capture(host, HOST_PAGE, true).unwrap();
        // SAFETY: the test's own second mapping.
        assert_eq!(
            unsafe { libc::munmap(driver as *mut _, HOST_PAGE as usize) },
            0
        );
        recycle(host, HOST_PAGE);
        watch.add(0x1000, mapping);
        assert_eq!(watch.take_stale(), [0x1000]);
    }

    /// However another check of the same region is going, a thread that checks
    /// the address it was given knows something is stale before it goes on.
    #[test]
    fn a_reply_check_never_misses_a_region_a_sweep_is_queueing() {
        const ROUNDS: usize = 4000;
        let watch = Watch::new();
        let (start, end) = (Barrier::new(2), Barrier::new(2));
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..ROUNDS {
                    start.wait();
                    watch.sweep();
                    end.wait();
                }
            });
            let missed = (0..ROUNDS)
                .filter(|&round| {
                    let host = watch_new(&watch, 0x1000, HOST_PAGE);
                    recycle(host, HOST_PAGE);
                    start.wait();
                    // Spread the checks over the sweep.
                    (0..round % 512).for_each(|_| std::hint::spin_loop());
                    watch.check_addresses_in(&host.to_le_bytes());
                    let missed = !watch.stale_pending();
                    end.wait();
                    watch.take_stale();
                    missed
                })
                .count();
            assert_eq!(missed, 0);
        });
    }

    /// Sweeps and reply checks racing over the same changed regions queue
    /// each exactly once.
    #[test]
    fn racing_checks_queue_each_region_once() {
        const REGIONS: u64 = 64;
        const CHECKERS: usize = 8;
        let watch = Watch::new();
        let hosts: Vec<u64> = (0..REGIONS)
            .map(|i| watch_new(&watch, 0x1000 * (i + 1), HOST_PAGE))
            .collect();
        for &host in &hosts {
            recycle(host, HOST_PAGE);
        }
        let reply: Vec<u8> = hosts.iter().flat_map(|h| h.to_le_bytes()).collect();
        let start = Barrier::new(CHECKERS);
        std::thread::scope(|s| {
            for i in 0..CHECKERS {
                let (watch, reply, start) = (&watch, &reply, &start);
                s.spawn(move || {
                    start.wait();
                    if i % 2 == 0 {
                        watch.sweep();
                    } else {
                        watch.check_addresses_in(reply);
                    }
                });
            }
        });
        let mut stale = watch.take_stale();
        stale.sort();
        let want: Vec<HvIpa> = (1..=REGIONS).map(|i| 0x1000 * i).collect();
        assert_eq!(stale, want);
    }

    /// Regions replaced while sweepers run and a consumer drains the queue
    /// as a vCPU does: none is lost, none is queued twice, and no region
    /// left alone is ever reported.
    #[test]
    fn concurrent_churn_loses_and_invents_nothing() {
        const KEPT: u64 = 16;
        const CHURNED: u64 = 256;
        const SWEEPERS: usize = 4;
        const DEADLINE: Duration = Duration::from_secs(20);
        let watch = Watch::new();
        for i in 0..KEPT {
            watch_new(&watch, i, HOST_PAGE);
        }
        let done = AtomicBool::new(false);
        let taken = std::thread::scope(|s| {
            for _ in 0..SWEEPERS {
                s.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        watch.sweep();
                    }
                });
            }
            s.spawn(|| {
                for i in KEPT..KEPT + CHURNED {
                    let host = watch_new(&watch, i, HOST_PAGE);
                    recycle(host, HOST_PAGE);
                }
            });
            let consumer = s.spawn(|| {
                let started = Instant::now();
                let mut taken = Vec::new();
                while (taken.len() as u64) < CHURNED && started.elapsed() < DEADLINE {
                    if watch.stale_pending() {
                        taken.extend(watch.take_stale());
                    }
                    std::hint::spin_loop();
                }
                taken
            });
            let taken = consumer.join().unwrap();
            done.store(true, Ordering::Relaxed);
            taken
        });
        let mut sorted = taken.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), taken.len(), "a region was queued twice");
        assert_eq!(sorted, (KEPT..KEPT + CHURNED).collect::<Vec<_>>());
        assert_eq!(watch.snapshot().len() as u64, KEPT);
        assert!(!watch.stale_pending());
    }
}
