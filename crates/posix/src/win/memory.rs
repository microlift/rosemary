//! `mmap` and its family over `VirtualAlloc` and file views.
//!
//! Win32 reserves address space in 64 KiB units and commits it in pages, and frees a
//! reservation only whole. So every mapping lives in a [`Reservation`], and which of
//! its pages a caller still has mapped is recorded here: unmapping some of them
//! decommits those, and the reservation goes with the last. A page mapped `PROT_NONE`
//! and never given anything else is left uncommitted.
//!
//! Windows promises memory for all that is committed, and refuses what it could not
//! keep that promise for. Darwin and Linux let a program map far more than it uses, so
//! pages Windows refuses are put off, and committed as they are first touched.
//!
//! FIXME (ACCURACY): a program cannot run on a stack whose pages were put off, since
//! Windows reports a fault on the stack it happened on.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_COMMITMENT_LIMIT, ERROR_NOT_ENOUGH_MEMORY, GetLastError, HANDLE,
};
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

use super::errno::{Res, check, last, returning, status};
use super::lock::{Held, Mutex};
use super::*;

pub const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

pub(crate) const PAGE: usize = 4096;
/// `dwAllocationGranularity`, which has been this on every Windows there has been.
const GRANULE: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Backing {
    /// `VirtualAlloc`: pages can be committed and decommitted one by one.
    Pages,
    /// A copy-on-write view of a file. Its pages can be rewritten but not removed.
    PrivateView,
    /// A view that shares the file's own pages.
    SharedView { writable: bool },
}

struct Reservation {
    len: usize,
    backing: Backing,
    /// Pages mapped now, as disjoint, non-adjacent ranges by start.
    mapped: BTreeMap<usize, usize>,
    /// Where Windows would not commit pages, by start: the end, and the access they are
    /// to have. Some of them may have been committed since.
    put_off: BTreeMap<usize, (usize, c_int)>,
}

/// Whether any page has been put off, so that most programs never look.
static ANY_PUT_OFF: AtomicBool = AtomicBool::new(false);

impl Reservation {
    fn new(len: usize, backing: Backing) -> Self {
        Reservation {
            len,
            backing,
            mapped: BTreeMap::new(),
            put_off: BTreeMap::new(),
        }
    }

    /// Commits `range` with `prot`, now or as its pages are touched.
    fn commit(&mut self, range: &Range<usize>, prot: c_int) -> Res<()> {
        self.forget_put_off(range);
        match commit(range, prot) {
            Err(Refused::Limit) => {
                self.put_off(range, prot);
                Ok(())
            }
            other => other.map_err(|_| ENOMEM),
        }
    }

    fn put_off(&mut self, range: &Range<usize>, prot: c_int) {
        self.forget_put_off(range);
        self.put_off.insert(range.start, (range.end, prot));
        ANY_PUT_OFF.store(true, Ordering::Release);
    }

    fn forget_put_off(&mut self, range: &Range<usize>) {
        for (part, prot) in self.put_off_in(&(0..usize::MAX)) {
            if part.start >= range.end || part.end <= range.start {
                continue;
            }
            self.put_off.remove(&part.start);
            if part.start < range.start {
                self.put_off.insert(part.start, (range.start, prot));
            }
            if part.end > range.end {
                self.put_off.insert(range.end, (part.end, prot));
            }
        }
    }

    /// The parts of `range` that were put off.
    fn put_off_in(&self, range: &Range<usize>) -> Vec<(Range<usize>, c_int)> {
        let mut found: Vec<_> = self
            .put_off
            .range(..range.end)
            .rev()
            .take_while(|&(_, &(end, _))| end > range.start)
            .map(|(&start, &(end, prot))| (start.max(range.start)..end.min(range.end), prot))
            .collect();
        found.reverse();
        found
    }

    /// Whether every page of `range` is mapped.
    fn covers(&self, range: &Range<usize>) -> bool {
        let last = self.mapped.range(..=range.start).next_back();
        last.is_some_and(|(_, &end)| end >= range.end)
    }

    fn insert(&mut self, range: Range<usize>) {
        self.remove(range.clone());
        let (mut start, mut end) = (range.start, range.end);
        if let Some((&before, &before_end)) = self.mapped.range(..start).next_back()
            && before_end == start
        {
            start = before;
        }
        if let Some(after_end) = self.mapped.remove(&end) {
            end = after_end;
        }
        self.mapped.insert(start, end);
    }

    fn remove(&mut self, range: Range<usize>) {
        let overlapping: Vec<(usize, usize)> = self
            .mapped
            .range(..range.end)
            .rev()
            .take_while(|&(_, &end)| end > range.start)
            .map(|(&start, &end)| (start, end))
            .collect();
        for (start, end) in overlapping {
            self.mapped.remove(&start);
            if start < range.start {
                self.mapped.insert(start, range.start);
            }
            if end > range.end {
                self.mapped.insert(range.end, end);
            }
        }
    }

    fn overlaps(&self, range: &Range<usize>) -> bool {
        self.mapped
            .range(..range.end)
            .next_back()
            .is_some_and(|(_, &end)| end > range.start)
    }
}

/// Every reservation this layer made, by base address.
static RESERVATIONS: Mutex<BTreeMap<usize, Reservation>> = Mutex::new(BTreeMap::new());

type Reservations<'a> = Held<MutexGuard<'a, BTreeMap<usize, Reservation>>>;

fn reservations() -> Reservations<'static> {
    RESERVATIONS.lock()
}

/// The parts of `range` inside each reservation this layer made.
fn parts(table: &BTreeMap<usize, Reservation>, range: &Range<usize>) -> Vec<(usize, Range<usize>)> {
    table
        .range(..range.end)
        .rev()
        .take_while(|(base, r)| **base + r.len > range.start)
        .map(|(&base, r)| (base, range.start.max(base)..range.end.min(base + r.len)))
        .collect()
}

fn protection(prot: c_int) -> PAGE_PROTECTION_FLAGS {
    let writable = prot & PROT_WRITE != 0;
    match prot & PROT_EXEC != 0 {
        true if writable => PAGE_EXECUTE_READWRITE,
        true => PAGE_EXECUTE_READ,
        false if writable => PAGE_READWRITE,
        false if prot & PROT_READ != 0 => PAGE_READONLY,
        false => PAGE_NOACCESS,
    }
}

/// [`protection`] for a page of a [`Backing::PrivateView`].
fn copy_protection(prot: c_int) -> PAGE_PROTECTION_FLAGS {
    match protection(prot) {
        PAGE_READWRITE => PAGE_WRITECOPY,
        PAGE_EXECUTE_READWRITE => PAGE_EXECUTE_WRITECOPY,
        other => other,
    }
}

fn query(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    let mut info = MEMORY_BASIC_INFORMATION::default();
    let size = size_of_val(&info);
    // SAFETY: a structure with its size; any address may be asked about.
    let written = unsafe { VirtualQuery(at as *const c_void, &mut info, size) };
    (written != 0).then_some(info)
}

/// Each run of pages within `range` that Windows holds in one state.
fn runs(range: Range<usize>) -> impl Iterator<Item = (Range<usize>, MEMORY_BASIC_INFORMATION)> {
    let mut at = range.start;
    std::iter::from_fn(move || {
        if at >= range.end {
            return None;
        }
        // Windows describes nothing above what a program may map.
        let info = query(at).unwrap_or(MEMORY_BASIC_INFORMATION {
            BaseAddress: at as *mut c_void,
            RegionSize: range.end - at,
            State: MEM_FREE,
            ..Default::default()
        });
        let end = (info.BaseAddress as usize + info.RegionSize).min(range.end);
        let run = at..end;
        at = end;
        Some((run, info))
    })
}

/// Why Windows did not commit pages.
enum Refused {
    /// It could not promise that there will be memory for them.
    Limit,
    Other,
}

fn commit(range: &Range<usize>, prot: c_int) -> Result<(), Refused> {
    if prot == PROT_NONE || range.is_empty() {
        return Ok(());
    }
    // SAFETY: pages of a reservation this module owns.
    let at = unsafe {
        VirtualAlloc(
            range.start as *const c_void,
            range.len(),
            MEM_COMMIT,
            protection(prot),
        )
    };
    if !at.is_null() {
        return Ok(());
    }
    // SAFETY: reads this thread's last-error value.
    match unsafe { GetLastError() } {
        ERROR_COMMITMENT_LIMIT | ERROR_NOT_ENOUGH_MEMORY => Err(Refused::Limit),
        _ => Err(Refused::Other),
    }
}

/// Commits what was put off in `range`, as far as there is memory for it. For whatever
/// is about to be reached by the kernel, which does not fault as a program does.
pub(crate) fn settle(range: Range<usize>) {
    if range.is_empty() || !ANY_PUT_OFF.load(Ordering::Acquire) {
        return;
    }
    let pages = range.start & !(PAGE - 1)..range.end.div_ceil(PAGE).saturating_mul(PAGE);
    let table = reservations();
    for (base, part) in parts(&table, &pages) {
        for (part, prot) in table[&base].put_off_in(&part) {
            for (run, info) in runs(part) {
                // Committing a page again would undo what `mprotect` made of it.
                if info.State == MEM_RESERVE {
                    let _ = commit(&run, prot);
                }
            }
        }
    }
}

/// Commits the pages about `at` if they were put off, and says whether an access that
/// needs `wanted` can now be made again.
pub(crate) fn settle_fault(at: usize, wanted: c_int) -> bool {
    if !ANY_PUT_OFF.load(Ordering::Acquire) {
        return false;
    }
    let was_put_off = |at: usize| {
        let page = at & !(PAGE - 1);
        let table = reservations();
        parts(&table, &(page..page.saturating_add(PAGE)))
            .iter()
            .any(|(base, part)| !table[base].put_off_in(part).is_empty())
    };
    if query(at).is_none_or(|info| info.State == MEM_FREE) || !was_put_off(at) {
        return false;
    }
    let granule = at & !(GRANULE - 1);
    settle(granule..granule + GRANULE);
    // Another thread may have been first, which is as good.
    query(at).is_some_and(|info| page_access(&info) & wanted == wanted)
}

fn protect(range: &Range<usize>, flags: PAGE_PROTECTION_FLAGS) -> Res<()> {
    let mut previous = 0;
    // SAFETY: committed pages of a mapping this module made, or one its caller owns.
    check(unsafe {
        VirtualProtect(
            range.start as *const c_void,
            range.len(),
            flags,
            &mut previous,
        )
    })
}

/// Gives back a whole reservation.
fn release(base: usize, backing: Backing) {
    // SAFETY: a reservation or view this module made, with nothing left mapped.
    unsafe {
        match backing {
            Backing::Pages => VirtualFree(base as *mut c_void, 0, MEM_RELEASE),
            Backing::PrivateView | Backing::SharedView { .. } => {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: base as *mut c_void,
                })
            }
        }
    };
}

fn unmap(table: &mut BTreeMap<usize, Reservation>, range: &Range<usize>) -> Res<()> {
    for (base, part) in parts(table, range) {
        let reservation = table.get_mut(&base).expect("just listed");
        reservation.remove(part.clone());
        reservation.forget_put_off(&part);
        let backing = reservation.backing;
        if reservation.mapped.is_empty() {
            table.remove(&base);
            release(base, backing);
        } else if backing == Backing::Pages {
            // SAFETY: pages of this module's own reservation, now nobody's.
            check(unsafe { VirtualFree(part.start as *mut c_void, part.len(), MEM_DECOMMIT) })?;
        } else {
            protect(&part, PAGE_NOACCESS)?;
        }
    }
    Ok(())
}

/// Reserves the free parts of `range`, which some reservation must then cover whole.
fn reserve_fixed(table: &mut BTreeMap<usize, Reservation>, range: &Range<usize>) -> Res<()> {
    // A file's own pages cannot become others, but a view that goes whole leaves room.
    // FIXME (ACCURACY): until it is reserved again, another thread's allocation may take
    // that room, and the mapping then fails. A view made over a placeholder would hold it.
    for (base, part) in parts(table, range) {
        let reservation = &table[&base];
        let shared = matches!(reservation.backing, Backing::SharedView { .. });
        let rest = [base..part.start, part.end..base + reservation.len];
        if shared && !rest.iter().any(|rest| reservation.overlaps(rest)) {
            unmap(table, &part)?;
        }
    }
    let outer = range.start & !(GRANULE - 1)..range.end.next_multiple_of(GRANULE);
    let mut made = Vec::new();
    for (run, info) in runs(outer) {
        if info.State != MEM_FREE {
            continue;
        }
        // What follows an image may be free without being reservable.
        let run = run.start.next_multiple_of(GRANULE)..run.end;
        if run.is_empty() {
            continue;
        }
        // SAFETY: free address space; the call fails rather than replace anything.
        let at = unsafe {
            VirtualAlloc(
                run.start as *const c_void,
                run.len(),
                MEM_RESERVE,
                PAGE_NOACCESS,
            )
        };
        if at as usize == run.start {
            table.insert(run.start, Reservation::new(run.len(), Backing::Pages));
            made.push(run.start);
        }
    }
    // The pages of a view that stays are its file's; there is no making some of them
    // something else.
    let covered: usize = parts(table, range)
        .iter()
        .filter(|(base, _)| !matches!(table[base].backing, Backing::SharedView { .. }))
        .map(|(_, part)| part.len())
        .sum();
    if covered == range.len() {
        return Ok(());
    }
    for base in made {
        table.remove(&base);
        release(base, Backing::Pages);
    }
    Err(ENOMEM)
}

/// Address space of the kernel's choosing, near `hint` if that is free.
fn reserve(hint: usize, len: usize) -> Res<usize> {
    let len = len.next_multiple_of(GRANULE);
    let hint = hint & !(GRANULE - 1);
    // SAFETY: a fresh reservation.
    let try_at = |at: usize| unsafe {
        VirtualAlloc(at as *const c_void, len, MEM_RESERVE, PAGE_NOACCESS) as usize
    };
    match hint {
        0 => Err(()),
        hint => Some(try_at(hint)).filter(|&at| at == hint).ok_or(()),
    }
    .or_else(|()| Some(try_at(0)).filter(|&at| at != 0).ok_or(ENOMEM))
}

/// What a mapping is filled from.
#[derive(Clone, Copy)]
struct Contents {
    handle: HANDLE,
    offset: u64,
    /// The descriptor allows writing, and so a shared mapping of it may come to.
    writable: bool,
}

/// Fills committed, writable pages from a file; what lies past its end stays zero.
fn fill(range: &Range<usize>, contents: Contents) -> Res<()> {
    // SAFETY: the caller just made these pages, and nobody else has them.
    let bytes = unsafe { std::slice::from_raw_parts_mut(range.start as *mut u8, range.len()) };
    let mut done = 0;
    while done < bytes.len() {
        match super::file::read_at(
            contents.handle,
            &mut bytes[done..],
            contents.offset + done as u64,
        )? {
            0 => break,
            n => done += n,
        }
    }
    Ok(())
}

fn view(contents: Contents, len: usize, at: usize, prot: c_int, shared: bool) -> Res<usize> {
    // Windows counts a view in bytes and not in pages, of which the file may lack some.
    let left = file_len(contents.handle)?.saturating_sub(contents.offset);
    let len = match left.next_multiple_of(PAGE as u64) >= len as u64 {
        true => len.min(left as usize),
        false => len,
    };
    let exec = prot & PROT_EXEC != 0;
    let writable = shared && prot & PROT_WRITE != 0;
    let (page, mut access) = match (shared, writable, exec) {
        (true, true, true) => (PAGE_EXECUTE_READWRITE, FILE_MAP_WRITE | FILE_MAP_READ),
        (true, true, false) => (PAGE_READWRITE, FILE_MAP_WRITE | FILE_MAP_READ),
        (true, false, true) => (PAGE_EXECUTE_READ, FILE_MAP_READ),
        (true, false, false) => (PAGE_READONLY, FILE_MAP_READ),
        (false, _, true) => (PAGE_EXECUTE_WRITECOPY, FILE_MAP_COPY),
        (false, _, false) => (PAGE_WRITECOPY, FILE_MAP_COPY),
    };
    if exec {
        access |= FILE_MAP_EXECUTE;
    }
    // SAFETY: an open file's handle, and no name or attributes.
    let section = unsafe {
        CreateFileMappingW(
            contents.handle,
            std::ptr::null(),
            page,
            0,
            0,
            std::ptr::null(),
        )
    };
    if section.is_null() {
        return Err(last());
    }
    // SAFETY: the section just made. The view keeps it alive, so the handle can go.
    unsafe {
        let view = MapViewOfFileEx(
            section,
            access,
            (contents.offset >> 32) as u32,
            contents.offset as u32,
            len,
            at as *const c_void,
        );
        let error = last();
        CloseHandle(section);
        match view.Value.is_null() {
            true => Err(error),
            false => Ok(view.Value as usize),
        }
    }
}

fn file_len(handle: HANDLE) -> Res<u64> {
    super::file::file_size(handle)
}

fn map(
    hint: usize,
    len: usize,
    prot: c_int,
    flags: c_int,
    contents: Option<Contents>,
) -> Res<usize> {
    if len == 0 {
        return Err(EINVAL);
    }
    let len = len.checked_next_multiple_of(PAGE).ok_or(ENOMEM)?;
    let fixed = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
    if fixed && !hint.is_multiple_of(PAGE) {
        return Err(EINVAL);
    }
    let mut table = reservations();
    if flags & MAP_FIXED_NOREPLACE != 0
        && parts(&table, &(hint..hint + len))
            .iter()
            .any(|(base, part)| table[base].overlaps(part))
    {
        return Err(EEXIST);
    }
    if let Some(contents) = contents {
        if !contents.offset.is_multiple_of(PAGE as u64) {
            return Err(EINVAL);
        }
        // Without fork, an anonymous shared mapping is a private one; a file's is not.
        if flags & MAP_SHARED != 0 {
            return map_view(&mut table, hint, len, prot, fixed, contents);
        }
        // A view reads pages as they are touched. It must begin on a granule and end
        // within the file, and nothing can later be mapped in its place page by page.
        let whole = contents.offset.is_multiple_of(GRANULE as u64)
            && file_len(contents.handle)?.next_multiple_of(PAGE as u64)
                >= contents.offset + len as u64;
        if !fixed
            && whole
            && let Ok(at) = view(contents, len, 0, prot, false)
        {
            let range = at..at + len;
            if let Err(error) = protect(&range, copy_protection(prot)) {
                release(at, Backing::PrivateView);
                return Err(error);
            }
            let mut reservation = Reservation::new(len, Backing::PrivateView);
            reservation.insert(range);
            table.insert(at, reservation);
            return Ok(at);
        }
    }

    let range = if fixed {
        let range = hint..hint.checked_add(len).ok_or(ENOMEM)?;
        reserve_fixed(&mut table, &range)?;
        range
    } else {
        let at = reserve(hint, len)?;
        table.insert(
            at,
            Reservation::new(len.next_multiple_of(GRANULE), Backing::Pages),
        );
        at..at + len
    };
    place(&mut table, &range, prot, contents).inspect_err(|_| {
        // Nobody is told where it is, so nobody else could.
        let _ = unmap(&mut table, &range);
    })?;
    Ok(range.start)
}

/// Makes the reserved pages of `range` what a caller of `mmap` asked for.
fn place(
    table: &mut BTreeMap<usize, Reservation>,
    range: &Range<usize>,
    prot: c_int,
    contents: Option<Contents>,
) -> Res<()> {
    for (base, part) in parts(table, range) {
        let reservation = table.get_mut(&base).expect("just listed");
        match reservation.backing {
            Backing::Pages => {
                if reservation.overlaps(&part) {
                    // SAFETY: pages `MAP_FIXED` says to replace, in this module's own
                    // reservation.
                    check(unsafe {
                        VirtualFree(part.start as *mut c_void, part.len(), MEM_DECOMMIT)
                    })?;
                }
                let filled = contents.map(|c| Contents {
                    offset: c.offset + (part.start - range.start) as u64,
                    ..c
                });
                match filled {
                    None => reservation.commit(&part, prot)?,
                    Some(contents) => {
                        reservation.forget_put_off(&part);
                        commit(&part, PROT_READ | PROT_WRITE).map_err(|_| ENOMEM)?;
                        fill(&part, contents)?;
                        protect(&part, protection(prot))?;
                    }
                }
            }
            Backing::PrivateView => {
                protect(&part, PAGE_WRITECOPY)?;
                // SAFETY: copy-on-write pages the caller asked to have replaced.
                unsafe { std::ptr::write_bytes(part.start as *mut u8, 0, part.len()) };
                if let Some(contents) = contents {
                    let offset = contents.offset + (part.start - range.start) as u64;
                    fill(&part, Contents { offset, ..contents })?;
                }
                protect(&part, copy_protection(prot))?;
            }
            // Which `reserve_fixed` refuses.
            Backing::SharedView { .. } => return Err(ENOMEM),
        }
        reservation.insert(part);
    }
    Ok(())
}

/// Maps a file's own pages. A view begins on a granule of the file and of memory, so
/// one asked for elsewhere starts early and the caller is given its interior.
fn map_view(
    table: &mut BTreeMap<usize, Reservation>,
    hint: usize,
    len: usize,
    prot: c_int,
    fixed: bool,
    contents: Contents,
) -> Res<usize> {
    let lead = (contents.offset % GRANULE as u64) as usize;
    let outer = Contents {
        offset: contents.offset - lead as u64,
        ..contents
    };
    let at = match fixed {
        true if hint % GRANULE != lead => return Err(EINVAL),
        true => {
            // Anything there must go whole, or the view has nowhere to be.
            let target = hint - lead..(hint + len).next_multiple_of(GRANULE);
            for (base, _) in parts(table, &target) {
                let taken = base..base + table[&base].len;
                let outside = [taken.start..target.start, target.end..taken.end];
                if outside.iter().any(|r| table[&base].overlaps(r)) {
                    return Err(ENOMEM);
                }
                unmap(table, &taken)?;
            }
            target.start
        }
        false => 0,
    };
    if prot & PROT_WRITE != 0 && !contents.writable {
        return Err(EACCES);
    }
    // With all that `mprotect` may later ask for, which a view cannot be given then.
    let writable = contents.writable;
    let most = PROT_READ | if writable { PROT_WRITE } else { 0 };
    let base = view(outer, len + lead, at, most | PROT_EXEC, true)
        .or_else(|_| view(outer, len + lead, at, most | prot, true))?;
    let backing = Backing::SharedView { writable };
    let mut reservation = Reservation::new((len + lead).next_multiple_of(PAGE), backing);
    let range = base + lead..base + lead + len;
    protect(&range, protection(prot)).inspect_err(|_| release(base, backing))?;
    reservation.insert(range.clone());
    table.insert(base, reservation);
    Ok(range.start)
}

pub unsafe extern "C" fn mmap(
    addr: *mut c_void,
    len: size_t,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    offset: off_t,
) -> *mut c_void {
    let mapped = (|| {
        if flags & MAP_ANONYMOUS != 0 {
            return map(addr as usize, len, prot, flags, None);
        }
        let file = super::fd::get(fd)?;
        let contents = Contents {
            handle: file.object.handle().ok_or(ENODEV)?,
            offset: u64::try_from(offset).map_err(|_| EINVAL)?,
            writable: file.flags() & O_ACCMODE == O_RDWR,
        };
        map(addr as usize, len, prot, flags, Some(contents))
    })();
    returning(mapped.map(|at| at as *mut c_void), MAP_FAILED)
}

pub unsafe extern "C" fn munmap(addr: *mut c_void, len: size_t) -> c_int {
    status(range_of(addr, len).and_then(|range| unmap(&mut reservations(), &range)))
}

fn range_of(addr: *const c_void, len: size_t) -> Res<Range<usize>> {
    let start = addr as usize;
    if !start.is_multiple_of(PAGE) || len == 0 {
        return Err(EINVAL);
    }
    let len = len.checked_next_multiple_of(PAGE).ok_or(EINVAL)?;
    Ok(start..start.checked_add(len).ok_or(EINVAL)?)
}

pub unsafe extern "C" fn mprotect(addr: *mut c_void, len: size_t, prot: c_int) -> c_int {
    if len == 0 {
        return 0;
    }
    status(range_of(addr, len).and_then(|range| {
        let mut table = reservations();
        for (run, info) in runs(range) {
            let flags = match (info.State, info.Type) {
                (MEM_FREE, _) => return Err(ENOMEM),
                (MEM_RESERVE, _) => {
                    match table.get_mut(&(info.AllocationBase as usize)) {
                        Some(reservation) => reservation.commit(&run, prot)?,
                        None => commit(&run, prot).map_err(|_| ENOMEM)?,
                    }
                    continue;
                }
                (_, MEM_PRIVATE) => protection(prot),
                _ => match table
                    .get(&(info.AllocationBase as usize))
                    .map(|r| r.backing)
                {
                    Some(Backing::SharedView { writable: false }) if prot & PROT_WRITE != 0 => {
                        return Err(EACCES);
                    }
                    Some(Backing::SharedView { .. }) => protection(prot),
                    _ => copy_protection(prot),
                },
            };
            protect(&run, flags)?;
        }
        Ok(())
    }))
}

pub unsafe extern "C" fn madvise(addr: *mut c_void, len: size_t, advice: c_int) -> c_int {
    status(range_of(addr, len).and_then(|range| {
        // The one advice that is not only a hint: private pages read as zero after.
        if advice != MADV_DONTNEED {
            return Ok(());
        }
        let mut table = reservations();
        for (run, info) in runs(range) {
            if info.State != MEM_COMMIT || info.Type != MEM_PRIVATE {
                continue;
            }
            let (start, len) = (run.start as *mut c_void, run.len());
            // SAFETY: private pages the caller owns and no longer wants.
            unsafe {
                check(VirtualFree(start, len, MEM_DECOMMIT))?;
                if VirtualAlloc(start, len, MEM_COMMIT, info.Protect).is_null() {
                    // Someone else has the memory by now.
                    let owner = table.get_mut(&(info.AllocationBase as usize));
                    owner.ok_or(ENOMEM)?.put_off(&run, page_access(&info));
                }
            }
        }
        Ok(())
    }))
}

pub unsafe extern "C" fn posix_madvise(_: *mut c_void, _: size_t, _: c_int) -> c_int {
    0
}

/// Whether every page of `range` can be read, whatever Windows says of it. Wine's drivers
/// give out memory of the host's, such as `glGetString`'s, which it does not describe.
fn answers(range: &Range<usize>) -> bool {
    range.clone().step_by(PAGE).all(|page| {
        let mut byte = 0u8;
        // SAFETY: writes the one byte, and stops at a page that faults.
        unsafe { super::copy::copy_checked(&mut byte, page as *const u8, 1) == 1 }
    })
}

pub unsafe extern "C" fn msync(addr: *mut c_void, len: size_t, _flags: c_int) -> c_int {
    status(range_of(addr, len).and_then(|range| {
        for (run, info) in runs(range) {
            match (info.State, info.Type) {
                (MEM_FREE, _) if !answers(&run) => return Err(ENOMEM),
                // Mapped without access, or part of a reservation and not mapped.
                (MEM_RESERVE, _) => {
                    // Not held for `answers`, whose fault looks at the table too.
                    let mapped = reservations()
                        .get(&(info.AllocationBase as usize))
                        .is_some_and(|reservation| reservation.covers(&run));
                    if !mapped && !answers(&run) {
                        return Err(ENOMEM);
                    }
                }
                (MEM_COMMIT, MEM_MAPPED) => {
                    // SAFETY: pages of a mapped view.
                    check(unsafe { FlushViewOfFile(run.start as *const c_void, run.len()) })?
                }
                _ => {}
            }
        }
        Ok(())
    }))
}

pub unsafe extern "C" fn mlock(addr: *const c_void, len: size_t) -> c_int {
    // SAFETY: refuses a range that is not mapped.
    status(check(unsafe { VirtualLock(addr, len) }))
}

pub unsafe extern "C" fn munlock(addr: *const c_void, len: size_t) -> c_int {
    // Win32 refuses pages that were not locked; POSIX does not.
    // SAFETY: as above.
    unsafe { VirtualUnlock(addr, len) };
    0
}

/// `mincore`: Windows does not say what is resident, and a committed page may be.
pub unsafe extern "C" fn mincore(addr: *mut c_void, len: size_t, vec: *mut c_uchar) -> c_int {
    status(range_of(addr, len).and_then(|range| {
        let base = range.start;
        for (run, info) in runs(range) {
            if info.State == MEM_FREE {
                return Err(ENOMEM);
            }
            for page in run.step_by(PAGE) {
                // SAFETY: the caller's byte for each page of the range.
                unsafe { *vec.add((page - base) / PAGE) = u8::from(info.State == MEM_COMMIT) };
            }
        }
        Ok(())
    }))
}

/// How a page may be accessed, as `PROT_*`.
pub fn page_access(info: &MEMORY_BASIC_INFORMATION) -> c_int {
    if info.State != MEM_COMMIT || info.Protect & PAGE_GUARD != 0 {
        return PROT_NONE;
    }
    match info.Protect & 0xff {
        PAGE_READONLY => PROT_READ,
        PAGE_READWRITE | PAGE_WRITECOPY => PROT_READ | PROT_WRITE,
        PAGE_EXECUTE => PROT_EXEC,
        PAGE_EXECUTE_READ => PROT_READ | PROT_EXEC,
        PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY => PROT_READ | PROT_WRITE | PROT_EXEC,
        _ => PROT_NONE,
    }
}

/// One mapping of this process, for the Windows-only callers that list them.
#[derive(Clone, Debug)]
pub struct Mapping {
    pub range: Range<usize>,
    pub prot: c_int,
    pub shared: bool,
    /// Part of an executable or a library.
    pub image: bool,
}

/// `range`, whose pages are not committed, in parts of one access each.
fn uncommitted(reservation: &Reservation, range: Range<usize>) -> Vec<(Range<usize>, c_int)> {
    let mut found = Vec::new();
    let mut at = range.start;
    for (part, prot) in reservation.put_off_in(&range) {
        if at < part.start {
            found.push((at..part.start, PROT_NONE));
        }
        at = part.end;
        found.push((part, prot));
    }
    if at < range.end {
        found.push((at..range.end, PROT_NONE));
    }
    found
}

/// Every mapping of this process, in address order. Address space that is reserved
/// and not mapped through this layer is left out.
pub fn mappings() -> Vec<Mapping> {
    let table = reservations();
    let mut found: Vec<Mapping> = Vec::new();
    for (run, info) in runs(0..usize::MAX) {
        let listed = |(range, prot): (Range<usize>, c_int)| Mapping {
            range,
            prot,
            shared: info.Type == MEM_MAPPED,
            image: info.Type == MEM_IMAGE,
        };
        match (info.State, table.get(&(info.AllocationBase as usize))) {
            (MEM_FREE, _) => {}
            (_, Some(reservation)) => found.extend(
                reservation
                    .mapped
                    .iter()
                    .map(|(&start, &end)| start.max(run.start)..end.min(run.end))
                    .filter(|range| range.start < range.end)
                    .flat_map(|range| match info.State {
                        MEM_COMMIT => vec![(range, page_access(&info))],
                        _ => uncommitted(reservation, range),
                    })
                    .map(listed),
            ),
            (MEM_COMMIT, None) => found.push(listed((run, page_access(&info)))),
            _ => {}
        }
    }
    found
}

/// Whether the page holding `at` is mapped, and how.
pub fn mapping_access(at: usize) -> Option<c_int> {
    let info = query(at)?;
    let table = RESERVATIONS.try_lock();
    if info.State == MEM_COMMIT {
        return Some(page_access(&info));
    }
    let page = at & !(PAGE - 1);
    let page = page..page + PAGE;
    let reservation = table.as_ref()?.get(&(info.AllocationBase as usize))?;
    let put_off = reservation.put_off_in(&page);
    reservation
        .overlaps(&page)
        .then(|| put_off.first().map_or(PROT_NONE, |&(_, prot)| prot))
}

/// Whether `at` is in a mapping made here, or may be: the table may be in use.
pub(crate) fn may_be_reserved(at: usize) -> bool {
    let Some(info) = query(at) else {
        return false;
    };
    RESERVATIONS
        .try_lock()
        .is_none_or(|table| table.contains_key(&(info.AllocationBase as usize)))
}

/// The lowest and highest addresses a program can have mapped.
pub fn address_limits() -> Range<usize> {
    let mut info = SYSTEM_INFO::default();
    // SAFETY: a writable structure.
    unsafe { GetSystemInfo(&mut info) };
    info.lpMinimumApplicationAddress as usize..info.lpMaximumApplicationAddress as usize + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: usize = 1 << 20;

    /// A mapping as it is once Windows has refused to commit it, which a test cannot
    /// have it do.
    fn refused(prot: c_int) -> Range<usize> {
        let at = map(0, LEN, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, None).unwrap();
        let mut table = reservations();
        let reservation = table.get_mut(&at).unwrap();
        reservation.put_off(&(at..at + LEN), prot);
        at..at + LEN
    }

    fn committed(at: usize) -> bool {
        query(at).unwrap().State == MEM_COMMIT
    }

    #[test]
    fn pages_put_off_are_committed_as_they_are_touched() {
        super::super::signal::handle_exceptions();
        let range = refused(PROT_READ | PROT_WRITE);
        let far = range.start + LEN / 2;
        let listed = mappings().into_iter().find(|m| m.range.contains(&far));
        assert_eq!(listed.unwrap().prot, PROT_READ | PROT_WRITE);
        // SAFETY: this test's own pages.
        unsafe {
            (far as *mut u32).write_volatile(7);
            assert_eq!((far as *const u32).read_volatile(), 7);
        }
        assert!(committed(far) && !committed(range.start));
        // SAFETY: as above.
        assert_eq!(unsafe { munmap(range.start as *mut c_void, LEN) }, 0);
    }

    #[test]
    fn a_read_fills_pages_that_were_put_off() {
        let range = refused(PROT_READ | PROT_WRITE);
        let mut ends = [0; 2];
        // SAFETY: this test's own pages and descriptors.
        unsafe {
            assert_eq!(pipe2(ends.as_mut_ptr(), O_CLOEXEC), 0);
            assert_eq!(write(ends[1], b"data".as_ptr().cast(), 4), 4);
            let out = (range.start + LEN / 2) as *mut c_void;
            assert_eq!(read(ends[0], out, 4), 4);
            assert_eq!(out.cast::<[u8; 4]>().read(), *b"data");
            close(ends[0]);
            close(ends[1]);
            munmap(range.start as *mut c_void, LEN);
        }
    }

    #[test]
    fn protection_changed_before_a_page_is_touched_holds() {
        let range = refused(PROT_READ | PROT_WRITE);
        let at = range.start as *mut c_void;
        // SAFETY: this test's own pages.
        unsafe { assert_eq!(mprotect(at, PAGE, PROT_NONE), 0) };
        assert!(!settle_fault(range.start, PROT_READ));
        let next = range.start + PAGE;
        assert!(settle_fault(next, PROT_READ | PROT_WRITE));
        // SAFETY: as above.
        unsafe { assert_eq!(mprotect(next as *mut c_void, PAGE, PROT_READ), 0) };
        assert!(settle_fault(next, PROT_READ));
        assert!(!settle_fault(next, PROT_WRITE));
        // SAFETY: as above.
        unsafe { munmap(at, LEN) };
        assert!(!settle_fault(next, PROT_READ));
    }

    #[test]
    fn a_mapping_that_fails_leaves_nothing_reserved() {
        let contents = Contents {
            handle: std::ptr::null_mut(),
            // Which no view can begin at, so that the pages are read.
            offset: PAGE as u64,
            writable: false,
        };
        /// Away from where the other tests' allocations go.
        const AWAY: usize = 1 << 40;
        let at = reserve(AWAY, LEN).unwrap();
        release(at, Backing::Pages);
        let flags = MAP_PRIVATE | MAP_FIXED;
        // Not `ENOMEM`: there was room, and it failed only then.
        let refused = map(at, LEN, PROT_READ, flags, Some(contents));
        assert_eq!(refused, Err(EBADF));
        assert!(!reservations().contains_key(&at));
        assert_eq!(query(at).unwrap().State, MEM_FREE);
    }
}
