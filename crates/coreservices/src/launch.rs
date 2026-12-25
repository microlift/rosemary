//! Launch Services and Metadata calls a sandboxed or background program makes,
//! and the constants of both.
#![allow(non_snake_case)]

use std::ffi::c_void;

use corefoundation::base::CFTypeRef;

/// `void _CSCheckFixDisable()`: turns off checks this library never made.
extern "C" fn _CSCheckFixDisable() {}

/// `OSStatus _LSSetApplicationLaunchServicesServerConnectionStatus(uint64_t
/// flags, bool (^)(CFDictionaryRef))`: whether to connect to `launchservicesd`,
/// which there is no such thing as here.
extern "C" fn set_connection_status(_flags: u64, _allow: *const c_void) -> i32 {
    0
}

/// `MDItemRef MDItemCreate(CFAllocatorRef, CFStringRef path)`: null, as for a
/// file Spotlight has not indexed, and it indexes none here.
extern "C" fn MDItemCreate(_allocator: CFTypeRef, _path: CFTypeRef) -> CFTypeRef {
    std::ptr::null()
}

/// `Boolean MDItemSetAttribute(MDItemRef, CFStringRef, CFTypeRef)`
extern "C" fn MDItemSetAttribute(_item: CFTypeRef, _name: CFTypeRef, _value: CFTypeRef) -> u8 {
    0
}

exports::exports! {
    functions {
        "_CSCheckFixDisable" => _CSCheckFixDisable,
        "_LSSetApplicationLaunchServicesServerConnectionStatus" => set_connection_status,
        "MDItemCreate" => MDItemCreate,
        "MDItemSetAttribute" => MDItemSetAttribute,
    }
}

pub fn data_symbols() -> Vec<(String, u64)> {
    corefoundation::base::string_globals(&[
        (
            "__kLSOpenOptionBackgroundLaunchKey",
            "_kLSOpenOptionBackgroundLaunchKey",
        ),
        ("_kLSQuarantineDataURLKey", "LSQuarantineDataURL"),
        ("_kLSQuarantineOriginURLKey", "LSQuarantineOriginURL"),
        ("_kLSQuarantineTypeKey", "LSQuarantineType"),
        (
            "_kLSQuarantineTypeOtherDownload",
            "LSQuarantineTypeOtherDownload",
        ),
        (
            "_kLSQuarantineTypeWebDownload",
            "LSQuarantineTypeWebDownload",
        ),
        (
            "_kLSSharedFileListLoginItemHidden",
            "com.apple.loginitem.HideOnLaunch",
        ),
        ("_kMDItemWhereFroms", "kMDItemWhereFroms"),
        ("_kUTTypeApplication", "com.apple.application"),
        ("_kUTTypeBundle", "com.apple.bundle"),
    ])
}
