//! The VM's vCPUs, shared by its guest threads.
//!
//! Hypervisor.framework gives a VM a fixed number of vCPUs and binds each to
//! the host thread that created it, while a guest may have any number of
//! threads. Each guest thread keeps its own host thread, whose port and waits
//! are the guest's, and holds a vCPU only while it needs one: once there are
//! more threads than vCPUs to spare, one about to wait gives its vCPU back if
//! its waits run long or others need one, and creates a new one when it runs
//! again. While threads queue for one, a holder that still runs gets
//! a quantum before it is asked to yield.
//!
//! `ROSEMARY_HV_VCPUS=<n>` caps the pool below what the host allows, to
//! exercise sharing with few threads.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::hvf::{self, HvVcpu};

/// vCPUs a thread entering a wait leaves free for threads that run. A
/// thread keeps its vCPU through a wait only while this many are free, so
/// waiting threads can never hold every vCPU.
const RESERVE: usize = 8;
/// A wait expected to last this long gives its vCPU back once threads
/// outnumber spare vCPUs: destroying and creating one costs ~0.3 ms under
/// load, so shorter waits keep theirs.
pub const LONG_WAIT: Duration = Duration::from_millis(2);
/// How long a holder runs while threads queue before it is asked to
/// yield, as long as xnu's scheduling quantum.
const QUANTUM: Duration = Duration::from_millis(10);
/// The shortest the head of the queue sleeps before checking holders again.
const MIN_RECHECK: Duration = Duration::from_millis(1);
/// What Hypervisor.framework allowed before it could say (macOS 13).
const DEFAULT_CAPACITY: usize = 64;
const NO_VCPU: u64 = u64::MAX;

/// One guest thread's claim on the pool, which other threads read to kick
/// or preempt it.
pub struct Seat {
    vcpu: AtomicU64,
    /// When it last got a vCPU, in nanoseconds since the pool started.
    since: AtomicU64,
    /// A waiting thread asked it to give its vCPU back.
    yield_asked: AtomicBool,
    /// It holds its vCPU through a wait, so asking it to yield is pointless.
    waiting: AtomicBool,
}

impl Seat {
    pub fn new() -> Arc<Self> {
        let seat = Arc::new(Seat {
            vcpu: AtomicU64::new(NO_VCPU),
            since: AtomicU64::new(0),
            yield_asked: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
        });
        let mut state = POOL.lock();
        state.seats.retain(|s| s.strong_count() != 0);
        state.seats.push(Arc::downgrade(&seat));
        POOL.threads.fetch_add(1, Ordering::AcqRel);
        seat
    }

    /// The vCPU it holds, if any.
    pub fn vcpu(&self) -> Option<HvVcpu> {
        let id = self.vcpu.load(Ordering::Acquire);
        (id != NO_VCPU).then_some(id)
    }

    pub(crate) fn set_vcpu(&self, id: Option<HvVcpu>) {
        self.vcpu.store(id.unwrap_or(NO_VCPU), Ordering::Release);
    }

    /// Whether a waiting thread asked it to yield since it last checked.
    pub fn take_yield(&self) -> bool {
        self.yield_asked.swap(false, Ordering::AcqRel)
    }

    /// Mark it waiting or not, returning what it was, since waits nest.
    pub fn set_waiting(&self, waiting: bool) -> bool {
        self.waiting.swap(waiting, Ordering::AcqRel)
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        POOL.threads.fetch_sub(1, Ordering::AcqRel);
    }
}

struct State {
    free: usize,
    /// Tickets of threads waiting for a vCPU, served in order.
    queue: VecDeque<u64>,
    next_ticket: u64,
    seats: Vec<Weak<Seat>>,
}

struct Pool {
    state: Mutex<State>,
    turn: Condvar,
    /// `state.free` and the queue's length, readable without the lock.
    free: AtomicUsize,
    waiters: AtomicUsize,
    /// Live seats, against which `capacity` is spare.
    threads: AtomicUsize,
    capacity: usize,
    epoch: Instant,
}

impl Pool {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }
}

#[static_init::dynamic]
static POOL: Pool = {
    let mut max = 0u32;
    // SAFETY: valid out-pointer; needs no VM.
    let host = match unsafe { hvf::hv_vm_get_max_vcpu_count(&mut max) } {
        hvf::HV_SUCCESS if max != 0 => max as usize,
        _ => DEFAULT_CAPACITY,
    };
    let capacity = std::env::var("ROSEMARY_HV_VCPUS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n != 0)
        .map_or(host, |n| n.min(host));
    Pool {
        state: Mutex::new(State {
            free: capacity,
            queue: VecDeque::new(),
            next_ticket: 0,
            seats: Vec::new(),
        }),
        turn: Condvar::new(),
        free: AtomicUsize::new(capacity),
        waiters: AtomicUsize::new(0),
        threads: AtomicUsize::new(0),
        capacity,
        epoch: Instant::now(),
    }
};

/// Whether a holder asked to yield should give its vCPU back.
pub fn contended() -> bool {
    POOL.waiters.load(Ordering::Acquire) != 0 || POOL.free.load(Ordering::Acquire) < RESERVE
}

/// Whether threads outnumber what the reserve leaves. Until then every one
/// can hold a vCPU and none is ever queued.
pub fn crowded() -> bool {
    let pool = &*POOL;
    pool.threads.load(Ordering::Acquire) + RESERVE > pool.capacity
}

/// Whether a thread entering a wait expected to last `expected` should give
/// its vCPU back.
pub fn release_for_wait(expected: Duration) -> bool {
    crowded() && (contended() || expected >= LONG_WAIT)
}

/// Wait for the right to create a vCPU, in arrival order.
pub fn acquire(seat: &Seat) {
    let pool = &*POOL;
    let mut state = pool.lock();
    if state.queue.is_empty() && state.free != 0 {
        take(pool, &mut state, seat);
        return;
    }
    let ticket = state.next_ticket;
    state.next_ticket += 1;
    state.queue.push_back(ticket);
    pool.waiters.fetch_add(1, Ordering::AcqRel);
    crate::stats::count(crate::stats::Event::VcpuWait);
    loop {
        let head = state.queue.front() == Some(&ticket);
        if head && state.free != 0 {
            state.queue.pop_front();
            pool.waiters.fetch_sub(1, Ordering::AcqRel);
            take(pool, &mut state, seat);
            // The next in line keeps time now, and may be able to go too.
            pool.turn.notify_all();
            return;
        }
        state = if head {
            let recheck = preempt(pool, &state);
            pool.turn.wait_timeout(state, recheck).unwrap().0
        } else {
            pool.turn.wait(state).unwrap()
        };
    }
}

fn take(pool: &Pool, state: &mut State, seat: &Seat) {
    state.free -= 1;
    pool.free.store(state.free, Ordering::Release);
    seat.since.store(pool.now(), Ordering::Release);
}

/// Give back the right [`acquire`] granted, once its vCPU is destroyed.
pub fn release() {
    let pool = &*POOL;
    let mut state = pool.lock();
    state.free += 1;
    pool.free.store(state.free, Ordering::Release);
    drop(state);
    pool.turn.notify_all();
}

/// Ask holders that still run and have had their quantum to give their
/// vCPUs back, one per queued thread not already promised one, longest
/// holders first. Returns how long until the next holder's quantum ends.
fn preempt(pool: &Pool, state: &State) -> Duration {
    let now = pool.now();
    let quantum = QUANTUM.as_nanos() as u64;
    let mut holders: Vec<Arc<Seat>> = state
        .seats
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|s| s.vcpu().is_some() && !s.waiting.load(Ordering::Acquire))
        .collect();
    // A kick that lands before its vCPU enters the guest is lost, so ask again.
    let mut promised = 0;
    for seat in holders
        .iter()
        .filter(|s| s.yield_asked.load(Ordering::Acquire))
    {
        promised += 1;
        kick(seat);
    }
    let mut wanted = state.queue.len().saturating_sub(promised);
    holders.sort_by_key(|s| s.since.load(Ordering::Acquire));
    let mut recheck = if promised == 0 { QUANTUM } else { MIN_RECHECK };
    for seat in holders
        .iter()
        .filter(|s| !s.yield_asked.load(Ordering::Acquire))
    {
        let held = now.saturating_sub(seat.since.load(Ordering::Acquire));
        if held < quantum {
            recheck = recheck.min(Duration::from_nanos(quantum - held));
            break;
        }
        if wanted == 0 {
            break;
        }
        wanted -= 1;
        seat.yield_asked.store(true, Ordering::Release);
        crate::stats::count(crate::stats::Event::VcpuPreempt);
        kick(seat);
        recheck = MIN_RECHECK;
    }
    recheck.max(MIN_RECHECK)
}

fn kick(seat: &Seat) {
    if let Some(id) = seat.vcpu() {
        // SAFETY: any thread may ask a vCPU to exit; one destroyed since
        // makes the call fail harmlessly, and its id's next owner only
        // takes a spurious exit.
        unsafe { hvf::hv_vcpus_exit(&id, 1) };
    }
}
