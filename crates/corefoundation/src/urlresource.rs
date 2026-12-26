// The C spellings are the interface.
#![allow(non_snake_case)]

use std::ffi::c_void;

use objc::class::Class;
use objc::object::Id;

use crate::base::{CFIndex, CFTypeRef};

/// `Boolean`, which is a byte.
type Boolean = u8;

/// The resource-property keys, as `(Mach-O name, value)`.
///
/// Both spellings of each, because a program may import either and they are one
/// constant on a Mac. Every one is a `CFStringRef` **variable**, so each goes
/// through [`crate::base::global_cell`].
pub const KEYS: &[(&str, &str)] = &[
    ("_kCFURLNameKey", NAME),
    ("_NSURLNameKey", NAME),
    ("_kCFURLLocalizedNameKey", LOCALIZED_NAME),
    ("_NSURLLocalizedNameKey", LOCALIZED_NAME),
    ("_kCFURLIsHiddenKey", IS_HIDDEN),
    ("_NSURLIsHiddenKey", IS_HIDDEN),
    ("_kCFURLIsSystemImmutableKey", IS_SYSTEM_IMMUTABLE),
    ("_NSURLIsSystemImmutableKey", IS_SYSTEM_IMMUTABLE),
    ("_kCFURLIsPackageKey", IS_PACKAGE),
    ("_NSURLIsPackageKey", IS_PACKAGE),
    ("_kCFURLIsAliasFileKey", IS_ALIAS_FILE),
    ("_NSURLIsAliasFileKey", IS_ALIAS_FILE),
    ("_kCFURLIsDirectoryKey", IS_DIRECTORY),
    ("_NSURLIsDirectoryKey", IS_DIRECTORY),
    ("_kCFURLIsRegularFileKey", IS_REGULAR_FILE),
    ("_NSURLIsRegularFileKey", IS_REGULAR_FILE),
    ("_kCFURLIsSymbolicLinkKey", IS_SYMBOLIC_LINK),
    ("_NSURLIsSymbolicLinkKey", IS_SYMBOLIC_LINK),
    ("_kCFURLFileSizeKey", FILE_SIZE),
    ("_NSURLFileSizeKey", FILE_SIZE),
    (
        "_kCFURLTotalFileAllocatedSizeKey",
        TOTAL_FILE_ALLOCATED_SIZE,
    ),
    ("_NSURLTotalFileAllocatedSizeKey", TOTAL_FILE_ALLOCATED_SIZE),
    ("_kCFURLFileResourceIdentifierKey", FILE_RESOURCE_IDENTIFIER),
    ("_NSURLFileResourceIdentifierKey", FILE_RESOURCE_IDENTIFIER),
    // Read and cleared by a program that unquarantines what it downloaded.
    // Nothing on this host records a quarantine, so nothing answers it.
    ("_kCFURLQuarantinePropertiesKey", QUARANTINE_PROPERTIES),
    ("_NSURLQuarantinePropertiesKey", QUARANTINE_PROPERTIES),
    ("_kCFURLVolumeURLKey", VOLUME_URL),
    ("_NSURLVolumeURLKey", VOLUME_URL),
    ("_kCFURLVolumeTotalCapacityKey", VOLUME_TOTAL_CAPACITY),
    ("_NSURLVolumeTotalCapacityKey", VOLUME_TOTAL_CAPACITY),
    (
        "_kCFURLVolumeAvailableCapacityKey",
        VOLUME_AVAILABLE_CAPACITY,
    ),
    (
        "_NSURLVolumeAvailableCapacityKey",
        VOLUME_AVAILABLE_CAPACITY,
    ),
    (
        "_kCFURLVolumeAvailableCapacityForImportantUsageKey",
        VOLUME_AVAILABLE_CAPACITY_FOR_IMPORTANT_USAGE,
    ),
    ("_kCFURLVolumeIdentifierKey", VOLUME_IDENTIFIER),
    ("_NSURLVolumeIdentifierKey", VOLUME_IDENTIFIER),
    ("_kCFURLPathKey", PATH),
    ("_NSURLPathKey", PATH),
    ("_kCFURLIsVolumeKey", IS_VOLUME),
    ("_NSURLIsVolumeKey", IS_VOLUME),
    ("_kCFURLVolumeNameKey", VOLUME_NAME),
    ("_NSURLVolumeNameKey", VOLUME_NAME),
    // Dates are `CFDate`s, which Foundation's `NSDate` stands in for, so
    // Foundation answers these two; see `foundation::url`.
    (
        "_kCFURLContentModificationDateKey",
        CONTENT_MODIFICATION_DATE,
    ),
    (
        "_NSURLContentModificationDateKey",
        CONTENT_MODIFICATION_DATE,
    ),
    ("_kCFURLAddedToDirectoryDateKey", ADDED_TO_DIRECTORY_DATE),
    ("_NSURLAddedToDirectoryDateKey", ADDED_TO_DIRECTORY_DATE),
    ("_kCFURLFileResourceTypeKey", FILE_RESOURCE_TYPE),
    ("_NSURLFileResourceTypeKey", FILE_RESOURCE_TYPE),
    ("_kCFURLHasHiddenExtensionKey", HAS_HIDDEN_EXTENSION),
    ("_NSURLHasHiddenExtensionKey", HAS_HIDDEN_EXTENSION),
    ("_kCFURLIsApplicationKey", IS_APPLICATION),
    ("_kCFURLTypeIdentifierKey", TYPE_IDENTIFIER),
    ("_NSURLTypeIdentifierKey", TYPE_IDENTIFIER),
    ("_NSURLIsApplicationKey", IS_APPLICATION),
    ("_kCFURLParentDirectoryURLKey", PARENT_DIRECTORY_URL),
    ("_NSURLParentDirectoryURLKey", PARENT_DIRECTORY_URL),
    ("_kCFURLTagNamesKey", TAG_NAMES),
    ("_kCFURLIsExcludedFromBackupKey", IS_EXCLUDED_FROM_BACKUP),
    ("_NSURLTagNamesKey", TAG_NAMES),
    ("_kCFURLVolumeIsInternalKey", VOLUME_IS_INTERNAL),
    ("_NSURLVolumeIsInternalKey", VOLUME_IS_INTERNAL),
    ("_kCFURLVolumeIsRemovableKey", VOLUME_IS_REMOVABLE),
    ("_NSURLVolumeIsRemovableKey", VOLUME_IS_REMOVABLE),
    ("_kCFURLVolumeIsLocalKey", VOLUME_IS_LOCAL),
    ("_NSURLVolumeIsLocalKey", VOLUME_IS_LOCAL),
    (
        "_kCFURLVolumeSupportsCaseSensitiveNamesKey",
        VOLUME_SUPPORTS_CASE_SENSITIVE_NAMES,
    ),
    (
        "_NSURLVolumeSupportsCaseSensitiveNamesKey",
        VOLUME_SUPPORTS_CASE_SENSITIVE_NAMES,
    ),
    // An icon is an `NSImage`, which AppKit answers if it is loaded.
    ("_kCFURLEffectiveIconKey", EFFECTIVE_ICON),
    ("_NSURLEffectiveIconKey", EFFECTIVE_ICON),
    // The values `NSURLFileResourceTypeKey` answers with.
    ("_kCFURLFileResourceTypeNamedPipe", TYPE_NAMED_PIPE),
    ("_NSURLFileResourceTypeNamedPipe", TYPE_NAMED_PIPE),
    (
        "_kCFURLFileResourceTypeCharacterSpecial",
        TYPE_CHARACTER_SPECIAL,
    ),
    (
        "_NSURLFileResourceTypeCharacterSpecial",
        TYPE_CHARACTER_SPECIAL,
    ),
    ("_kCFURLFileResourceTypeDirectory", TYPE_DIRECTORY),
    ("_NSURLFileResourceTypeDirectory", TYPE_DIRECTORY),
    ("_kCFURLFileResourceTypeBlockSpecial", TYPE_BLOCK_SPECIAL),
    ("_NSURLFileResourceTypeBlockSpecial", TYPE_BLOCK_SPECIAL),
    ("_kCFURLFileResourceTypeRegular", TYPE_REGULAR),
    ("_NSURLFileResourceTypeRegular", TYPE_REGULAR),
    ("_kCFURLFileResourceTypeSymbolicLink", TYPE_SYMBOLIC_LINK),
    ("_NSURLFileResourceTypeSymbolicLink", TYPE_SYMBOLIC_LINK),
    ("_kCFURLFileResourceTypeSocket", TYPE_SOCKET),
    ("_NSURLFileResourceTypeSocket", TYPE_SOCKET),
    ("_kCFURLFileResourceTypeUnknown", TYPE_UNKNOWN),
    ("_NSURLFileResourceTypeUnknown", TYPE_UNKNOWN),
    // Resource and bundle keys.
    ("_NSURLContentTypeKey", "NSURLContentTypeKey"),
    (
        "_NSURLIsExcludedFromBackupKey",
        "NSURLIsExcludedFromBackupKey",
    ),
    ("__kCFBundleNumericVersionKey", "CFBundleNumericVersion"),
];

const NAME: &str = "NSURLNameKey";
const LOCALIZED_NAME: &str = "NSURLLocalizedNameKey";
const IS_SYSTEM_IMMUTABLE: &str = "NSURLIsSystemImmutableKey";
const IS_HIDDEN: &str = "NSURLIsHiddenKey";
const IS_PACKAGE: &str = "NSURLIsPackageKey";
const IS_ALIAS_FILE: &str = "NSURLIsAliasFileKey";
const IS_DIRECTORY: &str = "NSURLIsDirectoryKey";
const IS_REGULAR_FILE: &str = "NSURLIsRegularFileKey";
const IS_SYMBOLIC_LINK: &str = "NSURLIsSymbolicLinkKey";
const FILE_SIZE: &str = "NSURLFileSizeKey";
const TOTAL_FILE_ALLOCATED_SIZE: &str = "NSURLTotalFileAllocatedSizeKey";
const FILE_RESOURCE_IDENTIFIER: &str = "NSURLFileResourceIdentifierKey";
const QUARANTINE_PROPERTIES: &str = "NSURLQuarantinePropertiesKey";
const VOLUME_URL: &str = "NSURLVolumeURLKey";
const VOLUME_TOTAL_CAPACITY: &str = "NSURLVolumeTotalCapacityKey";
const VOLUME_AVAILABLE_CAPACITY: &str = "NSURLVolumeAvailableCapacityKey";
const VOLUME_AVAILABLE_CAPACITY_FOR_IMPORTANT_USAGE: &str =
    "NSURLVolumeAvailableCapacityForImportantUsageKey";
const VOLUME_IDENTIFIER: &str = "NSURLVolumeIdentifierKey";
const PATH: &str = "_NSURLPathKey";
const IS_VOLUME: &str = "NSURLIsVolumeKey";
const VOLUME_NAME: &str = "NSURLVolumeNameKey";
pub const CONTENT_MODIFICATION_DATE: &str = "NSURLContentModificationDateKey";
pub const ADDED_TO_DIRECTORY_DATE: &str = "NSURLAddedToDirectoryDateKey";
const FILE_RESOURCE_TYPE: &str = "NSURLFileResourceTypeKey";
const HAS_HIDDEN_EXTENSION: &str = "NSURLHasHiddenExtensionKey";
const IS_APPLICATION: &str = "NSURLIsApplicationKey";
const TYPE_IDENTIFIER: &str = "NSURLTypeIdentifierKey";
const PARENT_DIRECTORY_URL: &str = "NSURLParentDirectoryURLKey";
const TAG_NAMES: &str = "NSURLTagNamesKey";
const IS_EXCLUDED_FROM_BACKUP: &str = "NSURLIsExcludedFromBackupKey";
const VOLUME_IS_INTERNAL: &str = "NSURLVolumeIsInternalKey";
const VOLUME_IS_REMOVABLE: &str = "NSURLVolumeIsRemovableKey";
const VOLUME_IS_LOCAL: &str = "NSURLVolumeIsLocalKey";
const VOLUME_SUPPORTS_CASE_SENSITIVE_NAMES: &str = "NSURLVolumeSupportsCaseSensitiveNamesKey";
pub const EFFECTIVE_ICON: &str = "NSURLEffectiveIconKey";
const TYPE_NAMED_PIPE: &str = "NSFileTypeNamedPipe";
const TYPE_CHARACTER_SPECIAL: &str = "NSFileTypeCharacterSpecial";
const TYPE_DIRECTORY: &str = "NSFileTypeDirectory";
const TYPE_BLOCK_SPECIAL: &str = "NSFileTypeBlockSpecial";
const TYPE_REGULAR: &str = "NSFileTypeRegular";
const TYPE_SYMBOLIC_LINK: &str = "NSFileTypeSymbolicLink";
const TYPE_SOCKET: &str = "NSFileTypeSocket";
const TYPE_UNKNOWN: &str = "NSFileTypeUnknown";

/// The unit of `st_blocks`, whatever the filesystem's own block size.
const STAT_BLOCK_SIZE: u64 = 512;

/// What a Mac calls its boot volume, and so what the guest's `/` is called.
const ROOT_VOLUME_NAME: &str = "Macintosh HD";

/// The guest path of the volume `guest` is on, by a Mac's layout rather than
/// this host's mounts: `/Volumes/<name>` is a volume and everything else is on
/// `/`. A prefix's root is a directory here, not a mount, so `st_dev` would
/// answer about the host instead.
fn guest_volume(guest: &str) -> &str {
    let Some(rest) = guest.strip_prefix("/Volumes/") else {
        return "/";
    };
    let name = rest.split('/').next().unwrap_or("");
    match name.is_empty() {
        true => "/",
        false => &guest[.."/Volumes/".len() + name.len()],
    }
}

/// Whether `guest` is the root of the volume it is on.
fn is_volume_root(guest: &str) -> bool {
    let trimmed = match guest.trim_end_matches('/') {
        "" => "/",
        other => other,
    };
    guest_volume(trimmed) == trimmed
}

/// The extensions that make a *directory* a package - a bundle the user sees as
/// one file rather than as a folder.
///
/// A list rather than a type query, because the type query is Launch Services
/// asking whether a UTI conforms to `com.apple.package`, and there is none here.
/// These are the extensions that conform to it in practice, and the ones a file
/// dialog has to get right: an `.app` shown as a folder is a file dialog the user
/// cannot open an application from.
const PACKAGE_EXTENSIONS: &[&str] = &[
    "app",
    "bundle",
    "framework",
    "plugin",
    "kext",
    "pkg",
    "mpkg",
    "docset",
    "xcodeproj",
    "xcworkspace",
    "playground",
    "rtfd",
    "scptd",
    "download",
    "photoslibrary",
    "fcpbundle",
    "logicx",
    "band",
];

/// The type identifier of the item at `path`, as Finder's own types name it.
///
/// Launch Services would also know the types installed applications declare
/// for their documents; with no such database here, a package or file whose
/// extension only an application declares is a plain package, or has the
/// dynamic identifier [`crate::uti`] makes for its extension.
fn type_identifier(
    guest: &str,
    path: &std::path::Path,
    metadata: &libc::os::fs::Metadata,
) -> String {
    use libc::os::fs::PermissionsExt;
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if metadata.is_symlink() {
        return "public.symlink".to_string();
    }
    if metadata.is_dir() {
        let identifier = match extension.as_deref() {
            _ if is_volume_root(guest) => "public.volume",
            Some("app") => "com.apple.application-bundle",
            Some("framework") => "com.apple.framework",
            Some("bundle") => "com.apple.bundle",
            _ if is_package(path) => "com.apple.package",
            _ => "public.folder",
        };
        return identifier.to_string();
    }
    if !metadata.is_file() {
        return "public.item".to_string();
    }
    match extension {
        Some(ext) => crate::uti::identifier_for(crate::uti::FILENAME_EXTENSION, &ext)
            .expect("a filename extension is a tag class with a column"),
        None if metadata.permissions().mode() & 0o111 != 0 => "public.unix-executable".to_string(),
        None => "public.data".to_string(),
    }
}

/// Whether `path` names a package: a directory whose extension says the user
/// should see it as one file.
fn is_package(path: &std::path::Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| PACKAGE_EXTENSIONS.iter().any(|p| e.eq_ignore_ascii_case(p)))
}

/// Whether `path` is hidden.
///
/// A leading dot, which is what "hidden" means on every filesystem this host has.
/// Apple also honours a per-file Finder flag in the volume's metadata; ext4 has
/// nowhere to keep one, so a file hidden *only* that way on a Mac is not hidden
/// here - and there is no way for it to be.
fn is_hidden(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.') && n != "." && n != "..")
}

/// The mount point `path` is on, found by walking up until the device changes.
///
/// The device number rather than a mount table, because that is the question:
/// the volume is the outermost directory still on the same filesystem, and
/// `st_dev` is what says so on either host.
fn volume_of(path: &std::path::Path) -> std::path::PathBuf {
    let Some(device) = device_of(path) else {
        return std::path::PathBuf::from("/");
    };
    let mut at = path.to_path_buf();
    while let Some(parent) = at.parent() {
        if device_of(parent) != Some(device) {
            break;
        }
        at = parent.to_path_buf();
    }
    at
}

fn device_of(path: &std::path::Path) -> Option<u64> {
    use libc::os::fs::MetadataExt;
    libc::os::fs::metadata(path).ok().map(|m| m.dev())
}

/// The total and available bytes of the filesystem holding `path`.
fn capacity(path: &std::path::Path) -> Option<(u64, u64)> {
    let text = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: a NUL-terminated path and a `statvfs` for the call to fill in.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(text.as_ptr(), &mut stat) == 0).then_some(stat)?
    };
    let unit = match stat.f_frsize {
        0 => stat.f_bsize,
        frsize => frsize,
    } as u64;
    // `f_bavail` rather than `f_bfree`: the blocks *this user* may fill, which is
    // what a program checking whether a save will fit needs.
    Some((stat.f_blocks as u64 * unit, stat.f_bavail as u64 * unit))
}

/// The value of one property of `path`, or `None` for a key this host cannot
/// answer - which is not the same as a false answer. See the module note.
///
/// The returned object is owned by the caller.
pub fn property(guest: &str, key: &str) -> Option<CFTypeRef> {
    let host = prefix::ns::host_path(guest);
    let path = host.as_path();
    let number = |value: u64| {
        crate::collections::new_number(crate::collections::Number::Integer(value as i64))
    };
    // `symlink_metadata`, because every question here is about the name the URL
    // holds rather than about what a symlink points at.
    let metadata = || libc::os::fs::symlink_metadata(path).ok();
    Some(match key {
        NAME | LOCALIZED_NAME => {
            // No localised display name: a `.localized` folder's strings are
            // Finder data this tree does not read, so the name is the name.
            let name = path.file_name()?.to_str()?;
            crate::string::from_bytes(name.as_bytes(), false)
        }
        IS_HIDDEN => crate::collections::boolean(is_hidden(path)),
        TYPE_IDENTIFIER => {
            let identifier = type_identifier(guest, path, &metadata()?);
            crate::string::from_bytes(identifier.as_bytes(), false)
        }
        IS_PACKAGE => crate::collections::boolean(is_package(path)),
        // A Finder alias is a file whose *contents* are a bookmark, and nothing
        // on this host writes one - so this is false rather than absent: the
        // answer is known, and it is no.
        IS_ALIAS_FILE => crate::collections::boolean(false),
        IS_SYSTEM_IMMUTABLE => {
            let name = std::ffi::CString::new(guest).ok()?;
            let mut stat = darwin::stat::Stat::default();
            // SAFETY: the guest name is terminated and stat is writable.
            if unsafe { darwin::stat::lstat(name.as_ptr(), &mut stat) } != 0 {
                return None;
            }
            crate::collections::boolean(u64::from(stat.flags) & darwin::modes::SF_IMMUTABLE != 0)
        }
        IS_DIRECTORY => crate::collections::boolean(metadata()?.is_dir()),
        IS_REGULAR_FILE => crate::collections::boolean(metadata()?.is_file()),
        IS_SYMBOLIC_LINK => crate::collections::boolean(metadata()?.is_symlink()),
        FILE_SIZE => number(metadata()?.len()),
        TOTAL_FILE_ALLOCATED_SIZE => {
            use libc::os::fs::MetadataExt;
            let metadata = metadata()?;
            if metadata.is_dir() {
                return None;
            }
            number(metadata.blocks() * STAT_BLOCK_SIZE)
        }
        // Equal for two URLs naming one file, and only then: the device and
        // inode, as Apple's own identifier is built from.
        FILE_RESOURCE_IDENTIFIER => {
            use libc::os::fs::MetadataExt;
            let metadata = metadata()?;
            let mut bytes = metadata.dev().to_le_bytes().to_vec();
            bytes.extend_from_slice(&metadata.ino().to_le_bytes());
            crate::collections::new_data(bytes)
        }
        VOLUME_URL => crate::url::new_file_url(&volume_of(path).to_string_lossy(), true),
        VOLUME_TOTAL_CAPACITY => number(capacity(path)?.0),
        VOLUME_AVAILABLE_CAPACITY => number(capacity(path)?.1),
        // What a Mac adds to the available capacity is purgeable storage it
        // would evict for the user, which no host keeps.
        VOLUME_AVAILABLE_CAPACITY_FOR_IMPORTANT_USAGE => number(capacity(path)?.1),
        // The volume's device number, which is exactly what the key is for:
        // telling whether two URLs are on the same volume.
        VOLUME_IDENTIFIER => number(device_of(path)?),
        PATH => crate::string::from_bytes(guest.as_bytes(), false),
        IS_VOLUME => crate::collections::boolean(is_volume_root(guest)),
        VOLUME_NAME => {
            let name = match guest_volume(guest) {
                "/" => ROOT_VOLUME_NAME,
                volume => volume.rsplit('/').next().unwrap_or(ROOT_VOLUME_NAME),
            };
            crate::string::from_bytes(name.as_bytes(), false)
        }
        FILE_RESOURCE_TYPE => {
            use libc::os::fs::FileTypeExt;
            let kind = metadata()?.file_type();
            let name = if kind.is_dir() {
                TYPE_DIRECTORY
            } else if kind.is_file() {
                TYPE_REGULAR
            } else if kind.is_symlink() {
                TYPE_SYMBOLIC_LINK
            } else if kind.is_fifo() {
                TYPE_NAMED_PIPE
            } else if kind.is_char_device() {
                TYPE_CHARACTER_SPECIAL
            } else if kind.is_block_device() {
                TYPE_BLOCK_SPECIAL
            } else if kind.is_socket() {
                TYPE_SOCKET
            } else {
                TYPE_UNKNOWN
            };
            crate::base::interned_name(name) as CFTypeRef
        }
        // The Finder flag that hides an extension has nowhere to live here.
        HAS_HIDDEN_EXTENSION => crate::collections::boolean(false),
        IS_APPLICATION => crate::collections::boolean(
            is_package(path)
                && path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("app")),
        ),
        PARENT_DIRECTORY_URL => {
            let trimmed = guest.trim_end_matches('/');
            let parent = match trimmed.rfind('/') {
                None => return None,
                Some(0) => "/",
                Some(at) => &trimmed[..at],
            };
            if trimmed.is_empty() {
                return None;
            }
            crate::url::new_file_url(parent, true)
        }
        // Finder tags are an extended attribute nothing on this host writes.
        TAG_NAMES => crate::collections::new_array(
            &[],
            crate::callbacks::Policy::from_type_callbacks(),
            false,
        ),
        VOLUME_IS_INTERNAL | VOLUME_IS_LOCAL => crate::collections::boolean(true),
        VOLUME_IS_REMOVABLE => crate::collections::boolean(false),
        // Every guest path falls back to a case-folded lookup (`prefix::ns::fold`),
        // so a volume reads as case-insensitive, as a Mac's default one is.
        VOLUME_SUPPORTS_CASE_SENSITIVE_NAMES => crate::collections::boolean(false),
        _ => return None,
    })
}

/// The path a URL names, for a caller that has the URL.
///
/// # Safety
///
/// `url` must be null or an object this runtime allocated.
unsafe fn path_of(url: CFTypeRef) -> Option<String> {
    // The guest's spelling: [`property`] puts filesystem questions to the
    // host's, and answers the path and volume ones with this.
    unsafe { crate::url::as_url(url) }?.file_path()
}

/// The text of a `CFStringRef`.
///
/// # Safety
///
/// As [`path_of`].
unsafe fn text_of(value: CFTypeRef) -> Option<String> {
    let bytes = unsafe { crate::string::as_string(value) }?.utf8();
    String::from_utf8(bytes).ok()
}

/// `Boolean CFURLCopyResourcePropertyForKey(CFURLRef, CFStringRef key, void
/// *propertyValueTypeRefPtr, CFErrorRef *error)`
///
/// True with the value written through `out` when the property is known, false
/// with `*out` left nil when it is not. `error` is left alone: a property this
/// host cannot answer is not a failure to report, and a caller that passed a
/// pointer for one is entitled to find no error in it.
///
/// # Safety
///
/// `url` and `key` are null or objects this runtime allocated; `out` is null or
/// writable for one pointer, and `error` is null or writable for one pointer.
pub unsafe extern "C" fn CFURLCopyResourcePropertyForKey(
    url: CFTypeRef,
    key: CFTypeRef,
    out: *mut CFTypeRef,
    _error: *mut CFTypeRef,
) -> Boolean {
    if !out.is_null() {
        // Cleared first, so a caller that reads it after a false return finds
        // nil rather than whatever was on its stack.
        // SAFETY: the caller states it is writable.
        unsafe { *out = std::ptr::null() };
    }
    let (Some(path), Some(key)) = (unsafe { path_of(url) }, unsafe { text_of(key) }) else {
        return 0;
    };
    let Some(value) = property(&path, &key) else {
        return 0;
    };
    match out.is_null() {
        // A caller asking only whether the property exists: the value it would
        // have been given has to be released rather than leaked.
        // SAFETY: an object this function owns the only reference to.
        true => unsafe { crate::api::CFRelease(value) },
        // SAFETY: the caller states it is writable, and takes the reference.
        false => unsafe { *out = value },
    }
    1
}

/// `Boolean CFURLSetResourcePropertyForKey(CFURLRef, CFStringRef key,
/// CFTypeRef propertyValue, CFErrorRef *error)`
///
/// Exclusion from backup is granted as asked: there is no backup on this host
/// to take part in. Any other property is refused, and named once on stderr,
/// rather than reported as set.
///
/// # Safety
///
/// `url` and `key` are null or objects this runtime allocated; `error` is null
/// or writable for one pointer.
pub unsafe extern "C" fn CFURLSetResourcePropertyForKey(
    url: CFTypeRef,
    key: CFTypeRef,
    _value: CFTypeRef,
    error: *mut CFTypeRef,
) -> Boolean {
    if !error.is_null() {
        // SAFETY: the caller states it is writable.
        unsafe { *error = std::ptr::null() };
    }
    let (Some(_), Some(key)) = (unsafe { path_of(url) }, unsafe { text_of(key) }) else {
        return 0;
    };
    if key == IS_EXCLUDED_FROM_BACKUP {
        return 1;
    }
    static REFUSED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    if !refused.contains(&key) {
        eprintln!("rosemary: corefoundation: CFURLSetResourcePropertyForKey refused {key}");
        refused.push(key);
    }
    0
}

/// `CFDictionaryRef CFURLCopyResourcePropertiesForKeys(CFURLRef, CFArrayRef
/// keys, CFErrorRef *error)`
///
/// A key with no answer is left *out* of the dictionary rather than entered as
/// nil, which is Apple's behaviour and the one a caller can act on: a dictionary
/// that holds the key says the filesystem answered.
///
/// # Safety
///
/// As [`CFURLCopyResourcePropertyForKey`], with `keys` a `CFArray` or null.
pub unsafe extern "C" fn CFURLCopyResourcePropertiesForKeys(
    url: CFTypeRef,
    keys: CFTypeRef,
    _error: *mut CFTypeRef,
) -> CFTypeRef {
    let Some(path) = (unsafe { path_of(url) }) else {
        return std::ptr::null();
    };
    // SAFETY: as above - a `CFArray` or null.
    let Some(keys) = (unsafe { crate::collections::array(keys) }) else {
        return std::ptr::null();
    };
    let mut pairs: Vec<(CFTypeRef, CFTypeRef)> = Vec::new();
    for key in keys.values.clone() {
        // SAFETY: a value from the caller's array.
        let Some(name) = (unsafe { text_of(key) }) else {
            continue;
        };
        if let Some(value) = property(&path, &name) {
            pairs.push((key, value));
        }
    }
    let dictionary = crate::collections::new_dictionary(
        &pairs,
        crate::callbacks::Policy::from_key_callbacks(),
        crate::callbacks::Policy::from_type_callbacks(),
        false,
    );
    for (_, value) in pairs {
        // The dictionary retained each value; these are this call's references.
        // SAFETY: a live object `property` handed over.
        unsafe { crate::api::CFRelease(value) };
    }
    dictionary
}

/// `CFURLRef CFURLCreateFromFileSystemRepresentation(CFAllocatorRef, const UInt8
/// *buffer, CFIndex length, Boolean isDirectory)`
///
/// # Safety
///
/// `buffer` points to at least `length` readable bytes.
pub unsafe extern "C" fn CFURLCreateFromFileSystemRepresentation(
    _allocator: CFTypeRef,
    buffer: *const u8,
    length: CFIndex,
    is_directory: Boolean,
) -> CFTypeRef {
    if buffer.is_null() || length < 0 {
        return std::ptr::null();
    }
    // SAFETY: the caller states the bytes are readable.
    let bytes = unsafe { std::slice::from_raw_parts(buffer, length as usize) };
    // A path is bytes, not text: anything not UTF-8 is kept as it is rather than
    // being refused, because it is a name that exists on disk.
    let path = String::from_utf8_lossy(bytes);
    crate::url::new_file_url(&path, is_directory != 0)
}

/// `CFURLRef CFURLCreateFromFileSystemRepresentationRelativeToBase(CFAllocatorRef,
/// const UInt8 *, CFIndex, Boolean isDirectory, CFURLRef baseURL)`
///
/// # Safety
///
/// As [`CFURLCreateFromFileSystemRepresentation`]; `base` is null or a `CFURL`.
pub unsafe extern "C" fn CFURLCreateFromFileSystemRepresentationRelativeToBase(
    allocator: CFTypeRef,
    buffer: *const u8,
    length: CFIndex,
    is_directory: Boolean,
    base: CFTypeRef,
) -> CFTypeRef {
    if buffer.is_null() || length < 0 {
        return std::ptr::null();
    }
    // SAFETY: the caller states the bytes are readable.
    let bytes = unsafe { std::slice::from_raw_parts(buffer, length as usize) };
    let path = String::from_utf8_lossy(bytes);
    let base_path = (!path.starts_with('/'))
        .then(|| unsafe { crate::url::as_url(base) }.and_then(|b| b.file_path()))
        .flatten();
    match base_path {
        Some(base_path) => {
            let joined = format!("{}/{path}", base_path.trim_end_matches('/'));
            crate::url::new_file_url(&joined, is_directory != 0)
        }
        // SAFETY: the caller's buffer, as above.
        None => unsafe {
            CFURLCreateFromFileSystemRepresentation(allocator, buffer, length, is_directory)
        },
    }
}

/// `Boolean CFURLCreateDataAndPropertiesFromResource(CFAllocatorRef, CFURLRef,
/// CFDataRef *resourceData, CFDictionaryRef *properties, CFArrayRef
/// desiredProperties, SInt32 *errorCode)`
///
/// The deprecated way to read a file. Only the data is answered; a caller
/// asking for properties gets NULL, which the documentation permits for a
/// property the scheme does not support.
///
/// # Safety
///
/// `url` is null or a `CFURL`; each out-pointer is null or writable.
pub unsafe extern "C" fn CFURLCreateDataAndPropertiesFromResource(
    _allocator: CFTypeRef,
    url: CFTypeRef,
    data: *mut CFTypeRef,
    properties: *mut CFTypeRef,
    _desired: CFTypeRef,
    error: *mut i32,
) -> Boolean {
    /// `kCFURLUnknownError` and `kCFURLResourceNotFoundError`.
    const UNKNOWN: i32 = -10;
    const NOT_FOUND: i32 = -12;
    let set_error = |code: i32| {
        if !error.is_null() {
            // SAFETY: writable, per the caller.
            unsafe { error.write(code) };
        }
    };
    if !properties.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { properties.write(std::ptr::null()) };
    }
    if !data.is_null() {
        // SAFETY: as above.
        unsafe { data.write(std::ptr::null()) };
    }
    let Some(path) = (unsafe { crate::url::as_url(url) }).and_then(|u| u.file_path()) else {
        set_error(UNKNOWN);
        return 0;
    };
    if data.is_null() {
        let exists = libc::os::fs::metadata(prefix::ns::host_path(&path)).is_ok();
        set_error(if exists { 0 } else { NOT_FOUND });
        return Boolean::from(exists);
    }
    let Ok(bytes) = std::fs::read(prefix::ns::host_path(&path)) else {
        set_error(NOT_FOUND);
        return 0;
    };
    // SAFETY: a buffer described by its own length.
    let object = unsafe {
        crate::api::CFDataCreate(std::ptr::null(), bytes.as_ptr(), bytes.len() as CFIndex)
    };
    // SAFETY: writable, per the caller.
    unsafe { data.write(object) };
    set_error(0);
    1
}

/// `Boolean CFURLWriteDataAndPropertiesToResource(CFURLRef, CFDataRef,
/// CFDictionaryRef properties, SInt32 *errorCode)`
///
/// FIXME (ACCURACY): the properties - a file's mode, owner and modification
/// time - are not applied, and a write that asks for any reports an error.
///
/// # Safety
///
/// `url`, `data` and `properties` are null or objects of their types; `error`
/// is null or writable.
pub unsafe extern "C" fn CFURLWriteDataAndPropertiesToResource(
    url: CFTypeRef,
    data: CFTypeRef,
    properties: CFTypeRef,
    error: *mut i32,
) -> Boolean {
    /// `kCFURLUnknownError`, `kCFURLUnknownSchemeError` and
    /// `kCFURLUnknownPropertyKeyError`.
    const UNKNOWN: i32 = -10;
    const UNKNOWN_SCHEME: i32 = -11;
    const UNKNOWN_PROPERTY_KEY: i32 = -17;
    // SAFETY: null or objects of their types, per the caller.
    let (path, bytes, properties) = unsafe {
        (
            crate::url::as_url(url).and_then(|u| u.file_path()),
            crate::collections::data(data),
            crate::collections::dictionary(properties),
        )
    };
    let code = match (path, bytes) {
        (None, _) => UNKNOWN_SCHEME,
        (Some(path), Some(bytes))
            if std::fs::write(prefix::ns::host_path(&path), &*bytes).is_err() =>
        {
            UNKNOWN
        }
        _ if properties.is_some_and(|wanted| !wanted.is_empty()) => UNKNOWN_PROPERTY_KEY,
        _ => 0,
    };
    if !error.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { error.write(code) };
    }
    Boolean::from(code == 0)
}

/// `CFURLRef CFURLCreateWithBytes(CFAllocatorRef, const UInt8 *, CFIndex,
/// CFStringEncoding, CFURLRef baseURL)`
///
/// The encoding is ignored for the reason every other text-from-bytes call here
/// ignores it: a URL is ASCII with everything else percent-escaped, so the bytes
/// are already the URL whatever encoding they were declared as.
///
/// # Safety
///
/// As [`CFURLCreateFromFileSystemRepresentation`]; `base` is null or a `CFURL`.
pub unsafe extern "C" fn CFURLCreateWithBytes(
    _allocator: CFTypeRef,
    buffer: *const u8,
    length: CFIndex,
    _encoding: u32,
    base: CFTypeRef,
) -> CFTypeRef {
    if buffer.is_null() || length < 0 {
        return std::ptr::null();
    }
    // SAFETY: the caller states the bytes are readable.
    let bytes = unsafe { std::slice::from_raw_parts(buffer, length as usize) };
    let text = String::from_utf8_lossy(bytes).into_owned();
    // SAFETY: a `CFURL` or null.
    let base = unsafe { crate::url::as_url(base) };
    match base {
        // Relative to a base only when it is relative: a URL with its own scheme
        // is absolute and the base says nothing about it.
        Some(base) if !text.contains("://") && !text.starts_with('/') => {
            let mut joined = base.text.clone();
            if !joined.ends_with('/') {
                joined.push('/');
            }
            joined.push_str(&text);
            crate::url::new(&joined)
        }
        _ => crate::url::new(&text),
    }
}

#[repr(C)]
struct EnumeratorBody {
    isa: *const Class,
    contents: *mut Enumerator,
}

/// `CFURLEnumeratorOptions`.
mod options {
    pub const DESCEND_RECURSIVELY: u64 = 1 << 0;
    pub const SKIP_INVISIBLES: u64 = 1 << 1;
    pub const SKIP_PACKAGE_CONTENTS: u64 = 1 << 3;
    pub const INCLUDE_DIRECTORIES_PRE_ORDER: u64 = 1 << 4;
    /// One of the options outside `SUPPORTED` (with file reference URLs,
    /// `1 << 2`, and post-order directories, `1 << 5`).
    #[cfg(test)]
    pub const GENERATE_RELATIVE_PATH_URLS: u64 = 1 << 6;
    /// Pre-order is how a recursive walk reports directories anyway.
    pub const SUPPORTED: u64 = DESCEND_RECURSIVELY
        | SKIP_INVISIBLES
        | SKIP_PACKAGE_CONTENTS
        | INCLUDE_DIRECTORIES_PRE_ORDER;
}

/// `CFURLEnumeratorResult`.
const SUCCESS: CFIndex = 1;
const END: CFIndex = 2;
const ERROR: CFIndex = 3;

/// One guest path still to be reported.
struct Pending {
    guest: String,
    is_dir: bool,
}

struct Enumerator {
    /// What is left, last first, so `pop` yields in order.
    pending: Vec<Pending>,
    options: u64,
    /// The URL last handed out: the caller borrows it until the next call.
    current: CFTypeRef,
}

impl Enumerator {
    fn new(pending: Vec<Pending>, options: u64) -> Self {
        let mut pending = pending;
        pending.reverse();
        Enumerator {
            pending,
            options,
            current: std::ptr::null(),
        }
    }

    /// Queue `dir`'s entries ahead of everything else, or `Err` if it cannot
    /// be read.
    fn push_children(&mut self, dir: &str) -> std::io::Result<()> {
        let host = prefix::ns::host_path(dir);
        let mut children = Vec::new();
        for entry in std::fs::read_dir(&host)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if self.options & options::SKIP_INVISIBLES != 0 && is_hidden(&path) {
                continue;
            }
            let is_dir = libc::os::fs::metadata(&path).is_ok_and(|m| m.is_dir());
            let guest = match dir {
                "/" => format!("/{name}"),
                _ => format!("{}/{name}", dir.trim_end_matches('/')),
            };
            children.push(Pending { guest, is_dir });
        }
        self.pending.extend(children.into_iter().rev());
        Ok(())
    }

    fn next(&mut self) -> CFIndex {
        if !self.current.is_null() {
            // SAFETY: the enumerator owns the URL it last handed out.
            unsafe { crate::api::CFRelease(self.current) };
            self.current = std::ptr::null();
        }
        let Some(next) = self.pending.pop() else {
            return END;
        };
        let descend = next.is_dir
            && self.options & options::DESCEND_RECURSIVELY != 0
            && !(self.options & options::SKIP_PACKAGE_CONTENTS != 0
                && is_package(&prefix::ns::host_path(&next.guest)));
        if descend && self.push_children(&next.guest).is_err() {
            return ERROR;
        }
        self.current = crate::url::new_file_url(&next.guest, next.is_dir);
        SUCCESS
    }
}

impl Drop for Enumerator {
    fn drop(&mut self) {
        if !self.current.is_null() {
            // SAFETY: the enumerator owns the URL it last handed out.
            unsafe { crate::api::CFRelease(self.current) };
        }
    }
}

fn enumerator_class() -> &'static Class {
    static CLASS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let pointer = *CLASS.get_or_init(|| {
        let class = crate::base::register(
            c"__NSCFURLEnumerator",
            None,
            size_of::<EnumeratorBody>(),
            true,
        );
        unsafe extern "C" fn dealloc(receiver: Id, _sel: objc::sel::Sel) {
            // SAFETY: this class stores a boxed `Enumerator` in its second word.
            unsafe {
                let body = receiver as *mut EnumeratorBody;
                if !(*body).contents.is_null() {
                    drop(Box::from_raw((*body).contents));
                    (*body).contents = std::ptr::null_mut();
                }
                objc::arc::finalize(receiver);
            }
        }
        class.replace_method(
            objc::sel::get("dealloc"),
            dealloc as *const c_void,
            c"v16@0:8",
        );
        objc::class::ptr(class) as usize
    });
    // SAFETY: the cell contains a registered, process-lifetime class.
    unsafe { objc::class::from_ptr(pointer as *const Class).expect("a class") }
}

fn new_enumerator(enumerator: Enumerator) -> CFTypeRef {
    // SAFETY: the body begins with `isa` and matches the registered size.
    let body: *mut EnumeratorBody = unsafe { crate::base::allocate(enumerator_class()) };
    if body.is_null() {
        return std::ptr::null();
    }
    // SAFETY: `body` is a live instance with a writable contents word.
    unsafe { (*body).contents = Box::into_raw(Box::new(enumerator)) };
    body as CFTypeRef
}

/// Enumerate the host's mounted volumes. The root filesystem is the portable
/// volume every supported host has and is enough for Qt's storage accounting.
pub unsafe extern "C" fn CFURLEnumeratorCreateForMountedVolumes(
    _allocator: CFTypeRef,
    _options: u64,
    _property_keys: CFTypeRef,
) -> CFTypeRef {
    new_enumerator(Enumerator::new(
        vec![Pending {
            guest: "/".to_string(),
            is_dir: true,
        }],
        0,
    ))
}

/// `CFURLEnumeratorRef CFURLEnumeratorCreateForDirectoryURL(CFAllocatorRef,
/// CFURLRef directoryURL, CFURLEnumeratorOptions, CFArrayRef propertyKeys)`
///
/// The directory's entries in the file system's order, descending into
/// subdirectories after reporting them when asked to. Property keys are only a
/// prefetching hint, so they change nothing a caller can see. File reference
/// URLs, post-order directories and relative URLs are not supported, and an
/// enumerator asked for them is refused (null) with a diagnostic rather than
/// made to behave differently.
///
/// # Safety
///
/// `url` is null or an object this runtime allocated.
pub unsafe extern "C" fn CFURLEnumeratorCreateForDirectoryURL(
    _allocator: CFTypeRef,
    url: CFTypeRef,
    options: u64,
    _property_keys: CFTypeRef,
) -> CFTypeRef {
    if options & !options::SUPPORTED != 0 {
        eprintln!(
            "rosemary: CFURLEnumeratorCreateForDirectoryURL: unsupported options {:#x}",
            options & !options::SUPPORTED
        );
        return std::ptr::null();
    }
    // SAFETY: the caller's.
    let Some(dir) = (unsafe { crate::url::as_url(url) }).and_then(|u| u.file_path()) else {
        return std::ptr::null();
    };
    let mut enumerator = Enumerator::new(Vec::new(), options);
    if enumerator.push_children(&dir).is_err() {
        // An unreadable directory is the first call's error, as on macOS.
        enumerator.pending.clear();
        enumerator.options = u64::MAX;
    }
    new_enumerator(enumerator)
}

/// `CFURLEnumeratorResult CFURLEnumeratorGetNextURL(CFURLEnumeratorRef,
/// CFURLRef *url, CFErrorRef *error)`: the URL is borrowed until the next call.
pub unsafe extern "C" fn CFURLEnumeratorGetNextURL(
    enumerator: CFTypeRef,
    url: *mut CFTypeRef,
    error: *mut CFTypeRef,
) -> CFIndex {
    if !url.is_null() {
        // SAFETY: the caller supplied the result word.
        unsafe { url.write(std::ptr::null()) };
    }
    if !error.is_null() {
        // SAFETY: the caller supplied the result word.
        unsafe { error.write(std::ptr::null()) };
    }
    // SAFETY: the caller's handle must be null or a runtime object.
    if !unsafe { crate::base::is_kind_of(enumerator, enumerator_class()) } {
        return END;
    }
    let body = enumerator as *mut EnumeratorBody;
    // SAFETY: an instance of this class has the body above.
    let Some(state) = (unsafe { (*body).contents.as_mut() }) else {
        return END;
    };
    if state.options == u64::MAX {
        state.options = 0;
        return ERROR;
    }
    let result = state.next();
    if result == SUCCESS && !url.is_null() {
        // SAFETY: the caller supplied the result word.
        unsafe { url.write(state.current) };
    }
    result
}

/// `void CFURLEnumeratorSkipDescendents(CFURLEnumeratorRef)`: drop what is
/// queued from inside the directory just returned.
pub unsafe extern "C" fn CFURLEnumeratorSkipDescendents(enumerator: CFTypeRef) {
    // SAFETY: the caller's handle must be null or a runtime object.
    if !unsafe { crate::base::is_kind_of(enumerator, enumerator_class()) } {
        return;
    }
    // SAFETY: an instance of this class has the body above.
    let Some(state) = (unsafe { (*(enumerator as *mut EnumeratorBody)).contents.as_mut() }) else {
        return;
    };
    // SAFETY: the current URL, if any, is this enumerator's.
    let Some(dir) = (unsafe { crate::url::as_url(state.current) }).and_then(|u| u.file_path())
    else {
        return;
    };
    let inside = format!("{}/", dir.trim_end_matches('/'));
    while state
        .pending
        .last()
        .is_some_and(|p| p.guest.starts_with(&inside))
    {
        state.pending.pop();
    }
}

exports::exports! {
    functions {
        "CFURLCopyResourcePropertyForKey" => CFURLCopyResourcePropertyForKey,
        "CFURLSetResourcePropertyForKey" => CFURLSetResourcePropertyForKey,
        "CFURLCopyResourcePropertiesForKeys" => CFURLCopyResourcePropertiesForKeys,
        "CFURLCreateFromFileSystemRepresentation" => CFURLCreateFromFileSystemRepresentation,
        "CFURLCreateFromFileSystemRepresentationRelativeToBase" => CFURLCreateFromFileSystemRepresentationRelativeToBase,
        "CFURLCreateDataAndPropertiesFromResource" => CFURLCreateDataAndPropertiesFromResource,
        "CFURLWriteDataAndPropertiesToResource" => CFURLWriteDataAndPropertiesToResource,
        "CFURLCreateWithBytes" => CFURLCreateWithBytes,
        "CFURLEnumeratorCreateForMountedVolumes" => CFURLEnumeratorCreateForMountedVolumes,
        "CFURLEnumeratorCreateForDirectoryURL" => CFURLEnumeratorCreateForDirectoryURL,
        "CFURLEnumeratorGetNextURL" => CFURLEnumeratorGetNextURL,
        "CFURLEnumeratorSkipDescendents" => CFURLEnumeratorSkipDescendents,
    }
}

/// The data symbols this module publishes, for [`crate::data_symbols`].
pub fn data_symbols() -> Vec<(String, u64)> {
    crate::bootstrap();
    KEYS.iter()
        .map(|(symbol, text)| {
            (
                (*symbol).to_string(),
                crate::base::global_cell(
                    symbol,
                    crate::base::interned_name(text) as CFTypeRef as usize as u64,
                ),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both spellings of a key have to be the same object, or a dictionary built
    /// with the CoreFoundation key cannot be read with the Foundation one.
    #[test]
    fn the_two_spellings_of_a_key_are_one_string() {
        crate::bootstrap();
        let symbols = data_symbols();
        let at = |name: &str| {
            let (_, cell) = symbols.iter().find(|(s, _)| s == name).expect(name);
            // SAFETY: a cell this crate leaked, holding one pointer.
            unsafe { *(*cell as *const u64) }
        };
        assert_eq!(
            at("_kCFURLIsSystemImmutableKey"),
            at("_NSURLIsSystemImmutableKey")
        );
        assert_eq!(at("_kCFURLIsHiddenKey"), at("_NSURLIsHiddenKey"));
        assert_ne!(at("_kCFURLIsHiddenKey"), at("_kCFURLIsPackageKey"));
    }

    #[test]
    fn system_immutability_distinguishes_an_ordinary_file_from_a_missing_one() {
        crate::bootstrap();
        let exe = std::env::current_exe().unwrap();
        let path = exe.to_str().unwrap();
        assert_eq!(
            property(path, IS_SYSTEM_IMMUTABLE),
            Some(crate::collections::boolean(false))
        );
        assert!(property(&format!("{path}/missing"), IS_SYSTEM_IMMUTABLE).is_none());
    }

    #[test]
    fn a_dotfile_is_hidden_and_an_app_is_a_package() {
        let dir = libc::os::fs::temp_dir().join("rosemary-urlresource");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Thing.app")).expect("a package to look at");
        std::fs::write(dir.join(".secret"), b"x").expect("a dotfile to look at");
        std::fs::write(dir.join("plain.txt"), b"x").expect("a plain file to look at");

        assert!(is_hidden(&dir.join(".secret")));
        assert!(!is_hidden(&dir.join("plain.txt")));
        assert!(is_package(&dir.join("Thing.app")));
        // A *file* called `.app` is not a package, however it is spelled: the
        // rule is about directories the user sees as one file.
        assert!(!is_package(&dir.join("plain.txt")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The volume of any path under `/` is a directory that exists, and the
    /// capacity of it is not zero - the two answers `QStorageInfo` is made of.
    #[test]
    fn a_path_has_a_volume_with_a_capacity() {
        let volume = volume_of(&libc::os::fs::temp_dir());
        assert!(volume.is_dir(), "{volume:?}");
        let (total, available) = capacity(&volume).expect("a mounted filesystem has a size");
        assert!(total > 0, "a volume with no bytes at all");
        assert!(available <= total);
    }

    #[test]
    #[cfg_attr(windows, ignore = "every file may be run")]
    fn items_have_finders_type_identifiers() {
        crate::bootstrap();
        let dir = libc::os::fs::temp_dir().join(format!("rosemary-types-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Thing.app")).expect("an app");
        std::fs::create_dir_all(dir.join("Plain")).expect("a folder");
        std::fs::write(dir.join("notes.txt"), b"x").expect("a text file");
        std::fs::write(dir.join("blob"), b"x").expect("a file without an extension");
        libc::os::fs::symlink("notes.txt", dir.join("link")).expect("a symlink");
        let type_of = |name: &str| {
            let guest = dir.join(name).to_str().expect("UTF-8").to_string();
            let value = property(&guest, TYPE_IDENTIFIER).expect("a type identifier");
            // SAFETY: a string this module made.
            let text = unsafe { crate::string::as_string(value) }
                .expect("a string")
                .utf8();
            String::from_utf8(text).expect("UTF-8")
        };
        assert_eq!(type_of("Thing.app"), "com.apple.application-bundle");
        assert_eq!(type_of("Plain"), "public.folder");
        assert_eq!(type_of("notes.txt"), "public.plain-text");
        assert_eq!(type_of("blob"), "public.data");
        assert_eq!(type_of("link"), "public.symlink");
        assert_eq!(type_of("/").as_str(), "public.volume");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_volume_reports_case_insensitive_names() {
        crate::bootstrap();
        let value = property("/", VOLUME_SUPPORTS_CASE_SENSITIVE_NAMES);
        assert_eq!(value, Some(crate::collections::boolean(false)));
    }

    fn walk(dir: &std::path::Path, options: u64) -> Vec<String> {
        let dir = prefix::ns::to_guest(dir).expect("a guest spelling");
        let url = crate::url::new_file_url(dir.to_str().expect("UTF-8"), true);
        // SAFETY: a file URL this test made.
        let enumerator = unsafe {
            CFURLEnumeratorCreateForDirectoryURL(std::ptr::null(), url, options, std::ptr::null())
        };
        let mut out = Vec::new();
        let mut next = std::ptr::null();
        // SAFETY: a live enumerator and writable words.
        while unsafe { CFURLEnumeratorGetNextURL(enumerator, &mut next, std::ptr::null_mut()) }
            == SUCCESS
        {
            // SAFETY: a URL the enumerator lends until the next call.
            let path = unsafe { crate::url::as_url(next) }.and_then(|u| u.file_path());
            let path = path.expect("a file URL");
            let relative = path
                .strip_prefix(dir.to_str().expect("UTF-8"))
                .expect("inside");
            out.push(relative.trim_end_matches('/').to_string());
        }
        // SAFETY: both are this test's.
        unsafe {
            crate::api::CFRelease(enumerator);
            crate::api::CFRelease(url);
        }
        out.sort();
        out
    }

    #[test]
    fn a_directory_enumerator_lists_and_descends() {
        crate::bootstrap();
        let dir =
            libc::os::fs::temp_dir().join(format!("rosemary-enumerate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub/deeper")).expect("a tree");
        std::fs::create_dir_all(dir.join("Thing.app/Contents")).expect("a package");
        std::fs::write(dir.join("a"), b"").expect("a file");
        std::fs::write(dir.join(".hidden"), b"").expect("a dotfile");
        std::fs::write(dir.join("sub/b"), b"").expect("a nested file");

        assert_eq!(walk(&dir, 0), ["/.hidden", "/Thing.app", "/a", "/sub"]);
        assert_eq!(
            walk(
                &dir,
                options::DESCEND_RECURSIVELY | options::SKIP_INVISIBLES
            ),
            [
                "/Thing.app",
                "/Thing.app/Contents",
                "/a",
                "/sub",
                "/sub/b",
                "/sub/deeper"
            ]
        );
        assert_eq!(
            walk(
                &dir,
                options::DESCEND_RECURSIVELY | options::SKIP_PACKAGE_CONTENTS
            ),
            [
                "/.hidden",
                "/Thing.app",
                "/a",
                "/sub",
                "/sub/b",
                "/sub/deeper"
            ]
        );
        let url = crate::url::new_file_url(dir.to_str().expect("UTF-8"), true);
        // SAFETY: a file URL this test made; an unsupported option is refused.
        let refused = unsafe {
            CFURLEnumeratorCreateForDirectoryURL(
                std::ptr::null(),
                url,
                options::GENERATE_RELATIVE_PATH_URLS,
                std::ptr::null(),
            )
        };
        assert!(refused.is_null());
        // SAFETY: this test's.
        unsafe { crate::api::CFRelease(url) };
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mounted_volume_enumerator_yields_root_then_ends() {
        // SAFETY: null means the default allocator and no property keys.
        let enumerator = unsafe {
            CFURLEnumeratorCreateForMountedVolumes(std::ptr::null(), 0, std::ptr::null())
        };
        let mut url = std::ptr::null();
        let mut error = std::ptr::null();
        // SAFETY: both output words are writable and the enumerator is live.
        assert_eq!(
            unsafe { CFURLEnumeratorGetNextURL(enumerator, &mut url, &mut error) },
            1
        );
        // SAFETY: the returned URL is borrowed from the live enumerator.
        assert_eq!(
            unsafe { crate::url::as_url(url) }.and_then(|u| u.file_path()),
            Some("/".to_string())
        );
        assert!(error.is_null());
        assert_eq!(
            unsafe { CFURLEnumeratorGetNextURL(enumerator, &mut url, &mut error) },
            2
        );
        assert!(url.is_null());
        // SAFETY: balances the create rule.
        unsafe { crate::api::CFRelease(enumerator) };
    }
}
