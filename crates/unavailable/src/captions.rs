//! MediaAccessibility: how a user wants captions drawn.
//!
//! Nothing here sets that, so each answer is the one a Mac gives a user who
//! never opened its settings.
#![allow(non_snake_case)]

use corefoundation::base::CFTypeRef;

/// `kMACaptionAppearanceBehaviorUseValue`: the answer goes before the style a
/// video carries.
const USE_VALUE: isize = 0;
/// `kMACaptionAppearanceBehaviorUseContentIfAvailable`: the video's goes first.
const USE_CONTENT: isize = 1;

/// `kMACaptionAppearanceTextEdgeStyleNone`.
const EDGE_NONE: isize = 1;

const WINDOW_OPACITY: f64 = 0.5;
const WINDOW_CORNER_RADIUS: f64 = 8.0;

/// The font of every style: the user has chosen none of them.
const FONT: &str = ".AppleSystemUIFontMedium";

/// Report `behavior` and pass the answer through.
///
/// # Safety
///
/// `out` is null or writable, as for each function below.
unsafe fn answer<T>(out: *mut isize, behavior: isize, value: T) -> T {
    if !out.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { out.write(behavior) };
    }
    value
}

fn gray(level: f64) -> CFTypeRef {
    // SAFETY: no pointers.
    unsafe { appkit::cgcontext::CGColorCreateGenericGray(level, 1.0) }
}

unsafe extern "C" fn foreground_color(_domain: isize, behavior: *mut isize) -> CFTypeRef {
    unsafe { answer(behavior, USE_CONTENT, gray(1.0)) }
}

unsafe extern "C" fn background_color(_domain: isize, behavior: *mut isize) -> CFTypeRef {
    unsafe { answer(behavior, USE_VALUE, gray(0.0)) }
}

unsafe extern "C" fn window_color(_domain: isize, behavior: *mut isize) -> CFTypeRef {
    unsafe { answer(behavior, USE_CONTENT, gray(0.0)) }
}

unsafe extern "C" fn foreground_opacity(_domain: isize, behavior: *mut isize) -> f64 {
    unsafe { answer(behavior, USE_CONTENT, 1.0) }
}

unsafe extern "C" fn background_opacity(_domain: isize, behavior: *mut isize) -> f64 {
    unsafe { answer(behavior, USE_VALUE, 0.0) }
}

unsafe extern "C" fn window_opacity(_domain: isize, behavior: *mut isize) -> f64 {
    unsafe { answer(behavior, USE_VALUE, WINDOW_OPACITY) }
}

unsafe extern "C" fn window_corner_radius(_domain: isize, behavior: *mut isize) -> f64 {
    unsafe { answer(behavior, USE_VALUE, WINDOW_CORNER_RADIUS) }
}

unsafe extern "C" fn relative_size(_domain: isize, behavior: *mut isize) -> f64 {
    unsafe { answer(behavior, USE_CONTENT, 1.0) }
}

unsafe extern "C" fn edge_style(_domain: isize, behavior: *mut isize) -> isize {
    unsafe { answer(behavior, USE_CONTENT, EDGE_NONE) }
}

unsafe extern "C" fn font_descriptor(
    _domain: isize,
    behavior: *mut isize,
    _style: isize,
) -> CFTypeRef {
    let name = corefoundation::string::from_bytes(FONT.as_bytes(), false);
    // SAFETY: a live string, released once the descriptor holds it.
    let descriptor = unsafe {
        let descriptor = coretext::CTFontDescriptorCreateWithNameAndSize(name, 0.0);
        corefoundation::api::CFRelease(name);
        descriptor
    };
    unsafe { answer(behavior, USE_CONTENT, descriptor) }
}

exports::exports! {
    functions {
        "MACaptionAppearanceCopyForegroundColor" => foreground_color,
        "MACaptionAppearanceCopyBackgroundColor" => background_color,
        "MACaptionAppearanceCopyWindowColor" => window_color,
        "MACaptionAppearanceGetForegroundOpacity" => foreground_opacity,
        "MACaptionAppearanceGetBackgroundOpacity" => background_opacity,
        "MACaptionAppearanceGetWindowOpacity" => window_opacity,
        "MACaptionAppearanceGetWindowRoundedCornerRadius" => window_corner_radius,
        "MACaptionAppearanceGetRelativeCharacterSize" => relative_size,
        "MACaptionAppearanceGetTextEdgeStyle" => edge_style,
        "MACaptionAppearanceCopyFontDescriptorForStyle" => font_descriptor,
    }
}
