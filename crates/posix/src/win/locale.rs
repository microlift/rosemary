//! Locales, of which there are two: `C`, and `C.UTF-8`, which differs only in how it
//! encodes characters. Any other is one that is not installed.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU16, Ordering};

use super::errno::returning;
use super::lock::Mutex;
use super::*;

pub const LC_GLOBAL_LOCALE: locale_t = !0usize as locale_t;

/// glibc's categories by number, without `LC_ALL`, which has a number among them.
const CATEGORIES: [(c_int, &str); 12] = [
    (LC_CTYPE, "LC_CTYPE"),
    (LC_NUMERIC, "LC_NUMERIC"),
    (LC_TIME, "LC_TIME"),
    (LC_COLLATE, "LC_COLLATE"),
    (LC_MONETARY, "LC_MONETARY"),
    (LC_MESSAGES, "LC_MESSAGES"),
    (7, "LC_PAPER"),
    (8, "LC_NAME"),
    (9, "LC_ADDRESS"),
    (10, "LC_TELEPHONE"),
    (11, "LC_MEASUREMENT"),
    (12, "LC_IDENTIFICATION"),
];

/// A bit for each category that is `C.UTF-8`.
type Names = u16;

const ALL: Names = LC_ALL_MASK as Names;
const C_NAME: &CStr = c"C";
const UTF8_NAME: &CStr = c"C.UTF-8";

static GLOBAL: AtomicU16 = AtomicU16::new(0);

thread_local! {
    static CURRENT: Cell<locale_t> = const { Cell::new(LC_GLOBAL_LOCALE) };
}

/// The locale `name` names, as whether it is `C.UTF-8`.
fn parse(name: &[u8]) -> Option<bool> {
    match name {
        b"C" | b"POSIX" => Some(false),
        _ if name.eq_ignore_ascii_case(b"C.UTF-8") || name.eq_ignore_ascii_case(b"C.utf8") => {
            Some(true)
        }
        _ => None,
    }
}

/// What the environment asks for in `category`.
fn from_environment(category: &str) -> Option<bool> {
    ["LC_ALL", category, "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .map_or(Some(false), |name| parse(name.as_bytes()))
}

/// `names` with those in `mask` replaced as `name` says.
fn replace(names: Names, mask: Names, name: &[u8]) -> Option<Names> {
    // `setlocale(LC_ALL, NULL)`'s own spelling of a mixture.
    let listed: Option<HashMap<&[u8], &[u8]>> = name.contains(&b'=').then(|| {
        name.split(|&b| b == b';')
            .filter_map(|entry| {
                let at = entry.iter().position(|&b| b == b'=')?;
                Some((&entry[..at], &entry[at + 1..]))
            })
            .collect()
    });
    let mut out = names;
    for (number, category) in CATEGORIES {
        let bit = 1 << number;
        if mask & bit == 0 {
            continue;
        }
        let utf8 = match &listed {
            Some(listed) => match listed.get(category.as_bytes()) {
                Some(name) => parse(name)?,
                None => continue,
            },
            None if name.is_empty() => from_environment(category)?,
            None => parse(name)?,
        };
        out = if utf8 { out | bit } else { out & !bit };
    }
    Some(out)
}

/// The name of `names`, kept for as long as the process runs.
fn describe(names: Names) -> *mut c_char {
    static MIXED: Mutex<Option<HashMap<Names, CString>>> = Mutex::new(None);
    let text = match names & ALL {
        0 => C_NAME.as_ptr(),
        ALL => UTF8_NAME.as_ptr(),
        mixed => {
            let mut known = MIXED.lock();
            let text = known
                .get_or_insert_default()
                .entry(mixed)
                .or_insert_with(|| {
                    let mut text = String::new();
                    for (number, category) in CATEGORIES {
                        let name = if mixed & 1 << number != 0 {
                            "C.UTF-8"
                        } else {
                            "C"
                        };
                        let separator = if text.is_empty() { "" } else { ";" };
                        let _ = write!(text, "{separator}{category}={name}");
                    }
                    CString::new(text).unwrap_or_default()
                });
            text.as_ptr()
        }
    };
    text.cast_mut()
}

pub unsafe extern "C" fn setlocale(category: c_int, name: *const c_char) -> *mut c_char {
    let mask = match category {
        LC_ALL => ALL,
        category if CATEGORIES.iter().any(|(number, _)| *number == category) => 1 << category,
        _ => return returning(Err(EINVAL), std::ptr::null_mut()),
    };
    if !name.is_null() {
        // SAFETY: the caller's string.
        let name = unsafe { CStr::from_ptr(name) }.to_bytes();
        match replace(GLOBAL.load(Ordering::Relaxed), mask, name) {
            Some(names) => GLOBAL.store(names, Ordering::Relaxed),
            None => return returning(Err(ENOENT), std::ptr::null_mut()),
        }
    }
    let names = GLOBAL.load(Ordering::Relaxed);
    match category {
        LC_ALL => describe(names),
        _ if names & mask != 0 => UTF8_NAME.as_ptr().cast_mut(),
        _ => C_NAME.as_ptr().cast_mut(),
    }
}

/// # Safety
/// `locale` must be [`LC_GLOBAL_LOCALE`] or one `newlocale` made.
unsafe fn names_of(locale: locale_t) -> Names {
    match locale {
        LC_GLOBAL_LOCALE => GLOBAL.load(Ordering::Relaxed),
        // SAFETY: the caller's promise.
        locale => unsafe { *locale.cast::<Names>() },
    }
}

fn make(names: Names) -> locale_t {
    Box::into_raw(Box::new(names)).cast()
}

pub unsafe extern "C" fn newlocale(mask: c_int, name: *const c_char, base: locale_t) -> locale_t {
    if mask & !LC_ALL_MASK != 0 || name.is_null() {
        return returning(Err(EINVAL), std::ptr::null_mut());
    }
    // SAFETY: the caller's string, and its base, which this takes over.
    unsafe {
        let names = if base.is_null() { 0 } else { names_of(base) };
        let name = CStr::from_ptr(name).to_bytes();
        match replace(names, mask as Names, name) {
            None => returning(Err(ENOENT), std::ptr::null_mut()),
            Some(names) if base.is_null() => make(names),
            Some(names) => {
                *base.cast::<Names>() = names;
                base
            }
        }
    }
}

pub unsafe extern "C" fn duplocale(locale: locale_t) -> locale_t {
    // SAFETY: the caller's locale.
    make(unsafe { names_of(locale) })
}

pub unsafe extern "C" fn freelocale(locale: locale_t) {
    if !locale.is_null() && locale != LC_GLOBAL_LOCALE {
        // SAFETY: a locale `make` boxed, given up here.
        drop(unsafe { Box::from_raw(locale.cast::<Names>()) });
    }
}

pub unsafe extern "C" fn uselocale(locale: locale_t) -> locale_t {
    match locale.is_null() {
        true => CURRENT.get(),
        false => CURRENT.replace(locale),
    }
}

/// Whether text is UTF-8 on this thread; if not, a character is a byte.
fn is_utf8() -> bool {
    // SAFETY: what `uselocale` was last given.
    unsafe { names_of(CURRENT.get()) & LC_CTYPE_MASK as Names != 0 }
}

pub unsafe extern "C" fn localeconv() -> *mut lconv {
    struct Conventions(lconv);
    // SAFETY: pointers to static text, which nothing writes.
    unsafe impl Sync for Conventions {}
    const EMPTY: *mut c_char = c"".as_ptr().cast_mut();
    /// "Not specified".
    const NONE: c_char = c_char::MAX;
    static C: Conventions = Conventions(lconv {
        decimal_point: c".".as_ptr().cast_mut(),
        thousands_sep: EMPTY,
        grouping: EMPTY,
        int_curr_symbol: EMPTY,
        currency_symbol: EMPTY,
        mon_decimal_point: EMPTY,
        mon_thousands_sep: EMPTY,
        mon_grouping: EMPTY,
        positive_sign: EMPTY,
        negative_sign: EMPTY,
        int_frac_digits: NONE,
        frac_digits: NONE,
        p_cs_precedes: NONE,
        p_sep_by_space: NONE,
        n_cs_precedes: NONE,
        n_sep_by_space: NONE,
        p_sign_posn: NONE,
        n_sign_posn: NONE,
        int_p_cs_precedes: NONE,
        int_p_sep_by_space: NONE,
        int_n_cs_precedes: NONE,
        int_n_sep_by_space: NONE,
        int_p_sign_posn: NONE,
        int_n_sign_posn: NONE,
    });
    (&raw const C.0).cast_mut()
}

pub const ABDAY_1: nl_item = 0x2_0000;
pub const ABDAY_2: nl_item = ABDAY_1 + 1;
pub const ABDAY_3: nl_item = ABDAY_1 + 2;
pub const ABDAY_4: nl_item = ABDAY_1 + 3;
pub const ABDAY_5: nl_item = ABDAY_1 + 4;
pub const ABDAY_6: nl_item = ABDAY_1 + 5;
pub const ABDAY_7: nl_item = ABDAY_1 + 6;
pub const DAY_1: nl_item = 0x2_0007;
pub const DAY_2: nl_item = DAY_1 + 1;
pub const DAY_3: nl_item = DAY_1 + 2;
pub const DAY_4: nl_item = DAY_1 + 3;
pub const DAY_5: nl_item = DAY_1 + 4;
pub const DAY_6: nl_item = DAY_1 + 5;
pub const DAY_7: nl_item = DAY_1 + 6;
pub const ABMON_1: nl_item = 0x2_000e;
pub const ABMON_2: nl_item = ABMON_1 + 1;
pub const ABMON_3: nl_item = ABMON_1 + 2;
pub const ABMON_4: nl_item = ABMON_1 + 3;
pub const ABMON_5: nl_item = ABMON_1 + 4;
pub const ABMON_6: nl_item = ABMON_1 + 5;
pub const ABMON_7: nl_item = ABMON_1 + 6;
pub const ABMON_8: nl_item = ABMON_1 + 7;
pub const ABMON_9: nl_item = ABMON_1 + 8;
pub const ABMON_10: nl_item = ABMON_1 + 9;
pub const ABMON_11: nl_item = ABMON_1 + 10;
pub const ABMON_12: nl_item = ABMON_1 + 11;
pub const MON_1: nl_item = 0x2_001a;
pub const MON_2: nl_item = MON_1 + 1;
pub const MON_3: nl_item = MON_1 + 2;
pub const MON_4: nl_item = MON_1 + 3;
pub const MON_5: nl_item = MON_1 + 4;
pub const MON_6: nl_item = MON_1 + 5;
pub const MON_7: nl_item = MON_1 + 6;
pub const MON_8: nl_item = MON_1 + 7;
pub const MON_9: nl_item = MON_1 + 8;
pub const MON_10: nl_item = MON_1 + 9;
pub const MON_11: nl_item = MON_1 + 10;
pub const MON_12: nl_item = MON_1 + 11;
pub const AM_STR: nl_item = 0x2_0026;
pub const PM_STR: nl_item = 0x2_0027;
pub const D_T_FMT: nl_item = 0x2_0028;
pub const D_FMT: nl_item = 0x2_0029;
pub const T_FMT: nl_item = 0x2_002a;
pub const T_FMT_AMPM: nl_item = 0x2_002b;
pub const ERA: nl_item = 0x2_002c;
pub const ERA_D_FMT: nl_item = 0x2_002e;
pub const ALT_DIGITS: nl_item = 0x2_002f;
pub const ERA_D_T_FMT: nl_item = 0x2_0030;
pub const ERA_T_FMT: nl_item = 0x2_0031;
pub const CRNCYSTR: nl_item = 0x4_000f;
pub const THOUSEP: nl_item = 0x1_0001;
pub const YESEXPR: nl_item = 0x5_0000;
pub const NOEXPR: nl_item = 0x5_0001;
pub const YESSTR: nl_item = 0x5_0002;
pub const NOSTR: nl_item = 0x5_0003;

const DAYS: [&CStr; 7] = [
    c"Sunday",
    c"Monday",
    c"Tuesday",
    c"Wednesday",
    c"Thursday",
    c"Friday",
    c"Saturday",
];
const SHORT_DAYS: [&CStr; 7] = [c"Sun", c"Mon", c"Tue", c"Wed", c"Thu", c"Fri", c"Sat"];
const MONTHS: [&CStr; 12] = [
    c"January",
    c"February",
    c"March",
    c"April",
    c"May",
    c"June",
    c"July",
    c"August",
    c"September",
    c"October",
    c"November",
    c"December",
];
const SHORT_MONTHS: [&CStr; 12] = [
    c"Jan", c"Feb", c"Mar", c"Apr", c"May", c"Jun", c"Jul", c"Aug", c"Sep", c"Oct", c"Nov", c"Dec",
];

pub unsafe extern "C" fn nl_langinfo(item: nl_item) -> *mut c_char {
    let nth = |list: &[&'static CStr], first: nl_item| list[(item - first) as usize];
    match item {
        CODESET if is_utf8() => c"UTF-8",
        CODESET => c"ANSI_X3.4-1968",
        ABDAY_1..=ABDAY_7 => nth(&SHORT_DAYS, ABDAY_1),
        DAY_1..=DAY_7 => nth(&DAYS, DAY_1),
        ABMON_1..=ABMON_12 => nth(&SHORT_MONTHS, ABMON_1),
        MON_1..=MON_12 => nth(&MONTHS, MON_1),
        AM_STR => c"AM",
        PM_STR => c"PM",
        D_T_FMT => c"%a %b %e %H:%M:%S %Y",
        D_FMT => c"%m/%d/%y",
        T_FMT => c"%H:%M:%S",
        T_FMT_AMPM => c"%I:%M:%S %p",
        CRNCYSTR => c"-",
        RADIXCHAR => c".",
        YESEXPR => c"^[yY]",
        NOEXPR => c"^[nN]",
        _ => c"",
    }
    .as_ptr()
    .cast_mut()
}

pub unsafe extern "C" fn nl_langinfo_l(item: nl_item, locale: locale_t) -> *mut c_char {
    // SAFETY: the caller's locale, in use only for the call.
    unsafe {
        let before = uselocale(locale);
        let out = nl_langinfo(item);
        uselocale(before);
        out
    }
}

pub unsafe extern "C" fn strcoll(a: *const c_char, b: *const c_char) -> c_int {
    // SAFETY: the caller's strings.
    unsafe { strcmp(a, b) }
}

pub unsafe extern "C" fn strxfrm(to: *mut c_char, from: *const c_char, size: size_t) -> size_t {
    // SAFETY: the caller's string, and a buffer only touched where it is long enough.
    unsafe {
        let len = strlen(from);
        if len < size {
            memcpy(to.cast(), from.cast(), len + 1);
        }
        len
    }
}

/// The ISO 8601 year and week that hold `time`.
fn iso_week(time: &tm) -> (i64, i64) {
    let year = i64::from(time.tm_year) + 1900;
    let leap = |year: i64| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let weekday = i64::from(time.tm_wday + 6) % 7;
    let day = i64::from(time.tm_yday);
    let week = (day - weekday + 10) / 7;
    // The weekday that 1 January of `year` is, from Monday.
    let first = (weekday - day).rem_euclid(7);
    let long = first == 3 || first == 2 && leap(year);
    match week {
        0 => {
            let before = tm {
                tm_year: time.tm_year - 1,
                tm_yday: time.tm_yday + 365 + c_int::from(leap(year - 1)),
                ..*time
            };
            iso_week(&before)
        }
        53 if !long => (year + 1, 1),
        week => (year, week),
    }
}

/// The parts of a conversion between its `%` and its letter.
struct Conversion {
    flag: Option<u8>,
    width: Option<usize>,
}

impl Conversion {
    fn number(&self, out: &mut Vec<u8>, value: i64, width: usize, pad: u8) {
        let (pad, padded) = match self.flag {
            Some(b'_') => (b' ', true),
            Some(b'0') => (b'0', true),
            Some(b'-') => (pad, false),
            _ => (pad, true),
        };
        let width = match (self.width, padded) {
            (Some(width), _) => width,
            (None, true) => width,
            (None, false) => 0,
        };
        let digits = value.unsigned_abs().to_string();
        let sign = if value < 0 { "-" } else { "" };
        let fill = width.saturating_sub(digits.len() + sign.len());
        if pad == b'0' {
            out.extend(sign.bytes());
        }
        out.extend(std::iter::repeat_n(pad, fill));
        if pad != b'0' {
            out.extend(sign.bytes());
        }
        out.extend(digits.bytes());
    }

    fn text(&self, out: &mut Vec<u8>, text: &[u8]) {
        let fill = self.width.unwrap_or(0).saturating_sub(text.len());
        let pad = if self.flag == Some(b'0') { b'0' } else { b' ' };
        out.extend(std::iter::repeat_n(pad, fill));
        match self.flag {
            Some(b'^') => out.extend(text.to_ascii_uppercase()),
            Some(b'#') if text.iter().all(|b| !b.is_ascii_lowercase()) => {
                out.extend(text.to_ascii_lowercase());
            }
            Some(b'#') => out.extend(text.to_ascii_uppercase()),
            _ => out.extend(text),
        }
    }
}

pub(super) fn format_time(out: &mut Vec<u8>, format: &[u8], time: &tm) {
    let nth = |list: &[&'static CStr], index: c_int| -> &'static [u8] {
        usize::try_from(index)
            .ok()
            .and_then(|index| list.get(index))
            .map_or(b"?", |text| text.to_bytes())
    };
    let year = i64::from(time.tm_year) + 1900;
    let hour = i64::from(time.tm_hour);
    let twelve = match hour % 12 {
        0 => 12,
        hour => hour,
    };
    let mut rest = format;
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let start = rest;
        let mut conversion = Conversion {
            flag: None,
            width: None,
        };
        while let Some((&flag @ (b'_' | b'-' | b'0' | b'^' | b'#'), after)) = rest.split_first() {
            conversion.flag = Some(flag);
            rest = after;
        }
        while let Some((&digit @ b'0'..=b'9', after)) = rest.split_first() {
            let width = conversion.width.unwrap_or(0);
            conversion.width = Some((width * 10 + usize::from(digit - b'0')).min(1024));
            rest = after;
        }
        // The alternative forms, which these locales do not have.
        if let Some((b'E' | b'O', after)) = rest.split_first() {
            rest = after;
        }
        let Some((&letter, after)) = rest.split_first() else {
            out.push(b'%');
            out.extend(start);
            return;
        };
        rest = after;
        let number = |out: &mut _, value: c_int, width| {
            conversion.number(out, i64::from(value), width, b'0');
        };
        let nested = |out: &mut Vec<u8>, format: &[u8]| {
            let mut text = Vec::new();
            format_time(&mut text, format, time);
            conversion.text(out, &text);
        };
        match letter {
            b'a' => conversion.text(out, nth(&SHORT_DAYS, time.tm_wday)),
            b'A' => conversion.text(out, nth(&DAYS, time.tm_wday)),
            b'b' | b'h' => conversion.text(out, nth(&SHORT_MONTHS, time.tm_mon)),
            b'B' => conversion.text(out, nth(&MONTHS, time.tm_mon)),
            b'c' => nested(out, b"%a %b %e %H:%M:%S %Y"),
            b'C' => conversion.number(out, year.div_euclid(100), 2, b'0'),
            b'd' => number(out, time.tm_mday, 2),
            b'D' | b'x' => nested(out, b"%m/%d/%y"),
            b'e' => conversion.number(out, i64::from(time.tm_mday), 2, b' '),
            b'F' => nested(out, b"%Y-%m-%d"),
            b'g' => conversion.number(out, iso_week(time).0.rem_euclid(100), 2, b'0'),
            b'G' => conversion.number(out, iso_week(time).0, 1, b'0'),
            b'H' => number(out, time.tm_hour, 2),
            b'I' => conversion.number(out, twelve, 2, b'0'),
            b'j' => number(out, time.tm_yday + 1, 3),
            b'k' => conversion.number(out, hour, 2, b' '),
            b'l' => conversion.number(out, twelve, 2, b' '),
            b'm' => number(out, time.tm_mon + 1, 2),
            b'M' => number(out, time.tm_min, 2),
            b'n' => out.push(b'\n'),
            b'p' => conversion.text(out, if hour < 12 { b"AM" } else { b"PM" }),
            b'P' => conversion.text(out, if hour < 12 { b"am" } else { b"pm" }),
            b'r' => nested(out, b"%I:%M:%S %p"),
            b'R' => nested(out, b"%H:%M"),
            b's' => {
                let mut copy = *time;
                // SAFETY: a copy, which this may normalize.
                conversion.number(out, unsafe { mktime(&mut copy) }, 1, b'0');
            }
            b'S' => number(out, time.tm_sec, 2),
            b't' => out.push(b'\t'),
            b'T' | b'X' => nested(out, b"%H:%M:%S"),
            b'u' => number(out, (time.tm_wday + 6) % 7 + 1, 1),
            b'U' => number(out, (time.tm_yday + 7 - time.tm_wday) / 7, 2),
            b'V' => conversion.number(out, iso_week(time).1, 2, b'0'),
            b'w' => number(out, time.tm_wday, 1),
            b'W' => number(out, (time.tm_yday + 7 - (time.tm_wday + 6) % 7) / 7, 2),
            b'y' => conversion.number(out, year.rem_euclid(100), 2, b'0'),
            b'Y' => conversion.number(out, year, 1, b'0'),
            b'z' if time.tm_isdst >= 0 => {
                let minutes = time.tm_gmtoff / 60;
                let sign = if minutes < 0 { '-' } else { '+' };
                let minutes = minutes.abs();
                out.extend(format!("{sign}{:02}{:02}", minutes / 60, minutes % 60).bytes());
            }
            b'z' => {}
            b'Z' if !time.tm_zone.is_null() => {
                // SAFETY: the caller's zone name, which is NUL-terminated.
                conversion.text(out, unsafe { CStr::from_ptr(time.tm_zone) }.to_bytes());
            }
            b'Z' => {}
            // BSD's, for `date`.
            b'+' => nested(out, b"%a %b %e %H:%M:%S %Z %Y"),
            b'%' => out.push(b'%'),
            _ => {
                out.push(b'%');
                out.extend(&start[..start.len() - rest.len()]);
            }
        }
    }
}

pub unsafe extern "C" fn strftime(
    out: *mut c_char,
    size: size_t,
    format: *const c_char,
    time: *const tm,
) -> size_t {
    let mut text = Vec::new();
    // SAFETY: the caller's string, structure and buffer.
    unsafe {
        format_time(&mut text, CStr::from_ptr(format).to_bytes(), &*time);
        match super::path::copy_out(&text, out, size) {
            Ok(()) => text.len(),
            Err(_) => 0,
        }
    }
}

/// The character classes, where every character past ASCII is only what it is in a
/// locale that says so.
macro_rules! classes {
    ($($(#[$meta:meta])* $name:ident = $test:expr;)*) => {$(
        $(#[$meta])*
        pub unsafe extern "C" fn $name(c: c_int) -> c_int {
            let test: fn(&u8) -> bool = $test;
            c_int::from(u8::try_from(c).is_ok_and(|c| test(&c)))
        }
    )*};
}

classes! {
    isalnum = u8::is_ascii_alphanumeric;
    isalpha = u8::is_ascii_alphabetic;
    isblank = |c| matches!(c, b' ' | b'\t');
    iscntrl = u8::is_ascii_control;
    isdigit = u8::is_ascii_digit;
    isgraph = u8::is_ascii_graphic;
    islower = u8::is_ascii_lowercase;
    isprint = |c| matches!(c, b' '..=b'~');
    ispunct = u8::is_ascii_punctuation;
    isspace = |c| matches!(c, b' ' | b'\t'..=b'\r');
    isupper = u8::is_ascii_uppercase;
    isxdigit = u8::is_ascii_hexdigit;
}

pub unsafe extern "C" fn isascii(c: c_int) -> c_int {
    c_int::from((0..0x80).contains(&c))
}

pub unsafe extern "C" fn tolower(c: c_int) -> c_int {
    if unsafe { isupper(c) } != 0 {
        c + 32
    } else {
        c
    }
}

pub unsafe extern "C" fn toupper(c: c_int) -> c_int {
    if unsafe { islower(c) } != 0 {
        c - 32
    } else {
        c
    }
}

pub type wint_t = c_uint;

const WEOF: wint_t = !0;

/// `c` if this locale has classes for it: past ASCII, only `C.UTF-8` does.
fn classified(c: wint_t) -> Option<char> {
    char::from_u32(c).filter(|c| c.is_ascii() || is_utf8())
}

macro_rules! wide_classes {
    ($($name:ident = $test:expr;)*) => {$(
        pub unsafe extern "C" fn $name(c: wint_t) -> c_int {
            let test: fn(char) -> bool = $test;
            c_int::from(classified(c).is_some_and(test))
        }
    )*};
}

/// Spaces, without the ones that do not break a line.
fn is_wide_space(c: char) -> bool {
    c.is_whitespace() && !matches!(c, '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}')
}

fn is_wide_print(c: char) -> bool {
    const PRIVATE_OR_NOT: [std::ops::RangeInclusive<char>; 2] =
        ['\u{fff0}'..='\u{fff8}', '\u{e0000}'..='\u{e0fff}'];
    !c.is_control()
        && !matches!(c, '\u{2028}' | '\u{2029}')
        && !PRIVATE_OR_NOT.iter().any(|range| range.contains(&c))
}

wide_classes! {
    iswalnum = char::is_alphanumeric;
    iswalpha = char::is_alphabetic;
    iswblank = |c| c == '\t' || is_wide_space(c) && !matches!(c, '\n'..='\r' | '\u{2028}' | '\u{2029}');
    iswcntrl = |c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    iswdigit = |c| c.is_ascii_digit();
    iswgraph = |c| is_wide_print(c) && !is_wide_space(c);
    iswlower = char::is_lowercase;
    iswprint = is_wide_print;
    iswpunct = |c| is_wide_print(c) && !is_wide_space(c) && !c.is_alphanumeric();
    iswspace = is_wide_space;
    iswupper = char::is_uppercase;
    iswxdigit = |c| c.is_ascii_hexdigit();
}

/// The one character `c` maps to, or itself where that is several.
fn single(c: char, mut to: impl Iterator<Item = char>) -> wint_t {
    match (to.next(), to.next()) {
        (Some(to), None) => to as wint_t,
        _ => c as wint_t,
    }
}

pub unsafe extern "C" fn towlower(c: wint_t) -> wint_t {
    classified(c).map_or(c, |c| single(c, c.to_lowercase()))
}

pub unsafe extern "C" fn towupper(c: wint_t) -> wint_t {
    classified(c).map_or(c, |c| single(c, c.to_uppercase()))
}

/// How many columns a terminal gives `c`.
pub unsafe extern "C" fn wcwidth(c: wchar_t) -> c_int {
    let Some(c) = classified(c as wint_t) else {
        return -1;
    };
    match c {
        '\0' => 0,
        c if !is_wide_print(c) => -1,
        // Marks that sit on the character before them.
        '\u{300}'..='\u{36f}'
        | '\u{483}'..='\u{489}'
        | '\u{591}'..='\u{5bd}'
        | '\u{610}'..='\u{61a}'
        | '\u{64b}'..='\u{65f}'
        | '\u{1ab0}'..='\u{1aff}'
        | '\u{1dc0}'..='\u{1dff}'
        | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{20d0}'..='\u{20ff}'
        | '\u{fe00}'..='\u{fe0f}'
        | '\u{fe20}'..='\u{fe2f}'
        | '\u{feff}' => 0,
        // East Asian Wide and Fullwidth.
        '\u{1100}'..='\u{115f}'
        | '\u{2e80}'..='\u{303e}'
        | '\u{3041}'..='\u{33ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{a000}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe30}'..='\u{fe6f}'
        | '\u{ff00}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}'
        | '\u{1f300}'..='\u{1f64f}'
        | '\u{1f900}'..='\u{1f9ff}'
        | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 1,
    }
}

/// A character that has begun and not ended.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct mbstate_t {
    len: u32,
    bytes: [u8; 4],
}

const INVALID: size_t = !0;
const INCOMPLETE: size_t = !1;

/// How long the character that starts with `first` is.
fn encoded_len(first: u8) -> Option<usize> {
    match first {
        0..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

/// Whether some character starts with `bytes`.
fn may_continue(bytes: &[u8]) -> bool {
    match str::from_utf8(bytes) {
        Ok(_) => true,
        Err(error) => error.error_len().is_none(),
    }
}

pub unsafe extern "C" fn mbrtowc(
    out: *mut wchar_t,
    text: *const c_char,
    len: size_t,
    state: *mut mbstate_t,
) -> size_t {
    thread_local! {
        static OWN: Cell<mbstate_t> = const { Cell::new(mbstate_t { len: 0, bytes: [0; 4] }) };
    }
    let state = match state.is_null() {
        true => OWN.with(Cell::as_ptr),
        false => state,
    };
    // SAFETY: the caller's state or this thread's.
    let state = unsafe { &mut *state };
    if text.is_null() {
        // As if for an empty string: whether a character was left unfinished.
        return match std::mem::take(state).len {
            0 => 0,
            _ => returning(Err(EILSEQ), INVALID),
        };
    }
    let mut used = 0;
    let mut have = state.len as usize;
    let c = loop {
        if used == len {
            state.len = have as u32;
            return INCOMPLETE;
        }
        // SAFETY: one of the caller's `len` bytes.
        let byte = unsafe { *text.add(used) } as u8;
        used += 1;
        if !is_utf8() {
            break u32::from(byte);
        }
        state.bytes[have] = byte;
        have += 1;
        let whole = encoded_len(state.bytes[0]);
        if whole.is_none() || !may_continue(&state.bytes[..have]) {
            *state = mbstate_t::default();
            return returning(Err(EILSEQ), INVALID);
        }
        if whole == Some(have) {
            let decoded = str::from_utf8(&state.bytes[..have])
                .ok()
                .and_then(|text| text.chars().next());
            break decoded.map_or(0, u32::from);
        }
    };
    *state = mbstate_t::default();
    // SAFETY: the caller's object, or null.
    if let Some(out) = unsafe { out.as_mut() } {
        *out = c as wchar_t;
    }
    if c == 0 { 0 } else { used }
}

pub unsafe extern "C" fn mbrlen(text: *const c_char, len: size_t, state: *mut mbstate_t) -> size_t {
    thread_local! {
        static OWN: Cell<mbstate_t> = const { Cell::new(mbstate_t { len: 0, bytes: [0; 4] }) };
    }
    let state = match state.is_null() {
        true => OWN.with(Cell::as_ptr),
        false => state,
    };
    // SAFETY: the caller's string and state.
    unsafe { mbrtowc(std::ptr::null_mut(), text, len, state) }
}

pub unsafe extern "C" fn mbtowc(out: *mut wchar_t, text: *const c_char, len: size_t) -> c_int {
    if text.is_null() {
        // Neither encoding has shift states.
        return 0;
    }
    let mut state = mbstate_t::default();
    // SAFETY: the caller's string and object.
    match unsafe { mbrtowc(out, text, len, &mut state) } {
        INVALID | INCOMPLETE => returning(Err(EILSEQ), -1),
        used => used as c_int,
    }
}

/// `c` in this thread's encoding.
fn encode(c: wchar_t, out: &mut [u8; 4]) -> Option<usize> {
    if !is_utf8() {
        out[0] = u8::try_from(c).ok()?;
        return Some(1);
    }
    Some(char::from_u32(c as u32)?.encode_utf8(out).len())
}

pub unsafe extern "C" fn wcrtomb(out: *mut c_char, c: wchar_t, _: *mut mbstate_t) -> size_t {
    if out.is_null() {
        return 1;
    }
    let mut bytes = [0; 4];
    match encode(c, &mut bytes) {
        Some(len) => {
            // SAFETY: the caller's `MB_CUR_MAX` bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().cast(), out, len) };
            len
        }
        None => returning(Err(EILSEQ), INVALID),
    }
}

pub unsafe extern "C" fn wctomb(out: *mut c_char, c: wchar_t) -> c_int {
    if out.is_null() {
        return 0;
    }
    // SAFETY: the caller's buffer.
    unsafe { wcrtomb(out, c, std::ptr::null_mut()) as c_int }
}

pub unsafe extern "C" fn btowc(c: c_int) -> wint_t {
    match u8::try_from(c) {
        Ok(c) if c.is_ascii() || !is_utf8() => wint_t::from(c),
        _ => WEOF,
    }
}

pub unsafe extern "C" fn wctob(c: wint_t) -> c_int {
    let mut bytes = [0; 4];
    match encode(c as wchar_t, &mut bytes) {
        Some(1) => c_int::from(bytes[0]),
        _ => -1,
    }
}

pub unsafe extern "C" fn mbsnrtowcs(
    out: *mut wchar_t,
    text: *mut *const c_char,
    bytes: size_t,
    len: size_t,
    state: *mut mbstate_t,
) -> size_t {
    let mut own = mbstate_t::default();
    // SAFETY: the caller's string, buffer and state; the string is followed no further
    // than its NUL or `bytes`.
    unsafe {
        let state = state.as_mut().unwrap_or(&mut own);
        // Counting leaves the state as it was.
        let mut trial = *state;
        let state = if out.is_null() { &mut trial } else { state };
        let mut at = *text;
        let mut left = bytes;
        let mut count = 0;
        while (out.is_null() || count < len) && left > 0 {
            let mut c = 0;
            let used = mbrtowc(&mut c, at, left, state);
            match used {
                INVALID => {
                    if !out.is_null() {
                        *text = at;
                    }
                    return INVALID;
                }
                INCOMPLETE => {
                    at = at.add(left);
                    break;
                }
                _ => {}
            }
            if !out.is_null() {
                *out.add(count) = c;
            }
            if used == 0 {
                at = std::ptr::null();
                break;
            }
            at = at.add(used);
            left -= used;
            count += 1;
        }
        if !out.is_null() {
            *text = at;
        }
        count
    }
}

pub unsafe extern "C" fn mbsrtowcs(
    out: *mut wchar_t,
    text: *mut *const c_char,
    len: size_t,
    state: *mut mbstate_t,
) -> size_t {
    // SAFETY: the caller's objects; the string ends at its NUL.
    unsafe { mbsnrtowcs(out, text, usize::MAX, len, state) }
}

pub unsafe extern "C" fn wcsnrtombs(
    out: *mut c_char,
    text: *mut *const wchar_t,
    count: size_t,
    len: size_t,
    _: *mut mbstate_t,
) -> size_t {
    // SAFETY: the caller's string and buffer, followed no further than the string's NUL,
    // `count` or `len`.
    unsafe {
        let mut at = *text;
        let mut written = 0;
        for _ in 0..count {
            let c = *at;
            let mut bytes = [0; 4];
            let Some(used) = encode(c, &mut bytes) else {
                if !out.is_null() {
                    *text = at;
                }
                return returning(Err(EILSEQ), INVALID);
            };
            if !out.is_null() {
                if written + used > len {
                    break;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr().cast(), out.add(written), used);
            }
            if c == 0 {
                at = std::ptr::null();
                break;
            }
            written += used;
            at = at.add(1);
        }
        if !out.is_null() {
            *text = at;
        }
        written
    }
}

pub unsafe extern "C" fn __ctype_get_mb_cur_max() -> size_t {
    if is_utf8() { 6 } else { 1 }
}

pub unsafe extern "C" fn mbsinit(state: *const mbstate_t) -> c_int {
    // SAFETY: the caller's object, or null.
    c_int::from(unsafe { state.as_ref() }.is_none_or(|state| state.len == 0))
}

/// The fields of a time as `strptime` gathers them.
struct Reading {
    time: tm,
    /// The first two digits of the year, and whether the hour is after noon.
    century: Option<c_int>,
    after_noon: Option<bool>,
}

/// Reads `text` by `format`, and answers what is left of it.
fn read_time<'a>(reading: &mut Reading, text: &'a [u8], format: &[u8]) -> Option<&'a [u8]> {
    fn number(
        text: &mut &[u8],
        digits: usize,
        range: std::ops::RangeInclusive<c_int>,
    ) -> Option<c_int> {
        *text = text.trim_ascii_start();
        let len = text
            .iter()
            .take(digits)
            .take_while(|b| b.is_ascii_digit())
            .count();
        let value = str::from_utf8(&text[..len]).ok()?.parse().ok()?;
        *text = &text[len..];
        range.contains(&value).then_some(value)
    }
    /// A day or a month by its name or its first letters.
    fn name(text: &mut &[u8], long: &[&CStr], short: &[&CStr]) -> Option<c_int> {
        let starts = |name: &&CStr| {
            let name = name.to_bytes();
            text.get(..name.len())
                .is_some_and(|text| text.eq_ignore_ascii_case(name))
        };
        let (at, len) = long
            .iter()
            .position(starts)
            .map(|at| (at, long[at].count_bytes()))
            .or_else(|| {
                let at = short.iter().position(starts)?;
                Some((at, short[at].count_bytes()))
            })?;
        *text = &text[len..];
        Some(at as c_int)
    }
    let mut text = text;
    let mut format = format.iter().copied();
    while let Some(byte) = format.next() {
        if byte.is_ascii_whitespace() {
            text = text.trim_ascii_start();
            continue;
        }
        if byte != b'%' {
            text = text.strip_prefix(&[byte])?;
            continue;
        }
        let mut letter = format.next()?;
        while matches!(letter, b'E' | b'O' | b'-' | b'_' | b'0' | b'^' | b'#') {
            letter = format.next()?;
        }
        let time = &mut reading.time;
        match letter {
            b'%' => text = text.strip_prefix(b"%")?,
            b'n' | b't' => text = text.trim_ascii_start(),
            b'a' | b'A' => time.tm_wday = name(&mut text, &DAYS, &SHORT_DAYS)?,
            b'b' | b'B' | b'h' => time.tm_mon = name(&mut text, &MONTHS, &SHORT_MONTHS)?,
            b'C' => reading.century = Some(number(&mut text, 2, 0..=99)?),
            b'd' | b'e' => time.tm_mday = number(&mut text, 2, 1..=31)?,
            b'H' | b'k' => time.tm_hour = number(&mut text, 2, 0..=23)?,
            b'I' | b'l' => {
                time.tm_hour = number(&mut text, 2, 1..=12)? % 12;
                reading.after_noon.get_or_insert(false);
            }
            b'j' => time.tm_yday = number(&mut text, 3, 1..=366)? - 1,
            b'm' => time.tm_mon = number(&mut text, 2, 1..=12)? - 1,
            b'M' => time.tm_min = number(&mut text, 2, 0..=59)?,
            b'S' => time.tm_sec = number(&mut text, 2, 0..=60)?,
            b'u' => time.tm_wday = number(&mut text, 1, 1..=7)? % 7,
            b'w' => time.tm_wday = number(&mut text, 1, 0..=6)?,
            // Read, and like glibc's, not used.
            b'U' | b'W' => _ = number(&mut text, 2, 0..=53)?,
            b'V' => _ = number(&mut text, 2, 1..=53)?,
            b'y' => {
                let year = number(&mut text, 2, 0..=99)?;
                time.tm_year = if year < 69 { year + 100 } else { year };
            }
            b'Y' => time.tm_year = number(&mut text, 4, 0..=9999)? - 1900,
            b'p' | b'P' => {
                let half = name(&mut text, &[c"AM", c"PM"], &[])?;
                reading.after_noon = Some(half == 1);
            }
            b's' => {
                let digits = text.iter().take_while(|b| b.is_ascii_digit()).count();
                let seconds: time_t = str::from_utf8(&text[..digits]).ok()?.parse().ok()?;
                text = &text[digits..];
                // SAFETY: two objects of this frame.
                if unsafe { localtime_r(&seconds, time) }.is_null() {
                    return None;
                }
            }
            b'z' => {
                text = text.trim_ascii_start();
                if let Some(rest) = text.strip_prefix(b"Z") {
                    text = rest;
                    time.tm_gmtoff = 0;
                    continue;
                }
                let sign = match text.split_off_first()? {
                    b'+' => 1,
                    b'-' => -1,
                    _ => return None,
                };
                let hours = number(&mut text, 2, 0..=14)?;
                text = text.strip_prefix(b":").unwrap_or(text);
                let minutes = match text.first().is_some_and(u8::is_ascii_digit) {
                    true => number(&mut text, 2, 0..=59)?,
                    false => 0,
                };
                time.tm_gmtoff = c_long::from(sign * (hours * 60 + minutes) * 60);
            }
            // The name is not one this could tell from another word.
            b'Z' => {
                let len = text.iter().take_while(|b| b.is_ascii_alphabetic()).count();
                text = &text[len..];
            }
            b'c' => text = read_time(reading, text, b"%a %b %e %H:%M:%S %Y")?,
            b'D' | b'x' => text = read_time(reading, text, b"%m/%d/%y")?,
            b'F' => text = read_time(reading, text, b"%Y-%m-%d")?,
            b'r' => text = read_time(reading, text, b"%I:%M:%S %p")?,
            b'R' => text = read_time(reading, text, b"%H:%M")?,
            b'T' | b'X' => text = read_time(reading, text, b"%H:%M:%S")?,
            _ => return None,
        }
    }
    Some(text)
}

pub unsafe extern "C" fn strptime(
    text: *const c_char,
    format: *const c_char,
    out: *mut tm,
) -> *mut c_char {
    // SAFETY: the caller's strings and object, whose fields the text leaves out stay.
    unsafe {
        let whole = CStr::from_ptr(text).to_bytes();
        let mut reading = Reading {
            time: *out,
            century: None,
            after_noon: None,
        };
        let Some(rest) = read_time(&mut reading, whole, CStr::from_ptr(format).to_bytes()) else {
            return std::ptr::null_mut();
        };
        let mut time = reading.time;
        if reading.after_noon == Some(true) {
            time.tm_hour = time.tm_hour % 12 + 12;
        }
        if let Some(century) = reading.century {
            time.tm_year = (century - 19) * 100 + time.tm_year.rem_euclid(100);
        }
        // What the date implies, once there is one.
        if time.tm_mday > 0 {
            let mut date = tm {
                tm_sec: 0,
                tm_min: 0,
                tm_hour: 0,
                ..time
            };
            timegm(&mut date);
            time.tm_wday = date.tm_wday;
            time.tm_yday = date.tm_yday;
        }
        *out = time;
        text.add(whole.len() - rest.len()).cast_mut()
    }
}
