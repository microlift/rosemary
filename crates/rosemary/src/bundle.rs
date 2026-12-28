use std::path::{Path, PathBuf};

/// Set in the re-executed process, so it never re-executes again.
#[cfg(target_os = "macos")]
const GUARD: &str = "ROSEMARY_BUNDLED";

/// Resolve a bundle to its executable without resolving the bundle's symlinks.
/// Loose executable paths pass through unchanged.
pub fn executable(path: &Path) -> std::io::Result<PathBuf> {
    if !path.is_dir() {
        return Ok(path.to_path_buf());
    }
    let invalid = |message| std::io::Error::new(std::io::ErrorKind::InvalidData, message);
    let plist_path = path.join("Contents/Info.plist");
    let bytes = std::fs::read(&plist_path)
        .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", plist_path.display())))?;
    let info = foundation::plist::parse(&bytes)
        .map_err(|e| invalid(format!("{}: {e}", plist_path.display())))?;
    if info.as_dictionary().is_none() {
        return Err(invalid("Info.plist must contain a dictionary".to_string()));
    }
    // Match CFBundle's fallback for an absent or empty executable name.
    let name = ["CFBundleExecutable", "NSExecutable"]
        .iter()
        .find_map(|key| info.get(key)?.as_str().filter(|name| !name.is_empty()))
        .map(std::ffi::OsStr::new)
        .or_else(|| path.file_stem())
        .ok_or_else(|| invalid("the bundle has no executable name".to_string()))?;
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(invalid(
            "the bundle executable name must be a filename".to_string(),
        ));
    }
    let exe = path.join("Contents/MacOS").join(name);
    let metadata = std::fs::metadata(&exe)
        .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", exe.display())))?;
    if !metadata.is_file() {
        return Err(invalid(format!("{} is not a file", exe.display())));
    }
    Ok(exe)
}

/// The `CFBundleIdentifier` of the bundle at `path`, if it is one.
pub fn identifier(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path.join("Contents/Info.plist")).ok()?;
    let info = foundation::plist::parse(&bytes).ok()?;
    Some(info.get("CFBundleIdentifier")?.as_str()?.to_string())
}

/// The bundle a path is the main executable of: `<X>.app` for
/// `<X>.app/Contents/MacOS/<exe>`.
pub fn enclosing(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    if macos.file_name()? != "MacOS" {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    let app = contents.parent()?;
    contents
        .join("Info.plist")
        .is_file()
        .then(|| app.to_path_buf())
}

/// Build a mirror of the guest's bundle around this executable and return the path to
/// run instead of the current one.
#[cfg(target_os = "macos")]
pub fn remirror(guest: &Path) -> Option<PathBuf> {
    if std::env::var_os(GUARD).is_some() {
        return None;
    }
    // Canonical first.
    let guest = libc::os::fs::canonicalize(guest).ok()?;
    let app = enclosing(&guest)?;
    let host = std::env::current_exe().ok()?;
    let root = cache_dir()?.join(key(&app));
    mirror(&app, &root, guest.file_name()?, &host)
}

/// Lay out the mirror of `app` under `root`, with `host` standing in for the
/// executable `exe_name`. Everything else is a symlink into the original, so
/// what the guest writes lands there; what it made beside those links on an
/// earlier run is moved over first.
#[cfg(target_os = "macos")]
fn mirror(app: &Path, root: &Path, exe_name: &std::ffi::OsStr, host: &Path) -> Option<PathBuf> {
    let mirror = link_ancestors(app, root)?;
    let contents = mirror.join("Contents");
    let macos = contents.join("MacOS");
    std::fs::create_dir_all(&macos).ok()?;

    adopt(&mirror, app, &["Contents"]);
    link_children(app, &mirror, &["Contents"]);

    let plist = app.join("Contents/Info.plist");
    copy_if_newer(&plist, &contents.join("Info.plist"))?;
    adopt(&contents, &app.join("Contents"), &["Info.plist", "MacOS"]);
    link_children(&app.join("Contents"), &contents, &["Info.plist", "MacOS"]);

    let exe = exe_name.to_string_lossy();
    let staging_name = format!(".{exe}.staging");
    adopt(&macos, &app.join("Contents/MacOS"), &[&exe, &staging_name]);
    link_children(&app.join("Contents/MacOS"), &macos, &[]);

    let dest = macos.join(exe_name);
    let _ = std::fs::remove_file(&dest);
    let staging = macos.join(staging_name);
    std::fs::copy(host, &staging).ok()?;
    std::fs::rename(&staging, &dest).ok()?;

    Some(dest)
}

/// Replace this process with `exe`, keeping the arguments.
#[cfg(target_os = "macos")]
pub fn reexec(exe: &Path) -> std::io::Error {
    use libc::os::ffi::OsStrExt;
    use std::ffi::CString;

    // SAFETY: `setenv` before any thread has been started; the strings are
    // NUL-terminated and copied by the call.
    unsafe { std::env::set_var(GUARD, "1") };

    let Ok(path) = CString::new(exe.as_os_str().as_bytes()) else {
        return std::io::Error::other("the mirror's path contains a NUL");
    };
    let args: Vec<CString> = std::env::args_os()
        .filter_map(|a| CString::new(a.as_bytes()).ok())
        .collect();
    let mut argv: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    // SAFETY: `path` and every element of `argv` are NUL-terminated and live
    // until the call returns, which it only does on failure.
    unsafe { libc::execv(path.as_ptr(), argv.as_ptr()) };
    std::io::Error::last_os_error()
}

/// Where mirrors live: this user's cache, never inside the application.
#[cfg(target_os = "macos")]
fn cache_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Caches/rosemary/bundles"))
}

/// A directory name for the application. It must not change with this binary:
/// what the guest created in the mirror is moved into the original on the next
/// launch, which a fresh mirror would never see. The executable is replaced on
/// every launch, so a rebuilt `rosemary` never runs from a stale copy.
#[cfg(target_os = "macos")]
fn key(app: &Path) -> String {
    // Not cryptographic and does not need to be: a collision costs a re-link.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in app.as_os_str().as_encoded_bytes() {
        h = (h ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Symlink every entry of `from` into `to`, skipping `except`.
///
/// Best-effort throughout.
#[cfg(target_os = "macos")]
fn link_ancestors(app: &Path, root: &Path) -> Option<PathBuf> {
    let app_name = app.file_name()?;
    let Some(parent) = app.parent() else {
        std::fs::create_dir_all(root).ok()?;
        return Some(root.join(app_name));
    };
    let parent_name = parent.file_name()?;
    let mirror_parent = root.join(parent_name);
    std::fs::create_dir_all(&mirror_parent).ok()?;

    // The grandparent's children beside the reproduced parent, then the
    // parent's beside the reproduced `.app`.
    let (parent_str, app_str) = (parent_name.to_string_lossy(), app_name.to_string_lossy());
    if let Some(grand) = parent.parent() {
        adopt(root, grand, &[&parent_str]);
        link_children(grand, root, &[&parent_str]);
    }
    adopt(&mirror_parent, parent, &[&app_str]);
    link_children(parent, &mirror_parent, &[&app_str]);
    Some(mirror_parent.join(app_name))
}

#[cfg(target_os = "macos")]
fn link_children(from: &Path, to: &Path, except: &[&str]) {
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if except.iter().any(|e| name == **e) {
            continue;
        }
        let dest = to.join(&name);
        if std::fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        let _ = libc::os::fs::symlink(entry.path(), dest);
    }
}

/// Move what the guest created in the mirror directory `from` (anything but a
/// link) to `to`, the directory it stands for, so that it outlives the mirror
/// and a run from the original bundle sees it.
#[cfg(target_os = "macos")]
fn adopt(from: &Path, to: &Path, except: &[&str]) {
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if except.iter().any(|e| name == **e) || entry.file_type().is_ok_and(|t| t.is_symlink()) {
            continue;
        }
        let (made, dest) = (entry.path(), to.join(&name));
        if std::fs::symlink_metadata(&dest).is_ok() {
            eprintln!(
                "rosemary: {} is both in the bundle mirror and at {}; leaving both",
                made.display(),
                dest.display()
            );
        } else if let Err(e) = std::fs::rename(&made, &dest) {
            eprintln!(
                "rosemary: could not move {} to {}: {e}",
                made.display(),
                dest.display()
            );
        }
    }
}

/// Copy `from` to `to` unless `to` is already at least as new.
#[cfg(target_os = "macos")]
fn copy_if_newer(from: &Path, to: &Path) -> Option<()> {
    let src = std::fs::metadata(from).ok()?.modified().ok()?;
    let fresh = std::fs::metadata(to)
        .and_then(|m| m.modified())
        .map(|dst| dst >= src)
        .unwrap_or(false);
    if !fresh {
        std::fs::copy(from, to).ok()?;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_bundle_executables_from_xml_and_binary_plists() {
        let dir = std::env::temp_dir().join(format!("rosemary-resolve-{}", std::process::id()));
        let app = dir.join("Different Name.app");
        let macos = app.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).unwrap();
        let exe = macos.join("Runner");
        std::fs::write(&exe, b"").unwrap();
        let plist = app.join("Contents/Info.plist");
        let binary: &[u8] = &[
            98, 112, 108, 105, 115, 116, 48, 48, 209, 1, 2, 95, 16, 18, 67, 70, 66, 117, 110, 100,
            108, 101, 69, 120, 101, 99, 117, 116, 97, 98, 108, 101, 86, 82, 117, 110, 110, 101,
            114, 8, 11, 32, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 39,
        ];
        for info in [
            &b"<plist><dict><key>CFBundleExecutable</key><string>Runner</string></dict></plist>"[..],
            binary,
        ] {
            std::fs::write(&plist, info).unwrap();
            assert_eq!(executable(&app).unwrap(), exe);
            assert_eq!(executable(&exe).unwrap(), exe);
            let link = dir.join("Linked.app");
            let _ = libc::os::fs::remove_file(&link);
            libc::os::fs::symlink(&app, &link).unwrap();
            assert_eq!(
                executable(&link).unwrap(),
                link.join("Contents/MacOS/Runner")
            );
        }
        std::fs::write(macos.join("Different Name"), b"").unwrap();
        for info in [
            "<dict></dict>",
            "<dict><key>CFBundleExecutable</key><string></string></dict>",
        ] {
            std::fs::write(&plist, format!("<plist>{info}</plist>")).unwrap();
            assert_eq!(executable(&app).unwrap(), macos.join("Different Name"));
        }
        std::fs::write(
            &plist,
            "<plist><dict><key>NSExecutable</key><string>Runner</string></dict></plist>",
        )
        .unwrap();
        assert_eq!(executable(&app).unwrap(), exe);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_bundles_report_the_problem() {
        let app = std::env::temp_dir().join(format!("rosemary-invalid-{}.app", std::process::id()));
        std::fs::create_dir_all(app.join("Contents/MacOS/Directory")).unwrap();
        let plist = app.join("Contents/Info.plist");
        assert!(
            executable(&app)
                .unwrap_err()
                .to_string()
                .contains("Info.plist")
        );
        for info in ["garbage", "<plist><array></array></plist>"] {
            std::fs::write(&plist, info).unwrap();
            assert_eq!(
                executable(&app).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
        }
        for (name, message) in [
            ("Missing", "Missing"),
            ("Directory", "not a file"),
            ("../outside", "must be a filename"),
            ("/bin/sh", "must be a filename"),
        ] {
            std::fs::write(&plist, format!("<plist><dict><key>CFBundleExecutable</key><string>{name}</string></dict></plist>")).unwrap();
            let error = executable(&app).unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
        std::fs::remove_dir_all(app).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_guest_writes_beside_contents_into_the_original_bundle() {
        let dir = std::env::temp_dir().join(format!("rosemary-mirror-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = dir.join("steam/Game/Game.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/Info.plist"), b"").unwrap();
        std::fs::write(app.join("Contents/MacOS/Game"), b"guest").unwrap();
        std::fs::create_dir_all(app.join("Saves")).unwrap();
        let host = dir.join("rosemary");
        std::fs::write(&host, b"host").unwrap();
        let root = dir.join("cache");

        let exe = mirror(&app, &root, "Game".as_ref(), &host).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"host");
        let mirrored = exe.parent().unwrap().parent().unwrap().parent().unwrap();
        // A directory the bundle already has is shared, not shadowed.
        std::fs::write(mirrored.join("Saves/slot0"), b"save").unwrap();
        assert_eq!(std::fs::read(app.join("Saves/slot0")).unwrap(), b"save");

        // What the guest makes where the bundle has nothing reaches the
        // original on the next launch, at every mirrored level.
        std::fs::create_dir(mirrored.join("New")).unwrap();
        std::fs::write(mirrored.join("Contents/made"), b"c").unwrap();
        std::fs::write(mirrored.parent().unwrap().join("beside"), b"p").unwrap();
        mirror(&app, &root, "Game".as_ref(), &host).unwrap();
        assert!(app.join("New").is_dir());
        assert!(mirrored.join("New").is_symlink());
        assert_eq!(std::fs::read(app.join("Contents/made")).unwrap(), b"c");
        assert_eq!(std::fs::read(dir.join("steam/Game/beside")).unwrap(), b"p");
        assert_eq!(
            std::fs::read(app.join("Contents/MacOS/Game")).unwrap(),
            b"guest"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bundle_is_recognised_by_shape_and_not_by_name() {
        let dir = std::env::temp_dir().join(format!("rosemary-bundle-{}", std::process::id()));
        let macos = dir.join("Thing.app/Contents/MacOS");
        std::fs::create_dir_all(&macos).expect("create");
        let exe = macos.join("whatever");
        std::fs::write(&exe, b"").expect("write");

        // No `Info.plist`: `CFBundle` would not call this a bundle either, and
        // mirroring one would produce a bundle with no `CFBundleExecutable`.
        assert_eq!(enclosing(&exe), None);

        std::fs::write(dir.join("Thing.app/Contents/Info.plist"), b"").expect("write");
        assert_eq!(enclosing(&exe), Some(dir.join("Thing.app")));

        // The executable's name is not consulted, which matches `CFBundle`:
        // the rule is two directories up from `Contents/MacOS`.
        let other = macos.join("some-other-name");
        std::fs::write(&other, b"").expect("write");
        assert_eq!(enclosing(&other), Some(dir.join("Thing.app")));

        // A plain path is not in a bundle and must not be treated as one.
        assert_eq!(enclosing(Path::new("/bin/ls")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
