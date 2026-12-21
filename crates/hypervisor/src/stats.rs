//! `ROSEMARY_HV_STATS=<seconds>`: every that many seconds, print how many
//! exits of each kind the guest took and how long the host spent on them,
//! to find what makes a guest slower in the VM than on the host.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// BSD syscalls are numbered below this; Mach traps follow at `MACH_BASE + n`.
const MACH_BASE: usize = 1024;
const MACH_TRAPS: usize = 128;
const EXTRA_BASE: usize = MACH_BASE + MACH_TRAPS;

/// Exits and host work that are not syscalls.
#[derive(Clone, Copy)]
pub enum Event {
    /// Time the vCPU spent in `hv_vcpu_run`, guest code included.
    Run,
    /// `hv_vcpu_run` returned for something other than an EL0 exception.
    OtherExit,
    FaultAnon,
    FaultFile,
    FaultHost,
    FaultHostCopy,
    FaultResolved,
    FaultSignal,
    FaultAdopt,
    RetireStale,
    RetirePollRegion,
    RetireSweep,
    RetireFound,
    DropHostCopies,
    /// Left to EL1 on a thread's way back to guest code.
    TlbDeferred,
    /// Every translation, at once.
    TlbFlush,
    /// A guest thread created a vCPU to run again.
    VcpuAttach,
    /// A guest thread gave its vCPU back before a wait.
    VcpuDetach,
    /// A guest thread found every vCPU taken and queued for one.
    VcpuWait,
    /// A queued thread asked a running one to yield its vCPU.
    VcpuPreempt,
}

const EVENTS: [&str; 20] = [
    "guest run",
    "other exit",
    "fault anon",
    "fault file",
    "fault host",
    "fault hostcopy",
    "fault already mapped",
    "fault -> signal",
    "fault adopt",
    "retire stale host",
    "retire: region polled",
    "retire: sweep",
    "retire: found stale",
    "drop host copies",
    "TLB invalidation on return",
    "TLB flush",
    "vcpu attach",
    "vcpu detach",
    "vcpu wait",
    "vcpu preempt",
];

const SLOTS: usize = EXTRA_BASE + EVENTS.len();

static COUNT: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static NANOS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

#[static_init::dynamic]
static PERIOD: Option<u64> = std::env::var("ROSEMARY_HV_STATS")
    .ok()
    .and_then(|v| v.parse().ok());

pub fn enabled() -> bool {
    PERIOD.is_some()
}

/// A started measurement, or nothing when stats are off.
pub struct Timer(Option<Instant>);

pub fn start() -> Timer {
    Timer(enabled().then(Instant::now))
}

fn record(slot: usize, timer: Timer) {
    if let Some(at) = timer.0 {
        COUNT[slot].fetch_add(1, Relaxed);
        NANOS[slot].fetch_add(at.elapsed().as_nanos() as u64, Relaxed);
    }
}

pub fn event(event: Event, timer: Timer) {
    record(EXTRA_BASE + event as usize, timer);
}

/// Count `event` with no duration.
pub fn count(event: Event) {
    if enabled() {
        COUNT[EXTRA_BASE + event as usize].fetch_add(1, Relaxed);
    }
}

/// A syscall numbered as `x16` holds it: negative for Mach traps.
pub fn syscall(number: u64, timer: Timer) {
    let signed = number as i32;
    let slot = if signed < 0 {
        MACH_BASE + (signed.unsigned_abs() as usize).min(MACH_TRAPS - 1)
    } else {
        (signed as usize).min(MACH_BASE - 1)
    };
    record(slot, timer);
}

fn name(slot: usize) -> String {
    if slot < MACH_BASE {
        crate::syscall::names::bsd(slot as u32)
    } else if slot < EXTRA_BASE {
        crate::syscall::names::mach((slot - MACH_BASE) as u32)
    } else {
        EVENTS[slot - EXTRA_BASE].to_owned()
    }
}

/// Start the reporter thread if stats were asked for.
pub fn start_reporter() {
    let Some(secs) = *PERIOD else { return };
    std::thread::spawn(move || {
        const SHOWN: usize = 25;
        let mut last = [(0u64, 0u64); SLOTS];
        loop {
            std::thread::sleep(Duration::from_secs(secs));
            let mut rows: Vec<(usize, u64, u64)> = (0..SLOTS)
                .map(|i| {
                    let now = (COUNT[i].load(Relaxed), NANOS[i].load(Relaxed));
                    let delta = (now.0 - last[i].0, now.1 - last[i].1);
                    last[i] = now;
                    (i, delta.0, delta.1)
                })
                .filter(|&(_, n, _)| n != 0)
                .collect();
            rows.sort_by_key(|&(_, n, ns)| std::cmp::Reverse((ns, n)));
            // Untimed counters always show, after the slowest timed rows.
            let (timed, counted): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| r.2 != 0);
            let mut out = format!("[hv] stats over {secs} s:");
            for &(slot, n, _) in &counted {
                out += &format!("\n  {n:>10} x  {}", name(slot));
            }
            for (slot, n, ns) in timed.into_iter().take(SHOWN) {
                out += &format!(
                    "\n  {:>9.1} ms {:>10} x {:>8.2} us  {}",
                    ns as f64 / 1e6,
                    n,
                    ns as f64 / 1e3 / n as f64,
                    name(slot)
                );
            }
            eprintln!("{out}");
        }
    });
}
