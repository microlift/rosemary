//! The file-based keychain's own calls, `SecKeychain*`, over the same store the
//! `SecItem*` calls keep.
//!
//! There is one keychain here, the default one, and it is never locked: the
//! store has no password of its own.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use corefoundation::base::CFTypeRef;
use objc::class::Class;
use objc::object::Id;

use crate::keychain::{self, DUPLICATE_ITEM, ITEM_NOT_FOUND, Identity, OSStatus, PARAM, SUCCESS};

/// `errSecInvalidItemRef`.
const INVALID_ITEM_REF: OSStatus = -25304;
/// `errSecNoSuchClass`.
const NO_SUCH_CLASS: OSStatus = -25306;

/// `kSecUnlockStateStatus | kSecReadPermStatus | kSecWritePermStatus`.
const UNLOCKED_READABLE_WRITABLE: u32 = 1 | 2 | 4;

/// `kSecGenericPasswordItemClass`.
const GENERIC_PASSWORD_CLASS: u32 = u32::from_be_bytes(*b"genp");
/// `kSecServiceItemAttr`.
const SERVICE_ATTRIBUTE: u32 = u32::from_be_bytes(*b"svce");
/// `kSecAccountItemAttr`.
const ACCOUNT_ATTRIBUTE: u32 = u32::from_be_bytes(*b"acct");

/// `SecKeychainAttribute`.
#[repr(C)]
pub struct Attribute {
    tag: u32,
    length: u32,
    data: *const u8,
}

/// `SecKeychainAttributeList`.
#[repr(C)]
pub struct AttributeList {
    count: u32,
    attributes: *const Attribute,
}

/// What a `SecKeychainRef` or `SecKeychainItemRef` names.
enum Reference {
    Default,
    Item(Identity),
}

fn class() -> &'static Class {
    static CLASS: OnceLock<usize> = OnceLock::new();
    let class = *CLASS.get_or_init(|| {
        objc::class::ptr(foundation::boxed::register::<Reference>(
            c"__R3SecKeychainObject",
            None,
        )) as usize
    });
    // SAFETY: a class registered above and kept for the process.
    unsafe { objc::class::from_ptr(class as *const Class).expect("a keychain class") }
}

fn new_item(identity: Identity) -> CFTypeRef {
    foundation::boxed::make(class(), Reference::Item(identity)) as CFTypeRef
}

/// The identity `item` names, or `None` for anything but an item.
///
/// # Safety
///
/// `item` is null or a live object.
unsafe fn identity<'a>(item: CFTypeRef) -> Option<&'a Identity> {
    // SAFETY: the caller's guarantee.
    match unsafe { foundation::boxed::contents::<Reference>(item as Id, class()) } {
        Some(Reference::Item(identity)) => Some(identity),
        _ => None,
    }
}

/// # Safety
///
/// `bytes` is null or readable for `length` bytes.
unsafe fn text(bytes: *const u8, length: u32) -> String {
    if bytes.is_null() {
        return String::new();
    }
    // SAFETY: the caller's guarantee.
    let bytes = unsafe { std::slice::from_raw_parts(bytes, length as usize) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// `OSStatus SecKeychainAddCallback(SecKeychainCallback, SecKeychainEventMask,
/// void *)`.
///
/// FIXME (ACCURACY): the callback is never called. The events it would hear of
/// are locking, which does not happen here, and items other programs change.
pub extern "C" fn SecKeychainAddCallback(
    callback: *const c_void,
    _events: u32,
    _context: *mut c_void,
) -> OSStatus {
    if callback.is_null() { PARAM } else { SUCCESS }
}

/// `OSStatus SecKeychainCopyDefault(SecKeychainRef *)`.
///
/// # Safety
///
/// `keychain` is null or writable.
pub unsafe extern "C" fn SecKeychainCopyDefault(keychain: *mut CFTypeRef) -> OSStatus {
    if keychain.is_null() {
        return PARAM;
    }
    let default = foundation::boxed::make(class(), Reference::Default);
    // SAFETY: writable, checked above.
    unsafe { keychain.write(default as CFTypeRef) };
    SUCCESS
}

/// `OSStatus SecKeychainGetStatus(SecKeychainRef, SecKeychainStatus *)`.
///
/// # Safety
///
/// `status` is null or writable.
pub unsafe extern "C" fn SecKeychainGetStatus(_keychain: CFTypeRef, status: *mut u32) -> OSStatus {
    if status.is_null() {
        return PARAM;
    }
    // SAFETY: writable, checked above.
    unsafe { status.write(UNLOCKED_READABLE_WRITABLE) };
    SUCCESS
}

/// Whether a call may ask the user. Nothing here ever does, so this is only
/// remembered for the program that set it.
static INTERACTION: AtomicBool = AtomicBool::new(true);

/// # Safety
///
/// `state` is null or writable.
pub unsafe extern "C" fn SecKeychainGetUserInteractionAllowed(state: *mut u8) -> OSStatus {
    if state.is_null() {
        return PARAM;
    }
    // SAFETY: writable, checked above.
    unsafe { state.write(INTERACTION.load(Ordering::Relaxed) as u8) };
    SUCCESS
}

pub extern "C" fn SecKeychainSetUserInteractionAllowed(state: u8) -> OSStatus {
    INTERACTION.store(state != 0, Ordering::Relaxed);
    SUCCESS
}

/// `OSStatus SecKeychainFindGenericPassword(CFTypeRef keychainOrArray, UInt32,
/// const char *service, UInt32, const char *account, UInt32 *length,
/// void **data, SecKeychainItemRef *item)`.
///
/// # Safety
///
/// The names are null or readable for their lengths, and the out parameters
/// null or writable.
pub unsafe extern "C" fn SecKeychainFindGenericPassword(
    _keychain: CFTypeRef,
    service_length: u32,
    service: *const u8,
    account_length: u32,
    account: *const u8,
    length: *mut u32,
    data: *mut *mut c_void,
    item: *mut CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee, for each.
    let service = (!service.is_null()).then(|| unsafe { text(service, service_length) });
    let account = (!account.is_null()).then(|| unsafe { text(account, account_length) });
    let Some((identity, value)) = keychain::find_generic(service.as_deref(), account.as_deref())
    else {
        return ITEM_NOT_FOUND;
    };
    if !length.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { length.write(value.len() as u32) };
    }
    if !data.is_null() {
        // Freed by `SecKeychainItemFreeContent`.
        // SAFETY: `malloc` of a nonzero size, filled before it is handed out.
        unsafe {
            let copy = libc::malloc(value.len().max(1));
            if !copy.is_null() {
                std::ptr::copy_nonoverlapping(value.as_ptr(), copy as *mut u8, value.len());
            }
            data.write(copy);
        }
    }
    if !item.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { item.write(new_item(identity)) };
    }
    SUCCESS
}

/// `OSStatus SecKeychainItemCreateFromContent(SecItemClass,
/// SecKeychainAttributeList *, UInt32 length, const void *data,
/// SecKeychainRef, SecAccessRef, SecKeychainItemRef *)`.
///
/// FIXME (ACCURACY): the access object is not kept, so every program in the
/// prefix can read the item.
///
/// # Safety
///
/// `attributes` is null or a list as Apple lays it out, `data` readable for
/// `length` bytes, and `item` null or writable.
pub unsafe extern "C" fn SecKeychainItemCreateFromContent(
    item_class: u32,
    attributes: *const AttributeList,
    length: u32,
    data: *const u8,
    _keychain: CFTypeRef,
    _access: CFTypeRef,
    item: *mut CFTypeRef,
) -> OSStatus {
    if item_class != GENERIC_PASSWORD_CLASS {
        eprintln!("rosemary: security: only generic passwords can be made from their content");
        return NO_SUCH_CLASS;
    }
    if attributes.is_null() || (data.is_null() && length != 0) {
        return PARAM;
    }
    let mut identity = Identity::generic(String::new(), String::new());
    // SAFETY: the caller's list.
    unsafe {
        for index in 0..(*attributes).count as usize {
            let attribute = &*(*attributes).attributes.add(index);
            let value = text(attribute.data, attribute.length);
            match attribute.tag {
                SERVICE_ATTRIBUTE => identity.service = value,
                ACCOUNT_ATTRIBUTE => identity.account = value,
                _ => {}
            }
        }
    }
    // SAFETY: the caller's guarantee.
    unsafe { add_item(identity, length, data, item) }
}

/// Store the `length` bytes at `data` as `identity`'s, and name the new item.
///
/// # Safety
///
/// `data` is readable for `length` bytes, and `item` null or writable.
unsafe fn add_item(
    identity: Identity,
    length: u32,
    data: *const u8,
    item: *mut CFTypeRef,
) -> OSStatus {
    let value = match length {
        0 => Vec::new(),
        // SAFETY: the caller's guarantee.
        _ => unsafe { std::slice::from_raw_parts(data, length as usize) }.to_vec(),
    };
    if !keychain::add(identity.clone(), value) {
        return DUPLICATE_ITEM;
    }
    if !item.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { item.write(new_item(identity)) };
    }
    SUCCESS
}

/// `OSStatus SecKeychainAddGenericPassword(SecKeychainRef, UInt32, const char
/// *service, UInt32, const char *account, UInt32, const void *password,
/// SecKeychainItemRef *)`.
///
/// # Safety
///
/// The names and the password are null or readable for their lengths, and
/// `item` null or writable.
pub unsafe extern "C" fn SecKeychainAddGenericPassword(
    _keychain: CFTypeRef,
    service_length: u32,
    service: *const u8,
    account_length: u32,
    account: *const u8,
    length: u32,
    password: *const u8,
    item: *mut CFTypeRef,
) -> OSStatus {
    if password.is_null() && length != 0 {
        return PARAM;
    }
    // SAFETY: the caller's guarantee, for each.
    unsafe {
        let identity =
            Identity::generic(text(service, service_length), text(account, account_length));
        add_item(identity, length, password, item)
    }
}

/// # Safety
///
/// `item` is null or a live object.
pub unsafe extern "C" fn SecKeychainItemDelete(item: CFTypeRef) -> OSStatus {
    // SAFETY: the caller's guarantee.
    match unsafe { identity(item) } {
        Some(identity) if keychain::remove(identity) => SUCCESS,
        Some(_) => ITEM_NOT_FOUND,
        None => INVALID_ITEM_REF,
    }
}

/// `OSStatus SecKeychainItemFreeContent(SecKeychainAttributeList *, void *)`.
///
/// The attributes are never this module's: no call here returns any.
///
/// # Safety
///
/// `data` is null or what [`SecKeychainFindGenericPassword`] returned.
pub unsafe extern "C" fn SecKeychainItemFreeContent(
    _attributes: *mut AttributeList,
    data: *mut c_void,
) -> OSStatus {
    // SAFETY: the caller's guarantee; `free` takes null.
    unsafe { libc::free(data) };
    SUCCESS
}

/// # Safety
///
/// `item` is null or a live object, and `keychain` null or writable.
pub unsafe extern "C" fn SecKeychainItemCopyKeychain(
    item: CFTypeRef,
    keychain: *mut CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    if unsafe { identity(item) }.is_none() {
        return INVALID_ITEM_REF;
    }
    // SAFETY: as above.
    unsafe { SecKeychainCopyDefault(keychain) }
}

exports::exports! {
    functions {
        "SecKeychainAddCallback" => SecKeychainAddCallback,
        "SecKeychainAddGenericPassword" => SecKeychainAddGenericPassword,
        "SecKeychainCopyDefault" => SecKeychainCopyDefault,
        "SecKeychainFindGenericPassword" => SecKeychainFindGenericPassword,
        "SecKeychainGetStatus" => SecKeychainGetStatus,
        "SecKeychainGetUserInteractionAllowed" => SecKeychainGetUserInteractionAllowed,
        "SecKeychainItemCopyKeychain" => SecKeychainItemCopyKeychain,
        "SecKeychainItemCreateFromContent" => SecKeychainItemCreateFromContent,
        "SecKeychainItemDelete" => SecKeychainItemDelete,
        "SecKeychainItemFreeContent" => SecKeychainItemFreeContent,
        "SecKeychainSetUserInteractionAllowed" => SecKeychainSetUserInteractionAllowed,
    }
}
