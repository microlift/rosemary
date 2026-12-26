//! Audio Services' system sounds.
//!
//! FIXME (ACCURACY): no sound file is decoded here, so none can be registered:
//! each is refused as macOS refuses a file it cannot play, and there is never
//! an identifier to play or dispose of.

use std::ffi::c_void;

/// `kAudioServicesSystemSoundUnspecifiedError`, for a file that cannot be
/// played and for an identifier that names no sound.
const UNSPECIFIED: i32 = -1500;

/// `OSStatus AudioServicesCreateSystemSoundID(CFURLRef, SystemSoundID *)`
pub unsafe extern "C" fn AudioServicesCreateSystemSoundID(
    _file: *const c_void,
    sound: *mut u32,
) -> i32 {
    if !sound.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { *sound = 0 };
    }
    UNSPECIFIED
}

/// `OSStatus AudioServicesDisposeSystemSoundID(SystemSoundID)`
pub unsafe extern "C" fn AudioServicesDisposeSystemSoundID(_sound: u32) -> i32 {
    UNSPECIFIED
}

/// `void AudioServicesPlaySystemSound(SystemSoundID)`
pub unsafe extern "C" fn AudioServicesPlaySystemSound(_sound: u32) {}

/// `OSStatus AudioServicesAddSystemSoundCompletion(SystemSoundID, CFRunLoopRef,
/// CFStringRef mode, AudioServicesSystemSoundCompletionProc, void *)`
pub unsafe extern "C" fn AudioServicesAddSystemSoundCompletion(
    _sound: u32,
    _run_loop: *const c_void,
    _mode: *const c_void,
    _completion: *const c_void,
    _client: *mut c_void,
) -> i32 {
    UNSPECIFIED
}

/// `void AudioServicesRemoveSystemSoundCompletion(SystemSoundID)`
pub unsafe extern "C" fn AudioServicesRemoveSystemSoundCompletion(_sound: u32) {}

exports::exports! {
    functions {
        "AudioServicesAddSystemSoundCompletion" => AudioServicesAddSystemSoundCompletion,
        "AudioServicesCreateSystemSoundID" => AudioServicesCreateSystemSoundID,
        "AudioServicesDisposeSystemSoundID" => AudioServicesDisposeSystemSoundID,
        "AudioServicesPlaySystemSound" => AudioServicesPlaySystemSound,
        "AudioServicesRemoveSystemSoundCompletion" => AudioServicesRemoveSystemSoundCompletion,
    }
}
