//! `SystemVersion.plist`, as CoreFoundation hands it to a program.

use crate::base::CFTypeRef;

/// `CFDictionaryRef _CFCopySystemVersionDictionary(void)`: the release this
/// runtime presents, whatever the host's own is.
extern "C" fn copy_dictionary() -> CFTypeRef {
    crate::plist::parse(prefix::release::system_version_plist().as_bytes())
        .ok()
        .and_then(|value| crate::propertylist::object_from_value(&value))
        .unwrap_or(std::ptr::null())
}

exports::exports! {
    functions {
        "_CFCopySystemVersionDictionary" => copy_dictionary,
    }
}

pub fn data_symbols() -> Vec<(String, u64)> {
    crate::base::string_globals(&[
        ("__kCFSystemVersionBuildVersionKey", "ProductBuildVersion"),
        ("__kCFSystemVersionProductNameKey", "ProductName"),
        (
            "__kCFSystemVersionProductVersionExtraKey",
            "ProductVersionExtra",
        ),
        ("__kCFSystemVersionProductVersionKey", "ProductVersion"),
    ])
}
