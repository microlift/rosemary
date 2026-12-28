//! What Windows' GL asks for that GLX and EGL do not: a current context.

use std::ffi::{CStr, c_void};
use std::sync::Mutex;

use crate::video::{self, attr, flags};
use crate::{GlContext, Window};

/// A window never shown and its context, for a thread that has none of its own.
struct Spare {
    window: Window,
    context: GlContext,
}

// SAFETY: used by one thread at a time, which the lock around it sees to, and current on
// none in between.
unsafe impl Send for Spare {}

impl Spare {
    fn new() -> Option<Spare> {
        let window = video::create_native_window(c"", 1, 1, flags::OPENGL | flags::HIDDEN)?;
        let context = video::gl_create_context(window)?;
        video::gl_make_current(std::ptr::null_mut(), std::ptr::null_mut());
        Some(Spare { window, context })
    }
}

/// The driver's function `name`, which `wglGetProcAddress` gives only to a thread with a
/// context.
pub(crate) fn proc_address(
    lookup: unsafe extern "C" fn(*const std::ffi::c_char) -> *mut c_void,
    name: &CStr,
) -> *mut c_void {
    static SPARE: Mutex<Option<Option<Spare>>> = Mutex::new(None);
    if !video::gl_current_context().is_null() {
        // SAFETY: a NUL-terminated name.
        return unsafe { lookup(name.as_ptr()) };
    }
    let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    let spare = spare.get_or_insert_with(Spare::new);
    if let Some(spare) = spare {
        video::gl_make_current(spare.window, spare.context);
    }
    // SAFETY: as above.
    let found = unsafe { lookup(name.as_ptr()) };
    if spare.is_some() {
        video::gl_make_current(std::ptr::null_mut(), std::ptr::null_mut());
    }
    found
}

/// A context sharing every object with `share` that can be made current on `window`, at
/// `version`'s `(major, minor, profile mask)`.
pub(crate) fn create_shared(
    window: Window,
    share: GlContext,
    version: Option<(i32, i32, i32)>,
) -> Result<GlContext, String> {
    let (was_window, was_context) = (video::gl_current_window(), video::gl_current_context());
    if !share.is_null() && !video::gl_make_current(window, share) {
        return Err(format!("the context to share with: {}", crate::error()));
    }
    let (major, minor, profile) = version.unwrap_or_default();
    let shared = i32::from(!share.is_null());
    video::gl_set_attribute(attr::SHARE_WITH_CURRENT_CONTEXT, shared);
    if version.is_some() {
        video::gl_set_attribute(attr::CONTEXT_MAJOR_VERSION, major);
        video::gl_set_attribute(attr::CONTEXT_MINOR_VERSION, minor);
        video::gl_set_attribute(attr::CONTEXT_PROFILE_MASK, profile);
    }
    let context = video::gl_create_context(window)
        .ok_or_else(|| format!("wglCreateContextAttribsARB: {}", crate::error()));
    // The rest are what the caller's next context wants too.
    video::gl_set_attribute(attr::SHARE_WITH_CURRENT_CONTEXT, 0);
    video::gl_make_current(was_window, was_context);
    context
}
