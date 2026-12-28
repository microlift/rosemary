//! Array and dictionary literals a compiler laid out in a guest's image, as
//! `NSConstantArray` and `NSConstantDictionary`.
//!
//! The rest of this crate reads a collection through its
//! [`ArrayContents`]/[`DictionaryContents`], so each literal gets one the first
//! time it is asked about, kept for as long as the image may be.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use objc::class::Class;
use objc::object::Id;
use objc::sel::Sel;

use crate::base::CFTypeRef;
use crate::callbacks::Policy;
use crate::collections::{ArrayContents, DictionaryContents};

#[repr(C)]
struct ConstantArray {
    isa: *const Class,
    count: u64,
    objects: *const CFTypeRef,
}

#[repr(C)]
struct ConstantDictionary {
    isa: *const Class,
    /// Whether the keys are sorted, for a faster lookup than this one's.
    options: u64,
    count: u64,
    keys: *const CFTypeRef,
    objects: *const CFTypeRef,
}

/// Register the class literals of one kind have, under `superclass`.
fn register(name: &std::ffi::CStr, superclass: &std::ffi::CStr, size: usize) -> usize {
    unsafe extern "C" fn itself(receiver: Id, _sel: Sel) -> Id {
        receiver
    }
    unsafe extern "C" fn nothing(_receiver: Id, _sel: Sel) {}
    unsafe extern "C" fn uncounted(_receiver: Id, _sel: Sel) -> usize {
        usize::MAX
    }
    let superclass = objc::class::lookup(superclass).expect("registered before its literals");
    let class = crate::base::register(name, Some(superclass), size, false);
    // A literal is in read-only memory, with no room for a count.
    for (selector, method, types) in [
        ("retain", itself as *const std::ffi::c_void, c"@16@0:8"),
        ("autorelease", itself as *const std::ffi::c_void, c"@16@0:8"),
        ("release", nothing as *const std::ffi::c_void, c"v16@0:8"),
        ("dealloc", nothing as *const std::ffi::c_void, c"v16@0:8"),
        (
            "retainCount",
            uncounted as *const std::ffi::c_void,
            c"Q16@0:8",
        ),
    ] {
        class.replace_method(objc::sel::get(selector), method, types);
    }
    objc::class::ptr(class) as usize
}

fn array_class() -> usize {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| {
        crate::collections::array_class();
        register(c"NSConstantArray", c"NSArray", size_of::<ConstantArray>())
    })
}

fn dictionary_class() -> usize {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| {
        crate::collections::dictionary_class();
        register(
            c"NSConstantDictionary",
            c"NSDictionary",
            size_of::<ConstantDictionary>(),
        )
    })
}

/// Register both classes, before a guest's literals bind to them.
pub fn install() {
    array_class();
    dictionary_class();
}

/// The contents made for each literal, by its address.
type Made = Mutex<HashMap<usize, usize>>;

fn made<T>(table: &Made, object: CFTypeRef, make: impl FnOnce() -> T) -> &'static mut T {
    let mut table = table.lock().unwrap_or_else(|e| e.into_inner());
    let contents = *table
        .entry(object as usize)
        .or_insert_with(|| Box::into_raw(Box::new(make())) as usize);
    // SAFETY: a leaked box, handed out as `boxed::contents` hands out an
    // ordinary collection's.
    unsafe { &mut *(contents as *mut T) }
}

/// # Safety
///
/// `object` must be null or a live object.
unsafe fn is_literal(object: CFTypeRef, class: usize) -> bool {
    // SAFETY: the caller's object.
    unsafe { crate::base::class_of(object) }
        .is_some_and(|found| objc::class::ptr(found) as usize == class)
}

/// # Safety
///
/// `objects` must point at `count` objects, unless that is zero.
unsafe fn elements<'a>(objects: *const CFTypeRef, count: u64) -> &'a [CFTypeRef] {
    match count {
        0 => &[],
        // SAFETY: the caller's obligation.
        _ => unsafe { std::slice::from_raw_parts(objects, count as usize) },
    }
}

/// # Safety
///
/// `object` must be null or a live object.
pub(crate) unsafe fn array<'a>(object: CFTypeRef) -> Option<&'a mut ArrayContents> {
    static MADE: std::sync::LazyLock<Made> = std::sync::LazyLock::new(Default::default);
    // SAFETY: the caller's object.
    if !unsafe { is_literal(object, array_class()) } {
        return None;
    }
    Some(made(&MADE, object, || {
        // SAFETY: the layout the compiler gives an `NSConstantArray`.
        let values = unsafe {
            let literal = &*object.cast::<ConstantArray>();
            elements(literal.objects, literal.count)
        };
        let policy = Policy::from_type_callbacks();
        ArrayContents {
            values: values.iter().map(|value| policy.retain(*value)).collect(),
            policy,
            mutable: false,
        }
    }))
}

/// # Safety
///
/// `object` must be null or a live object.
pub(crate) unsafe fn dictionary<'a>(object: CFTypeRef) -> Option<&'a mut DictionaryContents> {
    static MADE: std::sync::LazyLock<Made> = std::sync::LazyLock::new(Default::default);
    // SAFETY: the caller's object.
    if !unsafe { is_literal(object, dictionary_class()) } {
        return None;
    }
    Some(made(&MADE, object, || {
        // SAFETY: the layout the compiler gives an `NSConstantDictionary`.
        let (keys, objects) = unsafe {
            let literal = &*object.cast::<ConstantDictionary>();
            (
                elements(literal.keys, literal.count),
                elements(literal.objects, literal.count),
            )
        };
        let mut contents = DictionaryContents::new(
            Policy::from_key_callbacks(),
            Policy::from_type_callbacks(),
            false,
        );
        for (key, value) in keys.iter().zip(objects) {
            contents.set(*key, *value);
        }
        contents
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_read_as_the_collections_they_spell() {
        crate::bootstrap();
        install();
        let word = |text: &str| crate::base::interned_name(text) as CFTypeRef;
        let (keys, values) = ([word("one"), word("two")], [word("1"), word("2")]);
        let array = ConstantArray {
            isa: array_class() as *const Class,
            count: 2,
            objects: values.as_ptr(),
        };
        let dictionary = ConstantDictionary {
            isa: dictionary_class() as *const Class,
            options: 0,
            count: 2,
            keys: keys.as_ptr(),
            objects: values.as_ptr(),
        };
        let (array, dictionary) = (&raw const array, &raw const dictionary);
        // SAFETY: both are laid out as a compiler lays them out, and live.
        unsafe {
            assert_eq!(crate::api::CFArrayGetCount(array.cast()), 2);
            let found = crate::api::CFDictionaryGetValue(dictionary.cast(), keys[1]);
            assert_eq!(found, values[1]);
        }
    }
}
