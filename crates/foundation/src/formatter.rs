#![allow(non_snake_case)]

use std::ffi::c_void;

use corefoundation::base::{CFIndex, CFTypeRef};
use objc::class::Class;
use objc::object::Id;

/// The shape each formatter here shares: the object, and its settings.
#[repr(C)]
struct Body<T> {
    isa: *const Class,
    contents: *mut T,
}

/// Register a class whose instances are a [`Body<T>`], with a `-dealloc` that
/// gives the contents back.
fn register<T: 'static>(name: &'static std::ffi::CStr) -> &'static Class {
    let base = corefoundation::base::abstract_class(name, None);
    corefoundation::base::note_type_class(base);
    let concrete = corefoundation::base::register(
        // `__NSCF` + the name, which is how every toll-free class in this tree
        // spells the concrete half of the pair.
        leaked_concrete_name(name),
        Some(base),
        size_of::<Body<T>>(),
        false,
    );
    unsafe extern "C" fn dealloc<T>(receiver: Id, _sel: objc::sel::Sel) {
        // SAFETY: `-dealloc` is reached with the last reference gone, and the
        // receiver is a `Body<T>` whose `contents` came from `Box::into_raw`.
        unsafe {
            let body = receiver as *mut Body<T>;
            if !(*body).contents.is_null() {
                drop(Box::from_raw((*body).contents));
                (*body).contents = std::ptr::null_mut();
            }
            objc::arc::finalize(receiver);
        }
    }
    concrete.replace_method(
        objc::sel::get("dealloc"),
        dealloc::<T> as *const c_void,
        c"v16@0:8",
    );
    concrete
}

/// `NSFoo` -> `__NSCFFoo`, as a name that lives for the process.
///
/// Leaked because [`corefoundation::base::register`] takes a name it keeps: the
/// class table holds the pointer for as long as the class, which is forever.
fn leaked_concrete_name(name: &std::ffi::CStr) -> &'static std::ffi::CStr {
    let text = format!("__NSCF{}", name.to_string_lossy().trim_start_matches("NS"));
    Box::leak(
        std::ffi::CString::new(text)
            .expect("a class name with no NUL")
            .into_boxed_c_str(),
    )
}

/// Allocate an instance of `class` holding `contents`.
fn make<T>(class: &'static Class, contents: T) -> CFTypeRef {
    // SAFETY: `Body<T>` begins with `isa` and is the layout `class` was
    // registered with.
    let body: *mut Body<T> = unsafe { corefoundation::base::allocate(class) };
    if body.is_null() {
        return std::ptr::null();
    }
    // SAFETY: a live instance whose second word is ours to fill in.
    unsafe { (*body).contents = Box::into_raw(Box::new(contents)) };
    body as CFTypeRef
}

/// The settings of `object`, if it is an instance of `class`.
///
/// # Safety
///
/// `object` must be null or an object this runtime allocated.
unsafe fn contents<'a, T>(object: CFTypeRef, class: &'static Class) -> Option<&'a mut T> {
    if !unsafe { corefoundation::base::is_kind_of(object, class) } {
        return None;
    }
    // SAFETY: an instance of `class`, whose layout is `Body<T>`.
    unsafe {
        let body = object as *mut Body<T>;
        (!(*body).contents.is_null()).then(|| &mut *(*body).contents)
    }
}

//
// Number formatting
//

/// `CFNumberFormatterStyle`. Apple's values, because a caller passes one in.
mod number_style {
    pub const NONE: i32 = 0;
    pub const DECIMAL: i32 = 1;
    pub const CURRENCY: i32 = 2;
    pub const PERCENT: i32 = 3;
    pub const SCIENTIFIC: i32 = 4;
    pub const CURRENCY_ISO_CODE: i32 = 8;
    pub const CURRENCY_PLURAL: i32 = 9;
    pub const CURRENCY_ACCOUNTING: i32 = 10;
}

#[derive(Default)]
struct NumberFormat {
    style: i32,
    /// What [`cf::CFNumberFormatterSetProperty`] was told to use, which a caller
    /// formatting a price in another currency than the locale's sets.
    currency_symbol: Option<String>,
    /// What the Objective-C setters changed from the style's defaults.
    settings: Settings,
}

/// `NSNumberFormatter`'s own properties, each `None` until set so the
/// style's default shows through.
#[derive(Default)]
struct Settings {
    maximum_fraction_digits: Option<usize>,
    minimum_fraction_digits: Option<usize>,
    uses_grouping_separator: Option<bool>,
    grouping_size: Option<usize>,
    decimal_separator: Option<String>,
    grouping_separator: Option<String>,
    generates_decimal_numbers: bool,
}

impl NumberFormat {
    fn is_currency(&self) -> bool {
        use number_style as s;
        matches!(
            self.style,
            s::CURRENCY | s::CURRENCY_ISO_CODE | s::CURRENCY_PLURAL | s::CURRENCY_ACCOUNTING
        )
    }

    /// `value`, as this formatter's style writes it.
    fn format(&self, value: f64, integral: bool) -> String {
        use number_style as s;
        match self.style {
            // Scientific is the one style whose shape is not "digits with
            // separators", so it is written straight out.
            s::SCIENTIFIC => format!("{value:E}"),
            s::PERCENT => format!("{}%", grouped(value * 100.0, Some(0))),
            _ if self.is_currency() => {
                let symbol = self.currency_symbol.as_deref().unwrap_or("$");
                let amount = grouped(value.abs(), Some(2));
                match value < 0.0 {
                    // Apple writes a negative price as `-$1.23`, and accounting
                    // style as `($1.23)`.
                    true if self.style == s::CURRENCY_ACCOUNTING => {
                        format!("({symbol}{amount})")
                    }
                    true => format!("-{symbol}{amount}"),
                    false => format!("{symbol}{amount}"),
                }
            }
            // `NoStyle` is the unadorned number - no grouping separator, which
            // is what makes it the style a caller uses to ask "what is the digit
            // zero in this locale".
            s::NONE => match integral {
                true => format!("{}", value as i64),
                false => trimmed(value),
            },
            // Decimal, and anything this tree does not distinguish from it.
            s::DECIMAL => match integral {
                true => grouped(value, Some(0)),
                false => grouped(value, None),
            },
            _ => match integral {
                true => grouped(value, Some(0)),
                false => grouped(value, None),
            },
        }
    }
}

impl NumberFormat {
    /// The decimal separator this formatter writes.
    fn decimal_separator(&self) -> &str {
        self.settings.decimal_separator.as_deref().unwrap_or(".")
    }

    fn grouping_separator(&self) -> &str {
        self.settings.grouping_separator.as_deref().unwrap_or(",")
    }

    fn grouping_size(&self) -> usize {
        self.settings.grouping_size.unwrap_or(3)
    }

    fn maximum_fraction_digits(&self) -> usize {
        let default = match self.style {
            number_style::DECIMAL => 3,
            _ => 0,
        };
        self.settings.maximum_fraction_digits.unwrap_or(default)
    }

    fn minimum_fraction_digits(&self) -> usize {
        self.settings.minimum_fraction_digits.unwrap_or(0)
    }

    /// Whether the Objective-C settings shape the digits, which they do for
    /// the plain and decimal styles; the others keep [`NumberFormat::format`].
    fn digit_style(&self) -> bool {
        matches!(self.style, number_style::NONE | number_style::DECIMAL)
    }

    /// `value` as the CF entry points write it, which honour the same digit
    /// settings as `-stringFromNumber:`.
    fn format_value(&self, value: f64, integral: bool) -> String {
        match self.digit_style() {
            true => self.format_decimal(&crate::decimal::Decimal::from_f64(value)),
            false => self.format(value, integral),
        }
    }

    /// `-stringFromNumber:` for the plain and decimal styles: `value` rounded
    /// half-even to the maximum fraction digits, padded to the minimum, and
    /// grouped when grouping is on - the defaults being the style's, as
    /// `NSNumberFormatter` documents them.
    fn format_decimal(&self, value: &crate::decimal::Decimal) -> String {
        use crate::decimal::Rounding;
        if value.is_nan() {
            return "NaN".to_string();
        }
        let decimal = self.style == number_style::DECIMAL;
        let settings = &self.settings;
        let maximum = self.maximum_fraction_digits();
        let minimum = self.minimum_fraction_digits().min(maximum);
        let grouping = settings.uses_grouping_separator.unwrap_or(decimal);
        let size = self.grouping_size();
        let scale = i16::try_from(maximum).unwrap_or(i16::MAX - 1);
        let text = value.round(scale, Rounding::Bankers).to_string_with(".");
        let (sign, digits) = match text.strip_prefix('-') {
            Some(rest) => ("-", rest),
            None => ("", text.as_str()),
        };
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        let mut fraction = fraction.to_string();
        while fraction.len() < minimum {
            fraction.push('0');
        }
        let mut out = String::from(sign);
        for (seen, ch) in whole.chars().enumerate() {
            if grouping && size > 0 && seen > 0 && (whole.len() - seen) % size == 0 {
                out.push_str(self.grouping_separator());
            }
            out.push(ch);
        }
        if !fraction.is_empty() {
            out.push_str(self.decimal_separator());
            out.push_str(&fraction);
        }
        out
    }
}

/// `value` with `,` every three integer digits, to `fraction` decimal places -
/// or to as many as it takes when `fraction` is `None`.
fn grouped(value: f64, fraction: Option<usize>) -> String {
    let plain = match fraction {
        Some(places) => format!("{:.*}", places, value),
        None => trimmed(value),
    };
    let (sign, digits) = match plain.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", plain.as_str()),
    };
    let (whole, rest) = match digits.split_once('.') {
        Some((whole, rest)) => (whole, Some(rest)),
        None => (digits, None),
    };
    let mut out = String::with_capacity(plain.len() + whole.len() / 3 + 1);
    out.push_str(sign);
    for (seen, ch) in whole.chars().enumerate() {
        if seen > 0 && (whole.len() - seen) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if let Some(rest) = rest {
        out.push('.');
        out.push_str(rest);
    }
    out
}

/// A float with no trailing zeroes and no exponent, which is how a formatter
/// with no fraction-digit setting writes one.
fn trimmed(value: f64) -> String {
    let text = format!("{value}");
    match text.contains('e') || text.contains('E') {
        // Rust's shortest form goes exponential for very large and very small
        // magnitudes; a number formatter does not.
        true => format!("{value:.6}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string(),
        false => text,
    }
}

//
// Date formatting
//

/// `CFDateFormatterStyle`. Apple's values.
mod date_style {
    pub const NONE: i32 = 0;
    pub const SHORT: i32 = 1;
    pub const MEDIUM: i32 = 2;
    pub const LONG: i32 = 3;
    pub const FULL: i32 = 4;
}

struct DateFormat {
    date: i32,
    time: i32,
    /// `-setDateFormat:`, which wins over the two styles once set.
    pattern: Option<String>,
    /// Retained, or null for this machine's zone.
    timezone: CFTypeRef,
    /// `-setCalendar:`, retained, or null. Only Gregorian calendars are made,
    /// so it changes no field.
    calendar: CFTypeRef,
}

impl Drop for DateFormat {
    fn drop(&mut self) {
        objc::arc::release(self.timezone as Id);
        objc::arc::release(self.calendar as Id);
    }
}

/// The English month names, long then abbreviated.
pub(crate) const MONTHS: [(&str, &str); 12] = [
    ("January", "Jan"),
    ("February", "Feb"),
    ("March", "Mar"),
    ("April", "Apr"),
    ("May", "May"),
    ("June", "Jun"),
    ("July", "Jul"),
    ("August", "Aug"),
    ("September", "Sep"),
    ("October", "Oct"),
    ("November", "Nov"),
    ("December", "Dec"),
];

/// The English weekday names, long then abbreviated, **from Sunday**.
///
/// Sunday first because that is the order a `CFDateFormatter` weekday array is
/// in, and a caller indexes it with a weekday number where Sunday is 1.
pub(crate) const WEEKDAYS: [(&str, &str); 7] = [
    ("Sunday", "Sun"),
    ("Monday", "Mon"),
    ("Tuesday", "Tue"),
    ("Wednesday", "Wed"),
    ("Thursday", "Thu"),
    ("Friday", "Fri"),
    ("Saturday", "Sat"),
];

impl DateFormat {
    fn styled(date: i32, time: i32) -> DateFormat {
        DateFormat {
            date,
            time,
            pattern: None,
            timezone: std::ptr::null(),
            calendar: std::ptr::null(),
        }
    }

    /// The Unicode `LDML` pattern this pair of styles means, which is what
    /// `CFDateFormatterGetFormat` answers with.
    fn pattern(&self) -> String {
        let date = match self.date {
            date_style::SHORT => "M/d/yy",
            date_style::MEDIUM => "MMM d, y",
            date_style::LONG => "MMMM d, y",
            date_style::FULL => "EEEE, MMMM d, y",
            date_style::NONE => "",
            // A style this tree does not know is treated as none, for the reason
            // the module note gives: a caller gets no date part rather than one
            // written in a shape that was guessed at.
            _ => "",
        };
        let time = match self.time {
            date_style::SHORT => "h:mm a",
            date_style::MEDIUM => "h:mm:ss a",
            date_style::LONG => "h:mm:ss a z",
            date_style::FULL => "h:mm:ss a zzzz",
            // As above: no time part.
            _ => "",
        };
        match (date.is_empty(), time.is_empty()) {
            (false, false) => format!("{date}, {time}"),
            (false, true) => date.to_string(),
            (true, false) => time.to_string(),
            (true, true) => String::new(),
        }
    }

    /// `when`, a Unix timestamp, written out in this pair of styles.
    fn format(&self, when: f64) -> String {
        let tm = civil(when);
        let (month_long, month_short) = MONTHS[(tm.tm_mon as usize).min(11)];
        let (day_long, _) = WEEKDAYS[(tm.tm_wday as usize).min(6)];
        let year = tm.tm_year + 1900;
        let date = match self.date {
            date_style::SHORT => format!("{}/{}/{:02}", tm.tm_mon + 1, tm.tm_mday, year % 100),
            date_style::MEDIUM => format!("{month_short} {}, {year}", tm.tm_mday),
            date_style::LONG => format!("{month_long} {}, {year}", tm.tm_mday),
            date_style::FULL => format!("{day_long}, {month_long} {}, {year}", tm.tm_mday),
            date_style::NONE => String::new(),
            // As in `pattern`: an unknown style is none.
            _ => String::new(),
        };
        // Twelve-hour, because every English style is: midnight is `12 AM` and
        // noon is `12 PM`, not `0` and `12`.
        let hour = match tm.tm_hour % 12 {
            0 => 12,
            other => other,
        };
        let half = match tm.tm_hour < 12 {
            true => "AM",
            false => "PM",
        };
        let time = match self.time {
            date_style::SHORT => format!("{hour}:{:02} {half}", tm.tm_min),
            date_style::MEDIUM | date_style::LONG | date_style::FULL => {
                format!("{hour}:{:02}:{:02} {half}", tm.tm_min, tm.tm_sec)
            }
            // As above: no time part.
            _ => String::new(),
        };
        match (date.is_empty(), time.is_empty()) {
            (false, false) => format!("{date} at {time}"),
            (false, true) => date,
            (true, false) => time,
            (true, true) => String::new(),
        }
    }
}

/// A Unix timestamp as local civil time.
///
/// `localtime_r` rather than arithmetic here, because it is the call that knows
/// this host's time zone and its daylight-saving rules - the same answer the
/// guest's own `localtime` would give it.
fn civil(when: f64) -> libc::tm {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let seconds = when as _;
    // SAFETY: a live `time_t` and a live `tm` for the call to fill in.
    unsafe { libc::localtime_r(&seconds, &mut tm) };
    tm
}

/// `when`, a Unix timestamp, written out in an LDML pattern such as
/// `yyyy-MM-dd_HH:mm:ss.SSS`, with `offset` seconds east of UTC.
///
/// The fields are the English ones, as for the styles. A pattern letter this
/// does not know is named and written as itself rather than guessed at.
fn render_pattern(pattern: &str, when: f64, offset: i64) -> String {
    let whole = when.floor();
    let seconds = whole as i64 + offset;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let time = seconds as libc::time_t;
    // SAFETY: a live `time_t` and a live `tm` for the call to fill in.
    unsafe { libc::gmtime_r(&time, &mut tm) };
    let fraction = when - whole;
    let year = tm.tm_year + 1900;
    let hour12 = match tm.tm_hour % 12 {
        0 => 12,
        other => other,
    };

    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c == '\'' {
            // `''` is a quote; otherwise everything up to the next quote is literal.
            if chars.get(at + 1) == Some(&'\'') {
                out.push('\'');
                at += 2;
                continue;
            }
            at += 1;
            while at < chars.len() {
                if chars[at] == '\'' {
                    if chars.get(at + 1) == Some(&'\'') {
                        out.push('\'');
                        at += 2;
                        continue;
                    }
                    break;
                }
                out.push(chars[at]);
                at += 1;
            }
            at += 1;
            continue;
        }
        if !c.is_ascii_alphabetic() {
            out.push(c);
            at += 1;
            continue;
        }
        let run = chars[at..].iter().take_while(|next| **next == c).count();
        at += run;
        let number = |value: i64| format!("{value:0run$}");
        let text = match c {
            'G' => "AD".to_string(),
            'y' | 'u' => match run {
                2 => format!("{:02}", year.rem_euclid(100)),
                _ => number(year.into()),
            },
            'M' | 'L' => {
                let (long, short) = MONTHS[(tm.tm_mon as usize).min(11)];
                match run {
                    1 | 2 => number((tm.tm_mon + 1).into()),
                    3 => short.to_string(),
                    _ => long.to_string(),
                }
            }
            'd' => number(tm.tm_mday.into()),
            'D' => number((tm.tm_yday + 1).into()),
            'E' => {
                let (long, short) = WEEKDAYS[(tm.tm_wday as usize).min(6)];
                match run {
                    4 => long.to_string(),
                    _ => short.to_string(),
                }
            }
            'a' => match tm.tm_hour < 12 {
                true => "AM".to_string(),
                false => "PM".to_string(),
            },
            'H' => number(tm.tm_hour.into()),
            'k' => number(match tm.tm_hour {
                0 => 24,
                other => other.into(),
            }),
            'h' => number(hour12.into()),
            'K' => number((tm.tm_hour % 12).into()),
            'm' => number(tm.tm_min.into()),
            's' => number(tm.tm_sec.into()),
            // Fractional seconds: truncated to the digits asked for, as ICU does.
            'S' => {
                let digits = run.min(9) as u32;
                let scaled = (fraction * 10f64.powi(digits as i32)).floor() as i64;
                let mut text = format!("{scaled:0width$}", width = digits as usize);
                text.extend(std::iter::repeat_n('0', run - digits as usize));
                text
            }
            'Z' | 'x' | 'X' => {
                let sign = if offset < 0 { '-' } else { '+' };
                let (hours, minutes) = (offset.abs() / 3600, offset.abs() % 3600 / 60);
                match (c, run) {
                    ('X', _) if offset == 0 => "Z".to_string(),
                    ('Z', 4) => format!("GMT{sign}{hours:02}:{minutes:02}"),
                    ('Z', 5) | (_, 3) | (_, 5) => format!("{sign}{hours:02}:{minutes:02}"),
                    _ => format!("{sign}{hours:02}{minutes:02}"),
                }
            }
            _ => {
                eprintln!(
                    "rosemary: foundation: NSDateFormatter does not know the pattern letter \
                     {c:?} in {pattern:?}; writing it as itself"
                );
                std::iter::repeat_n(c, run).collect()
            }
        };
        out.push_str(&text);
    }
    out
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = of_era * 365 + of_era / 4 - of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The proleptic Gregorian `(year, month, day)` of a day since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days - era * 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36524 - of_era / 146_096) / 365;
    let day_of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    days_from_civil(year + month / 12, month % 12 + 1, 1) - days_from_civil(year, month, 1)
}

/// The fields a pattern read out of a string.
#[derive(Default)]
struct Parsed {
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    hour: i64,
    minute: i64,
    second: i64,
    fraction: f64,
    /// `Some(true)` for PM, from an `a` field.
    pm: Option<bool>,
    twelve_hour: bool,
    /// Seconds east of UTC, from a zone field.
    offset: Option<i64>,
}

/// `text` read through an LDML pattern, or `None` when it does not match it
/// exactly - which is when `-dateFromString:` answers nil.
///
/// Numeric fields, month names, the day period and numeric zone offsets are
/// read. A pattern letter outside those is named and the parse refused, rather
/// than the field skipped and a different date answered.
fn parse_pattern(pattern: &str, text: &str) -> Option<Parsed> {
    parse_pattern_prefix(pattern, text)
        .filter(|(_, read)| *read == text.chars().count())
        .map(|(parsed, _)| parsed)
}

/// [`parse_pattern`] over as much of the start of `text` as the pattern
/// reads, and how many characters that was.
fn parse_pattern_prefix(pattern: &str, text: &str) -> Option<(Parsed, usize)> {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut parsed = Parsed::default();
    let (mut at, mut read) = (0, 0);
    let digits = |read: &mut usize, most: usize| -> Option<i64> {
        let start = *read;
        while *read < text.len() && *read - start < most && text[*read].is_ascii_digit() {
            *read += 1;
        }
        (*read > start).then(|| text[start..*read].iter().collect::<String>().parse().ok())?
    };
    while at < pattern.len() {
        let c = pattern[at];
        if c == '\'' {
            // `''` is a quote; otherwise everything up to the next quote is literal.
            at += 1;
            if pattern.get(at) == Some(&'\'') {
                (text.get(read) == Some(&'\'')).then_some(())?;
                read += 1;
                at += 1;
                continue;
            }
            while at < pattern.len() && pattern[at] != '\'' {
                (text.get(read) == Some(&pattern[at])).then_some(())?;
                read += 1;
                at += 1;
            }
            at += 1;
            continue;
        }
        if !c.is_ascii_alphabetic() {
            (text.get(read) == Some(&c)).then_some(())?;
            read += 1;
            at += 1;
            continue;
        }
        let run = pattern[at..].iter().take_while(|next| **next == c).count();
        at += run;
        // A field run against the next one has no separator to stop at, so it
        // takes its own width; otherwise it takes every digit there is.
        let abutting = pattern
            .get(at)
            .is_some_and(|next| next.is_ascii_alphabetic());
        let width = |natural: usize| match abutting {
            true => run.max(natural),
            false => usize::MAX,
        };
        match c {
            'y' | 'u' => {
                let year = digits(&mut read, width(4))?;
                parsed.year = Some(match run {
                    2 => 2000 + year,
                    _ => year,
                });
            }
            'M' | 'L' if run <= 2 => parsed.month = Some(digits(&mut read, width(2))?),
            'M' | 'L' => {
                let rest: String = text[read..].iter().collect();
                let (index, length) =
                    MONTHS.iter().enumerate().find_map(|(i, (long, short))| {
                        let name = if run == 3 { short } else { long };
                        rest.starts_with(name).then_some((i, name.chars().count()))
                    })?;
                parsed.month = Some(index as i64 + 1);
                read += length;
            }
            'd' => parsed.day = Some(digits(&mut read, width(2))?),
            'H' => parsed.hour = digits(&mut read, width(2))?,
            'h' => {
                parsed.hour = digits(&mut read, width(2))? % 12;
                parsed.twelve_hour = true;
            }
            'm' => parsed.minute = digits(&mut read, width(2))?,
            's' => parsed.second = digits(&mut read, width(2))?,
            'S' => {
                let start = read;
                let value = digits(&mut read, width(run))?;
                parsed.fraction = value as f64 / 10f64.powi((read - start) as i32);
            }
            'a' => {
                let rest: String = text[read..].iter().take(2).collect();
                parsed.pm = Some(match rest.as_str() {
                    "AM" => false,
                    "PM" => true,
                    _ => return None,
                });
                read += 2;
            }
            'Z' | 'x' | 'X' => {
                // `X` and five `Z`s write a zero offset as `Z`.
                if (c == 'X' || (c == 'Z' && run == 5)) && text.get(read) == Some(&'Z') {
                    parsed.offset = Some(0);
                    read += 1;
                    continue;
                }
                let sign = match text.get(read) {
                    Some('+') => 1,
                    Some('-') => -1,
                    _ => return None,
                };
                read += 1;
                let hours = digits(&mut read, 2)?;
                if text.get(read) == Some(&':') {
                    read += 1;
                }
                let minutes = match text.get(read).is_some_and(char::is_ascii_digit) {
                    true => digits(&mut read, 2)?,
                    false => 0,
                };
                parsed.offset = Some(sign * (hours * 3600 + minutes * 60));
            }
            other => {
                eprintln!(
                    "rosemary: foundation: -dateFromString: cannot read the pattern letter \
                     {other:?}, so the date is not parsed"
                );
                return None;
            }
        }
    }
    Some((parsed, read))
}

/// The Unix timestamp `parsed` names, its wall-clock fields read in
/// `timezone` unless it carried an offset of its own.
///
/// # Safety
///
/// `timezone` is null or a time zone.
unsafe fn compose(parsed: &Parsed, timezone: CFTypeRef) -> Option<f64> {
    let year = parsed.year.unwrap_or(1970);
    let month = parsed.month.unwrap_or(1);
    let day = parsed.day.unwrap_or(1);
    let hour = match parsed.pm == Some(true) && parsed.hour < 12 {
        true => parsed.hour + 12,
        false => parsed.hour,
    };
    let valid = (1..=12).contains(&month)
        && (1..=days_in_month(year, month)).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&parsed.minute)
        && (0..60).contains(&parsed.second);
    if !valid {
        return None;
    }
    let wall = (days_from_civil(year, month, day) * 86_400
        + hour * 3600
        + parsed.minute * 60
        + parsed.second) as f64
        + parsed.fraction;
    let offset = match parsed.offset {
        Some(offset) => offset,
        // The zone's offset where that wall time falls, asked twice so a wall
        // time across a change from the first guess still lands right.
        // SAFETY: the caller's guarantee.
        None => unsafe {
            let first = offset_at(timezone, wall);
            offset_at(timezone, wall - first as f64)
        },
    };
    Some(wall - offset as f64)
}

/// Seconds east of UTC at `when` in `timezone`, null being this machine's zone.
///
/// # Safety
///
/// `timezone` is null or a time zone.
unsafe fn offset_at(timezone: CFTypeRef, when: f64) -> i64 {
    if timezone.is_null() {
        return civil(when).tm_gmtoff as i64;
    }
    // SAFETY: a time zone; the conversion is to CoreFoundation's epoch.
    unsafe { corefoundation::calendar::offset_seconds(timezone, when - 978_307_200.0) }.unwrap_or(0)
}

mod objc_api {
    use objc::object::Id;
    use objc::sel::Sel;

    use super::{CFTypeRef, DateFormat, contents, date_class, make};
    use crate::geometry::NSRange;

    /// `NSFormattingError`, in `NSCocoaErrorDomain`.
    const FORMATTING_ERROR: i64 = 2048;

    /// # Safety
    ///
    /// `object` is null or an object this runtime allocated.
    unsafe fn format<'a>(object: Id) -> Option<&'a mut DateFormat> {
        unsafe { contents::<DateFormat>(object as CFTypeRef, date_class()) }
    }

    fn autoreleased(text: &str) -> Id {
        let string = crate::string::from_str(text);
        // SAFETY: a fresh string.
        unsafe { corefoundation::api::CFAutorelease(string as CFTypeRef) as Id }
    }

    /// `-init` on the placeholder `+alloc` made from the abstract class, which
    /// has no room for settings: the concrete formatter replaces it, as the
    /// collection clusters do.
    unsafe extern "C" fn init(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: an object this runtime allocated.
        if unsafe { format(receiver) }.is_some() {
            return receiver;
        }
        objc::arc::release(receiver);
        make(date_class(), DateFormat::styled(0, 0)) as Id
    }

    unsafe extern "C" fn set_date_format(receiver: Id, _sel: Sel, pattern: Id) {
        // SAFETY: a formatter, and a string or nil.
        if let Some(format) = unsafe { format(receiver) } {
            format.pattern = (!pattern.is_null()).then(|| {
                String::from_utf8_lossy(&unsafe { crate::string::bytes(pattern) }).into_owned()
            });
        }
    }

    unsafe extern "C" fn date_format(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: a formatter.
        match unsafe { format(receiver) } {
            Some(format) => {
                autoreleased(&format.pattern.clone().unwrap_or_else(|| format.pattern()))
            }
            None => std::ptr::null_mut(),
        }
    }

    unsafe extern "C" fn set_time_zone(receiver: Id, _sel: Sel, timezone: Id) {
        // SAFETY: a formatter.
        if let Some(format) = unsafe { format(receiver) } {
            let old = std::mem::replace(
                &mut format.timezone,
                objc::arc::retain(timezone) as CFTypeRef,
            );
            objc::arc::release(old as Id);
        }
    }

    unsafe extern "C" fn time_zone(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: a formatter.
        unsafe { format(receiver) }.map_or(std::ptr::null_mut(), |format| format.timezone as Id)
    }

    unsafe extern "C" fn set_date_style(receiver: Id, _sel: Sel, style: usize) {
        // SAFETY: a formatter.
        if let Some(format) = unsafe { format(receiver) } {
            format.date = style as i32;
        }
    }

    unsafe extern "C" fn date_style(receiver: Id, _sel: Sel) -> usize {
        // SAFETY: a formatter.
        unsafe { format(receiver) }.map_or(0, |format| format.date as usize)
    }

    unsafe extern "C" fn set_time_style(receiver: Id, _sel: Sel, style: usize) {
        // SAFETY: a formatter.
        if let Some(format) = unsafe { format(receiver) } {
            format.time = style as i32;
        }
    }

    unsafe extern "C" fn time_style(receiver: Id, _sel: Sel) -> usize {
        // SAFETY: a formatter.
        unsafe { format(receiver) }.map_or(0, |format| format.time as usize)
    }

    /// `-setLocale:`. Every field here is written the English way already; see
    /// the module note.
    unsafe extern "C" fn set_locale(_receiver: Id, _sel: Sel, _locale: Id) {}

    unsafe extern "C" fn set_calendar(receiver: Id, _sel: Sel, calendar: Id) {
        // SAFETY: a formatter.
        if let Some(format) = unsafe { format(receiver) } {
            let old = std::mem::replace(
                &mut format.calendar,
                objc::arc::retain(calendar) as CFTypeRef,
            );
            objc::arc::release(old as Id);
        }
    }

    unsafe extern "C" fn calendar(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: a formatter.
        unsafe { format(receiver) }.map_or(std::ptr::null_mut(), |format| format.calendar as Id)
    }

    /// `-dateFromString:`, read through the format the formatter was given.
    ///
    /// FIXME (ACCURACY): a formatter with only date and time styles parses
    /// nothing, where Apple reads the styled form back.
    unsafe extern "C" fn date_from_string(receiver: Id, _sel: Sel, string: Id) -> Id {
        // SAFETY: a formatter, and a string or nil.
        let (Some(format), false) = (unsafe { format(receiver) }, string.is_null()) else {
            return std::ptr::null_mut();
        };
        let Some(pattern) = &format.pattern else {
            return std::ptr::null_mut();
        };
        let text = String::from_utf8_lossy(&unsafe { crate::string::bytes(string) }).into_owned();
        // SAFETY: the zone this formatter retained, or null.
        super::parse_pattern(pattern, &text)
            .and_then(|parsed| unsafe { super::compose(&parsed, format.timezone) })
            .map_or(std::ptr::null_mut(), crate::timer::date_since_1970)
    }

    /// `-getObjectValue:forString:range:error:`: a date read from the start of
    /// `range` of `string`, and the range shrunk to what was read.
    unsafe extern "C" fn get_object_value_for_string_range(
        receiver: Id,
        _sel: Sel,
        object: *mut Id,
        string: Id,
        range: *mut NSRange,
        error: *mut Id,
    ) -> u8 {
        // SAFETY: a formatter, and a string or nil.
        let parsed = match (unsafe { format(receiver) }, string.is_null()) {
            (Some(format), false) => format
                .pattern
                .clone()
                .map(|pattern| (pattern, format.timezone)),
            _ => None,
        };
        let units: Vec<u16> = String::from_utf8_lossy(&unsafe { crate::string::bytes(string) })
            .encode_utf16()
            .collect();
        // SAFETY: the caller's range, or null for the whole string.
        let (location, length) = match unsafe { range.as_ref() } {
            Some(r) => (r.location.min(units.len()), r.length),
            None => (0, units.len()),
        };
        let end = location.saturating_add(length).min(units.len());
        let text = String::from_utf16_lossy(&units[location..end]);
        let date = parsed.and_then(|(pattern, timezone)| {
            let (fields, read) = super::parse_pattern_prefix(&pattern, &text)?;
            // SAFETY: the zone this formatter retained, or null.
            let when = unsafe { super::compose(&fields, timezone) }?;
            let used: usize = text.chars().take(read).map(char::len_utf16).sum();
            Some((crate::timer::date_since_1970(when), used))
        });
        match date {
            Some((date, used)) => {
                // SAFETY: the caller's out-pointers, each null or writable.
                unsafe {
                    if let Some(out) = object.as_mut() {
                        *out = date;
                    }
                    if let Some(r) = range.as_mut() {
                        *r = NSRange {
                            location,
                            length: used,
                        };
                    }
                }
                1
            }
            None => {
                // SAFETY: as above.
                if let Some(out) = unsafe { error.as_mut() } {
                    *out = crate::error::make(
                        "NSCocoaErrorDomain",
                        FORMATTING_ERROR,
                        "The value is invalid.",
                    );
                }
                0
            }
        }
    }

    unsafe extern "C" fn string_from_date(receiver: Id, _sel: Sel, date: Id) -> Id {
        // SAFETY: a formatter.
        let Some(format) = (unsafe { format(receiver) }) else {
            return std::ptr::null_mut();
        };
        let Some(when) = crate::timer::interval_since_1970(date) else {
            return std::ptr::null_mut();
        };
        let text = match &format.pattern {
            // SAFETY: the zone this formatter retained, or null.
            Some(pattern) => super::render_pattern(pattern, when, unsafe {
                super::offset_at(format.timezone, when)
            }),
            None => format.format(when),
        };
        autoreleased(&text)
    }

    pub(super) fn install() {
        let base = objc::class::lookup(c"NSDateFormatter").expect("registered by date_class");
        crate::define::methods!(base, {
            "init" => init, c"@16@0:8";
            "setDateFormat:" => set_date_format, c"v24@0:8@16";
            "dateFormat" => date_format, c"@16@0:8";
            "setTimeZone:" => set_time_zone, c"v24@0:8@16";
            "timeZone" => time_zone, c"@16@0:8";
            "setDateStyle:" => set_date_style, c"v24@0:8Q16";
            "dateStyle" => date_style, c"Q16@0:8";
            "setTimeStyle:" => set_time_style, c"v24@0:8Q16";
            "timeStyle" => time_style, c"Q16@0:8";
            "setLocale:" => set_locale, c"v24@0:8@16";
            "setCalendar:" => set_calendar, c"v24@0:8@16";
            "calendar" => calendar, c"@16@0:8";
            "stringFromDate:" => string_from_date, c"@24@0:8@16";
            "dateFromString:" => date_from_string, c"@24@0:8@16";
            "getObjectValue:forString:range:error:" => get_object_value_for_string_range,
                c"c48@0:8^@16@24^{_NSRange=QQ}32^@40";
        });
        super::calendar_api::install();
    }
}

/// `NSCalendar`'s Objective-C interface, and the `NSDateComponents` it
/// answers with.
mod calendar_api {
    use objc::object::Id;
    use objc::sel::Sel;

    use super::{CFTypeRef, Calendar, calendar_class, contents};

    /// `NSDateComponentUndefined`.
    const UNDEFINED: i64 = i64::MAX;

    /// `NSCalendarUnit`, the units a difference is asked in.
    mod unit {
        pub const YEAR: u64 = 1 << 2;
        pub const MONTH: u64 = 1 << 3;
        pub const DAY: u64 = 1 << 4;
        pub const HOUR: u64 = 1 << 5;
        pub const MINUTE: u64 = 1 << 6;
        pub const SECOND: u64 = 1 << 7;
        pub const SUPPORTED: u64 = YEAR | MONTH | DAY | HOUR | MINUTE | SECOND;
    }

    const SECONDS_PER_DAY: i64 = 86_400;

    struct Components {
        year: i64,
        month: i64,
        day: i64,
        hour: i64,
        minute: i64,
        second: i64,
    }

    impl Default for Components {
        fn default() -> Self {
            Self {
                year: UNDEFINED,
                month: UNDEFINED,
                day: UNDEFINED,
                hour: UNDEFINED,
                minute: UNDEFINED,
                second: UNDEFINED,
            }
        }
    }

    fn components_class() -> &'static objc::class::Class {
        crate::boxed::register::<Components>(c"NSDateComponents", None)
    }

    /// # Safety
    ///
    /// `object` is null or an object this runtime allocated.
    unsafe fn components<'a>(object: Id) -> Option<&'a mut Components> {
        unsafe { crate::boxed::contents::<Components>(object, components_class()) }
    }

    unsafe extern "C" fn components_init(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: an instance of the class registered for `Components`.
        unsafe { crate::boxed::fill(receiver, Components::default()) };
        receiver
    }

    macro_rules! field {
        ($get:ident, $set:ident, $field:ident) => {
            unsafe extern "C" fn $get(receiver: Id, _sel: Sel) -> i64 {
                // SAFETY: a date components object.
                unsafe { components(receiver) }.map_or(UNDEFINED, |c| c.$field)
            }
            unsafe extern "C" fn $set(receiver: Id, _sel: Sel, value: i64) {
                // SAFETY: a date components object.
                if let Some(c) = unsafe { components(receiver) } {
                    c.$field = value;
                }
            }
        };
    }
    field!(year, set_year, year);
    field!(month, set_month, month);
    field!(day, set_day, day);
    field!(hour, set_hour, hour);
    field!(minute, set_minute, minute);
    field!(second, set_second, second);

    /// `-initWithCalendarIdentifier:` on the placeholder `+alloc` made from the
    /// abstract class, which the concrete calendar replaces.
    unsafe extern "C" fn init_with_identifier(receiver: Id, _sel: Sel, identifier: Id) -> Id {
        objc::arc::release(receiver);
        // SAFETY: a string or nil.
        unsafe { super::cf::create_calendar(identifier as CFTypeRef) as Id }
    }

    unsafe extern "C" fn calendar_with_identifier(_class: Id, _sel: Sel, identifier: Id) -> Id {
        // SAFETY: a string or nil.
        let calendar = unsafe { super::cf::create_calendar(identifier as CFTypeRef) } as Id;
        objc::arc::autorelease(calendar)
    }

    /// # Safety
    ///
    /// `object` is null or an object this runtime allocated.
    unsafe fn calendar<'a>(object: Id) -> Option<&'a mut Calendar> {
        unsafe { contents::<Calendar>(object as CFTypeRef, calendar_class()) }
    }

    /// `-setLocale:`, which decides the day a week starts on by the locale's
    /// region. The arithmetic is Gregorian whatever the locale.
    unsafe extern "C" fn set_locale(receiver: Id, _sel: Sel, locale: Id) {
        // SAFETY: a calendar.
        let Some(calendar) = (unsafe { calendar(receiver) }) else {
            return;
        };
        if locale.is_null() {
            return;
        }
        // SAFETY: `-countryCode` is `id (id, SEL)` on any locale.
        let country = unsafe {
            let f: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc::msg::entry());
            crate::string::bytes(f(locale, objc::sel::get("countryCode")))
        };
        if let Ok(country) = std::str::from_utf8(&country)
            && !country.is_empty()
        {
            calendar.first_weekday = super::first_weekday(country);
        }
    }

    unsafe extern "C" fn set_time_zone(receiver: Id, _sel: Sel, timezone: Id) {
        // SAFETY: a calendar.
        if let Some(calendar) = unsafe { calendar(receiver) } {
            let held = objc::arc::retain(timezone) as CFTypeRef;
            objc::arc::release(calendar.timezone as Id);
            calendar.timezone = held;
        }
    }

    unsafe extern "C" fn time_zone(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: a calendar.
        unsafe { calendar(receiver) }.map_or(std::ptr::null_mut(), |c| c.timezone as Id)
    }

    unsafe extern "C" fn first_weekday(receiver: Id, _sel: Sel) -> usize {
        // SAFETY: a calendar.
        unsafe { calendar(receiver) }.map_or(1, |c| c.first_weekday as usize)
    }

    /// The wall-clock seconds of `date` in the calendar's zone, as Unix time.
    ///
    /// # Safety
    ///
    /// `calendar` is a calendar.
    unsafe fn wall(calendar: &Calendar, date: Id) -> Option<f64> {
        let when = crate::timer::interval_since_1970(date)?;
        // SAFETY: the zone the calendar retained.
        Some(when + unsafe { super::offset_at(calendar.timezone, when) } as f64)
    }

    /// `(days since 1970, seconds into that day)` of a wall-clock time.
    fn split(wall: f64) -> (i64, f64) {
        let days = (wall / SECONDS_PER_DAY as f64).floor() as i64;
        (days, wall - (days * SECONDS_PER_DAY) as f64)
    }

    unsafe extern "C" fn ordinality(
        receiver: Id,
        _sel: Sel,
        small: u64,
        large: u64,
        date: Id,
    ) -> i64 {
        // SAFETY: a calendar and a date.
        let Some(time) = (unsafe { calendar(receiver).and_then(|c| wall(c, date)) }) else {
            return UNDEFINED;
        };
        let (days, _) = split(time);
        let (year, month, day) = super::civil_from_days(days);
        match (small, large) {
            (unit::DAY, unit::YEAR) => days - super::days_from_civil(year, 1, 1) + 1,
            (unit::DAY, unit::MONTH) => day,
            (unit::MONTH, unit::YEAR) => month,
            _ => objc::fail!(
                "NSCalendar ordinality of unit {small:#x} in {large:#x} is not implemented"
            ),
        }
    }

    #[test]
    fn day_of_year_includes_leap_day_in_the_calendar_zone() {
        crate::bootstrap();
        let id = crate::string::from_str("gregorian");
        let date = crate::timer::date_since_1970(
            (super::days_from_civil(2024, 3, 1) * SECONDS_PER_DAY) as f64,
        );
        // SAFETY: a live identifier, calendar and fixed-offset time zone.
        unsafe {
            let cal = super::cf::create_calendar(id as CFTypeRef) as Id;
            let zone = corefoundation::timezone::create_with_time_interval_from_gmt(
                std::ptr::null(),
                -3600.0,
            ) as Id;
            set_time_zone(cal, objc::sel::get("setTimeZone:"), zone);
            let sel = objc::sel::get("ordinalityOfUnit:inUnit:forDate:");
            assert_eq!(ordinality(cal, sel, unit::DAY, unit::YEAR, date), 60);
            objc::arc::release(zone);
            objc::arc::release(cal);
        }
        objc::arc::release(id);
    }

    /// `-components:fromDate:toDate:options:`: the difference between two
    /// dates in the units asked for, largest first, each in the calendar's
    /// zone. Only years, months, days, hours, minutes and seconds are asked
    /// of it; another unit is refused by name.
    unsafe extern "C" fn components_between(
        receiver: Id,
        _sel: Sel,
        units: u64,
        from: Id,
        to: Id,
        _options: u64,
    ) -> Id {
        if units & !unit::SUPPORTED != 0 {
            objc::fail!(
                "-[NSCalendar components:fromDate:toDate:options:]: the units {:#x} are not \
                 implemented",
                units & !unit::SUPPORTED
            );
        }
        // SAFETY: a calendar, and two dates.
        let Some(calendar) = (unsafe { calendar(receiver) }) else {
            return std::ptr::null_mut();
        };
        let (Some(start), Some(end)) = (unsafe { wall(calendar, from) }, unsafe {
            wall(calendar, to)
        }) else {
            return std::ptr::null_mut();
        };
        let sign: i64 = if end >= start { 1 } else { -1 };
        let (low, high) = if sign > 0 { (start, end) } else { (end, start) };
        let mut result = Components::default();

        // Whole months first, as the calendar counts them: a month is not a
        // fixed number of seconds.
        let mut cursor = low;
        if units & (unit::YEAR | unit::MONTH) != 0 {
            let ((low_day, low_time), (high_day, high_time)) = (split(low), split(high));
            let (ly, lm, ld) = super::civil_from_days(low_day);
            let (hy, hm, hd) = super::civil_from_days(high_day);
            let mut months = (hy - ly) * 12 + (hm - lm);
            if (hd, high_time) < (ld, low_time) {
                months -= 1;
            }
            let years = match units & unit::YEAR != 0 {
                true => months / 12,
                false => 0,
            };
            let counted = match units & unit::MONTH != 0 {
                true => months,
                false => years * 12,
            };
            if units & unit::YEAR != 0 {
                result.year = sign * years;
            }
            if units & unit::MONTH != 0 {
                result.month = sign * (months - years * 12);
            }
            let total = lm - 1 + counted;
            let (year, month) = (ly + total.div_euclid(12), total.rem_euclid(12) + 1);
            let day = ld.min(super::days_in_month(year, month));
            cursor = (super::days_from_civil(year, month, day) * SECONDS_PER_DAY) as f64 + low_time;
        }
        let mut remaining = (high - cursor).floor() as i64;
        for (bit, size, field) in [
            (unit::DAY, SECONDS_PER_DAY, &mut result.day),
            (unit::HOUR, 3600, &mut result.hour),
            (unit::MINUTE, 60, &mut result.minute),
            (unit::SECOND, 1, &mut result.second),
        ] {
            if units & bit != 0 {
                *field = sign * (remaining / size);
                remaining %= size;
            }
        }
        objc::arc::autorelease(crate::boxed::make(components_class(), result))
    }

    pub(super) fn install() {
        let components = components_class();
        crate::define::methods!(components, {
            "init" => components_init, c"@16@0:8";
            "year" => year, c"q16@0:8";
            "setYear:" => set_year, c"v24@0:8q16";
            "month" => month, c"q16@0:8";
            "setMonth:" => set_month, c"v24@0:8q16";
            "day" => day, c"q16@0:8";
            "setDay:" => set_day, c"v24@0:8q16";
            "hour" => hour, c"q16@0:8";
            "setHour:" => set_hour, c"v24@0:8q16";
            "minute" => minute, c"q16@0:8";
            "setMinute:" => set_minute, c"v24@0:8q16";
            "second" => second, c"q16@0:8";
            "setSecond:" => set_second, c"v24@0:8q16";
        });
        let calendar = objc::class::lookup(c"NSCalendar").expect("registered by calendar_class");
        crate::define::class_methods!(calendar, {
            "calendarWithIdentifier:" => calendar_with_identifier, c"@24@0:8@16";
        });
        crate::define::methods!(calendar, {
            "initWithCalendarIdentifier:" => init_with_identifier, c"@24@0:8@16";
            "setLocale:" => set_locale, c"v24@0:8@16";
            "setTimeZone:" => set_time_zone, c"v24@0:8@16";
            "timeZone" => time_zone, c"@16@0:8";
            "firstWeekday" => first_weekday, c"Q16@0:8";
            "ordinalityOfUnit:inUnit:forDate:" => ordinality, c"Q40@0:8Q16Q24@32";
            "components:fromDate:toDate:options:" => components_between, c"@48@0:8Q16@24@32Q40";
        });
    }
}

/// `NSNumberFormatter`'s Objective-C interface over the same settings the
/// CoreFoundation functions use.
mod number_api {
    use objc::object::Id;
    use objc::sel::Sel;

    use super::{CFTypeRef, NumberFormat, contents, make, number_class, number_style};

    /// # Safety
    ///
    /// `object` is null or an object this runtime allocated.
    unsafe fn format<'a>(object: Id) -> Option<&'a mut NumberFormat> {
        unsafe { contents::<NumberFormat>(object as CFTypeRef, number_class()) }
    }

    fn autoreleased(text: &str) -> Id {
        let string = crate::string::from_str(text);
        // SAFETY: a fresh string.
        unsafe { corefoundation::api::CFAutorelease(string as CFTypeRef) as Id }
    }

    fn text_of(string: Id) -> Option<String> {
        // SAFETY: a string, or nil.
        (!string.is_null())
            .then(|| String::from_utf8_lossy(&unsafe { crate::string::bytes(string) }).into_owned())
    }

    /// `-init`, replacing the abstract class's placeholder as the date
    /// formatter's does.
    unsafe extern "C" fn init(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: an object this runtime allocated.
        if unsafe { format(receiver) }.is_some() {
            return receiver;
        }
        objc::arc::release(receiver);
        make(
            number_class(),
            NumberFormat {
                style: number_style::NONE,
                ..Default::default()
            },
        ) as Id
    }

    macro_rules! with_format {
        ($receiver:expr, $default:expr, |$f:ident| $body:expr) => {
            // SAFETY: a formatter this module made, or anything else, which
            // answers the default.
            match unsafe { format($receiver) } {
                Some($f) => $body,
                None => $default,
            }
        };
    }

    unsafe extern "C" fn set_number_style(receiver: Id, _sel: Sel, style: usize) {
        with_format!(receiver, (), |f| f.style = style as i32)
    }

    unsafe extern "C" fn number_style(receiver: Id, _sel: Sel) -> usize {
        with_format!(receiver, 0, |f| f.style as usize)
    }

    unsafe extern "C" fn set_maximum_fraction_digits(receiver: Id, _sel: Sel, digits: usize) {
        with_format!(receiver, (), |f| f.settings.maximum_fraction_digits =
            Some(digits))
    }

    unsafe extern "C" fn maximum_fraction_digits(receiver: Id, _sel: Sel) -> usize {
        with_format!(receiver, 0, |f| f.maximum_fraction_digits())
    }

    unsafe extern "C" fn set_minimum_fraction_digits(receiver: Id, _sel: Sel, digits: usize) {
        with_format!(receiver, (), |f| f.settings.minimum_fraction_digits =
            Some(digits))
    }

    unsafe extern "C" fn minimum_fraction_digits(receiver: Id, _sel: Sel) -> usize {
        with_format!(receiver, 0, |f| f.minimum_fraction_digits())
    }

    unsafe extern "C" fn set_uses_grouping_separator(receiver: Id, _sel: Sel, on: u8) {
        with_format!(receiver, (), |f| f.settings.uses_grouping_separator =
            Some(on != 0))
    }

    unsafe extern "C" fn uses_grouping_separator(receiver: Id, _sel: Sel) -> u8 {
        with_format!(receiver, 0, |f| u8::from(
            f.settings
                .uses_grouping_separator
                .unwrap_or(f.style == number_style::DECIMAL)
        ))
    }

    unsafe extern "C" fn set_grouping_size(receiver: Id, _sel: Sel, size: usize) {
        with_format!(receiver, (), |f| f.settings.grouping_size = Some(size))
    }

    unsafe extern "C" fn grouping_size(receiver: Id, _sel: Sel) -> usize {
        with_format!(receiver, 3, |f| f.settings.grouping_size.unwrap_or(3))
    }

    unsafe extern "C" fn set_decimal_separator(receiver: Id, _sel: Sel, text: Id) {
        with_format!(receiver, (), |f| f.settings.decimal_separator =
            text_of(text))
    }

    unsafe extern "C" fn decimal_separator(receiver: Id, _sel: Sel) -> Id {
        autoreleased(&with_format!(receiver, ".".to_string(), |f| f
            .decimal_separator()
            .to_string()))
    }

    unsafe extern "C" fn set_grouping_separator(receiver: Id, _sel: Sel, text: Id) {
        with_format!(receiver, (), |f| f.settings.grouping_separator =
            text_of(text))
    }

    unsafe extern "C" fn grouping_separator(receiver: Id, _sel: Sel) -> Id {
        autoreleased(&with_format!(receiver, ",".to_string(), |f| f
            .grouping_separator()
            .to_string()))
    }

    unsafe extern "C" fn currency_symbol(receiver: Id, _sel: Sel) -> Id {
        autoreleased(&with_format!(receiver, "$".to_string(), |f| f
            .currency_symbol
            .clone()
            .unwrap_or_else(|| "$".to_string())))
    }

    unsafe extern "C" fn set_currency_symbol(receiver: Id, _sel: Sel, text: Id) {
        with_format!(receiver, (), |f| f.currency_symbol = text_of(text))
    }

    unsafe extern "C" fn set_generates_decimal_numbers(receiver: Id, _sel: Sel, on: u8) {
        with_format!(receiver, (), |f| f.settings.generates_decimal_numbers =
            on != 0)
    }

    unsafe extern "C" fn generates_decimal_numbers(receiver: Id, _sel: Sel) -> u8 {
        with_format!(receiver, 0, |f| u8::from(
            f.settings.generates_decimal_numbers
        ))
    }

    /// Settings this tree keeps no model of: the locale is the process's own,
    /// and a 10.0-style format string only ever restates the style.
    unsafe extern "C" fn ignored_object(_receiver: Id, _sel: Sel, _value: Id) {}

    unsafe extern "C" fn ignored_flag(_receiver: Id, _sel: Sel, _value: u8) {}

    unsafe extern "C" fn string_from_number(receiver: Id, _sel: Sel, number: Id) -> Id {
        // SAFETY: a number, or nil.
        let Some(value) = (unsafe { crate::decimal::value_of(number) }) else {
            return std::ptr::null_mut();
        };
        let text = with_format!(receiver, None, |f| Some(match f.digit_style() {
            true => f.format_decimal(&value),
            false => f.format(value.to_f64(), false),
        }));
        text.map_or(std::ptr::null_mut(), |text| autoreleased(&text))
    }

    /// `-numberFromString:`: the digits with this formatter's separators read
    /// back, as an `NSDecimalNumber` when it generates them. Nil for text that
    /// is not entirely a number.
    unsafe extern "C" fn number_from_string(receiver: Id, _sel: Sel, text: Id) -> Id {
        let Some(text) = text_of(text) else {
            return std::ptr::null_mut();
        };
        let parsed = with_format!(receiver, None, |f| {
            let plain = text.trim().replace(f.grouping_separator(), "");
            let value = crate::decimal::Decimal::parse(&plain, f.decimal_separator());
            let whole = plain.replace(f.decimal_separator(), ".");
            let exact = !value.is_nan()
                && whole.trim_start_matches(['+', '-']).chars().all(|c| {
                    c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' || c == '-' || c == '+'
                });
            exact.then_some((value, f.settings.generates_decimal_numbers))
        });
        let Some((value, decimal)) = parsed else {
            return std::ptr::null_mut();
        };
        match decimal {
            true => objc::arc::autorelease(crate::decimal::make(value)),
            // SAFETY: a fresh number.
            false => unsafe {
                corefoundation::api::CFAutorelease(corefoundation::collections::new_number(
                    corefoundation::collections::Number::Float(value.to_f64()),
                )) as Id
            },
        }
    }

    /// What a style writes around a number's digits.
    ///
    /// # Safety
    ///
    /// `receiver` is a formatter.
    unsafe fn affixes(receiver: Id) -> (String, String) {
        // SAFETY: per the caller.
        let Some(format) = (unsafe { format(receiver) }) else {
            return Default::default();
        };
        let prefix = match format.is_currency() {
            true => format.currency_symbol.clone().unwrap_or_else(|| "$".into()),
            false => String::new(),
        };
        let suffix = match format.style {
            number_style::PERCENT => "%",
            _ => "",
        };
        (prefix, suffix.into())
    }

    unsafe extern "C" fn positive_prefix(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: a formatter.
        autoreleased(&unsafe { affixes(receiver) }.0)
    }

    unsafe extern "C" fn negative_prefix(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: a formatter.
        autoreleased(&format!("-{}", unsafe { affixes(receiver) }.0))
    }

    unsafe extern "C" fn suffix(receiver: Id, _sel: Sel) -> Id {
        // SAFETY: a formatter.
        autoreleased(&unsafe { affixes(receiver) }.1)
    }

    pub(super) fn install() {
        let base = objc::class::lookup(c"NSNumberFormatter").expect("registered by number_class");
        crate::define::methods!(base, {
            "init" => init, c"@16@0:8";
            "setNumberStyle:" => set_number_style, c"v24@0:8Q16";
            "numberStyle" => number_style, c"Q16@0:8";
            "setMaximumFractionDigits:" => set_maximum_fraction_digits, c"v24@0:8Q16";
            "maximumFractionDigits" => maximum_fraction_digits, c"Q16@0:8";
            "setMinimumFractionDigits:" => set_minimum_fraction_digits, c"v24@0:8Q16";
            "minimumFractionDigits" => minimum_fraction_digits, c"Q16@0:8";
            "setUsesGroupingSeparator:" => set_uses_grouping_separator, c"v20@0:8c16";
            "usesGroupingSeparator" => uses_grouping_separator, c"c16@0:8";
            "setGroupingSize:" => set_grouping_size, c"v24@0:8Q16";
            "groupingSize" => grouping_size, c"Q16@0:8";
            "setDecimalSeparator:" => set_decimal_separator, c"v24@0:8@16";
            "decimalSeparator" => decimal_separator, c"@16@0:8";
            "setGroupingSeparator:" => set_grouping_separator, c"v24@0:8@16";
            "groupingSeparator" => grouping_separator, c"@16@0:8";
            "setThousandSeparator:" => set_grouping_separator, c"v24@0:8@16";
            "thousandSeparator" => grouping_separator, c"@16@0:8";
            "setCurrencySymbol:" => set_currency_symbol, c"v24@0:8@16";
            "currencySymbol" => currency_symbol, c"@16@0:8";
            "setGeneratesDecimalNumbers:" => set_generates_decimal_numbers, c"v20@0:8c16";
            "generatesDecimalNumbers" => generates_decimal_numbers, c"c16@0:8";
            "setLocale:" => ignored_object, c"v24@0:8@16";
            "setFormat:" => ignored_object, c"v24@0:8@16";
            "setLocalizesFormat:" => ignored_flag, c"v20@0:8c16";
            "setHasThousandSeparators:" => set_uses_grouping_separator, c"v20@0:8c16";
            "positivePrefix" => positive_prefix, c"@16@0:8";
            "negativePrefix" => negative_prefix, c"@16@0:8";
            "positiveSuffix" => suffix, c"@16@0:8";
            "negativeSuffix" => suffix, c"@16@0:8";
            "stringFromNumber:" => string_from_number, c"@24@0:8@16";
            "stringForObjectValue:" => string_from_number, c"@24@0:8@16";
            "numberFromString:" => number_from_string, c"@24@0:8@16";
        });
    }
}

//
// Calendars
//

struct Calendar {
    /// Which weekday a week starts on, 1 being Sunday - see [`first_weekday`].
    first_weekday: CFIndex,
    /// The identifier it was made with, retained. Null for the current
    /// calendar, which was not made with one.
    identifier: CFTypeRef,
    /// The zone its dates are placed in, retained.
    timezone: CFTypeRef,
}

impl Drop for Calendar {
    fn drop(&mut self) {
        objc::arc::release(self.identifier as Id);
        objc::arc::release(self.timezone as Id);
    }
}

/// The day a week starts on in the country this tree reports.
///
/// Derived from the country rather than guessed at, the way
/// `locale::uses_metric` is: which day a week begins on is a fact about a place,
/// not a preference this host has a store for. The listed countries are the ones
/// that start a week on Sunday; everywhere else starts on Monday, which is the
/// ISO 8601 week and the majority by a long way.
fn first_weekday(country: &str) -> CFIndex {
    const SUNDAY: &[&str] = &[
        "US", "CA", "JP", "IL", "KR", "TW", "HK", "MO", "PH", "SG", "TH", "ZA", "BR", "MX", "CO",
        "VE", "PE", "AR", "CL", "DO", "GT", "HN", "NI", "PA", "PR", "SV", "JM", "BS", "BZ", "BO",
        "EG", "SA", "AE", "KW", "QA", "BH", "OM", "JO", "IQ", "LY", "DZ", "MA", "SD", "YE", "SY",
        "IN", "PK", "BD", "NP", "LK", "MM", "KH", "LA", "VN", "ID", "MY", "BN", "CN", "MN",
    ];
    match SUNDAY.contains(&country) {
        true => 1,
        false => 2,
    }
}

//
// The classes
//

fn number_class() -> &'static Class {
    static CLASS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let p = *CLASS
        .get_or_init(|| objc::class::ptr(register::<NumberFormat>(c"NSNumberFormatter")) as usize);
    // SAFETY: a class registered above and kept for the process.
    unsafe { objc::class::from_ptr(p as *const Class).expect("a number formatter class") }
}

fn date_class() -> &'static Class {
    static CLASS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let p = *CLASS
        .get_or_init(|| objc::class::ptr(register::<DateFormat>(c"NSDateFormatter")) as usize);
    // SAFETY: a class registered above and kept for the process.
    unsafe { objc::class::from_ptr(p as *const Class).expect("a date formatter class") }
}

fn calendar_class() -> &'static Class {
    static CLASS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let p = *CLASS.get_or_init(|| objc::class::ptr(register::<Calendar>(c"NSCalendar")) as usize);
    // SAFETY: a class registered above and kept for the process.
    unsafe { objc::class::from_ptr(p as *const Class).expect("a calendar class") }
}

/// Register the three classes, so that a guest binding `_OBJC_CLASS_$_NSCalendar`
/// gets the same class this module allocates from.
pub fn install() {
    number_class();
    date_class();
    calendar_class();
    objc_api::install();
    number_api::install();
}

/// The C entry points, and the property keys that go with them.
pub mod cf {
    #![allow(non_snake_case)]

    use corefoundation::base::{CFIndex, CFTypeRef};
    use objc::object::Id;

    use super::{Calendar, DateFormat, MONTHS, NumberFormat, WEEKDAYS};

    /// `CFNumberFormatterRef CFNumberFormatterCreate(CFAllocatorRef,
    /// CFLocaleRef, CFNumberFormatterStyle)`
    ///
    /// The locale is not kept: there is one locale in this process - see
    /// `crate::locale` - so a formatter made for it and a formatter made for the
    /// current one are the same formatter.
    unsafe extern "C" fn CFNumberFormatterCreate(
        _allocator: CFTypeRef,
        _locale: CFTypeRef,
        style: i32,
    ) -> CFTypeRef {
        super::make(
            super::number_class(),
            NumberFormat {
                style,
                ..Default::default()
            },
        )
    }

    /// `void CFNumberFormatterSetProperty(CFNumberFormatterRef, CFStringRef key,
    /// CFTypeRef value)`
    ///
    /// Honours the currency symbol and the fraction digits. Any other key is
    /// ignored rather than refused - a formatter setting this tree does not
    /// model is a difference in the output, not a reason to stop the guest.
    ///
    /// # Safety
    ///
    /// Each argument is null or an object this runtime allocated.
    unsafe extern "C" fn CFNumberFormatterSetProperty(
        formatter: CFTypeRef,
        key: CFTypeRef,
        value: CFTypeRef,
    ) {
        let Some(format) =
            (unsafe { super::contents::<NumberFormat>(formatter, super::number_class()) })
        else {
            return;
        };
        // SAFETY: as above - an `NSString` or nil.
        let key = unsafe { crate::string::bytes(key as Id) };
        // SAFETY: as above - a `CFNumber` or nil for the digit keys.
        let digits = || {
            unsafe { corefoundation::collections::number(value) }
                .and_then(|n| usize::try_from(n.as_i64()).ok())
        };
        match std::str::from_utf8(&key) {
            Ok(CURRENCY_SYMBOL) => {
                let text = unsafe { crate::string::bytes(value as Id) };
                format.currency_symbol = String::from_utf8(text).ok();
            }
            Ok(MAX_FRACTION_DIGITS) => format.settings.maximum_fraction_digits = digits(),
            Ok(MIN_FRACTION_DIGITS) => format.settings.minimum_fraction_digits = digits(),
            _ => {}
        }
    }

    /// `CFTypeRef CFNumberFormatterCopyProperty(CFNumberFormatterRef,
    /// CFStringRef key)`
    ///
    /// The properties this formatter models; null for the rest, as for a key
    /// the formatter has no value for.
    ///
    /// # Safety
    ///
    /// Each argument is null or an object this runtime allocated.
    unsafe extern "C" fn CFNumberFormatterCopyProperty(
        formatter: CFTypeRef,
        key: CFTypeRef,
    ) -> CFTypeRef {
        let Some(format) =
            (unsafe { super::contents::<NumberFormat>(formatter, super::number_class()) })
        else {
            return std::ptr::null();
        };
        // SAFETY: as above - an `NSString` or nil.
        let key = unsafe { crate::string::bytes(key as Id) };
        match std::str::from_utf8(&key) {
            Ok(GROUPING_SIZE) => corefoundation::collections::new_number(
                corefoundation::collections::Number::Integer(format.grouping_size() as i64),
            ),
            Ok(MAX_FRACTION_DIGITS) => corefoundation::collections::new_number(
                corefoundation::collections::Number::Integer(
                    format.maximum_fraction_digits() as i64
                ),
            ),
            Ok(MIN_FRACTION_DIGITS) => corefoundation::collections::new_number(
                corefoundation::collections::Number::Integer(
                    format.minimum_fraction_digits() as i64
                ),
            ),
            Ok(CURRENCY_SYMBOL) => format
                .currency_symbol
                .as_deref()
                .map_or(std::ptr::null(), |symbol| {
                    crate::string::from_str(symbol) as CFTypeRef
                }),
            _ => std::ptr::null(),
        }
    }

    /// `CFStringRef CFNumberFormatterCreateStringWithNumber(CFAllocatorRef,
    /// CFNumberFormatterRef, CFNumberRef)`
    ///
    /// # Safety
    ///
    /// Each argument is null or an object this runtime allocated.
    unsafe extern "C" fn CFNumberFormatterCreateStringWithNumber(
        _allocator: CFTypeRef,
        formatter: CFTypeRef,
        number: CFTypeRef,
    ) -> CFTypeRef {
        let Some(format) =
            (unsafe { super::contents::<NumberFormat>(formatter, super::number_class()) })
        else {
            return std::ptr::null();
        };
        // SAFETY: as above - a `CFNumber` or nil.
        let Some(value) = (unsafe { corefoundation::collections::number(number) }) else {
            return std::ptr::null();
        };
        crate::string::from_str(&format.format_value(value.as_f64(), !value.is_float()))
            as CFTypeRef
    }

    /// `CFStringRef CFNumberFormatterCreateStringWithValue(CFAllocatorRef,
    /// CFNumberFormatterRef, CFNumberType, const void *valuePtr)`
    ///
    /// The value is read according to `kind`, which is the whole interface: the
    /// caller passes a pointer to a `double` or an `int` and says which.
    ///
    /// # Safety
    ///
    /// `value` points to a live value of the width `kind` names.
    unsafe extern "C" fn CFNumberFormatterCreateStringWithValue(
        _allocator: CFTypeRef,
        formatter: CFTypeRef,
        kind: corefoundation::base::CFIndex,
        value: *const std::ffi::c_void,
    ) -> CFTypeRef {
        let Some(format) =
            (unsafe { super::contents::<NumberFormat>(formatter, super::number_class()) })
        else {
            return std::ptr::null();
        };
        let Some((width, is_float)) = corefoundation::collections::number_shape(kind) else {
            return std::ptr::null();
        };
        if value.is_null() {
            return std::ptr::null();
        }
        let mut bytes = [0u8; 8];
        // SAFETY: the caller states `value` is a live value of this width, and
        // `number_shape` answers at most eight bytes.
        unsafe { std::ptr::copy_nonoverlapping(value as *const u8, bytes.as_mut_ptr(), width) };
        let number = match (is_float, width) {
            (true, 4) => f32::from_le_bytes(bytes[..4].try_into().unwrap()) as f64,
            (true, _) => f64::from_le_bytes(bytes),
            // Sign-extended from its own width, so a negative `int` is a
            // negative number rather than a very large positive one.
            (false, _) => {
                let raw = i64::from_le_bytes(bytes);
                let shift = 64 - width * 8;
                ((raw << shift) >> shift) as f64
            }
        };
        crate::string::from_str(&format.format_value(number, !is_float)) as CFTypeRef
    }

    /// `CFDateFormatterRef CFDateFormatterCreate(CFAllocatorRef, CFLocaleRef,
    /// CFDateFormatterStyle dateStyle, CFDateFormatterStyle timeStyle)`
    unsafe extern "C" fn CFDateFormatterCreate(
        _allocator: CFTypeRef,
        _locale: CFTypeRef,
        date: i32,
        time: i32,
    ) -> CFTypeRef {
        super::make(super::date_class(), DateFormat::styled(date, time))
    }

    /// `CFStringRef CFDateFormatterGetFormat(CFDateFormatterRef)`
    ///
    /// A `Get`, so the caller does not own it: the pattern is autoreleased rather
    /// than handed over, because a caller that does not release it must not leak
    /// and one that does must not over-release.
    ///
    /// # Safety
    ///
    /// `formatter` is null or an object this runtime allocated.
    unsafe extern "C" fn CFDateFormatterGetFormat(formatter: CFTypeRef) -> CFTypeRef {
        let Some(format) =
            (unsafe { super::contents::<DateFormat>(formatter, super::date_class()) })
        else {
            return std::ptr::null();
        };
        let pattern = crate::string::from_str(&format.pattern()) as CFTypeRef;
        // SAFETY: a fresh object this call owns.
        unsafe { corefoundation::api::CFAutorelease(pattern) }
    }

    /// `CFStringRef CFDateFormatterCreateStringWithDate(CFAllocatorRef,
    /// CFDateFormatterRef, CFDateRef)`
    ///
    /// # Safety
    ///
    /// Each argument is null or an object this runtime allocated.
    unsafe extern "C" fn CFDateFormatterCreateStringWithDate(
        _allocator: CFTypeRef,
        formatter: CFTypeRef,
        date: CFTypeRef,
    ) -> CFTypeRef {
        let Some(format) =
            (unsafe { super::contents::<DateFormat>(formatter, super::date_class()) })
        else {
            return std::ptr::null();
        };
        let Some(when) = crate::timer::interval_since_1970(date as Id) else {
            return std::ptr::null();
        };
        crate::string::from_str(&format.format(when)) as CFTypeRef
    }

    /// `CFStringRef CFDateFormatterCreateStringWithAbsoluteTime(CFAllocatorRef,
    /// CFDateFormatterRef, CFAbsoluteTime)`
    ///
    /// # Safety
    ///
    /// `formatter` is null or an object this runtime allocated.
    unsafe extern "C" fn CFDateFormatterCreateStringWithAbsoluteTime(
        _allocator: CFTypeRef,
        formatter: CFTypeRef,
        at: f64,
    ) -> CFTypeRef {
        let Some(format) =
            (unsafe { super::contents::<DateFormat>(formatter, super::date_class()) })
        else {
            return std::ptr::null();
        };
        let when = at + crate::timer::UNIX_TO_REFERENCE;
        crate::string::from_str(&format.format(when)) as CFTypeRef
    }

    /// `void CFDateFormatterSetFormat(CFDateFormatterRef, CFStringRef)`
    ///
    /// # Safety
    ///
    /// Each argument is null or an object this runtime allocated.
    unsafe extern "C" fn CFDateFormatterSetFormat(formatter: CFTypeRef, pattern: CFTypeRef) {
        let Some(format) =
            (unsafe { super::contents::<DateFormat>(formatter, super::date_class()) })
        else {
            return;
        };
        format.pattern = (!pattern.is_null()).then(|| {
            String::from_utf8_lossy(&unsafe { crate::string::bytes(pattern as Id) }).into_owned()
        });
    }

    /// `CFTypeRef CFDateFormatterCopyProperty(CFDateFormatterRef,
    /// CFDateFormatterKey)`
    ///
    /// The month, weekday and half-day names, and nil for everything else -
    /// including *all* of them when the locale is not an English one, which is
    /// the whole point: see this module's note.
    ///
    /// # Safety
    ///
    /// Each argument is null or an object this runtime allocated.
    unsafe extern "C" fn CFDateFormatterCopyProperty(
        formatter: CFTypeRef,
        key: CFTypeRef,
    ) -> CFTypeRef {
        if unsafe { super::contents::<DateFormat>(formatter, super::date_class()) }.is_none() {
            return std::ptr::null();
        }
        if !crate::locale::is_english() {
            return std::ptr::null();
        }
        // SAFETY: as above - an `NSString` or nil.
        let key = unsafe { crate::string::bytes(key as Id) };
        let Ok(key) = std::str::from_utf8(&key) else {
            return std::ptr::null();
        };
        // The standalone symbols are the form a name is written in on its own
        // rather than inside a date. In English they are the same words, so they
        // answer from the same table.
        let names: Vec<&str> = match key {
            MONTH_SYMBOLS | STANDALONE_MONTH_SYMBOLS => {
                MONTHS.iter().map(|(long, _)| *long).collect()
            }
            SHORT_MONTH_SYMBOLS | SHORT_STANDALONE_MONTH_SYMBOLS => {
                MONTHS.iter().map(|(_, short)| *short).collect()
            }
            WEEKDAY_SYMBOLS | STANDALONE_WEEKDAY_SYMBOLS => {
                WEEKDAYS.iter().map(|(long, _)| *long).collect()
            }
            SHORT_WEEKDAY_SYMBOLS | SHORT_STANDALONE_WEEKDAY_SYMBOLS => {
                WEEKDAYS.iter().map(|(_, short)| *short).collect()
            }
            // The narrow forms, which in English are each name's first letter.
            VERY_SHORT_MONTH_SYMBOLS | VERY_SHORT_STANDALONE_MONTH_SYMBOLS => {
                MONTHS.iter().map(|(long, _)| &long[..1]).collect()
            }
            VERY_SHORT_WEEKDAY_SYMBOLS | VERY_SHORT_STANDALONE_WEEKDAY_SYMBOLS => {
                WEEKDAYS.iter().map(|(long, _)| &long[..1]).collect()
            }
            AM_SYMBOL => return crate::string::from_str("AM") as CFTypeRef,
            PM_SYMBOL => return crate::string::from_str("PM") as CFTypeRef,
            _ => return std::ptr::null(),
        };
        let strings: Vec<CFTypeRef> = names
            .iter()
            .map(|name| crate::string::from_str(name) as CFTypeRef)
            .collect();
        let array = corefoundation::collections::new_array(
            &strings,
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        );
        for string in strings {
            // The array retained each; these are this call's own references.
            // SAFETY: a live object made immediately above.
            unsafe { corefoundation::api::CFRelease(string) };
        }
        array
    }

    /// `CFCalendarRef CFCalendarCopyCurrent(void)`
    unsafe extern "C" fn CFCalendarCopyCurrent() -> CFTypeRef {
        super::make(
            super::calendar_class(),
            Calendar {
                first_weekday: super::first_weekday(&crate::locale::country_code()),
                identifier: corefoundation::string::from_bytes(b"gregorian", false),
                timezone: unsafe { corefoundation::timezone::copy_system() },
            },
        )
    }

    /// `CFCalendarRef CFCalendarCreateWithIdentifier(CFAllocatorRef,
    /// CFCalendarIdentifier)`
    ///
    /// Only the Gregorian calendar, and ISO 8601 which is the same arithmetic
    /// with a different week rule. The rest are refused by name rather than
    /// served with Gregorian dates, which would be wrong dates.
    ///
    /// # Safety
    ///
    /// `identifier` is null or a string.
    unsafe extern "C" fn CFCalendarCreateWithIdentifier(
        _allocator: CFTypeRef,
        identifier: CFTypeRef,
    ) -> CFTypeRef {
        // SAFETY: the caller's guarantee.
        unsafe { create_calendar(identifier) }
    }

    /// A calendar for `identifier`, owned by the caller.
    ///
    /// # Safety
    ///
    /// `identifier` is null or a string.
    pub(super) unsafe fn create_calendar(identifier: CFTypeRef) -> CFTypeRef {
        if identifier.is_null() {
            return std::ptr::null();
        }
        // SAFETY: a string.
        let text = String::from_utf8_lossy(&unsafe { crate::string::bytes(identifier as Id) })
            .into_owned();
        if text != "gregorian" && text != "iso8601" {
            objc::fail!(
                "CFCalendarCreateWithIdentifier: {text} is a calendar this runtime does not \
                 implement, and Gregorian dates would be the wrong dates"
            );
        }
        super::make(
            super::calendar_class(),
            Calendar {
                first_weekday: super::first_weekday(&crate::locale::country_code()),
                identifier: objc::arc::retain(identifier as Id) as CFTypeRef,
                timezone: unsafe { corefoundation::timezone::copy_system() },
            },
        )
    }

    /// `CFCalendarIdentifier CFCalendarGetIdentifier(CFCalendarRef)`
    ///
    /// # Safety
    ///
    /// `calendar` is null or an object this runtime allocated.
    unsafe extern "C" fn CFCalendarGetIdentifier(calendar: CFTypeRef) -> CFTypeRef {
        match unsafe { super::contents::<Calendar>(calendar, super::calendar_class()) } {
            Some(calendar) => calendar.identifier,
            None => std::ptr::null(),
        }
    }

    /// `CFTimeZoneRef CFCalendarCopyTimeZone(CFCalendarRef)`
    ///
    /// # Safety
    ///
    /// As [`CFCalendarGetIdentifier`].
    unsafe extern "C" fn CFCalendarCopyTimeZone(calendar: CFTypeRef) -> CFTypeRef {
        match unsafe { super::contents::<Calendar>(calendar, super::calendar_class()) } {
            Some(calendar) => objc::arc::retain(calendar.timezone as Id) as CFTypeRef,
            None => std::ptr::null(),
        }
    }

    /// `void CFCalendarSetTimeZone(CFCalendarRef, CFTimeZoneRef)`
    ///
    /// # Safety
    ///
    /// As [`CFCalendarGetIdentifier`]; `timezone` is null or a time zone.
    unsafe extern "C" fn CFCalendarSetTimeZone(calendar: CFTypeRef, timezone: CFTypeRef) {
        let Some(calendar) =
            (unsafe { super::contents::<Calendar>(calendar, super::calendar_class()) })
        else {
            return;
        };
        let held = objc::arc::retain(timezone as Id) as CFTypeRef;
        objc::arc::release(calendar.timezone as Id);
        calendar.timezone = held;
    }

    /// `CFIndex CFCalendarGetFirstWeekday(CFCalendarRef)`
    ///
    /// One-based with Sunday as 1, which is the numbering the whole calendar API
    /// uses. Sunday for a calendar this tree did not make, because a zero here is
    /// not a weekday at all and a caller would use it as one.
    ///
    /// # Safety
    ///
    /// `calendar` is null or an object this runtime allocated.
    unsafe extern "C" fn CFCalendarGetFirstWeekday(calendar: CFTypeRef) -> CFIndex {
        match unsafe { super::contents::<Calendar>(calendar, super::calendar_class()) } {
            Some(calendar) => calendar.first_weekday,
            None => 1,
        }
    }

    /// How many components either of the two below will carry.
    ///
    /// The variadic half of these calls is *not* written as a C variadic
    /// function: Rust has no stable way to declare one, and the trampolines
    /// `darwin::printf_l` needs for `snprintf_l` are one architecture's
    /// assembly each. What is used instead is that a variadic call and a call
    /// to a function of the same fixed arity place their integer arguments in
    /// exactly the same places on every ABI this tree runs on that puts
    /// variadic arguments in the ordinary argument registers - so the
    /// declaration below simply names eight of them, and only the ones the
    /// component description asks for are ever read.
    ///
    /// Apple's arm64 is the ABI where that is not true: it passes every
    /// variadic argument on the stack, whatever the registers hold. These two
    /// entry points are therefore not published there, where the host's own
    /// CoreFoundation is the one a guest is using anyway.
    ///
    /// A description asking for more than this many components is refused by
    /// name rather than served from arguments the declaration did not cover.
    #[cfg(not(target_vendor = "apple"))]
    const MAX_COMPONENTS: usize = 8;

    /// The component a `CFCalendar` description character names, as a value
    /// read out of a date - or `None` for one this tree does not compute.
    ///
    /// The numbering is CoreFoundation's: a weekday is one-based with Sunday
    /// as one, which is `CFCalendarGetFirstWeekday`'s numbering and *not*
    /// `CFAbsoluteTimeGetDayOfWeek`'s.
    #[cfg(not(target_vendor = "apple"))]
    fn component(
        which: u8,
        date: &corefoundation::calendar::GregorianDate,
        at: f64,
        timezone: CFTypeRef,
    ) -> Option<i32> {
        Some(match which {
            b'G' => 1,
            b'y' => date.year,
            b'M' => i32::from(date.month),
            b'd' => i32::from(date.day),
            b'H' => i32::from(date.hour),
            b'm' => i32::from(date.minute),
            b's' => date.second as i32,
            // SAFETY: null or a time zone.
            b'E' => unsafe {
                corefoundation::calendar::absolute_time_get_day_of_week(at, timezone) % 7 + 1
            },
            b'D' => unsafe {
                corefoundation::calendar::absolute_time_get_day_of_year(at, timezone)
            },
            _ => return None,
        })
    }

    /// The zone a calendar places its dates in.
    #[cfg(not(target_vendor = "apple"))]
    unsafe fn zone_of(calendar: CFTypeRef) -> CFTypeRef {
        match unsafe { super::contents::<Calendar>(calendar, super::calendar_class()) } {
            Some(calendar) => calendar.timezone,
            None => std::ptr::null(),
        }
    }

    /// The description, as the bytes this walk understands.
    ///
    /// A `?` marks the component that follows as optional, which only matters
    /// to `CFCalendarComposeAbsoluteTime`; both walks skip it here and the
    /// compose treats a missing value as zero, which is what optional means.
    #[cfg(not(target_vendor = "apple"))]
    unsafe fn components(description: *const std::ffi::c_char) -> Option<Vec<u8>> {
        if description.is_null() {
            return None;
        }
        // SAFETY: the caller states it is a C string.
        let text = unsafe { std::ffi::CStr::from_ptr(description) };
        Some(
            text.to_bytes()
                .iter()
                .copied()
                .filter(|byte| *byte != b'?')
                .collect(),
        )
    }

    /// `Boolean CFCalendarDecomposeAbsoluteTime(CFCalendarRef, CFAbsoluteTime,
    /// const char *componentDesc, ...)`
    ///
    /// # Safety
    ///
    /// `description` is a C string, and the caller passed one writable `int *`
    /// for each component it names.
    #[cfg(not(target_vendor = "apple"))]
    #[allow(clippy::too_many_arguments)]
    unsafe extern "C" fn CFCalendarDecomposeAbsoluteTime(
        calendar: CFTypeRef,
        at: f64,
        description: *const std::ffi::c_char,
        out0: *mut i32,
        out1: *mut i32,
        out2: *mut i32,
        out3: *mut i32,
        out4: *mut i32,
        out5: *mut i32,
        out6: *mut i32,
        out7: *mut i32,
    ) -> u8 {
        let Some(wanted) = (unsafe { components(description) }) else {
            return 0;
        };
        if wanted.len() > MAX_COMPONENTS {
            objc::fail!(
                "CFCalendarDecomposeAbsoluteTime: {} components is more than the {MAX_COMPONENTS} \
                 this runtime reads out of a variadic call",
                wanted.len()
            );
        }
        // SAFETY: a calendar this runtime made.
        let timezone = unsafe { zone_of(calendar) };
        // SAFETY: null or a time zone this tree made.
        let date =
            unsafe { corefoundation::calendar::absolute_time_get_gregorian_date(at, timezone) };
        let outs = [out0, out1, out2, out3, out4, out5, out6, out7];
        for (which, out) in wanted.iter().zip(outs) {
            let Some(value) = component(*which, &date, at, timezone) else {
                objc::fail!(
                    "CFCalendarDecomposeAbsoluteTime: component '{}' is not one this runtime \
                     computes",
                    *which as char
                );
            };
            if out.is_null() {
                continue;
            }
            // SAFETY: the caller passed one writable `int *` per component.
            unsafe { *out = value };
        }
        1
    }

    /// `Boolean CFCalendarComposeAbsoluteTime(CFCalendarRef, CFAbsoluteTime *,
    /// const char *componentDesc, ...)`
    ///
    /// # Safety
    ///
    /// `at` is writable, `description` is a C string, and the caller passed one
    /// `int` for each component it names.
    #[cfg(not(target_vendor = "apple"))]
    #[allow(clippy::too_many_arguments)]
    unsafe extern "C" fn CFCalendarComposeAbsoluteTime(
        calendar: CFTypeRef,
        at: *mut f64,
        description: *const std::ffi::c_char,
        in0: i32,
        in1: i32,
        in2: i32,
        in3: i32,
        in4: i32,
        in5: i32,
        in6: i32,
        in7: i32,
    ) -> u8 {
        let Some(wanted) = (unsafe { components(description) }) else {
            return 0;
        };
        if at.is_null() {
            return 0;
        }
        if wanted.len() > MAX_COMPONENTS {
            objc::fail!(
                "CFCalendarComposeAbsoluteTime: {} components is more than the {MAX_COMPONENTS} \
                 this runtime reads out of a variadic call",
                wanted.len()
            );
        }
        let ins = [in0, in1, in2, in3, in4, in5, in6, in7];
        // The day and the month start at one, so a description that names
        // neither composes the first of January rather than a zeroth day.
        let mut date = corefoundation::calendar::GregorianDate {
            year: 2001,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0.0,
        };
        for (which, value) in wanted.iter().zip(ins) {
            match which {
                b'y' => date.year = value,
                b'M' => date.month = value as i8,
                b'd' => date.day = value as i8,
                b'H' => date.hour = value as i8,
                b'm' => date.minute = value as i8,
                b's' => date.second = f64::from(value),
                // The era, which is one for every date this tree places.
                b'G' => {}
                other => objc::fail!(
                    "CFCalendarComposeAbsoluteTime: component '{}' is not one this runtime \
                     composes from",
                    *other as char
                ),
            }
        }
        // SAFETY: a calendar this runtime made.
        let timezone = unsafe { zone_of(calendar) };
        // SAFETY: null or a time zone this tree made; `at` is writable.
        unsafe {
            *at = corefoundation::calendar::gregorian_date_get_absolute_time(date, timezone);
        }
        1
    }

    /// `CFStringRef CFLocaleCopyDisplayNameForPropertyValue(CFLocaleRef,
    /// CFLocaleKey, CFStringRef value)`
    ///
    /// Nil, always, and deliberately: a display name is the *translated* name of
    /// a language or a country - "Deutsch" for `de`, "États-Unis" for `US` - and
    /// that is CLDR data this tree does not carry. Nil is the documented answer
    /// for a value the locale cannot name, and a caller falls back to its own
    /// tables; an English name returned for a French locale would not be a
    /// fallback, it would be a wrong answer the caller cannot detect.
    unsafe extern "C" fn CFLocaleCopyDisplayNameForPropertyValue(
        _locale: CFTypeRef,
        _key: CFTypeRef,
        _value: CFTypeRef,
    ) -> CFTypeRef {
        std::ptr::null()
    }

    /// `CFNumberFormatterKey`/`CFDateFormatterKey` names. Each is its own symbol
    /// without the leading `k`, which is how CoreFoundation spells them.
    const CURRENCY_SYMBOL: &str = "kCFNumberFormatterCurrencySymbol";
    const GROUPING_SIZE: &str = "kCFNumberFormatterGroupingSize";
    // These two carry a `Key` suffix their symbols do not.
    const MAX_FRACTION_DIGITS: &str = "kCFNumberFormatterMaxFractionDigitsKey";
    const MIN_FRACTION_DIGITS: &str = "kCFNumberFormatterMinFractionDigitsKey";
    const VERY_SHORT_MONTH_SYMBOLS: &str = "kCFDateFormatterVeryShortMonthSymbols";
    const VERY_SHORT_STANDALONE_MONTH_SYMBOLS: &str =
        "kCFDateFormatterVeryShortStandaloneMonthSymbols";
    const VERY_SHORT_WEEKDAY_SYMBOLS: &str = "kCFDateFormatterVeryShortWeekdaySymbols";
    const VERY_SHORT_STANDALONE_WEEKDAY_SYMBOLS: &str =
        "kCFDateFormatterVeryShortStandaloneWeekdaySymbols";
    const MONTH_SYMBOLS: &str = "kCFDateFormatterMonthSymbols";
    const SHORT_MONTH_SYMBOLS: &str = "kCFDateFormatterShortMonthSymbols";
    const STANDALONE_MONTH_SYMBOLS: &str = "kCFDateFormatterStandaloneMonthSymbols";
    const SHORT_STANDALONE_MONTH_SYMBOLS: &str = "kCFDateFormatterShortStandaloneMonthSymbols";
    const WEEKDAY_SYMBOLS: &str = "kCFDateFormatterWeekdaySymbols";
    const SHORT_WEEKDAY_SYMBOLS: &str = "kCFDateFormatterShortWeekdaySymbols";
    const STANDALONE_WEEKDAY_SYMBOLS: &str = "kCFDateFormatterStandaloneWeekdaySymbols";
    const SHORT_STANDALONE_WEEKDAY_SYMBOLS: &str = "kCFDateFormatterShortStandaloneWeekdaySymbols";
    const AM_SYMBOL: &str = "kCFDateFormatterAMSymbol";
    const PM_SYMBOL: &str = "kCFDateFormatterPMSymbol";

    /// The property-key globals, as `(Mach-O name, value)`.
    ///
    /// Every one is a `CFStringRef` **variable**, so each goes through a cell -
    /// an unresolved one binds to zero and the guest passes address zero as the
    /// key. The value is the key's own name, which is what CoreFoundation's is.
    pub const KEYS: &[(&str, &str)] = &[
        ("_kCFNumberFormatterCurrencySymbol", CURRENCY_SYMBOL),
        ("_kCFNumberFormatterGroupingSize", GROUPING_SIZE),
        ("_kCFNumberFormatterMaxFractionDigits", MAX_FRACTION_DIGITS),
        ("_kCFNumberFormatterMinFractionDigits", MIN_FRACTION_DIGITS),
        (
            "_kCFDateFormatterVeryShortMonthSymbols",
            VERY_SHORT_MONTH_SYMBOLS,
        ),
        (
            "_kCFDateFormatterVeryShortStandaloneMonthSymbols",
            VERY_SHORT_STANDALONE_MONTH_SYMBOLS,
        ),
        (
            "_kCFDateFormatterVeryShortWeekdaySymbols",
            VERY_SHORT_WEEKDAY_SYMBOLS,
        ),
        (
            "_kCFDateFormatterVeryShortStandaloneWeekdaySymbols",
            VERY_SHORT_STANDALONE_WEEKDAY_SYMBOLS,
        ),
        ("_kCFDateFormatterMonthSymbols", MONTH_SYMBOLS),
        ("_kCFDateFormatterShortMonthSymbols", SHORT_MONTH_SYMBOLS),
        (
            "_kCFDateFormatterStandaloneMonthSymbols",
            STANDALONE_MONTH_SYMBOLS,
        ),
        (
            "_kCFDateFormatterShortStandaloneMonthSymbols",
            SHORT_STANDALONE_MONTH_SYMBOLS,
        ),
        ("_kCFDateFormatterWeekdaySymbols", WEEKDAY_SYMBOLS),
        (
            "_kCFDateFormatterShortWeekdaySymbols",
            SHORT_WEEKDAY_SYMBOLS,
        ),
        (
            "_kCFDateFormatterStandaloneWeekdaySymbols",
            STANDALONE_WEEKDAY_SYMBOLS,
        ),
        (
            "_kCFDateFormatterShortStandaloneWeekdaySymbols",
            SHORT_STANDALONE_WEEKDAY_SYMBOLS,
        ),
        ("_kCFDateFormatterAMSymbol", AM_SYMBOL),
        ("_kCFDateFormatterPMSymbol", PM_SYMBOL),
    ];

    exports::exports! {
        functions {
            "CFNumberFormatterCreate" => CFNumberFormatterCreate,
            "CFNumberFormatterSetProperty" => CFNumberFormatterSetProperty,
            "CFNumberFormatterCopyProperty" => CFNumberFormatterCopyProperty,
            "CFNumberFormatterCreateStringWithNumber" => CFNumberFormatterCreateStringWithNumber,
            "CFNumberFormatterCreateStringWithValue" => CFNumberFormatterCreateStringWithValue,
            "CFDateFormatterCreate" => CFDateFormatterCreate,
            "CFDateFormatterGetFormat" => CFDateFormatterGetFormat,
            "CFDateFormatterCreateStringWithDate" => CFDateFormatterCreateStringWithDate,
            "CFDateFormatterCopyProperty" => CFDateFormatterCopyProperty,
            "CFDateFormatterCreateStringWithAbsoluteTime" => CFDateFormatterCreateStringWithAbsoluteTime,
            "CFDateFormatterSetFormat" => CFDateFormatterSetFormat,
            "CFCalendarCopyCurrent" => CFCalendarCopyCurrent,
            "CFCalendarCreateWithIdentifier" => CFCalendarCreateWithIdentifier,
            "CFCalendarGetIdentifier" => CFCalendarGetIdentifier,
            "CFCalendarCopyTimeZone" => CFCalendarCopyTimeZone,
            "CFCalendarSetTimeZone" => CFCalendarSetTimeZone,
            #[cfg(not(target_vendor = "apple"))]
            "CFCalendarDecomposeAbsoluteTime" => CFCalendarDecomposeAbsoluteTime,
            #[cfg(not(target_vendor = "apple"))]
            "CFCalendarComposeAbsoluteTime" => CFCalendarComposeAbsoluteTime,
            "CFCalendarGetFirstWeekday" => CFCalendarGetFirstWeekday,
            "CFLocaleCopyDisplayNameForPropertyValue" => CFLocaleCopyDisplayNameForPropertyValue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decimal_style_groups_by_thousands() {
        let format = NumberFormat {
            style: number_style::DECIMAL,
            ..Default::default()
        };
        assert_eq!(format.format(1234567.0, true), "1,234,567");
        assert_eq!(format.format(-1234.0, true), "-1,234");
        assert_eq!(format.format(999.0, true), "999");
    }

    /// The case Qt uses to ask "which character is the digit zero here": no
    /// style, the integer zero, and the answer has to be exactly one digit.
    #[test]
    fn no_style_writes_a_bare_number() {
        let format = NumberFormat {
            style: number_style::NONE,
            ..Default::default()
        };
        assert_eq!(format.format(0.0, true), "0");
        assert_eq!(format.format(1234.0, true), "1234", "no grouping separator");
    }

    #[test]
    fn a_currency_keeps_two_places_and_its_symbol() {
        let mut format = NumberFormat {
            style: number_style::CURRENCY,
            ..Default::default()
        };
        assert_eq!(format.format(1234.5, false), "$1,234.50");
        assert_eq!(format.format(-2.0, true), "-$2.00");
        format.currency_symbol = Some("\u{a3}".to_string());
        assert_eq!(format.format(3.0, true), "\u{a3}3.00");
        format.style = number_style::CURRENCY_ACCOUNTING;
        assert_eq!(format.format(-3.0, true), "(\u{a3}3.00)");
    }

    /// CrossOver's ratings: a timestamp read first without its zone, which
    /// stops short of the end, so the caller retries with one.
    #[test]
    fn a_pattern_reads_a_prefix_and_says_how_much() {
        let text = "2025-03-04T05:06:07+0000";
        let (parsed, read) =
            parse_pattern_prefix("yyyy'-'MM'-'dd'T'HH':'mm':'ss", text).expect("a timestamp");
        assert_eq!(read, 19);
        assert_eq!(
            (parsed.year, parsed.month, parsed.day),
            (Some(2025), Some(3), Some(4))
        );
        assert!(parse_pattern("yyyy'-'MM'-'dd'T'HH':'mm':'ss", text).is_none());
        let (_, read) =
            parse_pattern_prefix("yyyy'-'MM'-'dd'T'HH':'mm':'ssZZZ", text).expect("with its zone");
        assert_eq!(read, text.len());
    }

    /// The patterns are what a caller parses, so their shape is the interface.
    #[test]
    fn the_patterns_name_each_style() {
        let pattern = |date, time| DateFormat::styled(date, time).pattern();
        assert_eq!(pattern(date_style::SHORT, date_style::NONE), "M/d/yy");
        assert_eq!(
            pattern(date_style::FULL, date_style::NONE),
            "EEEE, MMMM d, y"
        );
        assert_eq!(pattern(date_style::NONE, date_style::SHORT), "h:mm a");
        assert_eq!(
            pattern(date_style::MEDIUM, date_style::SHORT),
            "MMM d, y, h:mm a"
        );
        assert_eq!(pattern(date_style::NONE, date_style::NONE), "");
    }

    #[test]
    fn a_pattern_writes_each_field_in_place() {
        // 2001-02-03 04:05:06.789 UTC.
        let when = 981_173_106.789;
        assert_eq!(
            render_pattern("yyyy-MM-dd_HH:mm:ss.SSS", when, 0),
            "2001-02-03_04:05:06.789"
        );
        assert_eq!(
            render_pattern("EEE, d MMM yy h a", when, 0),
            "Sat, 3 Feb 01 4 AM"
        );
        assert_eq!(
            render_pattern("'at' HH 'o''clock' Z", when, 3600),
            "at 05 o'clock +0100"
        );
    }

    /// Midnight and noon are the two a twelve-hour clock gets wrong.
    #[test]
    fn twelve_hour_time_names_midnight_and_noon() {
        // 1970-01-01 in UTC, so the test is about the arithmetic rather than
        // about this host's time zone.
        let format = DateFormat::styled(date_style::NONE, date_style::SHORT);
        let midnight = civil(0.0);
        let hour = match midnight.tm_hour % 12 {
            0 => 12,
            other => other,
        };
        assert!((1..=12).contains(&hour), "a twelve-hour clock has no zero");
        // And the formatter never writes an hour outside that range.
        for step in 0..24 {
            let text = format.format(step as f64 * 3600.0);
            let written: i32 = text.split(':').next().unwrap().parse().unwrap();
            assert!((1..=12).contains(&written), "{text}");
            assert!(text.ends_with(" AM") || text.ends_with(" PM"), "{text}");
        }
    }

    #[test]
    fn a_week_starts_on_sunday_in_the_states_and_monday_in_europe() {
        assert_eq!(first_weekday("US"), 1);
        assert_eq!(first_weekday("DE"), 2);
        assert_eq!(first_weekday("FR"), 2);
        assert_eq!(first_weekday("JP"), 1);
    }
}
