//! Lifts done ahead of first use, on worker threads.
//!
//! Realizing a guest's classes hands out an `IMP` for every method, and lifting
//! each one there, serially and before `main`, is most of a large program's start-up.
//! The lift only has to be done before the method's first call, and one that is not
//! done by then is done by the caller as any other miss is.
//!
//! The same workers lift ahead along a program's static control flow: when a region
//! is translated, the constant targets it can branch or call to are queued, so that
//! a thread running cold code finds its next region compiled or already compiling
//! instead of compiling every one itself, one after another. Each hop away from code
//! that actually ran is a level further back in the queue, and past
//! [`ahead_depth`] hops nothing is queued at all.
//!
//! Last come upgrades: under [`crate::jit::tiered`] compilation every region is first
//! compiled cheaply, and replaced here by code compiled at the level the run asked
//! for. Cheap code counts how often it is entered, and the most entered goes first: a
//! few regions out of thousands are where a program spends its time. One entered often
//! enough goes before lifts that are only a guess.
//!
//! A guest's `fork` waits for every running job and holds the queue across it
//! ([`crate::fork`]).

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use static_init::dynamic;

use crate::cache::Translation;
use crate::vm::Vm;

/// Workers never outnumber this, however many CPUs there are: they compete with
/// the guest's own start-up.
const MAX_WORKERS: usize = 4;

/// Workers upgrading at once never outnumber this. An upgrade compiles at the run's
/// full level and takes several times as long as a lift, so with every worker on one
/// the lift a thread is about to need waits behind them.
const MAX_UPGRADERS: usize = 2;

/// Entries that make replacing a region more urgent than lifting ahead: enough for the
/// time it loses to cheap code to rival what the upgrade takes to compile.
const HOT_ENTRIES: u64 = 10_000;

/// How many upgrades one ranking picks.
const RANKED: usize = 16;

/// How long a ranking stands, at least. Counts move fast while a program warms up.
const RANKING_LASTS: Duration = Duration::from_millis(5);

/// A ranking stands this many times as long as it took, however many regions wait.
const RANKING_SHARE: u32 = 20;

/// How many hops past code that ran a lift ahead may go, unless
/// `ROSEMARY_LIFT_AHEAD` says otherwise. `0` turns lifting ahead off.
/// Deeper speculation competes with demand lifts during startup.
const DEFAULT_AHEAD_DEPTH: usize = 1;

/// Queued addresses past this many at one depth push out the oldest: an address
/// queued long ago belongs to code the guest has most likely left behind.
const MAX_QUEUED_PER_DEPTH: usize = 4096;

pub const AHEAD_ENV: &str = "ROSEMARY_LIFT_AHEAD";

/// How many hops past code that ran a lift ahead may go.
pub fn ahead_depth() -> usize {
    #[dynamic]
    static DEPTH: usize = std::env::var(AHEAD_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_AHEAD_DEPTH);
    *DEPTH
}

/// A region waiting for an upgrade.
struct Waiting {
    va: u64,
    /// Whether the host entered it. Links count in `code`, and the host's entry does too,
    /// so this only tells apart regions that ran and were counted no further.
    ran: bool,
    code: Option<Arc<Translation>>,
}

impl Waiting {
    fn entered(&self) -> u64 {
        self.code.as_ref().map_or(0, |code| code.times_entered())
    }
}

/// Regions waiting for an upgrade, and which come next.
#[derive(Default)]
struct Upgrades {
    /// In the order they were asked for, but for what a ranking put back.
    waiting: Vec<Waiting>,
    /// The most entered as of the last ranking, that first, with their counts then.
    next: VecDeque<(u64, Waiting)>,
    /// When to rank again.
    stale: Option<Instant>,
}

impl Upgrades {
    const fn new() -> Self {
        Self {
            waiting: Vec::new(),
            next: VecDeque::new(),
            stale: None,
        }
    }

    fn rank(&mut self) {
        let start = Instant::now();
        if self.next.is_empty() || self.stale.is_none_or(|at| at <= start) {
            self.waiting.extend(self.next.drain(..).map(|(_, w)| w));
            let mut ranks: Vec<_> = (self.waiting.iter().enumerate())
                .map(|(age, w)| (Reverse(w.entered()), !w.ran, age))
                .collect();
            if ranks.len() > RANKED {
                ranks.select_nth_unstable(RANKED);
                ranks.truncate(RANKED);
            }
            ranks.sort_unstable();
            let mut picked: Vec<_> = (0..self.waiting.len()).map(|_| None).collect();
            for (place, &(Reverse(entered), _, age)) in ranks.iter().enumerate() {
                picked[age] = Some((place, entered));
            }
            let mut next: Vec<_> = Vec::with_capacity(ranks.len());
            let mut rest = Vec::with_capacity(self.waiting.len());
            for (waiting, pick) in self.waiting.drain(..).zip(picked) {
                match pick {
                    Some((place, entered)) => next.push((place, entered, waiting)),
                    None => rest.push(waiting),
                }
            }
            next.sort_unstable_by_key(|&(place, ..)| place);
            self.next = next.into_iter().map(|(_, n, w)| (n, w)).collect();
            self.waiting = rest;
            let lasts = RANKING_LASTS.max(start.elapsed() * RANKING_SHARE);
            self.stale = Some(start + lasts);
        }
    }

    /// The most entered region, if it was entered at least `entries` times.
    fn pop(&mut self, entries: u64) -> Option<u64> {
        self.rank();
        let &(entered, _) = self.next.front()?;
        (entered >= entries).then(|| self.next.pop_front().unwrap().1.va)
    }

    /// How many wait: `(ran, only lifted ahead)`.
    fn len(&self) -> (usize, usize) {
        let all = self.waiting.iter().chain(self.next.iter().map(|(_, w)| w));
        let ran = all.filter(|w| w.ran).count();
        (ran, self.waiting.len() + self.next.len() - ran)
    }

    fn clear(&mut self) {
        *self = Self::new();
    }
}

struct Queue {
    /// Addresses by how far they are from code that ran: index 0 holds the ones a
    /// caller asked for outright, taken in the order asked, since that is the order
    /// they will run in. Every other level is taken newest first, because the most
    /// recently translated code is the code the guest is running now.
    pending: Vec<VecDeque<u64>>,
    upgrades: Upgrades,
    workers: usize,
    /// Workers running an upgrade now.
    upgrading: usize,
    /// Workers running any job now.
    active: usize,
    /// A fork is waiting for the running jobs; no worker starts another.
    forking: bool,
}

/// One unit of a worker's work.
#[derive(Debug, PartialEq, Eq)]
enum Job {
    /// Lift an address, this many hops from code that ran.
    Lift(u64, usize),
    Upgrade(u64),
}

impl Queue {
    fn pop(&mut self) -> Option<Job> {
        // What a caller is about to run waits for nothing.
        if let Some(va) = self.pending.first_mut().and_then(VecDeque::pop_front) {
            return Some(Job::Lift(va, 0));
        }
        self.pop_upgrade(HOT_ENTRIES)
            .or_else(|| self.pop_ahead())
            .or_else(|| self.pop_upgrade(0))
    }

    fn pop_ahead(&mut self) -> Option<Job> {
        self.pending
            .iter_mut()
            .enumerate()
            .find_map(|(depth, level)| level.pop_back().map(|va| Job::Lift(va, depth)))
    }

    fn pop_upgrade(&mut self, entries: u64) -> Option<Job> {
        if self.upgrading >= MAX_UPGRADERS {
            return None;
        }
        let va = self.upgrades.pop(entries)?;
        self.upgrading += 1;
        Some(Job::Upgrade(va))
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    pending: Vec::new(),
    upgrades: Upgrades::new(),
    workers: 0,
    upgrading: 0,
    active: 0,
    forking: false,
});
static READY: Condvar = Condvar::new();
/// Signalled when the last running job finishes.
static IDLE: Condvar = Condvar::new();

/// The queue, held across a fork by the forking thread; see [`crate::fork`].
pub(crate) struct ForkHold(std::sync::MutexGuard<'static, Queue>);

/// Waits for every running job and keeps any other from starting, holding the
/// queue until the hold is released.
pub(crate) fn hold_for_fork() -> ForkHold {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    queue.forking = true;
    while queue.active > 0 {
        queue = IDLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
    ForkHold(queue)
}

impl ForkHold {
    /// Lets workers go on. The child has none, and starts none (see
    /// [`crate::fork`]): what is queued there is lifted when first called.
    pub(crate) fn release(mut self, in_child: bool) {
        self.0.forking = false;
        if in_child {
            self.0.pending.clear();
            self.0.upgrades.clear();
        }
        drop(self);
        if !in_child {
            READY.notify_all();
        }
    }
}

/// How many workers to run: one CPU is left to the thread realizing classes.
/// Asked once: every push checks it, and each ask is a syscall.
fn wanted() -> usize {
    #[dynamic]
    static WANTED: usize = {
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        cpus.saturating_sub(1).clamp(1, MAX_WORKERS)
    };
    *WANTED
}

/// Start workers up to [`wanted`]. Returns whether there is at least one.
fn spawn_workers(queue: &mut Queue, vm: &'static Vm) -> bool {
    if crate::fork::in_child() {
        return false;
    }
    while queue.workers < wanted() {
        let spawned = std::thread::Builder::new()
            .name("rosemary-prelift".into())
            .spawn(move || work(vm));
        match spawned {
            Ok(_) => queue.workers += 1,
            Err(_) => break,
        }
    }
    queue.workers > 0
}

/// Lift the regions at `entries` on workers, in order, ahead of everything lifted
/// only because control flow may reach it: the caller is about to call each.
pub fn expect(vm: &'static Vm, entries: impl IntoIterator<Item = u64>) {
    push(vm, entries, 0);
}

/// Lift the regions at `targets`, `depth` hops from code that ran, on workers.
pub fn ahead(vm: &'static Vm, targets: impl IntoIterator<Item = u64>, depth: usize) {
    if depth == 0 || depth > ahead_depth() {
        return;
    }
    push(vm, targets, depth);
}

/// Upgrades waiting for a worker: `(ran, only lifted ahead)`.
pub fn queued_upgrades() -> (usize, usize) {
    QUEUE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .upgrades
        .len()
}

/// Recompile the provisional translation at `va`, `code`, at the run's own level, on a
/// worker. `ran` says whether a thread has entered it, which puts it ahead of the regions
/// that were only lifted ahead.
pub fn upgrade(vm: &'static Vm, va: u64, ran: bool, code: Arc<Translation>) {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    // Without a worker the provisional code simply stays, and nothing is queued
    // that no one would take.
    if !spawn_workers(&mut queue, vm) {
        return;
    }
    queue.upgrades.waiting.push(Waiting {
        va,
        ran,
        code: Some(code),
    });
    drop(queue);
    READY.notify_one();
}

fn push(vm: &'static Vm, targets: impl IntoIterator<Item = u64>, depth: usize) {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if queue.pending.len() <= depth {
        queue.pending.resize_with(depth + 1, VecDeque::new);
    }
    let level = &mut queue.pending[depth];
    let before = level.len();
    level.extend(targets);
    let added = level.len() - before;
    if depth > 0 && level.len() > MAX_QUEUED_PER_DEPTH {
        let excess = level.len() - MAX_QUEUED_PER_DEPTH;
        level.drain(..excess);
    }
    if added == 0 {
        return;
    }
    // Not having a worker only means the lift happens at first call.
    if !spawn_workers(&mut queue, vm) {
        let level = &mut queue.pending[depth];
        let start = level.len().saturating_sub(added);
        let lost: Vec<u64> = level.drain(start..).collect();
        drop(queue);
        if depth == 0 {
            lost.into_iter().for_each(|va| vm.lift_now(va));
        }
        return;
    }
    drop(queue);
    match added {
        1 => READY.notify_one(),
        _ => READY.notify_all(),
    }
}

fn work(vm: &'static Vm) {
    loop {
        let job = {
            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if !queue.forking
                    && let Some(next) = queue.pop()
                {
                    queue.active += 1;
                    break next;
                }
                queue = READY.wait(queue).unwrap_or_else(|e| e.into_inner());
            }
        };
        let upgrade = matches!(job, Job::Upgrade(_));
        match job {
            Job::Lift(va, depth) => vm.lift_ahead(va, depth),
            Job::Upgrade(va) => vm.upgrade(va),
        }
        let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        queue.active -= 1;
        if upgrade {
            queue.upgrading -= 1;
        }
        let idle = queue.active == 0;
        drop(queue);
        if idle {
            IDLE.notify_all();
        }
        // An upgrade's slot may be the only thing another worker waits on.
        if upgrade {
            READY.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> Queue {
        Queue {
            pending: vec![VecDeque::new(), VecDeque::new(), VecDeque::new()],
            upgrades: Upgrades::new(),
            workers: 0,
            upgrading: 0,
            active: 0,
            forking: false,
        }
    }

    fn waiting(q: &mut Queue, va: u64, ran: bool) {
        q.upgrades.waiting.push(Waiting {
            va,
            ran,
            code: None,
        });
    }

    #[test]
    fn expected_calls_come_first_and_in_the_order_they_will_run() {
        let mut q = queue();
        q.pending[1].extend([0x10, 0x20]);
        q.pending[0].extend([0x1, 0x2]);
        assert_eq!(q.pop(), Some(Job::Lift(0x1, 0)));
        assert_eq!(q.pop(), Some(Job::Lift(0x2, 0)));
    }

    #[test]
    fn a_lift_ahead_nearer_code_that_ran_comes_first_and_newest_first() {
        let mut q = queue();
        q.pending[2].push_back(0x300);
        q.pending[1].extend([0x10, 0x20]);
        assert_eq!(q.pop(), Some(Job::Lift(0x20, 1)));
        assert_eq!(q.pop(), Some(Job::Lift(0x10, 1)));
        assert_eq!(q.pop(), Some(Job::Lift(0x300, 2)));
    }

    #[test]
    fn upgrades_wait_for_every_lift_and_code_that_ran_goes_first_oldest_first() {
        let mut q = queue();
        waiting(&mut q, 0xc0, false);
        waiting(&mut q, 0xa0, true);
        waiting(&mut q, 0xb0, true);
        q.pending[2].push_back(0x300);
        assert_eq!(q.pop(), Some(Job::Lift(0x300, 2)));
        assert_eq!(q.pop(), Some(Job::Upgrade(0xa0)));
        q.upgrading = 0;
        assert_eq!(q.pop(), Some(Job::Upgrade(0xb0)));
        q.upgrading = 0;
        assert_eq!(q.pop(), Some(Job::Upgrade(0xc0)));
        assert_eq!(q.pop(), None);
    }

    /// Cheap code that was entered `entries` times.
    fn entered(entries: u64) -> Arc<Translation> {
        use microlift::core::link::{BlockLinkEntry, LinkSite, LinkSiteKind};

        struct Owner;
        impl microlift::runtime::CodeOwner for Owner {}
        let cells = Box::leak(Box::new(BlockLinkEntry {
            reserved: entries,
            ..Default::default()
        }));
        let region = microlift::backend::CompiledRegion {
            entry: std::ptr::null(),
            link_target: std::ptr::null(),
            link_cells: cells,
            direct_entries: Vec::new(),
            parts: Vec::new(),
        };
        let flag = LinkSite {
            target: 0,
            kind: LinkSiteKind::Supersede,
        };
        let owner = Arc::new(Owner);
        Arc::new(Translation::from_owned(
            region,
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![flag],
            owner,
        ))
    }

    #[test]
    fn the_most_entered_code_is_upgraded_first_and_before_a_guess_if_hot() {
        let mut q = queue();
        for (va, entries) in [(0xa0, 3), (0xb0, HOT_ENTRIES), (0xc0, 7)] {
            waiting(&mut q, va, true);
            q.upgrades.waiting.last_mut().unwrap().code = Some(entered(entries));
        }
        q.pending[1].push_back(0x10);
        assert_eq!(q.pop(), Some(Job::Upgrade(0xb0)));
        assert_eq!(q.pop(), Some(Job::Lift(0x10, 1)));
        assert_eq!(q.pop(), Some(Job::Upgrade(0xc0)));
        q.upgrading = 0;
        assert_eq!(q.pop(), Some(Job::Upgrade(0xa0)));
    }

    #[test]
    fn a_lift_never_waits_for_a_free_upgrader() {
        let mut q = queue();
        [0xa0, 0xb0, 0xc0]
            .into_iter()
            .for_each(|va| waiting(&mut q, va, true));
        for _ in 0..MAX_UPGRADERS {
            assert!(matches!(q.pop(), Some(Job::Upgrade(_))));
        }
        assert_eq!(q.pop(), None, "every upgrader is busy");
        q.pending[1].push_back(0x10);
        assert_eq!(q.pop(), Some(Job::Lift(0x10, 1)));
        q.upgrading -= 1;
        assert!(matches!(q.pop(), Some(Job::Upgrade(_))));
    }
}
