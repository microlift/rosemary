// The C spellings are the interface.
#![allow(non_snake_case)]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use corefoundation::base::{CFIndex, CFTypeRef};

/// `OSStatus`. Apple's values, because a caller compares against them.
mod status {
    pub const NO_ERR: i32 = 0;
    pub const PARAM_ERR: i32 = -50;
    /// `badPasteboardItemErr`, for an item identifier no board here has.
    pub const BAD_ITEM: i32 = -25132;
    /// `badPasteboardFlavorErr`, for a flavour the board does not hold. This is
    /// the one a caller sees most: it is how "nothing of that type on the
    /// clipboard" is spelled, and it is not a failure.
    pub const BAD_FLAVOR: i32 = -25133;
    /// `badPasteboardIndexErr`, for an item index outside the board.
    pub const BAD_INDEX: i32 = -25131;
    /// `noPasteboardPromiseKeeperErr`, for a promise made before a keeper was set.
    pub const NO_PROMISE_KEEPER: i32 = -25136;
}

/// `PasteboardFlavorFlags`.
mod flavor_flags {
    /// `kPasteboardFlavorSystemTranslated`: made from another flavour on request.
    pub const SYSTEM_TRANSLATED: u32 = 0x0000_0100;
    /// `kPasteboardFlavorPromised`: the keeper has not been asked for it yet.
    pub const PROMISED: u32 = 0x0000_0200;
}

/// `PasteboardPromiseKeeperProcPtr`.
type PromiseKeeper = unsafe extern "C" fn(*const c_void, usize, CFTypeRef, *mut c_void) -> i32;

thread_local! {
    /// A keeper's own reads must not call it recursively.
    static KEEPING: Cell<usize> = const { Cell::new(0) };
}

/// `PasteboardSyncFlags`.
mod sync_flags {
    /// Something outside this process changed the board since the last sync.
    pub const MODIFIED: u32 = 1;
    /// This process put the current contents there.
    pub const CLIENT_IS_OWNER: u32 = 2;
}

/// The one item identifier a board here has. See the module note.
const ITEM: usize = 1;

/// `kPasteboardClipboard`, the name a caller passes for the system clipboard.
pub(crate) const CLIPBOARD_NAME: &str = "com.apple.pasteboard.clipboard";

/// One `PasteboardRef` the guest holds.
struct Pasteboard {
    /// Which board in [`crate::pasteboard`] this handle names.
    board: Vec<u8>,
    /// The name the handle was created with, for `PasteboardCopyName`.
    name: String,
    /// The change count at the last `PasteboardSynchronize`, which is what makes
    /// `kPasteboardModified` mean "since you last asked" rather than "ever".
    seen: Mutex<isize>,
    /// Whether this handle wrote the current contents, for
    /// `kPasteboardClientIsOwner`.
    owner: Mutex<bool>,
    /// What `PasteboardSetPromiseKeeper` was given: the keeper and its context.
    keeper: Mutex<Option<(PromiseKeeper, usize)>>,
    /// Whether a thread is running the keeper.
    running: Mutex<bool>,
    /// Signalled when [`Self::running`] ends.
    ran: Condvar,
}

/// How long a read waits for a keeper another thread is running, which may
/// itself be waiting for the thread that reads.
const READ_WAIT: Duration = Duration::from_millis(500);

/// The right to run a handle's keeper, which one thread has at a time.
struct Turn<'a>(&'a Pasteboard);

impl<'a> Turn<'a> {
    /// `None` if another thread still runs the keeper after `limit`.
    fn take(board: &'a Pasteboard, limit: Duration) -> Option<Self> {
        let running = board.running.lock().unwrap_or_else(|e| e.into_inner());
        let (mut running, waited) = board
            .ran
            .wait_timeout_while(running, limit, |running| *running)
            .unwrap_or_else(|e| e.into_inner());
        if waited.timed_out() {
            return None;
        }
        *running = true;
        Some(Self(board))
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.ran.notify_one();
    }
}

static HANDLES: Mutex<BTreeMap<usize, Arc<Pasteboard>>> = Mutex::new(BTreeMap::new());
const HANDLE_CLASS: &std::ffi::CStr = c"RosemaryPasteboardRef";

pub(crate) fn install() {
    let class = corefoundation::base::register(HANDLE_CLASS, None, size_of::<usize>(), true);
    crate::define::methods!(class, {
        "dealloc" => dealloc, c"v16@0:8";
    });
}

fn board_of(handle: *const c_void) -> Option<Arc<Pasteboard>> {
    HANDLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(handle as usize))
        .cloned()
}

unsafe extern "C" fn dealloc(receiver: objc::object::Id, _sel: objc::sel::Sel) {
    let handle = receiver as usize;
    if let Some(board) = board_of(receiver.cast()) {
        // Leave the handle registered while the keeper writes back through it.
        resolve_promises(handle);
        // The guest may free the keeper's context once this returns.
        let _turn = (KEEPING.get() != handle).then(|| Turn::take(&board, Duration::MAX));
        *board.keeper.lock().unwrap_or_else(|e| e.into_inner()) = None;
        crate::pasteboard::withdraw_promises(handle);
        HANDLES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle);
    }
    objc::arc::finalize(receiver);
}

/// The text of a `CFStringRef`.
///
/// # Safety
///
/// `value` is null or an object this runtime allocated.
unsafe fn text(value: CFTypeRef) -> Option<Vec<u8>> {
    unsafe { corefoundation::string::as_string(value) }.map(|s| s.utf8())
}

/// `OSStatus PasteboardCreate(CFStringRef inName, PasteboardRef *outPasteboard)`
///
/// A null name is the system clipboard, which is what `kPasteboardClipboard`
/// names too - so both land on the general board. Any other name is a board of
/// its own, process-local, exactly as a uniquely named `NSPasteboard` is.
///
/// # Safety
///
/// `name` is null or a `CFStringRef`, and `out` is null or writable for one
/// pointer.
pub unsafe extern "C" fn PasteboardCreate(name: CFTypeRef, out: *mut *const c_void) -> i32 {
    if out.is_null() {
        return status::PARAM_ERR;
    }
    let spelled = unsafe { text(name) }.unwrap_or_default();
    let spelled = String::from_utf8_lossy(&spelled).into_owned();
    let board = match spelled.is_empty() || spelled == CLIPBOARD_NAME {
        true => crate::pasteboard::CLIPBOARD.to_vec(),
        false => spelled.as_bytes().to_vec(),
    };
    let name = match spelled.is_empty() {
        true => CLIPBOARD_NAME.to_string(),
        false => spelled,
    };
    let class = objc::class::lookup(HANDLE_CLASS).expect("registered by AppKit");
    let handle = objc::object::create_instance(class, 0);
    if handle.is_null() {
        return status::PARAM_ERR;
    }
    let state = Arc::new(Pasteboard {
        board,
        name,
        seen: Mutex::new(0),
        owner: Mutex::new(false),
        keeper: Mutex::new(None),
        running: Mutex::new(false),
        ran: Condvar::new(),
    });
    HANDLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle as usize, state);
    // SAFETY: the caller states `out` is writable.
    unsafe { *out = handle.cast() };
    status::NO_ERR
}

/// `OSStatus PasteboardClear(PasteboardRef)`
///
/// Clearing is also how a caller takes ownership: everything after it is this
/// process's contents, which is what `kPasteboardClientIsOwner` reports.
pub unsafe extern "C" fn PasteboardClear(handle: *const c_void) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    let count = crate::pasteboard::clear_named(&board.board);
    *board.seen.lock().unwrap_or_else(|e| e.into_inner()) = count;
    *board.owner.lock().unwrap_or_else(|e| e.into_inner()) = true;
    status::NO_ERR
}

/// `PasteboardSyncFlags PasteboardSynchronize(PasteboardRef)`
///
/// `kPasteboardModified` means "changed since you last asked", which is what a
/// caller polling the clipboard acts on: Qt re-reads the board only when this
/// says so, so an answer of zero every time is a clipboard that never appears to
/// change and an answer of `MODIFIED` every time is a re-read on every poll.
pub unsafe extern "C" fn PasteboardSynchronize(handle: *const c_void) -> u32 {
    let Some(board) = board_of(handle) else {
        return 0;
    };
    let count = crate::pasteboard::change_count_of(&board.board);
    let mut seen = board.seen.lock().unwrap_or_else(|e| e.into_inner());
    let modified = count != *seen;
    *seen = count;
    if modified {
        // A change this handle did not make means somebody else owns what is
        // there now.
        *board.owner.lock().unwrap_or_else(|e| e.into_inner()) = false;
    }
    let mut flags = 0;
    if modified {
        flags |= sync_flags::MODIFIED;
    }
    if *board.owner.lock().unwrap_or_else(|e| e.into_inner()) {
        flags |= sync_flags::CLIENT_IS_OWNER;
    }
    flags
}

/// `OSStatus PasteboardGetItemCount(PasteboardRef, ItemCount *outItemCount)`
///
/// One item when the board holds anything and none when it is empty - see the
/// module note on why it is never more.
///
/// # Safety
///
/// `out` is null or writable for one `ItemCount`.
pub unsafe extern "C" fn PasteboardGetItemCount(handle: *const c_void, out: *mut usize) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    if out.is_null() {
        return status::PARAM_ERR;
    }
    let count = !crate::pasteboard::flavors(&board.board).is_empty() as usize;
    // SAFETY: the caller states `out` is writable.
    unsafe { *out = count };
    status::NO_ERR
}

/// `OSStatus PasteboardGetItemIdentifier(PasteboardRef, CFIndex inIndex,
/// PasteboardItemID *outItem)`
///
/// The index is **one-based**, which is the Pasteboard Manager's convention and
/// the one a caller's loop is written against.
///
/// # Safety
///
/// `out` is null or writable for one pointer.
pub unsafe extern "C" fn PasteboardGetItemIdentifier(
    handle: *const c_void,
    index: CFIndex,
    out: *mut usize,
) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    if out.is_null() {
        return status::PARAM_ERR;
    }
    if index != 1 || crate::pasteboard::flavors(&board.board).is_empty() {
        return status::BAD_INDEX;
    }
    // SAFETY: the caller states `out` is writable.
    unsafe { *out = ITEM };
    status::NO_ERR
}

/// `OSStatus PasteboardCopyItemFlavors(PasteboardRef, PasteboardItemID,
/// CFArrayRef *outFlavorTypes)`
///
/// # Safety
///
/// `out` is null or writable for one pointer.
pub unsafe extern "C" fn PasteboardCopyItemFlavors(
    handle: *const c_void,
    item: usize,
    out: *mut CFTypeRef,
) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    if out.is_null() {
        return status::PARAM_ERR;
    }
    if item != ITEM {
        return status::BAD_ITEM;
    }
    let flavors = crate::pasteboard::flavors(&board.board);
    let strings: Vec<CFTypeRef> = flavors
        .iter()
        .map(|ty| corefoundation::string::from_bytes(ty, false))
        .collect();
    let array = corefoundation::collections::new_array(
        &strings,
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    for string in strings {
        // The array took its own reference; this one is this call's.
        // SAFETY: a live object made immediately above.
        unsafe { corefoundation::api::CFRelease(string) };
    }
    // SAFETY: the caller states `out` is writable, and a `Copy` hands the
    // reference over.
    unsafe { *out = array };
    status::NO_ERR
}

/// `OSStatus PasteboardCopyItemFlavorData(PasteboardRef, PasteboardItemID,
/// CFStringRef inFlavorType, CFDataRef *outData)`
///
/// # Safety
///
/// `flavor` is null or a `CFStringRef`, and `out` is null or writable for one
/// pointer.
pub unsafe extern "C" fn PasteboardCopyItemFlavorData(
    handle: *const c_void,
    item: usize,
    flavor: CFTypeRef,
    out: *mut CFTypeRef,
) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    if out.is_null() {
        return status::PARAM_ERR;
    }
    if item != ITEM {
        return status::BAD_ITEM;
    }
    let Some(flavor) = (unsafe { text(flavor) }) else {
        return status::PARAM_ERR;
    };
    if let Some(rc) = keep_promise(&board.board, &flavor)
        && rc != status::NO_ERR
    {
        return rc;
    }
    let Some(bytes) = crate::pasteboard::flavor_data(&board.board, &flavor) else {
        return status::BAD_FLAVOR;
    };
    // SAFETY: the caller states `out` is writable.
    unsafe { *out = corefoundation::collections::new_data(bytes) };
    status::NO_ERR
}

/// `OSStatus PasteboardPutItemFlavor(PasteboardRef, PasteboardItemID,
/// CFStringRef inFlavorType, CFDataRef inData, PasteboardFlavorFlags)`
///
/// The item identifier is not honoured, for the reason the module note gives: a
/// board here has one item and every flavour belongs to it. It is kept for a
/// promise, because the keeper is handed it back.
///
/// # Safety
///
/// `flavor` and `data` are null or objects this runtime allocated.
pub unsafe extern "C" fn PasteboardPutItemFlavor(
    handle: *const c_void,
    item: usize,
    flavor: CFTypeRef,
    data: CFTypeRef,
    _flags: u32,
) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    let Some(flavor) = (unsafe { text(flavor) }) else {
        return status::PARAM_ERR;
    };
    // SAFETY: as above - a `CFData` or null.
    match unsafe { corefoundation::collections::data(data) } {
        Some(bytes) => crate::pasteboard::put_flavor(&board.board, &flavor, bytes.clone()),
        // A null `CFData` promises the flavour, to be asked of the keeper later.
        None => {
            if board
                .keeper
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
            {
                return status::NO_PROMISE_KEEPER;
            }
            crate::pasteboard::promise_flavor(&board.board, &flavor, (handle as usize, item));
        }
    }
    *board.owner.lock().unwrap_or_else(|e| e.into_inner()) = true;
    *board.seen.lock().unwrap_or_else(|e| e.into_inner()) =
        crate::pasteboard::change_count_of(&board.board);
    status::NO_ERR
}

/// `OSStatus PasteboardGetItemFlavorFlags(PasteboardRef, PasteboardItemID,
/// CFStringRef, PasteboardFlavorFlags *outFlags)`
///
/// `kPasteboardFlavorPromised` for a flavour whose keeper has not been asked
/// yet, `kPasteboardFlavorSystemTranslated` for a text flavour made from the
/// one the board holds, and `badPasteboardFlavorErr` for one it does not
/// answer for.
///
/// # Safety
///
/// `out` is null or writable for one `PasteboardFlavorFlags`.
pub unsafe extern "C" fn PasteboardGetItemFlavorFlags(
    handle: *const c_void,
    item: usize,
    flavor: CFTypeRef,
    out: *mut u32,
) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    if item != ITEM {
        return status::BAD_ITEM;
    }
    let Some(flavor) = (unsafe { text(flavor) }) else {
        return status::PARAM_ERR;
    };
    use crate::pasteboard::FlavorSource;
    // Carbon advertises conversions before the keeper runs, but only the
    // exact promised type carries the promised flag.
    let flags = match crate::pasteboard::flavor_source(&board.board, &flavor) {
        Some(FlavorSource::Promised) => flavor_flags::PROMISED,
        Some(FlavorSource::Translated) => flavor_flags::SYSTEM_TRANSLATED,
        Some(FlavorSource::Stored | FlavorSource::PendingTranslation) => 0,
        None => return status::BAD_FLAVOR,
    };
    if !out.is_null() {
        // SAFETY: the caller states `out` is writable.
        unsafe { *out = flags };
    }
    status::NO_ERR
}

/// `OSStatus PasteboardCopyName(PasteboardRef, CFStringRef *outName)`
///
/// # Safety
///
/// `out` is null or writable for one pointer.
pub unsafe extern "C" fn PasteboardCopyName(handle: *const c_void, out: *mut CFTypeRef) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    if out.is_null() {
        return status::PARAM_ERR;
    }
    // SAFETY: the caller states `out` is writable, and a `Copy` hands the
    // reference over.
    unsafe { *out = corefoundation::string::from_bytes(board.name.as_bytes(), false) };
    status::NO_ERR
}

/// Ask the keeper for the promise a read of `flavor` needs kept first; `None`
/// when it needs none. If its keeper is still busy on another thread after
/// [`READ_WAIT`], this read fails and the promise is left for a later one.
///
/// The promise stays while the keeper runs, so the bytes it puts fulfil it
/// rather than read as a new copy that bumps the change count.
// FIXME (ACCURACY): the keeper runs on whichever thread reads, `NSPasteboard`
// and Carbon alike. Which thread macOS calls it on is not established.
pub(crate) fn keep_promise(board: &[u8], flavor: &[u8]) -> Option<i32> {
    let promise = crate::pasteboard::promise_for(board, flavor)?;
    call_keeper(&promise, false)
}

fn call_keeper(promise: &crate::pasteboard::Promise, resolving: bool) -> Option<i32> {
    if KEEPING.get() != 0 {
        return None;
    }
    let (promised, (handle, item)) = promise;
    let promiser = *handle as *const c_void;
    let owner = board_of(promiser)?;
    // FIXME (ACCURACY): resolving must wait, since the guest may free the
    // keeper's context afterwards, so it hangs if that keeper waits for it.
    let limit = if resolving { Duration::MAX } else { READ_WAIT };
    let Some(_turn) = Turn::take(&owner, limit) else {
        return Some(status::BAD_FLAVOR);
    };
    // A reader or a previous keeper may have replaced this promise.
    if crate::pasteboard::promise_for(&owner.board, promised).as_ref() != Some(promise) {
        return None;
    }
    let keeper = *owner.keeper.lock().unwrap_or_else(|e| e.into_inner());
    let rc = if let Some((keeper, context)) = keeper {
        let name = corefoundation::string::from_bytes(promised, false);
        KEEPING.set(*handle);
        // SAFETY: the guest's keeper, with the arguments its promise recorded.
        let rc = unsafe {
            darwin::call_as_darwin!(keeper(promiser, *item, name, context as *mut c_void))
        };
        KEEPING.set(0);
        // SAFETY: made above, and the keeper had its own reference if it kept one.
        unsafe { corefoundation::api::CFRelease(name) };
        rc
    } else {
        status::NO_PROMISE_KEEPER
    };
    if resolving || rc == status::NO_ERR {
        crate::pasteboard::drop_promise(&owner.board, promise);
    }
    Some(rc)
}

/// Whether a keeper is running on this thread.
pub(crate) fn keeping() -> bool {
    KEEPING.get() != 0
}

/// A flavour promised on the clipboard, for another program pasting it. `None`
/// if its keeper fails or stays busy, or the board no longer has it.
///
/// SDL asks on the thread servicing its events, in whatever loop that is, so a
/// paste during a modal session reaches the keeper too.
pub(crate) fn keep_for_desktop(flavor: &[u8]) -> Option<Vec<u8>> {
    let clipboard = crate::pasteboard::CLIPBOARD;
    if keep_promise(clipboard, flavor).is_some_and(|rc| rc != status::NO_ERR) {
        return None;
    }
    crate::pasteboard::flavor_data(clipboard, flavor)
}

/// `OSStatus PasteboardSetPromiseKeeper(PasteboardRef,
/// PasteboardPromiseKeeperProcPtr, void *inContext)`
///
/// The keeper is asked for a promised flavour when it is first read, or by
/// [`PasteboardResolvePromises`].
pub unsafe extern "C" fn PasteboardSetPromiseKeeper(
    handle: *const c_void,
    keeper: Option<PromiseKeeper>,
    context: *mut c_void,
) -> i32 {
    let Some(board) = board_of(handle) else {
        return status::PARAM_ERR;
    };
    *board.keeper.lock().unwrap_or_else(|e| e.into_inner()) =
        keeper.map(|keeper| (keeper, context as usize));
    status::NO_ERR
}

/// `OSStatus PasteboardResolvePromises(PasteboardRef)`
///
/// Asks once for every flavour this handle promised, or any handle for a null
/// one (`kPasteboardResolveAllPromises`), as a program does before it quits so
/// that what it copied outlives it. The first error is returned, and a promise
/// asked for is over even if its keeper failed, since the keeper's context may
/// not outlive this call.
pub unsafe extern "C" fn PasteboardResolvePromises(handle: *const c_void) -> i32 {
    if !handle.is_null() && board_of(handle).is_none() {
        return status::PARAM_ERR;
    }
    resolve_promises(handle as usize)
}

fn resolve_promises(handle: usize) -> i32 {
    let mut result = status::NO_ERR;
    for promise @ (_, (promiser, _)) in crate::pasteboard::promises() {
        if handle != 0 && promiser != handle {
            continue;
        }
        let Some(rc) = call_keeper(&promise, true) else {
            continue;
        };
        if result == status::NO_ERR {
            result = rc;
        }
    }
    result
}

exports::exports! {
    functions {
        "PasteboardCreate" => PasteboardCreate,
        "PasteboardClear" => PasteboardClear,
        "PasteboardSynchronize" => PasteboardSynchronize,
        "PasteboardGetItemCount" => PasteboardGetItemCount,
        "PasteboardGetItemIdentifier" => PasteboardGetItemIdentifier,
        "PasteboardCopyItemFlavors" => PasteboardCopyItemFlavors,
        "PasteboardCopyItemFlavorData" => PasteboardCopyItemFlavorData,
        "PasteboardPutItemFlavor" => PasteboardPutItemFlavor,
        "PasteboardGetItemFlavorFlags" => PasteboardGetItemFlavorFlags,
        "PasteboardCopyName" => PasteboardCopyName,
        "PasteboardSetPromiseKeeper" => PasteboardSetPromiseKeeper,
        "PasteboardResolvePromises" => PasteboardResolvePromises,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pasteboard::{CLIPBOARD, change_count_of, flavor_data, publish_pending, put_flavor};
    use objc::object::Id;
    use objc::sel::get as sel;
    use sdl3::clipboard::{TEXT, data_for_test as paste};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::mpsc::channel;
    use std::time::Instant;

    fn string(text: &str) -> CFTypeRef {
        corefoundation::string::from_bytes(text.as_bytes(), false)
    }

    /// A board of this test's own name.
    ///
    /// Named per test rather than shared: a board is process-global - that is its
    /// documented identity - so two tests on one name race, and the desktop's
    /// clipboard is not a board a test may disturb at all.
    fn private_board(which: &str) -> *const c_void {
        crate::bootstrap();
        let mut handle: *const c_void = std::ptr::null();
        // SAFETY: a string this test made and a live out-parameter.
        let rc =
            unsafe { PasteboardCreate(string(&format!("rosemary.test.{which}")), &raw mut handle) };
        assert_eq!(rc, status::NO_ERR);
        assert!(!handle.is_null());
        handle
    }

    /// The round trip Qt's clipboard is made of: clear, put a flavour, then
    /// enumerate and read it back.
    #[test]
    fn a_flavour_reads_back_under_the_one_item() {
        let pb = private_board("round-trip");
        let flavor = string("public.utf8-plain-text");
        // SAFETY: a live handle, a string this test made, and live
        // out-parameters throughout.
        unsafe {
            assert_eq!(PasteboardClear(pb), status::NO_ERR);
            let mut count = 99usize;
            assert_eq!(PasteboardGetItemCount(pb, &raw mut count), status::NO_ERR);
            assert_eq!(count, 0, "a cleared board has no items");

            let data = corefoundation::collections::new_data(b"hello".to_vec());
            assert_eq!(
                PasteboardPutItemFlavor(pb, ITEM, flavor, data, 0),
                status::NO_ERR
            );
            corefoundation::api::CFRelease(data);

            assert_eq!(PasteboardGetItemCount(pb, &raw mut count), status::NO_ERR);
            assert_eq!(count, 1);
            let mut item = 0usize;
            assert_eq!(
                PasteboardGetItemIdentifier(pb, 1, &raw mut item),
                status::NO_ERR
            );
            assert_eq!(item, ITEM);

            let mut flavors: CFTypeRef = std::ptr::null();
            assert_eq!(
                PasteboardCopyItemFlavors(pb, item, &raw mut flavors),
                status::NO_ERR
            );
            let listed = corefoundation::collections::array(flavors).expect("an array of flavours");
            assert_eq!(text(listed.values[0]), text(flavor));
            corefoundation::api::CFRelease(flavors);

            let mut out: CFTypeRef = std::ptr::null();
            assert_eq!(
                PasteboardCopyItemFlavorData(pb, item, flavor, &raw mut out),
                status::NO_ERR
            );
            let bytes = corefoundation::collections::data(out).expect("the flavour's data");
            assert_eq!(bytes.as_slice(), b"hello");
            corefoundation::api::CFRelease(out);
        }
    }

    /// A flavour nothing wrote is `badPasteboardFlavorErr`, which is how "not on
    /// the clipboard" is spelled - and is the answer a caller branches on.
    #[test]
    fn an_absent_flavour_is_refused_rather_than_empty() {
        let pb = private_board("absent");
        unsafe {
            assert_eq!(PasteboardClear(pb), status::NO_ERR);
            let mut out: CFTypeRef = std::ptr::null();
            assert_eq!(
                PasteboardCopyItemFlavorData(pb, ITEM, string("public.tiff"), &raw mut out),
                status::BAD_FLAVOR
            );
            assert!(out.is_null());
            let mut flags = 7u32;
            assert_eq!(
                PasteboardGetItemFlavorFlags(pb, ITEM, string("public.tiff"), &raw mut flags),
                status::BAD_FLAVOR
            );
        }
    }

    /// `kPasteboardModified` has to mean "since you last asked": a caller that
    /// saw it every time would re-read the clipboard on every poll.
    #[test]
    fn synchronize_reports_a_change_once() {
        let pb = private_board("sync");
        unsafe {
            PasteboardClear(pb);
            PasteboardSynchronize(pb);
            assert_eq!(
                PasteboardSynchronize(pb) & sync_flags::MODIFIED,
                0,
                "nothing changed between the two calls"
            );
            let data = corefoundation::collections::new_data(b"x".to_vec());
            PasteboardPutItemFlavor(pb, ITEM, string("public.utf8-plain-text"), data, 0);
            corefoundation::api::CFRelease(data);
            // This process wrote it, so it owns the contents.
            assert_ne!(
                PasteboardSynchronize(pb) & sync_flags::CLIENT_IS_OWNER,
                0,
                "this process put the contents there"
            );
        }
    }

    /// The clipboard handle and `+[NSPasteboard generalPasteboard]` must be one
    /// board, or a program that copies through one and pastes through the other
    /// loses what it copied.
    #[test]
    fn the_clipboard_handle_is_the_general_pasteboard() {
        crate::bootstrap();
        let mut handle: *const c_void = std::ptr::null();
        // SAFETY: a live out-parameter; a null name is the system clipboard.
        unsafe { PasteboardCreate(std::ptr::null(), &raw mut handle) };
        let board = board_of(handle).expect("the handle just created");
        assert_eq!(board.board, crate::pasteboard::CLIPBOARD);
    }

    #[test]
    fn a_translated_text_flavour_is_flagged_system_translated() {
        let pb = private_board("translated");
        let flags_of = |flavor: &str| {
            let mut flags = 0u32;
            // SAFETY: a live handle, a string this test made and a live out-parameter.
            let rc =
                unsafe { PasteboardGetItemFlavorFlags(pb, ITEM, string(flavor), &raw mut flags) };
            assert_eq!(rc, status::NO_ERR, "{flavor}");
            flags
        };
        // SAFETY: a live handle and objects this test made.
        unsafe {
            assert_eq!(PasteboardClear(pb), status::NO_ERR);
            let data = corefoundation::collections::new_data(b"hello".to_vec());
            let flavor = string("public.utf8-plain-text");
            assert_eq!(
                PasteboardPutItemFlavor(pb, ITEM, flavor, data, 0),
                status::NO_ERR
            );
            corefoundation::api::CFRelease(data);
        }
        assert_eq!(flags_of("public.utf8-plain-text"), 0);
        assert_eq!(
            flags_of("public.utf16-plain-text"),
            flavor_flags::SYSTEM_TRANSLATED
        );

        let utf16 = "hello".encode_utf16().flat_map(u16::to_ne_bytes).collect();
        // SAFETY: as above, and a live out-parameter.
        unsafe {
            assert_eq!(PasteboardClear(pb), status::NO_ERR);
            let data = corefoundation::collections::new_data(utf16);
            PasteboardPutItemFlavor(pb, ITEM, string("public.utf16-plain-text"), data, 0);
            corefoundation::api::CFRelease(data);
            let mut out: CFTypeRef = std::ptr::null();
            let utf8 = string("public.utf8-plain-text");
            assert_eq!(
                PasteboardCopyItemFlavorData(pb, ITEM, utf8, &raw mut out),
                status::NO_ERR
            );
            let bytes = corefoundation::collections::data(out).expect("the translated text");
            assert_eq!(bytes.as_slice(), b"hello");
            corefoundation::api::CFRelease(out);
        }
    }

    #[test]
    fn only_the_last_release_keeps_the_handles_own_promises() {
        let owner = private_board("release");
        let observer = private_board("release");
        let html = string("public.html");
        let other = string("public.tiff");
        let payload: &[u8] = b"kept";
        // SAFETY: both contexts remain live through the last release.
        unsafe {
            PasteboardClear(owner);
            let context = (&raw const payload) as *mut c_void;
            PasteboardSetPromiseKeeper(owner, Some(putting_keeper), context);
            PasteboardSetPromiseKeeper(observer, Some(putting_keeper), context);
            PasteboardPutItemFlavor(owner, 0x1234, html, std::ptr::null(), 0);
            PasteboardPutItemFlavor(observer, 0x1234, other, std::ptr::null(), 0);
            corefoundation::api::CFRetain(owner);
            corefoundation::api::CFRelease(owner);
            let board = board_of(observer).unwrap();
            assert!(crate::pasteboard::promise_for(&board.board, b"public.html").is_some());
            corefoundation::api::CFRelease(owner);
            assert_eq!(
                crate::pasteboard::flavor_data(&board.board, b"public.html").as_deref(),
                Some(payload)
            );
            assert!(crate::pasteboard::promise_for(&board.board, b"public.tiff").is_some());
            corefoundation::api::CFRelease(observer);
            corefoundation::api::CFRelease(html);
            corefoundation::api::CFRelease(other);
        }
    }

    #[test]
    fn failed_promises_cannot_call_back_after_release() {
        let owner = private_board("release-failure");
        let flavor = string("public.html");
        let board = board_of(owner).unwrap();
        // SAFETY: the keeper needs no context.
        unsafe {
            PasteboardSetPromiseKeeper(owner, Some(failing_keeper), std::ptr::null_mut());
            PasteboardPutItemFlavor(owner, ITEM, flavor, std::ptr::null(), 0);
            corefoundation::api::CFRelease(owner);
            assert!(crate::pasteboard::promise_for(&board.board, b"public.html").is_none());
            corefoundation::api::CFRelease(flavor);
        }
    }

    /// Puts the context's bytes for the flavour asked for, as Qt's keeper does.
    unsafe extern "C" fn putting_keeper(
        pb: *const c_void,
        item: usize,
        flavor: CFTypeRef,
        context: *mut c_void,
    ) -> i32 {
        assert_eq!(item, 0x1234, "the keeper gets the promise's own item");
        // SAFETY: the test passes a `&[u8]` as the context.
        let bytes = unsafe { *(context as *const &[u8]) };
        let data = corefoundation::collections::new_data(bytes.to_vec());
        // SAFETY: the handle and flavour the keeper was given.
        let rc = unsafe { PasteboardPutItemFlavor(pb, item, flavor, data, 0) };
        // SAFETY: made above.
        unsafe { corefoundation::api::CFRelease(data) };
        rc
    }

    unsafe extern "C" fn failing_keeper(
        _pb: *const c_void,
        _item: usize,
        _flavor: CFTypeRef,
        _context: *mut c_void,
    ) -> i32 {
        status::PARAM_ERR
    }

    /// Qt drops its clipboard when it sees `kPasteboardModified`, so the bytes a
    /// keeper puts must not read as a new copy.
    #[test]
    fn a_kept_promise_reads_back_without_a_change() {
        let pb = private_board("promise-kept");
        let payload: &[u8] = b"promised";
        let utf8 = string("public.utf8-plain-text");
        let html = string("public.html");
        // SAFETY: a live handle, objects this test made, and a context that
        // outlives every keeper call.
        unsafe {
            PasteboardSetPromiseKeeper(
                pb,
                Some(putting_keeper),
                (&raw const payload) as *mut c_void,
            );
            PasteboardClear(pb);
            for flavor in [utf8, html] {
                let rc = PasteboardPutItemFlavor(pb, 0x1234, flavor, std::ptr::null(), 0);
                assert_eq!(rc, status::NO_ERR);
            }
            let mut flags = 0u32;
            PasteboardGetItemFlavorFlags(pb, ITEM, utf8, &raw mut flags);
            assert_eq!(flags, flavor_flags::PROMISED);
            // Another handle, since a put marks its own handle as having seen it.
            let observer = private_board("promise-kept");
            PasteboardSynchronize(observer);

            let mut out: CFTypeRef = std::ptr::null();
            assert_eq!(
                PasteboardCopyItemFlavorData(pb, ITEM, utf8, &raw mut out),
                status::NO_ERR
            );
            let bytes = corefoundation::collections::data(out).expect("the kept bytes");
            assert_eq!(bytes.as_slice(), payload);
            corefoundation::api::CFRelease(out);
            assert_eq!(PasteboardResolvePromises(pb), status::NO_ERR);
            PasteboardGetItemFlavorFlags(pb, ITEM, html, &raw mut flags);
            assert_eq!(flags, 0, "resolving kept the other promise too");
            assert_eq!(PasteboardSynchronize(observer) & sync_flags::MODIFIED, 0);
        }
    }

    #[test]
    fn promised_text_lists_conversions_without_calling_the_keeper() {
        let owner = private_board("promised-text");
        let reader = private_board("promised-text");
        let utf8 = string("public.utf8-plain-text");
        let utf16 = string("public.utf16-plain-text");
        let payload: &[u8] = b"abc";
        // SAFETY: the payload lives through all keeper calls.
        unsafe {
            PasteboardClear(owner);
            PasteboardSetPromiseKeeper(
                owner,
                Some(putting_keeper),
                (&raw const payload) as *mut c_void,
            );
            PasteboardPutItemFlavor(owner, 0x1234, utf8, std::ptr::null(), 0);
            let mut flavors = std::ptr::null();
            assert_eq!(
                PasteboardCopyItemFlavors(reader, ITEM, &raw mut flavors),
                status::NO_ERR
            );
            let listed = corefoundation::collections::array(flavors).unwrap();
            assert!(listed.values.iter().any(|&ty| text(ty) == text(utf16)));
            let mut flags = 0;
            for (ty, expected) in [(utf16, 0), (utf8, flavor_flags::PROMISED)] {
                assert_eq!(
                    PasteboardGetItemFlavorFlags(reader, ITEM, ty, &raw mut flags),
                    status::NO_ERR
                );
                assert_eq!(flags, expected);
            }
            let mut data = std::ptr::null();
            assert_eq!(
                PasteboardCopyItemFlavorData(reader, ITEM, utf16, &raw mut data),
                status::NO_ERR
            );
            let expected: Vec<_> = "abc".encode_utf16().flat_map(u16::to_ne_bytes).collect();
            let bytes = corefoundation::collections::data(data).expect("translated UTF-16");
            assert_eq!(bytes.as_slice(), expected);
            for object in [data, flavors, utf16, utf8, reader, owner] {
                corefoundation::api::CFRelease(object);
            }
        }
    }

    #[test]
    fn a_promise_needs_a_keeper_and_reports_its_failure() {
        let pb = private_board("promise-failed");
        let utf8 = string("public.utf8-plain-text");
        // SAFETY: a live handle and objects this test made.
        unsafe {
            PasteboardClear(pb);
            assert_eq!(
                PasteboardPutItemFlavor(pb, ITEM, utf8, std::ptr::null(), 0),
                status::NO_PROMISE_KEEPER
            );
            PasteboardSetPromiseKeeper(pb, Some(failing_keeper), std::ptr::null_mut());
            PasteboardPutItemFlavor(pb, ITEM, utf8, std::ptr::null(), 0);
            let mut out: CFTypeRef = std::ptr::null();
            assert_eq!(
                PasteboardCopyItemFlavorData(pb, ITEM, utf8, &raw mut out),
                status::PARAM_ERR
            );
            PasteboardClear(pb);
            assert_eq!(
                PasteboardResolvePromises(pb),
                status::NO_ERR,
                "clearing withdrew the promise"
            );
        }
    }

    /// Qt's keeper has nothing to put for the `public.file-url` it promises of a
    /// URL that is not a file's.
    unsafe extern "C" fn no_file_url_keeper(
        pb: *const c_void,
        item: usize,
        flavor: CFTypeRef,
        context: *mut c_void,
    ) -> i32 {
        // SAFETY: the arguments the keeper was given.
        unsafe {
            if text(flavor).as_deref() == Some(b"public.file-url") {
                return status::PARAM_ERR;
            }
            putting_keeper(pb, item, flavor, context)
        }
    }

    #[test]
    fn a_failed_promise_is_withdrawn_and_the_next_still_kept() {
        let pb = private_board("promise-order");
        let payload: &[u8] = b"kept";
        // SAFETY: a live handle, objects this test made, and a context that
        // outlives every keeper call.
        unsafe {
            let context = (&raw const payload) as *mut c_void;
            PasteboardSetPromiseKeeper(pb, Some(no_file_url_keeper), context);
            PasteboardClear(pb);
            for flavor in ["public.file-url", "public.html"] {
                PasteboardPutItemFlavor(pb, 0x1234, string(flavor), std::ptr::null(), 0);
            }
            assert_eq!(PasteboardResolvePromises(pb), status::PARAM_ERR);
            let board = &board_of(pb).expect("the handle just created").board;
            let html = crate::pasteboard::flavor_data(board, b"public.html");
            assert_eq!(html.as_deref(), Some(payload));
            assert_eq!(PasteboardResolvePromises(pb), status::NO_ERR);
        }
    }

    #[test]
    fn text_promised_on_the_clipboard_reaches_the_desktop_on_a_pump() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        crate::bootstrap();
        if !sdl3::may_pump() || !sdl3::video::init_video() {
            return;
        }
        let utf16: Vec<u8> = "promised"
            .encode_utf16()
            .flat_map(u16::to_ne_bytes)
            .collect();
        let payload = utf16.as_slice();
        let mut pb: *const c_void = std::ptr::null();
        // SAFETY: a live out-parameter, objects this test made, and a context
        // that outlives every keeper call.
        unsafe {
            PasteboardCreate(std::ptr::null(), &raw mut pb);
            let context = (&raw const payload) as *mut c_void;
            PasteboardSetPromiseKeeper(pb, Some(putting_keeper), context);
            PasteboardClear(pb);
            let flavor = string("public.utf16-plain-text");
            PasteboardPutItemFlavor(pb, 0x1234, flavor, std::ptr::null(), 0);
        }
        publish_pending();
        assert_eq!(paste(TEXT).as_deref(), Some(&b"promised"[..]));
    }

    const UTF8: &str = "public.utf8-plain-text";
    const UTF16: &str = "public.utf16-plain-text";
    const HTML: &str = "public.html";
    const PNG: &str = "public.png";

    /// What [`counting_keeper`] does, and how often it has finished.
    struct Kept {
        during: Box<dyn Fn(*const c_void) + Sync>,
        result: i32,
        calls: AtomicUsize,
    }

    impl Kept {
        /// Keeps a promise after running `during` with the keeper's handle.
        fn after(during: impl Fn(*const c_void) + Sync + 'static) -> Self {
            Self {
                during: Box::new(during),
                result: status::NO_ERR,
                calls: AtomicUsize::new(0),
            }
        }
    }

    unsafe extern "C" fn counting_keeper(
        pb: *const c_void,
        item: usize,
        flavor: CFTypeRef,
        context: *mut c_void,
    ) -> i32 {
        let payload: &[u8] = b"kept";
        // SAFETY: the test passes a live `Kept`, and the keeper's own arguments.
        unsafe {
            let kept = &*(context as *const Kept);
            (kept.during)(pb);
            putting_keeper(pb, item, flavor, (&raw const payload) as *mut c_void);
            kept.calls.fetch_add(1, SeqCst);
            kept.result
        }
    }

    fn promise(pb: *const c_void, flavor: &str) {
        // SAFETY: a live handle and a string this test made.
        let rc =
            unsafe { PasteboardPutItemFlavor(pb, 0x1234, string(flavor), std::ptr::null(), 0) };
        assert_eq!(rc, status::NO_ERR);
    }

    fn promise_all(pb: *const c_void, kept: &Kept, flavors: &[&str]) {
        // SAFETY: a live handle, and a context that outlives every keeper call.
        unsafe {
            let context = (&raw const *kept) as *mut c_void;
            PasteboardSetPromiseKeeper(pb, Some(counting_keeper), context);
            PasteboardClear(pb);
        }
        for flavor in flavors {
            promise(pb, flavor);
        }
    }

    /// The clipboard, or `None` where SDL has no video to hold one, or a child
    /// process runs the test.
    fn clipboard() -> Option<*const c_void> {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return None;
        }
        crate::bootstrap();
        if !sdl3::may_pump() || !sdl3::video::init_video() {
            return None;
        }
        let mut pb: *const c_void = std::ptr::null();
        // SAFETY: a live out-parameter; a null name is the clipboard.
        unsafe { PasteboardCreate(std::ptr::null(), &raw mut pb) };
        Some(pb)
    }

    /// Send a method that takes and answers one object.
    fn ask(receiver: Id, method: &str, argument: CFTypeRef) -> CFTypeRef {
        // SAFETY: the signature of every method the tests name.
        unsafe { objc::msg_send!(receiver, sel(method), argument as Id => Id; Id) as CFTypeRef }
    }

    /// The `NSPasteboard` of a [`private_board`], with `flavors` promised on it.
    fn promised_board(which: &str, kept: &Kept, flavors: &[&str]) -> Id {
        promise_all(private_board(which), kept, flavors);
        let class = objc::class::ptr(objc::class::lookup(c"NSPasteboard").unwrap()) as Id;
        let name = string(&format!("rosemary.test.{which}"));
        ask(class, "pasteboardWithName:", name) as Id
    }

    fn first_item(board: Id) -> Id {
        // SAFETY: `-pasteboardItems` answers an array.
        unsafe {
            let items = objc::msg_send!(board, sel("pasteboardItems"); Id) as CFTypeRef;
            corefoundation::collections::array(items).unwrap().values[0] as Id
        }
    }

    /// `-stringForType:` on a board or an item.
    fn string_of(from: Id, ty: &str) -> Option<Vec<u8>> {
        // SAFETY: a string or nil.
        unsafe { text(ask(from, "stringForType:", string(ty))) }
    }

    /// `-dataForType:` on a board or an item.
    fn data_of(from: Id, ty: &str) -> Option<Vec<u8>> {
        // SAFETY: a data object or nil.
        unsafe { corefoundation::collections::data(ask(from, "dataForType:", string(ty))) }.cloned()
    }

    fn strings_in(array: Id) -> Vec<Option<Vec<u8>>> {
        // SAFETY: an array of strings.
        unsafe {
            let array = corefoundation::collections::array(array as CFTypeRef).unwrap();
            array.values.iter().map(|&s| text(s)).collect()
        }
    }

    fn array_of(value: CFTypeRef) -> CFTypeRef {
        let policy = corefoundation::callbacks::Policy::from_type_callbacks();
        corefoundation::collections::new_array(&[value], policy, false)
    }

    fn string_class() -> Id {
        array_of(objc::class::ptr(objc::class::lookup(c"NSString").unwrap()) as CFTypeRef) as Id
    }

    #[test]
    fn a_board_keeps_promises_for_reads_without_a_change() {
        let kept = Kept::after(|_| {});
        let board = promised_board("read-string", &kept, &[UTF8, HTML]);
        let count = change_count_of(b"rosemary.test.read-string");
        let read = string_of(board, "NSStringPboardType");
        assert_eq!(read.as_deref(), Some(&b"kept"[..]));
        assert_eq!(data_of(board, HTML).as_deref(), Some(&b"kept"[..]));
        assert_eq!(change_count_of(b"rosemary.test.read-string"), count);
    }

    #[test]
    fn a_board_keeps_promised_text_when_strings_are_read_from_it() {
        let kept = Kept::after(|_| {});
        let board = promised_board("read-objects", &kept, &[UTF8]);
        let read = sel("readObjectsForClasses:options:");
        let nil: Id = std::ptr::null_mut();
        // SAFETY: the method's signature.
        let read = unsafe { objc::msg_send!(board, read, string_class() => Id, nil => Id; Id) };
        assert_eq!(strings_in(read), [Some(b"kept".to_vec())]);
    }

    #[test]
    fn an_item_keeps_its_boards_promises() {
        let kept = Kept::after(|_| {});
        let board = promised_board("read-item", &kept, &[UTF8, HTML]);
        let item = first_item(board);
        assert_eq!(string_of(item, UTF8).as_deref(), Some(&b"kept"[..]));
        assert_eq!(data_of(item, HTML).as_deref(), Some(&b"kept"[..]));
    }

    #[test]
    fn an_item_of_older_contents_keeps_no_promise() {
        let kept = Kept::after(|_| {});
        let board = promised_board("read-old-item", &kept, &[UTF8]);
        let item = first_item(board);
        promised_board("read-old-item", &kept, &[UTF8]);
        assert_eq!(string_of(item, UTF8), None);
        assert_eq!(kept.calls.load(SeqCst), 0);
    }

    #[test]
    fn promised_utf16_is_listed_as_text_without_asking_the_keeper() {
        let kept = Kept::after(|_| {});
        let board = promised_board("list-text", &kept, &[UTF16]);
        let utf8 = Some(UTF8.as_bytes().to_vec());
        for from in [board, first_item(board)] {
            // SAFETY: the method's signature.
            let types = unsafe { objc::msg_send!(from, sel("types"); Id) };
            assert!(strings_in(types).contains(&utf8));
            let found = ask(from, "availableTypeFromArray:", array_of(string(UTF8)));
            // SAFETY: a string or nil.
            assert_eq!(unsafe { text(found) }, utf8);
        }
        let can_read = sel("canReadObjectForClasses:options:");
        let nil: Id = std::ptr::null_mut();
        // SAFETY: the method's signature.
        let can_read =
            unsafe { objc::msg_send!(board, can_read, string_class() => Id, nil => Id; u8) };
        assert_eq!(can_read, 1);
        assert_eq!(kept.calls.load(SeqCst), 0);
    }

    #[test]
    fn text_and_web_views_are_handed_promised_flavours() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|_| {});
        promise_all(pb, &kept, &[UTF8, HTML]);
        let count = change_count_of(CLIPBOARD);
        let bytes = Some(b"kept".to_vec());
        assert_eq!(crate::pasteboard::general_text(), bytes);
        assert_eq!(
            crate::pasteboard::general_text_and_html(),
            (Some(count), bytes.clone(), bytes)
        );
    }

    #[test]
    fn a_web_view_is_told_to_ask_again_while_a_keeper_is_busy() {
        use crate::pasteboard::general_text_and_html;
        let Some(pb) = clipboard() else { return };
        let stored = Some(b"stored".to_vec());
        let during = stored.clone();
        let kept = Kept::after(move |_| {
            assert_eq!(general_text_and_html(), (None, during.clone(), None));
        });
        promise_all(pb, &kept, &[PNG]);
        put_flavor(CLIPBOARD, UTF8.as_bytes(), b"stored".to_vec());
        promise(pb, HTML);
        let count = change_count_of(CLIPBOARD);
        assert!(flavor_data(CLIPBOARD, PNG.as_bytes()).is_some());

        let kept = Kept::after(|_| {});
        // SAFETY: a live handle, and a context that outlives every keeper call.
        unsafe {
            let context = (&raw const kept) as *mut c_void;
            PasteboardSetPromiseKeeper(pb, Some(counting_keeper), context);
        }
        let html = Some(b"kept".to_vec());
        assert_eq!(general_text_and_html(), (Some(count), stored, html));
    }

    #[test]
    fn a_clipboard_promise_is_kept_only_when_the_desktop_pastes_it() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|_| {});
        promise_all(pb, &kept, &[UTF8, PNG]);
        publish_pending();
        let count = change_count_of(CLIPBOARD);
        assert_eq!(kept.calls.load(SeqCst), 0, "offering asks no keeper");
        for _ in 0..2 {
            assert_eq!(paste(TEXT).as_deref(), Some(&b"kept"[..]));
        }
        assert_eq!(kept.calls.load(SeqCst), 1, "one call for one flavour");
        assert_eq!(paste("image/png").as_deref(), Some(&b"kept"[..]));
        assert_eq!(change_count_of(CLIPBOARD), count);
    }

    #[test]
    fn stored_data_does_not_wait_for_an_outstanding_promise() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|_| {});
        promise_all(pb, &kept, &[PNG]);
        put_flavor(CLIPBOARD, UTF8.as_bytes(), b"stored".to_vec());
        assert_eq!(paste(TEXT).as_deref(), Some(&b"stored"[..]));
        assert_eq!(paste("image/png"), None);
        publish_pending();
        assert_eq!(paste("image/png").as_deref(), Some(&b"kept"[..]));
    }

    #[test]
    fn a_newer_desktop_copy_withdraws_a_pending_offer() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|_| {});
        promise_all(pb, &kept, &[PNG]);
        assert!(sdl3::clipboard::set_text(b"theirs"));
        publish_pending();
        assert!(!sdl3::clipboard::owned());
        assert_eq!(sdl3::clipboard::text().as_deref(), Some(&b"theirs"[..]));
    }

    #[test]
    fn kept_text_another_program_takes_over_is_no_new_copy() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|_| {});
        promise_all(pb, &kept, &[UTF8, PNG]);
        publish_pending();
        let count = change_count_of(CLIPBOARD);
        let taken = paste(TEXT).expect("the kept text");
        assert!(sdl3::clipboard::set_text(&taken));
        assert_eq!(change_count_of(CLIPBOARD), count);
    }

    #[test]
    fn a_failing_keeper_gives_the_desktop_nothing() {
        let Some(pb) = clipboard() else { return };
        let mut kept = Kept::after(|_| {});
        kept.result = status::PARAM_ERR;
        promise_all(pb, &kept, &[PNG]);
        publish_pending();
        assert_eq!(paste("image/png"), None);
        assert_eq!(kept.calls.load(SeqCst), 1);
    }

    #[test]
    fn a_keeper_that_pumps_leaves_the_offer_being_pasted() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|_| {
            put_flavor(CLIPBOARD, UTF8.as_bytes(), b"another".to_vec());
            publish_pending();
            assert_eq!(sdl3::clipboard::has_text(), Some(false));
        });
        promise_all(pb, &kept, &[PNG]);
        publish_pending();
        assert_eq!(paste("image/png").as_deref(), Some(&b"kept"[..]));
        publish_pending();
        assert_eq!(paste(TEXT).as_deref(), Some(&b"another"[..]));
    }

    #[test]
    fn a_keeper_that_pumps_during_a_local_read_leaves_the_offer() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|pb| {
            promise(pb, UTF8);
            publish_pending();
            assert_eq!(sdl3::clipboard::has_text(), Some(false));
        });
        promise_all(pb, &kept, &[PNG]);
        publish_pending();
        let read = flavor_data(CLIPBOARD, PNG.as_bytes());
        assert_eq!(read.as_deref(), Some(&b"kept"[..]));
        publish_pending();
        assert_eq!(sdl3::clipboard::has_text(), Some(true));
    }

    #[test]
    fn a_nested_paste_gets_stored_data_but_no_promise() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|_| {
            assert_eq!(paste(TEXT).as_deref(), Some(&b"stored"[..]));
            let asked = Instant::now();
            assert_eq!(paste("text/html"), None);
            assert!(asked.elapsed() < READ_WAIT, "it waited for itself");
        });
        promise_all(pb, &kept, &[HTML, PNG]);
        put_flavor(CLIPBOARD, UTF8.as_bytes(), b"stored".to_vec());
        publish_pending();
        assert_eq!(paste("image/png").as_deref(), Some(&b"kept"[..]));
        assert_eq!(kept.calls.load(SeqCst), 1);
    }

    #[test]
    fn a_keeper_that_clears_the_board_withdraws_the_offer_only_afterwards() {
        let Some(pb) = clipboard() else { return };
        let kept = Kept::after(|pb| {
            // SAFETY: the keeper's own live handle.
            unsafe { PasteboardClear(pb) };
            assert!(sdl3::clipboard::owned(), "SDL is still reading the offer");
        });
        promise_all(pb, &kept, &[HTML, PNG]);
        publish_pending();
        assert_eq!(paste("text/html").as_deref(), Some(&b"kept"[..]));
        publish_pending();
        assert_eq!(paste("text/html").as_deref(), Some(&b"kept"[..]));
        assert_eq!(paste("image/png"), None, "the keeper's clear withdrew it");
        assert_eq!(kept.calls.load(SeqCst), 1);
    }

    /// Long enough for any step of a test that does not hang.
    const STEP: Duration = Duration::from_secs(5);

    /// Run `second` while another thread's read of a promise is in its keeper,
    /// which finishes once `may_finish`. That read gets the promise, from the
    /// keeper's one call.
    fn while_keeping<T>(
        pb: *const c_void,
        may_finish: impl Fn() -> bool + Sync + 'static,
        second: impl FnOnce(&Kept) -> T,
    ) -> T {
        let name = board_of(pb).unwrap().board.clone();
        let (started, running) = channel();
        let kept = Kept::after(move |_| {
            started.send(()).unwrap();
            let deadline = Instant::now() + STEP;
            while !may_finish() && Instant::now() < deadline {
                std::thread::yield_now();
            }
        });
        promise_all(pb, &kept, &[HTML]);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| flavor_data(&name, HTML.as_bytes()));
            running.recv_timeout(STEP).expect("the keeper runs");
            let second = second(&kept);
            assert_eq!(first.join().unwrap().as_deref(), Some(&b"kept"[..]));
            assert_eq!(kept.calls.load(SeqCst), 1);
            second
        })
    }

    /// Whether a second thread is about to wait for `pb`'s keeper: the table, the
    /// keeping thread and that one each hold the handle's state.
    fn another_waits(pb: *const c_void) -> impl Fn() -> bool + Sync + 'static {
        let state = Arc::downgrade(&board_of(pb).unwrap());
        move || state.strong_count() >= 3
    }

    #[test]
    fn a_read_the_keeper_waits_for_gets_nothing_and_leaves_the_promise() {
        static ANSWERED: AtomicBool = AtomicBool::new(false);
        let name = b"rosemary.test.keeper-waits";
        let answered = || ANSWERED.load(SeqCst);
        while_keeping(private_board("keeper-waits"), answered, |_| {
            assert_eq!(flavor_data(name, HTML.as_bytes()), None);
            assert!(crate::pasteboard::promise_for(name, HTML.as_bytes()).is_some());
            ANSWERED.store(true, SeqCst);
        });
    }

    #[test]
    fn two_readers_of_one_promise_both_get_it_from_one_call() {
        let pb = private_board("two-readers");
        let name = b"rosemary.test.two-readers";
        let (count, second) = while_keeping(pb, another_waits(pb), |_| {
            (change_count_of(name), flavor_data(name, HTML.as_bytes()))
        });
        assert_eq!(second.as_deref(), Some(&b"kept"[..]));
        assert_eq!(change_count_of(name), count);
    }

    #[test]
    fn the_last_release_waits_for_a_keeper_running_elsewhere() {
        let pb = private_board("release-waits");
        let finished = while_keeping(pb, another_waits(pb), |kept| {
            // SAFETY: the test's own reference, and its last.
            unsafe { corefoundation::api::CFRelease(pb) };
            kept.calls.load(SeqCst)
        });
        assert_eq!(finished, 1, "the guest may free the context now");
    }
}
