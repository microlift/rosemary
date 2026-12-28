//! The Services menu's private classes, which programs that filter the menu
//! look up by name and patch.
//!
//! No other program offers a prefix's guests a service, so there is never an
//! entry to put in a menu.

use objc::object::Id;
use objc::sel::Sel;

use crate::define::methods;

/// `-[_NSServiceEntry bundleIdentifier]`, of the entries never made.
unsafe extern "C" fn bundle_identifier(_receiver: Id, _sel: Sel) -> Id {
    std::ptr::null_mut()
}

/// `-populateMenu:withServiceEntries:forDisplay:`
unsafe extern "C" fn populate_menu(
    _receiver: Id,
    _sel: Sel,
    _menu: Id,
    _entries: Id,
    _for_display: u8,
) {
}

pub(crate) fn install() {
    let entry = corefoundation::base::register(c"_NSServiceEntry", None, size_of::<usize>(), false);
    methods!(entry, {
        "bundleIdentifier" => bundle_identifier, c"@16@0:8";
    });
    let updater =
        corefoundation::base::register(c"_NSServicesMenuUpdater", None, size_of::<usize>(), false);
    methods!(updater, {
        "populateMenu:withServiceEntries:forDisplay:" => populate_menu, c"v36@0:8@16@24c32";
    });
}

/// `BOOL NSPerformService(NSString *name, NSPasteboard *)`: no service is
/// registered to be performed.
#[allow(non_snake_case)]
pub extern "C" fn NSPerformService(_name: Id, _pasteboard: Id) -> i8 {
    0
}
