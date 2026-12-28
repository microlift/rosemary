use std::path::{Component, Path, PathBuf, Prefix};

/// Where the guest finds the host's own files.
const HOST_VOLUME: &str = "/Volumes/Host";
/// Whether two spellings of a host path that differ in case are one path.
const HOST_FOLDS_CASE: bool = cfg!(windows);

/// One guest directory and the host directory it is.
#[derive(Debug, Clone)]
pub struct Mount {
    /// An absolute, normalised guest path, without a trailing separator except
    /// for the root mount, which is exactly `/`.
    guest: String,
    host: PathBuf,
    /// Whether a listing of the guest parent shows this mount.
    listed: bool,
    /// Whether `host` is a directory rather than a single file, which has no
    /// parent the guest can climb to through it.
    directory: bool,
}

/// The mounts, ordered so that the first match is the longest one.
///
/// Two orders are kept rather than one sorted list searched twice, because the
/// longest *guest* path and the longest *host* path are not the same mount:
/// `/Volumes/Host` is a long guest path onto the shortest host path there is.
#[derive(Debug, Clone, Default)]
pub struct Table {
    by_guest: Vec<Mount>,
    by_host: Vec<Mount>,
}

impl Table {
    /// The empty table: a guest path is a host path.
    pub fn identity() -> Table {
        Table::default()
    }

    /// The table for a process with no prefix: the identity where a host path
    /// is one a guest can hold, and the host's volumes where, as on Windows, it
    /// starts with a drive.
    pub fn unrooted() -> Table {
        match host_volumes() {
            volumes if volumes.iter().any(|m| m.host != Path::new("/")) => Table::new(volumes),
            _ => Table::identity(),
        }
    }

    /// The table for a prefix whose guest `/` is `root`.
    ///
    /// `host_home` mounts the guest's `/Users/<user>` onto a host directory
    /// instead of the prefix's own; `None` keeps the prefix self-contained.
    /// Passed in rather than read from `$HOME` here, because a process-wide
    /// table is built once and a test that set the variable could not observe
    /// it.
    pub fn rooted(root: &Path, user: &str, host_home: Option<&Path>) -> Table {
        Table::rooted_with_files(root, user, host_home, &[])
    }

    /// As [`Table::rooted`], with each guest path in `files` a single host
    /// file the prefix provides rather than one in its root.
    pub fn rooted_with_files(
        root: &Path,
        user: &str,
        host_home: Option<&Path>,
        files: &[(&str, &Path)],
    ) -> Table {
        let mut mounts = vec![
            Mount {
                guest: "/".to_string(),
                host: root.to_path_buf(),
                listed: true,
                directory: true,
            },
            Mount {
                guest: "/dev".to_string(),
                host: PathBuf::from("/dev"),
                listed: true,
                directory: true,
            },
            Mount {
                guest: "/private/etc/resolv.conf".to_string(),
                host: PathBuf::from("/etc/resolv.conf"),
                listed: true,
                directory: false,
            },
        ];
        mounts.extend(host_volumes());
        mounts.extend(files.iter().map(|(guest, host)| Mount {
            guest: guest.to_string(),
            host: host.to_path_buf(),
            listed: true,
            directory: false,
        }));
        if let Some(host_home) = host_home {
            mounts.push(Mount {
                guest: format!("/Users/{user}"),
                host: host_home.to_path_buf(),
                listed: true,
                directory: true,
            });
        }
        let mut table = Table::new(mounts);
        table.alias_through_root_links(root);
        table
    }

    /// Give each mount a guest spelling through every top-level symlink of the
    /// root that leads to it.
    ///
    /// A Mac's `/etc`, `/tmp` and `/var` are links into `/private`. Mapped
    /// lexically, `/etc/resolv.conf` is a path in the prefix that the host
    /// kernel resolves inside the prefix, never reaching a mount at
    /// `/private/etc/resolv.conf`.
    fn alias_through_root_links(&mut self, root: &Path) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        let mut aliases = Vec::new();
        for entry in entries.flatten() {
            let (Ok(target), Some(name)) = (
                libc::os::fs::read_link(entry.path()),
                entry.file_name().to_str().map(str::to_owned),
            ) else {
                continue;
            };
            let Some(target) = target.to_str().and_then(|t| normalise(&format!("/{t}"))) else {
                continue;
            };
            if target.contains("/..") {
                continue;
            }
            for mount in &self.by_guest {
                if mount.guest != "/" && under(&mount.guest, &target) {
                    aliases.push(Mount {
                        guest: format!("/{name}{}", &mount.guest[target.len()..]),
                        ..mount.clone()
                    });
                }
            }
        }
        self.by_guest.extend(aliases);
        self.by_guest
            .sort_by_key(|m| std::cmp::Reverse(m.guest.len()));
    }

    /// A table of the root and exactly the mounts given, for tests that need
    /// a mount target they made themselves.
    #[cfg(test)]
    pub(super) fn with<'a>(
        root: &Path,
        mounts: impl IntoIterator<Item = (&'a str, PathBuf, bool)>,
    ) -> Table {
        let root = Mount {
            guest: "/".to_string(),
            host: root.to_path_buf(),
            listed: true,
            directory: true,
        };
        let rest = mounts.into_iter().map(|(guest, host, listed)| Mount {
            guest: guest.to_string(),
            host,
            listed,
            directory: true,
        });
        Table::new(std::iter::once(root).chain(rest).collect())
    }

    fn new(mounts: Vec<Mount>) -> Table {
        let mut by_guest = mounts.clone();
        by_guest.sort_by_key(|m| std::cmp::Reverse(m.guest.len()));
        let mut by_host = mounts.clone();
        // getcwd and descriptor paths may resolve symlinked host directories.
        // Keep both spellings so /var and /private/var name the same guest path.
        for mount in mounts {
            // Without a drive it is the name of a device Windows has no file for.
            if mount.host.is_absolute()
                && let Ok(host) = libc::os::fs::canonicalize(&mount.host)
                && host != mount.host
            {
                by_host.push(Mount { host, ..mount });
            }
        }
        by_host.retain_mut(|m| match normalise_host(&m.host) {
            Some(host) => {
                m.host = PathBuf::from(host);
                true
            }
            None => false,
        });
        by_host.sort_by_key(|m| std::cmp::Reverse(m.host.as_os_str().len()));
        Table { by_guest, by_host }
    }

    pub fn is_identity(&self) -> bool {
        self.by_guest.is_empty()
    }

    /// The host path `guest` names, or `None` if no mount claims it.
    ///
    /// `None` for a relative path: it is resolved against the working
    /// directory, which is already a host directory inside the prefix, so
    /// rewriting it would apply the prefix twice.
    ///
    /// A `..` that climbs above the mount it is under is resolved here, in
    /// guest space: the kernel would resolve it against the host directory
    /// behind the mount, which is not the guest's parent.
    pub fn to_host(&self, guest: &str) -> Option<PathBuf> {
        let mut normalised = normalise(guest)?;
        loop {
            let mount = self
                .by_guest
                .iter()
                .find(|m| under(&normalised, &m.guest))?;
            let rest = &normalised[trimmed(&mount.guest).len()..];
            match climb_out(rest) {
                // A file has no parent to climb to; the kernel says ENOTDIR.
                Some(after) if mount.directory => {
                    normalised = format!("{}{after}", trimmed(parent(&mount.guest)));
                    if normalised.is_empty() {
                        normalised.push('/');
                    }
                }
                _ => return Some(join(&mount.host, rest)),
            }
        }
    }

    /// Whether `relative`, resolved against a directory, could leave the mount
    /// that directory is in: through `..`, or into a mount point by name.
    ///
    /// Lexical and conservative, so the common relative lookup costs no more
    /// than a scan of its components.
    pub fn may_leave_mount(&self, relative: &str) -> bool {
        !self.is_identity()
            && relative.split('/').any(|part| {
                part == ".."
                    || self.by_guest.iter().filter(|m| m.guest != "/").any(|m| {
                        m.guest
                            .rsplit_once('/')
                            .is_some_and(|(_, name)| name == part)
                    })
            })
    }

    /// Whether the absolute `guest` path names a mount point somewhere other
    /// than where it is mounted, as `/a/link/Volumes/Host` does: only a
    /// symlink on the way could make that the mount, and the host kernel
    /// would follow the link without it.
    pub fn names_mount_elsewhere(&self, guest: &str) -> bool {
        let Some(normalised) = normalise(guest) else {
            return false;
        };
        self.by_guest.iter().filter(|m| m.guest != "/").any(|m| {
            let Some((_, name)) = m.guest.rsplit_once('/') else {
                return false;
            };
            normalised
                .match_indices(&format!("/{name}"))
                .map(|(at, _)| at + name.len() + 1)
                .filter(|&end| normalised[end..].is_empty() || normalised[end..].starts_with('/'))
                .any(|end| normalised[..end] != m.guest)
        })
    }

    /// The host path `relative` names under the host directory `dir`, when
    /// that is not the one the kernel would find by resolving it against
    /// `dir` - because it crosses into another mount, or climbs out of this
    /// one. `None` when the kernel's answer is already the guest's.
    pub fn to_host_beneath(&self, dir: &Path, relative: &str) -> Option<PathBuf> {
        if !self.may_leave_mount(relative) {
            return None;
        }
        let guest = self.to_guest(dir)?;
        let guest = format!("{}/{relative}", trimmed(guest.to_str()?));
        let host = self.to_host(&guest)?;
        // Compared by component, so a spelling difference alone is no crossing.
        (host != dir.join(relative)).then_some(host)
    }

    /// Every mount point but the root, as the directory listing it sits in
    /// sees it.
    ///
    /// The host directory behind a mount point is not inside the directory the
    /// guest lists, so a listing has to be told to add it - or, for an
    /// unlisted mount, to leave out whatever the prefix has at that name.
    pub fn mount_points(&self) -> impl Iterator<Item = MountPoint<'_>> {
        self.by_guest.iter().filter_map(|m| {
            let (parent, name) = m.guest.rsplit_once('/')?;
            (!name.is_empty()).then_some(MountPoint {
                parent: match parent {
                    "" => "/",
                    parent => parent,
                },
                name,
                host: &m.host,
                listed: m.listed,
            })
        })
    }

    /// Every mount once, by its own guest path, for a caller that translates
    /// what it cannot ask about one path at a time. Without a prefix that is
    /// the host's root by its own name.
    pub fn mappings(&self) -> Vec<Mapping> {
        if self.is_identity() {
            return vec![Mapping {
                guest: "/".to_string(),
                host: PathBuf::from("/"),
                directory: true,
            }];
        }
        self.by_guest
            .iter()
            .map(|mount| Mapping {
                guest: mount.guest.clone(),
                host: libc::os::fs::canonicalize(&mount.host)
                    .unwrap_or_else(|_| mount.host.clone()),
                directory: mount.directory,
            })
            .collect()
    }

    /// The guest path that names `host`, or `None` if no mount reaches it.
    ///
    /// `None` is a refusal, not a fallback: a host path no mount reaches is one
    /// the guest was never supposed to see, and handing it over unchanged would
    /// be the leak this table is here to prevent.
    pub fn to_guest(&self, host: &Path) -> Option<PathBuf> {
        let normalised = normalise_host(host)?;
        let mount = self.by_host.iter().find(|m| {
            m.host
                .to_str()
                .is_some_and(|root| under_host(&normalised, root))
        })?;
        let root = mount.host.to_str()?;
        let rest = &normalised[trimmed(root).len()..];
        Some(join(Path::new(&mount.guest), rest))
    }
}

/// A guest path and what is there: the host path the kernel knows it by, with
/// no symlink left in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub guest: String,
    pub host: PathBuf,
    /// Whether `host` is a directory rather than a single file.
    pub directory: bool,
}

/// One mount point, split the way a listing of its parent needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountPoint<'a> {
    /// The guest directory the mount point is an entry of.
    pub parent: &'a str,
    /// The entry's name in that directory.
    pub name: &'a str,
    /// What the entry is.
    pub host: &'a Path,
    /// Whether the entry is shown at all.
    pub listed: bool,
}

/// `path` lexically normalised: absolute, no `.`, no repeated or trailing
/// separators, `None` for anything else.
///
/// `..` is *not* resolved away. A guest's `..` means what the filesystem says
/// it means once symlinks are involved, and a table that collapsed it lexically
/// would answer about a different directory than the kernel would.
fn normalise(path: &str) -> Option<String> {
    let mut out = String::new();
    for part in path.strip_prefix('/')?.split('/') {
        if !matches!(part, "" | ".") {
            out.push('/');
            out.push_str(part);
        }
    }
    Some(match out.is_empty() {
        true => "/".to_string(),
        false => out,
    })
}

/// [`normalise`] for a host path: `C:\Users` is `C:/Users`, and `C:\` is `C:`.
fn normalise_host(path: &Path) -> Option<String> {
    if !path.has_root() {
        return None;
    }
    let mut out = String::new();
    for part in path.components() {
        match part {
            Component::RootDir | Component::CurDir => continue,
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    out.push(char::from(letter.to_ascii_uppercase()));
                    out.push(':');
                }
                // A network share is on no volume there is a mount for.
                _ => return None,
            },
            Component::ParentDir => {
                out.push('/');
                out.push_str("..");
            }
            Component::Normal(name) => {
                out.push('/');
                out.push_str(name.to_str()?);
            }
        }
    }
    Some(match out.is_empty() {
        true => "/".to_string(),
        false => out,
    })
}

/// What follows the first `..` in `rest` that climbs above where `rest`
/// starts, or `None` if every `..` stays inside.
///
/// FIXME (ACCURACY): depth is counted lexically, so a `..` after a symlink
/// inside the mount is judged by the link's name, not its target.
fn climb_out(rest: &str) -> Option<&str> {
    let mut depth = 0usize;
    let mut at = 0;
    for part in rest.split('/').skip(1) {
        at += 1 + part.len();
        match part {
            ".." if depth == 0 => return Some(&rest[at..]),
            ".." => depth -= 1,
            _ => depth += 1,
        }
    }
    None
}

/// The guest directory `guest` is an entry of; the root is its own parent.
fn parent(guest: &str) -> &str {
    match guest.rsplit_once('/') {
        Some(("", _)) | None => "/",
        Some((parent, _)) => parent,
    }
}

/// Each root of the host's filesystem, as a directory of [`HOST_VOLUME`].
///
/// Unlisted, so a program that walks `/Volumes` - a backup tool, a "clean up
/// old files" pass, a recursive delete gone wrong - never wanders onto the
/// host's whole filesystem.
fn host_volumes() -> Vec<Mount> {
    starnix::fs::roots()
        .into_iter()
        .map(|root| Mount {
            guest: match root.name.is_empty() {
                true => HOST_VOLUME.to_string(),
                false => format!("{HOST_VOLUME}/{}", root.name),
            },
            host: root.path,
            listed: false,
            directory: true,
        })
        .collect()
}

/// [`under`] for normalised host paths.
fn under_host(path: &str, root: &str) -> bool {
    under(path, root)
        || HOST_FOLDS_CASE && under(&path.to_ascii_lowercase(), &root.to_ascii_lowercase())
}

/// Whether the normalised `path` is `root` or something inside it.
///
/// Whole components only, so `/dev` does not claim `/device`.
fn under(path: &str, root: &str) -> bool {
    let root = trimmed(root);
    if root.is_empty() {
        return path.starts_with('/');
    }
    path == root || (path.starts_with(root) && path.as_bytes().get(root.len()) == Some(&b'/'))
}

/// `root` without the trailing separator a root path has and nothing else does.
fn trimmed(root: &str) -> &str {
    match root {
        "/" => "",
        other => other.trim_end_matches('/'),
    }
}

/// `root` with `rest`, which is either empty or begins with a separator.
///
/// Joined with `/` on every host, since `root` may be a guest directory.
fn join(root: &Path, rest: &str) -> PathBuf {
    let Some(relative) = rest.strip_prefix('/').filter(|r| !r.is_empty()) else {
        return root.to_path_buf();
    };
    let mut joined = root.as_os_str().to_owned();
    if !joined.as_encoded_bytes().ends_with(b"/") {
        joined.push("/");
    }
    joined.push(relative);
    PathBuf::from(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Table {
        Table::rooted(Path::new("/prefixes/default/root"), "user", None)
    }

    #[test]
    fn an_identity_table_claims_nothing() {
        let identity = Table::identity();
        assert!(identity.is_identity());
        assert_eq!(identity.to_host("/usr/lib/libSystem.B.dylib"), None);
        assert_eq!(identity.to_guest(Path::new("/usr/lib")), None);
    }

    #[test]
    fn a_darwin_path_lands_under_the_prefix_root() {
        assert_eq!(
            table().to_host("/usr/lib/libSystem.B.dylib"),
            Some(PathBuf::from(
                "/prefixes/default/root/usr/lib/libSystem.B.dylib"
            ))
        );
        assert_eq!(
            table().to_host("/"),
            Some(PathBuf::from("/prefixes/default/root"))
        );
    }

    /// The longest guest match wins, not the first one listed.
    #[test]
    fn a_longer_mount_beats_the_root() {
        assert_eq!(
            table().to_host("/tmp/x"),
            Some(PathBuf::from("/prefixes/default/root/tmp/x"))
        );
        assert_eq!(
            table().to_host("/dev/urandom"),
            Some(PathBuf::from("/dev/urandom"))
        );
    }

    /// A mount claims whole components. This is the bug a `starts_with` would
    /// have: `/dev` would swallow `/deuserper`.
    #[test]
    fn a_mount_does_not_claim_a_longer_name() {
        assert_eq!(
            table().to_host("/deuserper/x"),
            Some(PathBuf::from("/prefixes/default/root/deuserper/x"))
        );
    }

    /// Every host path has a guest spelling, which is what makes `to_guest`
    /// total - and what lets a guest run from outside its own prefix.
    #[cfg(unix)]
    #[test]
    fn a_host_path_outside_the_prefix_is_named_under_volumes() {
        assert_eq!(
            table().to_guest(Path::new("/home/user/Foo.app/Contents/MacOS/Foo")),
            Some(PathBuf::from(
                "/Volumes/Host/home/user/Foo.app/Contents/MacOS/Foo"
            ))
        );
        assert_eq!(
            table().to_host("/Volumes/Host/home/user/Foo.app"),
            Some(PathBuf::from("/home/user/Foo.app"))
        );
    }

    /// The prefix root is a longer *host* path than `/`, so it answers first
    /// and a file in the prefix is never named through the escape hatch.
    #[test]
    fn a_resolved_host_mount_keeps_its_guest_spelling() {
        let at = std::env::temp_dir().join(format!("rosemary-mount-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&at);
        std::fs::create_dir_all(at.join("real")).unwrap();
        libc::os::fs::symlink("real", at.join("alias")).unwrap();
        let table = Table::with(&at.join("alias"), []);
        let physical = libc::os::fs::canonicalize(at.join("real")).unwrap();
        assert_eq!(
            table.to_guest(&physical.join("file")),
            Some(PathBuf::from("/file"))
        );
        assert_eq!(
            table.to_guest(&at.join("alias/file")),
            Some(PathBuf::from("/file"))
        );
        std::fs::remove_dir_all(at).unwrap();
    }

    #[test]
    fn a_path_inside_the_prefix_is_named_by_its_darwin_path() {
        assert_eq!(
            table().to_guest(Path::new("/prefixes/default/root/usr/lib")),
            Some(PathBuf::from("/usr/lib"))
        );
        assert_eq!(
            table().to_guest(Path::new("/prefixes/default/root/private/tmp/x")),
            Some(PathBuf::from("/private/tmp/x"))
        );
    }

    #[test]
    fn every_mount_round_trips() {
        let table = table();
        for guest in [
            "/usr/lib/libSystem.B.dylib",
            "/tmp/x",
            "/dev/null",
            "/Volumes/Host/etc/hosts",
            "/Applications",
        ] {
            let host = table.to_host(guest).expect("a host path");
            assert_eq!(
                table.to_guest(&host).as_deref(),
                Some(Path::new(guest)),
                "{guest}"
            );
        }
    }

    /// What `-bundlePath` and the rest of `NSBundle` depend on: a guest joins
    /// onto the path it was given to find its own files, so the spelling it is
    /// given has to be one that maps back to the same place.
    #[cfg(unix)]
    #[test]
    fn a_bundles_paths_survive_being_joined_onto() {
        let table = table();
        let host = Path::new("/home/user/Games/Foo.app");
        let guest = table.to_guest(host).expect("a guest spelling");
        assert_eq!(
            guest,
            PathBuf::from("/Volumes/Host/home/user/Games/Foo.app")
        );
        // The guest joins onto what it was given, and lands back on the file.
        assert_eq!(
            table.to_host(guest.join("Contents/Resources/game.ios").to_str().unwrap()),
            Some(PathBuf::from(
                "/home/user/Games/Foo.app/Contents/Resources/game.ios"
            ))
        );
    }

    /// A relative path is already resolved against a host working directory, so
    /// applying the prefix to it would apply it twice.
    #[test]
    fn a_relative_path_is_left_alone() {
        assert_eq!(table().to_host("usr/lib"), None);
        assert_eq!(table().to_host(""), None);
    }

    /// Lexical `..` collapsing would answer about a different directory than
    /// the kernel does once a symlink is in the way, so it is carried through.
    #[test]
    fn a_parent_component_is_carried_not_collapsed() {
        assert_eq!(
            table().to_host("/usr/lib/../lib"),
            Some(PathBuf::from("/prefixes/default/root/usr/lib/../lib"))
        );
    }

    /// `/etc` is a link to `private/etc`, so the guest's `/etc/resolv.conf`
    /// must reach the mount at `/private/etc/resolv.conf`, as on a Mac.
    #[test]
    fn a_mount_is_reached_through_a_root_symlink() {
        let at = std::env::temp_dir().join(format!("rosemary-mount-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&at);
        std::fs::create_dir_all(at.join("private/etc")).unwrap();
        libc::os::fs::symlink("private/etc", at.join("etc")).unwrap();
        let table = Table::rooted(&at, "user", None);
        assert_eq!(
            table.to_host("/etc/resolv.conf"),
            Some(PathBuf::from("/etc/resolv.conf"))
        );
        assert_eq!(table.to_host("/etc/hosts"), Some(at.join("etc/hosts")));
        assert_eq!(
            point(&table, "/etc/resolv.conf").map(|p| p.host),
            Some(Path::new("/etc/resolv.conf"))
        );
        assert_eq!(
            table.to_guest(Path::new("/etc/resolv.conf")),
            Some(PathBuf::from("/private/etc/resolv.conf")),
            "the canonical spelling names the host file"
        );
        std::fs::remove_dir_all(at).unwrap();
    }

    #[test]
    fn a_mapping_names_each_mount_once() {
        let mappings = table().mappings();
        let mut guests: Vec<_> = mappings.iter().map(|m| m.guest.as_str()).collect();
        guests.sort();
        assert_eq!(guests.len(), {
            guests.dedup();
            guests.len()
        });
        assert!(guests.contains(&"/") && guests.contains(&"/dev"));
        assert_eq!(Table::identity().mappings()[0].host, Path::new("/"));
    }

    fn point<'a>(table: &'a Table, guest: &str) -> Option<MountPoint<'a>> {
        table
            .mount_points()
            .find(|p| format!("{}/{}", p.parent.trim_end_matches('/'), p.name) == guest)
    }

    #[test]
    fn a_mount_point_is_an_entry_of_its_guest_parent() {
        let table = table();
        assert_eq!(
            point(&table, "/dev"),
            Some(MountPoint {
                parent: "/",
                name: "dev",
                host: Path::new("/dev"),
                listed: true,
            })
        );
        assert_eq!(
            point(&table, "/private/etc/resolv.conf").map(|p| (p.parent, p.name)),
            Some(("/private/etc", "resolv.conf"))
        );
        // The root is the directory being listed, never an entry of one.
        assert!(table.mount_points().all(|p| !p.name.is_empty()));
    }

    /// The kernel would resolve a `..` out of a mount against the host
    /// directory behind it, so the climb out is the table's to resolve.
    #[cfg(unix)]
    #[test]
    fn parent_of_a_mount_point_is_the_guest_parent() {
        let table = Table::rooted(
            Path::new("/prefixes/default/root"),
            "u",
            Some(Path::new("/home/u")),
        );
        let root = Path::new("/prefixes/default/root");
        for (guest, host) in [
            ("/dev/..", root.to_path_buf()),
            ("/dev/../etc/passwd", root.join("etc/passwd")),
            ("/Volumes/Host/..", root.join("Volumes")),
            ("/Volumes/Host/home/../..", root.join("Volumes")),
            ("/Users/u/..", root.join("Users")),
            (
                "/Users/u/../u/Documents",
                PathBuf::from("/home/u/Documents"),
            ),
            ("/..", root.to_path_buf()),
            ("/../../usr", root.join("usr")),
        ] {
            assert_eq!(table.to_host(guest), Some(host), "{guest}");
        }
    }

    /// A file mount has no parent to climb to, so the kernel's ENOTDIR stands
    /// rather than the host file's neighbours.
    #[test]
    fn a_climb_out_of_a_file_mount_stays_on_the_file() {
        assert_eq!(
            table().to_host("/private/etc/resolv.conf/../hosts"),
            Some(PathBuf::from("/etc/resolv.conf/../hosts"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_mount_named_below_another_directory_is_noticed() {
        let table = table();
        assert!(table.names_mount_elsewhere("/Users/u/.wine/dosdevices/z:/Volumes/Host/home"));
        assert!(!table.names_mount_elsewhere("/Volumes/Host/home"));
        assert!(!table.names_mount_elsewhere("/Users/u/Hostess"));
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_walk_into_a_mount_crosses_it() {
        let table = table();
        let root = table.to_host("/").unwrap();
        assert_eq!(
            table.to_host_beneath(&root, "Volumes/Host/etc"),
            Some(PathBuf::from("/etc"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_climb_out_of_a_mount_lands_in_its_guest_parent() {
        let table = table();
        let root = table.to_host("/").unwrap();
        assert_eq!(
            table.to_host_beneath(Path::new("/"), ".."),
            Some(root.join("Volumes"))
        );
    }

    #[test]
    fn a_relative_walk_within_a_mount_is_left_to_the_kernel() {
        let table = table();
        let root = table.to_host("/").unwrap();
        assert_eq!(
            table.to_host_beneath(&root, "usr/lib/libSystem.B.dylib"),
            None
        );
        assert_eq!(table.to_host_beneath(&root.join("usr/lib"), "../bin"), None);
    }

    /// The escape hatch is reachable by name and nowhere else.
    #[cfg(unix)]
    #[test]
    fn the_host_volume_is_not_listed() {
        let table = table();
        let host = point(&table, "/Volumes/Host").expect("the host mount");
        assert_eq!(
            (host.parent, host.name, host.listed),
            ("/Volumes", "Host", false)
        );
        assert_eq!(
            table.to_host("/Volumes/Host/etc"),
            Some(PathBuf::from("/etc"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn each_drive_is_a_directory_of_the_host_volume() {
        let table = Table::rooted(Path::new(r"C:\prefix\root"), "user", None);
        for (host, guest) in [
            (
                r"C:\Windows\notepad.exe",
                "/Volumes/Host/C/Windows/notepad.exe",
            ),
            (r"\\?\C:\Windows", "/Volumes/Host/C/Windows"),
            (r"c:/PREFIX/root/usr", "/usr"),
        ] {
            assert_eq!(table.to_guest(Path::new(host)), Some(PathBuf::from(guest)));
        }
        let host = table.to_host("/Volumes/Host/C/Windows").unwrap();
        assert_eq!(host.to_str(), Some("C:/Windows"));
        let unrooted = Table::unrooted();
        assert_eq!(unrooted.to_host("/usr/lib"), None);
        assert_eq!(
            unrooted.to_guest(Path::new(r"C:\")),
            Some(PathBuf::from("/Volumes/Host/C"))
        );
    }

    #[test]
    fn a_host_home_mount_replaces_the_prefixs_own() {
        let table = Table::rooted(
            Path::new("/prefixes/default/root"),
            "user",
            Some(Path::new("/home/user")),
        );
        assert_eq!(
            table.to_host("/Users/user/Documents"),
            Some(PathBuf::from("/home/user/Documents"))
        );
        assert_eq!(
            point(&table, "/Users/user").map(|p| (p.parent, p.name, p.listed)),
            Some(("/Users", "user", true))
        );
        // ...and another user's home is still the prefix's.
        assert_eq!(
            table.to_host("/Users/someone/Documents"),
            Some(PathBuf::from(
                "/prefixes/default/root/Users/someone/Documents"
            ))
        );
    }

    #[test]
    fn a_provided_file_shadows_the_prefixs_own() {
        let table = Table::rooted_with_files(
            Path::new("/prefixes/default/root"),
            "user",
            None,
            &[(
                "/System/Library/CoreServices/SystemVersion.plist",
                Path::new("/prefixes/default/.rosemary/system-version/x.plist"),
            )],
        );
        assert_eq!(
            table.to_host("/System/Library/CoreServices/SystemVersion.plist"),
            Some(PathBuf::from(
                "/prefixes/default/.rosemary/system-version/x.plist"
            ))
        );
        assert_eq!(
            table.to_host("/System/Library/CoreServices/Finder.app"),
            Some(PathBuf::from(
                "/prefixes/default/root/System/Library/CoreServices/Finder.app"
            ))
        );
    }
}
