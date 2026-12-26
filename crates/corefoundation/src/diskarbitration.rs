use std::sync::OnceLock;

use crate::base::CFTypeRef;
use crate::callbacks::Policy;

const DEVICE_MODEL: &str = "DADeviceModel";

fn device_model_key() -> CFTypeRef {
    static KEY: OnceLock<usize> = OnceLock::new();
    *KEY.get_or_init(|| {
        let key = crate::string::from_bytes(DEVICE_MODEL.as_bytes(), false);
        // A process-lifetime data-symbol value must survive guest releases.
        objc::arc::retain(key as objc::object::Id);
        key as usize
    }) as CFTypeRef
}

pub unsafe extern "C" fn session_create(_allocator: CFTypeRef) -> CFTypeRef {
    crate::collections::new_dictionary(
        &[],
        Policy::from_key_callbacks(),
        Policy::from_type_callbacks(),
        false,
    )
}

pub unsafe extern "C" fn disk_create_from_volume_path(
    _allocator: CFTypeRef,
    session: CFTypeRef,
    path: CFTypeRef,
) -> CFTypeRef {
    if session.is_null() || path.is_null() {
        return std::ptr::null();
    }
    // The URL is an adequate handle: no caller observes a DADisk type ID, and
    // retaining it gives the returned handle normal CF ownership semantics.
    unsafe { crate::api::CFRetain(path) }
}

/// `DADiskRef DADiskCreateFromBSDName(CFAllocatorRef, DASessionRef, const char *name)`
///
/// The name itself is the handle, for the reason the volume path is above.
///
/// # Safety
///
/// `name` is null or a NUL-terminated string.
pub unsafe extern "C" fn disk_create_from_bsd_name(
    _allocator: CFTypeRef,
    session: CFTypeRef,
    name: *const std::ffi::c_char,
) -> CFTypeRef {
    if session.is_null() || name.is_null() {
        return std::ptr::null();
    }
    // SAFETY: the caller's NUL-terminated string.
    let name = unsafe { std::ffi::CStr::from_ptr(name) };
    crate::string::from_bytes(name.to_bytes(), false)
}

pub unsafe extern "C" fn disk_copy_description(disk: CFTypeRef) -> CFTypeRef {
    if disk.is_null() {
        return std::ptr::null();
    }
    let value = crate::string::from_bytes(b"Generic", false);
    let dictionary = crate::collections::new_dictionary(
        &[(device_model_key(), value)],
        Policy::from_key_callbacks(),
        Policy::from_type_callbacks(),
        false,
    );
    // The dictionary retained the value.
    unsafe { crate::api::CFRelease(value) };
    dictionary
}

/// `void DASessionScheduleWithRunLoop(DASessionRef, CFRunLoopRef, CFStringRef)`
/// and its opposite: a session here has nothing to deliver.
pub unsafe extern "C" fn session_schedule(_session: CFTypeRef, _loop: CFTypeRef, _mode: CFTypeRef) {
}

/// `void DARegisterDiskAppearedCallback(DASessionRef, CFDictionaryRef match,
/// DADiskAppearedCallback, void *context)`, and the disappearance's.
///
/// FIXME (ACCURACY): never called, as no disk is announced here; macOS calls it
/// at once for each disk already present.
pub unsafe extern "C" fn register_disk_callback(
    _session: CFTypeRef,
    _matching: CFTypeRef,
    _callback: *const std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) {
}

/// `void DARegisterDiskDescriptionChangedCallback(DASessionRef,
/// CFDictionaryRef match, CFArrayRef watch, DADiskDescriptionChangedCallback,
/// void *context)`: no description here ever changes.
pub unsafe extern "C" fn register_disk_description_changed_callback(
    _session: CFTypeRef,
    _matching: CFTypeRef,
    _watch: CFTypeRef,
    _callback: *const std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) {
}

/// `void DAUnregisterCallback(DASessionRef, void *callback, void *context)`
pub unsafe extern "C" fn unregister_callback(
    _session: CFTypeRef,
    _callback: *const std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) {
}

exports::exports! {
    functions {
        "DARegisterDiskAppearedCallback" | "DARegisterDiskDisappearedCallback" =>
            register_disk_callback,
        "DARegisterDiskDescriptionChangedCallback" => register_disk_description_changed_callback,
        "DASessionScheduleWithRunLoop" | "DASessionUnscheduleFromRunLoop" => session_schedule,
        "DAUnregisterCallback" => unregister_callback,
        "DASessionCreate" => session_create,
        "DADiskCreateFromVolumePath" => disk_create_from_volume_path,
        "DADiskCreateFromBSDName" => disk_create_from_bsd_name,
        "DADiskCopyDescription" => disk_copy_description,
    }
}

/// `kDADiskDescriptionMatchVolumeMountable`, `{ DAVolumeMountable = true }`.
fn match_volume_mountable() -> CFTypeRef {
    static MATCH: OnceLock<usize> = OnceLock::new();
    *MATCH.get_or_init(|| {
        let key = crate::string::from_bytes(b"DAVolumeMountable", false);
        crate::collections::new_dictionary(
            &[(key, crate::collections::boolean(true))],
            Policy::from_key_callbacks(),
            Policy::from_type_callbacks(),
            false,
        ) as usize
    }) as CFTypeRef
}

/// `kDADiskDescriptionWatchVolumePath`, `[DAVolumePath]`.
fn watch_volume_path() -> CFTypeRef {
    static WATCH: OnceLock<usize> = OnceLock::new();
    *WATCH.get_or_init(|| {
        let key = crate::string::from_bytes(b"DAVolumePath", false);
        crate::collections::new_array(&[key], Policy::from_type_callbacks(), false) as usize
    }) as CFTypeRef
}

pub fn data_symbols() -> Vec<(String, u64)> {
    let objects = [
        ("_kDADiskDescriptionDeviceModelKey", device_model_key()),
        (
            "_kDADiskDescriptionMatchVolumeMountable",
            match_volume_mountable(),
        ),
        ("_kDADiskDescriptionWatchVolumePath", watch_volume_path()),
    ];
    let mut out: Vec<(String, u64)> = objects
        .iter()
        .map(|(name, object)| {
            let cell = crate::base::global_cell(name, *object as usize as u64);
            (name.to_string(), cell)
        })
        .collect();
    out.extend(crate::base::string_globals(&[
        ("_kDADiskDescriptionDeviceRevisionKey", "DADeviceRevision"),
        ("_kDADiskDescriptionDeviceVendorKey", "DADeviceVendor"),
        ("_kDADiskDescriptionMediaBSDNameKey", "DAMediaBSDName"),
        ("_kDADiskDescriptionMediaRemovableKey", "DAMediaRemovable"),
        ("_kDADiskDescriptionMediaUUIDKey", "DAMediaUUID"),
        ("_kDADiskDescriptionMediaWholeKey", "DAMediaWhole"),
        ("_kDADiskDescriptionMediaSizeKey", "DAMediaSize"),
        ("_kDADiskDescriptionVolumeNameKey", "DAVolumeName"),
        ("_kDADiskDescriptionVolumePathKey", "DAVolumePath"),
        ("_kDADiskDescriptionVolumeUUIDKey", "DAVolumeUUID"),
    ]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_description_has_a_device_model() {
        let path = crate::url::new_file_url("/", true);
        // SAFETY: all three objects are live CoreFoundation values.
        unsafe {
            let session = session_create(std::ptr::null());
            let disk = disk_create_from_volume_path(std::ptr::null(), session, path);
            let description = disk_copy_description(disk);
            assert!(!crate::api::CFDictionaryGetValue(description, device_model_key()).is_null());
            crate::api::CFRelease(description);
            crate::api::CFRelease(disk);
            crate::api::CFRelease(session);
            crate::api::CFRelease(path);
        }
    }
}
