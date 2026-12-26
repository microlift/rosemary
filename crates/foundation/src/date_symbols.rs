//! `NSDateFormatter`'s symbol arrays, `+dateFormatFromTemplate:` and
//! `-[NSCalendar firstWeekday]`: the English this runtime's dates are in.

use corefoundation::callbacks::Policy;
use objc::object::Id;
use objc::sel::Sel;

use crate::formatter::{MONTHS, WEEKDAYS};

fn text(value: &str) -> Id {
    objc::arc::autorelease(crate::string::from_str(value))
}

fn texts<'a>(values: impl Iterator<Item = &'a str>) -> Id {
    let strings: Vec<Id> = values.map(crate::string::from_str).collect();
    let values: Vec<_> = strings.iter().map(|s| *s as *const _).collect();
    let array =
        corefoundation::collections::new_array(&values, Policy::from_type_callbacks(), false);
    for string in strings {
        objc::arc::release(string);
    }
    objc::arc::autorelease(array as Id)
}

fn initials(names: &[(&'static str, &'static str)]) -> Id {
    texts(names.iter().map(|(long, _)| &long[..1]))
}

unsafe extern "C" fn months(_receiver: Id, _sel: Sel) -> Id {
    texts(MONTHS.iter().map(|(long, _)| *long))
}

unsafe extern "C" fn short_months(_receiver: Id, _sel: Sel) -> Id {
    texts(MONTHS.iter().map(|(_, short)| *short))
}

unsafe extern "C" fn very_short_months(_receiver: Id, _sel: Sel) -> Id {
    initials(&MONTHS)
}

unsafe extern "C" fn weekdays(_receiver: Id, _sel: Sel) -> Id {
    texts(WEEKDAYS.iter().map(|(long, _)| *long))
}

unsafe extern "C" fn short_weekdays(_receiver: Id, _sel: Sel) -> Id {
    texts(WEEKDAYS.iter().map(|(_, short)| *short))
}

unsafe extern "C" fn very_short_weekdays(_receiver: Id, _sel: Sel) -> Id {
    initials(&WEEKDAYS)
}

unsafe extern "C" fn am_symbol(_receiver: Id, _sel: Sel) -> Id {
    text("AM")
}

unsafe extern "C" fn pm_symbol(_receiver: Id, _sel: Sel) -> Id {
    text("PM")
}

/// The pattern American English writes the fields of `template` in, or `None`
/// for one with a field this does not know the place of.
fn pattern(template: &str) -> Option<String> {
    /// A month spelled with a name rather than digits.
    const NAMED: usize = 3;
    let mut fields: Vec<(char, usize)> = Vec::new();
    for letter in template.chars().filter(|c| c.is_ascii_alphabetic()) {
        // The locale's own hour, which here is the twelve-hour one, and the
        // standalone forms, which English writes alike.
        let letter = match letter {
            'j' => 'h',
            'L' => 'M',
            'c' | 'e' => 'E',
            other => other,
        };
        match fields.iter_mut().find(|(have, _)| *have == letter) {
            Some((_, count)) => *count += 1,
            None => fields.push((letter, 1)),
        }
    }
    let mut take = |letter: char| {
        let at = fields.iter().position(|(have, _)| *have == letter)?;
        Some(fields.remove(at).1)
    };
    let written = |letter: char, count: usize| letter.to_string().repeat(count);

    let weekday = take('E').map(|count| written('E', count));
    let (month, day, year) = (take('M'), take('d'), take('y'));
    let day = day.map(|count| written('d', count));
    let year = year.map(|count| written('y', count));
    let date = match month {
        Some(count) if count >= NAMED => {
            let month_day = [Some(written('M', count)), day.clone()];
            let month_day = month_day.into_iter().flatten().collect::<Vec<_>>();
            let separator = if day.is_some() { ", " } else { " " };
            [Some(month_day.join(" ")), year]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(separator)
        }
        _ => [month.map(|count| written('M', count)), day, year]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("/"),
    };

    let twelve = take('h');
    let hour = match (twelve, take('H')) {
        (Some(count), _) => Some(written('h', count)),
        // Twenty-four-hour time is written with two digits.
        (None, Some(_)) => Some(written('H', 2)),
        (None, None) => None,
    };
    let minute = take('m').map(|_| written('m', 2));
    let second = take('s').map(|_| written('s', 2));
    let mut time = [hour, minute, second]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(":");
    take('a');
    if twelve.is_some() {
        // A narrow no-break space, as CLDR has had since version 42.
        time.push_str("\u{202f}a");
    }
    for zone in ['z', 'v'] {
        if let Some(count) = take(zone) {
            time = [time, written(zone, count)].join(" ").trim().to_owned();
        }
    }
    if !fields.is_empty() {
        return None;
    }
    let join = |first: String, separator: &str, second: String| match first.is_empty()
        || second.is_empty()
    {
        true => first + &second,
        false => [first, second].join(separator),
    };
    let between = match (date.is_empty(), month.is_some_and(|count| count >= NAMED)) {
        (true, _) => " ",
        (false, true) => " 'at' ",
        (false, false) => ", ",
    };
    let date = join(weekday.unwrap_or_default(), ", ", date);
    Some(join(date, between, time))
}

/// `+[NSDateFormatter dateFormatFromTemplate:options:locale:]`.
unsafe extern "C" fn format_from_template(
    _class: Id,
    _sel: Sel,
    template: Id,
    _options: usize,
    _locale: Id,
) -> Id {
    // SAFETY: a string or nil, by the prototype.
    let template = unsafe { crate::string::bytes(template) };
    let template = String::from_utf8_lossy(&template);
    match pattern(&template) {
        Some(pattern) => text(&pattern),
        None => {
            eprintln!(
                "rosemary: foundation: +dateFormatFromTemplate: cannot order the fields of \
                 {template:?}"
            );
            std::ptr::null_mut()
        }
    }
}

pub(crate) fn install() {
    let class = objc::class::lookup(c"NSDateFormatter").expect("registered by date_class");
    crate::define::class_methods!(class, {
        "dateFormatFromTemplate:options:locale:" => format_from_template, c"@40@0:8@16Q24@32";
    });
    crate::define::methods!(class, {
        "monthSymbols" => months, c"@16@0:8";
        "standaloneMonthSymbols" => months, c"@16@0:8";
        "shortMonthSymbols" => short_months, c"@16@0:8";
        "shortStandaloneMonthSymbols" => short_months, c"@16@0:8";
        "veryShortMonthSymbols" => very_short_months, c"@16@0:8";
        "veryShortStandaloneMonthSymbols" => very_short_months, c"@16@0:8";
        "weekdaySymbols" => weekdays, c"@16@0:8";
        "standaloneWeekdaySymbols" => weekdays, c"@16@0:8";
        "shortWeekdaySymbols" => short_weekdays, c"@16@0:8";
        "shortStandaloneWeekdaySymbols" => short_weekdays, c"@16@0:8";
        "veryShortWeekdaySymbols" => very_short_weekdays, c"@16@0:8";
        "veryShortStandaloneWeekdaySymbols" => very_short_weekdays, c"@16@0:8";
        "AMSymbol" => am_symbol, c"@16@0:8";
        "PMSymbol" => pm_symbol, c"@16@0:8";
    });
}

#[cfg(test)]
mod tests {
    use super::pattern;

    /// Each as macOS answers it for `en_US`.
    #[test]
    fn a_template_is_ordered_as_american_english_writes_it() {
        for (template, expected) in [
            ("yyyyMMMM", "MMMM yyyy"),
            ("yMMMd", "MMM d, y"),
            ("yMMMMEEEEd", "EEEE, MMMM d, y"),
            ("yMd", "M/d/y"),
            ("MMMMd", "MMMM d"),
            ("jmm", "h:mm\u{202f}a"),
            ("yMMMdjmm", "MMM d, y 'at' h:mm\u{202f}a"),
            ("EEEEjmm", "EEEE h:mm\u{202f}a"),
            ("Hm", "HH:mm"),
        ] {
            assert_eq!(pattern(template).as_deref(), Some(expected), "{template}");
        }
        assert_eq!(pattern("yQQQ"), None);
    }
}
