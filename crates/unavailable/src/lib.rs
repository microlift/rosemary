//! Frameworks whose service no supported host offers: Bluetooth, Location
//! Services, the notification centre and the like.
//!
//! A program links them whether or not it ends up using them. What is here is
//! what it touches before finding out: the constants, and the questions that
//! have an answer without the service. The classes are left out, so that a
//! message to one answers nil, as on a macOS too old to have the framework.

mod captions;
pub mod constants;

/// `void IOBluetoothPreferenceSetControllerPowerState(int)`: there is no
/// controller to turn on.
extern "C" fn set_bluetooth_power(_on: i32) {}

/// `BOOL AXPrefersNonBlinkingTextInsertionIndicator(void)`
extern "C" fn prefers_steady_cursor() -> u8 {
    0
}

/// `Boolean SMJobBless(CFStringRef domain, CFStringRef label, AuthorizationRef,
/// CFErrorRef *)`
///
/// Refused: it installs a helper that runs as root, which no guest can have.
///
/// # Safety
///
/// `error` is null or writable.
unsafe extern "C" fn job_bless(
    _domain: corefoundation::base::CFTypeRef,
    _label: corefoundation::base::CFTypeRef,
    _authorization: *const std::ffi::c_void,
    error: *mut corefoundation::base::CFTypeRef,
) -> u8 {
    if !error.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { error.write(std::ptr::null()) };
    }
    0
}

exports::exports! {
    functions {
        "IOBluetoothPreferenceSetControllerPowerState" => set_bluetooth_power,
        "AXPrefersNonBlinkingTextInsertionIndicator" => prefers_steady_cursor,
        "SMJobBless" => job_bless,
    }
    groups {
        captions,
    }
}
