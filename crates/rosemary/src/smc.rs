//! Self-modifying code in the guest's own arenas: noticing a write to bytes a
//! translation was made from.
//!
//! A JIT patches code it already emitted - Mono rewrites a `call rel32` from its
//! magic trampoline to the method once that method is compiled - and a translation
//! of the old bytes keeps doing what they said. So every host page a published
//! arena translation was lifted from is write-protected (guest code bytes are never
//! executed natively, so `PROT_READ` is all the host needs), and a write to one is
//! a fault:
//!
//! 1. [`on_fault`], in the signal handler, makes the page writable again, queues
//!    it, and returns so the write retries. No locks and no allocation: the write
//!    may be lifted code or a host shim such as `memcpy`.
//! 2. [`crate::cache::CodeCache::drain_writes`], at dispatch, re-protects each
//!    queued page and compares it against the bytes every translation on it was
//!    lifted from. Only a translation whose bytes really changed is retired, so a
//!    JIT emitting a new method beside old ones costs one fault, not a relift.
//! 3. The addresses retired go into a log every thread replays into its own
//!    window and link table before its next lookup. See [`retracted_since`].
//!
//! The guest may also unmap an arena - Wine unmaps a PE image it unloads - while
//! a compiler thread copies from it. Every copy goes through [`reading`], which
//! an unmap or a protection change without `PROT_READ` waits for in [`revoke`]
//! before it happens, and refuses from then on.
//!
//! Only arenas recorded by [`crate::shims::vmmap`] take part. Image code is not
//! memory the guest writes. A write the kernel makes on the guest's behalf (a
//! `read(2)` into an arena) returns `EFAULT` rather than faulting, so
//! [`crate::shims::fill`] keeps those off the pages [`refuses_kernel`] names.
//!
//! FIXME (ACCURACY): only the executable view's pages are guarded. A write
//! through another mapping of the same shared pages - a W^X JIT's writable
//! `mach_vm_map` of the memory entry it executes from, or a second `mmap` of
//! one descriptor - is not seen, and a translation of the old bytes stays.

use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

/// Guest wants the page writable: its last `mmap`/`mprotect` asked for it.
const WRITABLE: u32 = 1;
/// The host protection is `PROT_READ` because a translation was lifted from it.
const GUARDED: u32 = 2;
/// On the pending list, waiting for a drain.
const QUEUED: u32 = 4;
/// Not readable on the host: unmapped, or mapped or protected without
/// `PROT_READ`. A copy of it is refused rather than faulted on.
const REVOKED: u32 = 8;
/// A translation was once lifted from it, so it may be guarded at any moment.
const HELD_CODE: u32 = 16;

/// Host pages tracked. 16 bytes each, allocated zeroed on first use and touched
/// only where pages hash, so the untouched majority costs no memory.
const CAPACITY: usize = 1 << 20;

/// How far a probe goes before the table is treated as full for that page.
const MAX_PROBE: usize = 256;

struct Page {
    /// Page number plus one; zero is an empty slot.
    key: AtomicU64,
    state: AtomicU32,
    /// The next entry on the pending list, as an index plus one.
    next: AtomicU32,
}

static TABLE: AtomicPtr<Page> = AtomicPtr::new(std::ptr::null_mut());

/// Log2 of the host page size, set with the table.
static PAGE_SHIFT: AtomicU32 = AtomicU32::new(0);

/// Head of the pending list, as an index plus one, in the low half; drains that
/// took pages and have not yet retired what was lifted from them in the high
/// half, so [`dirty`] stays true until they have. Pushed with a CAS from the
/// handler, the list taken whole by a drain - which is what keeps it free of
/// ABA: nothing ever pops a single node.
static PENDING: AtomicU64 = AtomicU64::new(0);

const HEAD: u64 = u32::MAX as u64;
const ONE_DRAIN: u64 = HEAD + 1;

/// The lowest and highest page ever tracked, so an unmap far from any arena
/// costs two loads.
static LOWEST: AtomicU64 = AtomicU64::new(u64::MAX);
static HIGHEST: AtomicU64 = AtomicU64::new(0);

fn table() -> Option<&'static [Page]> {
    let p = TABLE.load(Ordering::Acquire);
    // SAFETY: published once, by `init`, from a leaked zeroed allocation of
    // `CAPACITY` pages; an all-zero `Page` is a valid empty one.
    (!p.is_null()).then(|| unsafe { std::slice::from_raw_parts(p, CAPACITY) })
}

fn init() -> &'static [Page] {
    if let Some(t) = table() {
        return t;
    }
    let size = starnix::system::page_size();
    PAGE_SHIFT.store(size.trailing_zeros(), Ordering::Relaxed);
    let layout = std::alloc::Layout::array::<Page>(CAPACITY).expect("page table layout");
    // SAFETY: a non-zero layout; zeroed memory is a table of empty slots.
    let fresh = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<Page>();
    assert!(!fresh.is_null(), "out of memory for the arena page table");
    if TABLE
        .compare_exchange(
            std::ptr::null_mut(),
            fresh,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        // SAFETY: the losing allocation was never published.
        unsafe { std::alloc::dealloc(fresh.cast(), layout) };
    }
    table().expect("just published")
}

/// The host page size in bytes, once anything has been tracked.
pub fn page_size() -> u64 {
    match PAGE_SHIFT.load(Ordering::Relaxed) {
        0 => 0,
        shift => 1 << shift,
    }
}

fn hash(page: u64) -> usize {
    (page.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 24) as usize & (CAPACITY - 1)
}

/// The slot for `page`, if it is tracked. Async-signal-safe.
fn find(table: &'static [Page], page: u64) -> Option<(usize, &'static Page)> {
    let key = page + 1;
    let mut at = hash(page);
    for _ in 0..MAX_PROBE {
        let slot = &table[at];
        match slot.key.load(Ordering::Acquire) {
            0 => return None,
            k if k == key => return Some((at, slot)),
            _ => at = (at + 1) & (CAPACITY - 1),
        }
    }
    None
}

/// The slot for `page`, claiming one if it is new. Never from a signal handler.
fn claim(table: &'static [Page], page: u64) -> Option<&'static Page> {
    let key = page + 1;
    let mut at = hash(page);
    for _ in 0..MAX_PROBE {
        let slot = &table[at];
        match slot
            .key
            .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                LOWEST.fetch_min(page, Ordering::SeqCst);
                HIGHEST.fetch_max(page, Ordering::SeqCst);
                return Some(slot);
            }
            Err(k) if k == key => return Some(slot),
            Err(_) => at = (at + 1) & (CAPACITY - 1),
        }
    }
    None
}

fn pages_of(start: u64, end: u64) -> std::ops::RangeInclusive<u64> {
    let shift = PAGE_SHIFT.load(Ordering::Relaxed);
    (start >> shift)..=(end.saturating_sub(1) >> shift)
}

/// Record that the guest just set `[base, base + len)` of an arena to `prot`.
///
/// Whatever guard this runtime held there is gone - the guest's own `mprotect`
/// or `mmap` replaced the host protection - so each page is queued for a drain to
/// re-guard and recheck.
pub fn track(base: u64, len: u64, prot: i32) {
    if len == 0 {
        return;
    }
    let table = init();
    let host = crate::shims::vmmap::host_prot(prot);
    for page in pages_of(base, base.saturating_add(len)) {
        if let Some(slot) = claim(table, page) {
            set_protection(table, slot, host);
        }
    }
}

/// `darwin::vmmap`'s hook for a mapping or protection change that left
/// `[address, address + len)` readable as host `prot`: the tracked pages of it
/// are recorded as the guest now has them. Async-signal-safe.
pub fn restore(address: u64, len: u64, prot: i32) {
    let Some(table) = table() else {
        return;
    };
    for page in tracked_pages(address, len) {
        if let Some((_, slot)) = find(table, page) {
            set_protection(table, slot, prot);
        }
    }
}

/// `slot`'s page now has host protection `prot`, which replaced any guard.
fn set_protection(table: &'static [Page], slot: &'static Page, prot: i32) {
    let mut bits = 0;
    if prot & libc::PROT_WRITE != 0 {
        bits |= WRITABLE;
    }
    if prot & libc::PROT_READ == 0 {
        bits |= REVOKED;
    }
    let state = slot
        .state
        .try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
            Some((state & (QUEUED | HELD_CODE)) | bits)
        });
    if state.is_ok_and(|state| state & GUARDED != 0) {
        queue(table, slot);
    }
}

/// The pages of `[address, address + len)` that could be tracked.
fn tracked_pages(address: u64, len: u64) -> std::ops::RangeInclusive<u64> {
    let pages = pages_of(address, address.saturating_add(len));
    let lowest = LOWEST.load(Ordering::SeqCst);
    let highest = HIGHEST.load(Ordering::SeqCst);
    (*pages.start()).max(lowest)..=(*pages.end()).min(highest)
}

/// Put `slot` on the pending list unless it is already there. Async-signal-safe.
fn queue(table: &'static [Page], slot: &'static Page) {
    if slot.state.fetch_or(QUEUED, Ordering::AcqRel) & QUEUED != 0 {
        return;
    }
    // SAFETY: `slot` is an element of `table`.
    let index = unsafe { (slot as *const Page).offset_from(table.as_ptr()) } as u64 + 1;
    let mut seen = PENDING.load(Ordering::Acquire);
    loop {
        slot.next.store((seen & HEAD) as u32, Ordering::Relaxed);
        let pushed = (seen & !HEAD) | index;
        match PENDING.compare_exchange_weak(seen, pushed, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(now) => seen = now,
        }
    }
}

/// Queue the tracked pages of `ranges` for a drain to recheck, as if written.
pub fn requeue(ranges: &[std::ops::Range<u64>]) {
    let Some(table) = table() else {
        return;
    };
    for r in ranges.iter().filter(|r| r.start < r.end) {
        for page in pages_of(r.start, r.end) {
            if let Some((_, slot)) = find(table, page) {
                queue(table, slot);
            }
        }
    }
}

/// Make the page table now, so nothing that may run in a signal handler -
/// [`before_write`] - is first to allocate it.
pub fn warm() {
    init();
}

/// `darwin::mach::local`'s write barrier: a write about to be made to
/// `[address, address + len)` on another task's behalf, through the kernel,
/// which a guarded page would refuse with `EFAULT` rather than fault on. Each
/// guarded page is unguarded and queued for a drain, as a faulting store
/// would have it. Async-signal-safe.
pub fn before_write(address: u64, len: u64) {
    let Some(table) = table() else {
        return;
    };
    for page in pages_of(address, address.saturating_add(len)) {
        if find(table, page).is_some() {
            on_fault(page << PAGE_SHIFT.load(Ordering::Relaxed));
        }
    }
}

/// Whether any page is waiting for a drain, or a drain has yet to retire what
/// it took. One load, for the run loop: a thread that sees neither has already
/// seen everything retired, and may trust its own tables after catching up.
#[inline(always)]
pub fn dirty() -> bool {
    PENDING.load(Ordering::Acquire) != 0
}

/// A fault at `addr`: whether it was a store to a guarded arena page, now
/// writable again, or a copy [`revoke`] interrupted, now readable again - either
/// way, the access can retry.
///
/// Async-signal-safe: atomics and one `mprotect` or `mmap`.
pub fn on_fault(addr: u64) -> bool {
    let Some(table) = table() else {
        return false;
    };
    let shift = PAGE_SHIFT.load(Ordering::Relaxed);
    let Some((_, slot)) = find(table, addr >> shift) else {
        return false;
    };
    let page = (addr >> shift) << shift;
    if slot.state.load(Ordering::Acquire) & REVOKED != 0 {
        let _errno = darwin::errno::Held::now();
        return finish_interrupted_copy(addr, page, shift);
    }
    if slot.state.load(Ordering::Acquire) & WRITABLE == 0 {
        // The guest itself made it read-only. Its fault, not ours.
        return false;
    }
    let _errno = darwin::errno::Held::now();
    slot.state.fetch_and(!GUARDED, Ordering::AcqRel);
    // SAFETY: a page of an arena the guest mapped and wants writable.
    let rc = unsafe {
        libc::mprotect(
            page as usize as *mut libc::c_void,
            1 << shift,
            libc::PROT_READ | libc::PROT_WRITE,
        )
    };
    if rc != 0 {
        // Unmapped underneath the record: a real fault.
        return false;
    }
    // After the unprotect, so a drain that takes the page off the list has
    // already seen it writable and its re-guard wins.
    queue(table, slot);
    true
}

/// Write-protect every page of `ranges` the guest has writable, so the next
/// store to one reaches [`on_fault`]. Called with the cache's write lock held,
/// before the snapshot it guards is compared and published.
pub fn guard(ranges: &[std::ops::Range<u64>]) {
    let Some(table) = table() else {
        return;
    };
    let shift = PAGE_SHIFT.load(Ordering::Relaxed);
    for r in ranges.iter().filter(|r| r.start < r.end) {
        for page in pages_of(r.start, r.end) {
            if let Some((_, slot)) = find(table, page) {
                protect(slot, page << shift, shift);
            }
        }
    }
    // The comparison that follows must read memory after the protection is in
    // place, or a store between the two would be seen by neither.
    fence(Ordering::SeqCst);
}

fn protect(slot: &Page, at: u64, shift: u32) {
    slot.state.fetch_or(HELD_CODE, Ordering::AcqRel);
    if slot.state.load(Ordering::Acquire) & WRITABLE == 0 {
        return;
    }
    slot.state.fetch_or(GUARDED, Ordering::AcqRel);
    // SAFETY: an arena page; dropping write permission is always allowed and is
    // undone by `on_fault` on the first store.
    unsafe {
        libc::mprotect(
            at as usize as *mut libc::c_void,
            1 << shift,
            libc::PROT_READ,
        )
    };
}

/// A page taken off the pending list by [`take_pending`].
pub struct Pending(&'static Page);

impl Pending {
    /// Where the page starts.
    pub fn start(&self) -> u64 {
        (self.0.key.load(Ordering::Relaxed) - 1) << PAGE_SHIFT.load(Ordering::Relaxed)
    }

    /// Write-protect the page again, before what is on it is compared: a store
    /// before the protection is seen by the comparison, one after it faults and
    /// queues the page again.
    pub fn guard(&self) {
        let shift = PAGE_SHIFT.load(Ordering::Relaxed);
        protect(self.0, self.start(), shift);
        fence(Ordering::SeqCst);
    }
}

/// The pages one drain took off the list. [`dirty`] answers true until it is
/// dropped, which must be after what was lifted from them is [retired](retire).
pub struct Drain(Vec<Pending>);

impl Drain {
    pub fn pages(&self) -> &[Pending] {
        &self.0
    }
}

impl Drop for Drain {
    fn drop(&mut self) {
        PENDING.fetch_sub(ONE_DRAIN, Ordering::Release);
    }
}

/// Every queued page, off the list. Called with the cache's write lock held.
///
/// A page is left as it is - writable - unless the caller guards it, so a page
/// no translation lives on any more is not faulted on again as a JIT fills it.
pub fn take_pending() -> Drain {
    let taken = PENDING.update(Ordering::AcqRel, Ordering::Acquire, |word| {
        (word & !HEAD) + ONE_DRAIN
    });
    let mut out = Vec::new();
    let Some(table) = table() else {
        return Drain(out);
    };
    let mut at = (taken & HEAD) as u32;
    while at != 0 {
        let slot = &table[at as usize - 1];
        // Read before the flag is cleared: once it is, a handler may push the
        // page again and overwrite the link.
        at = slot.next.load(Ordering::Relaxed);
        slot.state.fetch_and(!QUEUED, Ordering::AcqRel);
        out.push(Pending(slot));
    }
    Drain(out)
}

/// Every address retired so far, in order. Threads replay it from their own
/// cursor; see [`retracted_since`].
static LOG: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static LOGGED: AtomicUsize = AtomicUsize::new(0);

/// Append retired addresses to the log every thread replays.
pub fn retire(addresses: &[u64]) {
    if addresses.is_empty() {
        return;
    }
    let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    log.extend_from_slice(addresses);
    LOGGED.store(log.len(), Ordering::Release);
}

/// How long the log is. A new thread starts here: it has nothing to retract.
pub fn logged() -> usize {
    LOGGED.load(Ordering::Acquire)
}

/// The addresses retired since `cursor`, and the cursor to resume from - or
/// `None` without taking the lock when nothing was.
#[inline(always)]
pub fn retracted_since(cursor: usize) -> Option<(Vec<u64>, usize)> {
    if LOGGED.load(Ordering::Acquire) == cursor {
        return None;
    }
    let log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    Some((log[cursor.min(log.len())..].to_vec(), log.len()))
}

/// Whether [`retracted_since`] has anything for `cursor`.
#[inline(always)]
pub fn retracted_any(cursor: usize) -> bool {
    LOGGED.load(Ordering::Acquire) != cursor
}

/// The bytes one translation was lifted from, kept to tell a write that changed
/// them from one that landed beside them.
pub struct Snapshot {
    /// The address the translation was published under first; it is live while
    /// the cache still maps this address to it.
    pub entry: u64,
    pub ranges: Vec<(u64, Box<[u8]>)>,
}

impl Snapshot {
    /// The runs of bytes that no longer match, as `(start, len)`.
    pub fn changed(&self) -> Vec<(u64, u64)> {
        changed(&self.ranges)
    }

    /// The host pages this snapshot covers.
    pub fn pages(&self) -> impl Iterator<Item = u64> + '_ {
        let shift = PAGE_SHIFT.load(Ordering::Relaxed);
        self.ranges.iter().flat_map(move |(start, bytes)| {
            pages_of(*start, start + bytes.len() as u64).map(move |p| p << shift)
        })
    }

    pub fn spans(&self) -> Vec<std::ops::Range<u64>> {
        self.ranges
            .iter()
            .map(|(s, b)| *s..s + b.len() as u64)
            .collect()
    }
}

/// The runs of `ranges` whose live bytes differ from the copies, as `(start, len)`.
/// A range no longer readable has changed as a whole.
fn changed(ranges: &[(u64, Box<[u8]>)]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for (start, bytes) in ranges {
        let len = bytes.len() as u64;
        let compared = reading(*start, len, |live| {
            let mut run: Option<usize> = None;
            for i in 0..=bytes.len() {
                // SAFETY: `reading` keeps `live..live + len` mapped and readable.
                // Volatile because another thread may be storing to it.
                let differs = i < bytes.len() && unsafe { live.add(i).read_volatile() } != bytes[i];
                match (differs, run) {
                    (true, None) => run = Some(i),
                    (false, Some(from)) => {
                        out.push((start + from as u64, (i - from) as u64));
                        run = None;
                    }
                    _ => {}
                }
            }
        });
        if compared.is_none() {
            out.push((*start, len));
        }
    }
    out
}

/// Whether `[start, start + len)` lies in tracked arena memory at all.
pub fn tracked(start: u64, len: u64) -> bool {
    let Some(table) = table() else {
        return false;
    };
    pages_of(start, start.saturating_add(len)).all(|p| find(table, p).is_some())
}

/// Whether the guest may write all of `[start, start + len)`, and a guard may still
/// refuse the kernel a write there on its behalf.
pub fn refuses_kernel(start: u64, len: u64) -> bool {
    let Some(table) = table() else {
        return false;
    };
    if len == 0 || tracked_pages(start, len).is_empty() {
        return false;
    }
    let mut held_code = false;
    for page in pages_of(start, start.saturating_add(len)) {
        let Some((_, slot)) = find(table, page) else {
            return false;
        };
        let state = slot.state.load(Ordering::Acquire);
        if state & WRITABLE == 0 {
            return false;
        }
        held_code |= state & HELD_CODE != 0;
    }
    held_code
}

/// A copy out of arena memory in progress: the thread making it, or zero, and
/// what it reads. [`revoke`] waits for every copy but its own thread's.
struct Reader {
    thread: AtomicU64,
    start: AtomicU64,
    end: AtomicU64,
}

/// More than the threads that ever copy at once; a copy waits for a free one.
static READERS: [Reader; 64] = [const {
    Reader {
        thread: AtomicU64::new(0),
        start: AtomicU64::new(0),
        end: AtomicU64::new(0),
    }
}; 64];

fn this_thread() -> u64 {
    // SAFETY: no preconditions, and async-signal-safe on every host here.
    unsafe { libc::pthread_self() as usize as u64 }
}

/// Run `f` on `[start, start + len)` of arena memory, which stays mapped and
/// readable until it returns - or `None`, without running it, when some of it
/// is not readable, or not tracked and so not known to be.
///
/// A guest's unmap or protection change waits in [`revoke`] for `f` to finish,
/// so keep it to a copy or a comparison.
pub fn reading<R>(start: u64, len: u64, f: impl FnOnce(*const u8) -> R) -> Option<R> {
    let end = start.checked_add(len)?;
    let table = table()?;
    let me = this_thread();
    let reader = loop {
        let free = READERS.iter().find(|r| {
            r.thread
                .compare_exchange(0, me, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
        });
        match free {
            Some(reader) => break reader,
            None => std::hint::spin_loop(),
        }
    };
    reader.start.store(start, Ordering::SeqCst);
    reader.end.store(end, Ordering::SeqCst);
    // After the claim: a `revoke` that has not seen it has already marked its
    // pages, and that is seen here.
    let readable = len == 0
        || pages_of(start, end).all(|page| {
            find(table, page)
                .is_some_and(|(_, slot)| slot.state.load(Ordering::SeqCst) & REVOKED == 0)
        });
    let out = readable.then(|| f(start as usize as *const u8));
    reader.thread.store(0, Ordering::SeqCst);
    out
}

/// Copy `out.len()` bytes of arena memory from `start`: false, with `out`
/// untouched, when [`reading`] refuses.
pub fn read(start: u64, out: &mut [u8]) -> bool {
    reading(start, out.len() as u64, |live| {
        // SAFETY: `reading` keeps the source readable; `out` is ours. A store
        // racing the copy tears it, which the snapshot check catches.
        unsafe { std::ptr::copy_nonoverlapping(live, out.as_mut_ptr(), out.len()) }
    })
    .is_some()
}

/// `darwin::vmmap`'s hook for `[address, address + len)` about to stop being
/// readable: unmapped, or mapped or protected without `PROT_READ`. Copies are
/// refused from now on, the ones in flight are waited for, and each tracked
/// page is queued so a drain retires what was lifted from it.
///
/// Its guard is forgotten too: whatever is mapped there next is not this
/// runtime's to write-protect until the guest makes it an arena again.
///
/// Async-signal-safe.
pub fn revoke(address: u64, len: u64) {
    let Some(table) = table() else {
        return;
    };
    let mut any = false;
    for page in tracked_pages(address, len) {
        let Some((_, slot)) = find(table, page) else {
            continue;
        };
        slot.state
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
                Some((state & QUEUED) | REVOKED)
            })
            .ok();
        queue(table, slot);
        any = true;
    }
    if !any {
        return;
    }
    // This thread's own copy can only be one this call interrupted from a
    // signal handler, and waiting for it would never end. [`on_fault`] catches
    // it instead.
    let me = this_thread();
    for reader in &READERS {
        loop {
            match reader.thread.load(Ordering::SeqCst) {
                0 => break,
                thread if thread == me => break,
                _ => std::hint::spin_loop(),
            }
        }
    }
}

/// A fault at `addr` inside a copy this thread was making when a signal
/// handler on it revoked the page: the copy is let finish on a zero page.
///
/// FIXME (ACCURACY): the page stays mapped, read-only, where the guest
/// unmapped it, so a later mapping placed at no fixed address avoids it.
fn finish_interrupted_copy(addr: u64, page: u64, shift: u32) -> bool {
    let me = this_thread();
    let copying = READERS.iter().any(|r| {
        r.thread.load(Ordering::SeqCst) == me
            && (r.start.load(Ordering::SeqCst)..r.end.load(Ordering::SeqCst)).contains(&addr)
    });
    if !copying {
        return false;
    }
    // SAFETY: a page the guest has given up, under this thread's own copy.
    let mapped = unsafe {
        libc::mmap(
            page as usize as *mut libc::c_void,
            1 << shift,
            libc::PROT_READ,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    mapped != libc::MAP_FAILED
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(len: usize) -> *mut u8 {
        map_near(std::ptr::null_mut(), len)
    }

    fn map_near(hint: *mut libc::c_void, len: usize) -> *mut u8 {
        // SAFETY: a fresh anonymous mapping; the address is only a hint.
        let p = unsafe {
            libc::mmap(
                hint,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p.cast()
    }

    #[test]
    fn a_fault_on_a_guarded_page_unprotects_and_queues_it() {
        let _ = init();
        let size = page_size() as usize;
        let p = map(size * 2);
        track(
            p as u64,
            (size * 2) as u64,
            libc::PROT_READ | libc::PROT_WRITE,
        );
        guard(std::slice::from_ref(&(p as u64..p as u64 + 8)));
        // Not the second page: it holds nothing.
        assert!(on_fault(p as u64 + 3));
        // SAFETY: writable again after `on_fault`.
        unsafe { *p = 0x90 };
        // Other tests may have queued pages of their own.
        let pending = take_pending();
        let mine = pending
            .pages()
            .iter()
            .find(|q| q.start() == p as u64)
            .expect("the faulted page is queued");
        mine.guard();
        // Re-guarded by the drain.
        assert!(on_fault(p as u64));
    }

    #[test]
    fn a_drain_is_dirty_until_it_has_retired_what_it_took() {
        let _ = init();
        let size = page_size() as usize;
        let p = map(size);
        track(p as u64, size as u64, libc::PROT_READ | libc::PROT_WRITE);
        requeue(std::slice::from_ref(&(p as u64..p as u64 + 8)));
        let drain = take_pending();
        assert!(drain.pages().iter().any(|q| q.start() == p as u64));
        // The list is empty now, and a thread that skipped draining on that
        // would run what this drain has yet to retire.
        assert!(dirty());
        drop(drain);
    }

    #[test]
    fn a_page_the_guest_made_read_only_is_not_ours_to_unprotect() {
        let _ = init();
        let size = page_size() as usize;
        let p = map(size);
        track(p as u64, size as u64, libc::PROT_READ);
        assert!(!on_fault(p as u64));
    }

    #[test]
    fn a_snapshot_reports_only_the_bytes_that_changed() {
        let _ = init();
        let size = page_size() as usize;
        let p = map(size);
        track(p as u64, size as u64, libc::PROT_READ | libc::PROT_WRITE);
        // SAFETY: a page of read-write memory just mapped.
        let bytes = unsafe { std::slice::from_raw_parts_mut(p, 64) };
        let base = p as u64;
        let ranges = vec![(base, bytes.to_vec().into_boxed_slice())];
        assert!(changed(&ranges).is_empty());
        bytes[10] = 1;
        bytes[11] = 1;
        bytes[40] = 1;
        assert_eq!(changed(&ranges), vec![(base + 10, 2), (base + 40, 1)]);
    }

    #[test]
    fn an_unmapped_range_has_changed_as_a_whole() {
        // Far from where the host puts a mapping it chooses the address of, or
        // another test's could take the place of the unmapped one.
        const FAR: usize = 0x2000_0000_0000;
        let _ = init();
        let size = page_size() as usize;
        let p = map_near(FAR as *mut libc::c_void, size);
        assert_eq!(p as usize, FAR, "the host did not take the hint");
        track(p as u64, size as u64, libc::PROT_READ | libc::PROT_EXEC);
        let ranges = vec![(p as u64, vec![0u8; 16].into_boxed_slice())];
        assert!(changed(&ranges).is_empty());
        revoke(p as u64, size as u64);
        unsafe { libc::munmap(p.cast(), size) };
        assert_eq!(changed(&ranges), vec![(p as u64, 16)]);
    }

    #[test]
    fn a_revoked_page_refuses_copies_until_it_is_readable_again() {
        let _ = init();
        let size = page_size() as usize;
        let p = map(size);
        track(p as u64, size as u64, libc::PROT_READ | libc::PROT_EXEC);
        let mut out = [1u8; 8];
        assert!(read(p as u64, &mut out));
        assert_eq!(out, [0; 8]);
        revoke(p as u64, size as u64);
        assert!(!read(p as u64, &mut out));
        restore(p as u64, size as u64, libc::PROT_READ);
        assert!(read(p as u64, &mut out));
        unsafe { libc::munmap(p.cast(), size) };
    }

    #[test]
    fn untracked_memory_is_not_copied() {
        let bytes = [0u8; 8];
        let mut out = [1u8; 8];
        assert!(!read(bytes.as_ptr() as u64, &mut out));
        assert_eq!(out, [1; 8]);
    }

    #[test]
    fn a_revoke_waits_for_a_copy_in_flight_on_another_thread() {
        use std::sync::atomic::AtomicBool;
        let _ = init();
        let size = page_size() as usize;
        let p = map(size) as u64;
        track(p, size as u64, libc::PROT_READ | libc::PROT_EXEC);
        static COPYING: AtomicBool = AtomicBool::new(false);
        static DONE: AtomicBool = AtomicBool::new(false);
        let reader = std::thread::spawn(move || {
            reading(p, 8, |_| {
                COPYING.store(true, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(50));
                DONE.store(true, Ordering::SeqCst);
            })
            .expect("readable");
        });
        while !COPYING.load(Ordering::SeqCst) {
            std::hint::spin_loop();
        }
        revoke(p, size as u64);
        assert!(DONE.load(Ordering::SeqCst));
        reader.join().unwrap();
        unsafe { libc::munmap(p as *mut libc::c_void, size) };
    }

    #[test]
    fn a_revoke_from_inside_this_threads_own_copy_does_not_wait_for_it() {
        let _ = init();
        let size = page_size() as usize;
        let p = map(size) as u64;
        track(p, size as u64, libc::PROT_READ | libc::PROT_EXEC);
        assert!(reading(p, 8, |_| revoke(p, size as u64)).is_some());
        unsafe { libc::munmap(p as *mut libc::c_void, size) };
    }

    #[test]
    fn the_kernel_is_refused_only_writable_pages_that_held_code() {
        let _ = init();
        let size = page_size();
        let p = map(size as usize * 2) as u64;
        assert!(!refuses_kernel(p, size * 2), "not an arena");

        track(p, size * 2, libc::PROT_READ | libc::PROT_WRITE);
        assert!(!refuses_kernel(p, size * 2), "no translation yet");

        guard(std::slice::from_ref(&(p..p + 8)));
        assert!(refuses_kernel(p + size - 4, 8));
        assert!(!refuses_kernel(p + size, size), "the page beside it");

        assert!(on_fault(p));
        assert!(refuses_kernel(p, 8), "a drain may guard it again");

        track(p, size, libc::PROT_READ);
        assert!(!refuses_kernel(p, 8), "the guest made it read-only");
    }
}
