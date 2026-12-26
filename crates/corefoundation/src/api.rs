// The C spellings are the interface; renaming them would only hide it.
#![allow(non_snake_case)]

use std::ffi::{c_char, c_void};

use objc::object::Id;

use crate::base::{CFIndex, CFTypeID, CFTypeRef};
use crate::string;

/// `Boolean`, which is one byte.
pub type Boolean = u8;

/// Everything a `CFCreate` call ignores about its allocator.
///
/// Apple's allocators exist so callers can account for or place framework
/// memory. This implementation supports its standard malloc-backed allocator
/// identities, but not arbitrary custom allocation callbacks.
pub type CFAllocatorRef = *const c_void;

/// `CFAllocatorDeallocateCallBack`: `void (*)(void *ptr, void *info)`.
pub type CFAllocatorDeallocateCallBack = unsafe extern "C" fn(*mut c_void, *mut c_void);

/// `CFAllocatorContext`. Only `info` and `deallocate` are read; the other
/// callbacks are listed for the layout.
#[repr(C)]
pub struct CFAllocatorContext {
    pub version: CFIndex,
    pub info: *mut c_void,
    pub retain: *const c_void,
    pub release: *const c_void,
    pub copy_description: *const c_void,
    pub allocate: *const c_void,
    pub reallocate: *const c_void,
    pub deallocate: Option<CFAllocatorDeallocateCallBack>,
    pub preferred_size: *const c_void,
}

/// An allocator object: what a custom allocator's context leaves behind.
#[repr(C)]
struct AllocatorBody {
    isa: *const objc::class::Class,
    info: *mut c_void,
    deallocate: Option<CFAllocatorDeallocateCallBack>,
}

/// `kCFAllocatorDefault` is a NULL sentinel; `CFAllocatorGetDefault()` instead
/// returns the non-null system-default singleton.
fn allocator_class() -> &'static objc::class::Class {
    crate::base::register(c"__NSCFAllocator", None, size_of::<AllocatorBody>(), true)
}

pub unsafe extern "C" fn CFAllocatorGetTypeID() -> CFTypeID {
    crate::base::type_id(allocator_class())
}

pub unsafe extern "C" fn CFAllocatorGetDefault() -> CFAllocatorRef {
    standard_allocator(StandardAllocator::SystemDefault)
}

/// Distinguished singleton allocators exported as CFAllocatorRef globals.
/// Unlike the default (NULL), these must remain distinguishable from custom
/// allocators and from kCFAllocatorNull, which cannot allocate memory.
#[derive(Clone, Copy)]
pub enum StandardAllocator {
    SystemDefault,
    Malloc,
    MallocZone,
    Null,
}

pub fn standard_allocator(kind: StandardAllocator) -> CFAllocatorRef {
    use std::sync::OnceLock;
    static SYSTEM: OnceLock<usize> = OnceLock::new();
    static MALLOC: OnceLock<usize> = OnceLock::new();
    static ZONE: OnceLock<usize> = OnceLock::new();
    static NULL: OnceLock<usize> = OnceLock::new();
    let cell = match kind {
        StandardAllocator::SystemDefault => &SYSTEM,
        StandardAllocator::Malloc => &MALLOC,
        StandardAllocator::MallocZone => &ZONE,
        StandardAllocator::Null => &NULL,
    };
    *cell.get_or_init(|| {
        let object = objc::object::create_instance(allocator_class(), 0);
        // Standard allocator globals are process-lifetime singletons; a
        // client's CFRelease must never invalidate their exported pointers.
        objc::arc::make_immortal(object);
        object as usize
    }) as CFAllocatorRef
}

pub fn supports_malloc_allocator(allocator: CFAllocatorRef) -> bool {
    allocator.is_null()
        || [
            StandardAllocator::SystemDefault,
            StandardAllocator::Malloc,
            StandardAllocator::MallocZone,
        ]
        .into_iter()
        .any(|kind| allocator == standard_allocator(kind))
}

/// The allocator to hand a host framework in place of `allocator`.
///
/// This runtime's allocators are its own objects, which the host's
/// CoreFoundation would read as its own `CFAllocator`. A standard one maps to
/// the host's global of the same name, and any other to null - the host's
/// default - since this runtime does not allocate through custom callbacks
/// either. Null, and an allocator the host made, pass through.
#[cfg(target_os = "macos")]
pub fn host_allocator(allocator: CFAllocatorRef) -> CFAllocatorRef {
    // SAFETY: null or an allocator object, whose first word is readable.
    if allocator.is_null() || unsafe { crate::foreign::is(allocator) } {
        return allocator;
    }
    [
        (
            StandardAllocator::SystemDefault,
            c"kCFAllocatorSystemDefault",
        ),
        (StandardAllocator::Malloc, c"kCFAllocatorMalloc"),
        (StandardAllocator::MallocZone, c"kCFAllocatorMallocZone"),
        (StandardAllocator::Null, c"kCFAllocatorNull"),
    ]
    .into_iter()
    .find(|(kind, _)| allocator == standard_allocator(*kind))
    .and_then(|(_, name)| crate::foreign::entry(name))
    // SAFETY: each of those names is a `CFAllocatorRef` variable.
    .map_or(std::ptr::null(), |cell| unsafe {
        *(cell as *const CFAllocatorRef)
    })
}

/// Off Darwin there is no host CoreFoundation to hand an allocator to.
#[cfg(not(target_os = "macos"))]
pub fn host_allocator(allocator: CFAllocatorRef) -> CFAllocatorRef {
    allocator
}

/// `CFAllocatorRef CFAllocatorCreate(CFAllocatorRef, CFAllocatorContext *)`.
///
/// The context's `info` and `deallocate` are kept, so a "no copy" constructor
/// can hand a buffer back to its deallocator.
///
/// FIXME (ACCURACY): the `retain`, `release`, `allocate` and `reallocate`
/// callbacks are never called. Every object here owns its storage, so nothing
/// is allocated through a custom allocator, and `info` is held unretained.
pub unsafe extern "C" fn CFAllocatorCreate(
    _allocator: CFAllocatorRef,
    context: *const CFAllocatorContext,
) -> CFAllocatorRef {
    // SAFETY: `AllocatorBody` begins with `isa` and is the layout
    // `allocator_class` was registered with.
    let body: *mut AllocatorBody = unsafe { crate::base::allocate(allocator_class()) };
    if !body.is_null() && !context.is_null() {
        // SAFETY: a fresh instance, and the caller's live context.
        unsafe {
            (*body).info = (*context).info;
            (*body).deallocate = (*context).deallocate;
        }
    }
    body as CFAllocatorRef
}

/// Give `buffer` to `deallocator`, as an object made by a "no copy" constructor
/// does once it is done with the buffer.
///
/// The objects here copy the bytes, so they are done with it at once. Apple's
/// CoreFoundation does the same whenever it cannot keep the buffer as it is.
///
/// # Safety
///
/// `buffer` is non-null and is the caller's to give away under `deallocator`.
pub(crate) unsafe fn give_back(deallocator: CFAllocatorRef, buffer: *mut c_void) {
    if deallocator == standard_allocator(StandardAllocator::Null) {
        return;
    }
    if supports_malloc_allocator(deallocator) {
        // SAFETY: the caller's `malloc` block, which it gave away.
        return unsafe { objc::allocator::guest_free(buffer) };
    }
    #[cfg(target_os = "macos")]
    // SAFETY: an allocator object, whose first word is readable.
    if unsafe { crate::foreign::is(deallocator) } {
        let Some(f) = crate::foreign::entry(c"CFAllocatorDeallocate") else {
            objc::fail!(
                "a \"no copy\" constructor: the deallocator is not this runtime's and there \
                 is no host CoreFoundation to pass it to"
            );
        };
        // SAFETY: `void CFAllocatorDeallocate(CFAllocatorRef, void *)`, with the
        // host's own allocator.
        let f: unsafe extern "C" fn(CFAllocatorRef, *mut c_void) =
            unsafe { std::mem::transmute(f) };
        return unsafe { f(deallocator, buffer) };
    }
    // SAFETY: neither a standard nor a foreign allocator, so one
    // `CFAllocatorCreate` made.
    let body = unsafe { &*(deallocator as *const AllocatorBody) };
    if let Some(deallocate) = body.deallocate {
        // SAFETY: the callback the allocator's creator supplied, as declared.
        unsafe { deallocate(buffer, body.info) };
    }
}

/// Hand a foreign object back to the CoreFoundation that made it.
///
/// Returns whether it did. See [`crate::foreign`]: the alternative is reading
/// Apple's object as one of this runtime's, which walks a class structure that
/// is not there.
#[cfg(target_os = "macos")]
unsafe fn forwarded(name: &std::ffi::CStr, object: CFTypeRef) -> bool {
    // SAFETY: null or an object.
    if !unsafe { crate::foreign::is(object) } {
        return false;
    }
    if std::env::var_os("ROSEMARY_TRACE_FOREIGN_CF").is_some() {
        eprintln!(
            "rosemary: foreign CoreFoundation {}({object:p})",
            name.to_string_lossy()
        );
    }
    // A handle of this tree's that has no isa to read. Nothing to forward and
    // nothing to count: see [`crate::base::is_opaque`].
    if crate::base::is_opaque(object) {
        return true;
    }
    if !crate::foreign::forwarding() {
        objc::fail!(
            "{}: the object is not this runtime's, and ROSEMARY_NO_FOREIGN forbids passing it to \
             the CoreFoundation that made it",
            name.to_string_lossy()
        );
    }
    let Some(f) = crate::foreign::entry(name) else {
        objc::fail!(
            "{}: the object is not this runtime's and there is no host CoreFoundation to pass it \
             to",
            name.to_string_lossy()
        );
    };
    // SAFETY: every entry point forwarded here is `void (*)(CFTypeRef)` in the
    // one respect that matters - one pointer argument - and a return value the
    // caller does not read.
    unsafe {
        let f: unsafe extern "C" fn(CFTypeRef) -> CFTypeRef = std::mem::transmute(f);
        f(object);
    }
    true
}

/// Off Darwin every object the guest holds is this runtime's, so there is
/// nothing to forward and nothing to check for.
#[cfg(not(target_os = "macos"))]
unsafe fn forwarded(_name: &std::ffi::CStr, object: CFTypeRef) -> bool {
    // The opaque handles are here too - `IOHIDDeviceRef` is one on every host -
    // even though a foreign object is not.
    crate::base::is_opaque(object)
}

pub unsafe extern "C" fn CFRetain(object: CFTypeRef) -> CFTypeRef {
    if unsafe { forwarded(c"CFRetain", object) } {
        return object;
    }
    objc::arc::retain(object as Id) as CFTypeRef
}

pub unsafe extern "C" fn CFRelease(object: CFTypeRef) {
    if unsafe { forwarded(c"CFRelease", object) } {
        return;
    }
    objc::arc::release(object as Id);
}

pub unsafe extern "C" fn CFAutorelease(object: CFTypeRef) -> CFTypeRef {
    if unsafe { forwarded(c"CFAutorelease", object) } {
        return object;
    }
    objc::arc::autorelease(object as Id) as CFTypeRef
}

/// `CFTypeRef CFMakeCollectable(CFTypeRef cf)`.
///
/// Handed an object to garbage collection under the collector Apple removed;
/// without one, `CFRuntime.c` answers `cf` itself, retain count untouched.
pub unsafe extern "C" fn CFMakeCollectable(object: CFTypeRef) -> CFTypeRef {
    object
}

pub unsafe extern "C" fn CFGetRetainCount(object: CFTypeRef) -> CFIndex {
    if crate::base::is_opaque(object) {
        return 1;
    }
    objc::arc::retain_count(object as Id) as CFIndex
}

pub unsafe extern "C" fn CFGetTypeID(object: CFTypeRef) -> CFTypeID {
    if let Some(type_id) = crate::base::opaque_type_id(object) {
        return type_id;
    }
    // SAFETY: an object this runtime allocated.
    unsafe { crate::base::class_of(object) }.map_or(0, crate::base::type_id_of)
}

/// `void CFShow(CFTypeRef)`: the object's description on stderr, or `(null)`.
pub unsafe extern "C" fn CFShow(object: CFTypeRef) {
    // SAFETY: as `CFCopyDescription`'s caller states.
    let description = unsafe { CFCopyDescription(object) };
    // SAFETY: null or a string `CFCopyDescription` made.
    let text = unsafe { crate::string::as_string(description) }.map_or_else(
        || "(null)".to_string(),
        |s| String::from_utf8_lossy(&s.utf8()).into_owned(),
    );
    eprintln!("{text}");
    if !description.is_null() {
        // SAFETY: the copy above is this call's own.
        unsafe { CFRelease(description) };
    }
}

/// `CFStringRef CFCopyDescription(CFTypeRef)`: NULL for NULL, as CFRuntime.c
/// answers, and otherwise the object's `-description`, retained - the
/// `_copyDescription` CF sends a bridged object. A handle with no class gets
/// CF's default form, `<CFType 0x... [allocator]>`.
pub unsafe extern "C" fn CFCopyDescription(object: CFTypeRef) -> CFTypeRef {
    if object.is_null() {
        return std::ptr::null();
    }
    if crate::base::is_opaque(object) {
        // FIXME (ACCURACY): CF prints the allocator's address; none is tracked
        // for an opaque handle, so it reads as the null allocator.
        let text = format!("<CFType {object:p} [0x0]>");
        let units: Vec<u16> = text.encode_utf16().collect();
        return crate::string::from_utf16(&units);
    }
    // SAFETY: a live object; `-description` is `id (*)(id, SEL)`.
    let description =
        unsafe { crate::send::send0_usize(object as Id, objc::sel::get("description")) } as Id;
    objc::arc::retain(description) as CFTypeRef
}

/// `CFEqual`, which is `-isEqual:` and nothing more.
///
/// Two strings with the same characters are equal, because `__NSCFString`
/// overrides `-isEqual:`; two objects of any other type are equal when they are
/// the same object, because `NSObject`'s does.
pub unsafe extern "C" fn CFEqual(a: CFTypeRef, b: CFTypeRef) -> Boolean {
    if a == b {
        return 1;
    }
    if a.is_null() || b.is_null() {
        return 0;
    }
    if crate::base::is_opaque(a) || crate::base::is_opaque(b) {
        return 0;
    }
    // SAFETY: two live objects; `-isEqual:` is `BOOL (*)(id, SEL, id)`.
    unsafe { crate::send::send1_bool(a as Id, objc::sel::get("isEqual:"), b as usize) as Boolean }
}

pub unsafe extern "C" fn CFHash(object: CFTypeRef) -> usize {
    if object.is_null() {
        return 0;
    }
    if crate::base::is_opaque(object) {
        return object as usize;
    }
    // SAFETY: a live object; `-hash` is `NSUInteger (*)(id, SEL)`.
    unsafe { crate::send::send0_usize(object as Id, objc::sel::get("hash")) }
}

//

pub unsafe extern "C" fn CFStringGetTypeID() -> CFTypeID {
    string::type_id_of_strings()
}

pub unsafe extern "C" fn CFStringCreateWithCString(
    _allocator: CFAllocatorRef,
    cstr: *const c_char,
    encoding: u32,
) -> CFTypeRef {
    // SAFETY: a NUL-terminated string or null.
    let Some(bytes) = (unsafe { string::cstr_bytes(cstr) }) else {
        return std::ptr::null();
    };
    string::from_encoded(bytes, encoding)
}

pub unsafe extern "C" fn CFStringCreateWithFileSystemRepresentation(
    _allocator: CFAllocatorRef,
    path: *const c_char,
) -> CFTypeRef {
    // SAFETY: a NUL-terminated filesystem path.
    let Some(bytes) = (unsafe { string::cstr_bytes(path) }) else {
        return std::ptr::null();
    };
    string::from_bytes(bytes, false)
}

/// `CFStringCreateWithCStringNoCopy`, which copies here.
///
/// The string owns the buffer from here on unless `contents_deallocator` is
/// `kCFAllocatorNull`, so the copy is followed by [`give_back`]. A failed
/// creation leaves the buffer to the caller.
pub unsafe extern "C" fn CFStringCreateWithCStringNoCopy(
    allocator: CFAllocatorRef,
    cstr: *const c_char,
    encoding: u32,
    contents_deallocator: CFAllocatorRef,
) -> CFTypeRef {
    let string = unsafe { CFStringCreateWithCString(allocator, cstr, encoding) };
    if !string.is_null() {
        // SAFETY: the caller handed the buffer over with the string.
        unsafe { give_back(contents_deallocator, cstr.cast_mut().cast()) };
    }
    string
}

pub unsafe extern "C" fn CFStringCreateWithBytes(
    _allocator: CFAllocatorRef,
    bytes: *const u8,
    length: CFIndex,
    encoding: u32,
    _external_representation: Boolean,
) -> CFTypeRef {
    if bytes.is_null() || length < 0 {
        return std::ptr::null();
    }
    // SAFETY: the caller says `bytes` covers `length` bytes.
    let slice = unsafe { std::slice::from_raw_parts(bytes, length as usize) };
    string::from_encoded(slice, encoding)
}

/// `CFStringCreateWithCharactersNoCopy`: copied, and the buffer given back, as
/// [`CFStringCreateWithCStringNoCopy`] does.
pub unsafe extern "C" fn CFStringCreateWithCharactersNoCopy(
    allocator: CFAllocatorRef,
    chars: *const u16,
    count: CFIndex,
    contents_deallocator: CFAllocatorRef,
) -> CFTypeRef {
    let string = unsafe { CFStringCreateWithCharacters(allocator, chars, count) };
    if !string.is_null() && !chars.is_null() {
        // SAFETY: the caller handed the buffer over with the string.
        unsafe { give_back(contents_deallocator, chars.cast_mut().cast()) };
    }
    string
}

/// `CFStringRef CFStringCreateWithCharacters(CFAllocatorRef, const UniChar *,
/// CFIndex numChars)`.
///
/// The characters are UTF-16 in this machine's order, and are kept that way: a
/// string built from code units is asked for its code units back, and going
/// through UTF-8 would lose an unpaired surrogate that a caller put there.
///
/// No characters is the empty string rather than null - `numChars` of zero is
/// how a caller spells one, and there is nothing to read at the pointer.
pub unsafe extern "C" fn CFStringCreateWithCharacters(
    _allocator: CFAllocatorRef,
    chars: *const u16,
    count: CFIndex,
) -> CFTypeRef {
    if count < 0 || (chars.is_null() && count > 0) {
        return std::ptr::null();
    }
    // SAFETY: the caller says `chars` covers `count` code units.
    let units = match count {
        0 => &[][..],
        _ => unsafe { std::slice::from_raw_parts(chars, count as usize) },
    };
    string::from_utf16(units)
}

/// `CFStringCreateCopy`, which keeps the original's representation.
///
/// A wide string copied to 8-bit would have its `length` become a count of
/// UTF-8 bytes rather than of characters, so a caller that copies a string and
/// asks its length would be told something different about the same characters.
pub unsafe extern "C" fn CFStringCreateCopy(
    _allocator: CFAllocatorRef,
    original: CFTypeRef,
) -> CFTypeRef {
    let Some(s) = (unsafe { string::as_string(original) }) else {
        return std::ptr::null();
    };
    match s.is_wide() {
        true => string::from_utf16(&s.utf16()),
        false => string::from_bytes(&s.utf8(), false),
    }
}

/// `CFStringCreateWithSubstring`, whose range is measured in UTF-16 units.
pub unsafe extern "C" fn CFStringCreateWithSubstring(
    _allocator: CFAllocatorRef,
    source: CFTypeRef,
    location: CFIndex,
    length: CFIndex,
) -> CFTypeRef {
    let (Ok(location), Ok(length)) = (usize::try_from(location), usize::try_from(length)) else {
        return std::ptr::null();
    };
    // SAFETY: a live string or null.
    let Some(source) = (unsafe { string::as_string(source) }) else {
        return std::ptr::null();
    };
    let units = source.utf16();
    let Some(end) = location
        .checked_add(length)
        .filter(|end| *end <= units.len())
    else {
        return std::ptr::null();
    };
    string::from_utf16(&units[location..end])
}

pub unsafe extern "C" fn CFStringGetLength(s: CFTypeRef) -> CFIndex {
    unsafe { string::as_string(s) }.map_or(0, |s| s.length())
}

pub unsafe extern "C" fn CFStringGetIntValue(value: CFTypeRef) -> i32 {
    // SAFETY: a string or null.
    let Some(value) = (unsafe { string::as_string(value) }) else {
        return 0;
    };
    let bytes = value.utf8();
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start();
    let end = text
        .char_indices()
        .position(|(index, ch)| !(ch.is_ascii_digit() || (index == 0 && matches!(ch, '+' | '-'))))
        .unwrap_or(text.len());
    text[..end].parse::<i64>().map_or(0, |number| number as i32)
}

pub unsafe extern "C" fn CFStringGetDoubleValue(value: CFTypeRef) -> f64 {
    // SAFETY: a string or null.
    let Some(value) = (unsafe { string::as_string(value) }) else {
        return 0.0;
    };
    let bytes = value.utf8();
    scan_double(&String::from_utf8_lossy(&bytes)).unwrap_or(0.0)
}

/// CF's double scanner: skip whitespace, then take `nan`/`inf` case-insensitively
/// or the longest prefix that strtod accepts. Without a locale the decimal
/// separator is always `.`.
fn scan_double(text: &str) -> Option<f64> {
    let text = text.trim_start();
    let special = text.get(..3).and_then(|word| {
        if word.eq_ignore_ascii_case("nan") {
            Some(f64::NAN)
        } else if word.eq_ignore_ascii_case("inf") {
            Some(f64::INFINITY)
        } else {
            None
        }
    });
    if special.is_some() {
        return special;
    }

    let bytes = text.as_bytes();
    let digits_from = |start: usize| {
        start
            + bytes[start..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count()
    };
    let sign_from =
        |start: usize| start + usize::from(matches!(bytes.get(start), Some(b'+' | b'-')));

    let integer_start = sign_from(0);
    let mut end = digits_from(integer_start);
    let mut has_digits = end > integer_start;
    if bytes.get(end) == Some(&b'.') {
        let fraction_end = digits_from(end + 1);
        has_digits |= fraction_end > end + 1;
        end = fraction_end;
    }
    if !has_digits {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let exponent_start = sign_from(end + 1);
        let exponent_end = digits_from(exponent_start);
        if exponent_end > exponent_start {
            end = exponent_end;
        }
    }
    text[..end].parse().ok()
}

/// `CFStringGetMaximumSizeForEncoding`.
///
/// A bound, not an answer: the caller adds one for the NUL and allocates that
/// much. `length` is in UTF-16 code units, so **three** bytes per unit is the
/// UTF-8 bound and not four - a code point that needs four bytes is a surrogate
/// pair and so costs two units. Apple's answers exactly this, and a caller that
/// sizes a buffer here and checks it against a length elsewhere would notice
/// the difference.
pub unsafe extern "C" fn CFStringGetMaximumSizeForEncoding(
    length: CFIndex,
    encoding: u32,
) -> CFIndex {
    if length < 0 {
        return 0;
    }
    match encoding {
        string::encoding::UTF8 => length * 3,
        // Two bytes a unit, and room for a byte-order mark.
        string::encoding::UTF16 | string::encoding::UTF16_BE | string::encoding::UTF16_LE => {
            length * 2 + 2
        }
        string::encoding::UTF32 | string::encoding::UTF32_BE | string::encoding::UTF32_LE => {
            length * 4 + 4
        }
        _ => length,
    }
}

/// `CFStringGetCString`: copy the characters into the caller's buffer.
///
/// `false` when they do not fit, having written nothing - which is the contract,
/// and the reason a caller that ignores the return prints an empty string rather
/// than a truncated one.
pub unsafe extern "C" fn CFStringGetCString(
    s: CFTypeRef,
    buffer: *mut c_char,
    buffer_size: CFIndex,
    encoding: u32,
) -> Boolean {
    let string = s;
    let Some(s) = (unsafe { string::as_string(string) }) else {
        return 0;
    };
    if buffer.is_null() || buffer_size <= 0 {
        return 0;
    }
    let bytes = match encoding {
        string::encoding::UTF8 => s.utf8(),
        // Apple encodes these as `CFStringGetBytes` does, without a byte-order
        // mark, and terminates them with a single NUL byte all the same. The
        // JDK reads file names back through `kCFStringEncodingUnicode` this way.
        e if e == string::encoding::UTF16
            || e == string::encoding::UTF16_BE
            || e == string::encoding::UTF16_LE
            || e == string::encoding::UTF32
            || e == string::encoding::UTF32_BE
            || e == string::encoding::UTF32_LE =>
        {
            let length = s.units().len() as CFIndex;
            let mut used = 0;
            // SAFETY: the caller's buffer, less the byte the NUL needs.
            let converted = unsafe {
                CFStringGetBytes(
                    string,
                    0,
                    length,
                    e,
                    0,
                    0,
                    buffer.cast(),
                    buffer_size - 1,
                    &mut used,
                )
            };
            if converted != length {
                return 0;
            }
            // SAFETY: `used` is at most `buffer_size - 1`.
            unsafe { *buffer.add(used as usize) = 0 };
            return 1;
        }
        e if crate::eightbit::is_table(e) => {
            let encoded: Option<Vec<u8>> = s
                .units()
                .into_iter()
                .map(|u| crate::eightbit::encode(u, e))
                .collect();
            match encoded {
                Some(bytes) => bytes,
                None => return 0,
            }
        }
        _ => return 0,
    };
    if bytes.len() + 1 > buffer_size as usize {
        return 0;
    }
    // SAFETY: the caller says `buffer` covers `buffer_size` bytes, and the copy
    // plus its NUL fits inside that, as just checked.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.cast(), bytes.len());
        *buffer.add(bytes.len()) = 0;
    }
    1
}

/// `CFStringGetCStringPtr`: the bytes if they are already there, and null
/// otherwise.
///
/// Null is a legitimate answer and a caller must handle it; one that does not is
/// broken on Apple's CoreFoundation too.
pub unsafe extern "C" fn CFStringGetCStringPtr(s: CFTypeRef, encoding: u32) -> *const c_char {
    unsafe { string::as_string(s) }.map_or(std::ptr::null(), |s| s.c_string(encoding))
}

/// `CFStringGetBytes`: the general form, which reports how much it moved.
/// `CFStringGetBytes`: the range's characters in an encoding, and how many of
/// them fit.
///
/// The return is *characters converted*, which is not the byte count a caller
/// gets in `usedBufLen` and is not the whole range either when the buffer runs
/// out - a caller that trusts one for the other reads past what it was given.
pub unsafe extern "C" fn CFStringGetBytes(
    s: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    encoding: u32,
    _loss_byte: u8,
    external_representation: Boolean,
    buffer: *mut u8,
    max_buffer_length: CFIndex,
    used_buffer_length: *mut CFIndex,
) -> CFIndex {
    let Some(s) = (unsafe { string::as_string(s) }) else {
        return 0;
    };
    let start = range_location.max(0) as usize;
    let length = range_length.max(0) as usize;

    // Bytes to write, and how many bytes one character of them takes: the two
    // together are what turns a truncated buffer back into a character count.
    let (wanted, per_character, prefix) = match encoding {
        string::encoding::UTF8
        | string::encoding::ASCII
        | string::encoding::ISO_LATIN_1
        | string::encoding::MAC_ROMAN
        | string::encoding::WINDOWS_LATIN1 => {
            // SAFETY: the caller's buffer and out-parameter, as for the others.
            return unsafe {
                get_bytes_by_character(
                    &s.units(),
                    start,
                    length,
                    encoding,
                    _loss_byte,
                    buffer,
                    max_buffer_length,
                    used_buffer_length,
                )
            };
        }
        string::encoding::UTF16 | string::encoding::UTF16_BE | string::encoding::UTF16_LE => {
            let units = s.units();
            if start > units.len() {
                return 0;
            }
            let end = (start + length).min(units.len());
            // A byte-order mark, and only where Apple writes one: the plain
            // UTF-16 encoding asked for as an external representation. The two
            // explicit orders say their order in their name.
            let mark = external_representation != 0 && encoding == string::encoding::UTF16;
            let big_endian = encoding == string::encoding::UTF16_BE;
            let mut bytes = Vec::with_capacity((end - start) * 2 + 2 * mark as usize);
            for unit in mark
                .then_some(BYTE_ORDER_MARK)
                .iter()
                .chain(&units[start..end])
            {
                match big_endian {
                    true => bytes.extend_from_slice(&unit.to_be_bytes()),
                    false => bytes.extend_from_slice(&unit.to_le_bytes()),
                }
            }
            (bytes, 2, 2 * mark as usize)
        }
        string::encoding::UTF32 | string::encoding::UTF32_BE | string::encoding::UTF32_LE => {
            // SAFETY: the caller's buffer and out-parameter, as for the others.
            return unsafe {
                get_bytes_utf32(
                    &s.units(),
                    start,
                    length,
                    encoding,
                    _loss_byte,
                    external_representation != 0,
                    buffer,
                    max_buffer_length,
                    used_buffer_length,
                )
            };
        }
        // An encoding with no table here converts nothing, which is what a
        // caller checking the return against zero already handles.
        _ => return 0,
    };

    // A null buffer is the caller asking how much room it needs.
    let moved = match buffer.is_null() {
        true => wanted.len(),
        false => {
            let room = max_buffer_length.max(0) as usize;
            // Whole characters only: half of one is not a character, and the
            // count returned below has to name what the caller can read.
            let moved = wanted.len().min(room);
            let moved = match moved >= prefix {
                true => prefix + (moved - prefix) / per_character * per_character,
                false => 0,
            };
            // SAFETY: the caller says `buffer` covers `max_buffer_length`
            // bytes, and `moved` is no more than that.
            unsafe { std::ptr::copy_nonoverlapping(wanted.as_ptr(), buffer, moved) };
            moved
        }
    };
    if !used_buffer_length.is_null() {
        // SAFETY: the caller's out-parameter.
        unsafe { *used_buffer_length = moved as CFIndex };
    }
    (moved.saturating_sub(prefix) / per_character) as CFIndex
}

/// `CFStringGetBytes` for UTF-8 and the one-byte encodings: the range is in
/// characters, as every range is, and each is converted whole - a buffer that
/// runs out, or a character the encoding lacks with no loss byte to stand in,
/// ends the conversion at the character before.
///
/// # Safety
///
/// `buffer` is null or holds `max_buffer_length` bytes; `used_buffer_length` is
/// null or writable.
#[allow(clippy::too_many_arguments)]
unsafe fn get_bytes_by_character(
    units: &[u16],
    start: usize,
    length: usize,
    encoding: u32,
    loss_byte: u8,
    buffer: *mut u8,
    max_buffer_length: CFIndex,
    used_buffer_length: *mut CFIndex,
) -> CFIndex {
    if start > units.len() {
        return 0;
    }
    let end = (start + length).min(units.len());
    let room = match buffer.is_null() {
        true => usize::MAX,
        false => max_buffer_length.max(0) as usize,
    };
    let (mut converted, mut used, mut at) = (0usize, 0usize, start);
    while at < end {
        // One character: a surrogate pair is two units and one character.
        let pair = at + 1 < end
            && (0xD800..0xDC00).contains(&units[at])
            && (0xDC00..0xE000).contains(&units[at + 1]);
        let span = 1 + pair as usize;
        let piece: Option<Vec<u8>> = match encoding {
            string::encoding::UTF8 => {
                Some(String::from_utf16_lossy(&units[at..at + span]).into_bytes())
            }
            _ if pair => None,
            code => crate::eightbit::encode(units[at], code).map(|b| vec![b]),
        };
        let piece = match piece {
            Some(piece) => piece,
            None if loss_byte != 0 => vec![loss_byte],
            None => break,
        };
        if used + piece.len() > room {
            break;
        }
        if !buffer.is_null() {
            // SAFETY: within the `room` bytes the caller provided.
            unsafe { std::ptr::copy_nonoverlapping(piece.as_ptr(), buffer.add(used), piece.len()) };
        }
        used += piece.len();
        converted += span;
        at += span;
    }
    if !used_buffer_length.is_null() {
        // SAFETY: the caller's out-parameter.
        unsafe { *used_buffer_length = used as CFIndex };
    }
    converted as CFIndex
}

/// U+FEFF, written first by the order-less Unicode encodings' external form.
const BYTE_ORDER_MARK: u16 = 0xFEFF;

/// `CFStringGetBytes` for the UTF-32 encodings, as Apple's
/// `__CFStringEncodeByteStream` does it: the return counts UTF-16 units, so a
/// surrogate pair is two characters written as one scalar. A half pair, which
/// a range can also produce by splitting one, is written as the loss byte's
/// value or, with no loss byte, ends the conversion.
///
/// # Safety
///
/// `buffer` is null or holds `max_buffer_length` bytes; `used_buffer_length` is
/// null or writable.
#[allow(clippy::too_many_arguments)]
unsafe fn get_bytes_utf32(
    units: &[u16],
    start: usize,
    length: usize,
    encoding: u32,
    loss_byte: u8,
    external_representation: bool,
    buffer: *mut u8,
    max_buffer_length: CFIndex,
    used_buffer_length: *mut CFIndex,
) -> CFIndex {
    const SCALAR_SIZE: usize = size_of::<u32>();
    if start > units.len() {
        return 0;
    }
    let end = (start + length).min(units.len());
    let room = match buffer.is_null() {
        true => usize::MAX,
        false => max_buffer_length.max(0) as usize,
    };
    let big_endian = encoding == string::encoding::UTF32_BE;
    let mut used = 0usize;
    let mut write = |scalar: u32| -> bool {
        if used + SCALAR_SIZE > room {
            return false;
        }
        let bytes = match big_endian {
            true => scalar.to_be_bytes(),
            false => scalar.to_le_bytes(),
        };
        if !buffer.is_null() {
            // SAFETY: within the `room` bytes the caller provided.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.add(used), SCALAR_SIZE) };
        }
        used += SCALAR_SIZE;
        true
    };
    // A byte-order mark only for the order-less encoding's external form, as
    // for UTF-16. It is not a character.
    if external_representation && encoding == string::encoding::UTF32 {
        write(u32::from(BYTE_ORDER_MARK));
    }
    let mut at = start;
    while at < end {
        let (scalar, span) = match char::decode_utf16(units[at..end].iter().copied()).next() {
            Some(Ok(c)) => (u32::from(c), c.len_utf16()),
            _ if loss_byte != 0 => (u32::from(loss_byte), 1),
            _ => break,
        };
        if !write(scalar) {
            break;
        }
        at += span;
    }
    if !used_buffer_length.is_null() {
        // SAFETY: the caller's out-parameter.
        unsafe { *used_buffer_length = used as CFIndex };
    }
    (at - start) as CFIndex
}

pub unsafe extern "C" fn CFStringCreateExternalRepresentation(
    _allocator: CFAllocatorRef,
    string: CFTypeRef,
    encoding: u32,
    loss_byte: u8,
) -> CFTypeRef {
    // SAFETY: a string or null.
    let Some(value) = (unsafe { crate::string::as_string(string) }) else {
        return std::ptr::null();
    };
    let length = value.length();
    let mut used = 0;
    // SAFETY: a sizing call writes only the local `used` value.
    let converted = unsafe {
        CFStringGetBytes(
            string,
            0,
            length,
            encoding,
            loss_byte,
            1,
            std::ptr::null_mut(),
            0,
            &mut used,
        )
    };
    if converted != length || used < 0 {
        return std::ptr::null();
    }
    let mut bytes = vec![0; used as usize];
    // SAFETY: the buffer has the exact size the sizing call returned.
    let converted = unsafe {
        CFStringGetBytes(
            string,
            0,
            length,
            encoding,
            loss_byte,
            1,
            bytes.as_mut_ptr(),
            used,
            &mut used,
        )
    };
    if converted != length {
        return std::ptr::null();
    }
    collections::new_data(bytes)
}

pub unsafe extern "C" fn CFStringCreateMutable(
    _allocator: CFAllocatorRef,
    _max_length: CFIndex,
) -> CFTypeRef {
    // The capacity is a hint Apple's uses to preallocate and this one ignores;
    // a `CFStringRef` with a maximum length is a thing a guest may then exceed,
    // and truncating silently is worse than reallocating.
    string::new_mutable()
}

/// `CFStringCreateMutableCopy(CFAllocatorRef, CFIndex maxLength, CFStringRef)`.
///
/// The maximum length is ignored for the reason [`CFStringCreateMutable`]
/// ignores it. The characters keep the representation the original had, so that
/// the length of the copy is the length of what it was copied from.
pub unsafe extern "C" fn CFStringCreateMutableCopy(
    _allocator: CFAllocatorRef,
    _max_length: CFIndex,
    original: CFTypeRef,
) -> CFTypeRef {
    let Some(s) = (unsafe { string::as_string(original) }) else {
        return std::ptr::null();
    };
    string::new_mutable_copy(s)
}

/// Add to a mutable string in the representation it already has.
///
/// An 8-bit string appended to in code units - or the reverse - would have its
/// `length` start counting something different from what it counted before.
///
/// # Safety
///
/// `target` is null or an object this runtime allocated.
unsafe fn append(target: CFTypeRef, tail_utf8: &[u8]) {
    let Some(a) = (unsafe { string::as_string(target) }) else {
        return;
    };
    if a.is_wide() {
        let mut units = a.utf16();
        units.extend(String::from_utf8_lossy(tail_utf8).encode_utf16());
        unsafe { string::set_utf16(target, &units) };
        return;
    }
    let mut joined = a.utf8();
    joined.extend_from_slice(tail_utf8);
    unsafe { string::set_bytes(target, &joined) };
}

pub unsafe extern "C" fn CFStringAppend(target: CFTypeRef, appended: CFTypeRef) {
    let (Some(a), Some(b)) = (unsafe { string::as_string(target) }, unsafe {
        string::as_string(appended)
    }) else {
        return;
    };
    // Both wide: the code units go across untouched, so an unpaired surrogate
    // survives the append rather than becoming a replacement character.
    if a.is_wide() && b.is_wide() {
        let mut units = a.utf16();
        units.extend_from_slice(&b.utf16());
        unsafe { string::set_utf16(target, &units) };
        return;
    }
    unsafe { append(target, &b.utf8()) };
}

/// Insert a string at a character boundary in a mutable string.
pub unsafe extern "C" fn CFStringInsert(target: CFTypeRef, index: CFIndex, inserted: CFTypeRef) {
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    // Read the inserted value first because it is allowed to alias `target`.
    let Some(inserted) = (unsafe { string::as_string(inserted) }) else {
        return;
    };
    let inserted_wide = inserted.is_wide();
    let inserted_units = inserted_wide.then(|| inserted.utf16());
    let inserted_bytes = (!inserted_wide).then(|| inserted.utf8());
    let Some(target_value) = (unsafe { string::as_string(target) }) else {
        return;
    };
    if target_value.is_wide() {
        let mut units = target_value.utf16();
        if index > units.len() {
            return;
        }
        let addition = inserted_units.unwrap_or_else(|| {
            String::from_utf8_lossy(inserted_bytes.as_deref().unwrap_or_default())
                .encode_utf16()
                .collect()
        });
        units.splice(index..index, addition);
        // SAFETY: the caller's target is a mutable string.
        unsafe { string::set_utf16(target, &units) };
        return;
    }
    let mut bytes = target_value.utf8();
    if index > bytes.len() {
        return;
    }
    let addition = inserted_bytes.unwrap_or_else(|| {
        String::from_utf16_lossy(inserted_units.as_deref().unwrap_or_default()).into_bytes()
    });
    bytes.splice(index..index, addition);
    // SAFETY: the caller's target is a mutable string.
    unsafe { string::set_bytes(target, &bytes) };
}

pub unsafe extern "C" fn CFStringDelete(target: CFTypeRef, location: CFIndex, length: CFIndex) {
    let (Ok(location), Ok(length)) = (usize::try_from(location), usize::try_from(length)) else {
        return;
    };
    // SAFETY: a live mutable string or null.
    let Some(value) = (unsafe { string::as_string(target) }) else {
        return;
    };
    if value.is_wide() {
        let mut units = value.utf16();
        let Some(end) = location
            .checked_add(length)
            .filter(|end| *end <= units.len())
        else {
            return;
        };
        units.drain(location..end);
        // SAFETY: the caller's target is a mutable string.
        unsafe { string::set_utf16(target, &units) };
        return;
    }
    let mut bytes = value.utf8();
    let Some(end) = location
        .checked_add(length)
        .filter(|end| *end <= bytes.len())
    else {
        return;
    };
    bytes.drain(location..end);
    // SAFETY: the caller's target is a mutable string.
    unsafe { string::set_bytes(target, &bytes) };
}

pub unsafe extern "C" fn CFStringAppendCString(
    target: CFTypeRef,
    cstr: *const c_char,
    _encoding: u32,
) {
    // SAFETY: a NUL-terminated string or null.
    let Some(bytes) = (unsafe { string::cstr_bytes(cstr) }) else {
        return;
    };
    unsafe { append(target, bytes) };
}

/// `void CFStringUppercase(CFMutableStringRef, CFLocaleRef locale)`. A null
/// locale is Unicode's own mapping, without any language's exceptions.
pub unsafe extern "C" fn CFStringUppercase(target: CFTypeRef, locale: CFTypeRef) {
    // SAFETY: the caller's string and locale.
    unsafe {
        recase(target, locale, |mapper, text, language| {
            mapper.uppercase_to_string(text, language).into_owned()
        })
    }
}

/// `void CFStringLowercase(CFMutableStringRef, CFLocaleRef locale)`, with the
/// same treatment of the locale as [`CFStringUppercase`].
pub unsafe extern "C" fn CFStringLowercase(target: CFTypeRef, locale: CFTypeRef) {
    // SAFETY: the caller's string and locale.
    unsafe {
        recase(target, locale, |mapper, text, language| {
            mapper.lowercase_to_string(text, language).into_owned()
        })
    }
}

/// One case mapping of a text in a language.
type CaseMapping = fn(
    icu_casemap::CaseMapperBorrowed<'static>,
    &str,
    &icu_locale_core::LanguageIdentifier,
) -> String;

/// Rewrite a mutable string through a case mapping.
///
/// # Safety
///
/// `target` is null or an object this runtime allocated; `locale` is null or a
/// live `CFLocale`.
unsafe fn recase(target: CFTypeRef, locale: CFTypeRef, map: CaseMapping) {
    let language = match locale.is_null() {
        true => None,
        // SAFETY: the caller's live locale.
        false => unsafe { locale_language(locale as Id) },
    };
    let language = icu_locale_core::LanguageIdentifier {
        language: language
            .and_then(|l| icu_locale_core::subtags::Language::try_from_utf8(&l).ok())
            .unwrap_or(icu_locale_core::subtags::Language::UNKNOWN),
        ..icu_locale_core::LanguageIdentifier::UNKNOWN
    };
    let mapper = icu_casemap::CaseMapperBorrowed::new();
    // SAFETY: the caller's string.
    unsafe { rewrite(target, |text| map(mapper, text, &language)) }
}

/// Rewrite a mutable string through a mapping, keeping the representation.
///
/// An immutable string is left alone rather than written through: Apple's would
/// be a crash, and there is nothing this can return to say so.
///
/// # Safety
///
/// `target` is null or an object this runtime allocated.
unsafe fn rewrite(target: CFTypeRef, map: impl Fn(&str) -> String) {
    let Some(s) = (unsafe { string::as_string(target) }) else {
        return;
    };
    if s.is_wide() {
        let mapped = map(&String::from_utf16_lossy(&s.utf16()));
        let units: Vec<u16> = mapped.encode_utf16().collect();
        unsafe { string::set_utf16(target, &units) };
        return;
    }
    let mapped = map(&String::from_utf8_lossy(&s.utf8()));
    unsafe { string::set_bytes(target, mapped.as_bytes()) };
}

/// The language subtag of a locale's identifier.
///
/// # Safety
///
/// `locale` is a live `CFLocale`.
unsafe fn locale_language(locale: Id) -> Option<Vec<u8>> {
    // SAFETY: a live object, and a method that takes nothing and answers one.
    let identifier =
        unsafe { crate::send::send0_usize(locale, objc::sel::get("localeIdentifier")) };
    // SAFETY: a string or nil.
    let mut identifier = unsafe { string::as_string(identifier as CFTypeRef) }?.utf8();
    let end = identifier
        .iter()
        .position(|b| !b.is_ascii_alphabetic())
        .unwrap_or(identifier.len());
    identifier.truncate(end);
    Some(identifier)
}

fn nfd(text: &str) -> String {
    icu_normalizer::DecomposingNormalizerBorrowed::new_nfd()
        .normalize(text)
        .into_owned()
}

fn nfkd(text: &str) -> String {
    icu_normalizer::DecomposingNormalizerBorrowed::new_nfkd()
        .normalize(text)
        .into_owned()
}

fn nfc(text: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned()
}

fn nfkc(text: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfkc()
        .normalize(text)
        .into_owned()
}

/// Decomposed, the nonspacing marks dropped, and composed again: what
/// "strip combining marks" and "strip diacritics" both do to text.
pub fn strip_marks(text: &str) -> String {
    use icu_properties::props::GeneralCategory;
    let categories = icu_properties::CodePointMapData::<GeneralCategory>::new();
    let bare: String = nfd(text)
        .chars()
        .filter(|c| categories.get(*c) != GeneralCategory::NonspacingMark)
        .collect();
    nfc(&bare)
}

/// `CFStringNormalizationForm`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NormalizationForm {
    D = 0,
    KD = 1,
    C = 2,
    KC = 3,
}

/// `text` in a Unicode normalization form.
pub fn normalize(text: &str, form: NormalizationForm) -> String {
    match form {
        NormalizationForm::D => nfd(text),
        NormalizationForm::KD => nfkd(text),
        NormalizationForm::C => nfc(text),
        NormalizationForm::KC => nfkc(text),
    }
}

/// `void CFStringNormalize(CFMutableStringRef, CFStringNormalizationForm)`.
pub unsafe extern "C" fn CFStringNormalize(target: CFTypeRef, form: CFIndex) {
    let map: fn(&str) -> String = match form {
        0 => nfd,
        1 => nfkd,
        2 => nfc,
        3 => nfkc,
        _ => return,
    };
    unsafe { rewrite(target, map) }
}

pub const TRANSFORM_STRIP_COMBINING_MARKS: &str = "kCFStringTransformStripCombiningMarks";
pub const TRANSFORM_STRIP_DIACRITICS: &str = "kCFStringTransformStripDiacritics";

/// `Boolean CFStringTransform(CFMutableStringRef, CFRange *range, CFStringRef
/// transform, Boolean reverse)`.
///
/// The transforms that drop marks are done; any other, and any reverse
/// transform, answers false and leaves the string as it was, which is what
/// Apple's does with a transform it cannot apply.
pub unsafe extern "C" fn CFStringTransform(
    target: CFTypeRef,
    range: *mut CFRange,
    transform: CFTypeRef,
    reverse: u8,
) -> u8 {
    let Some(name) = (unsafe { string::as_string(transform) }) else {
        return 0;
    };
    let name = String::from_utf8_lossy(&name.utf8()).into_owned();
    if reverse != 0
        || (name != TRANSFORM_STRIP_COMBINING_MARKS && name != TRANSFORM_STRIP_DIACRITICS)
    {
        return 0;
    }
    let Some(s) = (unsafe { string::as_string(target) }) else {
        return 0;
    };
    let units = s.utf16();
    let (start, length) = match unsafe { range.as_ref() } {
        Some(r) => (r.location.max(0) as usize, r.length.max(0) as usize),
        None => (0, units.len()),
    };
    let end = (start + length).min(units.len());
    let start = start.min(end);
    let middle = strip_marks(&String::from_utf16_lossy(&units[start..end]));
    let middle: Vec<u16> = middle.encode_utf16().collect();
    let mut out = units[..start].to_vec();
    out.extend_from_slice(&middle);
    out.extend_from_slice(&units[end..]);
    unsafe { string::set_utf16(target, &out) };
    // SAFETY: the caller's range, which says where the result now is.
    if let Some(r) = unsafe { range.as_mut() } {
        r.length = middle.len() as CFIndex;
    }
    1
}

/// `UniChar CFStringGetCharacterAtIndex(CFStringRef, CFIndex)`.
///
/// Zero for an index outside the string, which Apple's would fault on: there is
/// no character to answer with, and a caller reading past the length it was
/// given has already lost track of the string.
pub unsafe extern "C" fn CFStringGetCharacterAtIndex(s: CFTypeRef, index: CFIndex) -> u16 {
    let Some(s) = (unsafe { string::as_string(s) }) else {
        return 0;
    };
    match usize::try_from(index) {
        Ok(index) => s.units().get(index).copied().unwrap_or(0),
        Err(_) => 0,
    }
}

/// `void CFStringGetCharacters(CFStringRef, CFRange, UniChar *buffer)`, with the
/// range flattened into the two words it is passed in.
///
/// A range that is not inside the string writes nothing: the caller sized the
/// buffer from the range, so writing a shorter answer would leave it reading
/// characters it never received, and writing a longer one is the overflow.
pub unsafe extern "C" fn CFStringGetCharacters(
    s: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    buffer: *mut u16,
) {
    let Some(s) = (unsafe { string::as_string(s) }) else {
        return;
    };
    let (Ok(start), Ok(count)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
    ) else {
        return;
    };
    let units = s.units();
    if buffer.is_null() || start + count > units.len() {
        return;
    }
    // SAFETY: the caller states `buffer` holds the range's characters, and the
    // range has just been checked against the string.
    unsafe { std::ptr::copy_nonoverlapping(units[start..].as_ptr(), buffer, count) };
}

/// `const UniChar *CFStringGetCharactersPtr(CFStringRef)`.
///
/// The same contract as `CFStringGetCStringPtr`: the characters if they are
/// already there, and null rather than a conversion. An 8-bit string's bytes
/// are not `UniChar`s, so it has none to point at.
pub unsafe extern "C" fn CFStringGetCharactersPtr(s: CFTypeRef) -> *const u16 {
    unsafe { string::as_string(s) }.map_or(std::ptr::null(), |s| s.characters_ptr())
}

/// `void CFStringAppendCharacters(CFMutableStringRef, const UniChar *, CFIndex)`.
pub unsafe extern "C" fn CFStringAppendCharacters(
    target: CFTypeRef,
    chars: *const u16,
    count: CFIndex,
) {
    let Ok(count) = usize::try_from(count) else {
        return;
    };
    if chars.is_null() && count > 0 {
        return;
    }
    // SAFETY: the caller says `chars` covers `count` code units.
    let tail = match count {
        0 => &[][..],
        _ => unsafe { std::slice::from_raw_parts(chars, count) },
    };
    let Some(a) = (unsafe { string::as_string(target) }) else {
        return;
    };
    if a.is_wide() {
        let mut units = a.utf16();
        units.extend_from_slice(tail);
        unsafe { string::set_utf16(target, &units) };
        return;
    }
    unsafe { append(target, String::from_utf16_lossy(tail).as_bytes()) };
}

pub unsafe extern "C" fn CFStringCompare(a: CFTypeRef, b: CFTypeRef, options: u64) -> CFIndex {
    let (Some(a), Some(b)) = (unsafe { string::as_string(a) }, unsafe {
        string::as_string(b)
    }) else {
        return 0;
    };
    compare_units(&a.utf16(), &b.utf16(), options) as CFIndex
}

/// `Boolean CFStringHasPrefix(CFStringRef, CFStringRef)`, by UTF-16 unit as
/// Apple's compares.
pub unsafe extern "C" fn CFStringHasPrefix(string: CFTypeRef, prefix: CFTypeRef) -> Boolean {
    let (Some(s), Some(p)) = (unsafe { string::as_string(string) }, unsafe {
        string::as_string(prefix)
    }) else {
        return 0;
    };
    s.utf16().starts_with(&p.utf16()) as Boolean
}

/// `Boolean CFStringHasSuffix(CFStringRef, CFStringRef)`
pub unsafe extern "C" fn CFStringHasSuffix(string: CFTypeRef, suffix: CFTypeRef) -> Boolean {
    let (Some(s), Some(p)) = (unsafe { string::as_string(string) }, unsafe {
        string::as_string(suffix)
    }) else {
        return 0;
    };
    s.utf16().ends_with(&p.utf16()) as Boolean
}

#[repr(C)]
pub struct CFRange {
    pub location: CFIndex,
    pub length: CFIndex,
}

/// `Boolean CFStringFindWithOptions(CFStringRef, CFStringRef, CFRange,
/// CFStringCompareFlags, CFRange *)`: Apple's is the locale search without a
/// locale.
pub unsafe extern "C" fn CFStringFindWithOptions(
    searched: CFTypeRef,
    needle: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    options: u64,
    result: *mut CFRange,
) -> Boolean {
    // SAFETY: the caller's own arguments, passed on unchanged.
    unsafe {
        CFStringFindWithOptionsAndLocale(
            searched,
            needle,
            range_location,
            range_length,
            options,
            std::ptr::null(),
            result,
        )
    }
}

/// `Boolean CFStringFindWithOptionsAndLocale(CFStringRef, CFStringRef, CFRange,
/// CFStringCompareFlags, CFLocaleRef, CFRange *)`, with the range flattened.
///
/// The locale only decides how case folds; Apple's search does no collation,
/// and ignores `kCFCompareNumerically` and `kCFCompareForcedOrdering`.
pub unsafe extern "C" fn CFStringFindWithOptionsAndLocale(
    searched: CFTypeRef,
    needle: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    options: u64,
    locale: CFTypeRef,
    result: *mut CFRange,
) -> Boolean {
    let (Ok(start), Ok(length)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
    ) else {
        return 0;
    };
    // SAFETY: live strings or null.
    let (Some(searched), Some(needle)) = (unsafe { string::as_string(searched) }, unsafe {
        string::as_string(needle)
    }) else {
        return 0;
    };
    let units = searched.utf16();
    let Some(end) = start.checked_add(length).filter(|end| *end <= units.len()) else {
        return 0;
    };
    // SAFETY: the caller's locale, or null.
    let comparison = unsafe { comparison(locale, options) };
    let needle = needle.utf16();
    if needle.is_empty() {
        return 0;
    }
    let needle = folded(&needle, comparison);
    let Some(found) = search(&units, start..end, &needle, comparison) else {
        return 0;
    };
    if !result.is_null() {
        // SAFETY: the caller supplied writable storage for one `CFRange`.
        unsafe {
            *result = CFRange {
                location: found.start as CFIndex,
                length: found.len() as CFIndex,
            }
        };
    }
    1
}

/// `kCFNotFound`.
const NOT_FOUND: CFIndex = -1;

/// `CFRange CFStringFind(CFStringRef, CFStringRef, CFStringCompareFlags)`:
/// the whole string searched, and `{kCFNotFound, 0}` for no match.
pub unsafe extern "C" fn CFStringFind(
    searched: CFTypeRef,
    needle: CFTypeRef,
    options: u64,
) -> CFRange {
    let mut found = CFRange {
        location: NOT_FOUND,
        length: 0,
    };
    // SAFETY: the caller's strings, and storage for one range.
    unsafe {
        let length = CFStringGetLength(searched);
        CFStringFindWithOptions(searched, needle, 0, length, options, &raw mut found);
    }
    found
}

/// `CFStringCompareFlags`.
const COMPARE_CASE_INSENSITIVE: u64 = 1;
const COMPARE_BACKWARDS: u64 = 4;
const COMPARE_ANCHORED: u64 = 8;
/// Compares canonically equivalent strings as equal.
pub const COMPARE_NONLITERAL: u64 = 16;
const COMPARE_LOCALIZED: u64 = 32;
const COMPARE_NUMERICALLY: u64 = 64;
const COMPARE_DIACRITIC_INSENSITIVE: u64 = 128;
const COMPARE_WIDTH_INSENSITIVE: u64 = 256;
const COMPARE_FORCED_ORDERING: u64 = 512;
/// `kCFCompareIgnoreNonAlphanumeric`, CoreFoundation's private flag.
const COMPARE_IGNORE_NON_ALPHANUMERIC: u64 = 1 << 16;
const COMPOSITION_FLAGS: u64 = COMPARE_NONLITERAL | COMPARE_DIACRITIC_INSENSITIVE;
const FOLD_FLAGS: u64 = COMPARE_CASE_INSENSITIVE | COMPOSITION_FLAGS | COMPARE_WIDTH_INSENSITIVE;

const HALFWIDTH_AND_FULLWIDTH_FORMS: std::ops::RangeInclusive<char> = '\u{FF00}'..='\u{FFEF}';
const COMBINING_DOT_ABOVE: char = '\u{0307}';
const COMBINING_IOTA_SUBSCRIPT: char = '\u{0345}';
const GREEK_SMALL_IOTA: char = '\u{03B9}';
// An iota subscript read from the input rather than produced by decomposition
// can match either the combining mark or its case-folded form.
const EXPLICIT_IOTA_SUBSCRIPT: u32 = char::MAX as u32 + 1;
// CF strips diacritics from decomposed bases below this limit.
const DIACRITIC_BASE_LIMIT: char = '\u{0510}';
const COMBINING_GRAPHEME_JOINER: u16 = 0x034F;
const ZERO_WIDTH_JOINER: u16 = 0x200D;
const HANGUL_JAMO: std::ops::RangeInclusive<u16> = 0x1100..=0x11F9;

/// How a search compares: its `CFStringCompareFlags`, and whether its locale
/// folds case the Turkish and Azeri way (`I` with dotless i U+0131, dotted I
/// U+0130 with `i`).
#[derive(Clone, Copy)]
struct Comparison {
    options: u64,
    turkic: bool,
}

impl Comparison {
    fn any(self, flags: u64) -> bool {
        self.options & flags != 0
    }
}

/// Append the comparison form of the cluster and return its UTF-16 end.
#[inline]
fn fold_cluster(out: &mut Vec<u32>, units: &[u16], at: usize, comparison: Comparison) -> usize {
    let unit = units[at];
    if !comparison.any(FOLD_FLAGS) {
        out.push(unit.into());
        return at + 1;
    }
    if unit < 0x80 {
        let byte = unit as u8;
        let turkic_i = comparison.turkic && byte == b'I';
        if !turkic_i
            && (!comparison.any(COMPOSITION_FLAGS)
                || units.get(at + 1).is_none_or(|&next| next < 0x80))
        {
            let folded = if comparison.any(COMPARE_CASE_INSENSITIVE) {
                byte.to_ascii_lowercase()
            } else {
                byte
            };
            out.push(folded.into());
            return at + 1;
        }
    }
    fold_unicode_cluster(out, units, at, comparison)
}

fn fold_unicode_cluster(
    out: &mut Vec<u32>,
    units: &[u16],
    at: usize,
    comparison: Comparison,
) -> usize {
    use icu_properties::props::GraphemeExtend;
    let mut chars = char::decode_utf16(units[at..].iter().copied()).peekable();
    // A lone surrogate is only itself.
    let Some(Ok(mut c)) = chars.next() else {
        out.push(u32::from(units[at]));
        return at + 1;
    };
    let mut end = at + c.len_utf16();
    let mut next_if = |wanted: &dyn Fn(char) -> bool| {
        let next = chars
            .next_if(|c| c.as_ref().is_ok_and(|c| wanted(*c)))?
            .ok()?;
        end += next.len_utf16();
        Some(next)
    };
    if comparison.any(COMPARE_WIDTH_INSENSITIVE) && HALFWIDTH_AND_FULLWIDTH_FORMS.contains(&c) {
        // Only a one-character compatibility form replaces the original.
        let narrow = nfkd(c.encode_utf8(&mut [0; 4]));
        let mut narrow = narrow.chars();
        if let (Some(one), None) = (narrow.next(), narrow.next()) {
            c = one;
        }
    }
    let nonliteral = comparison.any(COMPARE_NONLITERAL);
    let diacritic = comparison.any(COMPARE_DIACRITIC_INSENSITIVE);
    let caseless = comparison.any(COMPARE_CASE_INSENSITIVE);
    let mut buffer = [0; 4];
    let original: &str = c.encode_utf8(&mut buffer);
    let decomposed;
    let normalized = if nonliteral || diacritic {
        decomposed = nfd(original);
        decomposed.as_str()
    } else {
        original
    };
    let strip_marks = diacritic && normalized.starts_with(|base| base < DIACRITIC_BASE_LIMIT);
    let normalized = if nonliteral || strip_marks {
        normalized
    } else {
        original
    };
    let mut rest = normalized.chars().peekable();
    let first = rest.next().unwrap_or(c);
    let mut folded = String::new();
    if !caseless {
        folded.push(first);
    } else if comparison.turkic
        && first == 'I'
        && (rest.next_if_eq(&COMBINING_DOT_ABOVE).is_some()
            || rest.peek().is_none() && next_if(&|c| c == COMBINING_DOT_ABOVE).is_some())
    {
        folded.push('i');
    } else {
        let mapper = icu_casemap::CaseMapperBorrowed::new();
        let mut buffer = [0; 4];
        let first = first.encode_utf8(&mut buffer);
        folded.push_str(&match comparison.turkic {
            true => mapper.fold_turkic_string(first),
            false => mapper.fold_string(first),
        });
    }
    let extend = icu_properties::CodePointSetData::new::<GraphemeExtend>();
    let mut explicit_iotas = 0;
    if strip_marks {
        folded.retain(|c| !extend.contains(c) || c == first);
        while next_if(&|c| c.len_utf16() == 1 && extend.contains(c)).is_some() {}
    } else {
        folded.extend(rest);
        if nonliteral {
            while let Some(mark) = next_if(&|c| extend.contains(c)) {
                explicit_iotas += usize::from(caseless && mark == COMBINING_IOTA_SUBSCRIPT);
                folded.push(mark);
            }
            folded = nfd(&folded);
        }
    }
    let start = out.len();
    out.extend(folded.chars().map(u32::from));
    if explicit_iotas != 0 {
        // Canonical ordering is stable for equal combining classes.
        for mark in out[start..]
            .iter_mut()
            .rev()
            .filter(|mark| **mark == u32::from(COMBINING_IOTA_SUBSCRIPT))
            .take(explicit_iotas)
        {
            *mark = EXPLICIT_IOTA_SUBSCRIPT;
        }
    }
    end
}

/// The run of ASCII digits `units` starts with.
fn digits(units: &[u16]) -> &[u16] {
    let end = units
        .iter()
        .position(|&unit| !matches!(unit, 0x30..=0x39))
        .unwrap_or(units.len());
    &units[..end]
}

/// `a` against `b` as `CFStringCompareFlags` in `options` say.
///
/// Under `kCFCompareForcedOrdering`, strings equal by the other options are
/// ordered by the first number written with fewer digits, then literally.
pub fn compare_units(a: &[u16], b: &[u16], options: u64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let comparison = Comparison {
        options,
        turkic: false,
    };
    let (mut rest_a, mut rest_b) = (a, b);
    // One cluster can fold to several characters where the other string spells
    // them out, so what a side has left over waits for the other to catch up.
    let (mut folded_a, mut folded_b) = (Vec::new(), Vec::new());
    let mut written = Ordering::Equal;
    loop {
        if comparison.any(COMPARE_NUMERICALLY) && folded_a.is_empty() && folded_b.is_empty() {
            let (x, y) = (digits(rest_a), digits(rest_b));
            if !x.is_empty() && !y.is_empty() {
                (rest_a, rest_b) = (&rest_a[x.len()..], &rest_b[y.len()..]);
                let value = |run: &[u16]| {
                    let zeros = run.iter().take_while(|&&digit| digit == 0x30).count();
                    run[zeros..].to_vec()
                };
                let (value_x, value_y) = (value(x), value(y));
                let order = value_x
                    .len()
                    .cmp(&value_y.len())
                    .then_with(|| value_x.cmp(&value_y));
                if order.is_ne() {
                    return order;
                }
                written = written.then(x.len().cmp(&y.len()));
                continue;
            }
        }
        for (folded, rest) in [(&mut folded_a, &mut rest_a), (&mut folded_b, &mut rest_b)] {
            while folded.is_empty() && !rest.is_empty() {
                let end = fold_cluster(folded, rest, 0, comparison);
                *rest = &rest[end..];
            }
        }
        let shared = folded_a.len().min(folded_b.len());
        if shared == 0 {
            break;
        }
        let order = folded_a[..shared].cmp(&folded_b[..shared]);
        if order.is_ne() {
            return order;
        }
        folded_a.drain(..shared);
        folded_b.drain(..shared);
    }
    let order = folded_a.len().cmp(&folded_b.len());
    match order.is_eq() && comparison.any(COMPARE_FORCED_ORDERING) {
        true => written.then_with(|| a.cmp(b)),
        false => order,
    }
}

struct FoldedNeedle {
    characters: Vec<u32>,
    // Original cluster starts for the case-folded nonliteral comparison.
    cluster_starts: Vec<u16>,
}

fn folded(units: &[u16], comparison: Comparison) -> FoldedNeedle {
    let track_starts =
        comparison.any(COMPARE_CASE_INSENSITIVE) && comparison.any(COMPARE_NONLITERAL);
    let mut characters = Vec::with_capacity(units.len());
    let mut cluster_starts = Vec::new();
    let mut at = 0;
    while at < units.len() {
        let previous_len = characters.len();
        let end = fold_cluster(&mut characters, units, at, comparison);
        if track_starts {
            cluster_starts.extend(std::iter::repeat_n(
                units[at],
                characters.len() - previous_len,
            ));
        }
        at = end;
    }
    FoldedNeedle {
        characters,
        cluster_starts,
    }
}

/// Decode the scalar before a UTF-16 index, retaining its starting offset.
fn previous_scalar(units: &[u16], end: usize) -> (usize, char) {
    let last = units[end - 1];
    let start = if (0xDC00..=0xDFFF).contains(&last)
        && end >= 2
        && (0xD800..=0xDBFF).contains(&units[end - 2])
    {
        end - 2
    } else {
        end - 1
    };
    let scalar = char::decode_utf16(units[start..end].iter().copied())
        .next()
        .unwrap()
        .unwrap_or(char::REPLACEMENT_CHARACTER);
    (start, scalar)
}

/// Start segmentation at a boundary that needs no earlier context.
fn grapheme_restart(units: &[u16], mut offset: usize) -> usize {
    use icu_properties::props::{GraphemeClusterBreak as Gcb, IndicConjunctBreak as InCb};
    let breaks = icu_properties::CodePointMapData::<Gcb>::new();
    let indic = icu_properties::CodePointMapData::<InCb>::new();
    while offset > 0 {
        let (left_offset, left) = previous_scalar(units, offset);
        let right = char::decode_utf16(units[offset..].iter().copied())
            .next()
            .unwrap()
            .unwrap_or(char::REPLACEMENT_CHARACTER);
        let (left_break, right_break) = (breaks.get(left), breaks.get(right));
        // Use only breaks that can be established from the adjacent scalars.
        let boundary = match (left_break, right_break) {
            (Gcb::CR, Gcb::LF) => false,
            (Gcb::Control | Gcb::CR | Gcb::LF, _) | (_, Gcb::Control | Gcb::CR | Gcb::LF) => true,
            (Gcb::Prepend, _) => false,
            (_, Gcb::Other) => {
                left_break != Gcb::ZWJ
                    && (indic.get(right) != InCb::Consonant
                        || !matches!(indic.get(left), InCb::Extend | InCb::Linker))
            }
            (_, Gcb::L | Gcb::LV | Gcb::LVT) => left_break != Gcb::L,
            (_, Gcb::V) => !matches!(left_break, Gcb::L | Gcb::LV | Gcb::V),
            (_, Gcb::T) => !matches!(left_break, Gcb::LV | Gcb::V | Gcb::LVT | Gcb::T),
            (_, Gcb::RegionalIndicator) => left_break != Gcb::RegionalIndicator,
            _ => false,
        };
        if boundary {
            break;
        }
        offset = left_offset;
    }
    offset
}

/// Whether CF lets a nonliteral match end before `at`.
///
/// FIXME (ACCURACY): the fallback cluster is UAX #29's, not CF's own.
fn ends_cluster(units: &[u16], at: usize) -> bool {
    use icu_properties::props::{CanonicalCombiningClass, EmojiModifier};
    let next = char::decode_utf16(units[at..].iter().copied())
        .next()
        .and_then(Result::ok);
    if next.is_some_and(|c| icu_properties::CodePointSetData::new::<EmojiModifier>().contains(c)) {
        return false;
    }
    let previous = units[at - 1];
    let classes = icu_properties::CodePointMapData::<CanonicalCombiningClass>::new();
    let joined = units[at] == COMBINING_GRAPHEME_JOINER
        || [COMBINING_GRAPHEME_JOINER, ZERO_WIDTH_JOINER].contains(&previous)
        || HANGUL_JAMO.contains(&previous)
        || char::from_u32(previous.into())
            .is_some_and(|c| classes.get(c) == CanonicalCombiningClass::Virama);
    if !joined {
        return true;
    }
    let restart = grapheme_restart(units, previous_scalar(units, at).0);
    icu_segmenter::GraphemeClusterSegmenter::new()
        .segment_utf16(&units[restart..])
        .find(|boundary| restart + boundary >= at)
        .is_some_and(|boundary| restart + boundary == at)
}

#[inline]
fn folded_prefix(needle: &FoldedNeedle, matched: usize, cluster: &[u32], base: u16) -> bool {
    let Some(prefix) = needle.characters[matched..].get(..cluster.len()) else {
        return false;
    };
    prefix.iter().zip(cluster).all(|(&wanted, &actual)| {
        wanted == actual || {
            let mark = u32::from(COMBINING_IOTA_SUBSCRIPT);
            let iota = u32::from(GREEK_SMALL_IOTA);
            wanted == EXPLICIT_IOTA_SUBSCRIPT && (actual == mark || actual == iota)
                || actual == EXPLICIT_IOTA_SUBSCRIPT
                    && (wanted == mark
                        || wanted == iota
                            // An equal non-ASCII base leaves the following
                            // mark to be case folded on its own.
                            && (base < 0x80 || needle.cluster_starts[matched] == base))
        }
    })
}

/// The first match of the folded `needle` in the search's direction inside
/// `range`, as `CFStringFindWithOptionsAndLocale` looks: from every unit, to
/// where a folded character ends.
///
/// FIXME (ACCURACY): CF folds only where the units differ, so there a lone
/// surrogate matches half of a pair in a folding search too.
fn search(
    units: &[u16],
    range: std::ops::Range<usize>,
    needle: &FoldedNeedle,
    comparison: Comparison,
) -> Option<std::ops::Range<usize>> {
    let check_end =
        comparison.any(COMPARE_NONLITERAL) && !comparison.any(COMPARE_DIACRITIC_INSENSITIVE);
    let mut character = Vec::new();
    let mut at = |from: usize| {
        let (mut to, mut matched) = (from, 0);
        while matched < needle.characters.len() {
            if to == range.end {
                return None;
            }
            character.clear();
            let base = units[to];
            to = fold_cluster(&mut character, &units[..range.end], to, comparison);
            if !folded_prefix(needle, matched, &character, base) {
                return None;
            }
            matched += character.len();
        }
        let whole = !check_end || to == range.end || ends_cluster(&units[..range.end], to);
        whole.then_some(from..to)
    };
    let starts = range.clone();
    match (
        comparison.any(COMPARE_BACKWARDS),
        comparison.any(COMPARE_ANCHORED),
    ) {
        (false, false) => starts.into_iter().find_map(at),
        (false, true) => at(range.start),
        (true, false) => starts.rev().find_map(at),
        // CF stops at the last match, whether or not it ends the range.
        (true, true) => starts.rev().find_map(at).filter(|m| m.end == range.end),
    }
}

/// The comparison `_CFStrGetLanguageIdentifierForLocale` makes of the options:
/// Turkic by the first two bytes of the locale's collator identifier, and of
/// the user's locale only for `kCFCompareLocalized`. Of its languages only
/// Turkish and Azeri fold case differently, and only case folding reads it.
///
/// # Safety
///
/// `locale` is null or a live `CFLocale`.
unsafe fn comparison(locale: CFTypeRef, options: u64) -> Comparison {
    if options & COMPARE_IGNORE_NON_ALPHANUMERIC != 0 {
        objc::fail!("CFString search: ignore non-alphanumeric is not implemented");
    }
    let mut comparison = Comparison {
        options,
        turkic: false,
    };
    let send = |receiver: Id, name| {
        // SAFETY: a live object, and a method that takes nothing and answers one.
        unsafe { crate::send::send0_usize(receiver, objc::sel::get(name)) as Id }
    };
    let locale = match (locale.is_null(), objc::class::lookup(c"NSLocale")) {
        _ if !comparison.any(COMPARE_CASE_INSENSITIVE) => return comparison,
        (false, _) => locale as Id,
        (true, Some(class)) if comparison.any(COMPARE_LOCALIZED) => {
            send(objc::class::ptr(class) as Id, "currentLocale")
        }
        _ => return comparison,
    };
    // The collator identifier is the locale's own while no collation order is
    // set, and this tree has no setting for one.
    // SAFETY: a live locale.
    comparison.turkic = unsafe { locale_language(locale) }
        .is_some_and(|l| l.eq_ignore_ascii_case(b"tr") || l.eq_ignore_ascii_case(b"az"));
    comparison
}

/// `CFRange CFStringGetRangeOfComposedCharactersAtIndex(CFStringRef, CFIndex)`:
/// the composed character sequence holding the unit, `{kCFNotFound, 0}` past
/// the end. As on macOS, a negative index is not rejected.
///
/// FIXME (ACCURACY): a UAX #29 grapheme cluster, which CF's composed sequence
/// is not quite: CF splits CR LF, joins a Prepend only within an emoji
/// sequence, conjoins letters after any virama, attaches its private-use
/// variant tags and transcoding hints, and bounds Hangul jamo more narrowly.
pub unsafe extern "C" fn CFStringGetRangeOfComposedCharactersAtIndex(
    string: CFTypeRef,
    index: CFIndex,
) -> CFRange {
    let not_found = CFRange {
        location: NOT_FOUND,
        length: 0,
    };
    // SAFETY: a live string or null.
    let Some(text) = (unsafe { string::as_string(string) }) else {
        return not_found;
    };
    if index >= text.length() {
        return not_found;
    }
    let characters = text.characters_ptr();
    // CF's eight-bit fast path: nothing an 8-bit string holds composes.
    if index < 0 || characters.is_null() {
        return CFRange {
            location: index,
            length: 1,
        };
    }
    // SAFETY: a wide string's `str` holds `length` code units.
    let units = unsafe { std::slice::from_raw_parts(characters, text.length() as usize) };
    let index = index as usize;
    // Including the indexed unit backs up to the high surrogate when needed.
    let restart = grapheme_restart(units, previous_scalar(units, index + 1).0);
    let mut start = restart;
    for end in icu_segmenter::GraphemeClusterSegmenter::new()
        .segment_utf16(&units[restart..])
        .skip(1)
        .map(|offset| restart + offset)
    {
        if end > index {
            return CFRange {
                location: start as CFIndex,
                length: (end - start) as CFIndex,
            };
        }
        start = end;
    }
    not_found
}

/// `CFArrayRef CFStringCreateArrayBySeparatingStrings(CFAllocatorRef,
/// CFStringRef, CFStringRef separator)`: the pieces between non-overlapping
/// occurrences, or the string alone when the separator never occurs.
pub unsafe extern "C" fn CFStringCreateArrayBySeparatingStrings(
    _allocator: CFAllocatorRef,
    text: CFTypeRef,
    separator: CFTypeRef,
) -> CFTypeRef {
    // SAFETY: live strings or null.
    let (Some(text_contents), Some(separator)) = (unsafe { string::as_string(text) }, unsafe {
        string::as_string(separator)
    }) else {
        return std::ptr::null();
    };
    let units = text_contents.utf16();
    let separator = separator.utf16();
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while !separator.is_empty() && at + separator.len() <= units.len() {
        if units[at..at + separator.len()] == separator[..] {
            pieces.push(string::from_utf16(&units[start..at]));
            at += separator.len();
            start = at;
        } else {
            at += 1;
        }
    }
    let policy = Policy::from_type_callbacks();
    if pieces.is_empty() {
        return collections::new_array(&[text], policy, false);
    }
    pieces.push(string::from_utf16(&units[start..]));
    let array = collections::new_array(&pieces, policy, false);
    for piece in pieces {
        // SAFETY: each piece was created above and is now held by the array.
        unsafe { CFRelease(piece) };
    }
    array
}

/// `CFRange` is flattened to its two `CFIndex` fields by both 64-bit ABIs.
pub unsafe extern "C" fn CFStringCompareWithOptions(
    a: CFTypeRef,
    b: CFTypeRef,
    location: CFIndex,
    length: CFIndex,
    options: u64,
) -> CFIndex {
    let (Some(a), Some(b)) = (unsafe { string::as_string(a) }, unsafe {
        string::as_string(b)
    }) else {
        return 0;
    };
    let (Ok(start), Some(end)) = (
        usize::try_from(location),
        location
            .checked_add(length)
            .and_then(|end| usize::try_from(end).ok()),
    ) else {
        return 0;
    };
    let units = a.utf16();
    let Some(range) = units.get(start..end) else {
        return 0;
    };
    compare_units(range, &b.utf16(), options) as CFIndex
}

//

use crate::callbacks::{KeyCallBacks, Policy, ValueCallBacks};
use crate::collections;

pub unsafe extern "C" fn CFArrayGetTypeID() -> CFTypeID {
    crate::base::type_id_of(collections::array_class())
}

pub unsafe extern "C" fn CFArrayCreate(
    _allocator: CFAllocatorRef,
    values: *const CFTypeRef,
    count: CFIndex,
    callbacks: *const ValueCallBacks,
) -> CFTypeRef {
    if count < 0 || (values.is_null() && count > 0) {
        return std::ptr::null();
    }
    // SAFETY: the caller says `values` covers `count` entries.
    let slice = match count {
        0 => &[][..],
        _ => unsafe { std::slice::from_raw_parts(values, count as usize) },
    };
    // SAFETY: null, or a live callbacks structure.
    collections::new_array(slice, unsafe { Policy::from_value(callbacks) }, false)
}

/// `CFArrayCreateMutable`. The capacity is a hint, and zero means unbounded;
/// this array grows either way, so it is only reserved for.
pub unsafe extern "C" fn CFArrayCreateMutable(
    _allocator: CFAllocatorRef,
    _capacity: CFIndex,
    callbacks: *const ValueCallBacks,
) -> CFTypeRef {
    // SAFETY: null, or a live callbacks structure.
    collections::new_array(&[], unsafe { Policy::from_value(callbacks) }, true)
}

pub unsafe extern "C" fn CFArrayAppendValue(array: CFTypeRef, value: CFTypeRef) {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return;
    };
    if !a.mutable {
        return;
    }
    a.values.push(a.policy.retain(value));
}

/// `void CFArrayExchangeValuesAtIndices(CFMutableArrayRef, CFIndex, CFIndex)`
pub unsafe extern "C" fn CFArrayExchangeValuesAtIndices(array: CFTypeRef, a: CFIndex, b: CFIndex) {
    let Some(array) = (unsafe { collections::array(array) }) else {
        return;
    };
    if !array.mutable {
        return;
    }
    let len = array.values.len();
    if let (Some(a), Some(b)) = (collections::at(a, len), collections::at(b, len)) {
        array.values.swap(a, b);
    }
}

/// `CFComparatorFunction`; negative, zero or positive as `a` sorts before, with or
/// after `b`.
pub type ComparatorFunction = unsafe extern "C" fn(CFTypeRef, CFTypeRef, *mut c_void) -> CFIndex;

/// Stable merge sort. A comparator is guest code and may not be a total order,
/// which `slice::sort_by` is allowed to panic over.
fn merge_sort(values: &mut Vec<CFTypeRef>, less_or_equal: &impl Fn(CFTypeRef, CFTypeRef) -> bool) {
    if values.len() < 2 {
        return;
    }
    let mut right = values.split_off(values.len() / 2);
    merge_sort(values, less_or_equal);
    merge_sort(&mut right, less_or_equal);
    let left = std::mem::take(values);
    let (mut l, mut r) = (left.into_iter().peekable(), right.into_iter().peekable());
    while let (Some(&a), Some(&b)) = (l.peek(), r.peek()) {
        values.push(
            if less_or_equal(a, b) {
                l.next()
            } else {
                r.next()
            }
            .unwrap(),
        );
    }
    values.extend(l);
    values.extend(r);
}

/// `void CFArraySortValues(CFMutableArrayRef, CFRange, CFComparatorFunction, void *context)`
///
/// `CFRange` is passed as its two fields, as in [`CFArrayApplyFunction`]. The range
/// is copied out and written back, so the comparator never sees a half-sorted array.
pub unsafe extern "C" fn CFArraySortValues(
    array: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    comparator: Option<ComparatorFunction>,
    context: *mut c_void,
) {
    let Some(comparator) = comparator else {
        return;
    };
    let (Ok(start), Some(end)) = (
        usize::try_from(range_location),
        range_location
            .checked_add(range_length)
            .and_then(|end| usize::try_from(end).ok()),
    ) else {
        return;
    };
    let Some(a) = (unsafe { collections::array(array) }) else {
        return;
    };
    if !a.mutable {
        return;
    }
    let Some(mut values) = a.values.get(start..end).map(ToOwned::to_owned) else {
        return;
    };
    // SAFETY: `comparator` is supplied by the caller with this signature.
    merge_sort(
        &mut values,
        &|x, y| unsafe { comparator(x, y, context) } <= 0,
    );
    if let Some(a) = unsafe { collections::array(array) }
        && let Some(slot) = a.values.get_mut(start..end)
        && slot.len() == values.len()
    {
        slot.copy_from_slice(&values);
    }
}

/// The function called by [`CFArrayApplyFunction`] for each value in its range.
pub type ArrayApplierFunction = unsafe extern "C" fn(CFTypeRef, *mut c_void);

/// Apply `callback` to every value in the requested array range.
///
/// `CFRange` is passed as its two `CFIndex` fields so that this Rust entry point
/// has the same System V ABI as the C function taking the aggregate by value.
/// The values are copied before invoking guest code: callbacks must not mutate
/// the array, but this keeps an accidental mutation from invalidating the walk.
pub unsafe extern "C" fn CFArrayApplyFunction(
    array: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    callback: Option<ArrayApplierFunction>,
    context: *mut c_void,
) {
    let Some(callback) = callback else {
        return;
    };
    let (Ok(start), Some(end)) = (
        usize::try_from(range_location),
        range_location
            .checked_add(range_length)
            .and_then(|end| usize::try_from(end).ok()),
    ) else {
        return;
    };
    let Some(values) = (unsafe { collections::array(array) })
        .and_then(|a| a.values.get(start..end).map(ToOwned::to_owned))
    else {
        return;
    };
    for value in values {
        // SAFETY: `callback` is supplied by the caller with this signature.
        unsafe { callback(value, context) };
    }
}

pub unsafe extern "C" fn CFArrayGetCount(array: CFTypeRef) -> CFIndex {
    unsafe { collections::array(array) }.map_or(0, |a| a.values.len() as CFIndex)
}

pub unsafe extern "C" fn CFArrayGetValueAtIndex(array: CFTypeRef, index: CFIndex) -> CFTypeRef {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return std::ptr::null();
    };
    match collections::at(index, a.values.len()) {
        Some(at) => a.values[at],
        // Apple's traps here. Answering null is the more useful failure: a guest
        // that walks past the end gets a nil it can see rather than a crash in a
        // frame that says nothing about its own loop.
        None => std::ptr::null(),
    }
}

/// `void CFArrayGetValues(CFArrayRef, CFRange, const void **values)`, with the
/// range flattened. A range outside the array copies nothing.
pub unsafe extern "C" fn CFArrayGetValues(
    array: CFTypeRef,
    location: CFIndex,
    length: CFIndex,
    values: *mut CFTypeRef,
) {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return;
    };
    let (Ok(start), Ok(length)) = (usize::try_from(location), usize::try_from(length)) else {
        return;
    };
    let Some(end) = start
        .checked_add(length)
        .filter(|end| *end <= a.values.len())
    else {
        return;
    };
    if values.is_null() {
        return;
    }
    // SAFETY: the caller supplied room for `length` values.
    unsafe { std::ptr::copy_nonoverlapping(a.values[start..end].as_ptr(), values, length) };
}

//

pub unsafe extern "C" fn CFSetGetTypeID() -> CFTypeID {
    crate::base::type_id_of(collections::set_class())
}

/// `CFSetRef CFSetCreate(CFAllocatorRef, const void **values, CFIndex count,
/// const CFSetCallBacks *)`. `CFSetCallBacks` is laid out as
/// `CFDictionaryKeyCallBacks` is.
pub unsafe extern "C" fn CFSetCreate(
    _allocator: CFAllocatorRef,
    values: *const CFTypeRef,
    count: CFIndex,
    callbacks: *const KeyCallBacks,
) -> CFTypeRef {
    if count < 0 || (values.is_null() && count > 0) {
        return std::ptr::null();
    }
    // SAFETY: the caller says `values` covers `count` entries.
    let slice = match count {
        0 => &[][..],
        _ => unsafe { std::slice::from_raw_parts(values, count as usize) },
    };
    // SAFETY: null, or a live callbacks structure.
    collections::new_set(slice, unsafe { Policy::from_key(callbacks) })
}

/// `CFMutableSetRef CFSetCreateMutable(CFAllocatorRef, CFIndex capacity,
/// const CFSetCallBacks *)`. The capacity is only a hint.
pub unsafe extern "C" fn CFSetCreateMutable(
    _allocator: CFAllocatorRef,
    _capacity: CFIndex,
    callbacks: *const KeyCallBacks,
) -> CFTypeRef {
    // SAFETY: null, or a live callbacks structure.
    collections::new_set(&[], unsafe { Policy::from_key(callbacks) })
}

/// A new set of `set`'s members, with its callbacks.
unsafe fn copy_set(set: CFTypeRef) -> CFTypeRef {
    let Some(set) = (unsafe { collections::set(set) }) else {
        return std::ptr::null();
    };
    collections::new_set(set.values(), set.policy)
}

pub unsafe extern "C" fn CFSetCreateCopy(_allocator: CFAllocatorRef, set: CFTypeRef) -> CFTypeRef {
    unsafe { copy_set(set) }
}

pub unsafe extern "C" fn CFSetCreateMutableCopy(
    _allocator: CFAllocatorRef,
    _capacity: CFIndex,
    set: CFTypeRef,
) -> CFTypeRef {
    unsafe { copy_set(set) }
}

pub unsafe extern "C" fn CFSetAddValue(set: CFTypeRef, value: CFTypeRef) {
    if let Some(set) = unsafe { collections::set(set) } {
        set.insert(value);
    }
}

pub unsafe extern "C" fn CFSetRemoveValue(set: CFTypeRef, value: CFTypeRef) {
    let Some(set) = (unsafe { collections::set(set) }) else {
        return;
    };
    if let Some(removed) = set.remove(value) {
        set.policy.release(removed);
    }
}

pub unsafe extern "C" fn CFSetRemoveAllValues(set: CFTypeRef) {
    let Some(set) = (unsafe { collections::set(set) }) else {
        return;
    };
    let policy = set.policy;
    for removed in set.take_all() {
        policy.release(removed);
    }
}

pub unsafe extern "C" fn CFSetContainsValue(set: CFTypeRef, value: CFTypeRef) -> Boolean {
    unsafe { collections::set(set) }.is_some_and(|set| set.contains(value)) as Boolean
}

/// `const void *CFSetGetValue(CFSetRef, const void *candidate)`: the member
/// equal to `candidate`, or null.
pub unsafe extern "C" fn CFSetGetValue(set: CFTypeRef, value: CFTypeRef) -> CFTypeRef {
    unsafe { collections::set(set) }
        .and_then(|set| set.member(value))
        .unwrap_or(std::ptr::null())
}

pub unsafe extern "C" fn CFSetGetCount(set: CFTypeRef) -> CFIndex {
    unsafe { collections::set(set) }.map_or(0, |set| set.len() as CFIndex)
}

pub unsafe extern "C" fn CFSetGetValues(set: CFTypeRef, values: *mut CFTypeRef) {
    if values.is_null() {
        return;
    }
    let Some(set) = (unsafe { collections::set(set) }) else {
        return;
    };
    // SAFETY: the caller provides room for CFSetGetCount entries.
    unsafe { std::ptr::copy_nonoverlapping(set.values().as_ptr(), values, set.len()) };
}

pub unsafe extern "C" fn CFSetApplyFunction(
    set: CFTypeRef,
    callback: Option<ArrayApplierFunction>,
    context: *mut c_void,
) {
    let Some(callback) = callback else {
        return;
    };
    // SAFETY: the caller's obligation. Copy before entering guest code.
    let Some(values) = (unsafe { collections::set(set) }).map(|set| set.values().to_vec()) else {
        return;
    };
    for value in values {
        // SAFETY: the caller supplies this CFSetApplierFunction.
        unsafe { callback(value, context) };
    }
}

//

pub unsafe extern "C" fn CFDictionaryGetTypeID() -> CFTypeID {
    crate::base::type_id_of(collections::dictionary_class())
}

pub unsafe extern "C" fn CFDictionaryCreate(
    _allocator: CFAllocatorRef,
    keys: *const CFTypeRef,
    values: *const CFTypeRef,
    count: CFIndex,
    key_callbacks: *const KeyCallBacks,
    value_callbacks: *const ValueCallBacks,
) -> CFTypeRef {
    if count < 0 || ((keys.is_null() || values.is_null()) && count > 0) {
        return std::ptr::null();
    }
    // SAFETY: the caller says both arrays cover `count` entries.
    let pairs: Vec<(CFTypeRef, CFTypeRef)> = match count {
        0 => Vec::new(),
        _ => unsafe {
            std::slice::from_raw_parts(keys, count as usize)
                .iter()
                .copied()
                .zip(
                    std::slice::from_raw_parts(values, count as usize)
                        .iter()
                        .copied(),
                )
                .collect()
        },
    };
    // SAFETY: null, or live callbacks structures.
    unsafe {
        collections::new_dictionary(
            &pairs,
            Policy::from_key(key_callbacks),
            Policy::from_value(value_callbacks),
            false,
        )
    }
}

/// `CFDictionaryCreateMutable`, whose capacity is a hint the same way
/// [`CFArrayCreateMutable`]'s is.
pub unsafe extern "C" fn CFDictionaryCreateMutable(
    _allocator: CFAllocatorRef,
    _capacity: CFIndex,
    key_callbacks: *const KeyCallBacks,
    value_callbacks: *const ValueCallBacks,
) -> CFTypeRef {
    // SAFETY: null, or live callbacks structures.
    unsafe {
        collections::new_dictionary(
            &[],
            Policy::from_key(key_callbacks),
            Policy::from_value(value_callbacks),
            true,
        )
    }
}

pub unsafe extern "C" fn CFDictionarySetValue(
    dictionary: CFTypeRef,
    key: CFTypeRef,
    value: CFTypeRef,
) {
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return;
    };
    if !d.mutable {
        return;
    }
    d.set(key, value);
}

pub unsafe extern "C" fn CFDictionaryAddValue(
    dictionary: CFTypeRef,
    key: CFTypeRef,
    value: CFTypeRef,
) {
    // Core Foundation documents an existing key as a programming error. This
    // runtime leaves its value alone, which preserves Add rather than turning
    // it into Set in release guests.
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return;
    };
    if !d.mutable || d.get(key).is_some() {
        return;
    }
    d.set(key, value);
}

/// `void CFDictionaryReplaceValue(CFMutableDictionaryRef, const void *key,
/// const void *value)`: a key not already present is left absent.
pub unsafe extern "C" fn CFDictionaryReplaceValue(
    dictionary: CFTypeRef,
    key: CFTypeRef,
    value: CFTypeRef,
) {
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return;
    };
    if d.mutable && d.get(key).is_some() {
        d.set(key, value);
    }
}

/// `void CFDictionaryRemoveValue(CFMutableDictionaryRef, const void *key)`
pub unsafe extern "C" fn CFDictionaryRemoveValue(dictionary: CFTypeRef, key: CFTypeRef) {
    // SAFETY: a dictionary or null.
    if let Some(d) = unsafe { collections::dictionary(dictionary) }
        && d.mutable
    {
        d.discard(key);
    }
}

/// `CFRunLoopSourceRef CFMachPortCreateRunLoopSource(CFAllocatorRef,
/// CFMachPortRef, CFIndex order)`: NULL, as no `CFMachPort` is made here - the
/// port a program holds is the NULL an event tap was refused with.
pub extern "C" fn CFMachPortCreateRunLoopSource(
    _allocator: CFAllocatorRef,
    _port: CFTypeRef,
    _order: CFIndex,
) -> CFTypeRef {
    std::ptr::null()
}

/// `void CFMachPortInvalidate(CFMachPortRef)`
pub extern "C" fn CFMachPortInvalidate(_port: CFTypeRef) {}

/// `CFRange CFStringGetRangeOfCharacterClusterAtIndex(CFStringRef, CFIndex,
/// CFStringCharacterClusterType)`
///
/// FIXME (ACCURACY): every type of cluster is the composed character, where
/// Darwin's cursor and deletion clusters differ in some scripts.
pub unsafe extern "C" fn CFStringGetRangeOfCharacterClusterAtIndex(
    string: CFTypeRef,
    index: CFIndex,
    _kind: CFIndex,
) -> CFRange {
    // SAFETY: the caller's string.
    unsafe { CFStringGetRangeOfComposedCharactersAtIndex(string, index) }
}

/// `Boolean CFStringIsHyphenationAvailableForLocale(CFLocaleRef)`: there are
/// no hyphenation dictionaries.
pub extern "C" fn CFStringIsHyphenationAvailableForLocale(_locale: CFTypeRef) -> Boolean {
    0
}

/// `CFIndex CFStringGetHyphenationLocationBeforeIndex(CFStringRef, CFIndex,
/// CFRange, CFOptionFlags, CFLocaleRef, UTF32Char *)`
pub extern "C" fn CFStringGetHyphenationLocationBeforeIndex(
    _string: CFTypeRef,
    _location: CFIndex,
    _limit: CFRange,
    _options: u64,
    _locale: CFTypeRef,
    _character: *mut u32,
) -> CFIndex {
    NOT_FOUND
}

pub unsafe extern "C" fn CFDictionaryGetCount(dictionary: CFTypeRef) -> CFIndex {
    unsafe { collections::dictionary(dictionary) }.map_or(0, |d| d.len() as CFIndex)
}

pub type DictionaryApplierFunction = unsafe extern "C" fn(CFTypeRef, CFTypeRef, *mut c_void);

pub unsafe extern "C" fn CFDictionaryApplyFunction(
    dictionary: CFTypeRef,
    callback: Option<DictionaryApplierFunction>,
    context: *mut c_void,
) {
    let Some(callback) = callback else {
        return;
    };
    // Snapshot before invoking guest code, which may mutate the dictionary.
    // SAFETY: a dictionary or null.
    let Some(entries) = (unsafe { collections::dictionary(dictionary) })
        .map(|dictionary| dictionary.entries().to_vec())
    else {
        return;
    };
    for (key, value) in entries {
        // SAFETY: the callback is supplied by the caller with this signature.
        unsafe { callback(key, value, context) };
    }
}

pub unsafe extern "C" fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef {
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return std::ptr::null();
    };
    d.get(key).unwrap_or(std::ptr::null())
}

pub unsafe extern "C" fn CFDictionaryGetValueIfPresent(
    dictionary: CFTypeRef,
    key: CFTypeRef,
    value: *mut CFTypeRef,
) -> Boolean {
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return 0;
    };
    let Some(found) = d.get(key) else {
        return 0;
    };
    if !value.is_null() {
        // SAFETY: the caller supplies a writable result pointer when non-null.
        unsafe { *value = found };
    }
    1
}

pub unsafe extern "C" fn CFDictionaryContainsKey(dictionary: CFTypeRef, key: CFTypeRef) -> Boolean {
    unsafe { collections::dictionary(dictionary) }.is_some_and(|d| d.get(key).is_some()) as Boolean
}

/// `CFDictionaryGetKeysAndValues`: both sides, in one pass, into the caller's
/// arrays. Either may be null, which means "not interested".
pub unsafe extern "C" fn CFDictionaryGetKeysAndValues(
    dictionary: CFTypeRef,
    keys: *mut CFTypeRef,
    values: *mut CFTypeRef,
) {
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return;
    };
    for (i, (key, value)) in d.entries().iter().enumerate() {
        // SAFETY: the caller says each non-null array has room for `GetCount`
        // entries, which is what this loop writes.
        unsafe {
            if !keys.is_null() {
                *keys.add(i) = *key;
            }
            if !values.is_null() {
                *values.add(i) = *value;
            }
        }
    }
}

pub unsafe extern "C" fn CFNumberGetTypeID() -> CFTypeID {
    crate::base::type_id_of(collections::number_class())
}

pub unsafe extern "C" fn CFBooleanGetTypeID() -> CFTypeID {
    crate::base::type_id_of(collections::boolean_class())
}

pub unsafe extern "C" fn CFBooleanGetValue(value: CFTypeRef) -> Boolean {
    (value == collections::boolean(true)) as Boolean
}

pub unsafe extern "C" fn CFNumberCreate(
    _allocator: CFAllocatorRef,
    kind: CFIndex,
    value: *const c_void,
) -> CFTypeRef {
    let (Some((width, is_float)), false) = (collections::number_shape(kind), value.is_null())
    else {
        return std::ptr::null();
    };
    let mut bytes = [0u8; 8];
    // SAFETY: the caller says `value` points at a number of this type, which is
    // `width` bytes.
    unsafe { std::ptr::copy_nonoverlapping(value as *const u8, bytes.as_mut_ptr(), width) };
    let number = match (is_float, width) {
        (true, 4) => collections::Number::Float(f32::from_le_bytes(
            bytes[..4].try_into().unwrap_or_default(),
        ) as f64),
        (true, _) => collections::Number::Float(f64::from_le_bytes(bytes)),
        // Sign-extended from its own width, so a `SInt8` of -1 is -1 and not 255.
        (false, w) => {
            let raw = i64::from_le_bytes(bytes);
            let shift = 64 - w * 8;
            collections::Number::Integer((raw << shift) >> shift)
        }
    };
    collections::new_number_of_type(number, kind)
}

/// `CFNumberGetValue`: `false` when the value does not fit what was asked for.
///
/// Apple's writes a lossy answer *and* returns false; so does this. A caller
/// that ignores the return gets the same wrong number it would get there, which
/// is the only behaviour that makes a working program keep working.
pub unsafe extern "C" fn CFNumberGetValue(
    number: CFTypeRef,
    kind: CFIndex,
    out: *mut c_void,
) -> Boolean {
    let (Some(n), Some((width, is_float)), false) = (
        unsafe { collections::number(number) },
        collections::number_shape(kind),
        out.is_null(),
    ) else {
        return 0;
    };
    let (bytes, lossless) = match is_float {
        true => match width {
            4 => {
                let v = n.as_f64();
                let mut b = [0u8; 8];
                b[..4].copy_from_slice(&(v as f32).to_le_bytes());
                (b, (v as f32) as f64 == v)
            }
            _ => (n.as_f64().to_le_bytes(), true),
        },
        false => {
            let v = n.as_i64();
            let shift = 64 - width * 8;
            let fits = width == 8 || ((v << shift) >> shift) == v;
            (v.to_le_bytes(), fits && !n.is_float())
        }
    };
    // SAFETY: the caller says `out` has room for a number of this type.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, width) };
    lossless as Boolean
}

pub unsafe extern "C" fn CFNumberIsFloatType(number: CFTypeRef) -> Boolean {
    unsafe { collections::number(number) }.is_some_and(|n| n.is_float()) as Boolean
}

/// `CFNumberGetType`: the canonical type the number was created with, which is
/// one of the six `SInt`/`Float` storage types whatever C name it was given.
///
/// Zero, which is no type, for anything that is not a number.
pub unsafe extern "C" fn CFNumberGetType(number: CFTypeRef) -> CFIndex {
    unsafe { collections::number_type(number) }.unwrap_or(0)
}

/// The width of the number's canonical type.
pub unsafe extern "C" fn CFNumberGetByteSize(number: CFTypeRef) -> CFIndex {
    unsafe { collections::number_type(number) }
        .and_then(collections::number_shape)
        .map_or(0, |(width, _)| width as CFIndex)
}

pub unsafe extern "C" fn CFDataGetTypeID() -> CFTypeID {
    crate::base::type_id_of(collections::data_class())
}

pub unsafe extern "C" fn CFDataCreate(
    _allocator: CFAllocatorRef,
    bytes: *const u8,
    length: CFIndex,
) -> CFTypeRef {
    if length < 0 || (bytes.is_null() && length > 0) {
        return std::ptr::null();
    }
    // SAFETY: the caller says `bytes` covers `length` bytes.
    let slice = match length {
        0 => &[][..],
        _ => unsafe { std::slice::from_raw_parts(bytes, length as usize) },
    };
    collections::new_data(slice.to_vec())
}

/// `CFDataCreateWithBytesNoCopy`: this runtime's data objects own a `Vec`, so
/// the bytes are copied and the buffer given back, as
/// [`CFStringCreateWithCStringNoCopy`] does.
pub unsafe extern "C" fn CFDataCreateWithBytesNoCopy(
    allocator: CFAllocatorRef,
    bytes: *const u8,
    length: CFIndex,
    contents_deallocator: CFAllocatorRef,
) -> CFTypeRef {
    // SAFETY: the validity requirement is identical to `CFDataCreate`'s.
    let data = unsafe { CFDataCreate(allocator, bytes, length) };
    if !data.is_null() && !bytes.is_null() {
        // SAFETY: the caller handed the buffer over with the data.
        unsafe { give_back(contents_deallocator, bytes.cast_mut().cast()) };
    }
    data
}

/// `CFDataCreateCopy`, which forwards a foreign original rather than reading it.
///
/// The keyboard layout `TISGetInputSourceProperty` hands back is Apple's
/// `CFData`, and the copy of it goes straight back into `UCKeyTranslate` - so
/// the copy has to be Apple's too. See [`crate::foreign`].
pub unsafe extern "C" fn CFDataCreateCopy(allocator: CFAllocatorRef, data: CFTypeRef) -> CFTypeRef {
    #[cfg(target_os = "macos")]
    // SAFETY: null or an object.
    if unsafe { crate::foreign::is(data) } {
        if !crate::foreign::forwarding() {
            objc::fail!(
                "CFDataCreateCopy: the data is not this runtime's, and ROSEMARY_NO_FOREIGN                  forbids passing it to the CoreFoundation that made it"
            );
        }
        let Some(f) = crate::foreign::entry(c"CFDataCreateCopy") else {
            objc::fail!(
                "CFDataCreateCopy: the data is not this runtime's and there is no host                  CoreFoundation to pass it to"
            );
        };
        // SAFETY: the framework's own declaration, and an object it made.
        return unsafe {
            let f: unsafe extern "C" fn(CFAllocatorRef, CFTypeRef) -> CFTypeRef =
                std::mem::transmute(f);
            f(host_allocator(allocator), data)
        };
    }
    // silence clippy warning on non-macos
    let _ = allocator;
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return std::ptr::null();
    };
    collections::new_data(bytes.clone())
}

pub unsafe extern "C" fn CFDataGetLength(data: CFTypeRef) -> CFIndex {
    unsafe { collections::data(data) }.map_or(0, |d| d.len() as CFIndex)
}

/// The bytes, and for an empty `CFData` a readable byte rather than Rust's.
///
/// `Vec::as_ptr` on a `Vec` that never allocated is the *alignment* - address
/// `1` for a `u8` - which is not null and not readable. A guest that checks the
/// pointer against null sees a valid one and dereferences it, and Apple's
/// `CFDataGetBytePtr` never hands out an address that cannot be read. So an
/// empty `CFData` answers with a byte of this runtime's own instead.
/// `CFMutableDataRef CFDataCreateMutable(CFAllocatorRef, CFIndex capacity)`
///
/// The capacity is a hint, and a zero one means "no limit" - neither is a length,
/// so the data starts empty either way.
pub unsafe extern "C" fn CFDataCreateMutable(
    _allocator: CFAllocatorRef,
    capacity: CFIndex,
) -> CFTypeRef {
    let mut bytes = Vec::new();
    if let Ok(capacity) = usize::try_from(capacity) {
        bytes.reserve(capacity.min(1 << 24));
    }
    collections::new_data(bytes)
}

/// `void CFDataGetBytes(CFDataRef, CFRange, UInt8 *buffer)`, with the range
/// flattened into the two words it is passed in.
///
/// A range that is not inside the data copies nothing, for
/// [`CFStringGetCharacters`]' reason: the caller sized its buffer from the range it
/// asked for.
///
/// # Safety
///
/// `buffer` is writable for `range_length` bytes.
pub unsafe extern "C" fn CFDataGetBytes(
    data: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    buffer: *mut u8,
) {
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return;
    };
    let (Ok(start), Ok(count)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
    ) else {
        return;
    };
    if buffer.is_null() || start.saturating_add(count) > bytes.len() {
        return;
    }
    // SAFETY: the caller states `buffer` holds the range, which has just been
    // checked against the data.
    unsafe { std::ptr::copy_nonoverlapping(bytes[start..].as_ptr(), buffer, count) };
}

/// `CFStringEncoding CFStringGetSystemEncoding(void)`
///
/// UTF-8. On a Mac this is the encoding of the user's legacy script system, which
/// is MacRoman on a machine that has never changed it; here every string this
/// runtime builds is UTF-8 and every path the host takes is bytes, so UTF-8 is
/// both the truth and what a caller round-tripping text through it needs.
pub unsafe extern "C" fn CFStringGetSystemEncoding() -> u32 {
    string::encoding::UTF8
}

/// `kCFStringEncodingInvalidId`.
const INVALID_ENCODING: u32 = 0xffff_ffff;

/// Apple's encodings by Windows code page and by IANA name, for the conversions
/// below. Only encodings CoreFoundation names; an unknown one answers
/// `kCFStringEncodingInvalidId`, as Apple's does.
const NAMED_ENCODINGS: &[(u32, &str, u32)] = &[
    (65001, "utf-8", string::encoding::UTF8),
    (1200, "utf-16le", string::encoding::UTF16_LE),
    (1201, "utf-16be", string::encoding::UTF16_BE),
    (12000, "utf-32le", string::encoding::UTF32_LE),
    (12001, "utf-32be", string::encoding::UTF32_BE),
    (20127, "us-ascii", string::encoding::ASCII),
    (10000, "macintosh", string::encoding::MAC_ROMAN),
    (1252, "windows-1252", string::encoding::WINDOWS_LATIN1),
    (1250, "windows-1250", 0x0501),
    (1251, "windows-1251", 0x0502),
    (1253, "windows-1253", 0x0503),
    (1254, "windows-1254", 0x0504),
    (1255, "windows-1255", 0x0505),
    (1256, "windows-1256", 0x0506),
    (1257, "windows-1257", 0x0507),
    (1258, "windows-1258", 0x0508),
    (28591, "iso-8859-1", string::encoding::ISO_LATIN_1),
    (28592, "iso-8859-2", 0x0202),
    (28593, "iso-8859-3", 0x0203),
    (28594, "iso-8859-4", 0x0204),
    (28595, "iso-8859-5", 0x0205),
    (28596, "iso-8859-6", 0x0206),
    (28597, "iso-8859-7", 0x0207),
    (28598, "iso-8859-8", 0x0208),
    (28599, "iso-8859-9", 0x0209),
    (28605, "iso-8859-15", 0x020f),
    (437, "ibm437", 0x0400),
    (850, "ibm850", 0x0410),
    (852, "ibm852", 0x0411),
    (866, "ibm866", 0x041b),
    (932, "shift_jis", 0x0a01),
    (936, "gbk", 0x0421),
    (949, "ks_c_5601-1987", 0x0422),
    (950, "big5", 0x0a03),
    (20866, "koi8-r", 0x0a02),
    (21866, "koi8-u", 0x0a08),
    (51932, "euc-jp", 0x0920),
    (51936, "gb2312", 0x0930),
    (51949, "euc-kr", 0x0940),
    (54936, "gb18030", 0x0632),
];

/// The bit an `NSStringEncoding` carries when it is a `CFStringEncoding` with
/// no Foundation number of its own.
const NS_ENCODING_MASK: u64 = 1 << 31;

/// `NSStringEncoding` 1 through 15 and the two numbered past them, as
/// `(NSStringEncoding, CFStringEncoding)`. Foundation's UTF-8 is 4, and the
/// CoreFoundation side of it is matched as a whole since it shares its low
/// bits with UTF-16.
const NS_ENCODINGS: &[(u64, u32)] = &[
    (1, string::encoding::ASCII),
    (2, 0x0b01), // NEXTSTEP, kCFStringEncodingNextStepLatin
    (3, 0x0920), // Japanese EUC
    (4, string::encoding::UTF8),
    (5, string::encoding::ISO_LATIN_1),
    (6, 0x0021), // kCFStringEncodingMacSymbol
    (7, 0x0bff), // kCFStringEncodingNonLossyASCII
    (8, 0x0420), // Shift JIS, kCFStringEncodingDOSJapanese
    (9, 0x0202), // ISO Latin 2
    (10, string::encoding::UTF16),
    (11, 0x0502), // Windows Cyrillic
    (12, string::encoding::WINDOWS_LATIN1),
    (13, 0x0503), // Windows Greek
    (14, 0x0504), // Windows Latin 5
    (15, 0x0501), // Windows Latin 2
    (21, 0x0820), // ISO-2022-JP
    (30, string::encoding::MAC_ROMAN),
];

/// `unsigned long CFStringConvertEncodingToNSStringEncoding(CFStringEncoding)`.
///
/// An encoding Foundation does not number is answered with the mask bit set,
/// which is how `NSUTF16BigEndianStringEncoding` and its kin are spelled.
pub unsafe extern "C" fn CFStringConvertEncodingToNSStringEncoding(encoding: u32) -> u64 {
    NS_ENCODINGS
        .iter()
        .find(|(_, cf)| *cf == encoding)
        .map_or(u64::from(encoding) | NS_ENCODING_MASK, |(ns, _)| *ns)
}

/// `CFStringEncoding CFStringConvertNSStringEncodingToEncoding(unsigned long)`.
pub unsafe extern "C" fn CFStringConvertNSStringEncodingToEncoding(encoding: u64) -> u32 {
    if let Some((_, cf)) = NS_ENCODINGS.iter().find(|(ns, _)| *ns == encoding) {
        return *cf;
    }
    if encoding & NS_ENCODING_MASK != 0 {
        (encoding & !NS_ENCODING_MASK) as u32
    } else {
        INVALID_ENCODING
    }
}

/// `CFStringEncoding CFStringConvertWindowsCodepageToEncoding(UInt32)`.
pub unsafe extern "C" fn CFStringConvertWindowsCodepageToEncoding(codepage: u32) -> u32 {
    NAMED_ENCODINGS
        .iter()
        .find(|(page, _, _)| *page == codepage)
        .map_or(INVALID_ENCODING, |(_, _, encoding)| *encoding)
}

/// The encoding IANA's charset `name` means, matched the way
/// [`CFStringConvertIANACharSetNameToEncoding`] matches a `CFStringRef`'s
/// text - factored out so a caller with a plain `&str` (a Pascal string
/// decoded elsewhere, say) does not have to build a `CFString` just to ask.
///
/// Names compare without regard to case, as charset names do.
pub fn encoding_for_charset_name(name: &str) -> Option<u32> {
    let name = name.to_ascii_lowercase();
    let name = match name.as_str() {
        "utf8" => "utf-8",
        "ascii" => "us-ascii",
        "latin1" | "iso_8859-1" => "iso-8859-1",
        "cp1252" => "windows-1252",
        "sjis" | "x-sjis" => "shift_jis",
        "utf-16" => return Some(string::encoding::UTF16),
        "utf-32" => return Some(string::encoding::UTF32),
        other => other,
    };
    NAMED_ENCODINGS
        .iter()
        .find(|(_, iana, _)| *iana == name)
        .map(|(_, _, encoding)| *encoding)
}

/// `CFStringEncoding CFStringConvertIANACharSetNameToEncoding(CFStringRef)`.
pub unsafe extern "C" fn CFStringConvertIANACharSetNameToEncoding(name: CFTypeRef) -> u32 {
    let Some(name) = (unsafe { string::as_string(name) }) else {
        return INVALID_ENCODING;
    };
    let name = String::from_utf8_lossy(&name.utf8()).into_owned();
    encoding_for_charset_name(&name).unwrap_or(INVALID_ENCODING)
}

/// `Boolean CFArrayContainsValue(CFArrayRef, CFRange, const void *)`, with the
/// range flattened.
///
/// Compared with the array's own equality callback, which is what makes a search
/// for a string find an equal one rather than only the same object.
///
/// # Safety
///
/// Both arguments are null or objects this runtime allocated.
pub unsafe extern "C" fn CFArrayContainsValue(
    array: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    value: CFTypeRef,
) -> Boolean {
    let Some(contents) = (unsafe { collections::array(array) }) else {
        return 0;
    };
    let (Ok(start), Ok(count)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
    ) else {
        return 0;
    };
    let end = start.saturating_add(count).min(contents.values.len());
    contents
        .values
        .get(start..end)
        .is_some_and(|slice| slice.iter().any(|v| contents.policy.equal(*v, value))) as Boolean
}

/// `CFIndex CFArrayGetFirstIndexOfValue(CFArrayRef, CFRange, const void *)`,
/// with the range flattened: -1 when no value in the range is equal.
///
/// # Safety
///
/// As [`CFArrayContainsValue`].
pub unsafe extern "C" fn CFArrayGetFirstIndexOfValue(
    array: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    value: CFTypeRef,
) -> CFIndex {
    const NOT_FOUND: CFIndex = -1;
    let Some(contents) = (unsafe { collections::array(array) }) else {
        return NOT_FOUND;
    };
    let (Ok(start), Ok(count)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
    ) else {
        return NOT_FOUND;
    };
    let end = start.saturating_add(count).min(contents.values.len());
    contents
        .values
        .get(start..end)
        .and_then(|slice| slice.iter().position(|v| contents.policy.equal(*v, value)))
        .map_or(NOT_FOUND, |at| (start + at) as CFIndex)
}

/// `void CFArrayAppendArray(CFMutableArrayRef, CFArrayRef, CFRange)`, with the
/// range flattened.
///
/// # Safety
///
/// As [`CFArrayContainsValue`].
pub unsafe extern "C" fn CFArrayAppendArray(
    array: CFTypeRef,
    other: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
) {
    let Some(source) = (unsafe { collections::array(other) }) else {
        return;
    };
    let (Ok(start), Ok(count)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
    ) else {
        return;
    };
    let end = start.saturating_add(count).min(source.values.len());
    let Some(taken) = source.values.get(start..end).map(<[_]>::to_vec) else {
        return;
    };
    for value in taken {
        // SAFETY: a value from the other array and the caller's destination; the
        // append refuses an immutable array by name.
        unsafe { CFArrayAppendValue(array, value) };
    }
}

pub unsafe extern "C" fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8 {
    static EMPTY: u8 = 0;
    unsafe { collections::data(data) }.map_or(std::ptr::null(), |d| match d.is_empty() {
        true => &raw const EMPTY,
        false => d.as_ptr(),
    })
}

//

pub unsafe extern "C" fn CFURLGetTypeID() -> CFTypeID {
    crate::base::type_id_of(crate::url::class())
}

/// Turn Carbon's opaque `FSRef` into a URL owned by this CoreFoundation.
/// Only the host knows the reference's layout, so it is asked only to decode
/// the path; the URL object itself remains in this runtime's object model.
pub unsafe extern "C" fn CFURLCreateFromFSRef(
    _allocator: CFAllocatorRef,
    fs_ref: *const c_void,
) -> CFTypeRef {
    if fs_ref.is_null() {
        return std::ptr::null();
    }
    let Some(entry) = carbon(c"FSRefMakePath") else {
        return std::ptr::null();
    };
    // SAFETY: the Carbon entry point has the documented
    // `OSStatus(const FSRef *, UInt8 *, UInt32)` signature.
    let make_path: unsafe extern "C" fn(*const c_void, *mut u8, u32) -> i32 =
        unsafe { std::mem::transmute(entry) };
    let mut bytes = [0_u8; libc::PATH_MAX as usize];
    // SAFETY: `fs_ref` is the caller's live reference and `bytes` is a
    // writable buffer whose exact capacity accompanies it.
    if unsafe { make_path(fs_ref, bytes.as_mut_ptr(), bytes.len() as u32) } != 0 {
        return std::ptr::null();
    }
    let Some(end) = bytes.iter().position(|byte| *byte == 0) else {
        return std::ptr::null();
    };
    let path = String::from_utf8_lossy(&bytes[..end]);
    // The path is the guest's spelling; the host's answers whether it is a
    // folder, unless only a provided framework makes it exist.
    let directory = std::fs::metadata(prefix::ns::host_path(&path))
        .is_ok_and(|metadata| metadata.is_dir())
        || darwin::images::virtual_directory(&path);
    crate::url::new_file_url(&path, directory)
}

/// The Carbon File Manager entry point a guest importing `name` is given.
///
/// An `FSRef` is opaque and only the File Manager that made it can read it, so
/// these two calls must reach the same one the guest's `FSFindFolder` did.
/// That is `coreservices::files`, published through a synthetic library rather
/// than this binary's exports, so a process-wide `dlsym` would find Apple's
/// instead - which cannot read this tree's references, and answered null.
fn carbon(name: &std::ffi::CStr) -> Option<*mut c_void> {
    let address = darwin::symbol(name.to_str().ok()?)?;
    Some(address as usize as *mut c_void)
}

pub unsafe extern "C" fn CFURLGetFSRef(url: CFTypeRef, fs_ref: *mut c_void) -> Boolean {
    if fs_ref.is_null() {
        return 0;
    }
    // SAFETY: a URL or null.
    let Some(path) = (unsafe { crate::url::as_url(url) }).and_then(|url| url.file_path()) else {
        return 0;
    };
    let Ok(path) = std::ffi::CString::new(path) else {
        return 0;
    };
    let Some(entry) = carbon(c"FSPathMakeRef") else {
        return 0;
    };
    // SAFETY: the entry has the documented Carbon signature; the guest supplied
    // storage for an `FSRef`, whose layout is architecture independent opaque
    // bytes.
    let make_ref: unsafe extern "C" fn(*const u8, *mut c_void, *mut u8) -> i32 =
        unsafe { std::mem::transmute(entry) };
    u8::from(unsafe { make_ref(path.as_ptr().cast(), fs_ref, std::ptr::null_mut()) } == 0)
}

/// What starts every bookmark this tree makes; the guest path of the item
/// follows. Apple's format records volume and file identifiers this host
/// cannot supply, and a bookmark is opaque to the program that holds one.
const BOOKMARK_MAGIC: &[u8] = b"RMBookmark\0";

/// The guest path of a file URL, and the host path it names.
fn url_paths(url: CFTypeRef) -> Option<(String, std::path::PathBuf)> {
    // SAFETY: a URL or null.
    let path = unsafe { crate::url::as_url(url) }?.file_path()?;
    let host = prefix::ns::host_path(&path);
    Some((path, host))
}

/// The guest path a bookmark from [`CFURLCreateBookmarkData`] records.
fn bookmark_path(data: CFTypeRef) -> Option<String> {
    // SAFETY: a data object or null.
    let bytes = unsafe { collections::data(data) }?;
    let path = bytes.strip_prefix(BOOKMARK_MAGIC)?;
    String::from_utf8(path.to_vec()).ok()
}

/// `CFDataRef CFURLCreateBookmarkData(CFAllocatorRef, CFURLRef,
/// CFURLBookmarkCreationOptions, CFArrayRef, CFURLRef, CFErrorRef *)`
///
/// Null, as on a Mac, for an item that is not there. No error object is made.
pub unsafe extern "C" fn CFURLCreateBookmarkData(
    _allocator: CFAllocatorRef,
    url: CFTypeRef,
    _options: u64,
    _properties: CFTypeRef,
    _relative_to: CFTypeRef,
    _error: *mut CFTypeRef,
) -> CFTypeRef {
    let Some((path, host)) = url_paths(url) else {
        return std::ptr::null();
    };
    if std::fs::symlink_metadata(&host).is_err() {
        return std::ptr::null();
    }
    let mut bytes = BOOKMARK_MAGIC.to_vec();
    bytes.extend_from_slice(path.as_bytes());
    collections::new_data(bytes)
}

/// `CFURLRef CFURLCreateByResolvingBookmarkData(CFAllocatorRef, CFDataRef,
/// CFURLBookmarkResolutionOptions, CFURLRef, CFArrayRef, Boolean *, CFErrorRef *)`
pub unsafe extern "C" fn CFURLCreateByResolvingBookmarkData(
    _allocator: CFAllocatorRef,
    bookmark: CFTypeRef,
    _options: u64,
    _relative_to: CFTypeRef,
    _properties: CFTypeRef,
    is_stale: *mut Boolean,
    _error: *mut CFTypeRef,
) -> CFTypeRef {
    let Some(path) = bookmark_path(bookmark) else {
        return std::ptr::null();
    };
    let Ok(metadata) = std::fs::metadata(prefix::ns::host_path(&path)) else {
        return std::ptr::null();
    };
    if !is_stale.is_null() {
        // SAFETY: the caller's writable `Boolean`.
        unsafe { *is_stale = 0 };
    }
    crate::url::new_file_url(&path, metadata.is_dir())
}

/// `Boolean CFURLWriteBookmarkDataToFile(CFDataRef, CFURLRef,
/// CFURLBookmarkFileCreationOptions, CFErrorRef *)`
///
/// A Finder alias file is a format the host cannot follow, so the alias is
/// written as a symlink, which both a Mac and this host resolve.
pub unsafe extern "C" fn CFURLWriteBookmarkDataToFile(
    bookmark: CFTypeRef,
    file: CFTypeRef,
    _options: u64,
    _error: *mut CFTypeRef,
) -> Boolean {
    let (Some(target), Some((_, at))) = (bookmark_path(bookmark), url_paths(file)) else {
        return 0;
    };
    let Ok(c_at) = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()) else {
        return 0;
    };
    if prefix::ns::may_write_at(libc::AT_FDCWD, &c_at).is_err() {
        return 0;
    }
    if std::fs::symlink_metadata(&at).is_ok_and(|m| !m.is_dir()) {
        let _ = libc::os::fs::remove_file(&at);
    }
    u8::from(libc::os::fs::symlink(prefix::ns::host_path(&target), &at).is_ok())
}

/// `CFDataRef CFURLCreateBookmarkDataFromFile(CFAllocatorRef, CFURLRef, CFErrorRef *)`
///
/// Reads back what [`CFURLWriteBookmarkDataToFile`] wrote: a symlink.
pub unsafe extern "C" fn CFURLCreateBookmarkDataFromFile(
    _allocator: CFAllocatorRef,
    file: CFTypeRef,
    _error: *mut CFTypeRef,
) -> CFTypeRef {
    let Some((_, at)) = url_paths(file) else {
        return std::ptr::null();
    };
    let Ok(target) = libc::os::fs::read_link(&at) else {
        return std::ptr::null();
    };
    let guest = prefix::ns::to_guest(&target).unwrap_or(target);
    let mut bytes = BOOKMARK_MAGIC.to_vec();
    bytes.extend_from_slice(guest.as_os_str().as_encoded_bytes());
    collections::new_data(bytes)
}

/// `kCFURLPOSIXPathStyle`, which is how a path on this host is written.
const POSIX_PATH_STYLE: CFIndex = 0;
/// `kCFURLHFSPathStyle`: `Volume:folder:file`, colon-separated, deprecated
/// since Mac OS X shipped and still asked for by code of that vintage.
const HFS_PATH_STYLE: CFIndex = 1;

/// A POSIX path in the old Mac notation.
///
/// There are no HFS volumes here, so the leading name is the root directory's:
/// a path under `/` becomes `/:home:user:game`. That keeps the two directions
/// exact inverses of each other - see [`posix_from_hfs`] - which is the only
/// thing a caller that converts a path and converts it back depends on. It is
/// *not* a path this host can open, but neither is an HFS path on a Mac: a
/// caller asking for this notation knows it has left the POSIX one.
fn hfs_from_posix(path: &str) -> String {
    let mut out = String::new();
    for (at, component) in path.trim_start_matches('/').split('/').enumerate() {
        if at == 0 {
            out.push('/');
        }
        out.push(':');
        // A colon is the separator there and a legal byte here, and the Finder
        // shows such a name with a slash - which is the same swap, the other
        // way round.
        out.push_str(&component.replace(':', "/"));
    }
    match out.is_empty() {
        true => "/".to_string(),
        false => out,
    }
}

/// The inverse of [`hfs_from_posix`].
fn posix_from_hfs(path: &str) -> String {
    let mut components = path.split(':');
    // The volume, which is the root directory here.
    let _ = components.next();
    let mut out = String::new();
    for component in components {
        out.push('/');
        out.push_str(&component.replace('/', ":"));
    }
    match out.is_empty() {
        true => "/".to_string(),
        false => out,
    }
}

pub unsafe extern "C" fn CFURLCreateWithFileSystemPath(
    _allocator: CFAllocatorRef,
    path: CFTypeRef,
    style: CFIndex,
    directory: Boolean,
) -> CFTypeRef {
    if style != POSIX_PATH_STYLE && style != HFS_PATH_STYLE {
        // The Windows path style describes a drive letter and a separator this
        // runtime has no notion of, so a path in it read as POSIX would name a
        // different file rather than fail.
        objc::fail!("CFURLCreateWithFileSystemPath: path style {style} is neither POSIX nor HFS");
    }
    // SAFETY: a `CFString` or null.
    let Some(path) = (unsafe { string::as_string(path) }) else {
        return std::ptr::null();
    };
    let bytes = path.utf8();
    let Ok(path) = std::str::from_utf8(&bytes) else {
        return std::ptr::null();
    };
    let converted;
    let path = match style {
        HFS_PATH_STYLE => {
            converted = posix_from_hfs(path);
            converted.as_str()
        }
        _ => path,
    };
    crate::url::new_file_url(path, directory != 0)
}

pub unsafe extern "C" fn CFURLCreateWithFileSystemPathRelativeToBase(
    _allocator: CFAllocatorRef,
    path: CFTypeRef,
    style: CFIndex,
    directory: Boolean,
    base: CFTypeRef,
) -> CFTypeRef {
    if style != POSIX_PATH_STYLE {
        objc::fail!("CFURLCreateWithFileSystemPathRelativeToBase: path style {style} is not POSIX");
    }
    // SAFETY: a string and optional URL.
    let Some(path) = (unsafe { string::as_string(path) }) else {
        return std::ptr::null();
    };
    let path_bytes = path.utf8();
    let Ok(path) = std::str::from_utf8(&path_bytes) else {
        return std::ptr::null();
    };
    if path.starts_with('/') {
        return crate::url::new_file_url(path, directory != 0);
    }
    let Some(base_path) = (unsafe { crate::url::as_url(base) }).and_then(|base| base.file_path())
    else {
        return crate::url::new_file_url(path, directory != 0);
    };
    let joined = format!("{}/{path}", base_path.trim_end_matches('/'));
    crate::url::new_file_url(&joined, directory != 0)
}

pub unsafe extern "C" fn CFURLCreateWithString(
    _allocator: CFAllocatorRef,
    text: CFTypeRef,
    base: CFTypeRef,
) -> CFTypeRef {
    // SAFETY: a string and an optional URL.
    let Some(text) = (unsafe { string::as_string(text) }) else {
        return std::ptr::null();
    };
    let text_bytes = text.utf8();
    let Ok(text) = std::str::from_utf8(&text_bytes) else {
        return std::ptr::null();
    };
    let Some(base) = (unsafe { crate::url::as_url(base) }) else {
        return crate::url::new(text);
    };
    if text.contains(':') {
        return crate::url::new(text);
    }
    let absolute = if text.starts_with('/') {
        match base.text.find("://") {
            Some(scheme_end) => {
                let authority_end = base.text[scheme_end + 3..]
                    .find('/')
                    .map_or(base.text.len(), |slash| scheme_end + 3 + slash);
                format!("{}{text}", &base.text[..authority_end])
            }
            None => text.to_string(),
        }
    } else {
        let directory_end = base
            .text
            .rfind('/')
            .map_or(base.text.len(), |slash| slash + 1);
        format!("{}{text}", &base.text[..directory_end])
    };
    crate::url::new(&absolute)
}

pub unsafe extern "C" fn CFURLGetString(url: CFTypeRef) -> CFTypeRef {
    // SAFETY: a URL or null.
    unsafe { crate::url::as_url(url) }.map_or(std::ptr::null(), crate::url::Contents::string)
}

pub unsafe extern "C" fn CFURLCopyAbsoluteURL(url: CFTypeRef) -> CFTypeRef {
    // URLs are stored absolute after construction, so a copy preserves text.
    // SAFETY: a URL or null.
    unsafe { crate::url::as_url(url) }.map_or(std::ptr::null(), |url| crate::url::new(&url.text))
}

fn copied_url_piece(
    url: CFTypeRef,
    piece: impl FnOnce(&crate::url::Contents) -> String,
) -> CFTypeRef {
    // SAFETY: callers pass through the guest's live URL argument.
    unsafe { crate::url::as_url(url) }.map_or(std::ptr::null(), |url| {
        let piece = piece(url);
        string::from_bytes(piece.as_bytes(), false)
    })
}

pub unsafe extern "C" fn CFURLCopyPath(url: CFTypeRef) -> CFTypeRef {
    copied_url_piece(url, crate::url::Contents::path)
}

pub unsafe extern "C" fn CFURLCopyLastPathComponent(url: CFTypeRef) -> CFTypeRef {
    copied_url_piece(url, |url| {
        url.path()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string()
    })
}

pub unsafe extern "C" fn CFURLCopyScheme(url: CFTypeRef) -> CFTypeRef {
    copied_url_piece(url, crate::url::Contents::scheme)
}

pub unsafe extern "C" fn CFURLCopyHostName(url: CFTypeRef) -> CFTypeRef {
    copied_url_piece(url, |url| {
        let Some((_, rest)) = url.text.split_once("://") else {
            return String::new();
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let host_port = authority.rsplit('@').next().unwrap_or_default();
        if host_port.starts_with('[') {
            return host_port
                .find(']')
                .map_or(host_port, |end| &host_port[..=end])
                .to_string();
        }
        host_port.split(':').next().unwrap_or_default().to_string()
    })
}

pub unsafe extern "C" fn CFURLGetPortNumber(url: CFTypeRef) -> i32 {
    // SAFETY: a URL or null.
    let Some(url) = (unsafe { crate::url::as_url(url) }) else {
        return -1;
    };
    let Some((_, rest)) = url.text.split_once("://") else {
        return -1;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    if host_port.starts_with('[') {
        return host_port
            .split_once("]:")
            .and_then(|(_, port)| port.parse().ok())
            .unwrap_or(-1);
    }
    host_port
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(-1)
}

pub unsafe extern "C" fn CFURLHasDirectoryPath(url: CFTypeRef) -> Boolean {
    // SAFETY: a URL or null.
    u8::from(unsafe { crate::url::as_url(url) }.is_some_and(|url| {
        url.text
            .split(['?', '#'])
            .next()
            .is_some_and(|path| path.ends_with('/'))
    }))
}

pub unsafe extern "C" fn CFURLCreateCopyAppendingPathComponent(
    _allocator: CFAllocatorRef,
    url: CFTypeRef,
    component: CFTypeRef,
    directory: Boolean,
) -> CFTypeRef {
    // SAFETY: a URL and a string from this runtime.
    let (Some(base), Some(component)) = (unsafe { crate::url::as_url(url) }, unsafe {
        string::as_string(component)
    }) else {
        return std::ptr::null();
    };
    let Some(mut path) = base.file_path() else {
        return std::ptr::null();
    };
    let component = component.utf8();
    let Ok(component) = std::str::from_utf8(&component) else {
        return std::ptr::null();
    };
    if !path.ends_with('/') {
        path.push('/');
    }
    path.push_str(component.trim_matches('/'));
    crate::url::new_file_url(&path, directory != 0)
}

pub unsafe extern "C" fn CFURLCreateCopyDeletingLastPathComponent(
    _allocator: CFAllocatorRef,
    url: CFTypeRef,
) -> CFTypeRef {
    // SAFETY: a URL or null.
    let Some(url) = (unsafe { crate::url::as_url(url) }) else {
        return std::ptr::null();
    };
    if let Some(path) = url.file_path() {
        return std::path::Path::new(&path)
            .parent()
            .and_then(std::path::Path::to_str)
            .map_or(std::ptr::null(), |parent| {
                crate::url::new_file_url(parent, true)
            });
    }
    let suffix = url.text.find(['?', '#']).unwrap_or(url.text.len());
    let path = &url.text[..suffix];
    let Some(slash) = path.trim_end_matches('/').rfind('/') else {
        return crate::url::new(&url.text);
    };
    crate::url::new(&format!("{}/", &path[..slash]))
}

pub unsafe extern "C" fn CFURLCreateCopyDeletingPathExtension(
    _allocator: CFAllocatorRef,
    url: CFTypeRef,
) -> CFTypeRef {
    // SAFETY: a URL or null.
    let Some(url) = (unsafe { crate::url::as_url(url) }) else {
        return std::ptr::null();
    };
    crate::url::new(&url.deleting_path_extension())
}

/// Add URL percent escapes while preserving the caller-selected exceptions.
pub unsafe extern "C" fn CFURLCreateStringByAddingPercentEscapes(
    _allocator: CFAllocatorRef,
    original: CFTypeRef,
    leave_unescaped: CFTypeRef,
    force_escaped: CFTypeRef,
    encoding: u32,
) -> CFTypeRef {
    if encoding != string::encoding::UTF8 {
        objc::fail!("CFURLCreateStringByAddingPercentEscapes: unsupported encoding {encoding:#x}");
    }
    // SAFETY: strings or null for the two sets.
    let Some(original) = (unsafe { string::as_string(original) }) else {
        return std::ptr::null();
    };
    let leave = unsafe { string::as_string(leave_unescaped) }
        .map(|value| String::from_utf8_lossy(&value.utf8()).into_owned())
        .unwrap_or_default();
    let force = unsafe { string::as_string(force_escaped) }
        .map(|value| String::from_utf8_lossy(&value.utf8()).into_owned())
        .unwrap_or_default();
    let original_utf8 = original.utf8();
    let source = String::from_utf8_lossy(&original_utf8);
    let mut escaped = String::with_capacity(source.len());
    for character in source.chars() {
        let ordinarily_legal =
            character.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(character);
        if (ordinarily_legal || leave.contains(character)) && !force.contains(character) {
            escaped.push(character);
        } else {
            let mut utf8 = [0_u8; 4];
            for byte in character.encode_utf8(&mut utf8).bytes() {
                escaped.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    string::from_bytes(escaped.as_bytes(), false)
}

unsafe fn replacing_percent_escapes(
    original: CFTypeRef,
    leave_escaped: CFTypeRef,
    encoding: u32,
) -> CFTypeRef {
    if encoding != string::encoding::UTF8 {
        return std::ptr::null();
    }
    // SAFETY: strings or null.
    let Some(original) = (unsafe { string::as_string(original) }) else {
        return std::ptr::null();
    };
    let leave = unsafe { string::as_string(leave_escaped) }
        .map(|value| String::from_utf8_lossy(&value.utf8()).into_owned())
        .unwrap_or_default();
    let bytes = original.utf8();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let value = if bytes[index] == b'%' && index + 2 < bytes.len() {
            std::str::from_utf8(&bytes[index + 1..index + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        } else {
            None
        };
        match value {
            Some(value) if value.is_ascii() && leave.contains(value as char) => {
                decoded.extend_from_slice(&bytes[index..index + 3]);
                index += 3;
            }
            Some(value) => {
                decoded.push(value);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    string::from_bytes(&decoded, false)
}

pub unsafe extern "C" fn CFURLCreateStringByReplacingPercentEscapes(
    _allocator: CFAllocatorRef,
    original: CFTypeRef,
    leave_escaped: CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the arguments retain their documented meaning.
    unsafe { replacing_percent_escapes(original, leave_escaped, string::encoding::UTF8) }
}

pub unsafe extern "C" fn CFURLCreateStringByReplacingPercentEscapesUsingEncoding(
    _allocator: CFAllocatorRef,
    original: CFTypeRef,
    leave_escaped: CFTypeRef,
    encoding: u32,
) -> CFTypeRef {
    // SAFETY: the arguments retain their documented meaning.
    unsafe { replacing_percent_escapes(original, leave_escaped, encoding) }
}

pub unsafe extern "C" fn CFURLCopyFileSystemPath(url: CFTypeRef, style: CFIndex) -> CFTypeRef {
    if style != POSIX_PATH_STYLE && style != HFS_PATH_STYLE {
        objc::fail!("CFURLCopyFileSystemPath: path style {style} is neither POSIX nor HFS");
    }
    // SAFETY: a URL or null.
    let Some(path) = (unsafe { crate::url::as_url(url) }).and_then(|url| url.file_path()) else {
        return std::ptr::null();
    };
    let path = match style {
        HFS_PATH_STYLE => hfs_from_posix(&path),
        _ => path,
    };
    string::from_bytes(path.as_bytes(), false)
}

/// `CFURLGetFileSystemRepresentation`, which fills `buffer` with a
/// NUL-terminated path and says whether it fit.
///
/// `resolve` is ignored: every URL here is absolute already, so there is no base
/// to resolve against and the two answers are the same one.
pub unsafe extern "C" fn CFURLGetFileSystemRepresentation(
    url: CFTypeRef,
    _resolve: Boolean,
    buffer: *mut u8,
    length: CFIndex,
) -> Boolean {
    // SAFETY: a `CFURL` or null.
    let Some(url) = (unsafe { crate::url::as_url(url) }) else {
        return 0;
    };
    if buffer.is_null() || length <= 0 {
        return 0;
    }
    // Only a file URL has a file system representation. Apple's answers false
    // for anything else rather than handing back the path component, which a
    // caller would then try to open.
    let Some(path) = url.file_path() else {
        return 0;
    };
    let path = path.as_bytes();
    // The NUL is part of what has to fit: a caller passes `PATH_MAX` and then
    // reads the buffer as a C string.
    if path.len() >= length as usize {
        return 0;
    }
    // SAFETY: `buffer` holds `length` bytes by the caller's contract, and the
    // check above leaves room for the path and its terminator.
    unsafe {
        std::ptr::copy_nonoverlapping(path.as_ptr(), buffer, path.len());
        *buffer.add(path.len()) = 0;
    }
    1
}

//

pub unsafe extern "C" fn CFUUIDGetTypeID() -> CFTypeID {
    crate::base::type_id_of(crate::uuid::class())
}

pub unsafe extern "C" fn CFUUIDCreate(_allocator: CFAllocatorRef) -> CFTypeRef {
    crate::uuid::new(crate::uuid::generate())
}

/// `CFStringRef CFUUIDCreateString(CFAllocatorRef, CFUUIDRef)`
pub unsafe extern "C" fn CFUUIDCreateString(
    _allocator: CFAllocatorRef,
    uuid: CFTypeRef,
) -> CFTypeRef {
    // SAFETY: a `CFUUID` or null.
    let Some(bytes) = (unsafe { crate::uuid::bytes_of(uuid) }) else {
        return std::ptr::null();
    };
    string::from_bytes(crate::uuid::format(&bytes).as_bytes(), false)
}

/// `CFUUIDGetConstantUUIDWithBytes`, whose sixteen bytes are sixteen arguments.
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn CFUUIDGetConstantUUIDWithBytes(
    _allocator: CFAllocatorRef,
    b0: u8,
    b1: u8,
    b2: u8,
    b3: u8,
    b4: u8,
    b5: u8,
    b6: u8,
    b7: u8,
    b8: u8,
    b9: u8,
    b10: u8,
    b11: u8,
    b12: u8,
    b13: u8,
    b14: u8,
    b15: u8,
) -> CFTypeRef {
    crate::uuid::constant([
        b0, b1, b2, b3, b4, b5, b6, b7, b8, b9, b10, b11, b12, b13, b14, b15,
    ])
}

use std::sync::Arc;
use std::time::Duration;

use crate::runloop::{self, RunLoop, Source, Timer};

/// `CFRunLoopSourceContext`, as a guest lays it out.
#[repr(C)]
pub struct CFRunLoopSourceContext {
    pub version: CFIndex,
    pub info: *mut c_void,
    pub retain: *const c_void,
    pub release: *const c_void,
    pub copy_description: *const c_void,
    pub equal: *const c_void,
    pub hash: *const c_void,
    pub schedule: *const c_void,
    pub cancel: *const c_void,
    pub perform: Option<runloop::Perform>,
}

/// `CFRunLoopTimerContext`.
#[repr(C)]
pub struct CFRunLoopTimerContext {
    pub version: CFIndex,
    pub info: *mut c_void,
    pub retain: *const c_void,
    pub release: *const c_void,
    pub copy_description: *const c_void,
}

/// A leaked `Arc`, as the C world holds one.
///
/// Never reclaimed. A `CFRunLoopSourceRef` is owned by the loop it was added to
/// as much as by the guest that made it, and freeing one on the guest's last
/// release would take the loop's out from under it - which is a use-after-free
/// where the leak is a few dozen bytes.
fn leak<T>(value: Arc<T>) -> CFTypeRef {
    Arc::into_raw(value) as CFTypeRef
}

/// Borrow a leaked `Arc` without changing its count.
///
/// `ManuallyDrop`, because the `Arc` is reconstructed from a pointer that is
/// still owned by the C world: letting it drop would release a reference nobody
/// took.
///
/// Anything this crate did not make is `None` rather than a `T`, which is what
/// keeps a source from some other CoreFoundation - IOKit's notification port
/// makes one - from being read as this crate's. See [`runloop::note`].
///
/// # Safety
///
/// `p` must be a pointer [`leak`] produced for a `T`, or one of the stable
/// pointers `CFRunLoopGetCurrent` hands out.
unsafe fn borrow<T: 'static>(p: CFTypeRef) -> Option<std::mem::ManuallyDrop<Arc<T>>> {
    if !runloop::is_noted::<T>(p as usize) {
        return None;
    }
    Some(std::mem::ManuallyDrop::new(unsafe {
        Arc::from_raw(p as *const T)
    }))
}

/// A run loop's address, which is stable for as long as its thread runs.
///
/// Not `leak`: `CFRunLoopGetCurrent` is called once a frame by anything with a
/// frame, and handing out an owned reference each time would add one to the
/// count forever. The thread-local holds the loop alive, so borrowing is both
/// sound and stable.
pub unsafe extern "C" fn CFRunLoopGetCurrent() -> CFTypeRef {
    Arc::as_ptr(&runloop::current()) as CFTypeRef
}

pub unsafe extern "C" fn CFRunLoopGetMain() -> CFTypeRef {
    Arc::as_ptr(&runloop::main()) as CFTypeRef
}

/// The mode name a guest passed, as a Rust string.
///
/// # Safety
///
/// `mode` must be null or a `CFStringRef`.
unsafe fn mode_name(mode: CFTypeRef) -> String {
    match unsafe { string::as_string(mode) } {
        Some(s) => String::from_utf8_lossy(&s.utf8()).into_owned(),
        // Null is `kCFRunLoopDefaultMode` in every call that takes one.
        None => runloop::DEFAULT_MODE.to_string(),
    }
}

pub unsafe extern "C" fn CFRunLoopRunInMode(
    mode: CFTypeRef,
    seconds: f64,
    return_after_source_handled: Boolean,
) -> i32 {
    // SAFETY: a `CFStringRef` or null.
    let (name, loop_) = unsafe { (mode_name(mode), runloop::current()) };
    loop_.run_in_mode(&name, seconds, return_after_source_handled != 0)
}

pub unsafe extern "C" fn CFRunLoopRun() {
    // `CFRunLoopRun` is the default mode with no timeout, until stopped.
    runloop::current().run_in_mode(runloop::DEFAULT_MODE, f64::INFINITY, false);
}

/// `CFStringRef CFRunLoopCopyCurrentMode(CFRunLoopRef)`: NULL when the loop is
/// not running.
pub unsafe extern "C" fn CFRunLoopCopyCurrentMode(loop_: CFTypeRef) -> CFTypeRef {
    let Some(l) = (unsafe { borrow::<RunLoop>(loop_) }) else {
        return std::ptr::null();
    };
    l.current_mode().map_or(std::ptr::null(), |mode| {
        string::from_bytes(mode.as_bytes(), false)
    })
}

pub unsafe extern "C" fn CFRunLoopStop(loop_: CFTypeRef) {
    if let Some(l) = unsafe { borrow::<RunLoop>(loop_) } {
        l.stop();
    }
}

/// `void CFRunLoopPerformBlock(CFRunLoopRef, CFTypeRef mode, void (^)(void))`.
/// The mode is one mode's name or an array of them.
pub unsafe extern "C" fn CFRunLoopPerformBlock(
    loop_: CFTypeRef,
    mode: CFTypeRef,
    block: CFTypeRef,
) {
    let Some(l) = (unsafe { borrow::<RunLoop>(loop_) }) else {
        return;
    };
    let modes = match unsafe { collections::array(mode) } {
        // SAFETY: the array's elements are mode names.
        Some(array) => array
            .values
            .iter()
            .map(|m| unsafe { mode_name(*m) })
            .collect(),
        None => vec![unsafe { mode_name(mode) }],
    };
    let block = objc::block::copy(block as objc::object::Id);
    if !block.is_null() {
        l.perform_block(&modes, block as usize);
    }
}

pub unsafe extern "C" fn CFRunLoopWakeUp(loop_: CFTypeRef) {
    if let Some(l) = unsafe { borrow::<RunLoop>(loop_) } {
        l.wake();
    }
}

pub unsafe extern "C" fn CFRunLoopSourceCreate(
    _allocator: CFAllocatorRef,
    _order: CFIndex,
    context: *const CFRunLoopSourceContext,
) -> CFTypeRef {
    if context.is_null() {
        return std::ptr::null();
    }
    // SAFETY: a live context structure.
    let context = unsafe { &*context };
    if context.version != 0 {
        // A version-1 source is a mach port, and this runtime has no Mach.
        // Accepting one would produce a source that is never fired, which is a
        // program that hangs with nothing anywhere to say why.
        objc::fail!(
            "CFRunLoopSourceCreate: version {} is a mach-port source, which this runtime has no Mach for",
            context.version
        );
    }
    leak(runloop::new_source(context.perform, context.info as usize))
}

/// `CFRunLoopObserverRef CFRunLoopObserverCreate(CFAllocatorRef,
/// CFOptionFlags activities, Boolean repeats, CFIndex order,
/// CFRunLoopObserverCallBack, CFRunLoopObserverContext *)`
///
/// The context's `info` is what the callback is handed back; its retain and release
/// callbacks are not called, as they are not for a source here either - the
/// observer lives until the caller invalidates it.
///
/// # Safety
///
/// `context` is null or a live `CFRunLoopObserverContext`.
pub unsafe extern "C" fn CFRunLoopObserverCreate(
    _allocator: CFAllocatorRef,
    activities: u32,
    repeats: Boolean,
    order: CFIndex,
    callback: Option<runloop::ObserverCallback>,
    context: *const CFRunLoopObserverContext,
) -> CFTypeRef {
    let info = match context.is_null() {
        true => 0,
        // SAFETY: the caller states it is a live context.
        false => (unsafe { (*context).info }) as usize,
    };
    leak(runloop::new_observer(
        activities,
        repeats != 0,
        order as i32,
        callback,
        info,
    ))
}

/// `CFRunLoopObserverRef CFRunLoopObserverCreateWithHandler(CFAllocatorRef,
/// CFOptionFlags activities, Boolean repeats, CFIndex order,
/// void (^)(CFRunLoopObserverRef, CFRunLoopActivity))`
pub unsafe extern "C" fn CFRunLoopObserverCreateWithHandler(
    _allocator: CFAllocatorRef,
    activities: u32,
    repeats: Boolean,
    order: CFIndex,
    block: CFTypeRef,
) -> CFTypeRef {
    let block = objc::block::copy(block as objc::object::Id) as usize;
    leak(runloop::new_observer_owning(
        activities,
        repeats != 0,
        order as i32,
        (block != 0).then_some(observer_handler as runloop::ObserverCallback),
        block,
        runloop::OwnedBlock::new(block),
    ))
}

/// Run the block a `...WithHandler` observer was made with, which is its `info`.
unsafe extern "C" fn observer_handler(observer: CFTypeRef, activity: u32, block: *mut c_void) {
    let block = block as objc::object::Id;
    // SAFETY: a `void (^)(CFRunLoopObserverRef, CFRunLoopActivity)` the observer
    // owns, whose `invoke` takes the block and then the block's arguments.
    unsafe {
        if let Some(invoke) = objc::block::invoke(block) {
            let f: unsafe extern "C" fn(objc::object::Id, CFTypeRef, usize) =
                std::mem::transmute(invoke);
            f(block, observer, activity as usize);
        }
    }
}

/// `CFRunLoopObserverContext`, of which only `info` is read.
#[repr(C)]
pub struct CFRunLoopObserverContext {
    pub version: CFIndex,
    pub info: *mut std::ffi::c_void,
    pub retain: Option<unsafe extern "C" fn(*const std::ffi::c_void) -> *const std::ffi::c_void>,
    pub release: Option<unsafe extern "C" fn(*const std::ffi::c_void)>,
    pub copy_description: Option<unsafe extern "C" fn(*const std::ffi::c_void) -> CFTypeRef>,
}

pub unsafe extern "C" fn CFRunLoopObserverInvalidate(observer: CFTypeRef) {
    if let Some(o) = unsafe { borrow::<runloop::Observer>(observer) } {
        o.invalidate();
    }
}

pub unsafe extern "C" fn CFRunLoopObserverIsValid(observer: CFTypeRef) -> Boolean {
    unsafe { borrow::<runloop::Observer>(observer) }.is_some_and(|o| o.is_valid()) as Boolean
}

pub unsafe extern "C" fn CFRunLoopObserverGetOrder(observer: CFTypeRef) -> CFIndex {
    unsafe { borrow::<runloop::Observer>(observer) }.map_or(0, |o| o.order() as CFIndex)
}

pub unsafe extern "C" fn CFRunLoopAddObserver(
    loop_: CFTypeRef,
    observer: CFTypeRef,
    mode: CFTypeRef,
) {
    let (Some(l), Some(o)) = (unsafe { borrow::<RunLoop>(loop_) }, unsafe {
        borrow::<runloop::Observer>(observer)
    }) else {
        return;
    };
    l.add_observer(&o, &unsafe { mode_name(mode) });
}

pub unsafe extern "C" fn CFRunLoopRemoveObserver(
    loop_: CFTypeRef,
    observer: CFTypeRef,
    mode: CFTypeRef,
) {
    let (Some(l), Some(o)) = (unsafe { borrow::<RunLoop>(loop_) }, unsafe {
        borrow::<runloop::Observer>(observer)
    }) else {
        return;
    };
    l.remove_observer(&o, &unsafe { mode_name(mode) });
}

pub unsafe extern "C" fn CFRunLoopContainsObserver(
    loop_: CFTypeRef,
    observer: CFTypeRef,
    mode: CFTypeRef,
) -> Boolean {
    let (Some(l), Some(o)) = (unsafe { borrow::<RunLoop>(loop_) }, unsafe {
        borrow::<runloop::Observer>(observer)
    }) else {
        return 0;
    };
    l.contains_observer(&o, &unsafe { mode_name(mode) }) as Boolean
}

/// `void CFRunLoopAddCommonMode(CFRunLoopRef, CFStringRef)`
pub unsafe extern "C" fn CFRunLoopAddCommonMode(loop_: CFTypeRef, mode: CFTypeRef) {
    let Some(l) = (unsafe { borrow::<RunLoop>(loop_) }) else {
        return;
    };
    l.add_common_mode(&unsafe { mode_name(mode) });
}

/// `Boolean CFRunLoopIsWaiting(CFRunLoopRef)`
pub unsafe extern "C" fn CFRunLoopIsWaiting(loop_: CFTypeRef) -> Boolean {
    unsafe { borrow::<RunLoop>(loop_) }.is_some_and(|l| l.is_waiting()) as Boolean
}

pub unsafe extern "C" fn CFRunLoopSourceSignal(source: CFTypeRef) {
    if let Some(s) = unsafe { borrow::<Source>(source) } {
        s.signal();
    }
}

pub unsafe extern "C" fn CFRunLoopSourceInvalidate(source: CFTypeRef) {
    if let Some(s) = unsafe { borrow::<Source>(source) } {
        s.invalidate();
    }
}

pub unsafe extern "C" fn CFRunLoopSourceIsValid(source: CFTypeRef) -> Boolean {
    unsafe { borrow::<Source>(source) }.is_some_and(|s| s.is_valid()) as Boolean
}

pub unsafe extern "C" fn CFRunLoopAddSource(loop_: CFTypeRef, source: CFTypeRef, mode: CFTypeRef) {
    let (Some(l), Some(s)) = (unsafe { borrow::<RunLoop>(loop_) }, unsafe {
        borrow::<Source>(source)
    }) else {
        return;
    };
    l.add_source(&s, &unsafe { mode_name(mode) });
}

pub unsafe extern "C" fn CFRunLoopRemoveSource(
    loop_: CFTypeRef,
    source: CFTypeRef,
    mode: CFTypeRef,
) {
    let (Some(l), Some(s)) = (unsafe { borrow::<RunLoop>(loop_) }, unsafe {
        borrow::<Source>(source)
    }) else {
        return;
    };
    l.remove_source(&s, &unsafe { mode_name(mode) });
}

pub unsafe extern "C" fn CFRunLoopContainsSource(
    loop_: CFTypeRef,
    source: CFTypeRef,
    mode: CFTypeRef,
) -> Boolean {
    let (Some(l), Some(s)) = (unsafe { borrow::<RunLoop>(loop_) }, unsafe {
        borrow::<Source>(source)
    }) else {
        return 0;
    };
    l.contains_source(&s, &unsafe { mode_name(mode) }) as Boolean
}

/// `CFAbsoluteTime` is seconds since 2001; a fire date is one of those.
///
/// Converted to a delay rather than kept as an absolute: the loop measures with
/// a monotonic clock, which is the only one a timer should depend on.
fn delay_until(fire_date: f64) -> Duration {
    let now = absolute_time();
    Duration::from_secs_f64((fire_date - now).max(0.0).min(1e9))
}

/// Seconds since 2001-01-01, which is `CFAbsoluteTimeGetCurrent`.
fn absolute_time() -> f64 {
    const APPLE_EPOCH: f64 = 978_307_200.0;
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() - APPLE_EPOCH)
        .unwrap_or(0.0)
}

pub type CFTimeInterval = f64;
pub type CFAbsoluteTime = CFTimeInterval;

pub unsafe extern "C" fn CFAbsoluteTimeGetCurrent() -> CFAbsoluteTime {
    absolute_time()
}

pub unsafe extern "C" fn CFRunLoopTimerCreate(
    _allocator: CFAllocatorRef,
    fire_date: f64,
    interval: f64,
    _flags: u32,
    _order: CFIndex,
    callback: Option<runloop::TimerCallback>,
    context: *mut CFRunLoopTimerContext,
) -> CFTypeRef {
    // SAFETY: null, or a live context structure.
    let info = unsafe { context.as_ref() }.map_or(0, |c| c.info as usize);
    // An interval of zero or less is a one-shot, which is what Apple's does.
    let repeat = (interval > 0.0).then(|| Duration::from_secs_f64(interval.min(1e9)));
    leak(runloop::new_timer(
        delay_until(fire_date),
        repeat,
        callback,
        info,
    ))
}

/// `CFRunLoopTimerRef CFRunLoopTimerCreateWithHandler(CFAllocatorRef,
/// CFAbsoluteTime fireDate, CFTimeInterval interval, CFOptionFlags, CFIndex order,
/// void (^)(CFRunLoopTimerRef))`
pub unsafe extern "C" fn CFRunLoopTimerCreateWithHandler(
    _allocator: CFAllocatorRef,
    fire_date: f64,
    interval: f64,
    _flags: u32,
    _order: CFIndex,
    block: CFTypeRef,
) -> CFTypeRef {
    let block = objc::block::copy(block as objc::object::Id) as usize;
    let repeat = (interval > 0.0).then(|| Duration::from_secs_f64(interval.min(1e9)));
    leak(runloop::new_timer_owning(
        delay_until(fire_date),
        repeat,
        (block != 0).then_some(timer_handler as runloop::TimerCallback),
        block,
        runloop::OwnedBlock::new(block),
    ))
}

/// Run the block a `...WithHandler` timer was made with, which is its `info`.
unsafe extern "C" fn timer_handler(timer: CFTypeRef, block: *mut c_void) {
    let block = block as objc::object::Id;
    // SAFETY: a `void (^)(CFRunLoopTimerRef)` the timer owns.
    unsafe {
        if let Some(invoke) = objc::block::invoke(block) {
            let f: unsafe extern "C" fn(objc::object::Id, CFTypeRef) = std::mem::transmute(invoke);
            f(block, timer);
        }
    }
}

pub unsafe extern "C" fn CFRunLoopTimerGetTolerance(timer: CFTypeRef) -> CFTimeInterval {
    unsafe { borrow::<Timer>(timer) }.map_or(0.0, |t| t.tolerance())
}

pub unsafe extern "C" fn CFRunLoopTimerSetTolerance(timer: CFTypeRef, tolerance: CFTimeInterval) {
    if let Some(t) = unsafe { borrow::<Timer>(timer) } {
        t.set_tolerance(tolerance);
    }
}

pub unsafe extern "C" fn CFRunLoopAddTimer(loop_: CFTypeRef, timer: CFTypeRef, mode: CFTypeRef) {
    let (Some(l), Some(t)) = (unsafe { borrow::<RunLoop>(loop_) }, unsafe {
        borrow::<Timer>(timer)
    }) else {
        return;
    };
    l.add_timer(&t, &unsafe { mode_name(mode) });
}

pub unsafe extern "C" fn CFRunLoopRemoveTimer(loop_: CFTypeRef, timer: CFTypeRef, mode: CFTypeRef) {
    let (Some(l), Some(t)) = (unsafe { borrow::<RunLoop>(loop_) }, unsafe {
        borrow::<Timer>(timer)
    }) else {
        return;
    };
    l.remove_timer(&t, &unsafe { mode_name(mode) });
}

/// `void CFRunLoopTimerGetContext(CFRunLoopTimerRef, CFRunLoopTimerContext *)`
///
/// The `info` word as given. The context's retain, release and description
/// callbacks are not kept past creation, so they come back null.
pub unsafe extern "C" fn CFRunLoopTimerGetContext(
    timer: CFTypeRef,
    context: *mut CFRunLoopTimerContext,
) {
    let (Some(t), false) = (unsafe { borrow::<Timer>(timer) }, context.is_null()) else {
        return;
    };
    // SAFETY: the caller's writable context structure.
    unsafe {
        context.write(CFRunLoopTimerContext {
            version: 0,
            info: t.info() as *mut c_void,
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        })
    };
}

/// `CFTimeInterval CFRunLoopTimerGetInterval(CFRunLoopTimerRef)`
pub unsafe extern "C" fn CFRunLoopTimerGetInterval(timer: CFTypeRef) -> f64 {
    unsafe { borrow::<Timer>(timer) }.map_or(0.0, |t| t.interval_seconds())
}

/// `void CFRunLoopTimerSetNextFireDate(CFRunLoopTimerRef, CFAbsoluteTime)`
///
/// How a caller reschedules a timer it already owns, which is what an event
/// dispatcher does every time its next deadline moves - cheaper than invalidating
/// one and creating another, and the reason it is not a courtesy to implement it.
pub unsafe extern "C" fn CFRunLoopTimerSetNextFireDate(timer: CFTypeRef, fire_date: f64) {
    if let Some(t) = unsafe { borrow::<Timer>(timer) } {
        // `delay_until` is a delay from now, which is the form the creator takes;
        // the timer wants the instant it lands on.
        t.set_next(std::time::Instant::now() + delay_until(fire_date));
    }
}

pub unsafe extern "C" fn CFRunLoopTimerInvalidate(timer: CFTypeRef) {
    if let Some(t) = unsafe { borrow::<Timer>(timer) } {
        t.invalidate();
    }
}

/// `CFAbsoluteTime CFRunLoopGetNextTimerFireDate(CFRunLoopRef, CFRunLoopMode)`
///
/// Zero when no valid timer is scheduled in the mode, as Apple's returns.
pub unsafe extern "C" fn CFRunLoopGetNextTimerFireDate(loop_: CFTypeRef, mode: CFTypeRef) -> f64 {
    let Some(l) = (unsafe { borrow::<RunLoop>(loop_) }) else {
        return 0.0;
    };
    let Some(next) = l.next_timer(&unsafe { mode_name(mode) }) else {
        return 0.0;
    };
    let now = std::time::Instant::now();
    match next.checked_duration_since(now) {
        Some(ahead) => absolute_time() + ahead.as_secs_f64(),
        None => absolute_time() - now.duration_since(next).as_secs_f64(),
    }
}

pub unsafe extern "C" fn CFRunLoopTimerIsValid(timer: CFTypeRef) -> Boolean {
    unsafe { borrow::<Timer>(timer) }.is_some_and(|t| t.is_valid()) as Boolean
}

/// `void CFStringReplace(CFMutableStringRef, CFRange, CFStringRef)`, with the
/// range flattened into the two words it is passed in.
///
/// Delete then insert, rather than a splice of its own: the two already agree
/// on what a mutable string's storage is and on the narrow/wide question, and a
/// third copy of that decision is a third place for them to disagree.
pub unsafe extern "C" fn CFStringReplace(
    target: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    replacement: CFTypeRef,
) {
    // SAFETY: a live mutable string, and a live
    // string or null.
    unsafe {
        CFStringDelete(target, range_location, range_length);
        CFStringInsert(target, range_location, replacement);
    }
}

/// `void CFStringReplaceAll(CFMutableStringRef, CFStringRef)`
pub unsafe extern "C" fn CFStringReplaceAll(target: CFTypeRef, replacement: CFTypeRef) {
    let Some(length) = (unsafe { string::as_string(target) }).map(|s| s.length()) else {
        return;
    };
    // SAFETY: as above; the range is the whole string.
    unsafe { CFStringReplace(target, 0, length, replacement) };
}

/// `CFIndex CFStringFindAndReplace(CFMutableStringRef, CFStringRef target,
/// CFStringRef replacement, CFRange rangeToSearch, CFStringCompareFlags)`, with
/// the range flattened.
///
/// Answers how many replacements were made, which is what the caller branches
/// on. Each match is the next [`CFStringFindWithOptions`] finds past the last,
/// or before it when searching backwards.
pub unsafe extern "C" fn CFStringFindAndReplace(
    target: CFTypeRef,
    find: CFTypeRef,
    replacement: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    options: u32,
) -> CFIndex {
    // SAFETY: no locale.
    let comparison = unsafe { comparison(std::ptr::null(), u64::from(options)) };
    // SAFETY: live strings or null.
    let (Some(haystack), Some(needle)) = (unsafe { string::as_string(target) }, unsafe {
        string::as_string(find)
    }) else {
        return 0;
    };
    // SAFETY: as above; null is a valid replacement and means "delete".
    let with = (unsafe { string::as_string(replacement) }).map_or_else(Vec::new, |s| s.utf16());
    let needle = needle.utf16();
    if needle.is_empty() {
        return 0;
    }
    let units = haystack.utf16();
    let (Ok(start), Ok(length)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
    ) else {
        return 0;
    };
    let Some(end) = start.checked_add(length).filter(|end| *end <= units.len()) else {
        return 0;
    };
    // Every match is found in the original text before any is replaced, as
    // Apple collects them for `__CFStringReplaceMultiple`.
    let needle = folded(&needle, comparison);
    let mut matches = Vec::new();
    let mut within = start..end;
    while let Some(found) = search(&units, within.clone(), &needle, comparison) {
        within = match comparison.any(COMPARE_BACKWARDS) {
            true => within.start..found.start,
            false => found.end..within.end,
        };
        matches.push(found);
    }
    if matches.is_empty() {
        return 0;
    }
    matches.sort_unstable_by_key(|found| found.start);
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut at = 0;
    for found in &matches {
        out.extend_from_slice(&units[at..found.start]);
        out.extend_from_slice(&with);
        at = found.end;
    }
    out.extend_from_slice(&units[at..]);
    // SAFETY: the caller's target is a mutable string.
    unsafe { string::set_utf16(target, &out) };
    matches.len() as CFIndex
}

/// `CFIndex CFStringGetMaximumSizeOfFileSystemRepresentation(CFStringRef)`
///
/// A bound rather than a measurement, which is what the name says and what a
/// caller sizing a buffer needs: every UTF-16 unit is at most three UTF-8
/// bytes, plus the terminator.
pub unsafe extern "C" fn CFStringGetMaximumSizeOfFileSystemRepresentation(
    string: CFTypeRef,
) -> CFIndex {
    let Some(value) = (unsafe { string::as_string(string) }) else {
        return 0;
    };
    value.length().saturating_mul(3).saturating_add(1)
}

/// `Boolean CFStringGetFileSystemRepresentation(CFStringRef, char *buffer,
/// CFIndex maxBufLen)`
///
/// False when the path does not fit, with nothing written: a truncated path
/// names a different file, and the caller checks the answer.
///
/// # Safety
///
/// `buffer` is null or writable for `max` bytes.
pub unsafe extern "C" fn CFStringGetFileSystemRepresentation(
    string: CFTypeRef,
    buffer: *mut c_char,
    max: CFIndex,
) -> Boolean {
    let Some(value) = (unsafe { string::as_string(string) }) else {
        return 0;
    };
    let Ok(max) = usize::try_from(max) else {
        return 0;
    };
    if buffer.is_null() {
        return 0;
    }
    let bytes = value.utf8();
    if bytes.len() + 1 > max {
        return 0;
    }
    // SAFETY: the caller states `buffer` holds `max` bytes, and the length was
    // just checked against it.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.cast::<u8>(), bytes.len());
        *buffer.add(bytes.len()) = 0;
    }
    1
}

/// `CFStringRef CFStringCreateWithBytesNoCopy(CFAllocatorRef, const UInt8 *,
/// CFIndex, CFStringEncoding, Boolean, CFAllocatorRef)`: copied, and the buffer
/// given back, as [`CFStringCreateWithCStringNoCopy`] does.
pub unsafe extern "C" fn CFStringCreateWithBytesNoCopy(
    allocator: CFAllocatorRef,
    bytes: *const u8,
    length: CFIndex,
    encoding: u32,
    external: Boolean,
    contents_deallocator: CFAllocatorRef,
) -> CFTypeRef {
    // SAFETY: the validity requirement is identical to `CFStringCreateWithBytes`'.
    let string = unsafe { CFStringCreateWithBytes(allocator, bytes, length, encoding, external) };
    if !string.is_null() {
        // SAFETY: the caller handed the buffer over with the string.
        unsafe { give_back(contents_deallocator, bytes.cast_mut().cast()) };
    }
    string
}

/// `CFArrayRef CFArrayCreateCopy(CFAllocatorRef, CFArrayRef)`
///
/// Immutable, and the values are retained under the original's own callbacks -
/// a copy that used the type callbacks would retain values the original had
/// promised not to.
pub unsafe extern "C" fn CFArrayCreateCopy(
    _allocator: CFAllocatorRef,
    array: CFTypeRef,
) -> CFTypeRef {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return std::ptr::null();
    };
    collections::new_array(&a.values.clone(), a.policy, false)
}

/// `CFMutableArrayRef CFArrayCreateMutableCopy(CFAllocatorRef, CFIndex, CFArrayRef)`
///
/// As [`CFArrayCreateCopy`]; the capacity is a hint, as in
/// [`CFArrayCreateMutable`].
pub unsafe extern "C" fn CFArrayCreateMutableCopy(
    _allocator: CFAllocatorRef,
    _capacity: CFIndex,
    array: CFTypeRef,
) -> CFTypeRef {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return std::ptr::null();
    };
    collections::new_array(&a.values.clone(), a.policy, true)
}

/// `void CFArraySetValueAtIndex(CFMutableArrayRef, CFIndex, const void *)`: at
/// the count, an append.
pub unsafe extern "C" fn CFArraySetValueAtIndex(
    array: CFTypeRef,
    index: CFIndex,
    value: CFTypeRef,
) {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return;
    };
    let Ok(at) = usize::try_from(index) else {
        return;
    };
    if !a.mutable || at > a.values.len() {
        return;
    }
    let value = a.policy.retain(value);
    if at == a.values.len() {
        a.values.push(value);
    } else {
        let old = std::mem::replace(&mut a.values[at], value);
        a.policy.release(old);
    }
}

pub unsafe extern "C" fn CFArrayInsertValueAtIndex(
    array: CFTypeRef,
    index: CFIndex,
    value: CFTypeRef,
) {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return;
    };
    // The one place `collections::at` does not apply: inserting at the count is
    // an append and is legal, where reading at the count is not.
    let Ok(at) = usize::try_from(index).map(|at| at.min(a.values.len())) else {
        return;
    };
    if !a.mutable {
        return;
    }
    let value = a.policy.retain(value);
    a.values.insert(at, value);
}

pub unsafe extern "C" fn CFArrayRemoveValueAtIndex(array: CFTypeRef, index: CFIndex) {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return;
    };
    if !a.mutable {
        return;
    }
    let Some(at) = collections::at(index, a.values.len()) else {
        return;
    };
    let value = a.values.remove(at);
    a.policy.release(value);
}

pub unsafe extern "C" fn CFArrayRemoveAllValues(array: CFTypeRef) {
    let Some(a) = (unsafe { collections::array(array) }) else {
        return;
    };
    if !a.mutable {
        return;
    }
    for value in a.values.drain(..) {
        a.policy.release(value);
    }
}

/// `CFDictionaryRef CFDictionaryCreateCopy(CFAllocatorRef, CFDictionaryRef)`
pub unsafe extern "C" fn CFDictionaryCreateCopy(
    _allocator: CFAllocatorRef,
    dictionary: CFTypeRef,
) -> CFTypeRef {
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return std::ptr::null();
    };
    // A snapshot: the callbacks can run guest code that changes the source.
    let entries = d.entries().to_vec();
    collections::new_dictionary(&entries, d.keys, d.values, false)
}

/// `CFMutableDictionaryRef CFDictionaryCreateMutableCopy(CFAllocatorRef,
/// CFIndex capacity, CFDictionaryRef)`, whose capacity is a hint the same way
/// [`CFDictionaryCreateMutable`]'s is.
pub unsafe extern "C" fn CFDictionaryCreateMutableCopy(
    _allocator: CFAllocatorRef,
    _capacity: CFIndex,
    dictionary: CFTypeRef,
) -> CFTypeRef {
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return std::ptr::null();
    };
    // A snapshot: the callbacks can run guest code that changes the source.
    let entries = d.entries().to_vec();
    collections::new_dictionary(&entries, d.keys, d.values, true)
}

/// `CFIndex CFDictionaryGetCountOfKey(CFDictionaryRef, const void *key)`
///
/// One or zero: a dictionary holds a key once.
pub unsafe extern "C" fn CFDictionaryGetCountOfKey(
    dictionary: CFTypeRef,
    key: CFTypeRef,
) -> CFIndex {
    let Some(d) = (unsafe { collections::dictionary(dictionary) }) else {
        return 0;
    };
    CFIndex::from(d.get(key).is_some())
}

/// `UInt8 *CFDataGetMutableBytePtr(CFMutableDataRef)`
///
/// The writable counterpart of [`CFDataGetBytePtr`], and empty data answers
/// null rather than [`CFDataGetBytePtr`]'s readable byte: a caller that means
/// to write through this has asked for length first, and a shared static byte
/// is the one address that must not be handed out to be written.
pub unsafe extern "C" fn CFDataGetMutableBytePtr(data: CFTypeRef) -> *mut u8 {
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return std::ptr::null_mut();
    };
    match bytes.is_empty() {
        true => std::ptr::null_mut(),
        false => bytes.as_mut_ptr(),
    }
}

/// `void CFDataSetLength(CFMutableDataRef, CFIndex)`
///
/// Growth is zero-filled, which is what CoreFoundation promises and what a
/// caller that writes only part of the new tail depends on.
pub unsafe extern "C" fn CFDataSetLength(data: CFTypeRef, length: CFIndex) {
    let Ok(length) = usize::try_from(length) else {
        return;
    };
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return;
    };
    bytes.resize(length, 0);
}

/// `void CFDataIncreaseLength(CFMutableDataRef, CFIndex)`
pub unsafe extern "C" fn CFDataIncreaseLength(data: CFTypeRef, extra: CFIndex) {
    let Ok(extra) = usize::try_from(extra) else {
        return;
    };
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return;
    };
    let length = bytes.len() + extra;
    bytes.resize(length, 0);
}

/// `void CFDataAppendBytes(CFMutableDataRef, const UInt8 *, CFIndex)`
///
/// # Safety
///
/// `added` is readable for `length` bytes.
pub unsafe extern "C" fn CFDataAppendBytes(data: CFTypeRef, added: *const u8, length: CFIndex) {
    let Ok(length) = usize::try_from(length) else {
        return;
    };
    if added.is_null() && length > 0 {
        return;
    }
    // SAFETY: the caller states `added` covers `length` bytes.
    let slice = match length {
        0 => &[][..],
        _ => unsafe { std::slice::from_raw_parts(added, length) },
    };
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return;
    };
    bytes.extend_from_slice(slice);
}

/// `void CFDataDeleteBytes(CFMutableDataRef, CFRange)`, with the range
/// flattened.
pub unsafe extern "C" fn CFDataDeleteBytes(
    data: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
) {
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return;
    };
    let (Ok(start), Ok(length)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
    ) else {
        return;
    };
    let Some(end) = start.checked_add(length).filter(|end| *end <= bytes.len()) else {
        return;
    };
    bytes.drain(start..end);
}

/// `void CFDataReplaceBytes(CFMutableDataRef, CFRange, const UInt8 *, CFIndex)`,
/// with the range flattened.
///
/// # Safety
///
/// `added` is null or readable for `added_length` bytes.
pub unsafe extern "C" fn CFDataReplaceBytes(
    data: CFTypeRef,
    range_location: CFIndex,
    range_length: CFIndex,
    added: *const u8,
    added_length: CFIndex,
) {
    let (Ok(start), Ok(length), Ok(added_length)) = (
        usize::try_from(range_location),
        usize::try_from(range_length),
        usize::try_from(added_length),
    ) else {
        return;
    };
    if added.is_null() && added_length > 0 {
        return;
    }
    // SAFETY: the caller states `added` covers `added_length` bytes. Copied
    // before the data is touched, because the two are allowed to be the same
    // buffer.
    let addition = match added_length {
        0 => Vec::new(),
        _ => unsafe { std::slice::from_raw_parts(added, added_length) }.to_vec(),
    };
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return;
    };
    let Some(end) = start.checked_add(length).filter(|end| *end <= bytes.len()) else {
        return;
    };
    bytes.splice(start..end, addition);
}

/// `CFUUIDBytes`, which Apple declares as sixteen named `UInt8` fields. One
/// array of the same size and alignment, so that the two 64-bit ABIs classify
/// it the same way: two integer eightbytes, returned in two registers.
#[repr(C)]
pub struct CFUUIDBytes(pub crate::uuid::Bytes);

/// `CFUUIDBytes CFUUIDGetUUIDBytes(CFUUIDRef)`
pub unsafe extern "C" fn CFUUIDGetUUIDBytes(uuid: CFTypeRef) -> CFUUIDBytes {
    // SAFETY: a UUID this runtime made, or null.
    CFUUIDBytes(unsafe { crate::uuid::bytes_of(uuid) }.unwrap_or([0; 16]))
}

/// `CFTypeID CFNullGetTypeID(void)`: `NSNull`'s, which Foundation registers
/// as a CoreFoundation type.
pub unsafe extern "C" fn CFNullGetTypeID() -> CFTypeID {
    objc::class::lookup(c"NSNull").map_or(0, crate::base::type_id_of)
}

/// `CFTypeID CFBagGetTypeID(void)`. No bag is ever made here, so the answer
/// only has to be an ID no object reports: not zero, and not a class address.
pub unsafe extern "C" fn CFBagGetTypeID() -> CFTypeID {
    1
}

/// `CFStringRef CFCopyTypeIDDescription(CFTypeID)`: the type's name, spelled
/// as Apple's (`CFString`, not `__NSCFString`).
pub unsafe extern "C" fn CFCopyTypeIDDescription(id: CFTypeID) -> CFTypeRef {
    let Some(name) = crate::base::type_name(id) else {
        return std::ptr::null();
    };
    let name = match name.strip_prefix("__NSCF") {
        Some(rest) => format!("CF{rest}"),
        None => name.to_string(),
    };
    string::from_bytes(name.as_bytes(), false)
}

/// `CFUUIDRef CFUUIDCreateFromUUIDBytes(CFAllocatorRef, CFUUIDBytes)`
pub unsafe extern "C" fn CFUUIDCreateFromUUIDBytes(
    _allocator: CFAllocatorRef,
    bytes: CFUUIDBytes,
) -> CFTypeRef {
    crate::uuid::new(bytes.0)
}

#[cfg(test)]
mod path_style_tests {
    use super::*;

    /// The two directions are exact inverses, which is what a caller that
    /// converts a path and converts it back depends on - and the colon and the
    /// slash swap places, which is the part that is easy to get wrong in only
    /// one of them.
    #[test]
    fn an_hfs_path_round_trips() {
        for path in [
            "/",
            "/Users/user",
            "/Applications/Life Is Strange.app/Contents/MacOS",
            "/a directory: with a colon/file",
        ] {
            let hfs = hfs_from_posix(path);
            assert!(hfs.starts_with('/'), "{hfs} does not name the root volume");
            assert_eq!(posix_from_hfs(&hfs), path, "via {hfs}");
        }
    }

    /// The notation itself, spelled out, so that a change to either direction
    /// has to be a deliberate one.
    #[test]
    fn the_root_volume_leads_and_colons_separate() {
        assert_eq!(hfs_from_posix("/Users/user"), "/:Users:user");
        assert_eq!(posix_from_hfs("/:Users:user"), "/Users/user");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_value_reads_the_longest_numeric_prefix() {
        assert_eq!(scan_double("2.5e"), Some(2.5));
        assert_eq!(scan_double("1-2"), Some(1.0));
        assert_eq!(scan_double("2.5e+3x"), Some(2500.0));
        assert_eq!(scan_double("-.5E-1"), Some(-0.05));
        assert_eq!(scan_double("7."), Some(7.0));
        assert_eq!(scan_double("1.2.3"), Some(1.2));
        assert_eq!(scan_double("0x10"), Some(0.0));
    }

    #[test]
    fn double_value_skips_leading_whitespace() {
        assert_eq!(scan_double(" \t\n42"), Some(42.0));
    }

    #[test]
    fn double_value_rejects_text_without_digits() {
        assert_eq!(scan_double(""), None);
        assert_eq!(scan_double("."), None);
        assert_eq!(scan_double("-e5"), None);
        assert_eq!(scan_double("abc"), None);
    }

    #[test]
    fn double_value_reads_nan_and_inf_case_insensitively() {
        assert!(scan_double("NaN").is_some_and(f64::is_nan));
        assert_eq!(scan_double("Infinity"), Some(f64::INFINITY));
        assert_eq!(scan_double("-inf"), None);
    }

    fn text(value: &core::ffi::CStr) -> CFTypeRef {
        // SAFETY: a NUL-terminated literal.
        unsafe {
            CFStringCreateWithCString(core::ptr::null(), value.as_ptr(), string::encoding::UTF8)
        }
    }

    fn texts(array: CFTypeRef) -> Vec<String> {
        // SAFETY: an array of strings this test made.
        unsafe {
            (0..CFArrayGetCount(array))
                .map(|i| {
                    let item = string::as_string(CFArrayGetValueAtIndex(array, i)).unwrap();
                    String::from_utf8(item.utf8()).unwrap()
                })
                .collect()
        }
    }

    #[test]
    fn strings_compare_as_their_options_say() {
        use std::cmp::Ordering::{self, Equal, Greater, Less};
        const CASELESS: u64 = COMPARE_CASE_INSENSITIVE | COMPARE_NONLITERAL;
        const NUMERIC: u64 = COMPARE_NUMERICALLY | COMPARE_NONLITERAL;
        const FORCED: u64 = COMPARE_FORCED_ORDERING;
        let cases: &[(&str, &str, u64, Ordering)] = &[
            ("6.9", "6.10", 0, Greater),
            ("6.9", "6.10", NUMERIC, Less),
            ("10.13.0", "10.13", NUMERIC, Greater),
            ("a01", "a1", NUMERIC, Equal),
            ("a01", "a1", NUMERIC | FORCED, Greater),
            ("1 2", "1 02", NUMERIC | FORCED, Less),
            (
                "99999999999999999999999",
                "100000000000000000000000",
                NUMERIC,
                Less,
            ),
            ("foo2", "Foo10", NUMERIC, Greater),
            ("foo2", "Foo10", NUMERIC | CASELESS, Less),
            ("\u{e9}", "e\u{301}", 0, Greater),
            ("\u{e9}", "e\u{301}", COMPARE_NONLITERAL, Equal),
            ("\u{e9}", "f", COMPARE_NONLITERAL, Less),
            ("\u{e9}", "e", COMPARE_DIACRITIC_INSENSITIVE, Equal),
            ("Stra\u{df}e", "STRASSE", CASELESS, Equal),
            ("\u{df}", "SS", CASELESS | FORCED, Greater),
            ("\u{ff21}", "A", COMPARE_WIDTH_INSENSITIVE, Equal),
            ("\u{1f600}", "\u{fffd}", 0, Less),
            ("\u{1f600}", "\u{fffd}", COMPARE_NONLITERAL, Greater),
            ("", "a", NUMERIC, Less),
        ];
        for &(a, b, options, expected) in cases {
            let units = |text: &str| text.encode_utf16().collect::<Vec<_>>();
            let found = compare_units(&units(a), &units(b), options);
            assert_eq!(found, expected, "{a:?} {b:?} {options:#x}");
            let swapped = compare_units(&units(b), &units(a), options);
            assert_eq!(swapped, expected.reverse(), "{b:?} {a:?} {options:#x}");
        }
    }

    #[test]
    fn a_mutable_array_copy_finds_and_replaces_equal_values() {
        crate::bootstrap();
        let text = |t: &str| crate::string::from_bytes(t.as_bytes(), false);
        let values = [text("a"), text("b"), text("a")];
        // SAFETY: live arrays and strings throughout.
        unsafe {
            let original = collections::new_array(&values, Policy::from_type_callbacks(), false);
            let copy = CFArrayCreateMutableCopy(std::ptr::null(), 0, original);
            assert_eq!(CFArrayGetFirstIndexOfValue(copy, 0, 3, text("a")), 0);
            assert_eq!(CFArrayGetFirstIndexOfValue(copy, 1, 2, text("a")), 2);
            assert_eq!(CFArrayGetFirstIndexOfValue(copy, 0, 3, text("z")), -1);
            CFArraySetValueAtIndex(copy, 0, text("q"));
            CFArraySetValueAtIndex(copy, 3, text("n"));
            CFArraySetValueAtIndex(copy, 9, text("past the end"));
            assert_eq!(CFArrayGetCount(copy), 4);
            assert_eq!(CFArrayGetFirstIndexOfValue(copy, 0, 4, text("q")), 0);
            assert_eq!(CFArrayGetFirstIndexOfValue(copy, 0, 4, text("n")), 3);
            assert_eq!(CFArrayGetFirstIndexOfValue(original, 0, 3, text("q")), -1);
        }
    }

    #[test]
    fn separating_splits_at_every_separator_and_keeps_empty_pieces() {
        crate::bootstrap();
        // SAFETY: live strings.
        unsafe {
            let split = CFStringCreateArrayBySeparatingStrings(
                core::ptr::null(),
                text(c"a, b, , c"),
                text(c", "),
            );
            assert_eq!(texts(split), ["a", "b", "", "c"]);
            let whole =
                CFStringCreateArrayBySeparatingStrings(core::ptr::null(), text(c"abc"), text(c"/"));
            assert_eq!(texts(whole), ["abc"]);
        }
    }

    #[test]
    fn find_answers_not_found_with_a_zero_length() {
        crate::bootstrap();
        // SAFETY: live strings.
        unsafe {
            let found = CFStringFind(text(c"hello world"), text(c"WORLD"), 1);
            assert_eq!((found.location, found.length), (6, 5));
            let missing = CFStringFind(text(c"hello"), text(c"z"), 0);
            assert_eq!((missing.location, missing.length), (NOT_FOUND, 0));
        }
    }

    /// Where `needle` is found in `haystack`, folded as `options` and a Turkic
    /// locale or not ask.
    fn find_folded(
        haystack: &str,
        needle: &str,
        options: u64,
        turkic: bool,
    ) -> Option<(usize, usize)> {
        let comparison = Comparison { options, turkic };
        let units = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        let (haystack, needle) = (units(haystack), folded(&units(needle), comparison));
        let found = search(&haystack, 0..haystack.len(), &needle, comparison)?;
        Some((found.start, found.len()))
    }

    #[test]
    fn find_folds_case_width_and_composition_as_asked() {
        const CASE: u64 = COMPARE_CASE_INSENSITIVE;
        const BACKWARDS_ANCHORED: u64 = COMPARE_BACKWARDS | COMPARE_ANCHORED;
        let cases = [
            // Turkic folding pairs `I` with dotless i (U+0131), and dotted I
            // (U+0130) or `I` and a dot above with `i`.
            ("I", "ı", CASE, true, Some((0, 1))),
            ("I", "i", CASE, true, None),
            ("İ", "i", CASE, true, Some((0, 1))),
            ("I\u{307}x", "i", CASE, true, Some((0, 2))),
            // Elsewhere `I` is `i`, and dotted I (U+0130) folds to `i` and a dot above.
            ("I", "i", CASE, false, Some((0, 1))),
            ("I", "ı", CASE, false, None),
            ("İ", "i", CASE, false, None),
            ("İ", "i\u{307}", CASE, false, Some((0, 1))),
            // Cherokee capitals and small letters fold to match each other.
            ("\u{13A0}", "\u{AB70}", CASE, false, Some((0, 1))),
            // An expanding fold matches whole, measured in the original's units.
            ("straße", "SS", CASE, false, Some((4, 1))),
            ("STRASSE", "ß", CASE, false, Some((4, 2))),
            ("ß", "s", CASE, false, None),
            ("ßa", "ssa", CASE | COMPARE_ANCHORED, false, Some((0, 2))),
            // Backwards and anchored, a match ends at the range's end.
            ("abab", "AB", CASE | BACKWARDS_ANCHORED, false, Some((2, 2))),
            ("abba", "AB", CASE | BACKWARDS_ANCHORED, false, None),
            ("abab", "ab", COMPARE_BACKWARDS, false, Some((2, 2))),
            // Non-literal: composed and decomposed match, marks in canonical
            // order, and never part of a cluster.
            ("café", "e\u{301}", COMPARE_NONLITERAL, false, Some((3, 1))),
            ("cafe\u{301}", "é", COMPARE_NONLITERAL, false, Some((3, 2))),
            ("cafe\u{301}", "e", COMPARE_NONLITERAL, false, None),
            ("cafe\u{301}", "é", 0, false, None),
            // A match starts at any unit, a mark or half a CR LF included, but
            // not inside what a virama joins.
            (
                "e\u{301}",
                "\u{301}",
                COMPARE_NONLITERAL,
                false,
                Some((1, 1)),
            ),
            ("a\r\nb", "\n", COMPARE_NONLITERAL, false, Some((2, 1))),
            (
                "\u{915}\u{94D}\u{937}",
                "\u{915}\u{94D}",
                COMPARE_NONLITERAL,
                false,
                None,
            ),
            // Non-literal, a base is decomposed before its first character
            // folds, and its marks do not fold.
            ("ᾳ", "αι", CASE, false, Some((0, 1))),
            ("ᾳ", "αι", CASE | COMPARE_NONLITERAL, false, None),
            (
                "Ì",
                "ı\u{300}",
                CASE | COMPARE_NONLITERAL,
                true,
                Some((0, 1)),
            ),
            (
                "a\u{301}\u{323}",
                "a\u{323}\u{301}",
                COMPARE_NONLITERAL,
                false,
                Some((0, 3)),
            ),
            // Width-insensitive: fullwidth forms are their ASCII.
            (
                "ＡＢＣ",
                "abc",
                COMPARE_WIDTH_INSENSITIVE | CASE,
                false,
                Some((0, 3)),
            ),
            (
                "ＡＢＣ",
                "ABC",
                COMPARE_WIDTH_INSENSITIVE,
                false,
                Some((0, 3)),
            ),
            ("ＡＢＣ", "abc", COMPARE_WIDTH_INSENSITIVE, false, None),
        ];
        for (haystack, needle, options, turkic, expected) in cases {
            let found = find_folded(haystack, needle, options, turkic);
            assert_eq!(
                found, expected,
                "{haystack:?} {needle:?} {options:#x} {turkic}"
            );
        }
        // A literal search compares units, so a lone surrogate matches
        // inside a surrogate pair.
        let literal = Comparison {
            options: 0,
            turkic: false,
        };
        let needle = folded(&[0xD83D], literal);
        let found = search(&[0xD83D, 0xDE00], 0..2, &needle, literal);
        assert_eq!(found, Some(0..1));
    }

    /// Find through the public entry point that supplies no locale.
    fn found(haystack: &str, needle: &str, options: u64) -> Option<(CFIndex, CFIndex)> {
        crate::bootstrap();
        let new = |s: &str| string::from_utf16(&s.encode_utf16().collect::<Vec<_>>());
        let length = haystack.encode_utf16().count() as CFIndex;
        let mut range = CFRange {
            location: NOT_FOUND,
            length: 0,
        };
        // SAFETY: live strings and storage for one range.
        let matched = unsafe {
            let (haystack, needle) = (new(haystack), new(needle));
            let matched = CFStringFindWithOptions(haystack, needle, 0, length, options, &mut range);
            CFRelease(needle);
            CFRelease(haystack);
            matched
        };
        (matched != 0).then_some((range.location, range.length))
    }

    #[test]
    fn find_without_a_locale_folds_case_width_and_composition() {
        assert_eq!(found("Iİ", "ı", COMPARE_CASE_INSENSITIVE), None);
        assert_eq!(found("Iİ", "i", COMPARE_CASE_INSENSITIVE), Some((0, 1)));
        let options = COMPARE_WIDTH_INSENSITIVE | COMPARE_LOCALIZED | COMPARE_NONLITERAL;
        let haystack = "Hello Wo\u{308}rld";
        assert_eq!(found(haystack, "Wöｒld", options), Some((6, 6)));
        assert_eq!(found(haystack, "WÖＲLD", options), None);
        let folding = options | COMPARE_CASE_INSENSITIVE;
        assert_eq!(found(haystack, "WÖＲLD", folding), Some((6, 6)));
    }

    #[test]
    fn diacritic_insensitive_search_preserves_the_original_range() {
        let options = COMPARE_DIACRITIC_INSENSITIVE;
        assert_eq!(found("test", "t", options), Some((0, 1)));
        assert_eq!(found("café", "cafe", options), Some((0, 4)));
        assert_eq!(found("cafe\u{301}", "cafe", options), Some((0, 5)));
        assert_eq!(found("CAFÉ", "cafe", options), None);
        assert_eq!(
            found("CAFÉ", "cafe", options | COMPARE_CASE_INSENSITIVE),
            Some((0, 4))
        );
        assert_eq!(found("が", "か", options), None);
    }

    #[test]
    fn nonliteral_search_and_replace_keep_emoji_modifiers_attached() {
        assert_eq!(found("👍🏽", "👍", COMPARE_NONLITERAL), None);
        assert_eq!(found("👍🏽", "👍🏽", COMPARE_NONLITERAL), Some((0, 4)));
        // SAFETY: the constructor and the mutable copy supply live strings.
        unsafe {
            let original = string::from_utf16(&[0xD83D, 0xDC4D, 0xD83C, 0xDFFD]);
            let target = CFStringCreateMutableCopy(std::ptr::null(), 0, original);
            let thumb = string::from_utf16(&[0xD83D, 0xDC4D]);
            let replaced =
                CFStringFindAndReplace(target, thumb, text(c"-"), 0, 4, COMPARE_NONLITERAL as u32);
            assert_eq!(replaced, 0);
            assert_eq!(string::as_string(target).unwrap().utf8(), "👍🏽".as_bytes());
            CFRelease(thumb);
            CFRelease(target);
            CFRelease(original);
        }
    }

    #[test]
    fn case_insensitive_nonliteral_search_matches_an_explicit_iota_subscript() {
        let options = COMPARE_CASE_INSENSITIVE | COMPARE_NONLITERAL;
        assert_eq!(found("α\u{345}", "αι", options), Some((0, 2)));
        assert_eq!(found("αι", "α\u{345}", options), Some((0, 2)));
        assert_eq!(found("α\u{345}", "ᾳ", options), Some((0, 2)));
        assert_eq!(found("ᾳ", "αι", options), None);
        assert_eq!(found("α\u{345}", "ΑΙ", options), None);
    }

    #[test]
    fn replace_takes_every_match_the_search_finds_in_its_direction() {
        let cases: [(&core::ffi::CStr, &core::ffi::CStr, u64, CFIndex, &[u8]); 6] = [
            // An expanding fold is replaced whole.
            (
                c"stra\xc3\x9fe",
                c"SS",
                COMPARE_CASE_INSENSITIVE,
                1,
                b"stra-e",
            ),
            (
                c"CAF\xc3\x89 caf\xc3\xa9",
                c"caf\xc3\xa9",
                COMPARE_CASE_INSENSITIVE,
                2,
                b"- -",
            ),
            // From the end, "aaa" is matched as "a" + "aa".
            (c"aaa", c"aa", COMPARE_BACKWARDS, 1, b"a-"),
            (c"aaa", c"aa", 0, 1, b"-a"),
            // Anchored, only the run at the anchor.
            (c"aaba", c"a", COMPARE_ANCHORED, 2, b"--ba"),
            (
                c"abaa",
                c"a",
                COMPARE_ANCHORED | COMPARE_BACKWARDS,
                2,
                b"ab--",
            ),
        ];
        crate::bootstrap();
        for (original, find, options, count, expected) in cases {
            // SAFETY: live strings; the target is a mutable copy.
            unsafe {
                let target = CFStringCreateMutableCopy(core::ptr::null(), 0, text(original));
                let length = CFStringGetLength(target);
                let replaced = CFStringFindAndReplace(
                    target,
                    text(find),
                    text(c"-"),
                    0,
                    length,
                    options as u32,
                );
                let result = string::as_string(target).unwrap().utf8();
                assert_eq!((replaced, &result[..]), (count, expected), "{original:?}");
            }
        }
    }

    #[test]
    fn composed_characters_span_marks_pairs_conjuncts_and_emoji_sequences() {
        crate::bootstrap();
        let england = "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}";
        let cases = [
            ("ae\u{301}b", 2, (1, 2)),
            ("aéa👩\u{200D}💻e\u{301}b", 7, (3, 5)),
            // A surrogate pair, from either half.
            ("a\u{1F600}", 2, (1, 2)),
            // Two flags are two characters, not one run of four indicators.
            ("\u{1F1FA}\u{1F1F8}\u{1F1EB}\u{1F1F7}", 4, (4, 4)),
            ("\u{1F468}\u{200D}\u{1F469}x", 3, (0, 5)),
            ("\u{2764}\u{FE0F}\u{2764}\u{FE0F}", 2, (2, 2)),
            ("\u{1F44D}\u{1F3FD}", 2, (0, 4)),
            (england, 6, (0, 14)),
            // Ka, virama, ssa, with or without a ZWJ; ka and a spacing vowel sign.
            ("\u{915}\u{94D}\u{937}", 0, (0, 3)),
            ("\u{915}\u{94D}\u{937}", 2, (0, 3)),
            ("\u{915}\u{94D}\u{200D}\u{937}", 3, (0, 4)),
            ("\u{915}\u{93E}", 1, (0, 2)),
            // A jamo syllable, and an LV syllable with a trailing jongseong.
            ("\u{1100}\u{1161}\u{11A8}a", 2, (0, 3)),
            ("\u{AC00}\u{11A8}", 0, (0, 2)),
            ("ab", 2, (NOT_FOUND, 0)),
            // A negative index is not rejected.
            ("ab", -1, (-1, 1)),
        ];
        let composed_at = |units: &[u16], index| {
            // SAFETY: a string this test made.
            let range = unsafe {
                CFStringGetRangeOfComposedCharactersAtIndex(string::from_utf16(units), index)
            };
            (range.location, range.length)
        };
        for (value, index, expected) in cases {
            let units: Vec<u16> = value.encode_utf16().collect();
            assert_eq!(composed_at(&units, index), expected, "{value:?} at {index}");
        }
        // A mark attaches even to a lone surrogate.
        assert_eq!(composed_at(&[0xD800, 0x301], 1), (0, 2));
    }

    #[test]
    fn replace_value_changes_only_a_present_key() {
        crate::bootstrap();
        // SAFETY: a mutable dictionary and strings this test made.
        unsafe {
            let dictionary = collections::new_dictionary(
                &[],
                Policy::from_key_callbacks(),
                Policy::from_type_callbacks(),
                true,
            );
            let (key, absent, value) = (text(c"key"), text(c"absent"), text(c"value"));
            CFDictionarySetValue(dictionary, key, absent);
            CFDictionaryReplaceValue(dictionary, key, value);
            CFDictionaryReplaceValue(dictionary, absent, value);
            assert_eq!(CFDictionaryGetValue(dictionary, key), value);
            assert!(CFDictionaryGetValue(dictionary, absent).is_null());
        }
    }

    #[test]
    fn get_values_copies_a_range_and_ignores_one_past_the_end() {
        crate::bootstrap();
        let items = [1usize, 2, 3].map(|n| n as CFTypeRef);
        let array = collections::new_array(&items, Policy::NONE, false);
        let mut out = [core::ptr::null(); 2];
        // SAFETY: room for two values.
        unsafe {
            CFArrayGetValues(array, 1, 2, out.as_mut_ptr());
            assert_eq!(out, [items[1], items[2]]);
            out = [core::ptr::null(); 2];
            CFArrayGetValues(array, 2, 2, out.as_mut_ptr());
        }
        assert_eq!(out, [core::ptr::null(); 2]);
    }

    #[test]
    fn get_double_value_returns_zero_without_a_number() {
        // SAFETY: plain calls on live strings built from NUL-terminated literals.
        unsafe {
            let string = |text: &core::ffi::CStr| {
                CFStringCreateWithCString(core::ptr::null(), text.as_ptr(), string::encoding::UTF8)
            };
            assert_eq!(CFStringGetDoubleValue(string(c"2.5e")), 2.5);
            assert_eq!(CFStringGetDoubleValue(string(c"value")), 0.0);
        }
    }

    #[test]
    fn a_windows_code_page_or_charset_name_names_its_encoding() {
        // SAFETY: plain calls; the strings are live NUL-terminated literals.
        unsafe {
            assert_eq!(
                CFStringConvertWindowsCodepageToEncoding(1252),
                string::encoding::WINDOWS_LATIN1
            );
            assert_eq!(
                CFStringConvertWindowsCodepageToEncoding(65001),
                string::encoding::UTF8
            );
            assert_eq!(
                CFStringConvertWindowsCodepageToEncoding(1),
                INVALID_ENCODING
            );
            let name = |text: &core::ffi::CStr| {
                CFStringCreateWithCString(core::ptr::null(), text.as_ptr(), string::encoding::UTF8)
            };
            assert_eq!(
                CFStringConvertIANACharSetNameToEncoding(name(c"Windows-1252")),
                string::encoding::WINDOWS_LATIN1
            );
            assert_eq!(
                CFStringConvertIANACharSetNameToEncoding(name(c"UTF-8")),
                string::encoding::UTF8
            );
            assert_eq!(
                CFStringConvertIANACharSetNameToEncoding(name(c"no-such-charset")),
                INVALID_ENCODING
            );
        }
    }

    #[test]
    fn an_opaque_cf_handle_uses_its_registered_type_without_an_isa() {
        static HANDLE: u8 = 0;
        let handle = std::ptr::addr_of!(HANDLE).cast::<c_void>();
        crate::base::note_typed_opaque(handle, 0x1234);
        // SAFETY: a registered opaque CF handle.
        unsafe {
            assert_eq!(CFGetTypeID(handle), 0x1234);
            assert_eq!(CFGetRetainCount(handle), 1);
            assert_eq!(CFHash(handle), handle as usize);
            assert_eq!(CFEqual(handle, handle), 1);
            assert_eq!(CFRetain(handle), handle);
            CFRelease(handle);
        }
    }

    /// An empty `CFData` must still answer a byte pointer that can be read.
    /// Rust's own answer is the alignment, which is not null and faults.
    #[test]
    fn an_empty_data_answers_a_readable_pointer() {
        let data = collections::new_data(Vec::new());
        // SAFETY: a `CFData` this test made.
        let (bytes, length) = unsafe { (CFDataGetBytePtr(data), CFDataGetLength(data)) };
        assert_eq!(length, 0);
        assert!(!bytes.is_null());
        assert!(bytes as usize > 0xffff, "{bytes:p} is not a mapped address");
        // SAFETY: the pointer this call just promised is readable.
        assert_eq!(unsafe { bytes.read() }, 0);
    }

    #[test]
    fn no_copy_data_keeps_an_owned_snapshot() {
        let mut source = [1u8, 2, 3];
        // SAFETY: `source` covers the stated length.
        let data = unsafe {
            CFDataCreateWithBytesNoCopy(
                std::ptr::null(),
                source.as_ptr(),
                source.len() as CFIndex,
                standard_allocator(StandardAllocator::Null),
            )
        };
        // The write is the point: the data must not observe it.
        #[allow(unused_assignments)]
        {
            source[0] = 9;
        }

        // SAFETY: `data` was created above and remains retained.
        let bytes = unsafe {
            std::slice::from_raw_parts(CFDataGetBytePtr(data), CFDataGetLength(data) as usize)
        };
        assert_eq!(bytes, [1, 2, 3]);
        // SAFETY: balances the create rule.
        unsafe { CFRelease(data) };
    }

    /// Null is still null: an object that is not a `CFData` has no bytes, and a
    /// readable pointer there would be a wrong answer rather than a safe one.
    #[test]
    fn a_non_data_has_no_bytes() {
        // SAFETY: null is the documented "not an object" case.
        assert!(unsafe { CFDataGetBytePtr(std::ptr::null()) }.is_null());
    }
}

#[cfg(test)]
mod no_copy_tests {
    use super::*;
    use std::sync::Mutex;

    /// Every block `recording_free` has seen, whichever test freed it.
    static FREED: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    /// Serialises the tests that swap the guest allocator.
    static GUEST_ALLOCATOR: Mutex<()> = Mutex::new(());

    unsafe extern "C" fn host_malloc(size: usize) -> *mut c_void {
        // SAFETY: the host's own, with the caller's size.
        unsafe { libc::malloc(size) }
    }

    unsafe extern "C" fn recording_free(block: *mut c_void) {
        FREED.lock().unwrap().push(block as usize);
        // SAFETY: a block `host_malloc` returned.
        unsafe { libc::free(block) };
    }

    fn was_freed(block: *const c_void) -> bool {
        FREED.lock().unwrap().contains(&(block as usize))
    }

    /// `bytes` in a fresh `malloc` block.
    fn malloc_copy(bytes: &[u8]) -> *mut u8 {
        // SAFETY: a block of the right size, filled before it is handed out.
        let block = unsafe {
            let block = libc::malloc(bytes.len()).cast::<u8>();
            assert!(!block.is_null());
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), block, bytes.len());
            block
        };
        // A reused address was freed as some earlier block, not as this one.
        FREED
            .lock()
            .unwrap()
            .retain(|&freed| freed != block as usize);
        block
    }

    /// Run `body` with `recording_free` as the guest's `free`.
    fn with_recording_free(body: impl FnOnce()) {
        let _guard = GUEST_ALLOCATOR.lock().unwrap();
        objc::allocator::register(
            host_malloc as *const () as usize,
            recording_free as *const () as usize,
        );
        body();
        objc::allocator::register(0, 0);
    }

    #[test]
    fn default_deallocator_frees_the_buffer_once_the_data_holds_it() {
        with_recording_free(|| {
            let buffer = malloc_copy(b"abc");
            // SAFETY: a malloc'd buffer of the stated length, given away.
            let data = unsafe {
                CFDataCreateWithBytesNoCopy(std::ptr::null(), buffer, 3, std::ptr::null())
            };
            assert!(was_freed(buffer.cast()));
            // SAFETY: `data` is live; balances the create rule.
            unsafe {
                assert_eq!(CFDataGetLength(data), 3);
                CFRelease(data);
            }
        });
    }

    #[test]
    fn every_malloc_deallocator_frees_a_string_buffer() {
        with_recording_free(|| {
            for deallocator in [
                std::ptr::null(),
                standard_allocator(StandardAllocator::SystemDefault),
                standard_allocator(StandardAllocator::Malloc),
                standard_allocator(StandardAllocator::MallocZone),
            ] {
                let buffer = malloc_copy(b"hi\0");
                // SAFETY: a malloc'd NUL-terminated string, given away.
                let string = unsafe {
                    CFStringCreateWithCStringNoCopy(
                        std::ptr::null(),
                        buffer.cast(),
                        string::encoding::UTF8,
                        deallocator,
                    )
                };
                assert!(was_freed(buffer.cast()), "{deallocator:p}");
                // SAFETY: `string` is live; balances the create rule.
                unsafe {
                    assert_eq!(CFStringGetLength(string), 2);
                    CFRelease(string);
                }
            }
        });
    }

    #[test]
    fn null_deallocator_leaves_the_buffer_to_the_caller() {
        with_recording_free(|| {
            let buffer = malloc_copy(b"abc");
            let null = standard_allocator(StandardAllocator::Null);
            // SAFETY: a buffer of the stated length, which the caller keeps.
            unsafe {
                let string = CFStringCreateWithBytesNoCopy(
                    std::ptr::null(),
                    buffer,
                    3,
                    string::encoding::UTF8,
                    0,
                    null,
                );
                assert!(!string.is_null());
                CFRelease(string);
            }
            assert!(!was_freed(buffer.cast()));
            // SAFETY: still the caller's own block.
            unsafe { libc::free(buffer.cast()) };
        });
    }

    #[test]
    fn a_failed_creation_leaves_the_buffer_to_the_caller() {
        with_recording_free(|| {
            let buffer = malloc_copy(b"abc");
            // SAFETY: a negative length is refused before the bytes are read.
            let string = unsafe {
                CFStringCreateWithBytesNoCopy(
                    std::ptr::null(),
                    buffer,
                    -1,
                    string::encoding::UTF8,
                    0,
                    std::ptr::null(),
                )
            };
            assert!(string.is_null());
            assert!(!was_freed(buffer.cast()));
            // SAFETY: still the caller's own block.
            unsafe { libc::free(buffer.cast()) };
        });
    }

    #[test]
    fn a_custom_deallocator_receives_the_buffer_and_its_info() {
        static SEEN: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
        unsafe extern "C" fn deallocate(block: *mut c_void, info: *mut c_void) {
            SEEN.lock().unwrap().push((block as usize, info as usize));
        }
        let mut info = 0u8;
        let info: *mut c_void = (&raw mut info).cast();
        let context = CFAllocatorContext {
            version: 0,
            info,
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
            allocate: std::ptr::null(),
            reallocate: std::ptr::null(),
            deallocate: Some(deallocate),
            preferred_size: std::ptr::null(),
        };
        let chars: [u16; 2] = [u16::from(b'o'), u16::from(b'k')];
        // SAFETY: a live context, and a buffer the deallocator above only records.
        unsafe {
            let allocator = CFAllocatorCreate(std::ptr::null(), &context);
            let string = CFStringCreateWithCharactersNoCopy(
                std::ptr::null(),
                chars.as_ptr(),
                chars.len() as CFIndex,
                allocator,
            );
            assert_eq!(CFStringGetLength(string), 2);
            CFRelease(string);
            CFRelease(allocator);
        }
        assert_eq!(
            *SEEN.lock().unwrap(),
            [(chars.as_ptr() as usize, info as usize)]
        );
    }
}
