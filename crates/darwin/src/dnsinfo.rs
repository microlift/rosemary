//! configd's DNS configuration calls, for a base without
//! `libsystem_configuration`.
//!
//! No guest runs configd, and the real library answers NULL when nothing is
//! listening, which sends libresolv to `/etc/resolv.conf`.

use std::ffi::{CStr, c_char, c_void};
use std::sync::LazyLock;

/// Whether these stand in: the real library answers wherever there is one.
pub fn needed() -> bool {
    // Not `static_init`: the prefix has to be mounted to be looked in.
    static MISSING: LazyLock<bool> =
        LazyLock::new(|| !prefix::ns::host_path(crate::SYSTEM_CONFIGURATION).exists());
    *MISSING
}

/// The notification configd posts when the configuration changes.
const NOTIFY_KEY: &CStr = c"com.apple.system.SystemConfiguration.dns_configuration";

/// `dns_config_t *dns_configuration_copy(void)`
extern "C" fn dns_configuration_copy() -> *mut c_void {
    std::ptr::null_mut()
}

/// `void dns_configuration_free(dns_config_t *)`: there is never one to free.
extern "C" fn dns_configuration_free(_config: *mut c_void) {}

/// `const char *dns_configuration_notify_key(void)`
extern "C" fn dns_configuration_notify_key() -> *const c_char {
    NOTIFY_KEY.as_ptr()
}

exports::exports! {
    functions in crate::SYSTEM_CONFIGURATION {
        "dns_configuration_copy" => dns_configuration_copy,
        "dns_configuration_free" => dns_configuration_free,
        "dns_configuration_notify_key" => dns_configuration_notify_key,
    }
}
