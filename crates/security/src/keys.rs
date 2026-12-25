//! Private keys, identities, access objects and transforms.
//!
//! There is no key store here: no token, no Secure Enclave and no identity in
//! the keychain. So no `SecKeyRef` ever exists, a request to make one fails
//! with an error, and the calls that read one have nothing to read.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::OnceLock;

use corefoundation::base::CFTypeRef;
use foundation::boxed;
use objc::class::Class;
use objc::object::Id;

type OSStatus = i32;
const SUCCESS: OSStatus = 0;
/// `errSecUnimplemented`.
const UNIMPLEMENTED: OSStatus = -4;
/// `errSecParam`.
const PARAM: OSStatus = -50;
/// `errSecItemNotFound`.
const ITEM_NOT_FOUND: OSStatus = -25300;

const STATUS_DOMAIN: &str = "NSOSStatusErrorDomain";

/// Report `call` as refused through `error`.
///
/// # Safety
///
/// `error` is null or writable.
unsafe fn refuse(error: *mut CFTypeRef, call: &str) {
    if !error.is_null() {
        let why = format!("{call}: there is no key store on this host");
        let made = foundation::error::create(STATUS_DOMAIN, UNIMPLEMENTED as i64, &why, &[]);
        // SAFETY: writable, per the caller.
        unsafe { error.write(made as CFTypeRef) };
    }
}

fn registered<T: 'static>(slot: &OnceLock<usize>, name: &'static std::ffi::CStr) -> &'static Class {
    let class = *slot.get_or_init(|| objc::class::ptr(boxed::register::<T>(name, None)) as usize);
    // SAFETY: a class registered above and kept for the process.
    unsafe { objc::class::from_ptr(class as *const Class).expect("a registered class") }
}

/// The class of a `SecKeyRef`, which has no instances.
fn key_class() -> &'static Class {
    static CLASS: OnceLock<usize> = OnceLock::new();
    registered::<()>(&CLASS, c"__SecKey")
}

pub extern "C" fn SecKeyGetTypeID() -> usize {
    corefoundation::base::type_id_of(key_class())
}

/// # Safety
///
/// `error` is null or writable, here and below.
pub unsafe extern "C" fn SecKeyCreateRandomKey(
    _parameters: CFTypeRef,
    error: *mut CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    unsafe { refuse(error, "SecKeyCreateRandomKey") };
    std::ptr::null()
}

/// # Safety
///
/// As [`SecKeyCreateRandomKey`].
pub unsafe extern "C" fn SecKeyCreateSignature(
    _key: CFTypeRef,
    _algorithm: CFTypeRef,
    _data: CFTypeRef,
    error: *mut CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    unsafe { refuse(error, "SecKeyCreateSignature") };
    std::ptr::null()
}

/// # Safety
///
/// As [`SecKeyCreateRandomKey`].
pub unsafe extern "C" fn SecKeyCopyExternalRepresentation(
    _key: CFTypeRef,
    error: *mut CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    unsafe { refuse(error, "SecKeyCopyExternalRepresentation") };
    std::ptr::null()
}

pub extern "C" fn SecKeyCopyAttributes(_key: CFTypeRef) -> CFTypeRef {
    std::ptr::null()
}

pub extern "C" fn SecKeyCopyPublicKey(_key: CFTypeRef) -> CFTypeRef {
    std::ptr::null()
}

pub extern "C" fn SecKeyIsAlgorithmSupported(
    _key: CFTypeRef,
    _operation: isize,
    _algorithm: CFTypeRef,
) -> u8 {
    0
}

/// # Safety
///
/// `out` is null or writable, here and below.
unsafe fn no_identity(out: *mut CFTypeRef) -> OSStatus {
    if out.is_null() {
        return PARAM;
    }
    // SAFETY: writable, checked above.
    unsafe { out.write(std::ptr::null()) };
    ITEM_NOT_FOUND
}

/// # Safety
///
/// As [`no_identity`].
pub unsafe extern "C" fn SecIdentityCopyCertificate(
    _identity: CFTypeRef,
    out: *mut CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { no_identity(out) }
}

/// # Safety
///
/// As [`no_identity`].
pub unsafe extern "C" fn SecIdentityCopyPrivateKey(
    _identity: CFTypeRef,
    out: *mut CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { no_identity(out) }
}

/// The identity preferred for a name: null, no preference being set.
pub extern "C" fn SecIdentityCopyPreferred(
    _name: CFTypeRef,
    _usage: CFTypeRef,
    _issuers: CFTypeRef,
) -> CFTypeRef {
    std::ptr::null()
}

/// `OSStatus SecItemImport(CFDataRef, CFStringRef, SecExternalFormat *,
/// SecExternalItemType *, SecItemImportExportFlags, const
/// SecItemImportExportKeyParameters *, SecKeychainRef, CFArrayRef *)`.
///
/// # Safety
///
/// `items` is null or writable.
pub unsafe extern "C" fn SecItemImport(
    _data: CFTypeRef,
    _name: CFTypeRef,
    _format: *mut u32,
    _kind: *mut u32,
    _flags: u32,
    _parameters: *const c_void,
    _keychain: CFTypeRef,
    items: *mut CFTypeRef,
) -> OSStatus {
    if !items.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { items.write(std::ptr::null()) };
    }
    eprintln!("rosemary: security: SecItemImport is not implemented; the import is refused");
    UNIMPLEMENTED
}

/// A `SecAccessControlRef`: an opaque value for a query, which no item kept
/// here enforces.
struct AccessControl;

/// `SecAccessControlRef SecAccessControlCreateWithFlags(CFAllocatorRef,
/// CFTypeRef protection, SecAccessControlCreateFlags, CFErrorRef *)`.
pub extern "C" fn SecAccessControlCreateWithFlags(
    _allocator: CFTypeRef,
    _protection: CFTypeRef,
    _flags: usize,
    _error: *mut CFTypeRef,
) -> CFTypeRef {
    static CLASS: OnceLock<usize> = OnceLock::new();
    let class = registered::<AccessControl>(&CLASS, c"__SecAccessControl");
    boxed::make(class, AccessControl) as CFTypeRef
}

/// A `SecAccessRef`, with the one list macOS makes for it, or that list, a
/// `SecACLRef`.
struct Access {
    description: Id,
    /// The trusted applications, nil for any.
    applications: Id,
    prompt: u16,
}

impl Drop for Access {
    fn drop(&mut self) {
        objc::arc::release(self.description);
        objc::arc::release(self.applications);
    }
}

fn access_class() -> &'static Class {
    static CLASS: OnceLock<usize> = OnceLock::new();
    registered::<Access>(&CLASS, c"__R3SecAccess")
}

fn acl_class() -> &'static Class {
    static CLASS: OnceLock<usize> = OnceLock::new();
    registered::<std::sync::Mutex<Access>>(&CLASS, c"__R3SecACL")
}

/// `OSStatus SecAccessCreate(CFStringRef, CFArrayRef, SecAccessRef *)`.
///
/// # Safety
///
/// The objects are null or live, and `access` null or writable.
pub unsafe extern "C" fn SecAccessCreate(
    description: CFTypeRef,
    applications: CFTypeRef,
    access: *mut CFTypeRef,
) -> OSStatus {
    if access.is_null() {
        return PARAM;
    }
    let made = boxed::make(
        access_class(),
        Access {
            description: objc::arc::retain(description as Id),
            applications: objc::arc::retain(applications as Id),
            prompt: 0,
        },
    );
    // SAFETY: writable, checked above.
    unsafe { access.write(made as CFTypeRef) };
    SUCCESS
}

/// `OSStatus SecAccessCopyACLList(SecAccessRef, CFArrayRef *)`.
///
/// # Safety
///
/// `access` is null or live, and `list` null or writable.
pub unsafe extern "C" fn SecAccessCopyACLList(access: CFTypeRef, list: *mut CFTypeRef) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let access = unsafe { boxed::contents::<Access>(access as Id, access_class()) };
    let (Some(access), false) = (access, list.is_null()) else {
        return PARAM;
    };
    let acl = boxed::make(
        acl_class(),
        std::sync::Mutex::new(Access {
            description: objc::arc::retain(access.description),
            applications: objc::arc::retain(access.applications),
            prompt: access.prompt,
        }),
    );
    let array = corefoundation::collections::new_array(
        &[acl as CFTypeRef],
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    objc::arc::release(acl);
    // SAFETY: writable, checked above.
    unsafe { list.write(array) };
    SUCCESS
}

/// `OSStatus SecACLCopyContents(SecACLRef, CFArrayRef *, CFStringRef *,
/// SecKeychainPromptSelector *)`.
///
/// # Safety
///
/// `acl` is null or live, and the rest null or writable.
pub unsafe extern "C" fn SecACLCopyContents(
    acl: CFTypeRef,
    applications: *mut CFTypeRef,
    description: *mut CFTypeRef,
    prompt: *mut u16,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let acl = unsafe { boxed::contents::<std::sync::Mutex<Access>>(acl as Id, acl_class()) };
    let Some(acl) = acl.map(|acl| &*acl) else {
        return PARAM;
    };
    let acl = acl.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: writable where not null, per the caller.
    unsafe {
        if !applications.is_null() {
            applications.write(objc::arc::retain(acl.applications) as CFTypeRef);
        }
        if !description.is_null() {
            description.write(objc::arc::retain(acl.description) as CFTypeRef);
        }
        if !prompt.is_null() {
            prompt.write(acl.prompt);
        }
    }
    SUCCESS
}

/// `OSStatus SecACLSetContents(SecACLRef, CFArrayRef, CFStringRef,
/// SecKeychainPromptSelector)`.
///
/// # Safety
///
/// Each object is null or live.
pub unsafe extern "C" fn SecACLSetContents(
    acl: CFTypeRef,
    applications: CFTypeRef,
    description: CFTypeRef,
    prompt: u16,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let acl = unsafe { boxed::contents::<std::sync::Mutex<Access>>(acl as Id, acl_class()) };
    let Some(acl) = acl.map(|acl| &*acl) else {
        return PARAM;
    };
    *acl.lock().unwrap_or_else(|e| e.into_inner()) = Access {
        description: objc::arc::retain(description as Id),
        applications: objc::arc::retain(applications as Id),
        prompt,
    };
    SUCCESS
}

// Security Transforms and code signing: a program that verifies or signs with
// them is told it cannot, rather than that something verified.

/// # Safety
///
/// As [`SecKeyCreateRandomKey`].
pub unsafe extern "C" fn SecDigestTransformCreate(
    _kind: CFTypeRef,
    _length: isize,
    error: *mut CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    unsafe { refuse(error, "SecDigestTransformCreate") };
    std::ptr::null()
}

/// # Safety
///
/// As [`SecKeyCreateRandomKey`].
pub unsafe extern "C" fn SecVerifyTransformCreate(
    _key: CFTypeRef,
    _signature: CFTypeRef,
    error: *mut CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    unsafe { refuse(error, "SecVerifyTransformCreate") };
    std::ptr::null()
}

pub extern "C" fn SecTransformCreateReadTransformWithReadStream(_stream: CFTypeRef) -> CFTypeRef {
    std::ptr::null()
}

pub extern "C" fn SecTransformCreateGroupTransform() -> CFTypeRef {
    std::ptr::null()
}

/// # Safety
///
/// As [`SecKeyCreateRandomKey`].
pub unsafe extern "C" fn SecTransformConnectTransforms(
    _source: CFTypeRef,
    _source_attribute: CFTypeRef,
    _destination: CFTypeRef,
    _destination_attribute: CFTypeRef,
    _group: CFTypeRef,
    error: *mut CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    unsafe { refuse(error, "SecTransformConnectTransforms") };
    std::ptr::null()
}

/// # Safety
///
/// As [`SecKeyCreateRandomKey`].
pub unsafe extern "C" fn SecTransformExecute(
    _transform: CFTypeRef,
    error: *mut CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    unsafe { refuse(error, "SecTransformExecute") };
    std::ptr::null()
}

/// `OSStatus SecCodeSignerCreate(CFDictionaryRef, SecCSFlags,
/// SecCodeSignerRef *)`.
///
/// # Safety
///
/// `signer` is null or writable.
pub unsafe extern "C" fn SecCodeSignerCreate(
    _parameters: CFTypeRef,
    _flags: u32,
    signer: *mut CFTypeRef,
) -> OSStatus {
    if !signer.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { signer.write(std::ptr::null()) };
    }
    UNIMPLEMENTED
}

/// # Safety
///
/// As [`SecKeyCreateRandomKey`].
pub unsafe extern "C" fn SecCodeSignerAddSignatureWithErrors(
    _signer: CFTypeRef,
    _code: CFTypeRef,
    _flags: u32,
    errors: *mut CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { refuse(errors, "SecCodeSignerAddSignatureWithErrors") };
    UNIMPLEMENTED
}

exports::exports! {
    functions {
        "SecACLCopyContents" => SecACLCopyContents,
        "SecACLSetContents" => SecACLSetContents,
        "SecAccessControlCreateWithFlags" => SecAccessControlCreateWithFlags,
        "SecAccessCopyACLList" => SecAccessCopyACLList,
        "SecAccessCreate" => SecAccessCreate,
        "SecCodeSignerAddSignatureWithErrors" => SecCodeSignerAddSignatureWithErrors,
        "SecCodeSignerCreate" => SecCodeSignerCreate,
        "SecDigestTransformCreate" => SecDigestTransformCreate,
        "SecIdentityCopyCertificate" => SecIdentityCopyCertificate,
        "SecIdentityCopyPreferred" => SecIdentityCopyPreferred,
        "SecIdentityCopyPrivateKey" => SecIdentityCopyPrivateKey,
        "SecItemImport" => SecItemImport,
        "SecKeyCopyAttributes" => SecKeyCopyAttributes,
        "SecKeyCopyExternalRepresentation" => SecKeyCopyExternalRepresentation,
        "SecKeyCopyPublicKey" => SecKeyCopyPublicKey,
        "SecKeyCreateRandomKey" => SecKeyCreateRandomKey,
        "SecKeyCreateSignature" => SecKeyCreateSignature,
        "SecKeyGetTypeID" => SecKeyGetTypeID,
        "SecKeyIsAlgorithmSupported" => SecKeyIsAlgorithmSupported,
        "SecTransformConnectTransforms" => SecTransformConnectTransforms,
        "SecTransformCreateGroupTransform" => SecTransformCreateGroupTransform,
        "SecTransformCreateReadTransformWithReadStream" => SecTransformCreateReadTransformWithReadStream,
        "SecTransformExecute" => SecTransformExecute,
        "SecVerifyTransformCreate" => SecVerifyTransformCreate,
    }
}
