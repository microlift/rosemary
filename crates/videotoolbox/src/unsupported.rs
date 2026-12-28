//! There is no video encoder, hardware decoder or pixel transfer here, which
//! each of these says the way Apple's does on a machine without one.
#![allow(non_snake_case)]

use std::ffi::c_void;

use corefoundation::api::CFAllocatorRef;
use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections::CFDictionaryRef;

use crate::constants::{
    kVTCouldNotFindVideoEncoderErr, kVTInvalidSessionErr, kVTParameterErr,
    kVTPixelTransferNotSupportedErr,
};
use crate::types::{OSStatus, VTSessionRef};

const NO_ERR: OSStatus = 0;

/// `Boolean VTIsHardwareDecodeSupported(CMVideoCodecType)`.
pub extern "C" fn VTIsHardwareDecodeSupported(_codec: u32) -> u8 {
    0
}

/// `void VTRegisterSupplementalVideoDecoderIfAvailable(CMVideoCodecType)`.
pub extern "C" fn VTRegisterSupplementalVideoDecoderIfAvailable(_codec: u32) {}

/// `OSStatus VTCopyVideoEncoderList(CFDictionaryRef, CFArrayRef *)`: an empty
/// list.
///
/// # Safety
///
/// `out` must be null or a writable slot.
pub unsafe extern "C" fn VTCopyVideoEncoderList(
    _options: CFDictionaryRef,
    out: *mut CFTypeRef,
) -> OSStatus {
    if out.is_null() {
        return kVTParameterErr;
    }
    let none = corefoundation::collections::new_array(&[], Policy::from_type_callbacks(), false);
    // SAFETY: the caller's obligation.
    unsafe { out.write(none) };
    NO_ERR
}

/// `OSStatus VTCompressionSessionCreate(...)`.
///
/// # Safety
///
/// `out` must be null or a writable slot.
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn VTCompressionSessionCreate(
    _allocator: CFAllocatorRef,
    _width: i32,
    _height: i32,
    _codec: u32,
    _specification: CFDictionaryRef,
    _source_attributes: CFDictionaryRef,
    _data_allocator: CFAllocatorRef,
    _callback: *const c_void,
    _context: *mut c_void,
    out: *mut VTSessionRef,
) -> OSStatus {
    if out.is_null() {
        return kVTParameterErr;
    }
    // SAFETY: the caller's obligation.
    unsafe { out.write(std::ptr::null_mut()) };
    kVTCouldNotFindVideoEncoderErr
}

/// What every call on a compression session comes to, as none was made. The
/// frame's times and flags after the session go unread.
extern "C" fn no_session(_session: VTSessionRef) -> OSStatus {
    kVTInvalidSessionErr
}

/// `void VTCompressionSessionInvalidate(VTCompressionSessionRef)` and
/// `void VTPixelTransferSessionInvalidate(VTPixelTransferSessionRef)`.
extern "C" fn invalidate(_session: VTSessionRef) {}

/// `OSStatus VTPixelTransferSessionCreate(CFAllocatorRef,
/// VTPixelTransferSessionRef *)`.
///
/// # Safety
///
/// `out` must be null or a writable slot.
pub unsafe extern "C" fn VTPixelTransferSessionCreate(
    _allocator: CFAllocatorRef,
    out: *mut VTSessionRef,
) -> OSStatus {
    if out.is_null() {
        return kVTParameterErr;
    }
    // SAFETY: the caller's obligation.
    unsafe { out.write(std::ptr::null_mut()) };
    kVTPixelTransferNotSupportedErr
}

exports::exports! {
    functions {
        "VTIsHardwareDecodeSupported" => VTIsHardwareDecodeSupported,
        "VTRegisterSupplementalVideoDecoderIfAvailable" => VTRegisterSupplementalVideoDecoderIfAvailable,
        "VTCopyVideoEncoderList" => VTCopyVideoEncoderList,
        "VTCompressionSessionCreate" => VTCompressionSessionCreate,
        "VTCompressionSessionEncodeFrame" => no_session,
        "VTCompressionSessionCompleteFrames" => no_session,
        "VTCompressionSessionInvalidate" => invalidate,
        "VTPixelTransferSessionCreate" => VTPixelTransferSessionCreate,
        "VTPixelTransferSessionTransferImage" => no_session,
        "VTPixelTransferSessionInvalidate" => invalidate,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_no_encoder_to_list_or_make() {
        let mut list = std::ptr::null();
        let mut session = std::ptr::dangling_mut();
        // SAFETY: writable slots; nothing else is read.
        unsafe {
            assert_eq!(VTCopyVideoEncoderList(std::ptr::null(), &mut list), NO_ERR);
            assert_eq!(corefoundation::api::CFArrayGetCount(list), 0);
            corefoundation::api::CFRelease(list);
            let made = VTCompressionSessionCreate(
                std::ptr::null(),
                64,
                64,
                0,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut session,
            );
            assert_eq!(made, kVTCouldNotFindVideoEncoderErr);
        }
        assert!(session.is_null());
    }
}
