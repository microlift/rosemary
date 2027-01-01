//! The host's web views, each shown over the guest's window where the guest's
//! own view is, and sharing the keyboard with it.

use std::cell::RefCell;
use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use foundation::geometry::{NSPoint, NSRect, NSSize};
use objc::object::Id;
use objc::sel::Sel;

use super::host::{self, HostId, HostSel, Retained, host_send};
use super::{call, data_store, proxy, value};
use crate::guest::{responds, string, warn_once};
use crate::send;

/// A web view of the guest's and the host's view it stands for, which the
/// proxy's entry keeps alive until [`forget`].
struct View {
    guest: usize,
    host: usize,
}

thread_local! {
    /// The main thread's: views belong to it in both runtimes.
    static VIEWS: RefCell<Vec<View>> = const { RefCell::new(Vec::new()) };
}

fn host_view_of(guest: Id) -> Option<HostId> {
    VIEWS.with_borrow(|views| {
        views
            .iter()
            .find(|view| view.guest == guest as usize)
            .map(|view| view.host as HostId)
    })
}

/// `-[NSView initWithFrame:]`, past any class that forwards.
///
/// # Safety
///
/// `object` must be a newly allocated view.
pub unsafe fn init_guest_view(object: Id, frame: NSRect) -> Id {
    let selector = objc::sel::get("initWithFrame:");
    let method = objc::class::lookup(c"NSView")
        .and_then(|view| view.method(selector))
        .expect("AppKit registers NSView");
    // SAFETY: `-initWithFrame:` is `id (id, SEL, NSRect)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, NSRect) -> Id =
            std::mem::transmute(method.implementation());
        f(object, selector, frame)
    }
}

/// Stand `object`, an initialized view, for the host view `make` returns a
/// reference to.
fn attach(object: Id, class: &CStr, make: impl FnOnce() -> HostId) -> Id {
    if object.is_null() {
        return object;
    }
    if !host::is_main_thread() {
        warn_once("a web view was not made: it was asked for off the main thread");
        objc::arc::release(object);
        return std::ptr::null_mut();
    }
    // SDL's `NSApplication` subclass has to be the one the host's shared
    // application is made from, and a web view makes it.
    sdl3::video::init_video();
    let _pool = host::Pool::new();
    let view = Retained::owned(make());
    let host = view.get();
    if host.is_null() {
        objc::arc::release(object);
        return std::ptr::null_mut();
    }
    proxy::adopt(object, view);
    observe(host, class);
    VIEWS.with_borrow_mut(|views| {
        views.push(View {
            guest: object as usize,
            host: host as usize,
        });
    });
    appkit::event::add_pump_hook(turn);
    object
}

/// Attach a `WKWebView`, with the default configuration for nil.
fn attach_web_view(object: Id, configuration: Id) -> Id {
    attach(object, c"WKWebView", || {
        // SAFETY: the host's own classes, and its designated initializer.
        unsafe {
            let configuration = proxy::host_of(configuration).unwrap_or_else(|| {
                let class = host::class(c"WKWebViewConfiguration");
                let made = host::autorelease(host_send!(class, c"new"; HostId));
                data_store::use_in(made);
                made
            });
            let view = host_send!(host::class(c"WKWebView"), c"alloc"; HostId);
            host_send!(view, c"initWithFrame:configuration:",
                appkit::view::bounds_of(object) => NSRect, configuration => HostId; HostId)
        }
    })
}

/// Attach a WebKit1 `WebView`.
fn attach_legacy(object: Id, frame_name: Id, group_name: Id) -> Id {
    attach(object, c"WebView", || {
        let text = |name: Id| value::to_host(name).unwrap_or(std::ptr::null_mut());
        // SAFETY: as above.
        unsafe {
            let view = host_send!(host::class(c"WebView"), c"alloc"; HostId);
            host_send!(view, c"initWithFrame:frameName:groupName:",
                appkit::view::bounds_of(object) => NSRect,
                text(frame_name) => HostId, text(group_name) => HostId; HostId)
        }
    })
}

unsafe extern "C" fn init_with_configuration(
    receiver: Id,
    _sel: Sel,
    frame: NSRect,
    configuration: Id,
) -> Id {
    // SAFETY: the view being initialized.
    attach_web_view(unsafe { init_guest_view(receiver, frame) }, configuration)
}

unsafe extern "C" fn init_with_frame(receiver: Id, _sel: Sel, frame: NSRect) -> Id {
    // SAFETY: as above.
    attach_web_view(
        unsafe { init_guest_view(receiver, frame) },
        std::ptr::null_mut(),
    )
}

// FIXME (ACCURACY): the configuration an archive holds is not read, so a view
// from a nib has the default one.
unsafe extern "C" fn init_with_coder(receiver: Id, selector: Sel, coder: Id) -> Id {
    let Some(method) = proxy::inherited(receiver, selector) else {
        return receiver;
    };
    // SAFETY: `NSView`'s `-initWithCoder:`, which is `id (id, SEL, id)`.
    let (object, class) = unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id) -> Id = std::mem::transmute(method);
        let object = f(receiver, selector, coder);
        if object.is_null() {
            return object;
        }
        (object, objc::object::class_of(object))
    };
    let none = std::ptr::null_mut();
    match class.is_some_and(|class| class.chain().any(|class| class.name_str() == "WebView")) {
        true => attach_legacy(object, none, none),
        false => attach_web_view(object, none),
    }
}

unsafe extern "C" fn init_legacy(
    receiver: Id,
    _sel: Sel,
    frame: NSRect,
    frame_name: Id,
    group_name: Id,
) -> Id {
    // SAFETY: the view being initialized.
    let object = unsafe { init_guest_view(receiver, frame) };
    attach_legacy(object, frame_name, group_name)
}

unsafe extern "C" fn init_legacy_with_frame(receiver: Id, sel: Sel, frame: NSRect) -> Id {
    let none = std::ptr::null_mut();
    // SAFETY: as the designated initializer's own caller.
    unsafe { init_legacy(receiver, sel, frame, none, none) }
}

/// Take a view the guest is deallocating off the screen.
pub fn forget(guest: Id) {
    let Some(host) = host_view_of(guest) else {
        return;
    };
    VIEWS.with_borrow_mut(|views| views.retain(|view| view.guest != guest as usize));
    let _pool = host::Pool::new();
    // SAFETY: the host view, which the proxy still holds.
    unsafe {
        stop_observing(host);
        give_up_focus(host);
        host_send!(host, c"removeFromSuperview"; ());
    }
}

// -- Each turn of the event loop ---------------------------------------------

/// How many of the host's run loop sources one turn services, so that a busy
/// page cannot keep the guest's own loop from turning.
const SOURCES_PER_TURN: usize = 64;

/// `kCFRunLoopRunHandledSource`.
const HANDLED_SOURCE: i32 = 4;

fn turn() {
    if !host::is_main_thread() || VIEWS.with_borrow(Vec::is_empty) {
        return;
    }
    let _pool = host::Pool::new();
    service();
    // Guest code may have run, and made or freed a view.
    let views: Vec<(Id, HostId)> = VIEWS.with_borrow(|views| {
        views
            .iter()
            .map(|view| (view.guest as Id, view.host as HostId))
            .collect()
    });
    for (guest, host) in views {
        if host_view_of(guest) == Some(host) {
            place(guest, host);
            follow_focus(guest, host);
        }
    }
}

/// Run what WebKit's other processes have sent, which arrives on the main run
/// loop. SDL's pump turns it too, but only for as long as events are waiting.
fn service() {
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "kCFRunLoopDefaultMode"]
        static DEFAULT_MODE: *const c_void;
        #[link_name = "CFRunLoopRunInMode"]
        fn run_loop_run(mode: *const c_void, seconds: f64, after_one: bool) -> i32;
    }
    for _ in 0..SOURCES_PER_TURN {
        // SAFETY: this thread's loop, in the mode every loop has.
        if unsafe { run_loop_run(DEFAULT_MODE, 0.0, true) } != HANDLED_SOURCE {
            break;
        }
    }
}

/// `NSWindowAbove`.
const ABOVE: isize = 1;

/// Put the host's view where the guest's is.
// FIXME (ACCURACY): the host's view is above everything the guest draws in the
// window and is not clipped to the guest view's ancestors, and where the guest's
// windows are not the host's, as on a virtual desktop, it is not shown.
fn place(guest: Id, host: HostId) {
    // SAFETY: two live views, and the window of each.
    unsafe {
        let frame = appkit::view::presentation_frame(guest);
        let content = frame
            .as_ref()
            .and_then(|frame| sdl3::video::cocoa_window(frame.window))
            .map(|window| host_send!(window.cast(), c"contentView"; HostId))
            .filter(|content| !content.is_null());
        let size = appkit::view::bounds_of(guest).size;
        let (Some(frame), Some(content)) = (frame, content) else {
            if !host_send!(host, c"superview"; HostId).is_null() {
                host_send!(host, c"removeFromSuperview"; ());
            }
            resize(host, size);
            return;
        };
        let parent = host_send!(host, c"superview"; HostId);
        let siblings = host_send!(content, c"subviews"; HostId);
        let top = host_send!(siblings, c"lastObject"; HostId);
        if parent != content || !is_host_view(top) {
            host_send!(content, c"addSubview:positioned:relativeTo:", host => HostId,
                ABOVE => isize, std::ptr::null_mut() => HostId; ());
        }
        let density = f64::from(sdl3::video::window_pixel_density(frame.window)).max(1.0);
        let points = |pixels: f64| pixels / density;
        // A view of no size is given the whole window's frame, for layers.
        let empty = size.width <= 0.0 || size.height <= 0.0;
        let height = points(f64::from(frame.height));
        let top = points(f64::from(frame.y));
        let y = match host_send!(content, c"isFlipped"; bool) {
            true => top,
            false => points(f64::from(frame.window_height)) - top - height,
        };
        let wanted = NSRect {
            origin: NSPoint {
                x: points(f64::from(frame.x)),
                y,
            },
            size: NSSize {
                width: points(f64::from(frame.width)),
                height,
            },
        };
        if !empty && frame_of(host) != wanted {
            host_send!(host, c"setFrame:", wanted => NSRect; ());
        }
        let hidden = empty || appkit::view::is_hidden_or_has_hidden_ancestor(guest);
        if host_send!(host, c"isHidden"; bool) != hidden {
            host_send!(host, c"setHidden:", hidden => bool; ());
        }
    }
}

fn is_host_view(view: HostId) -> bool {
    VIEWS.with_borrow(|views| views.iter().any(|known| known.host == view as usize))
}

/// A host view's `-frame`, called directly: where a structure this large is
/// returned through memory, `objc_msgSend` is not the function to send with.
unsafe fn frame_of(view: HostId) -> NSRect {
    let selector = host::selector(c"frame");
    // SAFETY: a live view, whose `-frame` is `NSRect (id, SEL)`.
    unsafe {
        let method = host::instance_method(host::class_of(view), selector);
        let f: unsafe extern "C" fn(HostId, HostSel) -> NSRect =
            std::mem::transmute(host::implementation(method));
        f(view, selector)
    }
}

/// Keep a view in no window the size the guest gave it, which its page reads.
unsafe fn resize(host: HostId, size: NSSize) {
    // SAFETY: a live view.
    unsafe {
        if frame_of(host).size != size {
            host_send!(host, c"setFrameSize:", size => NSSize; ());
        }
    }
}

// -- The keyboard ------------------------------------------------------------

/// Whether the host's window sends keys to `host` or a view inside it.
unsafe fn has_focus(host: HostId) -> bool {
    // SAFETY: a live view, and its window's first responder.
    unsafe {
        let window = host_send!(host, c"window"; HostId);
        let responder = host_send!(window, c"firstResponder"; HostId);
        host::is_kind(responder, c"NSView")
            && host_send!(responder, c"isDescendantOf:", host => HostId; bool)
    }
}

unsafe fn give_up_focus(host: HostId) {
    // SAFETY: a live view.
    unsafe {
        if has_focus(host) {
            let window = host_send!(host, c"window"; HostId);
            let content = host_send!(window, c"contentView"; HostId);
            host_send!(window, c"makeFirstResponder:", content => HostId; bool);
        }
    }
}

/// A click reaches the host's view directly, and takes the keyboard there; the
/// guest's window has to agree.
fn follow_focus(guest: Id, host: HostId) {
    // SAFETY: two live views; each message is its window's own.
    unsafe {
        if !has_focus(host) {
            return;
        }
        let window = appkit::view::window_of(guest);
        if !window.is_null() && appkit::window::first_responder_of(window) != guest {
            call::in_guest(|| send!(window, "makeFirstResponder:", guest => Id; u8));
        }
    }
}

unsafe extern "C" fn yes(_receiver: Id, _sel: Sel) -> u8 {
    1
}

unsafe extern "C" fn become_first_responder(receiver: Id, _sel: Sel) -> u8 {
    if let Some(host) = host_view_of(receiver) {
        let _pool = host::Pool::new();
        // SAFETY: a live view.
        unsafe {
            // Made so in the same turn it was added to its window, as often as
            // not, which is before the host's view is in the host's.
            place(receiver, host);
            let window = host_send!(host, c"window"; HostId);
            if !window.is_null() && !has_focus(host) {
                host_send!(window, c"makeFirstResponder:", host => HostId; bool);
            }
        }
    }
    1
}

unsafe extern "C" fn resign_first_responder(receiver: Id, _sel: Sel) -> u8 {
    if let Some(host) = host_view_of(receiver) {
        let _pool = host::Pool::new();
        // SAFETY: a live view.
        unsafe { give_up_focus(host) };
    }
    1
}

/// An event the host's view was sent by the host's own window.
unsafe extern "C" fn delivered(_receiver: Id, _sel: Sel, _event: Id) {}

unsafe extern "C" fn not_a_key_equivalent(_receiver: Id, _sel: Sel, _event: Id) -> u8 {
    0
}

fn send_undo_manager(receiver: Id, selector: &CStr) {
    let Some(host) = host_view_of(receiver) else {
        return;
    };
    let _pool = host::Pool::new();
    // SAFETY: a live view, whose undo manager is nil out of a window.
    unsafe {
        let manager = host_send!(host, c"undoManager"; HostId);
        host_send!(manager, c"performSelector:", host::selector(selector) => HostSel; HostId);
    }
}

unsafe extern "C" fn undo(receiver: Id, _sel: Sel, _sender: Id) {
    send_undo_manager(receiver, c"undo");
}

unsafe extern "C" fn redo(receiver: Id, _sel: Sel, _sender: Id) {
    send_undo_manager(receiver, c"redo");
}

// -- Observation -------------------------------------------------------------

/// What `WKWebView` documents as observable.
const OBSERVED: &[&CStr] = &[
    c"title",
    c"URL",
    c"loading",
    c"estimatedProgress",
    c"hasOnlySecureContent",
    c"canGoBack",
    c"canGoForward",
    c"themeColor",
    c"underPageBackgroundColor",
    c"fullscreenState",
];

/// What `WebView` posts, with itself as the object.
pub const NOTIFICATIONS: &[&str] = &[
    "WebViewProgressStartedNotification",
    "WebViewProgressEstimateChangedNotification",
    "WebViewProgressFinishedNotification",
    "WebViewDidBeginEditingNotification",
    "WebViewDidChangeNotification",
    "WebViewDidEndEditingNotification",
    "WebViewDidChangeTypingStyleNotification",
    "WebViewDidChangeSelectionNotification",
];

/// `NSKeyValueObservingOptionPrior`: a notification before the change as well.
const PRIOR: usize = 8;

/// The one object that watches the host's views.
fn observer() -> HostId {
    static OBSERVER: OnceLock<usize> = OnceLock::new();
    *OBSERVER.get_or_init(|| {
        // SAFETY: a new class of `NSObject`'s, with methods of the prototypes
        // their encodings give.
        unsafe {
            let class =
                host::allocate_class(host::class(c"NSObject"), c"RosemaryWebObserver".as_ptr(), 0);
            host::add_method(
                class,
                host::selector(c"observeValueForKeyPath:ofObject:change:context:"),
                value_changed as *const c_void,
                c"v@:@@@^v".as_ptr(),
            );
            host::add_method(
                class,
                host::selector(c"posted:"),
                posted as *const c_void,
                c"v@:@".as_ptr(),
            );
            host::register_class(class);
            host_send!(class, c"new"; HostId) as usize
        }
    }) as HostId
}

fn observe(host: HostId, class: &CStr) {
    // SAFETY: a live view, and an observer that is never freed.
    unsafe {
        if class == c"WebView" {
            let center = host_send!(host::class(c"NSNotificationCenter"),
                c"defaultCenter"; HostId);
            for name in NOTIFICATIONS {
                let Some(name) = value::host_constant(name) else {
                    continue;
                };
                host_send!(center, c"addObserver:selector:name:object:",
                    observer() => HostId, host::selector(c"posted:") => HostSel,
                    value::host_string(&name) => HostId, host => HostId; ());
            }
            return;
        }
        for key in OBSERVED {
            host_send!(host, c"addObserver:forKeyPath:options:context:",
                observer() => HostId,
                value::host_string(&key.to_string_lossy()) => HostId,
                PRIOR => usize, std::ptr::null_mut() => *mut c_void; ());
        }
    }
}

unsafe fn stop_observing(host: HostId) {
    // SAFETY: a view `observe` was given.
    unsafe {
        if host::is_kind(host, c"WebView") {
            let center = host_send!(host::class(c"NSNotificationCenter"),
                c"defaultCenter"; HostId);
            host_send!(center, c"removeObserver:name:object:", observer() => HostId,
                std::ptr::null_mut() => HostId, host => HostId; ());
            return;
        }
        for key in OBSERVED {
            host_send!(host, c"removeObserver:forKeyPath:", observer() => HostId,
                value::host_string(&key.to_string_lossy()) => HostId; ());
        }
    }
}

extern "C" fn value_changed(
    _observer: HostId,
    _sel: HostSel,
    key: HostId,
    host: HostId,
    change: HostId,
    _context: *mut c_void,
) {
    let key = value::host_text(key);
    // SAFETY: the change's dictionary, whose key is `NSString`'s text.
    let before = unsafe {
        let prior = value::host_string("notificationIsPrior");
        !host_send!(change, c"objectForKey:", prior => HostId; HostId).is_null()
    };
    call::in_guest(|| {
        let Some(Ok(guest)) = proxy::guest_for(host) else {
            return;
        };
        let key = string(&key);
        // SAFETY: a live object; both are `void (id, SEL, NSString *)`.
        unsafe {
            match before {
                true => send!(guest, "willChangeValueForKey:", key => Id; ()),
                false => send!(guest, "didChangeValueForKey:", key => Id; ()),
            }
        }
    });
}

extern "C" fn posted(_observer: HostId, _sel: HostSel, notification: HostId) {
    // SAFETY: a notification of the host's.
    let (name, object) = unsafe {
        (
            value::host_text(host_send!(notification, c"name"; HostId)),
            host_send!(notification, c"object"; HostId),
        )
    };
    call::in_guest(|| {
        let Some(Ok(guest)) = proxy::guest_for(object) else {
            return;
        };
        let center = objc::class::lookup(c"NSNotificationCenter").expect("Foundation's");
        // SAFETY: the default center, sent a message of its own.
        unsafe {
            let center = send!(objc::class::ptr(center) as Id, "defaultCenter"; Id);
            if responds(center, "postNotificationName:object:") {
                send!(center, "postNotificationName:object:",
                    string(&name) => Id, guest => Id; ());
            }
        }
    });
}

pub fn install() {
    for name in [c"WKWebView", c"WebView"] {
        let class = objc::class::lookup(name).expect("registered by `proxy`");
        crate::methods!(class, {
            "initWithCoder:" => init_with_coder, c"@24@0:8@16";
            "acceptsFirstResponder" => yes, c"c16@0:8";
            "becomeFirstResponder" => become_first_responder, c"c16@0:8";
            "resignFirstResponder" => resign_first_responder, c"c16@0:8";
            "isFlipped" => yes, c"c16@0:8";
            "performKeyEquivalent:" => not_a_key_equivalent, c"c24@0:8@16";
            "undo:" => undo, c"v24@0:8@16";
            "redo:" => redo, c"v24@0:8@16";
        });
        for event in [
            "mouseDown:",
            "mouseUp:",
            "mouseMoved:",
            "mouseDragged:",
            "rightMouseDown:",
            "rightMouseUp:",
            "rightMouseDragged:",
            "otherMouseDown:",
            "otherMouseUp:",
            "otherMouseDragged:",
            "scrollWheel:",
            "keyDown:",
            "keyUp:",
            "flagsChanged:",
        ] {
            class.replace_method(
                objc::sel::get(event),
                delivered as *const c_void,
                c"v24@0:8@16",
            );
        }
    }
    let web_view = objc::class::lookup(c"WKWebView").expect("registered by `proxy`");
    crate::methods!(web_view, {
        "initWithFrame:configuration:" => init_with_configuration, c"@56@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16@48";
        "initWithFrame:" => init_with_frame, c"@48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
    });
    let legacy = objc::class::lookup(c"WebView").expect("registered by `proxy`");
    crate::methods!(legacy, {
        "initWithFrame:frameName:groupName:" => init_legacy, c"@64@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16@48@56";
        "initWithFrame:" => init_legacy_with_frame, c"@48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
    });
}
