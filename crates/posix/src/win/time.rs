//! Clocks, sleeping and the calendar.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemTimeAsFileTime, GetSystemTimePreciseAsFileTime,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, GetThreadTimes,
};
use windows_sys::Win32::System::Time::{
    GetTimeZoneInformationForYear, SystemTimeToTzSpecificLocalTime, TIME_ZONE_INFORMATION,
    TzSpecificLocalTimeToSystemTime,
};

use super::errno::{Res, check, returning, status};
use super::file::{to_unix, units};
use super::zone::Zone;
use super::*;

const NANOS: i64 = 1_000_000_000;

/// A caller's `timespec`, refused as the kernel refuses one.
pub(crate) fn duration(time: &timespec) -> Res<Duration> {
    if !(0..NANOS).contains(&time.tv_nsec) {
        return Err(EINVAL);
    }
    let seconds = u64::try_from(time.tv_sec).map_err(|_| EINVAL)?;
    Ok(Duration::new(seconds, time.tv_nsec as u32))
}

pub(crate) fn timespec_of(time: Duration) -> timespec {
    timespec {
        tv_sec: time.as_secs() as time_t,
        tv_nsec: c_long::from(time.subsec_nanos()),
    }
}

pub(crate) fn realtime() -> timespec {
    let mut now = FILETIME::default();
    // SAFETY: a writable time.
    unsafe { GetSystemTimePreciseAsFileTime(&mut now) };
    to_unix(units(now))
}

/// The performance counter's rate, which is fixed at boot.
fn frequency() -> u64 {
    static RATE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| {
        let mut rate = 0;
        // SAFETY: a writable count.
        unsafe { QueryPerformanceFrequency(&mut rate) };
        rate.max(1) as u64
    })
}

fn monotonic() -> timespec {
    let mut count = 0;
    // SAFETY: a writable count.
    unsafe { QueryPerformanceCounter(&mut count) };
    let (count, rate) = (count as u64, frequency());
    let nanos = u128::from(count % rate) * NANOS as u128 / u128::from(rate);
    timespec {
        tv_sec: (count / rate) as time_t,
        tv_nsec: nanos as c_long,
    }
}

/// Kernel and user time together, which Windows counts in units of 100 ns.
fn spent(kernel: FILETIME, user: FILETIME) -> timespec {
    timespec_of(Duration::from_nanos(
        (units(kernel) + units(user)) as u64 * 100,
    ))
}

/// How long this process has run in the kernel and out of it.
pub(crate) fn process_times() -> Res<(FILETIME, FILETIME)> {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: four writable times.
    check(unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) })?;
    Ok((times[2], times[3]))
}

pub(crate) fn thread_times() -> Res<(FILETIME, FILETIME)> {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: four writable times.
    check(unsafe { GetThreadTimes(GetCurrentThread(), created, exited, kernel, user) })?;
    Ok((times[2], times[3]))
}

pub(crate) fn read_clock(clock: clockid_t) -> Res<timespec> {
    Ok(match clock {
        CLOCK_REALTIME => realtime(),
        CLOCK_REALTIME_COARSE => {
            let mut now = FILETIME::default();
            // SAFETY: a writable time.
            unsafe { GetSystemTimeAsFileTime(&mut now) };
            to_unix(units(now))
        }
        // The counter goes on while the machine sleeps, so it is `BOOTTIME`.
        // FIXME (ACCURACY): `MONOTONIC` leaves sleep out on Linux.
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_MONOTONIC_COARSE | CLOCK_BOOTTIME => {
            monotonic()
        }
        CLOCK_PROCESS_CPUTIME_ID => process_times().map(|(kernel, user)| spent(kernel, user))?,
        CLOCK_THREAD_CPUTIME_ID => thread_times().map(|(kernel, user)| spent(kernel, user))?,
        _ => return Err(EINVAL),
    })
}

/// Writes through a caller's pointer, which null makes `EFAULT`.
pub(crate) unsafe fn give<T>(out: *mut T, value: Res<T>) -> c_int {
    status(value.and_then(|value| {
        // SAFETY: the caller's object, or null.
        *unsafe { out.as_mut() }.ok_or(EFAULT)? = value;
        Ok(())
    }))
}

pub unsafe extern "C" fn clock_gettime(clock: clockid_t, out: *mut timespec) -> c_int {
    // SAFETY: the caller's object.
    unsafe { give(out, read_clock(clock)) }
}

pub unsafe extern "C" fn clock_getres(clock: clockid_t, out: *mut timespec) -> c_int {
    /// What the scheduler's tick is by default.
    const TICK: i64 = 15_625_000;
    let resolution = match clock {
        CLOCK_REALTIME => Ok(100),
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_BOOTTIME => {
            Ok((NANOS / frequency() as i64).max(1))
        }
        CLOCK_REALTIME_COARSE
        | CLOCK_MONOTONIC_COARSE
        | CLOCK_PROCESS_CPUTIME_ID
        | CLOCK_THREAD_CPUTIME_ID => Ok(TICK),
        _ => Err(EINVAL),
    };
    if out.is_null() {
        return status(resolution.map(drop));
    }
    // SAFETY: the caller's object.
    unsafe {
        give(
            out,
            resolution.map(|tv_nsec| timespec { tv_sec: 0, tv_nsec }),
        )
    }
}

/// Setting the clock is a privilege nothing here holds.
pub unsafe extern "C" fn clock_settime(_: clockid_t, _: *const timespec) -> c_int {
    status(Err(EPERM))
}

pub unsafe extern "C" fn gettimeofday(out: *mut timeval, _: *mut c_void) -> c_int {
    let now = realtime();
    // SAFETY: the caller's object.
    unsafe {
        give(
            out,
            Ok(timeval {
                tv_sec: now.tv_sec,
                tv_usec: now.tv_nsec / 1000,
            }),
        )
    }
}

pub unsafe extern "C" fn time(out: *mut time_t) -> time_t {
    let now = realtime().tv_sec;
    // SAFETY: the caller's object, or null.
    if let Some(out) = unsafe { out.as_mut() } {
        *out = now;
    }
    now
}

/// Sleeps until `deadline`, or until a signal's handler has run here.
fn sleep_until(deadline: Instant) -> Res<()> {
    super::poll::wait(&[], Some(deadline), false).map(drop)
}

/// The shortest sleep Windows' own wait can be trusted with; the rest is spun, since
/// a wait is rounded up to whole milliseconds.
const PRECISE: Duration = Duration::from_millis(2);

fn sleep_for(time: Duration) -> Res<()> {
    let deadline = Instant::now() + time;
    if time > PRECISE {
        sleep_until(deadline - PRECISE)?;
    }
    while Instant::now() < deadline {
        std::thread::yield_now();
    }
    Ok(())
}

pub unsafe extern "C" fn nanosleep(time: *const timespec, left: *mut timespec) -> c_int {
    // SAFETY: the caller's object, or null.
    let result = unsafe { time.as_ref() }
        .ok_or(EFAULT)
        .and_then(duration)
        .and_then(|time| {
            let deadline = Instant::now() + time;
            sleep_for(time).inspect_err(|_| {
                // SAFETY: as above.
                if let Some(left) = unsafe { left.as_mut() } {
                    *left = timespec_of(deadline.saturating_duration_since(Instant::now()));
                }
            })
        });
    status(result)
}

pub unsafe extern "C" fn clock_nanosleep(
    clock: clockid_t,
    flags: c_int,
    time: *const timespec,
    left: *mut timespec,
) -> c_int {
    // SAFETY: the caller's object, or null.
    let result = unsafe { time.as_ref() }
        .ok_or(EFAULT)
        .and_then(duration)
        .and_then(|time| {
            let relative = match flags & TIMER_ABSTIME {
                0 => time,
                _ => time.saturating_sub(duration(&read_clock(clock)?)?),
            };
            let deadline = Instant::now() + relative;
            sleep_for(relative).inspect_err(|_| {
                // SAFETY: as above.
                if let Some(left) = unsafe { left.as_mut() }.filter(|_| flags & TIMER_ABSTIME == 0)
                {
                    *left = timespec_of(deadline.saturating_duration_since(Instant::now()));
                }
            })
        });
    // This one returns its error.
    result.err().unwrap_or(0)
}

pub unsafe extern "C" fn usleep(micros: useconds_t) -> c_int {
    status(sleep_for(Duration::from_micros(u64::from(micros))))
}

pub unsafe extern "C" fn sleep(seconds: c_uint) -> c_uint {
    let deadline = Instant::now() + Duration::from_secs(u64::from(seconds));
    match sleep_until(deadline) {
        Ok(()) => 0,
        Err(_) => deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            .round() as c_uint,
    }
}

pub(super) const DAY: i64 = 24 * 60 * 60;

/// Days from 1970 to a proleptic Gregorian date, by Howard Hinnant's algorithm, whose
/// year starts in March.
pub(super) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = of_era * 365 + of_era / 4 - of_era / 100 + of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    (year + era * 400 + i64::from(month <= 2), month, day)
}

/// The year of a day counted from 1970.
pub(super) fn year_of(days: i64) -> i64 {
    civil_from_days(days).0
}

fn broken_down(time: time_t) -> Res<tm> {
    let (days, second) = (time.div_euclid(DAY), time.rem_euclid(DAY));
    let (year, month, day) = civil_from_days(days);
    Ok(tm {
        tm_sec: (second % 60) as c_int,
        tm_min: (second / 60 % 60) as c_int,
        tm_hour: (second / 3600) as c_int,
        tm_mday: day as c_int,
        tm_mon: (month - 1) as c_int,
        tm_year: c_int::try_from(year - 1900).map_err(|_| EOVERFLOW)?,
        tm_wday: (days + 4).rem_euclid(7) as c_int,
        tm_yday: (days - days_from_civil(year, 1, 1)) as c_int,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: c"GMT".as_ptr(),
    })
}

fn seconds_of(time: &tm) -> time_t {
    // A month out of range carries into the year, as `mktime` promises.
    let months = i64::from(time.tm_year) * 12 + i64::from(time.tm_mon);
    let (year, month) = (months.div_euclid(12) + 1900, months.rem_euclid(12) + 1);
    let days = days_from_civil(year, month, 1) + i64::from(time.tm_mday) - 1;
    days * DAY
        + i64::from(time.tm_hour) * 3600
        + i64::from(time.tm_min) * 60
        + i64::from(time.tm_sec)
}

/// `time` as Win32 has it, moved to a year its rules cover.
fn system_time(time: &tm) -> SYSTEMTIME {
    SYSTEMTIME {
        wYear: (time.tm_year + 1900).clamp(1601, 30827) as u16,
        wMonth: (time.tm_mon + 1) as u16,
        wDayOfWeek: time.tm_wday as u16,
        wDay: time.tm_mday as u16,
        wHour: time.tm_hour as u16,
        wMinute: time.tm_min as u16,
        wSecond: time.tm_sec as u16,
        wMilliseconds: 0,
    }
}

fn from_system_time(time: &SYSTEMTIME) -> time_t {
    // SAFETY: all integers and a pointer nothing reads.
    let mut out: tm = unsafe { std::mem::zeroed() };
    out.tm_year = c_int::from(time.wYear) - 1900;
    out.tm_mon = c_int::from(time.wMonth) - 1;
    out.tm_mday = c_int::from(time.wDay);
    out.tm_hour = c_int::from(time.wHour);
    out.tm_min = c_int::from(time.wMinute);
    out.tm_sec = c_int::from(time.wSecond);
    seconds_of(&out)
}

fn zone(year: u16) -> TIME_ZONE_INFORMATION {
    let mut zone = TIME_ZONE_INFORMATION::default();
    // SAFETY: a writable zone; null asks for the current one.
    unsafe { GetTimeZoneInformationForYear(year, std::ptr::null(), &mut zone) };
    zone
}

fn zone_name(name: &[u16]) -> *const c_char {
    super::zone::abbreviation(&super::path::from_wide(name).to_string_lossy())
}

fn local(time: time_t) -> Res<tm> {
    if let Some(zone) = Zone::chosen() {
        let (period, summer) = zone.at(time);
        let mut out = broken_down(time.checked_add(period.offset).ok_or(EOVERFLOW)?)?;
        out.tm_isdst = c_int::from(summer);
        out.tm_gmtoff = period.offset;
        out.tm_zone = period.name.as_ptr();
        return Ok(out);
    }
    let utc = system_time(&broken_down(time)?);
    let zone = zone(utc.wYear);
    let mut there = SYSTEMTIME::default();
    // SAFETY: a zone, a time and a writable one.
    let offset = match unsafe { SystemTimeToTzSpecificLocalTime(&zone, &utc, &mut there) } {
        0 => -i64::from(zone.Bias) * 60,
        _ => from_system_time(&there) - from_system_time(&utc),
    };
    let mut out = broken_down(time + offset)?;
    let daylight = offset == -i64::from(zone.Bias + zone.DaylightBias) * 60
        && zone.DaylightDate.wMonth != 0
        && zone.DaylightBias != zone.StandardBias;
    out.tm_isdst = c_int::from(daylight);
    out.tm_gmtoff = offset;
    out.tm_zone = zone_name(if daylight {
        &zone.DaylightName
    } else {
        &zone.StandardName
    });
    Ok(out)
}

unsafe fn convert(time: *const time_t, out: *mut tm, how: fn(time_t) -> Res<tm>) -> *mut tm {
    // SAFETY: the caller's objects.
    returning(
        unsafe {
            how(*time).map(|value| {
                *out = value;
                out
            })
        },
        std::ptr::null_mut(),
    )
}

pub unsafe extern "C" fn gmtime_r(time: *const time_t, out: *mut tm) -> *mut tm {
    // SAFETY: the caller's objects.
    unsafe { convert(time, out, broken_down) }
}

pub unsafe extern "C" fn localtime_r(time: *const time_t, out: *mut tm) -> *mut tm {
    // SAFETY: the caller's objects.
    unsafe { convert(time, out, local) }
}

thread_local! {
    /// What `gmtime` and `localtime` return.
    static STATIC: std::cell::UnsafeCell<tm> =
        // SAFETY: all integers and a pointer, for which zero is a value.
        const { std::cell::UnsafeCell::new(unsafe { std::mem::zeroed() }) };
}

pub unsafe extern "C" fn gmtime(time: *const time_t) -> *mut tm {
    // SAFETY: the caller's time and this thread's own object.
    STATIC.with(|out| unsafe { gmtime_r(time, out.get()) })
}

pub unsafe extern "C" fn localtime(time: *const time_t) -> *mut tm {
    // SAFETY: the caller's time and this thread's own object.
    STATIC.with(|out| unsafe { localtime_r(time, out.get()) })
}

pub unsafe extern "C" fn timegm(time: *mut tm) -> time_t {
    // SAFETY: the caller's object, normalized as promised.
    unsafe {
        let seconds = seconds_of(&*time);
        if let Ok(normal) = broken_down(seconds) {
            *time = normal;
        }
        seconds
    }
}

pub unsafe extern "C" fn mktime(time: *mut tm) -> time_t {
    // SAFETY: the caller's object, normalized as promised.
    unsafe {
        let wall = seconds_of(&*time);
        let result = broken_down(wall).and_then(|normal| {
            if let Some(zone) = Zone::chosen() {
                let seconds = zone.time_of(wall, (*time).tm_isdst);
                *time = local(seconds)?;
                return Ok(seconds);
            }
            let there = system_time(&normal);
            let mut utc = SYSTEMTIME::default();
            check(TzSpecificLocalTimeToSystemTime(
                &zone(there.wYear),
                &there,
                &mut utc,
            ))?;
            let seconds = from_system_time(&utc);
            *time = local(seconds)?;
            Ok(seconds)
        });
        returning(result, -1)
    }
}

pub unsafe extern "C" fn difftime(end: time_t, start: time_t) -> c_double {
    (end - start) as c_double
}

/// Processor time, in the millionths POSIX fixes `CLOCKS_PER_SEC` at.
pub unsafe extern "C" fn clock() -> clock_t {
    match read_clock(CLOCK_PROCESS_CPUTIME_ID) {
        Ok(time) => time.tv_sec * 1_000_000 + time.tv_nsec / 1000,
        Err(_) => -1,
    }
}

/// The C library's `timezone` and `tzname`, for a program that reads them.
#[allow(non_upper_case_globals)]
pub static mut timezone: c_long = 0;
#[allow(non_upper_case_globals)]
pub static mut tzname: [*mut c_char; 2] = [c"GMT".as_ptr().cast_mut(); 2];

pub unsafe extern "C" fn tzset() {
    // SAFETY: an object of this frame, and variables whose readers POSIX has wait.
    unsafe {
        if let Some(zone) = Zone::chosen() {
            let (standard, summer) = zone.periods();
            timezone = -standard.offset;
            tzname = [standard, summer.unwrap_or(standard)].map(|p| p.name.as_ptr().cast_mut());
            return;
        }
        let mut now = std::mem::zeroed();
        localtime_r(&time(std::ptr::null_mut()), &mut now);
        let zone = zone((now.tm_year + 1900) as u16);
        timezone = c_long::from(zone.Bias + zone.StandardBias) * 60;
        tzname = [&zone.StandardName, &zone.DaylightName].map(|name| zone_name(name).cast_mut());
    }
}

/// The 26 bytes `asctime` writes.
const ASCTIME: usize = 26;

pub unsafe extern "C" fn asctime_r(time: *const tm, out: *mut c_char) -> *mut c_char {
    // SAFETY: the caller's objects, `out` at least as long as POSIX has it.
    unsafe {
        match strftime(out, ASCTIME, c"%a %b %e %H:%M:%S %Y\n".as_ptr(), time) {
            0 => returning(Err(EOVERFLOW), std::ptr::null_mut()),
            _ => out,
        }
    }
}

pub unsafe extern "C" fn asctime(time: *const tm) -> *mut c_char {
    thread_local! {
        static TEXT: std::cell::UnsafeCell<[c_char; ASCTIME]> =
            const { std::cell::UnsafeCell::new([0; ASCTIME]) };
    }
    // SAFETY: the caller's object, and this thread's text.
    TEXT.with(|text| unsafe { asctime_r(time, text.get().cast()) })
}

pub unsafe extern "C" fn ctime_r(time: *const time_t, out: *mut c_char) -> *mut c_char {
    // SAFETY: the caller's objects and this frame's.
    unsafe {
        let mut there = std::mem::zeroed();
        match localtime_r(time, &mut there).is_null() {
            true => std::ptr::null_mut(),
            false => asctime_r(&there, out),
        }
    }
}

pub unsafe extern "C" fn ctime(time: *const time_t) -> *mut c_char {
    // SAFETY: the caller's object.
    unsafe {
        match localtime(time) {
            there if there.is_null() => std::ptr::null_mut(),
            there => asctime(there),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct tms {
    pub tms_utime: clock_t,
    pub tms_stime: clock_t,
    pub tms_cutime: clock_t,
    pub tms_cstime: clock_t,
}

pub unsafe extern "C" fn times(out: *mut tms) -> clock_t {
    /// What `sysconf(_SC_CLK_TCK)` answers.
    const PER_SECOND: c_long = 100;
    let ticks = |time: timeval| time.tv_sec * PER_SECOND + time.tv_usec / (1_000_000 / PER_SECOND);
    // SAFETY: the caller's object and this frame's.
    unsafe {
        let mut used: [rusage; 2] = std::mem::zeroed();
        if getrusage(RUSAGE_SELF, &mut used[0]) != 0
            || getrusage(RUSAGE_CHILDREN, &mut used[1]) != 0
        {
            return -1;
        }
        if let Some(out) = out.as_mut() {
            *out = tms {
                tms_utime: ticks(used[0].ru_utime),
                tms_stime: ticks(used[0].ru_stime),
                tms_cutime: ticks(used[1].ru_utime),
                tms_cstime: ticks(used[1].ru_stime),
            };
        }
        let mut now = std::mem::zeroed();
        clock_gettime(CLOCK_MONOTONIC, &mut now);
        now.tv_sec * PER_SECOND + now.tv_nsec / (1_000_000_000 / PER_SECOND)
    }
}
