//! Time zones as `TZ` names them: `EST5EDT,M3.2.0,M11.1.0`.
//!
//! FIXME (ACCURACY): the names of a zone database, such as `Europe/Paris`, are not
//! known, as Windows has none. They are taken for UTC, as a C library without its
//! database takes them.

use std::collections::HashMap;
use std::ffi::{CStr, CString};

use super::c_char;
use super::lock::Mutex;
use super::time::{DAY, days_from_civil, year_of};

const HOUR: i64 = 60 * 60;
/// When a change comes unless a rule says otherwise.
const CHANGE_AT: i64 = 2 * HOUR;
/// The rules POSIX leaves open and C libraries take: those of the United States.
const USUAL_RULES: &str = ",M3.2.0,M11.1.0";

/// The day of a year on which a zone changes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Day {
    /// `Jn`: from 1, and never counting 29 February.
    Julian(i64),
    /// `n`: from 0, counting it.
    Ordinal(i64),
    /// `Mm.w.d`: the `w`th weekday `d` of a month, of which the 5th is the last.
    Weekday { month: i64, week: i64, day: i64 },
}

impl Day {
    /// The day it falls on in `year`, counted from 1970.
    fn in_year(self, year: i64) -> i64 {
        let first = days_from_civil(year, 1, 1);
        match self {
            Day::Julian(day) => {
                /// The last day before the one a leap year adds.
                const FEBRUARY_28: i64 = 59;
                let leap = days_from_civil(year, 3, 1) - first > FEBRUARY_28;
                first + day - i64::from(!(leap && day > FEBRUARY_28))
            }
            Day::Ordinal(day) => first + day,
            Day::Weekday { month, week, day } => {
                /// 1 January 1970 was a Thursday.
                const EPOCH_WEEKDAY: i64 = 4;
                let start = days_from_civil(year, month, 1);
                let end = days_from_civil(year + month / 12, month % 12 + 1, 1);
                let found = start + (day - start - EPOCH_WEEKDAY).rem_euclid(7) + (week - 1) * 7;
                if found >= end { found - 7 } else { found }
            }
        }
    }
}

/// One of the times a zone keeps.
#[derive(Clone, Copy, Debug)]
pub(super) struct Period {
    pub name: &'static CStr,
    /// Seconds east of Greenwich.
    pub offset: i64,
}

#[derive(Clone, Copy, Debug)]
struct Summer {
    period: Period,
    /// The day it starts and the one it ends, with the wall clock's time then.
    changes: [(Day, i64); 2],
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Zone {
    standard: Period,
    summer: Option<Summer>,
}

const UTC: Zone = Zone {
    standard: Period {
        name: c"UTC",
        offset: 0,
    },
    summer: None,
};

impl Zone {
    /// What `TZ` says, or `None` when it is not set.
    pub fn chosen() -> Option<Zone> {
        static LAST: Mutex<Option<(std::ffi::OsString, Zone)>> = Mutex::new(None);
        let text = std::env::var_os("TZ")?;
        let mut last = LAST.lock();
        if let Some((_, zone)) = last.as_ref().filter(|(of, _)| *of == text) {
            return Some(*zone);
        }
        let zone = text.to_str().and_then(Zone::parse).unwrap_or(UTC);
        *last = Some((text, zone));
        Some(zone)
    }

    fn parse(text: &str) -> Option<Zone> {
        let mut text = text.strip_prefix(':').unwrap_or(text);
        let standard = Period {
            name: name(&mut text)?,
            offset: -clock(&mut text)?,
        };
        if text.is_empty() {
            return Some(Zone {
                standard,
                summer: None,
            });
        }
        let name = name(&mut text)?;
        let offset = match text.as_bytes().first() {
            None | Some(b',') => standard.offset + HOUR,
            _ => -clock(&mut text)?,
        };
        let mut rules = if text.is_empty() { USUAL_RULES } else { text };
        let changes = [change(&mut rules)?, change(&mut rules)?];
        rules.is_empty().then_some(Zone {
            standard,
            summer: Some(Summer {
                period: Period { name, offset },
                changes,
            }),
        })
    }

    /// The zone's own time, and the one it changes to if it does.
    pub fn periods(&self) -> (Period, Option<Period>) {
        (self.standard, self.summer.map(|summer| summer.period))
    }

    /// What it keeps at `time`, and whether that is its summer time.
    pub fn at(&self, time: i64) -> (Period, bool) {
        let Some(Summer { period, changes }) = self.summer else {
            return (self.standard, false);
        };
        let year = year_of((time + self.standard.offset).div_euclid(DAY));
        let when = |(day, clock): (Day, i64), before: Period| {
            day.in_year(year) * DAY + clock - before.offset
        };
        let (start, end) = (when(changes[0], self.standard), when(changes[1], period));
        // South of the equator it goes on over the new year.
        let summer = match start < end {
            true => (start..end).contains(&time),
            false => !(end..start).contains(&time),
        };
        match summer {
            true => (period, true),
            false => (self.standard, false),
        }
    }

    /// The time at which its clocks show `wall`, in seconds as if that were UTC.
    /// `summer` is `tm_isdst`: whether it is meant as summer time, if not negative.
    pub fn time_of(&self, wall: i64, summer: i32) -> i64 {
        let standard = wall - self.standard.offset;
        let Some(Summer { period, .. }) = self.summer else {
            return standard;
        };
        let in_summer = wall - period.offset;
        match summer {
            0 => standard,
            1.. => in_summer,
            _ if self.at(in_summer).1 => in_summer,
            _ => standard,
        }
    }
}

/// `text` as a string that stays: there are as many as there are zones.
fn kept(text: &str) -> Option<&'static CStr> {
    static NAMES: Mutex<Option<HashMap<String, &'static CStr>>> = Mutex::new(None);
    let mut names = NAMES.lock();
    let names = names.get_or_insert_default();
    if let Some(name) = names.get(text) {
        return Some(name);
    }
    let name: &'static CStr = Box::leak(CString::new(text).ok()?.into_boxed_c_str());
    names.insert(text.to_owned(), name);
    Some(name)
}

/// Takes a zone's name: letters, or anything between angle brackets.
fn name(text: &mut &str) -> Option<&'static CStr> {
    /// What POSIX has a name be at least.
    const SHORTEST: usize = 3;
    let (name, rest) = match text.strip_prefix('<') {
        Some(quoted) => quoted.split_once('>')?,
        None => {
            let other = |c: char| !c.is_ascii_alphabetic();
            text.split_at(text.find(other).unwrap_or(text.len()))
        }
    };
    *text = rest;
    if name.len() < SHORTEST {
        return None;
    }
    kept(name)
}

fn number(text: &mut &str) -> Option<i64> {
    let other = |c: char| !c.is_ascii_digit();
    let (digits, rest) = text.split_at(text.find(other).unwrap_or(text.len()));
    *text = rest;
    digits.parse().ok()
}

/// Takes `[+-]hh[:mm[:ss]]`, in seconds.
fn clock(text: &mut &str) -> Option<i64> {
    /// What a rule may say, so that a change can be told from another day's.
    const MOST_HOURS: i64 = 167;
    let negative = text.starts_with('-');
    *text = text.strip_prefix(['+', '-']).unwrap_or(text);
    let mut total = number(text).filter(|hours| *hours <= MOST_HOURS)? * HOUR;
    for unit in [60, 1] {
        let Some(rest) = text.strip_prefix(':') else {
            break;
        };
        *text = rest;
        total += number(text).filter(|part| *part < 60)? * unit;
    }
    Some(if negative { -total } else { total })
}

/// Takes `,date[/time]`.
fn change(text: &mut &str) -> Option<(Day, i64)> {
    *text = text.strip_prefix(',')?;
    let day = if let Some(rest) = text.strip_prefix('J') {
        *text = rest;
        Day::Julian(number(text).filter(|day| (1..=365).contains(day))?)
    } else if let Some(rest) = text.strip_prefix('M') {
        *text = rest;
        let mut parts = [0; 3];
        for (at, part) in parts.iter_mut().enumerate() {
            if at != 0 {
                *text = text.strip_prefix('.')?;
            }
            *part = number(text)?;
        }
        let [month, week, day] = parts;
        let known = (1..=12).contains(&month) && (1..=5).contains(&week) && day < 7;
        known.then_some(Day::Weekday { month, week, day })?
    } else {
        Day::Ordinal(number(text).filter(|day| *day <= 365)?)
    };
    let at = match text.strip_prefix('/') {
        Some(rest) => {
            *text = rest;
            clock(text)?
        }
        None => CHANGE_AT,
    };
    Some((day, at))
}

/// The abbreviation of the zone Windows calls `name`. It has only long names, whose
/// initials are the usual abbreviation where there is one.
pub(super) fn abbreviation(name: &str) -> *const c_char {
    let short: String = match name.contains(' ') {
        true => name
            .split(' ')
            .filter_map(|word| word.chars().next())
            .collect(),
        false => name.to_owned(),
    };
    kept(&short).unwrap_or_default().as_ptr()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Of 2024, as `date -u` gives them.
    const JANUARY_15: i64 = 1_705_276_800;
    const JULY_15: i64 = 1_721_001_600;

    fn at(zone: &str, time: i64) -> (String, i64, bool) {
        let (period, summer) = Zone::parse(zone).unwrap().at(time);
        let name = period.name.to_str().unwrap().to_owned();
        (name, period.offset, summer)
    }

    #[test]
    fn a_zone_keeps_standard_and_summer_time() {
        let new_york = "EST5EDT,M3.2.0,M11.1.0";
        assert_eq!(at(new_york, JANUARY_15), ("EST".into(), -5 * HOUR, false));
        assert_eq!(at(new_york, JULY_15), ("EDT".into(), -4 * HOUR, true));
        // 10 March and 3 November, at two by the clock of the time that ends.
        let (start, end) = (1_710_054_000, 1_730_613_600);
        assert!(!at(new_york, start - 1).2 && at(new_york, start).2);
        assert!(at(new_york, end - 1).2 && !at(new_york, end).2);
        assert_eq!(at("EST5EDT", start), at(new_york, start));
    }

    #[test]
    fn a_southern_summer_goes_over_the_new_year() {
        let sydney = "AEST-10AEDT,M10.1.0,M4.1.0/3";
        assert_eq!(at(sydney, JANUARY_15), ("AEDT".into(), 11 * HOUR, true));
        assert_eq!(at(sydney, JULY_15), ("AEST".into(), 10 * HOUR, false));
    }

    #[test]
    fn names_and_offsets_are_read_in_every_form() {
        let kathmandu = ("+0545".to_owned(), 5 * HOUR + 45 * 60, false);
        assert_eq!(at("<+0545>-5:45", JULY_15), kathmandu);
        assert_eq!(at(":UTC0", JULY_15), ("UTC".into(), 0, false));
        for unknown in ["", "UTC", "Europe/Paris", "EST5EDT,M13.1.0,M1.1.0", "A1"] {
            assert!(Zone::parse(unknown).is_none(), "{unknown}");
        }
    }

    #[test]
    fn a_day_is_found_with_and_without_29_february() {
        let march_1 = days_from_civil(2024, 3, 1);
        assert_eq!(Day::Julian(60).in_year(2024), march_1);
        assert_eq!(Day::Ordinal(60).in_year(2024), march_1);
        assert_eq!(Day::Julian(60).in_year(2023), days_from_civil(2023, 3, 1));
        assert_eq!(Day::Julian(59).in_year(2024), march_1 - 2);
        let last_sunday = Day::Weekday {
            month: 12,
            week: 5,
            day: 0,
        };
        assert_eq!(last_sunday.in_year(2024), days_from_civil(2024, 12, 29));
    }

    #[test]
    fn a_wall_clock_is_read_as_the_time_it_shows() {
        let zone = Zone::parse("EST5EDT").unwrap();
        for time in [JANUARY_15, JULY_15] {
            let wall = time + zone.at(time).0.offset;
            assert_eq!(zone.time_of(wall, -1), time);
        }
        // Half past one on 3 November comes twice.
        let wall = 1_730_597_400;
        assert_eq!(zone.time_of(wall, 0) - zone.time_of(wall, 1), HOUR);
    }
}
