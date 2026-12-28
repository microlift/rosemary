//! Compiling a guest's profile for the host's kernel.
//!
//! The profile is a program, so the host's own evaluator runs it, behind a
//! prologue that translates each name it uses. Names that need translating are
//! only known once the program has run: it is run again until it uses none
//! that is new.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};

use starnix::sandbox::Profile;

use super::names::{self, Files, Match, quote};
use super::runtime::Runtime;

const PROLOGUE: &str = include_str!("prologue.scm");

/// Starts the message of an evaluation that met names it had no translation of.
const UNKNOWN: &str = "rosemary-unknown-names";

/// How often a profile may turn out to use new names: each file it loads, and
/// each choice it makes by whether a file is there, can add some.
const MAX_ROUNDS: usize = 64;

/// What the string argument of a procedure names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Literal,
    Subpath,
    Prefix,
    Regex,
    Service,
    ServicePrefix,
    ServiceRegex,
    XpcService,
    XpcServicePrefix,
    XpcServiceRegex,
    IpcObject,
    IpcObjectPrefix,
    IpcObjectRegex,
    Preferences,
    PreferencesPrefix,
    PreferencesRegex,
    File,
}

impl Kind {
    const ALL: [Kind; 17] = [
        Kind::Literal,
        Kind::Subpath,
        Kind::Prefix,
        Kind::Regex,
        Kind::Service,
        Kind::ServicePrefix,
        Kind::ServiceRegex,
        Kind::XpcService,
        Kind::XpcServicePrefix,
        Kind::XpcServiceRegex,
        Kind::IpcObject,
        Kind::IpcObjectPrefix,
        Kind::IpcObjectRegex,
        Kind::Preferences,
        Kind::PreferencesPrefix,
        Kind::PreferencesRegex,
        Kind::File,
    ];

    /// The name the prologue has for it, and the procedures that take one.
    fn procedures(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Kind::Literal => ("literal", &["path", "literal", "path-literal"]),
            Kind::Subpath => ("subpath", &["subpath", "path-subpath"]),
            Kind::Prefix => ("prefix", &["prefix", "path-prefix"]),
            Kind::Regex => ("regex", &["regex", "path-regex"]),
            Kind::Service => ("service", &["global-name", "local-name"]),
            Kind::ServicePrefix => (
                "service-prefix",
                &["global-name-prefix", "local-name-prefix"],
            ),
            Kind::ServiceRegex => ("service-regex", &["global-name-regex", "local-name-regex"]),
            Kind::XpcService => ("xpc", &["xpc-service-name"]),
            Kind::XpcServicePrefix => ("xpc-prefix", &["xpc-service-name-prefix"]),
            Kind::XpcServiceRegex => ("xpc-regex", &["xpc-service-name-regex"]),
            Kind::IpcObject => ("ipc", &["ipc-posix-name"]),
            Kind::IpcObjectPrefix => ("ipc-prefix", &["ipc-posix-name-prefix"]),
            Kind::IpcObjectRegex => ("ipc-regex", &["ipc-posix-name-regex"]),
            Kind::Preferences => ("preferences", &["preference-domain"]),
            Kind::PreferencesPrefix => ("preferences-prefix", &["preference-domain-prefix"]),
            Kind::PreferencesRegex => ("preferences-regex", &["preference-domain-regex"]),
            Kind::File => ("file", &[]),
        }
    }
}

/// Filters that name something this translation has no host name for.
const REFUSED: &str = "process-path process-path-prefix process-path-regex \
    signing-identifier signing-identifier-prefix signing-identifier-regex \
    target-signing-identifier ancestor-signing-identifier \
    mount-relative-path mount-relative-literal mount-relative-prefix \
    mount-relative-regex mount-relative-subpath mount-root-path mount-root-literal \
    mount-root-prefix mount-root-regex mount-root-subpath fileprovider-syncroot-path";

/// The names met so far, each with the expression of its entry.
type Known = BTreeMap<(Kind, String), Vec<u8>>;

/// Compile the guest's `source` with its `parameters`. The error is a message
/// for the guest.
pub fn compile(
    source: &CStr,
    parameters: &[(CString, CString)],
    runtime: &Runtime,
) -> Result<Profile, Vec<u8>> {
    let files = Files::new(
        prefix::ns::table().mappings(),
        crate::sysinfo::cache_directories(),
    );
    let mut known = Known::new();
    for _ in 0..MAX_ROUNDS {
        let mut text = prologue(&known, runtime);
        text.extend_from_slice(source.to_bytes());
        let text = CString::new(text).expect("no NUL in quoted text or a C string");
        let message = match starnix::sandbox::compile(&text, parameters) {
            Ok(profile) => return Ok(profile),
            Err(message) => message,
        };
        let Some(names) = message.strip_prefix(UNKNOWN.as_bytes()) else {
            return Err(message);
        };
        let names = parse_names(names).ok_or("the profile has a name that is not text")?;
        for (kind, name) in names {
            let kind = Kind::ALL
                .into_iter()
                .find(|k| k.procedures().0 == kind)
                .ok_or("the profile has a name of an unknown kind")?;
            let entry = entry(kind, &name, &files, runtime)
                .map_err(|why| format!("Rosemary cannot translate \"{name}\": it has {why}"))?;
            known.insert((kind, name), entry);
        }
    }
    Err(b"the profile keeps using new names".to_vec())
}

fn prologue(known: &Known, runtime: &Runtime) -> Vec<u8> {
    let mut table = b"(list".to_vec();
    let mut naming = Vec::new();
    for kind in Kind::ALL {
        let (label, procedures) = kind.procedures();
        table.extend(format!(" (list \"{label}\"").bytes());
        for ((_, name), entry) in known.iter().filter(|((k, _), _)| *k == kind) {
            table.extend(b" (list ");
            quote(name.as_bytes(), &mut table);
            table.extend_from_slice(entry);
            table.push(b')');
        }
        table.push(b')');
        naming.extend(format!("(\"{label}\" {})", procedures.join(" ")).bytes());
    }
    table.push(b')');

    let mut out = Vec::new();
    for line in PROLOGUE.lines().filter(|line| !line.starts_with(';')) {
        let mut rest = line;
        while let Some((before, marked)) = rest.split_once('@') {
            let (marker, after) = marked.split_once('@').expect("markers come in pairs");
            out.extend(before.bytes());
            match marker {
                "KNOWN" => out.extend_from_slice(&table),
                "UNKNOWN" => out.extend(UNKNOWN.bytes()),
                "RUNTIME" => out.extend_from_slice(&runtime.rules()),
                "NAMING" => out.extend_from_slice(&naming),
                "REFUSED" => out.extend(REFUSED.bytes()),
                marker => unreachable!("no marker {marker} in the prologue"),
            }
            rest = after;
        }
        out.extend(rest.bytes());
        out.push(b' ');
    }
    out
}

/// The rest of the prologue's entry for `name`: its filter, its companion, and
/// whether the filter finds only some of what the guest means.
fn entry(kind: Kind, name: &str, files: &Files, runtime: &Runtime) -> Result<Vec<u8>, String> {
    let refused = |regex: super::regex::Unsupported| regex.0.to_string();
    let services = |how| names::service(&runtime.services, name, how).map_err(refused);
    let is_path = matches!(
        kind,
        Kind::Literal | Kind::Subpath | Kind::Prefix | Kind::Regex
    );
    // The kernel fills these in from the process that asks.
    if is_path && name.contains("${") {
        return Err("a variable".into());
    }
    let relative = is_path && kind != Kind::Regex && !name.starts_with('/');
    let (filter, companion) = match kind {
        // The host's own complaint is the right one.
        _ if relative => (None, None),
        Kind::Literal => (Some(files.literal(name)), None),
        Kind::Subpath => (Some(files.subpath(name)), None),
        Kind::Prefix => (Some(files.prefix(name)), None),
        Kind::Regex => (Some(files.regex(name).map_err(refused)?), None),
        // A service of the host's own keeps its name.
        Kind::Service => (None, Some(services(Match::Whole)?)),
        Kind::ServicePrefix => (None, Some(services(Match::Prefix)?)),
        Kind::ServiceRegex => (None, Some(services(Match::Regex)?)),
        // Nothing is registered under these here.
        Kind::XpcService | Kind::XpcServicePrefix | Kind::XpcServiceRegex => {
            (None, Some(names::nothing()))
        }
        Kind::IpcObject => (Some(names::ipc_object(name)), None),
        Kind::IpcObjectPrefix | Kind::IpcObjectRegex => (None, None),
        Kind::Preferences => (None, Some(names::preferences(&runtime.preferences, name))),
        Kind::PreferencesPrefix | Kind::PreferencesRegex => {
            return Err("a pattern of preference domains".into());
        }
        Kind::File => {
            let mut out = b" (lambda () ".to_vec();
            quote(super::file(name).as_os_str().as_encoded_bytes(), &mut out);
            out.extend(b") #f #f");
            return Ok(out);
        }
    };
    let mut out = Vec::new();
    for filter in [filter, companion] {
        match filter {
            Some(filter) => {
                out.extend(b" (lambda () ");
                filter.write(&mut out);
                out.push(b')');
            }
            None => out.extend(b" #f"),
        }
    }
    out.extend(match kind {
        Kind::IpcObjectPrefix | Kind::IpcObjectRegex => b" #t",
        _ => b" #f",
    });
    Ok(out)
}

/// Read `((kind name) ...)`, as the host's evaluator writes it.
fn parse_names(text: &[u8]) -> Option<Vec<(String, String)>> {
    let mut strings = Vec::new();
    let mut depth = 0;
    let mut rest = text.iter().copied();
    while let Some(byte) = rest.next() {
        match byte {
            b'(' => depth += 1,
            b')' if depth == 1 => {
                let mut strings = strings.into_iter();
                let mut names = Vec::new();
                while let Some(kind) = strings.next() {
                    names.push((kind, strings.next()?));
                }
                return Some(names);
            }
            b')' => depth -= 1,
            b'"' => {
                let mut string = Vec::new();
                loop {
                    match rest.next()? {
                        b'"' => break,
                        b'\\' => string.push(match rest.next()? {
                            b'n' => b'\n',
                            b't' => b'\t',
                            b'r' => b'\r',
                            b'x' => {
                                let digits = [rest.next()?, rest.next()?];
                                u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 16).ok()?
                            }
                            byte => byte,
                        }),
                        byte => string.push(byte),
                    }
                }
                strings.push(String::from_utf8(string).ok()?);
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_names_an_evaluation_reports() {
        assert_eq!(
            parse_names(
                b" ((\"literal\" \"/a\\\"\\\\b\\x01\") (\"regex\" \"\"))\n\nBacktrace: (\""
            ),
            Some(vec![
                ("literal".into(), "/a\"\\b\u{1}".into()),
                ("regex".into(), String::new())
            ])
        );
    }

    /// Compile `source` as a guest would have it.
    #[cfg(target_os = "macos")]
    fn compiled(source: &str) -> Result<Profile, String> {
        let source = CString::new(source).unwrap();
        compile(&source, &[], &Runtime::current())
            .map_err(|message| String::from_utf8_lossy(&message).into_owned())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_profile_compiles_with_its_names_translated() {
        for source in [
            "(version 1)(deny default)",
            "(version 1)(allow default)(deny file-write* (subpath \"/private/tmp\" \"/usr\"))",
            "(version 1)(deny default)(allow file-read* (require-all (regex #\"^/a.*b$\") \
             (require-not (literal \"/a/b\")) (vnode-type REGULAR-FILE)))",
            "(version 1)(deny default)(allow mach-lookup (global-name \"a.b\") \
             (global-name-regex #\"^c[.][0-9]+$\") (require-all (xpc-service-name \"d\")))",
            "(version 1)(deny default)(allow ipc-posix-shm* (ipc-posix-name \"x\") \
             (ipc-posix-name-regex #\"^CFPBS:\"))(allow user-preference-read \
             (preference-domain \"org.example\"))",
            "(version 1)(import \"system.sb\")",
            "(version 1)(deny default)(allow process-exec (path \"/bin/ls\"))",
        ] {
            if let Err(message) = compiled(source) {
                panic!("{source}: {message}");
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_broken_profile_gets_the_hosts_message() {
        let message = compiled("(version 1)\n(allow no-such-operation)").unwrap_err();
        assert!(message.contains("no-such-operation"), "{message}");
        assert!(message.contains(":2:"), "{message}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn what_cannot_be_translated_is_refused_by_name() {
        for (source, why) in [
            ("(allow file-read* (literal \"${HOME}/x\"))", "a variable"),
            ("(allow signal (process-path \"/bin/ls\"))", "process-path"),
            (
                "(deny ipc-posix-shm* (ipc-posix-name-regex #\"^a\"))",
                "ipc-posix-name",
            ),
            ("(allow file-read* (regex #\"(a|b$)c\"))", "an anchor"),
        ] {
            let message = compiled(&format!("(version 1)(deny default){source}")).unwrap_err();
            assert!(message.contains(why), "{source}: {message}");
        }
    }
}
