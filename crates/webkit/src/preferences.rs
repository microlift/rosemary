//! `WebPreferences`, of which WebKitGTK has no counterpart.

use objc::class::Class;
use objc::object::Id;
use objc::sel::Sel;

/// `+[WebPreferences standardPreferences]`.
unsafe extern "C" fn standard_preferences(class: Id, _sel: Sel) -> Id {
    static STANDARD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

    *STANDARD.get_or_init(|| {
        // SAFETY: a class-method receiver is a class registered with this runtime.
        let class = unsafe { objc::class::from_ptr(class as *const Class) }
            .expect("standardPreferences receiver is a class");
        let preferences = objc::object::create_instance(class, 0);
        // The standard preferences are process-global. Keep a reference so a
        // caller releasing its non-owned result cannot make the singleton dangle.
        objc::arc::retain(preferences);
        preferences as usize
    }) as Id
}

/// `-[WebPreferences setPlugInsEnabled:]`.
///
/// The legacy `WebView` these preferences configure is not implemented, so
/// there is no plug-in subsystem to configure. Accepting the setting lets
/// applications finish configuring the shared preferences object.
unsafe extern "C" fn set_plugins_enabled(_receiver: Id, _sel: Sel, _enabled: u8) {}

pub fn install() {
    let preferences = corefoundation::base::abstract_class(c"WebPreferences", None);
    crate::class_methods!(preferences, {
        "standardPreferences" => standard_preferences, c"@16@0:8";
    });
    crate::methods!(preferences, {
        "setPlugInsEnabled:" => set_plugins_enabled, c"v20@0:8c16";
    });
}
