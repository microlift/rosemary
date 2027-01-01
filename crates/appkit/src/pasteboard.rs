use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use corefoundation::api;
use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections;
use corefoundation::string::{encoding, stream_encoding};
use corefoundation::uti;
use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};
use crate::pasteboard_manager::CLIPBOARD_NAME;

/// `NSGeneralPboard`'s value, so `+generalPasteboard` and
/// `+pasteboardWithName:NSGeneralPboard` are one board, as on a Mac.
const GENERAL: &str = "Apple CFPasteboard general";
pub(crate) const STRING: &str = "public.utf8-plain-text";
/// `NSStringPboardType`, the name [`STRING`] had before UTIs.
const LEGACY_STRING: &str = "NSStringPboardType";
/// UTF-16 in native byte order, with an optional byte-order mark.
const UTF16_STRING: &str = "public.utf16-plain-text";
/// UTF-16 with a byte-order mark, or big-endian without one.
const UTF16_EXTERNAL_STRING: &str = "public.utf16-external-plain-text";
/// The plain-text flavours, each readable from whichever one a board holds.
const TEXT_FLAVORS: [&str; 4] = [STRING, LEGACY_STRING, UTF16_STRING, UTF16_EXTERNAL_STRING];
/// Text in no stated encoding, so no translation of [`TEXT_FLAVORS`].
const PLAIN_STRING: &str = "public.plain-text";
const BYTE_ORDER_MARK: u16 = 0xFEFF;

fn is_text(ty: &[u8]) -> bool {
    TEXT_FLAVORS.iter().any(|text| text.as_bytes() == ty)
}

fn is_utf16(ty: &[u8]) -> bool {
    ty == UTF16_STRING.as_bytes() || ty == UTF16_EXTERNAL_STRING.as_bytes()
}

/// A UTF-16 flavour's code units, or `None` for an odd number of bytes.
fn utf16_units(ty: &[u8], bytes: &[u8]) -> Option<Vec<u16>> {
    let (order, mark) = stream_encoding(bytes, encoding::UTF16);
    let unmarked_external = mark == 0 && ty == UTF16_EXTERNAL_STRING.as_bytes();
    let unit = if unmarked_external || order == encoding::UTF16_BE {
        u16::from_be_bytes
    } else {
        u16::from_le_bytes
    };
    let (units, []) = bytes[mark..].as_chunks::<2>() else {
        return None;
    };
    Some(units.iter().map(|&pair| unit(pair)).collect())
}

/// UTF-16 code units as a UTF-16 flavour's bytes: native order, marked for the
/// external flavour so that it is not read as big-endian.
fn utf16_bytes(ty: &[u8], units: impl IntoIterator<Item = u16>) -> Vec<u8> {
    let mark = (ty == UTF16_EXTERNAL_STRING.as_bytes()).then_some(BYTE_ORDER_MARK);
    mark.into_iter()
        .chain(units)
        .flat_map(u16::to_ne_bytes)
        .collect()
}

/// A text flavour's bytes as UTF-8, or `None` for malformed UTF-16.
fn decode_text(ty: &[u8], bytes: &[u8]) -> Option<Vec<u8>> {
    if !is_utf16(ty) {
        return Some(bytes.to_vec());
    }
    let text = String::from_utf16(&utf16_units(ty, bytes)?).ok()?;
    Some(text.into_bytes())
}

/// UTF-8 text as a text flavour's bytes, or `None` for text that is not UTF-8.
fn encode_text(ty: &[u8], text: &[u8]) -> Option<Vec<u8>> {
    if !is_utf16(ty) {
        return Some(text.to_vec());
    }
    Some(utf16_bytes(
        ty,
        std::str::from_utf8(text).ok()?.encode_utf16(),
    ))
}

/// A string object as a text flavour's bytes. A UTF-16 flavour takes the code
/// units as they are, unpaired surrogates included.
fn string_bytes(ty: &[u8], string: Id) -> Vec<u8> {
    if !is_utf16(ty) {
        return type_bytes(string);
    }
    // SAFETY: a string or nil supplied by the guest.
    utf16_bytes(ty, unsafe { foundation::string::utf16(string) })
}

/// A text flavour's bytes as a new string object, or `None` for an odd number
/// of UTF-16 bytes. UTF-16 is kept as it is, as an `NSString` keeps it.
fn text_string(ty: &[u8], bytes: &[u8]) -> Option<CFTypeRef> {
    if !is_utf16(ty) {
        return Some(corefoundation::string::from_bytes(bytes, false));
    }
    Some(corefoundation::string::from_utf16(&utf16_units(ty, bytes)?))
}

fn stored<'a>(entries: &'a [Entry], ty: &[u8]) -> Option<&'a Vec<u8>> {
    entries.iter().find(|entry| entry.ty == ty)?.data.as_ref()
}

/// An item's plain text as UTF-8, from the first text flavour that has some.
fn plain_text(entries: &[Entry]) -> Option<Vec<u8>> {
    TEXT_FLAVORS
        .iter()
        .find_map(|ty| decode_text(ty.as_bytes(), stored(entries, ty.as_bytes())?))
}

/// One flavour's bytes, translating a text flavour the item does not store
/// from the text it does.
fn read_flavor(entries: &[Entry], ty: &[u8]) -> Option<Vec<u8>> {
    if let Some(bytes) = stored(entries, ty) {
        return Some(bytes.clone());
    }
    if !is_text(ty) {
        return None;
    }
    encode_text(ty, &plain_text(entries)?)
}

pub(crate) enum FlavorSource {
    Stored,
    Promised,
    Translated,
    PendingTranslation,
}

const TEXT_CONVERSIONS: [&str; 3] = [STRING, UTF16_STRING, UTF16_EXTERNAL_STRING];

fn text_conversion(entries: &[Entry], promises: &[Promise]) -> Option<FlavorSource> {
    if plain_text(entries).is_some_and(|text| std::str::from_utf8(&text).is_ok()) {
        return Some(FlavorSource::Translated);
    }
    promises
        .iter()
        .any(|(source, _)| is_text(source))
        .then_some(FlavorSource::PendingTranslation)
}

/// Carbon also advertises conversions to UTF-16.
fn listed_flavors(entries: &[Entry], promises: &[Promise]) -> Vec<Vec<u8>> {
    let mut listed: Vec<Vec<u8>> = entries.iter().map(|entry| entry.ty.clone()).collect();
    if text_conversion(entries, promises).is_some() {
        for ty in TEXT_CONVERSIONS {
            if !listed.iter().any(|have| have == ty.as_bytes()) {
                listed.push(ty.as_bytes().to_vec());
            }
        }
    }
    listed
}

// NSPasteboard includes the old names alongside the UTIs. Its items only list UTIs.
const TEXT_ALIASES: [(&str, &str); 3] = [
    (STRING, LEGACY_STRING),
    (UTF16_STRING, "CorePasteboardFlavorType 0x75747874"),
    (UTF16_EXTERNAL_STRING, "CorePasteboardFlavorType 0x75743136"),
];

fn board_uti(name: Id) -> Vec<u8> {
    let ty = type_bytes(name);
    TEXT_ALIASES
        .iter()
        .find(|(_, alias)| alias.as_bytes() == ty)
        .map_or(ty, |(uti, _)| uti.as_bytes().to_vec())
}

fn item_utis(entries: &[Entry], promises: &[Promise]) -> Vec<Vec<u8>> {
    let mut types: Vec<_> = entries
        .iter()
        .filter(|entry| entry.ty != LEGACY_STRING.as_bytes())
        .map(|entry| entry.ty.clone())
        .collect();
    let has_text = plain_text(entries).is_some() || promises.iter().any(|(ty, _)| is_text(ty));
    // AppKit offers UTF-8 for convertible text, but only stored UTF-16 variants.
    if !types.iter().any(|ty| ty == STRING.as_bytes()) && has_text {
        types.push(STRING.as_bytes().to_vec());
    }
    types
}

fn board_types(entries: &[Entry], promises: &[Promise]) -> Vec<Vec<u8>> {
    let mut types = Vec::new();
    for ty in item_utis(entries, promises) {
        let alias = TEXT_ALIASES.iter().find(|(uti, _)| uti.as_bytes() == ty);
        types.push(ty);
        if let Some((_, name)) = alias {
            types.push(name.as_bytes().to_vec());
        }
    }
    types
}

/// A flavour promised through the Pasteboard Manager, with the `PasteboardRef`
/// and item identifier that promised it.
pub(crate) type Promise = (Vec<u8>, (usize, usize));

#[derive(Default)]
struct Entry {
    ty: Vec<u8>,
    data: Option<Vec<u8>>,
    property_list: usize,
}

impl Clone for Entry {
    fn clone(&self) -> Self {
        objc::arc::retain(self.property_list as Id);
        Self {
            ty: self.ty.clone(),
            data: self.data.clone(),
            property_list: self.property_list,
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        objc::arc::release(self.property_list as Id);
    }
}

struct Board {
    object: usize,
    change_count: isize,
    /// The first item's entries, which the declare-and-set API writes to.
    entries: Vec<Entry>,
    /// Every later item `-writeObjects:` wrote.
    more_items: Vec<Vec<Entry>>,
    /// The desktop clipboard's text as of the last sync or push, so that only a
    /// change made since then counts as another application's copy.
    desktop_text: Option<Vec<u8>>,
    /// The first item's promised flavours.
    promises: Vec<Promise>,
}

#[derive(Default)]
struct Boards {
    boards: Vec<(Vec<u8>, Board)>,
    next_unique: usize,
}

fn boards() -> &'static Mutex<Boards> {
    static BOARDS: OnceLock<Mutex<Boards>> = OnceLock::new();
    BOARDS.get_or_init(Default::default)
}

fn class() -> &'static objc::class::Class {
    objc::class::lookup(c"NSPasteboard").expect("declared before its methods")
}

fn make_board() -> Board {
    let object = objc::object::create_instance(class(), 0);
    // Named pasteboards outlive every temporary autorelease pool.  The table
    // owns this reference for as long as the board is registered.
    objc::arc::retain(object);
    Board {
        object: object as usize,
        change_count: 0,
        entries: Vec::new(),
        more_items: Vec::new(),
        desktop_text: None,
        promises: Vec::new(),
    }
}

fn board_mut(all: &mut Boards, receiver: Id) -> Option<&mut Board> {
    all.boards
        .iter_mut()
        .find_map(|(_, board)| ((board.object as Id) == receiver).then_some(board))
}

fn is_general(all: &Boards, receiver: Id) -> bool {
    all.boards
        .iter()
        .any(|(name, board)| name == GENERAL.as_bytes() && board.object as Id == receiver)
}

/// Pull a text change made by another desktop application into the general
/// board before answering a read. SDL is the authority for that one board;
/// named boards remain process-local AppKit objects.
// FIXME (ACCURACY): old text that reappears after our clear (a clipboard
// manager refilling it, or Wayland while we lack focus) reads as a new copy,
// and on Wayland the same text copied again elsewhere is missed.
// FIXME (ACCURACY): a copy made elsewhere without text, such as an image, goes
// unnoticed, and is replaced by a promise still waiting to be offered.
fn sync_system_text(board: &mut Board) {
    if sdl3::clipboard::owned() || sdl3::clipboard::has_text() != Some(true) {
        return;
    }
    let Some(text) = sdl3::clipboard::text() else {
        return;
    };
    if board.desktop_text.as_ref() == Some(&text) {
        return;
    }
    clear(board);
    UNPUBLISHED.store(false, Ordering::Release);
    board.entries.push(Entry {
        ty: STRING.as_bytes().to_vec(),
        data: Some(text.clone()),
        property_list: 0,
    });
    board.desktop_text = Some(text);
}

/// Set when the general board has contents the desktop is yet to be offered, for
/// [`publish_pending`].
static UNPUBLISHED: AtomicBool = AtomicBool::new(false);

fn publish_later() {
    UNPUBLISHED.store(true, Ordering::Release);
    crate::event::add_pump_hook(publish_pending);
}

/// Whether other programs paste a flavour as plain text.
fn pastes_as_text(ty: &[u8]) -> bool {
    is_text(ty) || ty == PLAIN_STRING.as_bytes()
}

/// The first item's flavours that have a MIME type, its text as UTF-8: those it
/// stores, and those in `promises`, which have no data. Promised ones must be
/// offered with the boards unlocked, since a backend that reads an offer at once
/// calls the keeper.
// FIXME (ACCURACY): later items are not offered, so of several files or strings
// copied, another program pastes only the first.
fn offered(entries: &[Entry], promises: &[Promise]) -> Vec<(String, Entry)> {
    let text = Entry {
        ty: STRING.into(),
        data: plain_text(entries),
        property_list: 0,
    };
    let others = entries.iter().filter(|entry| !is_text(&entry.ty));
    let others = others.filter_map(|entry| {
        let ty = std::str::from_utf8(&entry.ty).ok()?;
        Some((uti::tag_for(ty, uti::MIME_TYPE)?, entry.clone()))
    });
    std::iter::once((sdl3::clipboard::TEXT.to_string(), text))
        .chain(others)
        .filter(|(_, Entry { ty, data, .. })| match data {
            // Much of what pastes text would cut it short at a NUL.
            Some(data) => !pastes_as_text(ty) || !data.contains(&0),
            None => promises
                .iter()
                .any(|(promised, _)| promised == ty || is_text(promised) && is_text(ty)),
        })
        .collect()
}

fn offer_to_desktop(flavors: Vec<(String, Entry)>) -> bool {
    if let [(mime, text)] = &flavors[..]
        && mime == sdl3::clipboard::TEXT
        && let Some(text) = &text.data
    {
        return sdl3::clipboard::offer_text(text);
    }
    let types: Vec<String> = flavors.iter().map(|(mime, _)| mime.clone()).collect();
    let types: Vec<&str> = types.iter().map(String::as_str).collect();
    if cfg!(target_os = "macos") {
        store_text_at_exit();
    }
    sdl3::clipboard::offer(&types, move |wanted| {
        let (_, flavor) = flavors.iter().find(|(mime, _)| mime == wanted)?;
        let keep = || crate::pasteboard_manager::keep_for_desktop(&flavor.ty);
        flavor.data.clone().or_else(keep)
    })
}

/// Have text offered beside other types outlive this process, as text offered
/// alone does: SDL's Cocoa backend leaves those to be asked for, and nothing
/// answers once the process is gone.
// FIXME (ACCURACY): the other types, and promises not yet kept, are lost.
fn store_text_at_exit() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        extern "C" fn at_exit() {
            store_offered_text();
        }
        // SAFETY: a plain `extern "C"` function with no captures.
        unsafe { libc::atexit(at_exit) };
    });
}

/// Replace an offer the desktop still holds with the text it has, stored.
fn store_offered_text() {
    // `exit` may be called from a promise keeper or a signal handler, with the
    // offer in use or the lock held by this very thread.
    if sdl3::clipboard::serving() || !sdl3::clipboard::owned() {
        return;
    }
    let Ok(all) = boards().try_lock() else {
        return;
    };
    let clipboard = all.boards.iter().find(|(name, _)| name == CLIPBOARD);
    if let Some(text) = clipboard.and_then(|(_, board)| offered_text(&board.entries)) {
        sdl3::clipboard::set_text(&text);
    }
}

/// The text another program gets from what [`offered`] makes of an item.
fn offered_text(entries: &[Entry]) -> Option<Vec<u8>> {
    let flavors = offered(entries, &[]);
    let (_, text) = flavors
        .iter()
        .find(|(_, entry)| pastes_as_text(&entry.ty))?;
    text.data.clone()
}

/// Remember what text the desktop holds after an offer: after a refused one that
/// is not what was offered, and it is not a new copy from elsewhere. Text it took
/// is not read back, since a copy made elsewhere by then would pass for this one.
fn record_offer(board: &mut Board, took: bool) {
    if took {
        // None for text only promised, so that older text copied again is new.
        board.desktop_text = offered_text(&board.entries);
    } else {
        read_back(board);
    }
}

/// Take what text the desktop holds as seen. An offer of ours that another
/// thread made meanwhile has no text to read, and is not an empty clipboard.
fn read_back(board: &mut Board) {
    let text = sdl3::clipboard::text();
    if text.is_some() || !sdl3::clipboard::owned() {
        board.desktop_text = text;
    }
}

/// Offer the general board's stored flavours to the desktop, which pastes them
/// from this process for as long as it owns the clipboard.
///
/// Outstanding promises join them on the next pump: a program promises its
/// flavours one by one, and the boards are locked here.
fn publish(board: &mut Board) {
    if sdl3::clipboard::serving() {
        publish_later();
        return;
    }
    UNPUBLISHED.store(!board.promises.is_empty(), Ordering::Release);
    let flavors = offered(&board.entries, &[]);
    if !flavors.is_empty() {
        record_offer(board, offer_to_desktop(flavors));
    } else if board.promises.is_empty() && sdl3::clipboard::owned() {
        empty_desktop(board);
    }
}

pub(crate) fn publish_pending() {
    // A keeper that pumps must leave the offer it is answering in place.
    if !crate::pasteboard_manager::keeping()
        && let Some((change_count, flavors)) = take_pending_offer()
    {
        settle_offer(change_count, offer_to_desktop(flavors));
    }
}

/// What the desktop is yet to be offered, with the change count it is of.
fn take_pending_offer() -> Option<(isize, Vec<(String, Entry)>)> {
    if !UNPUBLISHED.load(Ordering::Acquire) {
        return None;
    }
    let receiver = named(CLIPBOARD);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    // A newer copy made elsewhere withdraws what was to be offered.
    let board = board_for_update(&mut all, receiver)?;
    if !UNPUBLISHED.swap(false, Ordering::AcqRel) {
        return None;
    }
    let flavors = offered(&board.entries, &board.promises);
    if flavors.is_empty() && sdl3::clipboard::owned() {
        empty_desktop(board);
    }
    (!flavors.is_empty()).then_some((board.change_count, flavors))
}

/// Record an offer made with the boards unlocked. If the board changed
/// meanwhile, the offer may have replaced a newer one, so offer again.
fn settle_offer(change_count: isize, took: bool) {
    let receiver = named(CLIPBOARD);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let Some(board) = board_mut(&mut all, receiver) else {
        return;
    };
    if board.change_count == change_count {
        record_offer(board, took);
        return;
    }
    // The virtual desktop and Cocoa can store text at once, which `owned` does not
    // cover: the next pump would leave it, and a read take it for a new copy.
    let stored = took && !sdl3::clipboard::owned();
    if stored && offered(&board.entries, &board.promises).is_empty() {
        empty_desktop(board);
    } else {
        read_back(board);
    }
    publish_later();
}

/// Empty the desktop clipboard, which can keep another program's text even so.
fn empty_desktop(board: &mut Board) {
    if sdl3::clipboard::serving() {
        publish_later();
        return;
    }
    UNPUBLISHED.store(false, Ordering::Release);
    sdl3::clipboard::set_text(b"");
    read_back(board);
}

// Import older desktop changes before adding a flavour, or the next read
// could mistake them for a new copy and discard the local write.
fn board_for_update(all: &mut Boards, receiver: Id) -> Option<&mut Board> {
    let general = is_general(all, receiver);
    let board = board_mut(all, receiver)?;
    if general {
        sync_system_text(board);
    }
    Some(board)
}

/// Store one flavour's bytes, replacing whatever that flavour held. A flavour
/// on the general board goes out to the desktop as well, so another
/// application can paste it.
///
/// Bytes for a promised flavour fulfil the promise: they are contents already
/// on the board and already offered, so the change count and the offer stay.
fn write_entry(receiver: Id, ty: &[u8], bytes: Vec<u8>) -> bool {
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, receiver);
    let Some(board) = board_for_update(&mut all, receiver) else {
        return false;
    };
    let entry = entry_mut(board, ty);
    objc::arc::release(entry.property_list as Id);
    entry.property_list = 0;
    entry.data = Some(bytes);
    let outstanding = board.promises.len();
    board.promises.retain(|(promised, _)| promised != ty);
    let fulfils = board.promises.len() != outstanding;
    if !fulfils {
        board.more_items.clear();
        board.change_count += 1;
    }
    if general && !fulfils {
        publish(board);
    } else if general
        && sdl3::clipboard::owned()
        && let Some(text) = offered_text(&board.entries)
    {
        // A clipboard manager that takes this text over makes no new copy.
        board.desktop_text = Some(text);
    }
    true
}

/// Empty a board, and the desktop clipboard with the general one.
fn clear_board(receiver: Id) -> isize {
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, receiver);
    board_mut(&mut all, receiver).map_or(0, |board| {
        let count = clear(board);
        if general {
            empty_desktop(board);
        }
        count
    })
}

/// The current plain text from the desktop-backed general pasteboard.
///
/// Text controls use this rather than reading SDL directly so text copied by
/// this process and text supplied by another desktop application behave the
/// same way.
pub(crate) fn general_text() -> Option<Vec<u8>> {
    crate::pasteboard_manager::keep_promise(CLIPBOARD, STRING.as_bytes());
    let receiver = named(GENERAL.as_bytes());
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let board = board_mut(&mut all, receiver)?;
    sync_system_text(board);
    plain_text(&board.entries)
}

const HTML: &str = "public.html";

/// The general pasteboard's plain text and HTML, with its change count: for a
/// toolkit that keeps a clipboard of its own and has to be handed ours.
///
/// The count is `None` if a promise of either could not be kept this time: it
/// stays on the board without a change, so a caller has to ask again.
pub fn general_text_and_html() -> (Option<isize>, Option<Vec<u8>>, Option<Vec<u8>>) {
    let count = change_count_of(CLIPBOARD);
    let text = flavor_data(CLIPBOARD, STRING.as_bytes());
    let html = flavor_data(CLIPBOARD, HTML.as_bytes());
    let unkept = [STRING, HTML]
        .iter()
        .any(|ty| promise_for(CLIPBOARD, ty.as_bytes()).is_some());
    ((!unkept).then_some(count), text, html)
}

/// Make the general pasteboard hold this text and HTML and nothing else, as
/// a copy in another toolkit does; its new change count.
pub fn set_general_text_and_html(text: Option<Vec<u8>>, html: Option<Vec<u8>>) -> isize {
    clear_named(CLIPBOARD);
    if let Some(text) = text {
        put_flavor(CLIPBOARD, STRING.as_bytes(), text);
    }
    if let Some(html) = html {
        put_flavor(CLIPBOARD, HTML.as_bytes(), html);
    }
    change_count_of(CLIPBOARD)
}

/// The board `PasteboardCreate(kPasteboardClipboard)` means.
///
/// The same board as `+[NSPasteboard generalPasteboard]`, because on a Mac the
/// two APIs are two vocabularies for one clipboard - a program that copies
/// through Cocoa and pastes through the Pasteboard Manager has to see its own
/// text. See [`crate::pasteboard_manager`].
pub(crate) const CLIPBOARD: &[u8] = GENERAL.as_bytes();

/// The flavour types a named board currently holds.
///
/// The general board is synchronised with the desktop's clipboard first, for the
/// reason [`sync_system_text`] gives: a read has to see what another application
/// copied.
pub(crate) fn flavors(name: &[u8]) -> Vec<Vec<u8>> {
    let general = name == CLIPBOARD;
    let receiver = named(name);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let Some(board) = board_mut(&mut all, receiver) else {
        return Vec::new();
    };
    if general {
        sync_system_text(board);
    }
    listed_flavors(&board.entries, &board.promises)
}

pub(crate) fn flavor_source(name: &[u8], ty: &[u8]) -> Option<FlavorSource> {
    let general = name == CLIPBOARD;
    let receiver = named(name);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let board = board_mut(&mut all, receiver)?;
    if general {
        sync_system_text(board);
    }
    if board.promises.iter().any(|(promised, _)| promised == ty) {
        return Some(FlavorSource::Promised);
    }
    if board.entries.iter().any(|entry| entry.ty == ty) {
        return Some(FlavorSource::Stored);
    }
    if !TEXT_CONVERSIONS.iter().any(|name| name.as_bytes() == ty) {
        return None;
    }
    text_conversion(&board.entries, &board.promises)
}

/// One flavour's bytes, or `None` for a flavour the board does not hold.
pub(crate) fn flavor_data(name: &[u8], ty: &[u8]) -> Option<Vec<u8>> {
    // Before the boards are locked, since the keeper writes to them.
    crate::pasteboard_manager::keep_promise(name, ty);
    let general = name == CLIPBOARD;
    let receiver = named(name);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let board = board_mut(&mut all, receiver)?;
    if general {
        sync_system_text(board);
    }
    read_flavor(&board.entries, ty)
}

/// Write one flavour, replacing whatever that flavour held.
pub(crate) fn put_flavor(name: &[u8], ty: &[u8], bytes: Vec<u8>) {
    write_entry(named(name), ty, bytes);
}

/// Promise one flavour of a named board's first item, to be written once the
/// promiser's keeper is asked for it.
// FIXME (ACCURACY): every item's promises land on the one item a board has, so
// the last promise of a flavour wins: copying several files pastes the last.
pub(crate) fn promise_flavor(name: &[u8], ty: &[u8], promiser: (usize, usize)) {
    let receiver = named(name);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let Some(board) = board_for_update(&mut all, receiver) else {
        return;
    };
    let entry = entry_mut(board, ty);
    objc::arc::release(entry.property_list as Id);
    entry.property_list = 0;
    entry.data = None;
    board.promises.retain(|(promised, _)| promised != ty);
    board.promises.push((ty.to_vec(), promiser));
    board.more_items.clear();
    board.change_count += 1;
    if name == CLIPBOARD {
        publish_later();
    }
}

/// The outstanding promise a read of `ty` needs kept first. A text flavour the
/// board can only translate is made from a promised text flavour.
pub(crate) fn promise_for(name: &[u8], ty: &[u8]) -> Option<Promise> {
    let general = name == CLIPBOARD;
    let receiver = named(name);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let board = board_mut(&mut all, receiver)?;
    if general {
        sync_system_text(board);
    }
    let translates = is_text(ty) && plain_text(&board.entries).is_none();
    let promises = &board.promises;
    promises
        .iter()
        .find(|(promised, _)| promised == ty)
        .or_else(|| {
            promises
                .iter()
                .find(|(promised, _)| translates && is_text(promised))
        })
        .cloned()
}

/// Every outstanding promise, on any board.
pub(crate) fn promises() -> Vec<Promise> {
    let all = boards().lock().unwrap_or_else(|e| e.into_inner());
    all.boards
        .iter()
        .flat_map(|(_, board)| board.promises.iter().cloned())
        .collect()
}

// A reentrant callback can leave new promises outside the resolution snapshot.
pub(crate) fn withdraw_promises(owner: usize) {
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    for (_, board) in &mut all.boards {
        board.promises.retain(|(_, (handle, _))| *handle != owner);
    }
}

/// Give up a promise, so that its keeper is not asked for it again.
pub(crate) fn drop_promise(name: &[u8], promise: &Promise) {
    let receiver = named(name);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(board) = board_mut(&mut all, receiver) {
        board.promises.retain(|pending| pending != promise);
    }
}

/// Empty a named board, and return its new change count.
pub(crate) fn clear_named(name: &[u8]) -> isize {
    clear_board(named(name))
}

/// A named board's change count, after taking in anything the desktop changed.
pub(crate) fn change_count_of(name: &[u8]) -> isize {
    let general = name == CLIPBOARD;
    let receiver = named(name);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let Some(board) = board_mut(&mut all, receiver) else {
        return 0;
    };
    if general {
        sync_system_text(board);
    }
    board.change_count
}

fn named(name: &[u8]) -> Id {
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, board)) = all.boards.iter().find(|(n, _)| n == name) {
        return board.object as Id;
    }
    let board = make_board();
    let object = board.object as Id;
    all.boards.push((name.to_vec(), board));
    object
}

/// A board's name as registered: Qt passes `PasteboardCopyName`'s answer to
/// `+pasteboardWithName:`, so the Carbon clipboard's name is the general board.
fn canonical_name(name: &[u8]) -> &[u8] {
    if name == CLIPBOARD_NAME.as_bytes() {
        GENERAL.as_bytes()
    } else {
        name
    }
}

/// Keep the promise a read of `ty` needs, before the boards are locked for it.
fn keep_promise(receiver: Id, ty: &[u8]) {
    let all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let mut named = all.boards.iter();
    let found = named.find(|(_, board)| board.object as Id == receiver);
    let name = found.map(|(name, _)| name.clone());
    drop(all);
    if let Some(name) = name {
        crate::pasteboard_manager::keep_promise(&name, ty);
    }
}

fn type_bytes(object: Id) -> Vec<u8> {
    // SAFETY: a string or nil supplied by the guest.
    unsafe { foundation::string::bytes(object) }
}

fn entry_mut<'a>(board: &'a mut Board, ty: &[u8]) -> &'a mut Entry {
    if let Some(at) = board.entries.iter().position(|entry| entry.ty == ty) {
        return &mut board.entries[at];
    }
    board.entries.push(Entry {
        ty: ty.to_vec(),
        data: None,
        property_list: 0,
    });
    board.entries.last_mut().expect("entry just pushed")
}

fn strings(values: impl IntoIterator<Item = Vec<u8>>) -> Id {
    let values: Vec<CFTypeRef> = values
        .into_iter()
        .map(|value| corefoundation::string::from_bytes(&value, false))
        .collect();
    let array = collections::new_array(&values, Policy::from_type_callbacks(), false);
    // The array retained its members.  Balance the construction references.
    for value in values {
        objc::arc::release(value as Id);
    }
    // SAFETY: a new Objective-C object.
    unsafe { api::CFAutorelease(array) as Id }
}

unsafe extern "C" fn general_pasteboard(_class: Id, _sel: Sel) -> Id {
    named(GENERAL.as_bytes())
}

unsafe extern "C" fn pasteboard_with_name(_class: Id, _sel: Sel, name: Id) -> Id {
    named(canonical_name(&type_bytes(name)))
}

/// The board a drag carries what it drags on.
pub(crate) fn for_dragging() -> Id {
    named(b"Apple CFPasteboard drag")
}

unsafe extern "C" fn pasteboard_with_unique_name(_class: Id, _sel: Sel) -> Id {
    let name = {
        let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
        all.next_unique += 1;
        format!("NSPasteboard-{}", all.next_unique).into_bytes()
    };
    named(&name)
}

/// `-initWithName:` joins the same named-board registry as the factory.
unsafe extern "C" fn init_with_name(receiver: Id, _sel: Sel, name: Id) -> Id {
    let board = named(canonical_name(&type_bytes(name)));
    // The object `alloc` made is only a shell; the registered board is the
    // object's identity.  Give the initializer's caller its owning reference.
    objc::arc::release(receiver);
    objc::arc::retain(board)
}

unsafe extern "C" fn remove_pasteboard_with_name(_class: Id, _sel: Sel, name: Id) {
    let name = type_bytes(name);
    let name = canonical_name(&name);
    if name == GENERAL.as_bytes() {
        return;
    }
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(at) = all.boards.iter().position(|(n, _)| *n == name) {
        let (_, board) = all.boards.remove(at);
        objc::arc::release(board.object as Id);
    }
}

unsafe extern "C" fn name(receiver: Id, _sel: Sel) -> Id {
    let all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let Some((name, _)) = all
        .boards
        .iter()
        .find(|(_, board)| (board.object as Id) == receiver)
    else {
        return std::ptr::null_mut();
    };
    let result = corefoundation::string::from_bytes(name, false);
    // SAFETY: a new Objective-C object.
    unsafe { api::CFAutorelease(result) as Id }
}

unsafe extern "C" fn types(receiver: Id, _sel: Sel) -> Id {
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, receiver);
    if general && let Some(board) = board_mut(&mut all, receiver) {
        sync_system_text(board);
    }
    let values: Vec<Vec<u8>> = board_mut(&mut all, receiver)
        .map(|board| board_types(&board.entries, &board.promises))
        .unwrap_or_default();
    strings(values)
}

/// `-changeCount`, which a program polls to notice another application's
/// copy, so the general board takes in the desktop's first.
unsafe extern "C" fn change_count(receiver: Id, _sel: Sel) -> isize {
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, receiver);
    board_mut(&mut all, receiver).map_or(0, |board| {
        if general {
            sync_system_text(board);
        }
        board.change_count
    })
}

fn clear(board: &mut Board) -> isize {
    board.entries.clear();
    board.promises.clear();
    board.more_items.clear();
    board.change_count += 1;
    board.change_count
}

unsafe extern "C" fn clear_contents(receiver: Id, _sel: Sel) -> isize {
    clear_board(receiver)
}

unsafe extern "C" fn declare_types(receiver: Id, _sel: Sel, types: Id, _owner: Id) -> isize {
    let requested = unsafe { collections::array(types as CFTypeRef) }
        .map(|array| {
            array
                .values
                .iter()
                .map(|value| board_uti(*value as Id))
                .collect::<Vec<Vec<u8>>>()
        })
        .unwrap_or_default();
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, receiver);
    let Some(board) = board_mut(&mut all, receiver) else {
        return 0;
    };
    clear(board);
    for ty in requested {
        entry_mut(board, &ty);
    }
    // The old contents are no longer this board's, here or on the desktop.
    if general {
        empty_desktop(board);
    }
    board.change_count
}

unsafe extern "C" fn add_types(receiver: Id, _sel: Sel, types: Id, _owner: Id) -> isize {
    let requested = unsafe { collections::array(types as CFTypeRef) }
        .map(|array| {
            array
                .values
                .iter()
                .map(|value| board_uti(*value as Id))
                .collect::<Vec<Vec<u8>>>()
        })
        .unwrap_or_default();
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let Some(board) = board_for_update(&mut all, receiver) else {
        return 0;
    };
    for ty in requested {
        entry_mut(board, &ty);
    }
    board.change_count += 1;
    board.change_count
}

unsafe extern "C" fn set_data(receiver: Id, _sel: Sel, data: Id, ty: Id) -> u8 {
    let ty = board_uti(ty);
    let data = unsafe { collections::data(data as CFTypeRef) }.map(|bytes| bytes.clone());
    let Some(data) = data else { return 0 };
    write_entry(receiver, &ty, data) as u8
}

unsafe extern "C" fn data_for_type(receiver: Id, _sel: Sel, ty: Id) -> Id {
    let ty = board_uti(ty);
    keep_promise(receiver, &ty);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    if is_general(&all, receiver)
        && let Some(board) = board_mut(&mut all, receiver)
    {
        sync_system_text(board);
    }
    let Some(data) =
        board_mut(&mut all, receiver).and_then(|board| read_flavor(&board.entries, &ty))
    else {
        return std::ptr::null_mut();
    };
    // SAFETY: a new data object.
    unsafe { api::CFAutorelease(collections::new_data(data)) as Id }
}

unsafe extern "C" fn set_string(receiver: Id, _sel: Sel, string: Id, ty: Id) -> u8 {
    let ty = board_uti(ty);
    write_entry(receiver, &ty, string_bytes(&ty, string)) as u8
}

unsafe extern "C" fn string_for_type(receiver: Id, _sel: Sel, ty: Id) -> Id {
    let ty = board_uti(ty);
    keep_promise(receiver, &ty);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    if is_general(&all, receiver)
        && let Some(board) = board_mut(&mut all, receiver)
    {
        sync_system_text(board);
    }
    let Some(string) = board_mut(&mut all, receiver)
        .and_then(|board| read_flavor(&board.entries, &ty))
        .and_then(|bytes| text_string(&ty, &bytes))
    else {
        return std::ptr::null_mut();
    };
    // SAFETY: a new string object.
    unsafe { api::CFAutorelease(string) as Id }
}

unsafe extern "C" fn set_property_list(receiver: Id, _sel: Sel, value: Id, ty: Id) -> u8 {
    if value.is_null() {
        return 0;
    }
    let ty = board_uti(ty);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let Some(board) = board_for_update(&mut all, receiver) else {
        return 0;
    };
    let entry = entry_mut(board, &ty);
    objc::arc::release(entry.property_list as Id);
    entry.property_list = objc::arc::retain(value) as usize;
    // FIXME (ACCURACY): the desktop is still offered the bytes this replaces.
    entry.data = None;
    board.promises.retain(|(promised, _)| *promised != ty);
    board.more_items.clear();
    board.change_count += 1;
    1
}

unsafe extern "C" fn property_list_for_type(receiver: Id, _sel: Sel, ty: Id) -> Id {
    let ty = board_uti(ty);
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    if is_general(&all, receiver)
        && let Some(board) = board_mut(&mut all, receiver)
    {
        sync_system_text(board);
    }
    board_mut(&mut all, receiver)
        .and_then(|board| board.entries.iter().find(|entry| entry.ty == ty))
        .map_or(std::ptr::null_mut(), |entry| {
            // A setter can replace the stored object on another thread after
            // this lock is released, so hand the caller an autoreleased hold.
            unsafe { api::CFAutorelease(objc::arc::retain(entry.property_list as Id)) as Id }
        })
}

unsafe extern "C" fn available_type_from_array(receiver: Id, _sel: Sel, types: Id) -> Id {
    let requested = unsafe { collections::array(types as CFTypeRef) }
        .map(|array| {
            array
                .values
                .iter()
                .map(|value| type_bytes(*value as Id))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, receiver);
    let Some(board) = board_mut(&mut all, receiver) else {
        return std::ptr::null_mut();
    };
    if general {
        sync_system_text(board);
    }
    let listed = board_types(&board.entries, &board.promises);
    let Some(ty) = requested.into_iter().find(|ty| listed.contains(ty)) else {
        return std::ptr::null_mut();
    };
    let result = corefoundation::string::from_bytes(&ty, false);
    // SAFETY: a new string object.
    unsafe { api::CFAutorelease(result) as Id }
}

unsafe extern "C" fn prepare_for_new_contents(receiver: Id, _sel: Sel, _options: usize) -> isize {
    unsafe { clear_contents(receiver, objc::sel::get("clearContents")) }
}

fn is_string(object: Id) -> bool {
    let Some(string) = objc::class::lookup(c"NSString") else {
        return false;
    };
    // SAFETY: null or an object this runtime allocated.
    unsafe { objc::object::class_of(object) }
        .is_some_and(|class| class.chain().any(|ancestor| std::ptr::eq(ancestor, string)))
}

fn asks_for_strings(classes: Id) -> bool {
    let Some(string) = objc::class::lookup(c"NSString") else {
        return false;
    };
    // SAFETY: an array of class objects, or an object that is not an array.
    unsafe { collections::array(classes as CFTypeRef) }.is_some_and(|classes| {
        classes
            .values
            .iter()
            .any(|class| (*class as usize) == (objc::class::ptr(string) as usize))
    })
}

/// One `-writeObjects:` argument as the item it becomes on the board.
fn written_item(object: Id, board: Id) -> Option<Vec<Entry>> {
    if is_string(object) {
        return Some(vec![Entry {
            ty: STRING.as_bytes().to_vec(),
            data: Some(type_bytes(object)),
            property_list: 0,
        }]);
    }
    if !is_item(object) {
        return written_by(object, board);
    }
    // SAFETY: an `NSPasteboardItem`, which this module laid out.
    let item = unsafe { &*(object as *const Item) };
    // An item belongs to at most one board; one already written, or read
    // from a board, cannot be written again.
    if !item.board.is_null() {
        return None;
    }
    // SAFETY: null or the item's own contents, from `Box::into_raw`.
    Some(unsafe { item.own.as_ref() }.cloned().unwrap_or_default())
}

/// What an `NSPasteboardWriting` object puts on `board`, or `None` for an
/// object that is not one.
///
/// Its promised types are asked for at once rather than when they are read.
fn written_by(object: Id, board: Id) -> Option<Vec<Entry>> {
    let types = objc::sel::get("writableTypesForPasteboard:");
    let value = objc::sel::get("pasteboardPropertyListForType:");
    // SAFETY: a live object, and the protocol's own prototypes.
    unsafe {
        let class = objc::object::class_of(object)?;
        if class.method(types).is_none() || class.method(value).is_none() {
            return None;
        }
        let types = objc::msg_send!(object, types, board => Id; Id);
        Some(
            crate::collection::elements(types)
                .into_iter()
                .map(|ty| written_entry(ty, objc::msg_send!(object, value, ty => Id; Id)))
                .collect(),
        )
    }
}

/// `value`, a string, data or a property list, as `ty` on a board.
fn written_entry(ty: Id, value: Id) -> Entry {
    // SAFETY: nil or an object the guest just answered.
    let data = unsafe { corefoundation::collections::data(value as CFTypeRef) };
    let (data, property_list) = match data {
        Some(data) => (Some(data.to_vec()), 0),
        None if is_string(value) => (Some(type_bytes(value)), 0),
        None => (None, objc::arc::retain(value) as usize),
    };
    Entry {
        ty: type_bytes(ty),
        data,
        property_list,
    }
}

/// `-writeObjects:` for strings, `NSPasteboardItem`s and what else implements
/// `NSPasteboardWriting`, each one item. `NO` for any other object, which is
/// the API's ordinary way to say it cannot be written.
unsafe extern "C" fn write_objects(receiver: Id, _sel: Sel, objects: Id) -> u8 {
    let Some(objects) = (unsafe { collections::array(objects as CFTypeRef) }) else {
        return 0;
    };
    let objects: Vec<Id> = objects.values.iter().map(|object| *object as Id).collect();
    let Some(mut items) = objects
        .iter()
        .map(|object| written_item(*object, receiver))
        .collect::<Option<Vec<_>>>()
    else {
        return 0;
    };
    if items.is_empty() {
        return 0;
    }
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, receiver);
    let Some(board) = board_mut(&mut all, receiver) else {
        return 0;
    };
    clear(board);
    board.entries = items.remove(0);
    board.more_items = items;
    let change_count = board.change_count;
    if general {
        empty_desktop(board);
        publish(board);
    }
    drop(all);
    for (index, object) in objects.into_iter().enumerate() {
        if is_item(object) {
            bind_item(object, receiver, change_count, index);
        }
    }
    1
}

/// The plain text of every item that has some, in item order.
fn item_strings(board: &Board) -> Vec<Vec<u8>> {
    std::iter::once(&board.entries)
        .chain(&board.more_items)
        .filter_map(|entries| plain_text(entries))
        .collect()
}

unsafe extern "C" fn can_read_objects(receiver: Id, _sel: Sel, classes: Id, _options: Id) -> u8 {
    if !asks_for_strings(classes) {
        return 0;
    }
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    if is_general(&all, receiver)
        && let Some(board) = board_mut(&mut all, receiver)
    {
        sync_system_text(board);
    }
    board_mut(&mut all, receiver).is_some_and(|board| {
        board.promises.iter().any(|(ty, _)| is_text(ty)) || !item_strings(board).is_empty()
    }) as u8
}

unsafe extern "C" fn read_objects(receiver: Id, _sel: Sel, classes: Id, _options: Id) -> Id {
    if !asks_for_strings(classes) {
        return std::ptr::null_mut();
    }
    keep_promise(receiver, STRING.as_bytes());
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    if is_general(&all, receiver)
        && let Some(board) = board_mut(&mut all, receiver)
    {
        sync_system_text(board);
    }
    let Some(values) = board_mut(&mut all, receiver).map(|board| item_strings(board)) else {
        return std::ptr::null_mut();
    };
    strings(values)
}

/// An `NSPasteboardItem`.
///
/// One made with `+alloc`/`-init` keeps its own contents until it is written.
/// A written item, or one `-pasteboardItems` handed out, reads its board live
/// and answers nothing once the board's change count moves on, as an item on
/// a Mac's board does.
#[repr(C)]
struct Item {
    isa: *const std::ffi::c_void,
    board: Id,
    change_count: isize,
    index: usize,
    own: *mut Vec<Entry>,
}

pub const ITEM_INSTANCE_SIZE: usize = size_of::<Item>();

fn item_class() -> &'static objc::class::Class {
    objc::class::lookup(c"NSPasteboardItem").expect("declared before its methods")
}

fn is_item(object: Id) -> bool {
    let class = item_class();
    // SAFETY: null or an object this runtime allocated.
    unsafe { objc::object::class_of(object) }
        .is_some_and(|have| have.chain().any(|ancestor| std::ptr::eq(ancestor, class)))
}

/// Tie an item to its place on a board, dropping any contents of its own.
fn bind_item(object: Id, board: Id, change_count: isize, index: usize) {
    // SAFETY: an `NSPasteboardItem`, which this module laid out.
    let item = unsafe { &mut *(object as *mut Item) };
    if !item.board.is_null() {
        return;
    }
    item.board = objc::arc::retain(board);
    item.change_count = change_count;
    item.index = index;
    if !item.own.is_null() {
        // SAFETY: from `Box::into_raw`, owned by the item until now.
        drop(unsafe { Box::from_raw(item.own) });
        item.own = std::ptr::null_mut();
    }
}

/// The number of items a board holds.
fn item_count(board: &Board) -> usize {
    if board.entries.is_empty() && board.more_items.is_empty() {
        0
    } else {
        1 + board.more_items.len()
    }
}

/// Item `index`'s entries; the first item is the board's own entries, which
/// the declare-and-set API writes to.
fn item_entries(board: &Board, index: usize) -> &[Entry] {
    match index {
        0 => &board.entries,
        _ => board.more_items.get(index - 1).map_or(&[], Vec::as_slice),
    }
}

/// The item's entries and promises, or nothing once its board has changed.
fn current_flavors(receiver: Id) -> (Vec<Entry>, Vec<Promise>) {
    // SAFETY: an `NSPasteboardItem`, which this module laid out.
    let item = unsafe { &*(receiver as *const Item) };
    if item.board.is_null() {
        // SAFETY: null or the item's own contents, from `Box::into_raw`.
        let own = unsafe { item.own.as_ref() }.cloned().unwrap_or_default();
        return (own, Vec::new());
    }
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, item.board);
    let Some(board) = board_mut(&mut all, item.board) else {
        return Default::default();
    };
    if general {
        sync_system_text(board);
    }
    if board.change_count != item.change_count {
        return Default::default();
    }
    // Promises are of a lone first item, so a later one here finds none.
    let promises = board.promises.clone();
    // Cloned, so a property list stays held past the lock, as
    // `-propertyListForType:` on the board does.
    (item_entries(board, item.index).to_vec(), promises)
}

unsafe extern "C" fn pasteboard_items(receiver: Id, _sel: Sel) -> Id {
    let mut all = boards().lock().unwrap_or_else(|e| e.into_inner());
    let general = is_general(&all, receiver);
    let Some(board) = board_mut(&mut all, receiver) else {
        return std::ptr::null_mut();
    };
    if general {
        sync_system_text(board);
    }
    let change_count = board.change_count;
    let count = item_count(board);
    drop(all);
    let items: Vec<CFTypeRef> = (0..count)
        .map(|index| {
            let object = objc::object::create_instance(item_class(), 0);
            bind_item(object, receiver, change_count, index);
            object as CFTypeRef
        })
        .collect();
    let array = collections::new_array(&items, Policy::from_type_callbacks(), false);
    for item in items {
        objc::arc::release(item as Id);
    }
    // SAFETY: a new Objective-C object.
    unsafe { api::CFAutorelease(array) as Id }
}

unsafe extern "C" fn item_dealloc(receiver: Id, _sel: Sel) {
    // SAFETY: an `NSPasteboardItem`, which this module laid out.
    let item = unsafe { &mut *(receiver as *mut Item) };
    objc::arc::release(item.board);
    item.board = std::ptr::null_mut();
    if !item.own.is_null() {
        // SAFETY: from `Box::into_raw`, owned by the item until `-dealloc`.
        drop(unsafe { Box::from_raw(item.own) });
        item.own = std::ptr::null_mut();
    }
    objc::arc::finalize(receiver);
}

/// Store one flavour in an item that is not yet on a board; `NO` for one
/// that is, whose contents are the board's.
fn set_item_flavor(receiver: Id, ty: Id, data: Option<Vec<u8>>, property_list: Id) -> u8 {
    // SAFETY: an `NSPasteboardItem`, which this module laid out.
    let item = unsafe { &mut *(receiver as *mut Item) };
    if !item.board.is_null() {
        return 0;
    }
    if item.own.is_null() {
        item.own = Box::into_raw(Box::default());
    }
    // SAFETY: from `Box::into_raw`, owned by the item.
    let own = unsafe { &mut *item.own };
    let ty = type_bytes(ty);
    let entry = match own.iter().position(|entry| entry.ty == ty) {
        Some(at) => &mut own[at],
        None => {
            own.push(Entry {
                ty,
                data: None,
                property_list: 0,
            });
            own.last_mut().expect("entry just pushed")
        }
    };
    objc::arc::release(entry.property_list as Id);
    entry.property_list = objc::arc::retain(property_list) as usize;
    entry.data = data;
    1
}

unsafe extern "C" fn item_set_data(receiver: Id, _sel: Sel, data: Id, ty: Id) -> u8 {
    let Some(data) = (unsafe { collections::data(data as CFTypeRef) }).map(|bytes| bytes.clone())
    else {
        return 0;
    };
    set_item_flavor(receiver, ty, Some(data), std::ptr::null_mut())
}

unsafe extern "C" fn item_set_string(receiver: Id, _sel: Sel, string: Id, ty: Id) -> u8 {
    if string.is_null() {
        return 0;
    }
    let bytes = string_bytes(&type_bytes(ty), string);
    set_item_flavor(receiver, ty, Some(bytes), std::ptr::null_mut())
}

unsafe extern "C" fn item_set_property_list(receiver: Id, _sel: Sel, value: Id, ty: Id) -> u8 {
    if value.is_null() {
        return 0;
    }
    set_item_flavor(receiver, ty, None, value)
}

unsafe extern "C" fn item_types(receiver: Id, _sel: Sel) -> Id {
    let (entries, promises) = current_flavors(receiver);
    strings(item_utis(&entries, &promises))
}

fn item_data(receiver: Id, ty: &[u8]) -> Option<Vec<u8>> {
    let (entries, promises) = current_flavors(receiver);
    if promises.is_empty() {
        return read_flavor(&entries, ty);
    }
    // SAFETY: an `NSPasteboardItem`, which this module laid out.
    let board = unsafe { (*(receiver as *const Item)).board };
    keep_promise(board, ty);
    read_flavor(&current_flavors(receiver).0, ty)
}

unsafe extern "C" fn item_data_for_type(receiver: Id, _sel: Sel, ty: Id) -> Id {
    let Some(data) = item_data(receiver, &type_bytes(ty)) else {
        return std::ptr::null_mut();
    };
    // SAFETY: a new data object.
    unsafe { api::CFAutorelease(collections::new_data(data)) as Id }
}

unsafe extern "C" fn item_string_for_type(receiver: Id, _sel: Sel, ty: Id) -> Id {
    let ty = type_bytes(ty);
    let Some(string) = item_data(receiver, &ty).and_then(|bytes| text_string(&ty, &bytes)) else {
        return std::ptr::null_mut();
    };
    // SAFETY: a new string object.
    unsafe { api::CFAutorelease(string) as Id }
}

unsafe extern "C" fn item_property_list_for_type(receiver: Id, _sel: Sel, ty: Id) -> Id {
    let ty = type_bytes(ty);
    current_flavors(receiver)
        .0
        .iter()
        .find(|entry| entry.ty == ty)
        .map_or(std::ptr::null_mut(), |entry| {
            // SAFETY: held by the clone until the caller's pool drains.
            unsafe { api::CFAutorelease(objc::arc::retain(entry.property_list as Id)) as Id }
        })
}

unsafe extern "C" fn item_available_type_from_array(receiver: Id, _sel: Sel, types: Id) -> Id {
    let requested = unsafe { collections::array(types as CFTypeRef) }
        .map(|array| {
            array
                .values
                .iter()
                .map(|value| type_bytes(*value as Id))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let (entries, promises) = current_flavors(receiver);
    let listed = item_utis(&entries, &promises);
    let Some(ty) = requested.into_iter().find(|ty| listed.contains(ty)) else {
        return std::ptr::null_mut();
    };
    let result = corefoundation::string::from_bytes(&ty, false);
    // SAFETY: a new string object.
    unsafe { api::CFAutorelease(result) as Id }
}

unsafe extern "C" fn release_globally(_receiver: Id, _sel: Sel) {}

pub(crate) fn install() {
    let class = class();
    class_methods!(class, {
        "generalPasteboard" => general_pasteboard, c"@16@0:8";
        "pasteboardWithName:" => pasteboard_with_name, c"@24@0:8@16";
        "pasteboardWithUniqueName" => pasteboard_with_unique_name, c"@16@0:8";
        "removePasteboardWithName:" => remove_pasteboard_with_name, c"v24@0:8@16";
    });
    methods!(class, {
        "name" => name, c"@16@0:8";
        "initWithName:" => init_with_name, c"@24@0:8@16";
        "types" => types, c"@16@0:8";
        "changeCount" => change_count, c"q16@0:8";
        "clearContents" => clear_contents, c"q16@0:8";
        "declareTypes:owner:" => declare_types, c"q32@0:8@16@24";
        "addTypes:owner:" => add_types, c"q32@0:8@16@24";
        "setData:forType:" => set_data, c"c32@0:8@16@24";
        "dataForType:" => data_for_type, c"@24@0:8@16";
        "setString:forType:" => set_string, c"c32@0:8@16@24";
        "stringForType:" => string_for_type, c"@24@0:8@16";
        "setPropertyList:forType:" => set_property_list, c"c32@0:8@16@24";
        "propertyListForType:" => property_list_for_type, c"@24@0:8@16";
        "availableTypeFromArray:" => available_type_from_array, c"@24@0:8@16";
        "prepareForNewContentsWithOptions:" => prepare_for_new_contents, c"q24@0:8Q16";
        "writeObjects:" => write_objects, c"c24@0:8@16";
        "canReadObjectForClasses:options:" => can_read_objects, c"c32@0:8@16@24";
        "readObjectsForClasses:options:" => read_objects, c"@32@0:8@16@24";
        "releaseGlobally" => release_globally, c"v16@0:8";
        "pasteboardItems" => pasteboard_items, c"@16@0:8";
    });
    methods!(item_class(), {
        "dealloc" => item_dealloc, c"v16@0:8";
        "types" => item_types, c"@16@0:8";
        "dataForType:" => item_data_for_type, c"@24@0:8@16";
        "stringForType:" => item_string_for_type, c"@24@0:8@16";
        "propertyListForType:" => item_property_list_for_type, c"@24@0:8@16";
        "availableTypeFromArray:" => item_available_type_from_array, c"@24@0:8@16";
        "setData:forType:" => item_set_data, c"c32@0:8@16@24";
        "setString:forType:" => item_set_string, c"c32@0:8@16@24";
        "setPropertyList:forType:" => item_set_property_list, c"c32@0:8@16@24";
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `NSGeneralPboard` names the board `+generalPasteboard` answers.
    #[test]
    fn the_general_board_is_the_one_its_name_constant_names() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        crate::bootstrap();
        let name = corefoundation::string::from_bytes(b"Apple CFPasteboard general", false) as Id;
        // SAFETY: the two class methods' signatures.
        let (general, by_name) = unsafe {
            (
                general_pasteboard(std::ptr::null_mut(), objc::sel::get("generalPasteboard")),
                pasteboard_with_name(
                    std::ptr::null_mut(),
                    objc::sel::get("pasteboardWithName:"),
                    name,
                ),
            )
        };
        assert_eq!(general, by_name);
    }

    /// Another application's copy shows in the general board's change count,
    /// which is how a program polling it notices.
    #[test]
    fn change_count_notices_a_copy_made_elsewhere() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        crate::bootstrap();
        // The desktop clipboard is the video subsystem's.
        if !sdl3::may_pump() || !sdl3::video::init_video() {
            return;
        }
        let sel = objc::sel::get("changeCount");
        // SAFETY: `+generalPasteboard` is `id (Class, SEL)`.
        let board = unsafe {
            general_pasteboard(std::ptr::null_mut(), objc::sel::get("generalPasteboard"))
        };
        assert!(sdl3::clipboard::set_text(b"first copy elsewhere"));
        // SAFETY: `-changeCount` on the general board.
        let before = unsafe { change_count(board, sel) };
        assert!(sdl3::clipboard::set_text(b"second copy elsewhere"));
        let after = unsafe { change_count(board, sel) };
        assert!(after > before, "{before} -> {after}");
        let ty = corefoundation::string::from_bytes(STRING.as_bytes(), false) as Id;
        // SAFETY: `-stringForType:` on the general board.
        let read = unsafe { string_for_type(board, objc::sel::get("stringForType:"), ty) };
        assert_eq!(
            unsafe { foundation::string::bytes(read) },
            b"second copy elsewhere"
        );
    }

    /// The general board with the desktop clipboard behind it, or `None` where
    /// SDL has no video to hold a clipboard, or a child process runs the test.
    fn desktop_backed_general_board() -> Option<Id> {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return None;
        }
        crate::bootstrap();
        if !sdl3::may_pump() || !sdl3::video::init_video() {
            return None;
        }
        // SAFETY: `+generalPasteboard` is `id (Class, SEL)`.
        Some(unsafe {
            general_pasteboard(std::ptr::null_mut(), objc::sel::get("generalPasteboard"))
        })
    }

    #[test]
    fn older_desktop_text_does_not_erase_a_new_local_flavour() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        let Some(_board) = desktop_backed_general_board() else {
            return;
        };
        assert!(sdl3::clipboard::set_text(b"earlier"));
        let markup = b"<b>new</b>".to_vec();
        put_flavor(CLIPBOARD, HTML.as_bytes(), markup.clone());
        assert_eq!(flavor_data(CLIPBOARD, HTML.as_bytes()), Some(markup));
        assert!(sdl3::clipboard::set_text(b"later"));
        assert_eq!(flavor_data(CLIPBOARD, HTML.as_bytes()), None);
    }

    #[test]
    fn a_property_list_survives_an_earlier_desktop_copy() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        let Some(board) = desktop_backed_general_board() else {
            return;
        };
        assert!(sdl3::clipboard::set_text(b"earlier"));
        let ty = foundation::string::from_str("custom");
        let value = foundation::string::from_str("new");
        // SAFETY: a live general board and strings with the declared prototypes.
        unsafe {
            assert_eq!(
                set_property_list(board, objc::sel::get("setPropertyList:forType:"), value, ty),
                1
            );
            assert_eq!(
                property_list_for_type(board, objc::sel::get("propertyListForType:"), ty),
                value
            );
        }
    }

    #[test]
    fn a_promise_survives_an_earlier_desktop_copy() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        if desktop_backed_general_board().is_none() {
            return;
        }
        assert!(sdl3::clipboard::set_text(b"earlier"));
        promise_flavor(CLIPBOARD, HTML.as_bytes(), (1, 1));
        assert!(promise_for(CLIPBOARD, HTML.as_bytes()).is_some());
    }

    #[test]
    fn a_copy_made_elsewhere_replaces_every_flavour() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        let Some(board) = desktop_backed_general_board() else {
            return;
        };
        let html = corefoundation::string::from_bytes(HTML.as_bytes(), false) as Id;
        let markup = collections::new_data(b"<b>ours</b>".to_vec()) as Id;
        let ty = corefoundation::string::from_bytes(STRING.as_bytes(), false) as Id;
        // SAFETY: the board methods' signatures, on the general board.
        unsafe {
            clear_contents(board, objc::sel::get("clearContents"));
            set_data(board, objc::sel::get("setData:forType:"), markup, html);
            assert!(sdl3::clipboard::set_text(b"theirs"));
            let read = string_for_type(board, objc::sel::get("stringForType:"), ty);
            assert_eq!(foundation::string::bytes(read), b"theirs");
            assert!(data_for_type(board, objc::sel::get("dataForType:"), html).is_null());
        }
    }

    #[test]
    fn the_available_type_is_that_of_a_copy_made_elsewhere() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        let Some(board) = desktop_backed_general_board() else {
            return;
        };
        let [html, text] =
            [HTML, STRING].map(|ty| corefoundation::string::from_bytes(ty.as_bytes(), false));
        let types = collections::new_array(&[html, text], Policy::from_type_callbacks(), false);
        let markup = collections::new_data(b"<b>ours</b>".to_vec()) as Id;
        // SAFETY: the board methods' signatures, on the general board.
        unsafe {
            set_data(
                board,
                objc::sel::get("setData:forType:"),
                markup,
                html as Id,
            );
            assert!(sdl3::clipboard::set_text(b"theirs"));
            let available = objc::sel::get("availableTypeFromArray:");
            let found = available_type_from_array(board, available, types as Id);
            assert_eq!(foundation::string::bytes(found), STRING.as_bytes());
        }
    }

    /// A copy the desktop cannot take leaves the old desktop text there, which
    /// must not then read as a newer copy from elsewhere.
    #[test]
    fn text_the_desktop_refuses_stays_on_the_board() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        let Some(board) = desktop_backed_general_board() else {
            return;
        };
        assert!(sdl3::clipboard::set_text(b"older copy elsewhere"));
        let ty = corefoundation::string::from_bytes(STRING.as_bytes(), false) as Id;
        // An interior NUL, which `SDL_SetClipboardText` cannot carry.
        let text = corefoundation::string::from_bytes(b"one\0two", false) as Id;
        // SAFETY: the board methods' signatures, on the general board.
        unsafe {
            assert_eq!(
                set_string(board, objc::sel::get("setString:forType:"), text, ty),
                1
            );
            assert_eq!(
                sdl3::clipboard::text().as_deref(),
                Some(&b"older copy elsewhere"[..])
            );
            let read = string_for_type(board, objc::sel::get("stringForType:"), ty);
            assert_eq!(foundation::string::bytes(read), b"one\0two");
        }
    }

    #[test]
    fn declaring_types_empties_the_desktop_clipboard() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        let Some(board) = desktop_backed_general_board() else {
            return;
        };
        assert!(sdl3::clipboard::set_text(b"copied elsewhere"));
        let ty = corefoundation::string::from_bytes(STRING.as_bytes(), false);
        let types = collections::new_array(&[ty], Policy::from_type_callbacks(), false) as Id;
        // SAFETY: `-declareTypes:owner:`'s signature, on the general board.
        unsafe {
            declare_types(
                board,
                objc::sel::get("declareTypes:owner:"),
                types,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(sdl3::clipboard::has_text(), Some(false));
    }

    #[test]
    fn general_pasteboard_keeps_string_data_and_type_order() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        crate::bootstrap();
        let board = unsafe {
            general_pasteboard(std::ptr::null_mut(), objc::sel::get("generalPasteboard"))
        };
        let ty = corefoundation::string::from_bytes(STRING.as_bytes(), false) as Id;
        let text = corefoundation::string::from_bytes(b"paste me", false) as Id;
        assert_eq!(
            unsafe { set_string(board, objc::sel::get("setString:forType:"), text, ty) },
            1
        );
        let read = unsafe { string_for_type(board, objc::sel::get("stringForType:"), ty) };
        assert_eq!(unsafe { foundation::string::bytes(read) }, b"paste me");
        let types = unsafe { types(board, objc::sel::get("types")) };
        let array = unsafe { collections::array(types as CFTypeRef) }.expect("array");
        let listed: Vec<Vec<u8>> = array
            .values
            .iter()
            .map(|ty| type_bytes(*ty as Id))
            .collect();
        assert_eq!(
            listed,
            [STRING, LEGACY_STRING].map(|ty| ty.as_bytes().to_vec())
        );
    }

    #[test]
    fn utf8_offers_the_legacy_board_type_but_no_synthetic_utf16() {
        crate::bootstrap();
        let board = named(b"pasteboard-utf8-choices");
        let selection = |choices: &[&str]| {
            let types = strings(choices.iter().map(|ty| ty.as_bytes().to_vec()));
            // SAFETY: a named board and an array of strings.
            let found = unsafe {
                available_type_from_array(board, objc::sel::get("availableTypeFromArray:"), types)
            };
            type_bytes(found)
        };
        let ty = corefoundation::string::from_bytes(LEGACY_STRING.as_bytes(), false) as Id;
        let text = corefoundation::string::from_bytes(b"Hi", false) as Id;
        // SAFETY: a named board, a string and its legacy type.
        assert_eq!(
            unsafe { set_string(board, objc::sel::get("setString:forType:"), text, ty) },
            1
        );
        assert_eq!(flavors(b"pasteboard-utf8-choices")[0], STRING.as_bytes());
        assert_eq!(
            selection(&[UTF16_STRING, UTF16_EXTERNAL_STRING, STRING]),
            STRING.as_bytes()
        );
        assert_eq!(selection(&[LEGACY_STRING]), LEGACY_STRING.as_bytes());
    }

    #[test]
    fn items_list_stored_utf16_and_its_utf8_translation_without_board_aliases() {
        for ty in [UTF16_STRING, UTF16_EXTERNAL_STRING] {
            let entry = Entry {
                ty: ty.as_bytes().to_vec(),
                data: encode_text(ty.as_bytes(), b"Hi"),
                ..Entry::default()
            };
            assert_eq!(item_utis(&[entry], &[]), [ty.as_bytes(), STRING.as_bytes()]);
        }
    }

    #[test]
    fn unmarked_external_utf16_is_big_endian_and_plain_utf16_is_native() {
        let external = UTF16_EXTERNAL_STRING.as_bytes();
        assert_eq!(decode_text(external, &[0, b'H', 0, b'i']).unwrap(), b"Hi");
        let native: Vec<u8> = "Hi".encode_utf16().flat_map(u16::to_ne_bytes).collect();
        assert_eq!(
            decode_text(UTF16_STRING.as_bytes(), &native).unwrap(),
            b"Hi"
        );
        let little_endian = [&BYTE_ORDER_MARK.to_le_bytes()[..], &[b'H', 0, b'i', 0]].concat();
        assert_eq!(decode_text(external, &little_endian).unwrap(), b"Hi");
    }

    #[test]
    fn malformed_utf16_is_no_text() {
        let utf16 = UTF16_STRING.as_bytes();
        assert_eq!(decode_text(utf16, &[b'H', 0, b'i']), None);
        let lone_surrogate = 0xD800u16.to_ne_bytes();
        assert_eq!(decode_text(utf16, &lone_surrogate), None);
    }

    #[test]
    fn text_that_is_not_utf8_lists_no_translations() {
        let entry = Entry {
            ty: STRING.as_bytes().to_vec(),
            data: Some(vec![0xFF]),
            property_list: 0,
        };
        assert_eq!(listed_flavors(&[entry], &[]), [STRING.as_bytes()]);
    }

    /// Each text flavour reads back what another was written with, in its
    /// own encoding.
    #[test]
    fn text_flavours_translate_into_one_another() {
        crate::bootstrap();
        let name = b"pasteboard-utf16";
        let board = named(name);
        let flavor = |ty: &str| corefoundation::string::from_bytes(ty.as_bytes(), false) as Id;
        let text = "h\u{e9}llo";
        let set = objc::sel::get("setString:forType:");
        let read = objc::sel::get("stringForType:");
        // SAFETY: the board methods' signatures, on a named board.
        unsafe {
            assert_eq!(
                set_string(board, set, flavor(text), flavor(UTF16_STRING)),
                1
            );
            for ty in TEXT_FLAVORS {
                let string = string_for_type(board, read, flavor(ty));
                assert_eq!(foundation::string::bytes(string), text.as_bytes(), "{ty}");
            }
        }
        let marked: Vec<u8> = std::iter::once(BYTE_ORDER_MARK)
            .chain(text.encode_utf16())
            .flat_map(u16::to_ne_bytes)
            .collect();
        assert_eq!(
            flavor_data(name, UTF16_EXTERNAL_STRING.as_bytes()),
            Some(marked)
        );
    }

    /// A UTF-16 flavour carries an unpaired surrogate through, as an
    /// `NSString` holds one.
    #[test]
    fn a_utf16_flavour_keeps_an_unpaired_surrogate() {
        crate::bootstrap();
        let board = named(b"pasteboard-utf16-surrogate");
        let ty = corefoundation::string::from_bytes(UTF16_STRING.as_bytes(), false) as Id;
        let units = [u16::from(b'a'), 0xD800];
        let text = corefoundation::string::from_utf16(&units) as Id;
        // SAFETY: the board methods' signatures, on a named board.
        unsafe {
            assert_eq!(
                set_string(board, objc::sel::get("setString:forType:"), text, ty),
                1
            );
            let read = string_for_type(board, objc::sel::get("stringForType:"), ty);
            assert_eq!(foundation::string::utf16(read), units);
        }
    }

    /// An item's UTF-16 string is plain text to every reader once it is on a
    /// board.
    #[test]
    fn an_items_utf16_string_reads_back_as_plain_text() {
        crate::bootstrap();
        let board = named(b"pasteboard-utf16-item");
        let flavor = |ty: &str| corefoundation::string::from_bytes(ty.as_bytes(), false);
        let item = objc::object::create_instance(item_class(), 0);
        let text = corefoundation::string::from_bytes("caf\u{e9}".as_bytes(), false) as Id;
        let objects =
            collections::new_array(&[item as CFTypeRef], Policy::from_type_callbacks(), false);
        let plain = collections::new_array(&[flavor(STRING)], Policy::from_type_callbacks(), false);
        let string_class = objc::class::ptr(objc::class::lookup(c"NSString").expect("NSString"));
        let classes = collections::new_array(
            &[string_class as CFTypeRef],
            Policy::from_type_callbacks(),
            false,
        );
        // SAFETY: the item and board methods' signatures.
        unsafe {
            let set = objc::sel::get("setString:forType:");
            assert_eq!(
                item_set_string(item, set, text, flavor(UTF16_STRING) as Id),
                1
            );
            let write = objc::sel::get("writeObjects:");
            assert_eq!(write_objects(board, write, objects as Id), 1);
            let available = objc::sel::get("availableTypeFromArray:");
            let found = item_available_type_from_array(item, available, plain as Id);
            assert_eq!(foundation::string::bytes(found), STRING.as_bytes());
            assert_eq!(item_string(item).as_deref(), Some("caf\u{e9}".as_bytes()));
            let read = objc::sel::get("readObjectsForClasses:options:");
            let read = read_objects(board, read, classes as Id, std::ptr::null_mut());
            let read = collections::array(read as CFTypeRef).expect("array");
            assert_eq!(
                foundation::string::bytes(read.values[0] as Id),
                "caf\u{e9}".as_bytes()
            );
        }
    }

    #[test]
    fn utf16_text_on_the_general_board_reaches_the_desktop() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        let Some(board) = desktop_backed_general_board() else {
            return;
        };
        let ty = corefoundation::string::from_bytes(UTF16_STRING.as_bytes(), false) as Id;
        let utf16: Vec<u8> = "from utf16"
            .encode_utf16()
            .flat_map(u16::to_ne_bytes)
            .collect();
        let data = collections::new_data(utf16) as Id;
        unsafe {
            clear_contents(board, objc::sel::get("clearContents"));
            set_data(board, objc::sel::get("setData:forType:"), data, ty);
        }
        let text = sdl3::clipboard::data_for_test(sdl3::clipboard::TEXT);
        assert_eq!(text.as_deref(), Some(&b"from utf16"[..]));
    }

    #[test]
    fn a_flavour_with_a_mime_type_reaches_the_desktop() {
        if desktop_backed_general_board().is_none() {
            return;
        }
        clear_named(CLIPBOARD);
        put_flavor(CLIPBOARD, b"public.png", b"\x89PNG\0".to_vec());
        put_flavor(CLIPBOARD, b"com.example.private", b"unmapped".to_vec());
        put_flavor(CLIPBOARD, STRING.as_bytes(), b"caption".to_vec());
        let paste = sdl3::clipboard::data_for_test;
        assert_eq!(paste("image/png").as_deref(), Some(&b"\x89PNG\0"[..]));
        assert_eq!(paste("UTF8_STRING").as_deref(), Some(&b"caption"[..]));
        clear_named(CLIPBOARD);
        assert_eq!(paste("image/png"), None);
    }

    #[test]
    fn text_offered_with_another_type_can_be_stored_for_after_exit() {
        if desktop_backed_general_board().is_none() {
            return;
        }
        clear_named(CLIPBOARD);
        put_flavor(CLIPBOARD, STRING.as_bytes(), b"caption".to_vec());
        put_flavor(CLIPBOARD, PNG.as_bytes(), b"image".to_vec());
        assert!(sdl3::clipboard::owned());
        store_offered_text();
        assert!(!sdl3::clipboard::owned(), "it would be asked for later");
        assert_eq!(sdl3::clipboard::text().as_deref(), Some(&b"caption"[..]));
    }

    #[test]
    fn plain_text_another_program_takes_over_is_no_new_copy() {
        if desktop_backed_general_board().is_none() {
            return;
        }
        let plain = PLAIN_STRING.as_bytes();
        clear_named(CLIPBOARD);
        put_flavor(CLIPBOARD, plain, b"copied".to_vec());
        let count = change_count_of(CLIPBOARD);
        assert!(sdl3::clipboard::set_text(b"copied"));
        assert_eq!(change_count_of(CLIPBOARD), count);
    }

    const PNG: &str = "public.png";

    /// A pending offer of a promised image, taken as [`publish_pending`] does.
    /// What a test does before settling it, another thread could have done.
    fn taken_offer() -> Option<(isize, Vec<(String, Entry)>)> {
        desktop_backed_general_board()?;
        clear_named(CLIPBOARD);
        promise_flavor(CLIPBOARD, PNG.as_bytes(), (1, 1));
        Some(take_pending_offer().expect("a promise to offer"))
    }

    #[test]
    fn a_write_during_an_offer_reaches_the_desktop_on_the_next_pump() {
        let Some((count, flavors)) = taken_offer() else {
            return;
        };
        clear_named(CLIPBOARD);
        put_flavor(CLIPBOARD, STRING.as_bytes(), b"newer".to_vec());
        settle_offer(count, offer_to_desktop(flavors));
        publish_pending();
        let text = sdl3::clipboard::data_for_test(sdl3::clipboard::TEXT);
        assert_eq!(text.as_deref(), Some(&b"newer"[..]));
    }

    #[test]
    fn a_clear_during_an_offer_empties_the_desktop_on_the_next_pump() {
        let Some((count, flavors)) = taken_offer() else {
            return;
        };
        clear_named(CLIPBOARD);
        settle_offer(count, offer_to_desktop(flavors));
        assert!(sdl3::clipboard::owned(), "the outdated offer landed last");
        publish_pending();
        assert!(!sdl3::clipboard::owned());
    }

    #[test]
    fn a_clear_during_an_offer_empties_a_desktop_that_stores_text_at_once() {
        let Some((count, _)) = taken_offer() else {
            return;
        };
        let cleared = clear_named(CLIPBOARD);
        // As the virtual desktop takes an offer.
        assert!(sdl3::clipboard::set_text(b"outdated"));
        settle_offer(count, true);
        publish_pending();
        assert_eq!(sdl3::clipboard::has_text(), Some(false));
        assert_eq!(change_count_of(CLIPBOARD), cleared);
    }

    #[test]
    fn a_promise_fulfilled_during_an_offer_needs_no_new_one() {
        let Some((count, flavors)) = taken_offer() else {
            return;
        };
        put_flavor(CLIPBOARD, PNG.as_bytes(), b"kept".to_vec());
        settle_offer(count, offer_to_desktop(flavors));
        assert!(take_pending_offer().is_none());
        let image = sdl3::clipboard::data_for_test("image/png");
        assert_eq!(image.as_deref(), Some(&b"kept"[..]));
    }

    #[test]
    fn text_the_desktop_holds_after_refusing_an_offer_is_no_new_copy() {
        let Some((count, _)) = taken_offer() else {
            return;
        };
        assert!(sdl3::clipboard::set_text(b"what it kept"));
        settle_offer(count, false);
        assert_eq!(change_count_of(CLIPBOARD), count);
    }

    /// `text` has no answer for our own offer, which must not pass for none.
    #[test]
    fn a_refused_offer_keeps_the_text_of_one_already_made() {
        if desktop_backed_general_board().is_none() {
            return;
        }
        clear_named(CLIPBOARD);
        put_flavor(CLIPBOARD, STRING.as_bytes(), b"ours".to_vec());
        let count = change_count_of(CLIPBOARD);
        settle_offer(count, false);
        assert!(sdl3::clipboard::set_text(b"ours"));
        assert_eq!(change_count_of(CLIPBOARD), count);
    }

    #[test]
    fn text_copied_elsewhere_again_after_a_promise_is_a_new_copy() {
        if desktop_backed_general_board().is_none() {
            return;
        }
        assert!(sdl3::clipboard::set_text(b"theirs"));
        promise_flavor(CLIPBOARD, STRING.as_bytes(), (1, 1));
        publish_pending();
        assert!(sdl3::clipboard::owned());
        assert!(sdl3::clipboard::set_text(b"theirs"));
        assert_eq!(general_text().as_deref(), Some(&b"theirs"[..]));
    }

    #[test]
    fn text_that_cannot_be_offered_withdraws_what_it_replaces() {
        if desktop_backed_general_board().is_none() {
            return;
        }
        put_flavor(CLIPBOARD, STRING.as_bytes(), b"old".to_vec());
        put_flavor(CLIPBOARD, STRING.as_bytes(), b"one\0two".to_vec());
        assert!(!sdl3::clipboard::owned());
        assert_eq!(general_text().as_deref(), Some(&b"one\0two"[..]));
    }

    #[test]
    fn carbon_clipboard_name_resolves_to_the_general_pasteboard() {
        crate::bootstrap();
        let carbon_name = corefoundation::string::from_bytes(CLIPBOARD_NAME.as_bytes(), false);
        // SAFETY: the class methods' signatures, and a string made above.
        let (general, named_general) = unsafe {
            (
                general_pasteboard(std::ptr::null_mut(), objc::sel::get("generalPasteboard")),
                pasteboard_with_name(
                    std::ptr::null_mut(),
                    objc::sel::get("pasteboardWithName:"),
                    carbon_name as Id,
                ),
            )
        };
        assert_eq!(general, named_general);
    }

    #[test]
    fn named_pasteboards_keep_data_and_support_object_reading() {
        crate::bootstrap();
        let name = corefoundation::string::from_bytes(b"pasteboard-test", false) as Id;
        let board = unsafe {
            pasteboard_with_name(
                std::ptr::null_mut(),
                objc::sel::get("pasteboardWithName:"),
                name,
            )
        };
        let ty = corefoundation::string::from_bytes(STRING.as_bytes(), false) as Id;
        let data = collections::new_data(b"bytes".to_vec()) as Id;
        assert_eq!(
            unsafe { set_data(board, objc::sel::get("setData:forType:"), data, ty) },
            1
        );
        let copied = unsafe { data_for_type(board, objc::sel::get("dataForType:"), ty) };
        assert_eq!(
            unsafe { collections::data(copied as CFTypeRef) }.expect("data"),
            b"bytes"
        );

        let string = corefoundation::string::from_bytes(b"object", false) as Id;
        let objects =
            collections::new_array(&[string as CFTypeRef], Policy::from_type_callbacks(), false)
                as Id;
        assert_eq!(
            unsafe { write_objects(board, objc::sel::get("writeObjects:"), objects) },
            1
        );
        let string_class = objc::class::ptr(objc::class::lookup(c"NSString").expect("NSString"));
        let classes = collections::new_array(
            &[string_class as CFTypeRef],
            Policy::from_type_callbacks(),
            false,
        ) as Id;
        assert_eq!(
            unsafe {
                can_read_objects(
                    board,
                    objc::sel::get("canReadObjectForClasses:options:"),
                    classes,
                    std::ptr::null_mut(),
                )
            },
            1
        );
        let read = unsafe {
            read_objects(
                board,
                objc::sel::get("readObjectsForClasses:options:"),
                classes,
                std::ptr::null_mut(),
            )
        };
        let read = unsafe { collections::array(read as CFTypeRef) }.expect("array");
        assert_eq!(
            unsafe { foundation::string::bytes(read.values[0] as Id) },
            b"object"
        );
    }

    fn item_string(item: Id) -> Option<Vec<u8>> {
        let ty = corefoundation::string::from_bytes(STRING.as_bytes(), false) as Id;
        // SAFETY: `-stringForType:` on an `NSPasteboardItem`.
        let read = unsafe { item_string_for_type(item, objc::sel::get("stringForType:"), ty) };
        (!read.is_null()).then(|| unsafe { foundation::string::bytes(read) })
    }

    /// Each written string is its own item, and an item stops answering once
    /// its board is cleared.
    #[test]
    fn pasteboard_items_split_written_strings_and_go_stale_on_change() {
        crate::bootstrap();
        let name = corefoundation::string::from_bytes(b"pasteboard-items-test", false) as Id;
        let board = unsafe {
            pasteboard_with_name(
                std::ptr::null_mut(),
                objc::sel::get("pasteboardWithName:"),
                name,
            )
        };
        let sel = objc::sel::get("pasteboardItems");
        unsafe { clear_contents(board, objc::sel::get("clearContents")) };
        let empty = unsafe { pasteboard_items(board, sel) };
        assert!(
            unsafe { collections::array(empty as CFTypeRef) }
                .expect("array")
                .values
                .is_empty()
        );

        let first = corefoundation::string::from_bytes(b"first", false);
        let second = corefoundation::string::from_bytes(b"second", false);
        let objects =
            collections::new_array(&[first, second], Policy::from_type_callbacks(), false) as Id;
        assert_eq!(
            unsafe { write_objects(board, objc::sel::get("writeObjects:"), objects) },
            1
        );
        let items = unsafe { pasteboard_items(board, sel) };
        let items = unsafe { collections::array(items as CFTypeRef) }.expect("array");
        let items: Vec<Id> = items.values.iter().map(|item| *item as Id).collect();
        assert_eq!(items.len(), 2);
        assert_eq!(item_string(items[0]).as_deref(), Some(&b"first"[..]));
        assert_eq!(item_string(items[1]).as_deref(), Some(&b"second"[..]));

        unsafe { clear_contents(board, objc::sel::get("clearContents")) };
        assert_eq!(item_string(items[0]), None);
        let types = unsafe { item_types(items[1], objc::sel::get("types")) };
        assert!(
            unsafe { collections::array(types as CFTypeRef) }
                .expect("array")
                .values
                .is_empty()
        );
    }

    /// An item made by the program carries all its flavours onto the board,
    /// and is the board's from then on.
    #[test]
    fn written_items_keep_their_flavours_and_become_read_only() {
        crate::bootstrap();
        let name = corefoundation::string::from_bytes(b"pasteboard-write-items", false) as Id;
        let board = unsafe {
            pasteboard_with_name(
                std::ptr::null_mut(),
                objc::sel::get("pasteboardWithName:"),
                name,
            )
        };
        let text = corefoundation::string::from_bytes(STRING.as_bytes(), false) as Id;
        let html = corefoundation::string::from_bytes(HTML.as_bytes(), false) as Id;
        let item = objc::object::create_instance(item_class(), 0);
        let set_string = objc::sel::get("setString:forType:");
        let value = corefoundation::string::from_bytes(b"plain", false) as Id;
        assert_eq!(unsafe { item_set_string(item, set_string, value, text) }, 1);
        let markup = collections::new_data(b"<b>bold</b>".to_vec()) as Id;
        assert_eq!(
            unsafe { item_set_data(item, objc::sel::get("setData:forType:"), markup, html) },
            1
        );
        let second = corefoundation::string::from_bytes(b"second", false);
        let objects = collections::new_array(
            &[item as CFTypeRef, second],
            Policy::from_type_callbacks(),
            false,
        ) as Id;
        assert_eq!(
            unsafe { write_objects(board, objc::sel::get("writeObjects:"), objects) },
            1
        );

        let read = unsafe { data_for_type(board, objc::sel::get("dataForType:"), html) };
        assert_eq!(
            unsafe { collections::data(read as CFTypeRef) }.expect("data"),
            b"<b>bold</b>"
        );
        let items = unsafe { pasteboard_items(board, objc::sel::get("pasteboardItems")) };
        let items = unsafe { collections::array(items as CFTypeRef) }.expect("array");
        assert_eq!(items.values.len(), 2);
        assert_eq!(
            item_string(items.values[1] as Id).as_deref(),
            Some(&b"second"[..])
        );
        assert_eq!(item_string(item).as_deref(), Some(&b"plain"[..]));
        assert_eq!(unsafe { item_set_string(item, set_string, value, html) }, 0);
        // Already on a board, so it cannot be written again.
        assert_eq!(
            unsafe { write_objects(board, objc::sel::get("writeObjects:"), objects) },
            0
        );
    }
}
