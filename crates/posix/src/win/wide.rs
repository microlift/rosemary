//! Strings of 32-bit characters, which the C runtime, whose `wchar_t` is 16 bits, has
//! none of.

use std::cmp::Ordering;

use super::*;

/// # Safety
/// `text` must be NUL-terminated or `most` long.
unsafe fn view<'a>(text: *const wchar_t, most: usize) -> &'a [wchar_t] {
    // SAFETY: the caller's promise: nothing is read past the NUL or `most`.
    unsafe {
        let len = (0..most).find(|&i| *text.add(i) == 0).unwrap_or(most);
        std::slice::from_raw_parts(text, len)
    }
}

/// # Safety
/// `text` must be NUL-terminated.
unsafe fn whole<'a>(text: *const wchar_t) -> &'a [wchar_t] {
    // SAFETY: the caller's promise.
    unsafe { view(text, usize::MAX) }
}

fn sign(order: Ordering) -> c_int {
    order as c_int
}

/// The place `index` characters into `text`, or null.
fn at(text: *const wchar_t, index: Option<usize>) -> *mut wchar_t {
    index.map_or(std::ptr::null_mut(), |index| {
        text.wrapping_add(index).cast_mut()
    })
}

pub unsafe extern "C" fn wmemchr(text: *const wchar_t, c: wchar_t, len: size_t) -> *mut wchar_t {
    // SAFETY: the caller's array.
    let found = unsafe { std::slice::from_raw_parts(text, len) };
    at(text, found.iter().position(|&x| x == c))
}

pub unsafe extern "C" fn wmemcmp(a: *const wchar_t, b: *const wchar_t, len: size_t) -> c_int {
    // SAFETY: the caller's arrays.
    unsafe {
        let (a, b) = (
            std::slice::from_raw_parts(a, len),
            std::slice::from_raw_parts(b, len),
        );
        sign(a.cmp(b))
    }
}

pub unsafe extern "C" fn wmemcpy(
    to: *mut wchar_t,
    from: *const wchar_t,
    len: size_t,
) -> *mut wchar_t {
    // SAFETY: the caller's arrays.
    unsafe { wmemmove(to, from, len) }
}

pub unsafe extern "C" fn wmemmove(
    to: *mut wchar_t,
    from: *const wchar_t,
    len: size_t,
) -> *mut wchar_t {
    // SAFETY: the caller's arrays.
    unsafe { std::ptr::copy(from, to, len) };
    to
}

pub unsafe extern "C" fn wmemset(to: *mut wchar_t, c: wchar_t, len: size_t) -> *mut wchar_t {
    // SAFETY: the caller's array.
    unsafe { std::slice::from_raw_parts_mut(to, len) }.fill(c);
    to
}

pub unsafe extern "C" fn wcslen(text: *const wchar_t) -> size_t {
    // SAFETY: the caller's string.
    unsafe { whole(text) }.len()
}

pub unsafe extern "C" fn wcsnlen(text: *const wchar_t, most: size_t) -> size_t {
    // SAFETY: the caller's string.
    unsafe { view(text, most) }.len()
}

pub unsafe extern "C" fn wcscpy(to: *mut wchar_t, from: *const wchar_t) -> *mut wchar_t {
    // SAFETY: the caller's string, copied with its NUL.
    unsafe { wmemmove(to, from, wcslen(from) + 1) }
}

pub unsafe extern "C" fn wcsncpy(
    to: *mut wchar_t,
    from: *const wchar_t,
    len: size_t,
) -> *mut wchar_t {
    // SAFETY: the caller's string and array.
    unsafe {
        let from = view(from, len);
        let to = std::slice::from_raw_parts_mut(to, len);
        let (text, rest) = to.split_at_mut(from.len());
        text.copy_from_slice(from);
        rest.fill(0);
    }
    to
}

pub unsafe extern "C" fn wcscat(to: *mut wchar_t, from: *const wchar_t) -> *mut wchar_t {
    // SAFETY: the caller's strings, with room for both.
    unsafe { wcscpy(to.add(wcslen(to)), from) };
    to
}

pub unsafe extern "C" fn wcsncat(
    to: *mut wchar_t,
    from: *const wchar_t,
    len: size_t,
) -> *mut wchar_t {
    // SAFETY: the caller's strings, with room for both and a NUL.
    unsafe {
        let from = view(from, len);
        let end = to.add(wcslen(to));
        wmemmove(end, from.as_ptr(), from.len());
        *end.add(from.len()) = 0;
    }
    to
}

pub unsafe extern "C" fn wcscmp(a: *const wchar_t, b: *const wchar_t) -> c_int {
    // SAFETY: the caller's strings.
    unsafe { sign(whole(a).cmp(whole(b))) }
}

pub unsafe extern "C" fn wcsncmp(a: *const wchar_t, b: *const wchar_t, len: size_t) -> c_int {
    // SAFETY: the caller's strings.
    unsafe { sign(view(a, len).cmp(view(b, len))) }
}

/// Both locales order characters by their numbers.
pub unsafe extern "C" fn wcscoll(a: *const wchar_t, b: *const wchar_t) -> c_int {
    // SAFETY: the caller's strings.
    unsafe { wcscmp(a, b) }
}

pub unsafe extern "C" fn wcscoll_l(a: *const wchar_t, b: *const wchar_t, _: locale_t) -> c_int {
    // SAFETY: the caller's strings.
    unsafe { wcscmp(a, b) }
}

pub unsafe extern "C" fn wcsxfrm(to: *mut wchar_t, from: *const wchar_t, size: size_t) -> size_t {
    // SAFETY: the caller's string, and an array only touched where it is long enough.
    unsafe {
        let len = wcslen(from);
        if len < size {
            wmemcpy(to, from, len + 1);
        }
        len
    }
}

pub unsafe extern "C" fn wcsxfrm_l(
    to: *mut wchar_t,
    from: *const wchar_t,
    size: size_t,
    _: locale_t,
) -> size_t {
    // SAFETY: the caller's string and array.
    unsafe { wcsxfrm(to, from, size) }
}

pub unsafe extern "C" fn wcsdup(text: *const wchar_t) -> *mut wchar_t {
    // SAFETY: the caller's string, and a new block with room for it.
    unsafe {
        let size = (wcslen(text) + 1) * size_of::<wchar_t>();
        let copy = malloc(size).cast::<wchar_t>();
        match copy.is_null() {
            true => copy,
            false => wcscpy(copy, text),
        }
    }
}

pub unsafe extern "C" fn wcschr(text: *const wchar_t, c: wchar_t) -> *mut wchar_t {
    // SAFETY: the caller's string, whose NUL may be what is wanted.
    let len = unsafe { wcslen(text) } + 1;
    // SAFETY: as above.
    unsafe { wmemchr(text, c, len) }
}

pub unsafe extern "C" fn wcsrchr(text: *const wchar_t, c: wchar_t) -> *mut wchar_t {
    // SAFETY: the caller's string with its NUL.
    let found = unsafe { std::slice::from_raw_parts(text, wcslen(text) + 1) };
    at(text, found.iter().rposition(|&x| x == c))
}

pub unsafe extern "C" fn wcsspn(text: *const wchar_t, set: *const wchar_t) -> size_t {
    // SAFETY: the caller's strings.
    let (text, set) = unsafe { (whole(text), whole(set)) };
    text.iter().take_while(|c| set.contains(c)).count()
}

pub unsafe extern "C" fn wcscspn(text: *const wchar_t, set: *const wchar_t) -> size_t {
    // SAFETY: the caller's strings.
    let (text, set) = unsafe { (whole(text), whole(set)) };
    text.iter().take_while(|c| !set.contains(c)).count()
}

pub unsafe extern "C" fn wcspbrk(text: *const wchar_t, set: *const wchar_t) -> *mut wchar_t {
    // SAFETY: the caller's strings.
    let (found, set) = unsafe { (whole(text), whole(set)) };
    at(text, found.iter().position(|c| set.contains(c)))
}

pub unsafe extern "C" fn wcsstr(text: *const wchar_t, wanted: *const wchar_t) -> *mut wchar_t {
    // SAFETY: the caller's strings.
    let (found, wanted) = unsafe { (whole(text), whole(wanted)) };
    match wanted.is_empty() {
        true => text.cast_mut(),
        false => at(text, found.windows(wanted.len()).position(|w| w == wanted)),
    }
}

pub unsafe extern "C" fn wcstok(
    text: *mut wchar_t,
    set: *const wchar_t,
    save: *mut *mut wchar_t,
) -> *mut wchar_t {
    // SAFETY: the caller's strings, and the place it keeps between calls.
    unsafe {
        let mut start = if text.is_null() { *save } else { text };
        if start.is_null() {
            return start;
        }
        start = start.add(wcsspn(start, set));
        if *start == 0 {
            *save = std::ptr::null_mut();
            return *save;
        }
        let end = start.add(wcscspn(start, set));
        *save = match std::mem::replace(&mut *end, 0) {
            0 => std::ptr::null_mut(),
            _ => end.add(1),
        };
        start
    }
}

pub unsafe extern "C" fn wcswidth(text: *const wchar_t, most: size_t) -> c_int {
    // SAFETY: the caller's string.
    let text = unsafe { view(text, most) };
    text.iter()
        // SAFETY: it asks nothing of its caller.
        .map(|&c| unsafe { wcwidth(c) })
        .try_fold(0, |sum, width| (width >= 0).then_some(sum + width))
        .unwrap_or(-1)
}

/// `text` narrowed for a number to be read out of it, which holds nothing past ASCII
/// but spaces, and those only before it.
///
/// # Safety
/// `text` must be NUL-terminated.
unsafe fn narrowed(text: *const wchar_t) -> Vec<u8> {
    // SAFETY: the caller's promise, and a test that asks nothing.
    let text = unsafe { whole(text) };
    text.iter()
        .map(|&c| match u8::try_from(c) {
            Ok(c) if c.is_ascii() => c,
            // SAFETY: it asks nothing of its caller.
            _ if unsafe { iswspace(c as wint_t) } != 0 => b' ',
            _ => 1,
        })
        .chain([0])
        .collect()
}

macro_rules! numbers {
    ($($name:ident = $narrow:ident($($base:ident)?) -> $type:ty;)*) => {$(
        pub unsafe extern "C" fn $name(
            text: *const wchar_t,
            end: *mut *mut wchar_t,
            $($base: c_int,)?
        ) -> $type {
            // SAFETY: the caller's string, and an end within its narrowed copy, whose
            // characters are the string's own.
            unsafe {
                let copy = narrowed(text);
                let mut stop = std::ptr::null_mut();
                let value = $narrow(copy.as_ptr().cast(), &mut stop $(, $base)?);
                if let Some(end) = end.as_mut() {
                    *end = text.add(stop.addr() - copy.as_ptr().addr()).cast_mut();
                }
                value
            }
        }
    )*};
}

numbers! {
    wcstol = strtol(base) -> c_long;
    wcstoll = strtoll(base) -> i64;
    wcstoul = strtoul(base) -> c_ulong;
    wcstoull = strtoull(base) -> u64;
    wcstod = strtod() -> f64;
    wcstof = strtof() -> f32;
}

pub unsafe extern "C" fn mbstowcs(out: *mut wchar_t, text: *const c_char, len: size_t) -> size_t {
    let mut at = text;
    let mut state = mbstate_t::default();
    // SAFETY: the caller's string and array.
    unsafe { mbsrtowcs(out, &mut at, len, &mut state) }
}

pub unsafe extern "C" fn wcstombs(out: *mut c_char, text: *const wchar_t, len: size_t) -> size_t {
    let mut at = text;
    // SAFETY: the caller's string and buffer.
    unsafe { wcsrtombs(out, &mut at, len, std::ptr::null_mut()) }
}

pub unsafe extern "C" fn wcsrtombs(
    out: *mut c_char,
    text: *mut *const wchar_t,
    len: size_t,
    state: *mut mbstate_t,
) -> size_t {
    // SAFETY: the caller's objects; the string ends at its NUL.
    unsafe { wcsnrtombs(out, text, usize::MAX, len, state) }
}

pub unsafe extern "C" fn mblen(text: *const c_char, len: size_t) -> c_int {
    // SAFETY: the caller's string.
    unsafe { mbtowc(std::ptr::null_mut(), text, len) }
}

pub unsafe extern "C" fn wcsftime(
    out: *mut wchar_t,
    size: size_t,
    format: *const wchar_t,
    time: *const tm,
) -> size_t {
    // SAFETY: the caller's strings, structure and array.
    unsafe {
        let format: String = whole(format)
            .iter()
            .map(|&c| char::from_u32(c as u32).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        let mut text = Vec::new();
        format_time(&mut text, format.as_bytes(), &*time);
        let text: Vec<wchar_t> = String::from_utf8_lossy(&text)
            .chars()
            .map(|c| c as wchar_t)
            .collect();
        if text.len() >= size {
            return 0;
        }
        wmemcpy(out, text.as_ptr(), text.len());
        *out.add(text.len()) = 0;
        text.len()
    }
}
