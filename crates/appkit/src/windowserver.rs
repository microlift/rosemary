//! What CoreGraphics asks the window server: the windows on screen, captures
//! of them, and the private `CGS` connection calls.
//!
//! Only this process's own windows are known. Capturing the screen needs a
//! permission nothing here can grant, so each capture gives the answer a Mac
//! gives a program the user has refused.
#![allow(non_snake_case)]

use std::ffi::c_void;

use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections::{self, Number};
use foundation::geometry::NSRect;
use objc::object::Id;
use objc::sel;

use crate::geometry;

const SUCCESS: i32 = 0;
/// `kCGErrorFailure`
const FAILURE: i32 = 1000;
/// `kCGErrorIllegalArgument`
const ILLEGAL_ARGUMENT: i32 = 1001;
/// `kCGErrorNotImplemented`
const NOT_IMPLEMENTED: i32 = 1006;

/// `kCGNullWindowID`
const NO_WINDOW: u32 = 0;

/// `CGWindowListOption`.
mod option {
    pub const ON_SCREEN_ONLY: u32 = 1 << 0;
    pub const ABOVE_WINDOW: u32 = 1 << 1;
    pub const BELOW_WINDOW: u32 = 1 << 2;
    pub const INCLUDING_WINDOW: u32 = 1 << 3;
}

/// `kCGWindowSharingReadOnly`
const SHARING_READ_ONLY: i64 = 1;
/// `kCGBackingStoreBuffered`
const STORE_BUFFERED: i64 = 2;

struct Window {
    object: Id,
    number: u32,
    visible: bool,
}

/// This process's windows, front to back.
fn windows() -> Vec<Window> {
    crate::window::all()
        .into_iter()
        .rev()
        .map(|object| {
            // SAFETY: a live window, sent two of `NSWindow`'s getters.
            let (number, visible) = unsafe {
                (
                    objc::msg_send!(object, sel::get("windowNumber"); isize),
                    objc::msg_send!(object, sel::get("isVisible"); u8),
                )
            };
            Window {
                object,
                number: number as u32,
                visible: visible != 0,
            }
        })
        .filter(|window| window.number != NO_WINDOW)
        .collect()
}

fn window_numbered(number: u32) -> Option<Id> {
    let window = windows().into_iter().find(|w| w.number == number)?;
    Some(window.object)
}

/// An owned dictionary from owned values, whose references it takes over.
fn dictionary(pairs: &[(&str, CFTypeRef)]) -> CFTypeRef {
    let entries: Vec<_> = pairs
        .iter()
        .map(|(key, value)| {
            (
                corefoundation::base::interned_name(key) as CFTypeRef,
                *value,
            )
        })
        .collect();
    let dictionary = collections::new_dictionary(
        &entries,
        Policy::from_key_callbacks(),
        Policy::from_type_callbacks(),
        false,
    );
    for (_, value) in pairs {
        // SAFETY: the reference the caller handed over.
        unsafe { corefoundation::api::CFRelease(*value) };
    }
    dictionary
}

fn integer(value: i64) -> CFTypeRef {
    collections::new_number(Number::Integer(value))
}

fn real(value: f64) -> CFTypeRef {
    collections::new_number(Number::Float(value))
}

/// `CFDictionaryRef CGRectCreateDictionaryRepresentation(CGRect)`
pub unsafe extern "C" fn CGRectCreateDictionaryRepresentation(rect: NSRect) -> CFTypeRef {
    dictionary(&[
        ("X", real(rect.origin.x)),
        ("Y", real(rect.origin.y)),
        ("Width", real(rect.size.width)),
        ("Height", real(rect.size.height)),
    ])
}

/// `bool CGRectMakeWithDictionaryRepresentation(CFDictionaryRef, CGRect *)`
pub unsafe extern "C" fn CGRectMakeWithDictionaryRepresentation(
    representation: CFTypeRef,
    rect: *mut NSRect,
) -> bool {
    // SAFETY: null or a dictionary.
    let Some(representation) = (unsafe { collections::dictionary(representation) }) else {
        return false;
    };
    let field = |name: &str| {
        let value = representation.get(corefoundation::base::interned_name(name) as CFTypeRef)?;
        // SAFETY: a live object of the dictionary's.
        unsafe { collections::number(value) }.map(|number| number.as_f64())
    };
    let (Some(x), Some(y), Some(width), Some(height)) =
        (field("X"), field("Y"), field("Width"), field("Height"))
    else {
        return false;
    };
    if !rect.is_null() {
        // SAFETY: the caller's out-parameter.
        unsafe {
            (*rect).origin.x = x;
            (*rect).origin.y = y;
            (*rect).size.width = width;
            (*rect).size.height = height;
        }
    }
    true
}

/// One window's entry in the list.
fn describe(window: &Window) -> CFTypeRef {
    let object = window.object;
    // SAFETY: a live window, sent `NSWindow`'s own getters.
    let (frame, alpha, level, title) = unsafe {
        (
            objc::msg_send!(object, sel::get("frame"); NSRect),
            objc::msg_send!(object, sel::get("alphaValue"); f64),
            objc::msg_send!(object, sel::get("level"); isize),
            objc::msg_send!(object, sel::get("title"); Id),
        )
    };
    // The window server counts down from the top of the main display.
    let mut bounds = frame;
    bounds.origin.y = geometry::primary_height() - frame.origin.y - frame.size.height;
    let owner = foundation::string::from_str(&darwin::progname::current());
    let title = match title.is_null() {
        true => foundation::string::from_str(""),
        false => objc::arc::retain(title),
    };
    // SAFETY: a rectangle by value.
    let bounds = unsafe { CGRectCreateDictionaryRepresentation(bounds) };
    let mut pairs = vec![
        ("kCGWindowNumber", integer(window.number.into())),
        ("kCGWindowStoreType", integer(STORE_BUFFERED)),
        ("kCGWindowLayer", integer(level as i64)),
        ("kCGWindowBounds", bounds),
        ("kCGWindowSharingState", integer(SHARING_READ_ONLY)),
        ("kCGWindowAlpha", real(alpha)),
        ("kCGWindowOwnerPID", integer(std::process::id().into())),
        ("kCGWindowOwnerName", owner as CFTypeRef),
        ("kCGWindowName", title as CFTypeRef),
    ];
    // Darwin leaves the key out of a window that is not.
    if window.visible {
        let yes = collections::boolean(true);
        // SAFETY: the shared boolean, which the dictionary releases.
        pairs.push(("kCGWindowIsOnscreen", unsafe {
            corefoundation::api::CFRetain(yes)
        }));
    }
    dictionary(&pairs)
}

fn descriptions(windows: &[Window]) -> CFTypeRef {
    let entries: Vec<CFTypeRef> = windows.iter().map(describe).collect();
    let array = collections::new_array(&entries, Policy::from_type_callbacks(), false);
    for entry in entries {
        // SAFETY: made above; the array holds its own reference.
        unsafe { corefoundation::api::CFRelease(entry) };
    }
    array
}

/// `CFArrayRef CGWindowListCopyWindowInfo(CGWindowListOption, CGWindowID)`
pub unsafe extern "C" fn CGWindowListCopyWindowInfo(options: u32, relative_to: u32) -> CFTypeRef {
    let mut windows = windows();
    let relative = option::ABOVE_WINDOW | option::BELOW_WINDOW | option::INCLUDING_WINDOW;
    if options & relative != 0 {
        let at = windows.iter().position(|w| w.number == relative_to);
        let mut index = 0;
        windows.retain(|_| {
            let keep = at.is_some_and(|at| match index.cmp(&at) {
                std::cmp::Ordering::Less => options & option::ABOVE_WINDOW != 0,
                std::cmp::Ordering::Equal => options & option::INCLUDING_WINDOW != 0,
                std::cmp::Ordering::Greater => options & option::BELOW_WINDOW != 0,
            });
            index += 1;
            keep
        });
    }
    if options & option::ON_SCREEN_ONLY != 0 {
        windows.retain(|window| window.visible);
    }
    descriptions(&windows)
}

/// `CFArrayRef CGWindowListCreateDescriptionFromArray(CFArrayRef windowIDs)`,
/// whose array holds the numbers themselves.
pub unsafe extern "C" fn CGWindowListCreateDescriptionFromArray(numbers: CFTypeRef) -> CFTypeRef {
    // SAFETY: null or an array.
    let Some(numbers) = (unsafe { collections::array(numbers) }) else {
        return std::ptr::null();
    };
    let mut windows = windows();
    windows.retain(|w| {
        numbers
            .values
            .iter()
            .any(|n| *n as usize as u32 == w.number)
    });
    descriptions(&windows)
}

/// `CGImageRef CGWindowListCreateImage(CGRect, CGWindowListOption, CGWindowID,
/// CGWindowImageOption)`
pub unsafe extern "C" fn CGWindowListCreateImage(
    _bounds: NSRect,
    _options: u32,
    _window: u32,
    _image_options: u32,
) -> CFTypeRef {
    std::ptr::null()
}

/// `CGImageRef CGWindowListCreateImageFromArray(CGRect, CFArrayRef,
/// CGWindowImageOption)`
pub unsafe extern "C" fn CGWindowListCreateImageFromArray(
    _bounds: NSRect,
    _windows: CFTypeRef,
    _image_options: u32,
) -> CFTypeRef {
    std::ptr::null()
}

/// `CGImageRef CGDisplayCreateImage(CGDirectDisplayID)`
pub extern "C" fn CGDisplayCreateImage(_display: u32) -> CFTypeRef {
    std::ptr::null()
}

/// `bool CGPreflightScreenCaptureAccess(void)`
pub extern "C" fn CGPreflightScreenCaptureAccess() -> bool {
    false
}

/// `bool CGRequestScreenCaptureAccess(void)`
pub extern "C" fn CGRequestScreenCaptureAccess() -> bool {
    false
}

/// `CGDisplayStreamRef CGDisplayStreamCreate(CGDirectDisplayID, size_t, size_t,
/// int32_t pixelFormat, CFDictionaryRef, handler)`
pub extern "C" fn CGDisplayStreamCreate(
    _display: u32,
    _width: usize,
    _height: usize,
    _format: i32,
    _properties: CFTypeRef,
    _handler: *const c_void,
) -> CFTypeRef {
    std::ptr::null()
}

/// `CFRunLoopSourceRef CGDisplayStreamGetRunLoopSource(CGDisplayStreamRef)`
pub extern "C" fn CGDisplayStreamGetRunLoopSource(_stream: CFTypeRef) -> CFTypeRef {
    std::ptr::null()
}

/// `CGError CGDisplayStreamStart(CGDisplayStreamRef)` and
/// `CGDisplayStreamStop`, of the streams that are never made.
pub extern "C" fn display_stream_control(_stream: CFTypeRef) -> i32 {
    ILLEGAL_ARGUMENT
}

/// `const CGRect *CGDisplayStreamUpdateGetRects(CGDisplayStreamUpdateRef,
/// CGDisplayStreamUpdateRectType, size_t *count)`
pub unsafe extern "C" fn CGDisplayStreamUpdateGetRects(
    _update: CFTypeRef,
    _kind: i32,
    count: *mut usize,
) -> *const NSRect {
    if !count.is_null() {
        // SAFETY: the caller's out-parameter.
        unsafe { count.write(0) };
    }
    std::ptr::null()
}

/// The one connection a process has here.
const MAIN_CONNECTION: u32 = 1;

/// `CGSConnectionID CGSMainConnectionID(void)` and `_CGSDefaultConnection`.
pub extern "C" fn main_connection() -> u32 {
    MAIN_CONNECTION
}

/// `CGError CGSGetEventPort(CGSConnectionID, mach_port_t *)`: events arrive
/// through SDL, not on a port.
pub unsafe extern "C" fn CGSGetEventPort(_connection: u32, port: *mut u32) -> i32 {
    if !port.is_null() {
        // SAFETY: the caller's out-parameter.
        unsafe { port.write(0) };
    }
    FAILURE
}

/// `CGError CGSSetDenyWindowServerConnections(bool)`: there is no window
/// server for this process to connect to later.
pub extern "C" fn CGSSetDenyWindowServerConnections(_deny: bool) -> i32 {
    SUCCESS
}

/// `CGError CGSSetWindowAlpha(CGSConnectionID, CGWindowID, float)`
pub unsafe extern "C" fn CGSSetWindowAlpha(_connection: u32, window: u32, alpha: f32) -> i32 {
    let Some(window) = window_numbered(window) else {
        return ILLEGAL_ARGUMENT;
    };
    // SAFETY: a live window; `-setAlphaValue:` takes a `CGFloat`.
    unsafe { objc::msg_send!(window, sel::get("setAlphaValue:"), f64::from(alpha) => f64; ()) };
    SUCCESS
}

/// `CGError CGSSetWindowTransform(CGSConnectionID, CGWindowID,
/// CGAffineTransform)`: a window here is always where its frame says.
pub unsafe extern "C" fn CGSSetWindowTransform(
    _connection: u32,
    _window: u32,
    _transform: crate::cgcontext::CGAffineTransform,
) -> i32 {
    NOT_IMPLEMENTED
}

/// `CGError CGSSetWindowWarp(CGSConnectionID, CGWindowID, int w, int h, const
/// CGPointWarp *mesh)`
pub unsafe extern "C" fn CGSSetWindowWarp(
    _connection: u32,
    _window: u32,
    _width: i32,
    _height: i32,
    _mesh: *const c_void,
) -> i32 {
    NOT_IMPLEMENTED
}

/// `CGError CGSSetWindowCaptureExcludeShape(CGSConnectionID, CGWindowID,
/// CGRegionRef)`: nothing here captures a window.
pub unsafe extern "C" fn CGSSetWindowCaptureExcludeShape(
    _connection: u32,
    _window: u32,
    _shape: CFTypeRef,
) -> i32 {
    SUCCESS
}

/// `CGRegionRef CGRegionCreateWithRect(CGRect)`: null, as only the call above
/// takes one and it reads nothing.
pub unsafe extern "C" fn CGRegionCreateWithRect(_rect: NSRect) -> CFTypeRef {
    std::ptr::null()
}

exports::exports! {
    functions {
        "CGRectCreateDictionaryRepresentation" => CGRectCreateDictionaryRepresentation,
        "CGRectMakeWithDictionaryRepresentation" => CGRectMakeWithDictionaryRepresentation,
        "CGWindowListCopyWindowInfo" => CGWindowListCopyWindowInfo,
        "CGWindowListCreateDescriptionFromArray" => CGWindowListCreateDescriptionFromArray,
        "CGWindowListCreateImage" => CGWindowListCreateImage,
        "CGWindowListCreateImageFromArray" => CGWindowListCreateImageFromArray,
        "CGDisplayCreateImage" => CGDisplayCreateImage,
        "CGPreflightScreenCaptureAccess" => CGPreflightScreenCaptureAccess,
        "CGRequestScreenCaptureAccess" => CGRequestScreenCaptureAccess,
        "CGDisplayStreamCreate" => CGDisplayStreamCreate,
        "CGDisplayStreamGetRunLoopSource" => CGDisplayStreamGetRunLoopSource,
        "CGDisplayStreamStart" | "CGDisplayStreamStop" => display_stream_control,
        "CGDisplayStreamUpdateGetRects" => CGDisplayStreamUpdateGetRects,
        "CGSMainConnectionID" | "_CGSDefaultConnection" => main_connection,
        "CGSGetEventPort" => CGSGetEventPort,
        "CGSSetDenyWindowServerConnections" => CGSSetDenyWindowServerConnections,
        "CGSSetWindowAlpha" => CGSSetWindowAlpha,
        "CGSSetWindowTransform" => CGSSetWindowTransform,
        "CGSSetWindowWarp" => CGSSetWindowWarp,
        "CGSSetWindowCaptureExcludeShape" => CGSSetWindowCaptureExcludeShape,
        "CGRegionCreateWithRect" => CGRegionCreateWithRect,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rectangle_survives_its_dictionary() {
        crate::bootstrap();
        let rect = geometry::rect_from_sdl(3, 0, 40, 50);
        let mut back = NSRect::default();
        // SAFETY: a dictionary this test owns and a live out-parameter.
        unsafe {
            let representation = CGRectCreateDictionaryRepresentation(rect);
            assert!(CGRectMakeWithDictionaryRepresentation(
                representation,
                &mut back
            ));
            corefoundation::api::CFRelease(representation);
        }
        assert_eq!((back.origin.x, back.size.height), (3.0, 50.0));
    }
}
