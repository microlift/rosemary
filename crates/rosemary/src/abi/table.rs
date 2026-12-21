//! The C-variadic functions the runtime knows by name.
//!
//! Native execution denies these host imports on AAPCS64 hosts, where a
//! Darwin caller leaves the variadic tail in an ABI the host cannot read.

/// Every C-variadic function the runtime answers itself, by C name.
const VARIADIC: &[&str] = &[
    "CFCalendarDecomposeAbsoluteTime",
    "CFCalendarComposeAbsoluteTime",
    "NSLog",
    "NSRunAlertPanel",
    "__snprintf_chk",
    "__sprintf_chk",
    "__vsprintf_chk",
    "asl_log",
    "asprintf",
    "curl_easy_getinfo",
    "curl_easy_setopt",
    "dprintf",
    "err",
    "errx",
    "errc",
    "execl",
    "execlp",
    "execle",
    "fcntl",
    "fprintf",
    "fscanf",
    "ioctl",
    "printf",
    "rosemary_host_call_trampoline",
    "scanf",
    "snprintf",
    "sprintf",
    "sscanf",
    "syslog",
    "warn",
    "warnx",
    "warnc",
    "_os_log_internal",
    "CFStringCreateWithFormat",
];

/// Every C-variadic function the runtime answers itself.
pub fn variadic_names() -> impl Iterator<Item = &'static str> {
    VARIADIC.iter().copied()
}
