use std::ffi::{CStr, c_char};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use objc::class::Class;
use objc::object::Id;

use super::object::{classes, register};
use super::symbol;

unsafe fn string_create(value: *const c_char) -> Id {
    unsafe { super::object::xpc_string_create(value) as Id }
}
unsafe fn string_get_string_ptr(object: Id) -> *const c_char {
    unsafe { super::object::xpc_string_get_string_ptr(object as u64) }
}
unsafe fn get_type(object: Id) -> *const Class {
    unsafe { super::object::xpc_get_type(object as u64) as *const Class }
}
unsafe fn release(object: Id) {
    unsafe { super::object::xpc_release(object as u64) }
}
unsafe fn get_value(dictionary: Id, key: *const c_char) -> Id {
    unsafe { super::collection::xpc_dictionary_get_value(dictionary as u64, key) as Id }
}
unsafe fn get_count(dictionary: Id) -> usize {
    unsafe { super::collection::xpc_dictionary_get_count(dictionary as u64) }
}
unsafe fn set_value(dictionary: Id, key: *const c_char, value: Id) {
    unsafe { super::collection::xpc_dictionary_set_value(dictionary as u64, key, value as u64) }
}
unsafe fn set_string(dictionary: Id, key: *const c_char, value: *const c_char) {
    unsafe { super::collection::xpc_dictionary_set_string(dictionary as u64, key, value) }
}
unsafe fn apply(dictionary: Id, block: Id) -> bool {
    unsafe { super::collection::xpc_dictionary_apply(dictionary as u64, block as u64) }
}

unsafe fn empty() -> Id {
    super::collection::xpc_dictionary_create_empty() as Id
}

#[test]
fn types_are_class_addresses_and_keep_the_native_hierarchy() {
    unsafe {
        let string = string_create(c"value".as_ptr());
        let dictionary = empty();
        for (object, name, class) in [
            (string, "_xpc_type_string", classes().string),
            (dictionary, "_xpc_type_dictionary", classes().dictionary),
        ] {
            assert_eq!(get_type(object) as u64, symbol(name).unwrap());
            assert_eq!(class.instance_size(), size_of::<usize>());
            assert!(std::ptr::eq(class.superclass().unwrap(), classes().base));
            release(object);
        }
        assert!(std::ptr::eq(
            classes().base.superclass().unwrap(),
            objc::class::os_object_class()
        ));
        assert!(get_type(std::ptr::null_mut()).is_null());
    }
}

#[test]
fn strings_and_dictionary_keys_copy_input_and_getters_borrow() {
    unsafe {
        let mut text = *b"hello\0";
        let string = string_create(text.as_ptr().cast());
        text[0] = b'j';
        assert_eq!(&text[..5], b"jello");
        let borrowed = string_get_string_ptr(string);
        assert_eq!(CStr::from_ptr(borrowed), c"hello");
        assert_eq!(borrowed, string_get_string_ptr(string));

        let dictionary = empty();
        let mut key = [0xffu8, b'k', 0];
        set_value(dictionary, key.as_ptr().cast(), string);
        key[1] = b'x';
        assert_eq!(get_value(dictionary, c"\xffk".as_ptr()), string);
        assert!(get_value(dictionary, key.as_ptr().cast()).is_null());
        assert_eq!(objc::arc::retain_count(string), 2);
        assert!(string_get_string_ptr(dictionary).is_null());
        assert!(get_value(string, c"key".as_ptr()).is_null());
        assert_eq!(get_count(string), 0);
        assert_eq!(get_count(std::ptr::null_mut()), 0);
        release(dictionary);
        assert_eq!(objc::arc::retain_count(string), 1);
        release(string);
    }
}

#[test]
fn replacing_the_last_owned_value_retains_it_before_removal() {
    unsafe {
        let dictionary = empty();
        let string = string_create(c"kept".as_ptr());
        set_value(dictionary, c"key".as_ptr(), string);
        release(string);
        for _ in 0..3 {
            let borrowed = get_value(dictionary, c"key".as_ptr());
            set_value(dictionary, c"key".as_ptr(), borrowed);
            assert_eq!(objc::arc::retain_count(borrowed), 1);
            assert_eq!(CStr::from_ptr(string_get_string_ptr(borrowed)), c"kept");
        }
        set_value(dictionary, c"key".as_ptr(), std::ptr::null_mut());
        assert_eq!(get_count(dictionary), 0);
        release(dictionary);
    }
}

#[repr(C)]
struct Block {
    isa: usize,
    flags: u32,
    reserved: u32,
    invoke: unsafe extern "C" fn(Id, *const c_char, Id) -> bool,
    descriptor: usize,
    dictionary: Id,
    calls: *mut Vec<Vec<u8>>,
    limit: usize,
}

unsafe extern "C" fn visit(block: Id, key: *const c_char, value: Id) -> bool {
    unsafe {
        let block = &*block.cast::<Block>();
        assert_eq!(get_value(block.dictionary, key), value);
        assert_eq!(get_count(block.dictionary), 4);
        let calls = &mut *block.calls;
        calls.push(CStr::from_ptr(key).to_bytes().to_vec());
        calls.len() < block.limit
    }
}

#[test]
fn enumeration_supports_reentrant_reads_and_stops_on_false() {
    unsafe {
        let dictionary = empty();
        for key in [c"first", c"second", c"third", c""] {
            set_string(dictionary, key.as_ptr(), key.as_ptr());
        }
        let mut calls = Vec::new();
        let mut block = Block {
            isa: 0,
            flags: 0,
            reserved: 0,
            invoke: visit,
            descriptor: 0,
            dictionary,
            calls: &raw mut calls,
            limit: usize::MAX,
        };
        assert!(apply(dictionary, (&raw mut block).cast()));
        assert_eq!(calls.len(), 4);
        let all = calls.clone();
        calls.clear();
        block.limit = 2;
        assert!(!apply(dictionary, (&raw mut block).cast()));
        assert_eq!(calls, all[..2]);
        calls.clear();
        block.limit = 4;
        assert!(!apply(dictionary, (&raw mut block).cast()));
        assert_eq!(calls, all);
        release(dictionary);
        let dictionary = empty();
        assert!(apply(dictionary, std::ptr::null_mut()));
        release(dictionary);
    }
}

#[repr(C)]
struct ReentrantValue {
    isa: usize,
    dictionary: Id,
    calls: *const AtomicUsize,
}

unsafe extern "C" fn dealloc_value(object: Id, _sel: objc::sel::Sel) {
    unsafe {
        let value = &*object.cast::<ReentrantValue>();
        assert_eq!(get_count(value.dictionary), 0);
        (*value.calls).fetch_add(1, Ordering::SeqCst);
        objc::arc::finalize(object);
    }
}

#[test]
fn deleting_a_value_calls_its_finalizer_after_unlocking() {
    static CLASS: OnceLock<&Class> = OnceLock::new();
    let class = CLASS.get_or_init(|| {
        let class = register(objc::class::os_object_class(), c"RosemaryXPCReentrantValue");
        class.add_method(objc::sel::get("dealloc"), dealloc_value as _, c"v16@0:8");
        class
    });
    unsafe {
        let dictionary = empty();
        let calls = AtomicUsize::new(0);
        let value = objc::object::create_instance(class, 2 * size_of::<usize>());
        (*value.cast::<ReentrantValue>()).dictionary = dictionary;
        (*value.cast::<ReentrantValue>()).calls = &raw const calls;
        set_value(dictionary, c"value".as_ptr(), value);
        release(value);
        set_value(dictionary, c"value".as_ptr(), std::ptr::null_mut());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        release(dictionary);
    }
}

#[test]
fn concurrent_reads_share_immutable_keys_and_values() {
    unsafe {
        let dictionary = empty();
        set_string(dictionary, c"key".as_ptr(), c"value".as_ptr());
        let address = dictionary as usize;
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(move || {
                    for _ in 0..1000 {
                        let value = get_value(address as Id, c"key".as_ptr());
                        assert_eq!(get_count(address as Id), 1);
                        assert_eq!(CStr::from_ptr(string_get_string_ptr(value)), c"value");
                    }
                });
            }
        });
        release(dictionary);
    }
}
