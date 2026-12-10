//! Host memory the host kernel mapped into this task on its own and may
//! unmap or replace without the companion's say, as IOKit does when a
//! driver frees memory it mapped (IOGPU does so when the GPU is done with a
//! resource, at no call of ours). Such a region in stage 2 still shows the
//! guest the old memory, which must not outlive the host's mapping.
//!
//! A sweeper thread compares each watched region's VM object with the one
//! it entered stage 2 with, off every lock vCPUs take, and queues the ones
//! that changed; a vCPU retires them on its next exit. A guest can only reach
//! memory mapped at a recycled address after learning the address, so IOKit
//! replies carrying an address in a watched region check it at once.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::hvf::HvIpa;

/// How often the sweeper looks. It bounds how long the guest can still see
/// memory a driver freed with no call from this process.
const SWEEP_PERIOD: Duration = Duration::from_millis(5);

#[derive(Clone, Copy)]
struct Watched {
    ipa: HvIpa,
    host: u64,
    size: u64,
    object: u32,
}

static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());
/// Regions found stale and not yet retired, by IPA.
static STALE: Mutex<Vec<HvIpa>> = Mutex::new(Vec::new());
static STALE_PENDING: AtomicBool = AtomicBool::new(false);

/// Watch the region at `ipa`, host memory at `host`, holding VM object `object`.
pub fn add(ipa: HvIpa, host: u64, size: u64, object: u32) {
    WATCHED.lock().unwrap().push(Watched {
        ipa,
        host,
        size,
        object,
    });
    start_sweeper();
}

/// Whether any region is waiting to be retired. Cheap enough for every exit.
pub fn stale_pending() -> bool {
    STALE_PENDING.load(Ordering::Acquire)
}

/// Take the regions waiting to be retired.
pub fn take_stale() -> Vec<HvIpa> {
    let mut stale = STALE.lock().unwrap();
    STALE_PENDING.store(false, Ordering::Release);
    std::mem::take(&mut *stale)
}

fn still_mapped(w: &Watched) -> bool {
    crate::stats::count(crate::stats::Event::RetirePollRegion);
    crate::phys::host_object_at(w.host) == Some(w.object)
}

/// Check `candidates`, stop watching those that changed and queue them.
fn check(candidates: Vec<Watched>) {
    let changed: Vec<HvIpa> = candidates
        .iter()
        .filter(|w| !still_mapped(w))
        .map(|w| w.ipa)
        .collect();
    if changed.is_empty() {
        return;
    }
    crate::stats::count(crate::stats::Event::RetireFound);
    WATCHED
        .lock()
        .unwrap()
        .retain(|w| !changed.contains(&w.ipa));
    STALE.lock().unwrap().extend(changed);
    STALE_PENDING.store(true, Ordering::Release);
}

fn start_sweeper() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::Builder::new()
        .name("stale host memory sweeper".into())
        .spawn(|| {
            loop {
                std::thread::sleep(SWEEP_PERIOD);
                let snapshot = WATCHED.lock().unwrap().clone();
                crate::stats::count(crate::stats::Event::RetireSweep);
                check(snapshot);
            }
        })
        .expect("spawning the stale host memory sweeper");
}

/// Check the watched regions overlapping the host mapping at each 64-bit
/// value in `bytes` that points into one, as a reply that hands the guest
/// an address does.
pub fn check_addresses_in(bytes: &[u8]) {
    let watched = WATCHED.lock().unwrap().clone();
    let Some(lo) = watched.iter().map(|w| w.host).min() else {
        return;
    };
    let hi = watched.iter().map(|w| w.host + w.size).max().unwrap();
    let mut candidates: Vec<Watched> = Vec::new();
    // Structures pack 64-bit fields at 4-byte alignment.
    for at in (0..bytes.len().saturating_sub(7)).step_by(4) {
        let value = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        if value < lo || value >= hi || !watched.iter().any(|w| contains(w, value)) {
            continue;
        }
        // The new mapping can be larger than the region it replaced.
        let (start, end) = crate::phys::host_extent_at(value).unwrap_or((value, value + 1));
        for w in watched
            .iter()
            .filter(|w| w.host < end && start < w.host + w.size)
        {
            if !candidates.iter().any(|c| c.ipa == w.ipa) {
                candidates.push(*w);
            }
        }
    }
    if !candidates.is_empty() {
        check(candidates);
    }
}

fn contains(w: &Watched, value: u64) -> bool {
    w.host <= value && value < w.host + w.size
}
