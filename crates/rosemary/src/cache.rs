use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};

use machish::memory::Regions;

use microlift::arch::x86_64::context::RegisterContext;
use microlift::core::LifterConfig;
use microlift::core::exit::ExitReason;

use crate::program::Program;
use crate::vm::VmError;

/// One lifted, compiled guest region
pub use microlift::runtime::Translation;

/// Enter `translation`, resuming at `ctx.rip`, and report how it left.
///
/// A thin wrapper over [`microlift::runtime::enter`], which is where the sequence
/// itself lives: the fields an entry owes a region, the call, and the chain of
/// successors the region and its successors resolve for themselves. What this adds
/// is the accounting, which is this crate's - a linked entry is an entry that never
/// reached the run loop, and both counters have to keep counting the events they
/// always counted or a profile stops comparing against older ones.
///
/// The exits that *do* need the run loop must never be linked, and they are not.
pub fn enter(translation: &Translation, ctx: &mut RegisterContext) -> ExitReason {
    // SAFETY: `translation` was compiled by this process's own `CodeCache` for this
    // `RegisterContext` layout and this thread's table geometry, and every row
    // reachable from `ctx.link_table` names code the cache keeps mapped for the life
    // of the process - see [`Published::retained`]. That is microlift's trust model,
    // and past the address compare lifted code checks none of it.
    let entered = unsafe {
        microlift::runtime::enter_with(translation, ctx, |_exit, _ctx| {
            // Once per hop, with the exit of the region that resolved it. Both
            // counters, so that the entry *rate* and the exit *mix* keep counting
            // what they always did.
        })
    };
    // The shared cache's counter, taken from the count rather than bumped inside the
    // chain: reaching it from in there would hold the cache's lock across the
    // execution of guest code.
    //
    // Guarded on there being something to count, which is not a micro-optimisation:
    // finding the VM is a TLS read, this runs once per entry into guest code, and
    // under a pinned ABI the answer is *always* zero because a link is a branch the
    // host never sees. So the guard removes the read entirely from the default
    // configuration rather than saving an add in it.
    if entered.links > 0
        && let Some(vm) = crate::thunk::current()
    {
        vm.note_links_followed(entered.links);
    }
    entered.exit
}

/// Every address a published translation can be entered at, as an open-addressed
/// table read without taking the cache's lock.
struct EntryIndex {
    table: AtomicPtr<Table>,
    /// Addresses in the live table. Written only by a lift, which holds the cache's
    /// write lock and is therefore the only writer.
    live: AtomicUsize,
}

struct Table {
    mask: u64,
    slots: Box<[Slot]>,
}

struct Slot {
    pc: AtomicU64,
    translation: AtomicPtr<Translation>,
}

/// The most of [`EntryIndex`]'s slots that may hold an address, as a fraction.
/// Linear probing stays short well past half full.
const MAX_LOAD: (usize, usize) = (7, 10);

/// A slot nothing has been written to. No guest address is `u64::MAX`.
const EMPTY: u64 = u64::MAX;

/// Guest addresses are page- and instruction-aligned in the low bits and identical in
/// the high ones, so the index is taken from the *middle* of a multiply.
fn mix(pc: u64) -> u64 {
    pc.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 24
}

impl Table {
    fn empty(capacity: usize) -> Box<Table> {
        let capacity = capacity.next_power_of_two();
        let mut slots = Vec::with_capacity(capacity);
        slots.resize_with(capacity, || Slot {
            pc: AtomicU64::new(EMPTY),
            translation: AtomicPtr::new(std::ptr::null_mut()),
        });
        Box::new(Table {
            mask: capacity as u64 - 1,
            slots: slots.into_boxed_slice(),
        })
    }

    fn get(&self, pc: u64) -> Option<*const Translation> {
        let mut at = mix(pc) & self.mask;
        loop {
            let slot = &self.slots[at as usize];
            match slot.pc.load(Ordering::Acquire) {
                EMPTY => return None,
                seen if seen == pc => {
                    // Null once retracted; see [`EntryIndex::retract`].
                    let t = slot.translation.load(Ordering::Acquire);
                    return (!t.is_null()).then_some(t.cast_const());
                }
                _ => at = (at + 1) & self.mask,
            }
        }
    }

    /// Write `pc`, reporting whether the address was new. Writer side only.
    fn put(&self, pc: u64, translation: *const Translation) -> bool {
        let mut at = mix(pc) & self.mask;
        loop {
            let slot = &self.slots[at as usize];
            match slot.pc.load(Ordering::Relaxed) {
                EMPTY => {
                    // The pointer goes in first, so a reader that sees the address
                    // sees a translation to go with it.
                    slot.translation
                        .store(translation as *mut Translation, Ordering::Release);
                    slot.pc.store(pc, Ordering::Release);
                    return true;
                }
                // A re-lift of the same address. Either pointer answers for it.
                seen if seen == pc => {
                    slot.translation
                        .store(translation as *mut Translation, Ordering::Release);
                    return false;
                }
                _ => at = (at + 1) & self.mask,
            }
        }
    }
}

impl EntryIndex {
    fn new() -> Self {
        EntryIndex {
            table: AtomicPtr::new(Box::into_raw(Table::empty(1024))),
            live: AtomicUsize::new(0),
        }
    }

    fn table(&self) -> &'static Table {
        // SAFETY: every table this pointer has ever held was leaked by `Box::into_raw`
        // and is never freed, precisely so that a reader still probing the table a
        // grow displaced keeps reading a live allocation.
        unsafe { &*self.table.load(Ordering::Acquire) }
    }

    /// A translation that can be entered at `pc`, or `None` if this table does not
    /// know of one - which a caller must read as "ask the regions", not as "there is
    /// none": a lift racing this probe publishes after it.
    fn get(&self, pc: u64) -> Option<*const Translation> {
        self.table().get(pc)
    }

    /// Publish `translation` under every address it may be entered at.
    ///
    /// The caller holds the cache's write lock, which is what makes the stores below
    /// the only ones in flight.
    fn publish(&self, entries: &[u64], translation: *const Translation) {
        self.grow_for(entries.len());
        let table = self.table();
        let mut added = 0;
        for &pc in entries {
            added += usize::from(table.put(pc, translation));
        }
        self.live.fetch_add(added, Ordering::Relaxed);
    }

    /// Forget `pc`, which a write to guest code retired. The slot keeps its address,
    /// since an open-addressed probe cannot have holes punched in it; a null pointer
    /// reads as a miss, and a re-lift fills it again. Writer side only.
    fn retract(&self, pc: u64) {
        let table = self.table();
        let mut at = mix(pc) & table.mask;
        loop {
            let slot = &table.slots[at as usize];
            match slot.pc.load(Ordering::Relaxed) {
                EMPTY => return,
                seen if seen == pc => {
                    slot.translation
                        .store(std::ptr::null_mut(), Ordering::Release);
                    return;
                }
                _ => at = (at + 1) & table.mask,
            }
        }
    }

    /// Keep the table at most [`MAX_LOAD`] full, so a probe of a missing address
    /// reaches an empty slot after a few steps rather than running the whole array.
    fn grow_for(&self, extra: usize) {
        let table = self.table();
        let wanted = self.live.load(Ordering::Relaxed) + extra;
        if wanted * MAX_LOAD.1 <= table.slots.len() * MAX_LOAD.0 {
            return;
        }
        let bigger = Table::empty(wanted * 2);
        // Rehashed out of the old table rather than rebuilt from the regions: an
        // address is never removed from it, only nulled, so the old table is exactly
        // the set to keep.
        for slot in &table.slots {
            let pc = slot.pc.load(Ordering::Relaxed);
            if pc != EMPTY {
                bigger.put(pc, slot.translation.load(Ordering::Relaxed));
            }
        }
        // The displaced table is leaked. Capacity doubles, so everything ever leaked
        // together is no larger than the live table: a large program publishes
        // millions of addresses, and quadrupling held four times what it used.
        self.table.store(Box::into_raw(bigger), Ordering::Release);
    }
}

/// Translations, keyed by every guest address each may be entered at.
///
/// Two maps of the same thing, on purpose:
///
/// - [`microlift::runtime::CodeCache`] is the authority. It owns the translations, it
///   owns the page index an invalidation sweeps (a write to generated code; see
///   [`crate::smc`]), and - the reason this crate stopped
///   keeping its own map - it owns the **link cells**. Inserting a translation there is
///   what fills in the cells of every region that had been branching to it and the
///   cells of its own that name something already compiled, in both directions and
///   eagerly, which is the whole of what the new block linking buys.
/// - [`EntryIndex`] is a lock-free read of the same answer, for the one caller that
///   asks on a hot path.
///
/// A hit reads only the index; a miss takes the write lock and lifts. That the lock is
/// on the cold path is not an assumption - `CacheStats::miss_rate` measures it, minus
/// the hits the index answered without asking.
pub struct CodeCache {
    published: RwLock<Published>,
    /// The lock-free half of [`published`](Self::published): what a hit reads.
    index: EntryIndex,
    /// How many translations have been inserted, and what [`CodeCache::len`] last
    /// answered after that many. See `len`.
    inserts: AtomicU64,
    counted: std::sync::Mutex<(u64, usize)>,
    /// Everything microlift needs to know before it lifts anything: the registered
    /// import addresses and the read-only segment hints. Immutable, so a lift reads it
    /// without taking anything.
    config: LifterConfig,
    /// Addresses a thread is lifting right now. A second thread that misses on one
    /// waits for that lift instead of compiling the region again, which is what lets
    /// a lift started ahead of time on a worker shorten the wait of the thread that
    /// needs it.
    in_flight: Mutex<HashMap<u64, Arc<InFlight>>>,
    /// Whether lifts start at [`Tier::Provisional`]. Only once there are workers to
    /// replace them: a cache nobody upgrades would keep slow code forever.
    tiered: AtomicBool,
}

/// A [`CodeCache`]'s locks, held across a fork.
pub(crate) struct ForkHold {
    counted: std::sync::MutexGuard<'static, (u64, usize)>,
    published: std::sync::RwLockWriteGuard<'static, Published>,
    in_flight: std::sync::MutexGuard<'static, HashMap<u64, Arc<InFlight>>>,
    tiered: &'static AtomicBool,
}

impl ForkHold {
    /// In the child, a lift or an adoption another thread had started will never
    /// finish: the thread was not forked. Forgetting it lets the child do it itself.
    /// Nor will the child have workers to upgrade provisional code.
    pub(crate) fn release(mut self, in_child: bool) {
        if in_child {
            self.in_flight.clear();
            self.tiered.store(false, Ordering::Relaxed);
        }
        let ForkHold {
            counted,
            published,
            in_flight,
            tiered: _,
        } = self;
        drop((in_flight, published, counted));
    }
}

/// One lift in progress, which other threads can wait on.
#[derive(Default)]
struct InFlight {
    done: Mutex<bool>,
    finished: Condvar,
}

impl InFlight {
    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.finished.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// A claim on lifting one address, released however the lift ends.
struct Claim<'a> {
    cache: &'a CodeCache,
    pc: u64,
    lift: Arc<InFlight>,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.cache
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.pc);
        *self.lift.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.lift.finished.notify_all();
    }
}

/// How a lift of an address can proceed: by this thread, or after another's.
enum Turn<'a> {
    Lift(Claim<'a>),
    Wait(Arc<InFlight>),
}

/// Reads image code at `va`, from the program or an image the guest `dlopen`ed.
fn read_image_code<M: Regions>(program: &Program<M>, va: u64, out: &mut [u8]) -> bool {
    if program.memory.read(va, out).is_ok() {
        return true;
    }
    let Some((base, bytes)) = crate::dyld::region_containing(va) else {
        return false;
    };
    let from = (va - base) as usize;
    match bytes.get(from..from + out.len()) {
        Some(code) => {
            out.copy_from_slice(code);
            true
        }
        None => false,
    }
}

/// The half of the cache a lift mutates.
struct Published {
    cache: microlift::runtime::CodeCache,
    /// Every translation ever inserted, held so that none is ever freed.
    ///
    /// **This is what makes the raw pointers in [`EntryIndex`] sound**, and it is the
    /// same bargain the old `retired` vector struck for the same reason: an index that
    /// hands out a `*const Translation` without a lock cannot also be told when one
    /// dies. It covers two ways a translation would otherwise be dropped - a re-lift of
    /// an address two threads missed on at once, which displaces the loser from
    /// microlift's map, and an invalidation, whose retired list this crate never
    /// [`reclaim`](microlift::runtime::CodeCache::reclaim)s because it has no
    /// cross-thread safepoint to reclaim at.
    ///
    /// So nothing is unmapped for the life of the process. That was already true before
    /// the switch; what is new is that it is now the *only* thing keeping it true.
    retained: Vec<Arc<Translation>>,
    /// Addresses whose published translation is [`Tier::Provisional`], waiting for
    /// [`CodeCache::upgrade`].
    provisional: HashSet<u64>,
}

/// What a lift learned about the code around the region it translated.
#[derive(Default)]
pub struct Fresh {
    /// Where calls the region ends at would return to; see
    /// [`Region::returns`](crate::region::Region::returns).
    pub returns: Vec<u64>,
}

/// How hard the JIT works on a region. See [`crate::jit::tiered`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tier {
    /// Cheap to compile, slow to run: a region's first translation, until a worker
    /// replaces it.
    Provisional,
    /// The level this run asked for.
    Final,
}

impl Tier {
    /// Whether code at this tier exits once its replacement is published, so a thread
    /// that never returns to the run loop still reaches the replacement.
    pub fn supersedable(self) -> bool {
        self == Tier::Provisional
    }
}

/// How many times a lift of generated code is retried when its bytes change before
/// it can be published. Past it the translation is published anyway and its pages
/// queued, so it runs at most until the next drain retires it: a write racing an
/// execution on another thread may be seen either side of it.
const STALE_RETRIES: usize = 4;

// SAFETY: the one thing keeping a cache off a second thread is the raw pointer
// inside `LifterConfig`'s `DynamicSymbol`s - the *host address* a fast import
// resolved to. It is a function address, cloned into each lift and never
// dereferenced on this side; the code that eventually calls it is compiled arm64
// doing what any thread may do with a function pointer. The translations beside
// it carry their own claim, as `microlift::runtime::Translation` states. `Sync` on
// top of `Send` because the lock is inside the cache: threads share one by reference.
unsafe impl Send for CodeCache {}
unsafe impl Sync for CodeCache {}

impl CodeCache {
    /// A cache that lifts with `config`.
    pub fn new(config: LifterConfig) -> Self {
        CodeCache {
            published: RwLock::new(Published {
                cache: microlift::runtime::CodeCache::new(),
                retained: Vec::new(),
                provisional: HashSet::new(),
            }),
            index: EntryIndex::new(),
            inserts: AtomicU64::new(0),
            counted: std::sync::Mutex::new((0, 0)),
            config,
            in_flight: Mutex::default(),
            tiered: AtomicBool::new(false),
        }
    }

    /// How many distinct regions have been translated.
    ///
    /// Microlift's count and not `retained.len()`: that one counts inserts, and two
    /// threads that missed on the same address both compiled it - see
    /// [`Published::retained`]. A caller watching this number grow wants regions, not
    /// races.
    pub fn len(&self) -> usize {
        let inserts = self.inserts.load(Ordering::Acquire);
        let mut counted = self.counted.lock().unwrap_or_else(|e| e.into_inner());
        if counted.0 == inserts && inserts != 0 {
            return counted.1;
        }
        let n = self.read().cache.len();
        *counted = (inserts, n);
        n
    }

    pub fn is_empty(&self) -> bool {
        self.read().cache.is_empty()
    }

    /// What the shared cache has been asked to do, and how much of it block linking
    /// spared it. See [`microlift::runtime::CacheStats`].
    pub fn stats(&self) -> microlift::runtime::CacheStats {
        self.read().cache.stats()
    }

    /// Record `n` successors reached without a host lookup.
    pub fn note_links_followed(&self, n: usize) {
        self.read().cache.note_links_followed(n);
    }

    /// `(installed, pending)` link cells.
    ///
    /// The second number is what separates the two ways a run can report no cells
    /// installed: a lift that emitted none, and cells waiting for a target nothing has
    /// translated yet. Only the first would mean the mechanism is off.
    pub fn cell_counts(&self) -> (usize, usize) {
        self.read().cache.cell_counts()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Published> {
        self.published.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Published> {
        self.published.write().unwrap_or_else(|e| e.into_inner())
    }

    /// The translation that can execute `pc`, lifting one if necessary.
    pub fn get_or_lift<M: Regions>(
        &self,
        program: &Program<M>,
        pc: u64,
    ) -> Result<Arc<Translation>, VmError> {
        self.get_or_lift_fresh(program, pc)
            .map(|(translation, _)| translation)
    }

    /// [`get_or_lift`](Self::get_or_lift), and what the lift found when this call is
    /// the one that lifted it.
    pub fn get_or_lift_fresh<M: Regions>(
        &self,
        program: &Program<M>,
        pc: u64,
    ) -> Result<(Arc<Translation>, Option<Fresh>), VmError> {
        if let Some(hit) = self.lookup(pc) {
            return Ok((hit, None));
        }
        loop {
            match self.turn(pc) {
                Turn::Lift(claim) => {
                    return self
                        .lift_claimed(program, &claim)
                        .map(|(translation, fresh)| (translation, Some(fresh)));
                }
                Turn::Wait(lift) => {
                    lift.wait();
                    if let Some(hit) = self.lookup(pc) {
                        return Ok((hit, None));
                    }
                    // The other lift failed. Lifting again reports the failure here.
                }
            }
        }
    }

    /// Lift `pc` ahead of its first use, unless it is translated or being translated
    /// already. Returns the translation only when this call made it.
    pub fn lift_ahead<M: Regions>(
        &self,
        program: &Program<M>,
        pc: u64,
    ) -> Option<(Arc<Translation>, Fresh)> {
        if self.lookup(pc).is_some() {
            return None;
        }
        match self.turn(pc) {
            Turn::Lift(claim) => self.lift_claimed(program, &claim).ok(),
            Turn::Wait(_) => None,
        }
    }

    /// Whether `pc` is translated, without taking a lock.
    pub fn is_translated(&self, pc: u64) -> bool {
        self.index.get(pc).is_some()
    }

    /// Whether `pc` is translated, or a thread is translating it.
    pub fn has_or_lifting(&self, pc: u64) -> bool {
        self.index.get(pc).is_some()
            || self
                .in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&pc)
    }

    /// Claim the lift of `pc`, or the lift another thread claimed first.
    fn turn(&self, pc: u64) -> Turn<'_> {
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lift) = in_flight.get(&pc) {
            return Turn::Wait(Arc::clone(lift));
        }
        let lift = Arc::new(InFlight::default());
        in_flight.insert(pc, Arc::clone(&lift));
        Turn::Lift(Claim {
            cache: self,
            pc,
            lift,
        })
    }

    fn lift_claimed<M: Regions>(
        &self,
        program: &Program<M>,
        claim: &Claim<'_>,
    ) -> Result<(Arc<Translation>, Fresh), VmError> {
        // A lift that finished between the miss and the claim.
        if let Some(hit) = self.lookup(claim.pc) {
            return Ok((hit, Fresh::default()));
        }
        let tier = match self.tiered.load(Ordering::Relaxed) {
            true => Tier::Provisional,
            false => Tier::Final,
        };
        let mut attempt = 0;
        loop {
            match self.lift_and_publish(program, claim.pc, attempt >= STALE_RETRIES, tier)? {
                Some(lifted) => return Ok(lifted),
                None => match self.lookup(claim.pc) {
                    Some(hit) => return Ok((hit, Fresh::default())),
                    None => attempt += 1,
                },
            }
        }
    }

    /// Start lifting at [`Tier::Provisional`], now that something will call
    /// [`upgrade`](Self::upgrade). Off unless [`crate::jit::tiered`].
    pub fn start_tiering(&self) {
        self.tiered.store(crate::jit::tiered(), Ordering::Relaxed);
    }

    /// How many published translations are still [`Tier::Provisional`].
    pub fn provisional_count(&self) -> usize {
        self.read().provisional.len()
    }

    /// Whether the translation at `pc` is still [`Tier::Provisional`].
    pub fn is_provisional(&self, pc: u64) -> bool {
        self.read().provisional.contains(&pc)
    }

    /// Replace the [`Tier::Provisional`] translation lifted for `pc` with a
    /// [`Tier::Final`] one. Nothing happens if `pc` has none, or loses it while this
    /// compiles.
    ///
    /// The replacement takes over every link cell that named the old translation, and
    /// each thread drops the rows it published for it the next time it looks one up, as
    /// it would for code a write retired. A thread that never looks one up, linking from
    /// region to region, leaves the old code at its next entry to it: the old code is
    /// [superseded](microlift::runtime::Translation::supersede). It stays mapped, so a
    /// thread still inside it finishes there.
    ///
    /// An upgrade lifted from bytes the guest has rewritten since is dropped, never
    /// published: the guest may already have run the new bytes, and nothing waits
    /// for an upgrade.
    pub fn upgrade<M: Regions>(&self, program: &Program<M>, pc: u64) {
        if !self.is_provisional(pc) {
            return;
        }
        let _ = self.lift_and_publish(program, pc, false, Tier::Final);
    }

    /// Every lock this cache takes, held by the thread about to fork, in the order the
    /// rest of the cache takes them; see [`crate::fork`].
    pub(crate) fn hold_for_fork(&'static self) -> ForkHold {
        ForkHold {
            counted: self.counted.lock().unwrap_or_else(|e| e.into_inner()),
            published: self.write(),
            in_flight: self.in_flight.lock().unwrap_or_else(|e| e.into_inner()),
            tiered: &self.tiered,
        }
    }

    /// The lifter config every region of this cache is lifted under.
    pub(crate) fn config(&self) -> &LifterConfig {
        &self.config
    }

    fn lift_and_publish<M: Regions>(
        &self,
        _program: &Program<M>,
        pc: u64,
        _last: bool,
        _tier: Tier,
    ) -> Result<Option<(Arc<Translation>, Fresh)>, VmError> {
        Err(VmError::NoCode { pc, from: None })
    }

    /// Retire every translation, when something they all took for granted changed.
    /// The calling thread must [break its links](crate::thread::break_links).
    pub(crate) fn retire_all(&self) {
        let mut published = self.write();
        let retired = published.cache.invalidate_range(0, u64::MAX);
        for &pc in &retired {
            self.index.retract(pc);
        }
        published.provisional.clear();
        let _ = retired;
    }

    /// An existing translation covering `pc`, if there is one.
    ///
    /// Public because the run loop asks it before it asks whether `pc` is an
    /// import: a translation existing at an address is proof the address is guest
    /// code, and the import lookups are the more expensive question. See
    /// `Vm::run_loop`.
    pub(crate) fn lookup(&self, pc: u64) -> Option<Arc<Translation>> {
        if let Some(hit) = self.index.get(pc) {
            // SAFETY: the pointer was taken from an `Arc` this cache put in
            // `retained`, which never gives one up. So the strong count is at least
            // one for as long as `&self` is borrowed, which is what makes an
            // increment off a bare pointer legal here and nowhere else.
            return Some(unsafe {
                Arc::increment_strong_count(hit);
                Arc::from_raw(hit)
            });
        }
        // The one race the index cannot cover: a probe that overtook another thread's
        // publish. Counted by microlift as a host dispatch, which it is - the index
        // hits above are the ones that never became one.
        self.read().cache.lookup(pc)
    }
}

/// Retire `replaced` and every address of `unreachable`, which no lookup finds any more,
/// then make `unreachable` send any thread still linking into it back to the run loop,
/// which catches up and enters what replaced it.
///
/// Called once the index answers with the replacement, so the run loop cannot find
/// the old code again and exit from it forever.
fn supersede(replaced: &[u64], unreachable: &[Arc<Translation>]) {
    let mut retired: Vec<u64> = unreachable
        .iter()
        .flat_map(|old| old.resume_points.iter().copied())
        .chain(replaced.iter().copied())
        .collect();
    retired.sort_unstable();
    retired.dedup();
    for old in unreachable {
        old.supersede();
    }
}

/// Lift and compile `region`'s `bytes` into native code.
fn compile_region(
    config: &microlift::core::LifterConfig,
    bytes: &[u8],
    region: &crate::region::Region,
    declared: &[u64],
    tier: Tier,
    generated: bool,
) -> microlift::Result<Compiled> {
    // Cheap: the two fields with a program's worth of data in them are behind
    // `Arc`s, so this copies pointers. It did not always, and that clone was 7%
    // of a process's wall clock.
    let mut config = config.clone();
    // Declared per region rather than once, because the answer is per region.
    config.resume_points = declared.to_vec();
    // Which of these bytes are code.
    config.block_ranges = region.blocks.clone();
    // A JIT repoints its calls by storing new 64-bit immediates; read them as data
    // so that does not retire the region.
    config.live_immediates = generated;
    config.supersedable = tier.supersedable();

    let lifted = crate::jit::lift_region(bytes, region.range.start, config)?;
    let compiled = {
        // Compiling runs on a guest thread, whose `errno` is the guest's.
        let _errno = crate::thread::Errno::now();
        crate::jit::region_compiler(tier)?.compile(lifted)?
    };
    Ok(Compiled {
        region: compiled.region,
        map: compiled.map,
        guest_bytes: crate::lldb::enabled()
            .then(|| bytes.to_vec())
            .unwrap_or_default(),
        resume_points: compiled.resume_points,
        covered: compiled.covered,
        data_dependencies: compiled.data_dependencies,
        link_sites: compiled.link_sites,
    })
}

/// One region through the lifter and the compiler, with everything about it that
/// only the lift knows.
struct Compiled {
    /// The two entry points and this region's link-cell array.
    region: microlift::backend::CompiledRegion,
    /// Host offset -> guest instruction, so a fault inside this code can name
    /// the instruction rather than the region. See [`crate::fault`].
    map: microlift::core::srcloc::GuestCodeMap,
    /// Guest bytes retained only so the opt-in LLDB listing can show x86-64.
    guest_bytes: Vec<u8>,
    /// Where the compiled code may be entered, ascending - and so the exact set of
    /// addresses it may be published in a link table under.
    resume_points: Vec<u64>,
    /// The guest bytes this region was derived from: the invalidation key.
    covered: Vec<std::ops::Range<u64>>,
    /// Guest bytes outside `covered` that the lift read and baked in - a jump
    /// table, chiefly.
    data_dependencies: Vec<std::ops::Range<u64>>,
    /// The lift-time-known destinations this region has a cell for, in cell order.
    link_sites: Vec<microlift::core::link::LinkSite>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table never dereferences what it stores, so a test may store anything.
    fn marker(n: u64) -> *const Translation {
        n as usize as *const Translation
    }

    #[test]
    fn probes_find_every_published_address() {
        let index = EntryIndex::new();
        // Page-aligned and closely spaced, the two shapes real entry points take.
        let addresses: Vec<u64> = (0..4096u64)
            .map(|n| 0x1_0000_0000 + n * 0x1000)
            .chain((0..4096u64).map(|n| 0x2_0000_0000 + n * 16))
            .collect();
        for (n, &pc) in addresses.iter().enumerate() {
            index.publish(&[pc], marker(n as u64 + 1));
        }
        for (n, &pc) in addresses.iter().enumerate() {
            assert_eq!(index.get(pc), Some(marker(n as u64 + 1)), "{pc:#x}");
        }
        assert_eq!(index.get(0x3_0000_0000), None);
        assert_eq!(index.get(0x1_0000_0000 + 8), None);
    }

    #[test]
    fn a_relift_replaces_the_address_rather_than_filling_a_second_slot() {
        let index = EntryIndex::new();
        index.publish(&[0x1000, 0x2000], marker(1));
        index.publish(&[0x1000], marker(2));
        assert_eq!(index.get(0x1000), Some(marker(2)));
        assert_eq!(index.get(0x2000), Some(marker(1)));
        assert_eq!(index.live.load(Ordering::Relaxed), 2);
    }
}
