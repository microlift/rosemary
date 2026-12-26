#![cfg(any(target_os = "linux", windows))]

use std::ffi::{CStr, c_char, c_int};
use std::sync::atomic::{AtomicPtr, Ordering};

// Windows' C library has none, so they are this module's own.
#[cfg(windows)]
#[allow(non_upper_case_globals)]
mod vars {
    use super::{c_char, c_int};

    pub static mut optind: c_int = 1;
    pub static mut opterr: c_int = 1;
    pub static mut optopt: c_int = 0;
    pub static mut optarg: *mut c_char = std::ptr::null_mut();
}
#[cfg(windows)]
use vars::{optarg, opterr, optind, optopt};

#[cfg(not(windows))]
unsafe extern "C" {
    static mut optind: c_int;
    static mut opterr: c_int;
    static mut optopt: c_int;
    static mut optarg: *mut c_char;
}

static mut OPTRESET: c_int = 0;

/// Where in the current argument the next option letter is, as BSD's `place`.
static PLACE: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());

const BADCH: c_int = b'?' as c_int;
const BADARG: c_int = b':' as c_int;

fn complain(what: &str, letter: c_int) {
    // SAFETY: the runtime's own NUL-terminated name for the program.
    let name = unsafe { CStr::from_ptr(crate::progname::getprogname()) };
    let text = format!(
        "{}: {what} -- {}\n",
        name.to_string_lossy(),
        letter as u8 as char
    );
    // SAFETY: a buffer of the length given; stderr is unbuffered on Darwin,
    // so writing it directly keeps the order the guest would see.
    unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
}

/// `int getopt(int argc, char * const argv[], const char *optstring)`
///
/// # Safety
///
/// `argv` holds `argc` NUL-terminated strings and `optstring` is
/// NUL-terminated, as `getopt`'s own contract.
pub unsafe extern "C" fn getopt(
    argc: c_int,
    argv: *const *mut c_char,
    optstring: *const c_char,
) -> c_int {
    // SAFETY: the guest's globals and arguments, used the way BSD's `getopt`
    // uses them, on the guest's one thread of argument parsing.
    unsafe {
        let ostr = CStr::from_ptr(optstring).to_bytes();
        let mut place = PLACE.load(Ordering::Relaxed);
        let empty = place.is_null() || *place == 0;
        if OPTRESET != 0 || empty {
            OPTRESET = 0;
            if optind >= argc || optind < 0 {
                PLACE.store(std::ptr::null_mut(), Ordering::Relaxed);
                return -1;
            }
            place = *argv.add(optind as usize);
            if place.is_null() || *place != b'-' as c_char {
                // An operand, or the end: options are over.
                PLACE.store(std::ptr::null_mut(), Ordering::Relaxed);
                return -1;
            }
            place = place.add(1);
            optopt = *place as u8 as c_int;
            place = place.add(1);
            if optopt == b'-' as c_int && *place.sub(1) != 0 && *place == 0 {
                // "--" ends the options.
                optind += 1;
                PLACE.store(std::ptr::null_mut(), Ordering::Relaxed);
                return -1;
            }
            if optopt == 0 {
                // A lone "-": an option only for a program that asks for one.
                place = place.sub(1);
                if !ostr.contains(&b'-') {
                    PLACE.store(std::ptr::null_mut(), Ordering::Relaxed);
                    return -1;
                }
                optopt = b'-' as c_int;
            }
        } else {
            optopt = *place as u8 as c_int;
            place = place.add(1);
        }

        let wanted = (optopt != b':' as c_int)
            .then(|| ostr.iter().position(|b| *b as c_int == optopt))
            .flatten();
        let Some(at) = wanted else {
            if *place == 0 {
                optind += 1;
            }
            PLACE.store(place, Ordering::Relaxed);
            if opterr != 0 && ostr.first() != Some(&b':') {
                complain("illegal option", optopt);
            }
            return BADCH;
        };

        if ostr.get(at + 1) != Some(&b':') {
            optarg = std::ptr::null_mut();
            if *place == 0 {
                optind += 1;
            }
            PLACE.store(place, Ordering::Relaxed);
            return optopt;
        }
        if *place != 0 {
            // The rest of this argument is the option's.
            optarg = place;
        } else if ostr.get(at + 2) == Some(&b':') {
            // An optional argument, which is never the next one.
            optarg = std::ptr::null_mut();
        } else {
            optind += 1;
            if argc > optind {
                optarg = *argv.add(optind as usize);
            } else {
                PLACE.store(std::ptr::null_mut(), Ordering::Relaxed);
                if ostr.first() == Some(&b':') {
                    return BADARG;
                }
                if opterr != 0 {
                    complain("option requires an argument", optopt);
                }
                return BADCH;
            }
        }
        PLACE.store(std::ptr::null_mut(), Ordering::Relaxed);
        optind += 1;
        optopt
    }
}

/// `struct option`, the same on every libc.
#[cfg(windows)]
#[repr(C)]
pub struct LongOption {
    name: *const c_char,
    has_arg: c_int,
    flag: *mut c_int,
    val: c_int,
}

#[cfg(windows)]
mod long {
    use super::*;

    const NO_ARGUMENT: c_int = 0;
    const REQUIRED_ARGUMENT: c_int = 1;
    /// What an operand is returned as where they are asked for in order.
    const IN_ORDER: c_int = 1;

    /// Operands skipped to reach the argument being read: where they start, and it.
    static mut SKIPPED: Option<(c_int, c_int)> = None;

    fn say(message: &str, option: &str) {
        // SAFETY: the runtime's own NUL-terminated name for the program.
        let name = unsafe { CStr::from_ptr(crate::progname::getprogname()) };
        let text = format!("{}: {message}\n", name.to_string_lossy()).replace("%s", option);
        // SAFETY: a buffer of the length given.
        unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
    }

    /// Moves what has been read since the skipped operands to before them.
    ///
    /// # Safety
    ///
    /// `argv` is what the scan is over.
    unsafe fn settle(argv: *mut *mut c_char) {
        // SAFETY: indices within `argv`, on the thread that parses arguments.
        unsafe {
            let skipped = SKIPPED;
            SKIPPED = None;
            if let Some((first, read)) = skipped
                && first != read
            {
                let len = (optind - first) as usize;
                let moved = (optind - read) as usize;
                std::slice::from_raw_parts_mut(argv.add(first as usize), len).rotate_right(moved);
                optind = first + moved as c_int;
            }
        }
    }

    /// Reads the long option `text`, an argument without its dashes. `None` if there is
    /// none by that name and it may be letters instead.
    ///
    /// # Safety
    ///
    /// As [`super::getopt_long`], with `optind` past the argument.
    unsafe fn read(
        argc: c_int,
        argv: *const *mut c_char,
        text: *mut c_char,
        options: *const LongOption,
        index: *mut c_int,
        colon: bool,
        letters_too: bool,
    ) -> Option<c_int> {
        // SAFETY: the guest's arguments and table, which a nameless entry ends.
        unsafe {
            let whole = CStr::from_ptr(text).to_bytes();
            let len = whole.iter().position(|&b| b == b'=').unwrap_or(whole.len());
            let shown = String::from_utf8_lossy(&whole[..len]);
            let entries = (0..)
                .map(|i| (i, &*options.add(i)))
                .take_while(|(_, option)| !option.name.is_null());
            let mut found: Option<(usize, &LongOption)> = None;
            let mut ambiguous = false;
            for (i, option) in entries {
                let name = CStr::from_ptr(option.name).to_bytes();
                if name == &whole[..len] {
                    found = Some((i, option));
                    ambiguous = false;
                    break;
                }
                if !name.starts_with(&whole[..len]) || letters_too && len == 1 {
                    continue;
                }
                match found {
                    Some((_, other))
                        if (other.has_arg, other.flag, other.val)
                            != (option.has_arg, option.flag, option.val) =>
                    {
                        ambiguous = true;
                    }
                    Some(_) => {}
                    None => found = Some((i, option)),
                }
            }
            let report = |message: &str| {
                if opterr != 0 && !colon {
                    say(message, &shown);
                }
            };
            if ambiguous {
                report("ambiguous option -- %s");
                optopt = 0;
                return Some(BADCH);
            }
            let Some((i, option)) = found else {
                if letters_too {
                    return None;
                }
                report("unrecognized option `--%s'");
                optopt = 0;
                return Some(BADCH);
            };
            let given = whole.get(len).map(|_| text.add(len + 1));
            optarg = given.unwrap_or(std::ptr::null_mut());
            optopt = if option.flag.is_null() { option.val } else { 0 };
            if option.has_arg == NO_ARGUMENT && given.is_some() {
                report("option doesn't take an argument -- %s");
                return Some(if colon { BADARG } else { BADCH });
            }
            if option.has_arg == REQUIRED_ARGUMENT && given.is_none() {
                if optind >= argc {
                    report("option requires an argument -- %s");
                    return Some(if colon { BADARG } else { BADCH });
                }
                optarg = *argv.add(optind as usize);
                optind += 1;
            }
            if let Some(index) = index.as_mut() {
                *index = i as c_int;
            }
            Some(match option.flag.as_mut() {
                Some(flag) => {
                    *flag = option.val;
                    0
                }
                None => option.val,
            })
        }
    }

    /// # Safety
    ///
    /// As [`super::getopt_long`].
    pub unsafe fn scan(
        argc: c_int,
        argv: *const *mut c_char,
        optstring: *const c_char,
        options: *const LongOption,
        index: *mut c_int,
        only: bool,
    ) -> c_int {
        // SAFETY: the guest's globals and arguments, used the way BSD's `getopt_long`
        // uses them, on the guest's one thread of argument parsing.
        unsafe {
            let order = *optstring as u8;
            let letters = optstring.add(usize::from(matches!(order, b'+' | b'-')));
            let stop = order == b'+' || std::env::var_os("POSIXLY_CORRECT").is_some();
            let colon = *letters == b':' as c_char;
            if optind == 0 || OPTRESET != 0 {
                optind = optind.max(1);
                OPTRESET = 0;
                PLACE.store(std::ptr::null_mut(), Ordering::Relaxed);
                SKIPPED = None;
            }
            let place = PLACE.load(Ordering::Relaxed);
            if place.is_null() || *place == 0 {
                let first = optind;
                let is_option = |at: c_int| {
                    let text = CStr::from_ptr(*argv.add(at as usize)).to_bytes();
                    text.first() == Some(&b'-')
                        && (text.len() > 1 || CStr::from_ptr(letters).to_bytes().contains(&b'-'))
                };
                while optind < argc && !is_option(optind) {
                    if order == b'-' {
                        optarg = *argv.add(optind as usize);
                        optind += 1;
                        return IN_ORDER;
                    }
                    if stop {
                        return -1;
                    }
                    optind += 1;
                }
                if optind >= argc {
                    optind = first;
                    return -1;
                }
                SKIPPED = Some((first, optind));
                let argument = *argv.add(optind as usize);
                let bytes = CStr::from_ptr(argument).to_bytes();
                if bytes == b"--" {
                    optind += 1;
                    settle(argv.cast_mut());
                    return -1;
                }
                let dashes = bytes.iter().take(2).take_while(|&&b| b == b'-').count();
                if !options.is_null() && bytes.len() > 1 && (dashes == 2 || only) {
                    optind += 1;
                    let text = argument.add(dashes);
                    let letter = dashes == 1;
                    if let Some(result) = read(argc, argv, text, options, index, colon, letter) {
                        settle(argv.cast_mut());
                        return result;
                    }
                    optind -= 1;
                }
            }
            let result = getopt(argc, argv, letters);
            let place = PLACE.load(Ordering::Relaxed);
            if place.is_null() || *place == 0 {
                settle(argv.cast_mut());
            }
            result
        }
    }
}

/// `int getopt_long(int, char * const *, const char *, const struct option *, int *)`
///
/// # Safety
///
/// As [`getopt`]; `options` ends with a nameless entry, and `index` is null or
/// writable.
#[cfg(windows)]
pub unsafe extern "C" fn getopt_long(
    argc: c_int,
    argv: *const *mut c_char,
    optstring: *const c_char,
    options: *const LongOption,
    index: *mut c_int,
) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { long::scan(argc, argv, optstring, options, index, false) }
}

/// [`getopt_long`], whose long options may have one dash.
///
/// # Safety
///
/// As [`getopt_long`].
#[cfg(windows)]
pub unsafe extern "C" fn getopt_long_only(
    argc: c_int,
    argv: *const *mut c_char,
    optstring: *const c_char,
    options: *const LongOption,
    index: *mut c_int,
) -> c_int {
    // SAFETY: the caller's promise.
    unsafe { long::scan(argc, argv, optstring, options, index, true) }
}

exports::exports! {
    functions in crate::library::SYSTEM_C {
        "getopt" => getopt,
        #[cfg(windows)]
        "getopt_long" => getopt_long,
        #[cfg(windows)]
        "getopt_long_only" => getopt_long_only,
    }
    constants in crate::library::SYSTEM_C {
        "optreset" => &raw const OPTRESET as usize as u64,
        #[cfg(windows)]
        "optind" => &raw const optind as usize as u64,
        #[cfg(windows)]
        "opterr" => &raw const opterr as usize as u64,
        #[cfg(windows)]
        "optopt" => &raw const optopt as usize as u64,
        #[cfg(windows)]
        "optarg" => &raw const optarg as usize as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    /// Parse `args` with `optstring`, returning each answer with its
    /// argument, and the index the operands start at.
    fn parse(args: &[&str], optstring: &str) -> (Vec<(char, Option<String>)>, usize) {
        let owned: Vec<CString> = args.iter().map(|a| CString::new(*a).unwrap()).collect();
        let mut argv: Vec<*mut c_char> = owned.iter().map(|a| a.as_ptr().cast_mut()).collect();
        argv.push(std::ptr::null_mut());
        let optstring = CString::new(optstring).unwrap();
        let mut out = Vec::new();
        // SAFETY: the globals are this test's, one parse at a time.
        unsafe {
            optind = 1;
            OPTRESET = 1;
            opterr = 0;
            loop {
                optarg = std::ptr::null_mut();
                let c = getopt(args.len() as c_int, argv.as_ptr(), optstring.as_ptr());
                if c == -1 {
                    break;
                }
                let arg = (!optarg.is_null())
                    .then(|| CStr::from_ptr(optarg).to_string_lossy().into_owned());
                out.push((c as u8 as char, arg));
            }
            (out, optind as usize)
        }
    }

    /// One test: the globals are the process's, and tests run in parallel.
    #[test]
    fn options_parse_the_bsd_way() {
        // A lone "-" is su's login flag.
        assert_eq!(parse(&["su", "-"], "-flm"), (vec![('-', None)], 2));
        assert_eq!(parse(&["su", "-", "root"], "-flm"), (vec![('-', None)], 2));
        // Options stop at the first operand; nothing is permuted.
        assert_eq!(parse(&["su", "root", "-c", "id"], "-flm"), (vec![], 1));
        assert_eq!(parse(&["ls", "x", "-l"], "l"), (vec![], 1));
        // Without '-' in the string, a lone "-" is an operand.
        assert_eq!(parse(&["cat", "-"], "u"), (vec![], 1));
        // Clustered letters, arguments joined and apart, and "--".
        assert_eq!(
            parse(&["t", "-ab", "-cx", "-c", "y", "--", "-a"], "abc:"),
            (
                vec![
                    ('a', None),
                    ('b', None),
                    ('c', Some("x".into())),
                    ('c', Some("y".into()))
                ],
                6
            )
        );
        // Unknown letters and missing arguments.
        assert_eq!(parse(&["t", "-z"], "a"), (vec![('?', None)], 2));
        assert_eq!(parse(&["t", "-c"], ":c:"), (vec![(':', None)], 2));
        assert_eq!(parse(&["t", "-c"], "c:"), (vec![('?', None)], 2));
        #[cfg(windows)]
        long_options_are_found_among_operands();
    }

    #[cfg(windows)]
    fn long_options_are_found_among_operands() {
        const REQUIRED: c_int = 1;
        let options =
            [(c"all", 0, 'a'), (c"color", REQUIRED, 'c')].map(|(name, has_arg, val)| LongOption {
                name: name.as_ptr(),
                has_arg,
                flag: std::ptr::null_mut(),
                val: val as c_int,
            });
        // SAFETY: a table of nulls and zeroes ends the options.
        let [first, second] = options;
        let table = [first, second, unsafe { std::mem::zeroed() }];
        let parse = |args: &[&str], optstring: &CStr| {
            let owned: Vec<CString> = args.iter().map(|a| CString::new(*a).unwrap()).collect();
            let mut argv: Vec<_> = owned.iter().map(|a| a.as_ptr().cast_mut()).collect();
            argv.push(std::ptr::null_mut());
            let text = |at: *const c_char| {
                // SAFETY: one of `owned`, or the end of one.
                unsafe { CStr::from_ptr(at) }.to_string_lossy().into_owned()
            };
            let mut out = Vec::new();
            // SAFETY: the globals are this test's, one parse at a time.
            unsafe {
                optind = 1;
                OPTRESET = 1;
                loop {
                    optarg = std::ptr::null_mut();
                    let c = getopt_long(
                        args.len() as c_int,
                        argv.as_ptr(),
                        optstring.as_ptr(),
                        table.as_ptr(),
                        std::ptr::null_mut(),
                    );
                    if c == -1 {
                        break;
                    }
                    out.push((c as u8 as char, (!optarg.is_null()).then(|| text(optarg))));
                }
                let rest = argv[optind as usize..args.len()].iter();
                (out, rest.map(|&at| text(at)).collect::<Vec<_>>())
            }
        };
        let (found, rest) = parse(
            &[
                "ls", "x", "--col", "red", "y", "-lac", "blue", "--all", "--", "-z",
            ],
            c"lac:",
        );
        let found: Vec<_> = found.iter().map(|(c, arg)| (*c, arg.as_deref())).collect();
        assert_eq!(
            found,
            [
                ('c', Some("red")),
                ('l', None),
                ('a', None),
                ('c', Some("blue")),
                ('a', None)
            ]
        );
        assert_eq!(rest, ["x", "y", "-z"]);
        assert_eq!(parse(&["ls", "x", "--all"], c"+a").1, ["x", "--all"]);
        assert_eq!(parse(&["ls", "--all=1"], c"a").0[0].0, '?');
        assert_eq!(parse(&["ls", "--nope"], c"a").0[0].0, '?');
    }
}
