//! Shared contexts on SDL's GLX backend, as [`crate::video::egl`] makes them
//! on its EGL one.
//!
//! SDL can share only with the context current on the calling thread, and the
//! one to share with may be current on another. GLX takes it as an argument.

use crate::{GlContext, Window, video};
use libc::c_ulong;
use std::ffi::{CStr, c_int, c_long, c_uchar, c_void};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

type Display = *mut c_void;
type Config = *mut c_void;

/// `<GL/glx.h>` and `<GL/glxext.h>`.
const VISUAL_ID: c_int = 0x800B;
const CONTEXT_MAJOR_VERSION: c_int = 0x2091;
const CONTEXT_MINOR_VERSION: c_int = 0x2092;
const CONTEXT_PROFILE_MASK: c_int = 0x9126;
/// `<X11/X.h>`: the end of an attribute list, and `True`.
const NONE: c_int = 0;
const TRUE: c_int = 1;

/// `XWindowAttributes`.
#[repr(C)]
struct WindowAttributes {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    border_width: c_int,
    depth: c_int,
    visual: *mut c_void,
    root: c_ulong,
    class: c_int,
    bit_gravity: c_int,
    win_gravity: c_int,
    backing_store: c_int,
    backing_planes: c_ulong,
    backing_pixel: c_ulong,
    save_under: c_int,
    colormap: c_ulong,
    map_installed: c_int,
    map_state: c_int,
    all_event_masks: c_long,
    your_event_mask: c_long,
    do_not_propagate_mask: c_long,
    override_redirect: c_int,
    screen: *mut c_void,
}

/// `XErrorEvent`.
#[repr(C)]
struct ErrorEvent {
    kind: c_int,
    display: Display,
    resource: c_ulong,
    serial: c_ulong,
    error_code: c_uchar,
    request_code: c_uchar,
    minor_code: c_uchar,
}

type ErrorHandler = unsafe extern "C" fn(Display, *mut ErrorEvent) -> c_int;

struct Xlib {
    window_attributes: unsafe extern "C" fn(Display, c_ulong, *mut WindowAttributes) -> c_int,
    visual_id: unsafe extern "C" fn(*mut c_void) -> c_ulong,
    screen_number: unsafe extern "C" fn(*mut c_void) -> c_int,
    free: unsafe extern "C" fn(*mut c_void) -> c_int,
    sync: unsafe extern "C" fn(Display, c_int) -> c_int,
    set_error_handler: unsafe extern "C" fn(Option<ErrorHandler>) -> Option<ErrorHandler>,
}

struct Glx {
    configs: unsafe extern "C" fn(Display, c_int, *mut c_int) -> *mut Config,
    config_attribute: unsafe extern "C" fn(Display, Config, c_int, *mut c_int) -> c_int,
    create_context:
        unsafe extern "C" fn(Display, Config, GlContext, c_int, *const c_int) -> GlContext,
}

fn xlib() -> Option<&'static Xlib> {
    static LIB: OnceLock<Option<Xlib>> = OnceLock::new();
    LIB.get_or_init(|| {
        // SAFETY: a NUL-terminated soname, never closed.
        let handle = unsafe { libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_NOW) };
        if handle.is_null() {
            return None;
        }
        let symbol = |name: &CStr| {
            // SAFETY: a handle from `dlopen` and a NUL-terminated name.
            let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
            (!found.is_null()).then_some(found)
        };
        // SAFETY: each field's type is the prototype `<X11/Xlib.h>` declares.
        #[allow(clippy::missing_transmute_annotations)]
        unsafe {
            use std::mem::transmute;
            Some(Xlib {
                window_attributes: transmute(symbol(c"XGetWindowAttributes")?),
                visual_id: transmute(symbol(c"XVisualIDFromVisual")?),
                screen_number: transmute(symbol(c"XScreenNumberOfScreen")?),
                free: transmute(symbol(c"XFree")?),
                sync: transmute(symbol(c"XSync")?),
                set_error_handler: transmute(symbol(c"XSetErrorHandler")?),
            })
        }
    })
    .as_ref()
}

/// GLX from the library SDL itself loaded, through its `glXGetProcAddress`.
fn glx() -> Option<Glx> {
    // SAFETY: each field's type is the prototype the GLX headers declare.
    #[allow(clippy::missing_transmute_annotations)]
    unsafe {
        use std::mem::transmute;
        Some(Glx {
            configs: transmute(video::gl_proc_address(c"glXGetFBConfigs")?),
            config_attribute: transmute(video::gl_proc_address(c"glXGetFBConfigAttrib")?),
            create_context: transmute(video::gl_proc_address(c"glXCreateContextAttribsARB")?),
        })
    }
}

/// The configuration `window` was made with, which a context has to match to
/// be made current on it.
fn config_of(x: &Xlib, glx: &Glx, display: Display, window: c_ulong) -> Option<Config> {
    let mut attributes = std::mem::MaybeUninit::<WindowAttributes>::zeroed();
    // SAFETY: SDL's live display and window, and an out-parameter of the size
    // Xlib writes; all-zero is a valid value of every field.
    let attributes = unsafe {
        if (x.window_attributes)(display, window, attributes.as_mut_ptr()) == 0 {
            return None;
        }
        attributes.assume_init()
    };
    // SAFETY: the visual and screen Xlib just answered with.
    let (visual, screen) = unsafe {
        (
            (x.visual_id)(attributes.visual),
            (x.screen_number)(attributes.screen),
        )
    };
    let mut count = 0;
    // SAFETY: a screen of this display and a writable count.
    let configs = unsafe { (glx.configs)(display, screen, &mut count) };
    if configs.is_null() {
        return None;
    }
    // SAFETY: `count` configurations, as GLX just reported.
    let found = unsafe { std::slice::from_raw_parts(configs, count.max(0) as usize) }
        .iter()
        .copied()
        .find(|&config| {
            let mut id = 0;
            // SAFETY: a configuration of this display and a writable int.
            let status = unsafe { (glx.config_attribute)(display, config, VISUAL_ID, &mut id) };
            status == 0 && id as c_ulong == visual
        });
    // SAFETY: the list GLX allocated; the configurations outlive it.
    unsafe { (x.free)(configs.cast()) };
    found
}

/// The X error the last creation raised, or 0.
static RAISED: AtomicU8 = AtomicU8::new(0);

unsafe extern "C" fn record(_display: Display, event: *mut ErrorEvent) -> c_int {
    // SAFETY: Xlib's event, live for the call.
    RAISED.store(unsafe { (*event).error_code }, Ordering::SeqCst);
    0
}

/// A context sharing every object with `share` that can be made current on
/// `window`, at `version`'s `(major, minor, profile mask)`.
pub(crate) fn create_shared(
    window: Window,
    share: GlContext,
    version: Option<(i32, i32, i32)>,
) -> Result<GlContext, String> {
    let (display, native) =
        video::host_x11_window(window).ok_or("this SDL window is not an X11 one")?;
    let x = xlib().ok_or("libX11 could not be loaded")?;
    let glx = glx().ok_or("this GLX has no GLX_ARB_create_context")?;
    let config = config_of(x, &glx, display, native)
        .ok_or("no GLX configuration has this window's visual")?;

    let mut attributes = Vec::new();
    if let Some((major, minor, profile)) = version {
        attributes.extend([CONTEXT_MAJOR_VERSION, major, CONTEXT_MINOR_VERSION, minor]);
        if profile != 0 {
            attributes.extend([CONTEXT_PROFILE_MASK, profile]);
        }
    }
    attributes.push(NONE);

    // A refusal is an X error, which exits the process unless it is handled,
    // and the handler is the process's.
    static HANDLER: Mutex<()> = Mutex::new(());
    let _guard = HANDLER.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: SDL's live display, a configuration of it, a context SDL made
    // and a terminated list. Synced so that only errors from here are caught.
    let context = unsafe {
        (x.sync)(display, 0);
        RAISED.store(0, Ordering::SeqCst);
        let previous = (x.set_error_handler)(Some(record));
        let context = (glx.create_context)(display, config, share, TRUE, attributes.as_ptr());
        (x.sync)(display, 0);
        (x.set_error_handler)(previous);
        context
    };
    if context.is_null() {
        let code = RAISED.load(Ordering::SeqCst);
        return Err(format!(
            "glXCreateContextAttribsARB failed with X error {code}"
        ));
    }
    Ok(context)
}
