//! What a string of a guest's profile names on the host, as host filters.
//!
//! The kernel knows a file by its host path, a service registered here by the
//! file it is registered in, and an IPC object by its name in the prefix. Each
//! host path has one guest path, that of the innermost mount it is in, so a
//! filter for a mount leaves out the mounts inside it.

use std::ffi::CString;
use std::path::{Path, PathBuf};

use libc::os::ffi::OsStrExt;
use prefix::ns::Mapping;

use super::regex::{self, Node, Unsupported};
use crate::mach::bootstrap;

/// A filter in the host's profile language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filter {
    /// `literal`, `subpath`, `regex` and the like, of one string.
    Of(&'static str, Vec<u8>),
    Any(Vec<Filter>),
    /// The first, unless one of the others.
    Except(Box<Filter>, Vec<Filter>),
}

impl Filter {
    pub fn path(kind: &'static str, path: &Path) -> Filter {
        Filter::Of(kind, path.as_os_str().as_bytes().to_vec())
    }

    fn any(mut filters: Vec<Filter>) -> Filter {
        match filters.len() {
            1 => filters.remove(0),
            _ => Filter::Any(filters),
        }
    }

    /// Append the expression that makes this filter, of the host's own
    /// procedures as the prologue names them.
    pub fn write(&self, out: &mut Vec<u8>) {
        let all = |filters: &[Filter], out: &mut Vec<u8>| {
            for filter in filters {
                out.push(b' ');
                filter.write(out);
            }
        };
        match self {
            Filter::Of(kind, text) => {
                out.extend(format!("(host-{kind} ").bytes());
                quote(text, out);
            }
            Filter::Any(filters) => {
                out.extend(b"(host-require-any");
                all(filters, out);
            }
            Filter::Except(filter, others) => {
                out.extend(b"(host-require-all ");
                filter.write(out);
                out.extend(b" (host-require-not (host-require-any");
                all(others, out);
                out.extend(b"))");
            }
        }
        out.push(b')');
    }
}

/// Append `text` as a string of the profile language.
pub fn quote(text: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    for &byte in text {
        match byte {
            b'"' | b'\\' => out.extend([b'\\', byte]),
            b' '..=b'~' => out.push(byte),
            _ => out.extend(format!("\\x{byte:02x}").bytes()),
        }
    }
    out.push(b'"');
}

/// How a string is meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    Whole,
    Prefix,
    Regex,
}

/// Sockets of the system that the host's C library, which is the guest's too,
/// opens where the host has them. A rule for one is for the host's as well.
const LIBRARY_SOCKETS: [&str; 2] = ["/private/var/run/mDNSResponder", "/private/var/run/syslog"];

/// What the host's Metal, which draws for the guest, keeps in the user's cache
/// directory. A rule for the guest's is for the host's as well.
const METAL_CACHES: [&str; 3] = [
    "com.apple.gpuarchiver",
    "com.apple.metal",
    "com.apple.metalfe",
];

/// The guest's files on the host.
pub struct Files {
    mounts: Vec<Mapping>,
    /// The user's cache directory, the guest's and the host's.
    caches: Option<(String, PathBuf)>,
}

impl Files {
    pub fn new(mounts: Vec<Mapping>, caches: Option<(String, PathBuf)>) -> Files {
        Files { mounts, caches }
    }

    /// `path` itself. Symlinks in it are not followed, as they are not on a
    /// Mac: a rule for `/tmp/x` is one for no file there either.
    pub fn literal(&self, path: &str) -> Filter {
        if !path.starts_with('/') {
            return nothing();
        }
        let (mount, rest) = self.find(path);
        let mut filters = vec![Filter::path("literal", &join(&mount.host, rest))];
        if LIBRARY_SOCKETS.contains(&path) && mount.host != Path::new("/") {
            filters.push(Filter::path("literal", Path::new(path)));
        }
        Filter::any(filters)
    }

    /// `path` and everything in it, other mounts included.
    pub fn subpath(&self, path: &str) -> Filter {
        match path {
            // The host has its own message for this mistake.
            "" => return Filter::path("subpath", Path::new("")),
            path if !path.starts_with('/') => return nothing(),
            _ => {}
        }
        let path = match path.trim_end_matches('/') {
            "" => "/",
            path => path,
        };
        let (mount, rest) = self.find(path);
        let mut filters = vec![match rest {
            "" => self.contents(mount),
            _ => self.without_inner(
                "subpath",
                &join(&mount.host, rest),
                &join(&mount.host, rest),
            ),
        }];
        filters.extend(
            self.mounts
                .iter()
                .filter(|m| m.guest != path && m.guest != mount.guest && under(&m.guest, path))
                .map(|m| self.contents(m)),
        );
        filters.extend(self.metal_caches(path));
        Filter::any(filters)
    }

    /// The host's [`METAL_CACHES`] for those of the guest that are in `path`. A
    /// program in a bundle has its own on a Mac, in a directory named for the
    /// bundle; this runtime is in none.
    fn metal_caches(&self, path: &str) -> Vec<Filter> {
        let Some((guest, host)) = &self.caches else {
            return Vec::new();
        };
        let at = |rest: &str| Filter::path("subpath", &host.join(rest));
        if under(guest, path) {
            return METAL_CACHES.map(at).to_vec();
        }
        let inside = path.strip_prefix(guest.as_str());
        let Some(rest) = inside.and_then(|rest| rest.strip_prefix('/')) else {
            return Vec::new();
        };
        let bundles = rest.split_once('/').map(|(_, rest)| rest);
        [Some(rest), bundles]
            .into_iter()
            .flatten()
            .filter(|rest| METAL_CACHES.iter().any(|cache| under(rest, cache)))
            .map(at)
            .collect()
    }

    /// Every path that starts with `text`, which may end inside a name.
    pub fn prefix(&self, text: &str) -> Filter {
        let text = match text {
            "" => "/",
            text if !text.starts_with('/') => return nothing(),
            text => text,
        };
        let (inner, _) = self.find(text);
        let filters = self.mounts.iter().filter_map(|mount| {
            let guest = trimmed(&mount.guest);
            if mount.guest.starts_with(text) {
                return Some(self.contents(mount));
            }
            // What this mount has under another's name, the guest cannot reach.
            let shadowed = inner.guest.len() > mount.guest.len() && text != inner.guest;
            let rest = text.strip_prefix(guest).filter(|r| r.starts_with('/'))?;
            (!shadowed && mount.directory)
                .then(|| self.without_inner("prefix", &join(&mount.host, rest), &mount.host))
        });
        Filter::any(filters.collect())
    }

    /// Every path the pattern is found in.
    pub fn regex(&self, pattern: &str) -> Result<Filter, Unsupported> {
        let paths = regex::parse(pattern.as_bytes())?;
        let mut filters = Vec::new();
        for mount in &self.mounts {
            let at_mount = paths.after(trimmed(&mount.guest).as_bytes());
            let inside = at_mount.after(b"/");
            let mount_itself = match mount.guest.as_str() {
                "/" => inside.nullable(),
                _ => at_mount.nullable(),
            };
            if mount_itself {
                filters.push(Filter::path("literal", &mount.host));
            }
            if mount.directory && inside != Node::Never {
                let host = join(&mount.host, "/");
                let filter = Filter::Of("regex", inside.pattern(host.as_os_str().as_bytes()));
                filters.push(self.except_inner(filter, &mount.host));
            }
        }
        if filters.is_empty() {
            filters.push(nothing());
        }
        Ok(Filter::any(filters))
    }

    /// The innermost mount `path` is in, and the rest of it.
    fn find<'a>(&self, path: &'a str) -> (&Mapping, &'a str) {
        let mount = self
            .mounts
            .iter()
            .filter(|m| under(path, &m.guest))
            .max_by_key(|m| m.guest.len())
            .expect("every absolute path is in the root mount");
        match &path[trimmed(&mount.guest).len()..] {
            "/" => (mount, ""),
            rest => (mount, rest),
        }
    }

    fn contents(&self, mount: &Mapping) -> Filter {
        match mount.directory {
            true => self.without_inner("subpath", &mount.host, &mount.host),
            false => Filter::path("literal", &mount.host),
        }
    }

    fn without_inner(&self, kind: &'static str, path: &Path, from: &Path) -> Filter {
        self.except_inner(Filter::path(kind, path), from)
    }

    /// `filter`, for paths in the host directory `from`, less those of mounts
    /// inside it.
    fn except_inner(&self, filter: Filter, from: &Path) -> Filter {
        let inner: Vec<Filter> = self
            .mounts
            .iter()
            .filter(|m| m.host != from && m.host.starts_with(from))
            .map(|m| match m.directory {
                true => Filter::path("subpath", &m.host),
                false => Filter::path("literal", &m.host),
            })
            .collect();
        match inner.is_empty() {
            true => filter,
            false => Filter::Except(Box::new(filter), inner),
        }
    }
}

/// No file at all, as a path that is not absolute names none: one inside
/// another that is no directory.
pub fn nothing() -> Filter {
    Filter::Of("literal", b"/dev/null/none".to_vec())
}

/// The entries in `directory` of the services `name` names.
pub fn service(directory: &Path, name: &str, how: Match) -> Result<Filter, Unsupported> {
    let entry = |text: &str| -> String { text.bytes().map(bootstrap::entry_byte).collect() };
    Ok(match how {
        Match::Whole => Filter::path("literal", &directory.join(entry(name))),
        Match::Prefix => Filter::path("prefix", &directory.join(entry(name))),
        Match::Regex => {
            let names = regex::parse(name.as_bytes())?;
            let entries =
                names.map_bytes(&|byte| Node::literal(bootstrap::entry_byte(byte).as_bytes()));
            let directory = directory.join("");
            Filter::Of("regex", entries.pattern(directory.as_os_str().as_bytes()))
        }
    })
}

/// The files the preferences of `domain` are kept in, in `directory`: the
/// property list, and the one that is written to take its place.
pub fn preferences(directory: &Path, domain: &str) -> Filter {
    let file = directory.join(format!("{}.plist", domain.replace('/', "_")));
    let mut pattern = Node::Empty.pattern(file.as_os_str().as_bytes());
    pattern.pop();
    pattern.extend(br"(\.[0-9]+\.tmp)?$");
    Filter::Of("regex", pattern)
}

/// The names the host may know the IPC object `name` by: its own, for one that
/// a host framework makes, and the one the guest's calls are given.
///
/// FIXME (ACCURACY): the guest's own objects have no filter by prefix or
/// pattern, as their host names are digests; only the host's own match.
pub fn ipc_object(name: &str) -> Filter {
    let own = Filter::Of("ipc-posix-name", name.as_bytes().to_vec());
    let Ok(name) = CString::new(name) else {
        return own;
    };
    // SAFETY: a NUL-terminated string.
    let mapped = [
        crate::ipcname::SHARED_MEMORY_NAME_MAX,
        crate::ipcname::SEMAPHORE_NAME_MAX,
    ]
    .map(|longest| unsafe { crate::ipcname::host_name(name.as_ptr(), longest) });
    let mut filters = vec![own];
    for mapped in mapped.into_iter().flatten() {
        let filter = Filter::Of("ipc-posix-name", mapped.into_bytes());
        if !filters.contains(&filter) {
            filters.push(filter);
        }
    }
    Filter::any(filters)
}

/// Whether the normalised `path` is `root` or in it.
fn under(path: &str, root: &str) -> bool {
    path.strip_prefix(trimmed(root))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn trimmed(path: &str) -> &str {
    match path {
        "/" => "",
        path => path,
    }
}

/// `root` and then `rest`, which is empty or starts with `/`, as written.
fn join(root: &Path, rest: &str) -> PathBuf {
    if rest.is_empty() {
        return root.to_path_buf();
    }
    let mut joined = root.as_os_str().to_owned();
    if root == Path::new("/") {
        joined.clear();
    }
    joined.push(rest);
    PathBuf::from(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Files {
        let mount = |guest: &str, host: &str, directory| Mapping {
            guest: guest.into(),
            host: host.into(),
            directory,
        };
        let mounts = vec![
            mount("/", "/p/root", true),
            mount("/dev", "/dev", true),
            mount(
                "/private/etc/resolv.conf",
                "/private/etc/resolv.conf",
                false,
            ),
            mount("/Volumes/Host", "/", true),
        ];
        let caches = ("/private/var/folders/me/C".into(), "/host/C".into());
        Files::new(mounts, Some(caches))
    }

    fn written(filter: &Filter) -> String {
        let mut out = Vec::new();
        filter.write(&mut out);
        String::from_utf8(out).unwrap().replace("host-", "")
    }

    /// Whether the kernel would match `path`, by the filter's own rules.
    fn matches(filter: &Filter, path: &str) -> bool {
        match filter {
            Filter::Any(filters) => filters.iter().any(|f| matches(f, path)),
            Filter::Except(filter, others) => {
                matches(filter, path) && !others.iter().any(|f| matches(f, path))
            }
            Filter::Of(kind, text) => {
                let name = String::from_utf8_lossy(text);
                match *kind {
                    "literal" => path == name,
                    "subpath" => under(path, &name),
                    "prefix" => path.starts_with(&*name),
                    "regex" => regex::parse(text)
                        .unwrap()
                        .after(path.as_bytes())
                        .nullable(),
                    kind => panic!("{kind} is no path filter"),
                }
            }
        }
    }

    #[test]
    fn relative_paths_name_no_file() {
        let files = files();
        assert_eq!(files.literal("etc/hosts"), nothing());
        assert_eq!(files.subpath("."), nothing());
        assert_eq!(files.prefix("etc"), nothing());
        assert_eq!(files.prefix(""), files.prefix("/"));
    }

    #[test]
    fn a_literal_is_the_file_in_its_mount() {
        for (guest, host) in [
            ("/private/etc/hosts", "/p/root/private/etc/hosts"),
            ("/", "/p/root"),
            ("/dev", "/dev"),
            ("/dev/null", "/dev/null"),
            ("/device", "/p/root/device"),
            ("/Volumes/Host/usr", "/usr"),
            ("/Volumes/Host", "/"),
        ] {
            let expected = Filter::path("literal", Path::new(host));
            assert_eq!(files().literal(guest), expected, "{guest}");
        }
    }

    #[test]
    fn a_subpath_reaches_into_the_mounts_beneath_it() {
        let etc = files().subpath("/private/etc");
        assert!(matches(&etc, "/p/root/private/etc/hosts"));
        assert!(matches(&etc, "/private/etc/resolv.conf"));
        assert!(!matches(&etc, "/private/etc/passwd"));
        let all = files().subpath("/");
        for path in ["/p/root/x", "/dev/null", "/usr/lib", "/p/root"] {
            assert!(matches(&all, path), "{path}");
        }
    }

    #[test]
    fn a_rule_for_metals_caches_is_for_the_hosts_too() {
        let caches = "/private/var/folders/me/C";
        for (path, metal, compiler) in [
            ("", true, true),
            ("/com.apple.metal", true, false),
            ("/org.example/com.apple.metalfe", false, true),
            ("/org.example", false, false),
            ("ache", false, false),
        ] {
            let filter = files().subpath(&format!("{caches}{path}"));
            let host = |path| matches(&filter, path);
            assert_eq!(host("/host/C/com.apple.metal/1/x"), metal, "{path}");
            assert_eq!(host("/host/C/com.apple.metalfe"), compiler, "{path}");
            assert!(!host("/host/C/org.example"), "{path}");
        }
    }

    /// `/Volumes/Host` is the whole host, but the prefix in it has names of
    /// its own, and a rule for one is not a rule for the other.
    #[test]
    fn a_rule_for_the_host_volume_leaves_the_prefix_alone() {
        let volumes = files().subpath("/Volumes");
        assert!(matches(&volumes, "/Users/me"));
        assert!(matches(&volumes, "/p/root/Volumes/x"));
        assert!(!matches(&volumes, "/p/root/Users/me"));
        assert!(!matches(&volumes, "/dev/null"));
    }

    #[test]
    fn a_prefix_may_end_inside_the_name_of_a_mount() {
        let filter = files().prefix("/de");
        for (path, expected) in [
            ("/dev/null", true),
            ("/p/root/device", true),
            ("/p/root/usr", false),
            ("/device", false),
        ] {
            assert_eq!(matches(&filter, path), expected, "{path}");
        }
        assert!(!matches(&files().prefix("/dev/n"), "/p/root/dev/null"));
    }

    #[test]
    fn a_pattern_is_found_in_guest_paths() {
        for (pattern, path, expected) in [
            ("^/private/tmp/[^/]+$", "/p/root/private/tmp/x", true),
            ("^/private/tmp/[^/]+$", "/private/tmp/x", false),
            ("^/dev/(r)?disk", "/dev/disk0", true),
            (r"\.plist$", "/p/root/a.plist", true),
            (r"\.plist$", "/Users/me/a.plist", true),
            // Found in the host path alone.
            ("^/p/", "/p/root/x", false),
            ("root", "/p/root/x", false),
            ("^/$", "/p/root", true),
            ("^/dev$", "/dev", true),
        ] {
            let filter = files().regex(pattern).unwrap();
            assert_eq!(matches(&filter, path), expected, "{pattern} in {path}");
        }
    }

    #[test]
    fn a_service_pattern_is_found_in_the_name_of_its_entry() {
        let directory = Path::new("/run/bootstrap");
        let entry = |name: &str| {
            let hex: String = name.bytes().map(bootstrap::entry_byte).collect();
            format!("/run/bootstrap/{hex}")
        };
        let filter = service(directory, r"^org\.a\.[0-9]+$", Match::Regex).unwrap();
        assert!(matches(&filter, &entry("org.a.12")));
        assert!(!matches(&filter, &entry("org.a.x")));
        assert!(!matches(&filter, &entry("orgxa.1")));
        let whole = service(directory, "a/b", Match::Whole).unwrap();
        assert_eq!(written(&whole), "(literal \"/run/bootstrap/612f62\")");
    }

    #[test]
    fn a_string_is_quoted_byte_by_byte() {
        let mut out = Vec::new();
        quote("a\"\\\n\u{e9}".as_bytes(), &mut out);
        assert_eq!(out, br#""a\"\\\x0a\xc3\xa9""#);
    }
}
