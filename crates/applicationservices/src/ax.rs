//! The accessibility client API: a program looking at another's interface.
//!
//! macOS answers only programs its user trusted for it, and the values it
//! passes around are ordinary boxes. The boxes work here; every question about
//! an element gets what an untrusted program gets.
#![allow(non_snake_case)]

use std::ffi::c_void;

use corefoundation::base::CFTypeRef;
use objc::class::Class;
use objc::object::Id;

type AXError = i32;
/// `kAXErrorIllegalArgument`.
const ILLEGAL_ARGUMENT: AXError = -25201;
/// `kAXErrorAPIDisabled`: the program is not trusted for accessibility.
const API_DISABLED: AXError = -25211;

/// Declare a CoreFoundation type holding a `$contents`.
macro_rules! cf_type {
    ($module:ident, $name:literal, $contents:ty) => {
        mod $module {
            use super::*;

            fn class() -> &'static Class {
                static CLASS: std::sync::OnceLock<&'static Class> = std::sync::OnceLock::new();
                CLASS
                    .get_or_init(|| corefoundation::boxed::register::<$contents>($name, None, true))
            }

            pub fn make(contents: $contents) -> CFTypeRef {
                corefoundation::boxed::make(class(), contents) as CFTypeRef
            }

            /// # Safety
            ///
            /// `object` is null or a live CoreFoundation object.
            pub unsafe fn of<'a>(object: CFTypeRef) -> Option<&'a $contents> {
                // SAFETY: the caller's guarantee.
                unsafe { corefoundation::boxed::contents::<$contents>(object as Id, class()) }
                    .map(|contents| &*contents)
            }

            pub extern "C" fn type_id() -> usize {
                corefoundation::base::type_id(class())
            }
        }
    };
}

/// The bytes of an `AXValue` and its `AXValueType`.
pub struct Value {
    kind: u32,
    bytes: Vec<u8>,
}

cf_type!(value, c"AXValue", Value);
cf_type!(element, c"AXUIElement", libc::pid_t);
cf_type!(marker, c"AXTextMarker", Vec<u8>);
cf_type!(range, c"AXTextMarkerRange", [Vec<u8>; 2]);

/// The size of each `AXValueType`'s structure, `None` for no such type.
fn value_size(kind: u32) -> Option<usize> {
    /// `kAXValueTypeCGPoint`, `CGSize`, `CGRect`, `CFRange` and `AXError`.
    const SIZES: [usize; 5] = [16, 16, 32, 16, size_of::<AXError>()];
    SIZES.get((kind as usize).checked_sub(1)?).copied()
}

/// `AXValueRef AXValueCreate(AXValueType, const void *)`
///
/// # Safety
///
/// `from` is null or the structure `kind` names.
unsafe extern "C" fn AXValueCreate(kind: u32, from: *const u8) -> CFTypeRef {
    let Some(size) = value_size(kind).filter(|_| !from.is_null()) else {
        return std::ptr::null();
    };
    // SAFETY: the caller's structure, of its type's size.
    let bytes = unsafe { std::slice::from_raw_parts(from, size) }.to_vec();
    value::make(Value { kind, bytes })
}

/// `AXValueType AXValueGetType(AXValueRef)`
///
/// # Safety
///
/// The object is live or null, as for each function below.
unsafe extern "C" fn AXValueGetType(object: CFTypeRef) -> u32 {
    unsafe { value::of(object) }.map_or(0, |value| value.kind)
}

/// `Boolean AXValueGetValue(AXValueRef, AXValueType, void *)`
///
/// # Safety
///
/// `out` is storage for the structure `kind` names.
unsafe extern "C" fn AXValueGetValue(object: CFTypeRef, kind: u32, out: *mut u8) -> u8 {
    let held = unsafe { value::of(object) }.filter(|value| value.kind == kind);
    let Some(held) = held.filter(|_| !out.is_null()) else {
        return 0;
    };
    // SAFETY: the caller's storage, of the type's size.
    unsafe { std::ptr::copy_nonoverlapping(held.bytes.as_ptr(), out, held.bytes.len()) };
    1
}

/// `AXTextMarkerRef AXTextMarkerCreate(CFAllocatorRef, const UInt8 *, CFIndex)`
///
/// # Safety
///
/// `bytes` is readable for `length`.
unsafe extern "C" fn AXTextMarkerCreate(
    _allocator: CFTypeRef,
    bytes: *const u8,
    length: isize,
) -> CFTypeRef {
    let Some(length) = usize::try_from(length).ok().filter(|_| !bytes.is_null()) else {
        return std::ptr::null();
    };
    // SAFETY: the caller's guarantee.
    marker::make(unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec())
}

/// `CFIndex AXTextMarkerGetLength(AXTextMarkerRef)`
unsafe extern "C" fn AXTextMarkerGetLength(object: CFTypeRef) -> isize {
    unsafe { marker::of(object) }.map_or(0, |bytes| bytes.len() as isize)
}

/// `const UInt8 *AXTextMarkerGetBytePtr(AXTextMarkerRef)`
unsafe extern "C" fn AXTextMarkerGetBytePtr(object: CFTypeRef) -> *const u8 {
    unsafe { marker::of(object) }.map_or(std::ptr::null(), |bytes| bytes.as_ptr())
}

/// `AXTextMarkerRangeRef AXTextMarkerRangeCreate(CFAllocatorRef,
/// AXTextMarkerRef start, AXTextMarkerRef end)`
unsafe extern "C" fn AXTextMarkerRangeCreate(
    _allocator: CFTypeRef,
    start: CFTypeRef,
    end: CFTypeRef,
) -> CFTypeRef {
    match unsafe { (marker::of(start), marker::of(end)) } {
        (Some(start), Some(end)) => range::make([start.clone(), end.clone()]),
        _ => std::ptr::null(),
    }
}

/// `AXTextMarkerRef AXTextMarkerRangeCopyStartMarker(AXTextMarkerRangeRef)`
unsafe extern "C" fn AXTextMarkerRangeCopyStartMarker(object: CFTypeRef) -> CFTypeRef {
    unsafe { range::of(object) }.map_or(std::ptr::null(), |[start, _]| marker::make(start.clone()))
}

/// `AXTextMarkerRef AXTextMarkerRangeCopyEndMarker(AXTextMarkerRangeRef)`
unsafe extern "C" fn AXTextMarkerRangeCopyEndMarker(object: CFTypeRef) -> CFTypeRef {
    unsafe { range::of(object) }.map_or(std::ptr::null(), |[_, end]| marker::make(end.clone()))
}

/// `AXUIElementRef AXUIElementCreateApplication(pid_t)`
extern "C" fn AXUIElementCreateApplication(pid: libc::pid_t) -> CFTypeRef {
    element::make(pid)
}

/// Refuse a question about `object`, leaving nothing in `out`.
///
/// # Safety
///
/// `out` is null or a writable pointer slot.
unsafe fn refuse(object: CFTypeRef, out: *mut CFTypeRef) -> AXError {
    if !out.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { out.write(std::ptr::null()) };
    }
    match unsafe { element::of(object) } {
        Some(_) => API_DISABLED,
        None => ILLEGAL_ARGUMENT,
    }
}

/// `AXError AXUIElementCopyAttributeNames(AXUIElementRef, CFArrayRef *)`, and
/// the other two that list names.
unsafe extern "C" fn copy_names(object: CFTypeRef, out: *mut CFTypeRef) -> AXError {
    unsafe { refuse(object, out) }
}

/// `AXError AXUIElementCopyAttributeValue(AXUIElementRef, CFStringRef, CFTypeRef *)`
unsafe extern "C" fn copy_value(
    object: CFTypeRef,
    _name: CFTypeRef,
    out: *mut CFTypeRef,
) -> AXError {
    unsafe { refuse(object, out) }
}

/// `AXError AXUIElementCopyParameterizedAttributeValue(AXUIElementRef,
/// CFStringRef, CFTypeRef parameter, CFTypeRef *)`
unsafe extern "C" fn copy_parameterized_value(
    object: CFTypeRef,
    _name: CFTypeRef,
    _parameter: CFTypeRef,
    out: *mut CFTypeRef,
) -> AXError {
    unsafe { refuse(object, out) }
}

/// `AXError AXUIElementSetAttributeValue(AXUIElementRef, CFStringRef, CFTypeRef)`
unsafe extern "C" fn set_value(object: CFTypeRef, _name: CFTypeRef, _to: CFTypeRef) -> AXError {
    unsafe { refuse(object, std::ptr::null_mut()) }
}

/// `AXError AXUIElementPerformAction(AXUIElementRef, CFStringRef)`
unsafe extern "C" fn perform_action(object: CFTypeRef, _action: CFTypeRef) -> AXError {
    unsafe { refuse(object, std::ptr::null_mut()) }
}

/// `AXError AXObserverCreateWithInfoCallback(pid_t, AXObserverCallbackWithInfo,
/// AXObserverRef *)`
unsafe extern "C" fn observer_create(
    _pid: libc::pid_t,
    _callback: *const c_void,
    out: *mut CFTypeRef,
) -> AXError {
    if !out.is_null() {
        // SAFETY: writable, per the prototype.
        unsafe { out.write(std::ptr::null()) };
    }
    API_DISABLED
}

/// `AXError AXObserverAddNotification(AXObserverRef, AXUIElementRef,
/// CFStringRef, void *)`: no observer was ever made.
extern "C" fn observer_add(
    _observer: CFTypeRef,
    _element: CFTypeRef,
    _notification: CFTypeRef,
    _context: *mut c_void,
) -> AXError {
    ILLEGAL_ARGUMENT
}

/// `CFRunLoopSourceRef AXObserverGetRunLoopSource(AXObserverRef)`
extern "C" fn observer_source(_observer: CFTypeRef) -> CFTypeRef {
    std::ptr::null()
}

exports::exports! {
    functions {
        "AXValueCreate" => AXValueCreate,
        "AXValueGetType" => AXValueGetType,
        "AXValueGetTypeID" => value::type_id,
        "AXValueGetValue" => AXValueGetValue,
        "AXTextMarkerCreate" => AXTextMarkerCreate,
        "AXTextMarkerGetLength" => AXTextMarkerGetLength,
        "AXTextMarkerGetBytePtr" => AXTextMarkerGetBytePtr,
        "AXTextMarkerGetTypeID" => marker::type_id,
        "AXTextMarkerRangeCreate" => AXTextMarkerRangeCreate,
        "AXTextMarkerRangeCopyStartMarker" => AXTextMarkerRangeCopyStartMarker,
        "AXTextMarkerRangeCopyEndMarker" => AXTextMarkerRangeCopyEndMarker,
        "AXTextMarkerRangeGetTypeID" => range::type_id,
        "AXUIElementCreateApplication" => AXUIElementCreateApplication,
        "AXUIElementGetTypeID" => element::type_id,
        "AXUIElementCopyActionNames" => copy_names,
        "AXUIElementCopyAttributeNames" => copy_names,
        "AXUIElementCopyParameterizedAttributeNames" => copy_names,
        "AXUIElementCopyAttributeValue" => copy_value,
        "AXUIElementCopyParameterizedAttributeValue" => copy_parameterized_value,
        "AXUIElementSetAttributeValue" => set_value,
        "AXUIElementPerformAction" => perform_action,
        "AXObserverCreateWithInfoCallback" => observer_create,
        "AXObserverAddNotification" => observer_add,
        "AXObserverGetRunLoopSource" => observer_source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_read_back_only_as_its_own_type() {
        const POINT: u32 = 1;
        const SIZE: u32 = 2;
        let from = [3.0_f64, 4.0];
        let mut to = [0.0_f64; 2];
        // SAFETY: a point is two doubles, and the object is released once.
        unsafe {
            let made = AXValueCreate(POINT, from.as_ptr().cast());
            assert_eq!(AXValueGetType(made), POINT);
            assert_eq!(AXValueGetValue(made, SIZE, to.as_mut_ptr().cast()), 0);
            assert_eq!(AXValueGetValue(made, POINT, to.as_mut_ptr().cast()), 1);
            corefoundation::api::CFRelease(made);
        }
        assert_eq!(to, from);
    }

    #[test]
    fn a_marker_range_keeps_its_ends_apart() {
        // SAFETY: live objects, released once each.
        unsafe {
            let ends =
                [b"ab", b"cd"].map(|bytes| AXTextMarkerCreate(std::ptr::null(), bytes.as_ptr(), 2));
            let range = AXTextMarkerRangeCreate(std::ptr::null(), ends[0], ends[1]);
            let end = AXTextMarkerRangeCopyEndMarker(range);
            assert_eq!(AXTextMarkerGetLength(end), 2);
            assert_eq!(*AXTextMarkerGetBytePtr(end), b'c');
            for object in [ends[0], ends[1], range, end] {
                corefoundation::api::CFRelease(object);
            }
        }
    }
}
