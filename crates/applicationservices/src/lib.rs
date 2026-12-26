mod ax;

/// `CGWindowLevel CGWindowLevelForKey(CGWindowLevelKey)`: the levels of
/// `CGWindowLevel.h`, in the order of their keys, and zero for no key.
#[allow(non_snake_case)]
extern "C" fn CGWindowLevelForKey(key: i32) -> i32 {
    const BASE: i32 = i32::MIN;
    const MINIMUM: i32 = BASE + 5;
    const DESKTOP: i32 = MINIMUM + 20;
    /// Above the highest level a window may take.
    const RESERVED: i32 = 16;
    const MAXIMUM: i32 = i32::MAX - RESERVED;
    const LEVELS: [i32; 21] = [
        BASE,
        MINIMUM,
        DESKTOP,
        -20,  // backstop menu
        0,    // normal
        3,    // floating
        3,    // torn off menu
        20,   // dock
        24,   // main menu
        25,   // status
        8,    // modal panel
        101,  // pop up menu
        500,  // dragging
        1000, // screen saver
        MAXIMUM,
        102,          // overlay
        200,          // help
        19,           // utility
        DESKTOP + 20, // desktop icons
        MAXIMUM - 1,  // cursor
        1500,         // assistive technology
    ];
    usize::try_from(key)
        .ok()
        .and_then(|key| LEVELS.get(key))
        .copied()
        .unwrap_or(0)
}

/// `OSStatus SetApplicationIsDaemon(Boolean)`: the program promises to show no
/// interface, which asks nothing of anyone here.
#[allow(non_snake_case)]
extern "C" fn SetApplicationIsDaemon(_daemon: u8) -> i32 {
    0
}

/// `Boolean UAZoomEnabled(void)`: whether the screen zoom is on, which it
/// never is for a guest.
#[allow(non_snake_case)]
extern "C" fn UAZoomEnabled() -> u8 {
    0
}

/// `OSStatus UAZoomChangeFocus(const CGRect *, const CGRect *, UAZoomChangeFocusType)`:
/// where the zoom should look. With no zoom there is nothing to move.
#[allow(non_snake_case)]
extern "C" fn UAZoomChangeFocus(_rect: *const f64, _highlight: *const f64, _kind: u32) -> i32 {
    0
}

exports::exports! {
    functions {
        "UAZoomEnabled" => UAZoomEnabled,
        "UAZoomChangeFocus" => UAZoomChangeFocus,
        "CGWindowLevelForKey" => CGWindowLevelForKey,
        "SetApplicationIsDaemon" => SetApplicationIsDaemon,
    }
    groups {
        ax,
    }
}
