//! `TZ`. On its own, as the environment is the whole process's.
#![cfg(windows)]

use std::ffi::CStr;

use posix::*;

#[test]
fn tz_chooses_the_zone_times_are_read_in() {
    // 15 July 2024, 12:00:00 UTC.
    const NOON: time_t = 1_721_044_800;
    for (zone, hour, seconds_west, names) in [
        (c"UTC", 12, 0, ["UTC", "UTC"]),
        (c"EST5EDT,M3.2.0,M11.1.0", 8, 5 * 3600, ["EST", "EDT"]),
        (c"JST-9", 21, -9 * 3600, ["JST", "JST"]),
    ] {
        unsafe {
            setenv(c"TZ".as_ptr(), zone.as_ptr(), 1);
            tzset();
            let mut there: tm = std::mem::zeroed();
            localtime_r(&NOON, &mut there);
            assert_eq!((there.tm_mday, there.tm_hour), (15, hour), "{zone:?}");
            there.tm_isdst = -1;
            assert_eq!(mktime(&mut there), NOON, "{zone:?}");
            let (west, given) = (timezone, tzname);
            assert_eq!(west, seconds_west);
            assert_eq!(
                given.map(|name| CStr::from_ptr(name).to_str().unwrap()),
                names
            );
        }
    }
}
