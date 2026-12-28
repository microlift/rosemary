//! The host's AppKit, for what SDL does not expose: rounded corners on a
//! Cocoa window, cut by the window server, its ordering animation, the process's
//! activation policy, and the name LaunchServices lists it under.
//!
//! A window with the runtime's own titlebar is borderless to AppKit, which
//! draws it square. Masking its content view's layer rounds every path that
//! presents into it - the window surface, OpenGL and Metal sublayers - alike,
//! so nothing has to give its pixels alpha or cut them itself.

use std::ffi::{CStr, c_char, c_void};

use crate::{Window, video};

type Id = *mut c_void;
type Sel = *const c_void;

// The host's libobjc, whichever Objective-C runtime the guest has.
#[link(name = "objc")]
unsafe extern "C" {
    #[link_name = "objc_getClass"]
    fn get_class(name: *const c_char) -> Id;
    #[link_name = "sel_registerName"]
    fn register_selector(name: *const c_char) -> Sel;
    #[link_name = "objc_msgSend"]
    fn msg_send();
    #[link_name = "objc_autoreleasePoolPush"]
    fn pool_push() -> *mut c_void;
    #[link_name = "objc_autoreleasePoolPop"]
    fn pool_pop(token: *mut c_void);
}

// `objc_msgSend` cast to each method's own signature.
macro_rules! send {
    ($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty) => {
        unsafe fn $name(receiver: Id, selector: &CStr, $($arg: $ty),*) -> $ret {
            let send: unsafe extern "C" fn(Id, Sel, $($ty),*) -> $ret =
                unsafe { std::mem::transmute(msg_send as unsafe extern "C" fn()) };
            unsafe { send(receiver, register_selector(selector.as_ptr()), $($arg),*) }
        }
    };
}

send!(send_id() -> Id);
send!(send_id_ptr(value: *const c_char) -> Id);
send!(send_f64() -> f64);
send!(send_void() -> ());
send!(send_void_id(value: Id) -> ());
send!(send_void_bool(value: bool) -> ());
send!(send_void_f64(value: f64) -> ());
send!(send_void_isize(value: isize) -> ());
send!(send_bool() -> bool);
send!(send_bool_isize(value: isize) -> bool);

pub(crate) fn is_zoomed(window: Window) -> bool {
    if !video::is_video_thread() {
        return false;
    }
    video::cocoa_window(window).is_some_and(|window| {
        // SAFETY: the host NSWindow on the Cocoa video thread.
        unsafe { send_bool(window, c"isZoomed") }
    })
}

/// Set the host `NSApp`'s activation policy, on the main thread AppKit wants.
pub fn set_activation_policy(policy: isize) {
    unsafe extern "C" fn apply(policy: *mut c_void) {
        // SAFETY: on the main thread; `sharedApplication` exists once SDL's
        // video is up, and the selector is sent with its own signature.
        unsafe {
            let pool = pool_push();
            let app = send_id(get_class(c"NSApplication".as_ptr()), c"sharedApplication");
            // The Dock makes a tile from the bundle when the process becomes
            // regular, dropping an icon set while it was an accessory. The
            // app keeps the image, so it is handed back to the new tile.
            let icon = send_id(app, c"applicationIconImage");
            send_bool_isize(app, c"setActivationPolicy:", policy as isize);
            if policy as isize == video::Presence::Regular as isize && !icon.is_null() {
                send_void_id(app, c"setApplicationIconImage:", icon);
            }
            pool_pop(pool);
        }
    }
    let user = policy as *mut c_void;
    if video::is_video_thread() {
        // SAFETY: this is the main thread.
        unsafe { apply(user) };
    } else if let Some(run) = crate::api().and_then(|api| api.SDL_RunOnMainThread) {
        // SAFETY: `apply` reads `user` as a number, not through it.
        unsafe { run(apply, user, false) };
    }
}

/// `kLSDefaultSessionID`.
const DEFAULT_SESSION: i32 = -2;

/// Tell LaunchServices the process is called `name`, which is what the menu
/// bar, the Dock and Activity Monitor show in place of the executable's name.
///
/// Private LaunchServices calls, looked up rather than linked so that a host
/// which renames them loses the name and nothing else.
pub fn set_display_name(name: &CStr) {
    type CurrentAsn = unsafe extern "C" fn() -> *const c_void;
    type SetItem = unsafe extern "C" fn(i32, *const c_void, Id, Id, *mut Id) -> i32;
    let lookup = |symbol: &CStr| {
        // SAFETY: a NUL-terminated name, looked up in every loaded image.
        let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) };
        (!found.is_null()).then_some(found)
    };
    let (Some(current_asn), Some(set_item), Some(key)) = (
        lookup(c"_LSGetCurrentApplicationASN"),
        lookup(c"_LSSetApplicationInformationItem"),
        lookup(c"_kLSDisplayNameKey"),
    ) else {
        return;
    };
    // SAFETY: the two functions have the signatures above, and the key is a
    // `CFStringRef` variable; the value is an `NSString`, which is a
    // `CFStringRef`, alive for the call.
    unsafe {
        let current_asn: CurrentAsn = std::mem::transmute(current_asn);
        let set_item: SetItem = std::mem::transmute(set_item);
        let asn = current_asn();
        if asn.is_null() {
            return;
        }
        let pool = pool_push();
        let value = send_id_ptr(
            get_class(c"NSString".as_ptr()),
            c"stringWithUTF8String:",
            name.as_ptr(),
        );
        if !value.is_null() {
            set_item(
                DEFAULT_SESSION,
                asn,
                *(key as *const Id),
                value,
                std::ptr::null_mut(),
            );
        }
        pool_pop(pool);
    }
}

/// Give `window`'s `NSWindow` an `NSWindowAnimationBehavior`.
pub(crate) fn set_animation_behavior(window: Window, behavior: isize) {
    if window.is_null() || !video::is_video_thread() {
        return;
    }
    if let Some(ns_window) = video::cocoa_window(window) {
        // SAFETY: a live `NSWindow` SDL owns, on the Cocoa video thread.
        unsafe { send_void_isize(ns_window, c"setAnimationBehavior:", behavior) };
    }
}

/// Round `window`'s corners to `radius` points, or square them for 0.
/// False when it has no `NSWindow` to round.
pub fn round_corners(window: Window, radius: f64) -> bool {
    if window.is_null() || !video::is_video_thread() {
        return false;
    }
    let Some(ns_window) = video::cocoa_window(window) else {
        return false;
    };
    // SAFETY: on the main thread, which SDL's Cocoa video thread is, with a
    // live `NSWindow` SDL owns; each selector is sent with its own signature.
    unsafe {
        let pool = pool_push();
        let rounded = round(ns_window, radius);
        pool_pop(pool);
        rounded
    }
}

unsafe fn round(window: Id, radius: f64) -> bool {
    unsafe {
        let view = send_id(window, c"contentView");
        if view.is_null() {
            return false;
        }
        send_void_bool(view, c"setWantsLayer:", true);
        let layer = send_id(view, c"layer");
        if layer.is_null() {
            return false;
        }
        if send_f64(layer, c"cornerRadius") == radius {
            return true;
        }
        let rounded = radius > 0.0;
        send_void_f64(layer, c"setCornerRadius:", radius);
        send_void_bool(layer, c"setMasksToBounds:", rounded);
        // What the mask cuts away shows the desktop only through a window
        // that is not opaque; a square one stays opaque for the compositor.
        if rounded {
            let clear = send_id(get_class(c"NSColor".as_ptr()), c"clearColor");
            send_void_id(window, c"setBackgroundColor:", clear);
        }
        send_void_bool(window, c"setOpaque:", !rounded);
        // The shadow follows the window's shape as it was when last cast.
        send_void(window, c"invalidateShadow");
        true
    }
}
