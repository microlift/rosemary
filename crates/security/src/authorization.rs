//! Authorization Services, for a host with no one to authorize.
//!
//! A reference can be made, as macOS makes one for any program, but it never
//! gains a right: there is no `authd`, no administrator prompt and no way to
//! run a tool as root, so each request is denied with Apple's status for it.

#![allow(non_snake_case)]

use std::ffi::{c_char, c_void};

use corefoundation::base::CFTypeRef;

type OSStatus = i32;
const SUCCESS: OSStatus = 0;
/// `errAuthorizationInvalidRef`.
const INVALID_REF: OSStatus = -60002;
/// `errAuthorizationInvalidPointer`.
const INVALID_POINTER: OSStatus = -60004;
/// `errAuthorizationDenied`.
const DENIED: OSStatus = -60005;

/// `AuthorizationItemSet`.
#[repr(C)]
pub struct ItemSet {
    count: u32,
    items: *const c_void,
}

/// What an `AuthorizationRef` points at; its address is all that matters.
struct Authorization(#[allow(dead_code)] u8);

/// # Safety
///
/// `rights` is null or an item set.
unsafe fn asks_for_rights(rights: *const ItemSet) -> bool {
    // SAFETY: the caller's guarantee.
    !rights.is_null() && unsafe { (*rights).count } != 0
}

/// `OSStatus AuthorizationCreate(const AuthorizationRights *, const
/// AuthorizationEnvironment *, AuthorizationFlags, AuthorizationRef *)`.
///
/// # Safety
///
/// `rights` is null or an item set, and `out` null or writable.
pub unsafe extern "C" fn AuthorizationCreate(
    rights: *const ItemSet,
    _environment: *const ItemSet,
    _flags: u32,
    out: *mut *mut c_void,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    if unsafe { asks_for_rights(rights) } {
        return DENIED;
    }
    if !out.is_null() {
        let made = Box::into_raw(Box::new(Authorization(0)));
        // SAFETY: writable, per the caller.
        unsafe { out.write(made as *mut c_void) };
    }
    SUCCESS
}

/// `OSStatus AuthorizationCopyRights(AuthorizationRef, const
/// AuthorizationRights *, const AuthorizationEnvironment *,
/// AuthorizationFlags, AuthorizationRights **)`.
///
/// # Safety
///
/// `rights` is null or an item set, and `out` null or writable.
pub unsafe extern "C" fn AuthorizationCopyRights(
    authorization: *mut c_void,
    rights: *const ItemSet,
    _environment: *const ItemSet,
    _flags: u32,
    out: *mut *mut ItemSet,
) -> OSStatus {
    if !out.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    if authorization.is_null() {
        return INVALID_REF;
    }
    // SAFETY: the caller's guarantee.
    match unsafe { asks_for_rights(rights) } {
        true => DENIED,
        false => SUCCESS,
    }
}

/// `OSStatus AuthorizationExecuteWithPrivileges(AuthorizationRef, const char *,
/// AuthorizationFlags, char * const *, FILE **)`.
pub extern "C" fn AuthorizationExecuteWithPrivileges(
    _authorization: *mut c_void,
    _tool: *const c_char,
    _flags: u32,
    _arguments: *const *const c_char,
    _pipe: *mut *mut c_void,
) -> OSStatus {
    DENIED
}

/// # Safety
///
/// `authorization` is null or what [`AuthorizationCreate`] made, freed once.
pub unsafe extern "C" fn AuthorizationFree(authorization: *mut c_void, _flags: u32) -> OSStatus {
    if authorization.is_null() {
        return INVALID_REF;
    }
    // SAFETY: the caller's guarantee.
    drop(unsafe { Box::from_raw(authorization as *mut Authorization) });
    SUCCESS
}

/// `OSStatus AuthorizationRightGet(const char *, CFDictionaryRef *)`: the
/// policy database is empty, and a name with no rule is denied.
///
/// # Safety
///
/// `definition` is null or writable.
pub unsafe extern "C" fn AuthorizationRightGet(
    name: *const c_char,
    definition: *mut CFTypeRef,
) -> OSStatus {
    if name.is_null() {
        return INVALID_POINTER;
    }
    if !definition.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { definition.write(std::ptr::null()) };
    }
    DENIED
}

pub extern "C" fn AuthorizationRightSet(
    _authorization: *mut c_void,
    _name: *const c_char,
    _definition: CFTypeRef,
    _description: CFTypeRef,
    _bundle: CFTypeRef,
    _table: CFTypeRef,
) -> OSStatus {
    DENIED
}

exports::exports! {
    functions {
        "AuthorizationCopyRights" => AuthorizationCopyRights,
        "AuthorizationCreate" => AuthorizationCreate,
        "AuthorizationExecuteWithPrivileges" => AuthorizationExecuteWithPrivileges,
        "AuthorizationFree" => AuthorizationFree,
        "AuthorizationRightGet" => AuthorizationRightGet,
        "AuthorizationRightSet" => AuthorizationRightSet,
    }
}
