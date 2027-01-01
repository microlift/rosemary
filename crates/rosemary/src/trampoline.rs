use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

use microlift::core::bridge::ImportKind;
use static_init::dynamic;

use crate::guest::Arch;
use crate::objc::dispatch;
use crate::program::{AddrMap, ImportSite};

/// `ROSEMARY_TRAMPOLINES=0` turns the whole thing off.
const ENV: &str = "ROSEMARY_TRAMPOLINES";

/// Bytes per entry. One jump is used; the rest is breakpoints, so that a walk
/// that peeks past it reads something that is neither zero nor code.
const STRIDE: u64 = 16;

/// How many symbols may be trampolined.
const SLOTS: usize = 8192;

/// Bytes in each half of the reservation.
const HALF: u64 = SLOTS as u64 * STRIDE;

/// Base of the whole reservation, or zero before the arena exists.
static BASE: AtomicU64 = AtomicU64::new(0);

/// Entries the guest has made writable, by slot. A guest may patch a system
/// function in place, as CrossOver's Wine does `localtime`, and here the
/// function's address is its entry.
static OPEN: [AtomicBool; SLOTS] = [const { AtomicBool::new(false) }; SLOTS];

/// How many times [`open`] has run.
static OPENINGS: AtomicU64 = AtomicU64::new(0);

/// One trampolined symbol.
struct Entry {
    /// The site the entry stands for, leaked so it can be handed out with a `'static`
    /// lifetime - the same thing [`crate::dyld`] does with a `dlsym` result, and for
    /// the same reason.
    site: &'static ImportSite,
    call: Call,
}

/// What an entry's jump does, resolved once when the entry was made.
enum Call {
    /// The host function is called inline.
    Inline(crate::abi::Promotion),
    /// [`crate::bridge::objc_bridge`] services it, as [`BRIDGED`] says.
    Bridged,
}

impl Call {
    fn of(site: &ImportSite) -> Option<(Call, Option<dispatch::Entry>)> {
        match site.promotion() {
            Some(promotion) => Some((Call::Inline(promotion), None)),
            None => Some((Call::Bridged, Some(dispatch::bridged(&site.symbol)?))),
        }
    }
}

/// The Objective-C entry point behind each bridged slot, or null. Read on every call,
/// so without [`STATE`]'s lock.
static BRIDGED: [AtomicPtr<dispatch::Entry>; SLOTS] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; SLOTS];

fn bridged_slot(slot: usize) -> Option<&'static dispatch::Entry> {
    let entry = BRIDGED.get(slot)?.load(Ordering::Acquire);
    // SAFETY: null, or an entry `for_site` leaked.
    unsafe { entry.as_ref() }
}

/// The Objective-C entry point a bridged trampoline's import address stands for.
#[inline]
pub(crate) fn bridged_import(va: u64) -> Option<&'static dispatch::Entry> {
    bridged_slot(import_slot(va)?)
}

/// Whether `va` is a trampoline whose call is not one the lifter can inline at a call
/// site, which then has to go through it.
pub(crate) fn is_bridged(va: u64) -> bool {
    code_slot(va).and_then(bridged_slot).is_some()
}

/// Everything that needs a lock: allocation, and the two directions of lookup.
///
/// Written once per symbol in a process's life and read at lift time only, so a mutex
/// is the whole of the concurrency design.
struct State {
    /// Entries in slot order.
    entries: Vec<Entry>,
    /// Host address to the trampoline that stands for it, so one symbol has one entry
    /// however many times it is asked for.
    by_target: AddrMap<u64>,
    /// The [`Call::Bridged`] ones, which a host may put at one address under names that
    /// mean different things: `objc_msgSend_stret` is `objc_msgSend` to an arm64 one.
    by_name: HashMap<&'static str, u64>,
}

static STATE: RwLock<Option<State>> = RwLock::new(None);

/// Whether the run this is part of wants trampolines at all.
static ARMED: AtomicBool = AtomicBool::new(true);

/// Take trampolines out of the run, before any guest code has seen one.
pub fn disarm() {
    ARMED.store(false, Ordering::Relaxed);
}

/// Whether guest calls use the host instruction set.
#[cfg(target_arch = "aarch64")]
pub(crate) fn running_natively() -> bool {
    !ARMED.load(Ordering::Relaxed)
}

/// Whether trampolines are in use.
fn enabled() -> bool {
    #[dynamic]
    static ON: bool = {
        std::env::var(ENV)
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(1)
            != 0
    };
    ARMED.load(Ordering::Relaxed) && *ON
}

/// Entries made, slots substituted, and entries the guest actually reached.
static MADE: AtomicU64 = AtomicU64::new(0);
static SUBSTITUTED: AtomicU64 = AtomicU64::new(0);
static REACHED: AtomicU64 = AtomicU64::new(0);

/// What the trampolines did this run, or `None` if there were none.
pub fn counts() -> Option<(u64, u64, u64)> {
    let made = MADE.load(Ordering::Relaxed);
    (made != 0).then(|| {
        (
            made,
            SUBSTITUTED.load(Ordering::Relaxed),
            REACHED.load(Ordering::Relaxed),
        )
    })
}

/// Whether `va` is a trampoline, and so guest code.
pub fn contains(va: u64) -> bool {
    let base = BASE.load(Ordering::Relaxed);
    base != 0 && va >= base && va < base + HALF
}

/// Reserve the arena, once.
///
/// The code half is readable and writable *by this runtime* and never executable - the
/// guest is another processor's and this CPU cannot run a byte of it, which is the same
/// decision every guest mapping is made under.
fn arena_locked() -> Option<u64> {
    let base = BASE.load(Ordering::Relaxed);
    if base != 0 {
        return Some(base);
    }
    // SAFETY: an anonymous private mapping of a fixed size at an address of the
    // kernel's choosing. Nothing is assumed about where it lands beyond the two
    // halves being adjacent, which one mapping guarantees.
    let base = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            (HALF * 2) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if base == libc::MAP_FAILED {
        return None;
    }
    let base = base as usize as u64;
    // SAFETY: the upper half of the mapping just returned, page-aligned because
    // `HALF` is a multiple of the page size.
    unsafe {
        libc::mprotect(
            (base + HALF) as usize as *mut libc::c_void,
            HALF as usize,
            libc::PROT_NONE,
        );
    }
    // Breakpoints everywhere, so a decode that runs past an entry's jump reads a trap
    // rather than the zeroes [`crate::region`] treats as garbage and the padding of the
    // *next* entry as an instruction.
    //
    // SAFETY: the code half of the mapping, writable and owned by this module.
    unsafe { crate::retstub::fill(base as usize as *mut u8, HALF as usize) };

    // Released after the fill: a reader that sees a non-zero base must find the
    // bytes already in place.
    BASE.store(base, Ordering::Release);
    Some(base)
}

/// The trampoline standing for `site`, creating it if this is the first ask.
///
/// `None` - meaning "call it the way you always did" - for every symbol neither a fast
/// import nor the Objective-C bridge serves.
pub fn for_site(site: &ImportSite) -> Option<u64> {
    if !enabled() || site.resolved == 0 {
        return None;
    }
    // The same three questions `ImportPolicy::promotion_for` asks of a static
    // call site, asked here because the answer must be the same.
    if crate::trace::watching(&site.symbol) {
        return None;
    }
    let (call, bridged) = Call::of(site)?;

    let mut guard = STATE.write().unwrap_or_else(|e| e.into_inner());
    // Under the lock, so the reservation happens once however many threads
    // arrive together. See [`arena_locked`].
    let base = arena_locked()?;
    let state = guard.get_or_insert_with(|| State {
        entries: Vec::new(),
        by_target: AddrMap::default(),
        by_name: HashMap::new(),
    });
    let existing = match call {
        Call::Inline(_) => state.by_target.get(&site.resolved),
        Call::Bridged => state.by_name.get(site.symbol.as_str()),
    };
    if let Some(&existing) = existing {
        return Some(existing);
    }
    let slot = state.entries.len();
    if slot >= SLOTS {
        // Out of arena. Not an error: the caller falls back to the marshaller,
        return None;
    }
    let va = base + slot as u64 * STRIDE;
    write_jump(va);
    let site: &'static ImportSite = Box::leak(Box::new(site.clone()));
    state.entries.push(Entry { site, call });
    match bridged {
        Some(bridged) => {
            BRIDGED[slot].store(Box::leak(Box::new(bridged)), Ordering::Release);
            state.by_name.insert(&site.symbol, va);
        }
        None => {
            state.by_target.insert(site.resolved, va);
        }
    }
    MADE.fetch_add(1, Ordering::Relaxed);
    // Two addresses that meant nothing a moment ago - the stub and the import
    // address behind it. See [`crate::dispatch::invalidate`].
    crate::dispatch::invalidate();
    Some(va)
}

/// The jump every entry starts as, to the import address [`HALF`] bytes above it.
///
/// A tail jump rather than a call and a return: a `CallAbi`'s `ArgLocation::Stack`
/// offsets are measured from the guest stack pointer *before the call pushes anything*,
/// so the seventh integer argument of a SysV call is at `rsp+0`. A `call` here would push
/// a second return address underneath the arguments and put every one of them eight
/// bytes off. Microlift pops the return address before the inline call, so a `jmp`
/// leaves the stack exactly as a direct call site would.
fn jump() -> &'static [u8] {
    /// `jmp rel32`, relative to its own end.
    const X86_64: [u8; 5] = {
        let rel = ((HALF - 5) as u32).to_le_bytes();
        [0xE9, rel[0], rel[1], rel[2], rel[3]]
    };
    /// `b`, which counts instructions.
    const ARM64: [u8; 4] = (0x1400_0000 | (HALF / 4) as u32).to_le_bytes();
    match crate::guest::arch() {
        Arch::X86_64 => &X86_64,
        Arch::Arm64 => &ARM64,
    }
}

/// Encode [`jump`] at `va`.
///
/// The bytes are written before the slot is published, and no other slot's bytes are
/// touched, so a concurrent lift of a *different* trampoline reads only settled memory.
fn write_jump(va: u64) {
    let bytes = jump();
    // SAFETY: `va` is the start of an unused slot in the code half of the arena
    // this module mapped read/write, so the jump is in bounds and owned here. No
    // guest thread can hold this address yet - it is published by the caller after
    // this returns.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), va as usize as *mut u8, bytes.len()) };
}

/// The slot `va` belongs to, if `va` is the entry point of a trampoline.
///
/// Only the entry point, deliberately.
fn code_slot(va: u64) -> Option<usize> {
    if !contains(va) {
        return None;
    }
    let offset = va - BASE.load(Ordering::Relaxed);
    (offset.is_multiple_of(STRIDE)).then_some((offset / STRIDE) as usize)
}

/// The guest may write to `[address, address + len)` from now on, which starts in
/// the code half. No translation made before may be used again: it may hold a call
/// to one of these functions inline. The pages are writable already, since this
/// runtime still adds entries to them.
pub fn open(address: u64, len: u64) {
    let base = BASE.load(Ordering::Relaxed);
    let end = address.saturating_add(len).min(base + HALF);
    let slots = ((address - base) / STRIDE) as usize..(end - base).div_ceil(STRIDE) as usize;
    let mut opened = false;
    for slot in &OPEN[slots] {
        opened |= !slot.swap(true, Ordering::AcqRel);
    }
    if !opened {
        return;
    }
    crate::smc::track(address, end - address, libc::PROT_READ | libc::PROT_WRITE);
    OPENINGS.fetch_add(1, Ordering::AcqRel);
    if let Some(vm) = crate::thunk::current() {
        vm.retire_translations();
    }
}

/// How many times the guest opened entries, for a lift to notice that it happened
/// while it ran.
pub fn openings() -> u64 {
    OPENINGS.load(Ordering::Acquire)
}

/// Whether the guest may have put its own code in the trampoline at `va`, so that
/// only a call that looks can tell where it goes.
pub fn is_open(va: u64) -> bool {
    openings() != 0 && code_slot(va).is_some_and(|slot| OPEN[slot].load(Ordering::Acquire))
}

/// Whether `va` is a trampoline that holds the guest's own code now.
pub fn patched(va: u64) -> bool {
    let differs = |(at, byte): (usize, &u8)| {
        // SAFETY: an open entry is mapped and readable for the life of the process. The
        // guest may be storing to it, hence the volatile read.
        unsafe { std::ptr::read_volatile((va as usize + at) as *const u8) != *byte }
    };
    is_open(va) && jump().iter().enumerate().any(differs)
}

/// The slot the import address `va` belongs to.
fn import_slot(va: u64) -> Option<usize> {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 || va < base + HALF || va >= base + HALF * 2 {
        return None;
    }
    let offset = va - (base + HALF);
    (offset.is_multiple_of(STRIDE)).then_some((offset / STRIDE) as usize)
}

/// Whatever `f` says about the entry in `slot`, if there is one.
fn with_entry<T>(slot: usize, f: impl FnOnce(&Entry) -> T) -> Option<T> {
    let guard = STATE.read().unwrap_or_else(|e| e.into_inner());
    guard.as_ref()?.entries.get(slot).map(f)
}

/// The region to lift in order to execute the trampoline at `va`.
pub fn lift_region(va: u64) -> Option<(crate::region::Region, Vec<u8>)> {
    let slot = code_slot(va)?;
    // An address in the arena that has not been handed out is not code.
    with_entry(slot, |_| ())?;
    let mut bytes = [0u8; STRIDE as usize];
    // SAFETY: `code_slot` placed `va` at the start of a slot inside the code
    // half, so `STRIDE` bytes from it are within the mapping. The slot's five
    // instruction bytes were written before it was published and the rest is
    // the breakpoints from [`arena_locked`], so nothing here is in flux.
    unsafe {
        std::ptr::copy_nonoverlapping(va as usize as *const u8, bytes.as_mut_ptr(), bytes.len())
    };
    // Counted here rather than at every call.
    REACHED.fetch_add(1, Ordering::Relaxed);
    let region = crate::region::region_for(&bytes, va, va, false)?;
    let len = usize::try_from(region.range.end - va).ok()?;
    Some((region, bytes.get(..len)?.to_vec()))
}

/// How microlift should reach `va`, if `va` is a trampoline's import address.
pub fn import_kind(va: u64) -> Option<ImportKind> {
    let slot = import_slot(va)?;
    with_entry(slot, |entry| match &entry.call {
        Call::Inline(promotion) => ImportKind::Fast(crate::abi::fast_import(entry.site, promotion)),
        Call::Bridged => ImportKind::Bridge(crate::bridge::objc_bridge()),
    })
}

/// The site behind a trampoline's import address.
///
/// Nothing on the fast path needs this.
pub fn import_at(va: u64) -> Option<&'static ImportSite> {
    with_entry(import_slot(va)?, |entry| entry.site)
}

/// The host function a trampoline stands for, if `va` is one the guest has not
/// made into a function of its own.
pub fn host_behind(va: u64) -> Option<u64> {
    if patched(va) {
        return None;
    }
    with_entry(code_slot(va)?, |entry| entry.site.resolved)
}

/// Point every eligible binding in `imports` at a trampoline, in `memory`.
pub fn install<'a>(
    imports: impl IntoIterator<Item = (u64, &'a ImportSite)>,
    is_guest: &dyn Fn(u64) -> bool,
    memory: &mut dyn crate::abi::GuestMemory,
) -> usize {
    if !enabled() {
        return 0;
    }
    let mut installed = 0;
    for (slot_va, site) in imports {
        if site.is_stub || is_guest(site.resolved) {
            continue;
        }
        let Some(va) = for_site(site) else {
            continue;
        };
        if memory.write(slot_va, &va.to_le_bytes()).is_ok() {
            installed += 1;
            SUBSTITUTED.fetch_add(1, Ordering::Relaxed);
        }
    }
    installed
}

/// `va` as a name, for a diagnostic. See [`crate::Program::locate`].
pub fn locate(va: u64) -> Option<String> {
    let slot = code_slot(va).or_else(|| import_slot(va))?;
    with_entry(slot, |entry| {
        format!("<trampoline for {}>", entry.site.symbol)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(symbol: &str, resolved: u64) -> ImportSite {
        ImportSite {
            symbol: symbol.to_string(),
            library: None,
            resolved,
            tag: 0,
            is_stub: false,
            binding: Default::default(),
            plan: Default::default(),
        }
    }

    /// Nothing is a trampoline until one is made, and the rejection is the
    /// answer `is_guest_address` gets for every host pointer in the process.
    #[test]
    fn an_address_outside_the_arena_is_not_one() {
        assert!(!contains(0));
        assert!(!contains(0x1000));
        assert!(lift_region(0x1000).is_none());
        assert!(import_kind(0x1000).is_none());
    }

    /// An unsatisfied import resolves to null, and a trampoline to null would be
    /// a `jmp` into a fast import whose address is zero.
    #[test]
    fn an_unresolved_import_gets_none() {
        assert!(for_site(&site("_strlen", 0)).is_none());
    }

    /// The whole exclusion list in one property: only a symbol that would have
    /// been a fast import gets an entry.
    #[test]
    fn only_a_fast_import_is_trampolined() {
        // No signature at all.
        assert!(for_site(&site("_no_such_symbol_anywhere", 0x1234)).is_none());
        // Variadic, and reached through a shim.
        assert!(for_site(&site("_printf", 0x1234)).is_none());
    }

    /// The entry is one `jmp rel32` whose displacement lands on the import
    /// address the registry answers for - which is the entire contract between
    /// the two halves of the arena.
    #[test]
    fn the_jump_lands_on_the_registered_import() {
        let Some(va) = for_site(&site("_strlen", 0x1234)) else {
            // `_strlen` has to be in the table for this to mean anything; if the
            // table ever stops describing it the other tests still hold.
            return;
        };
        assert!(contains(va));

        let mut bytes = [0u8; 5];
        // SAFETY: `va` is a published trampoline, so five bytes from it are the
        // instruction this module wrote.
        unsafe { std::ptr::copy_nonoverlapping(va as usize as *const u8, bytes.as_mut_ptr(), 5) };
        assert_eq!(bytes[0], 0xE9);
        let rel = i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        let target = (va + 5).wrapping_add(rel as i64 as u64);

        assert!(matches!(import_kind(target), Some(ImportKind::Fast(_))));
        assert_eq!(
            import_at(target).map(|s| s.symbol.as_str()),
            Some("_strlen")
        );
        // And the import address is not itself guest code, so a transfer to it
        // is the diagnostic it should be rather than a decode of `PROT_NONE`.
        assert!(!contains(target));
    }

    /// One symbol, one trampoline: the guest may compare two pointers it
    /// obtained separately and must get the answer it would have got natively.
    #[test]
    fn a_symbol_gets_one_entry() {
        let (a, b) = (
            for_site(&site("_strlen", 0x1234)),
            for_site(&site("_strlen", 0x1234)),
        );
        assert_eq!(a, b);
    }

    /// The lifted region is the `jmp` and nothing else - in particular the walk
    /// must not follow it into the import half, which is unreadable.
    #[test]
    fn the_region_is_the_jump_alone() {
        let Some(va) = for_site(&site("_strlen", 0x1234)) else {
            return;
        };
        let (region, code) = lift_region(va).expect("a published trampoline is code");
        assert_eq!(region.range, va..va + 5);
        assert_eq!(code, vec![0xE9, code[1], code[2], code[3], code[4]]);
        assert_eq!(region.starts, vec![va]);
    }

    /// Threads arriving together must all get trampolines out of **one** arena.
    #[test]
    fn concurrent_first_callers_share_one_arena() {
        const NAMES: &[&str] = &[
            "_strlen", "_strcmp", "_memcpy", "_memset", "_strchr", "_strrchr", "_abs", "_atoi",
        ];
        // A barrier, so "together" is a fact rather than a hope.
        let gate = std::sync::Barrier::new(NAMES.len());
        let made: Vec<u64> = std::thread::scope(|s| {
            let handles: Vec<_> = NAMES
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let gate = &gate;
                    s.spawn(move || {
                        gate.wait();
                        for_site(&site(name, 0x9000 + i as u64 * 0x10))
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().unwrap())
                .collect()
        });
        assert!(!made.is_empty(), "these symbols are all in the table");
        for va in made {
            assert!(
                contains(va),
                "{va:#x} was handed out and is not in the arena `contains` answers for"
            );
            assert!(lift_region(va).is_some(), "and it must be liftable");
        }
    }

    /// The padding inside an entry is not an entry point. A request to execute
    /// it is a bug worth reporting rather than decoding.
    #[test]
    fn the_interior_of_an_entry_is_not_code() {
        let Some(va) = for_site(&site("_strlen", 0x1234)) else {
            return;
        };
        assert!(lift_region(va + 1).is_none());
        assert!(lift_region(va + 5).is_none());
    }
}
