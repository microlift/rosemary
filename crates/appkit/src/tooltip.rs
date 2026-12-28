//! `NSView`'s tooltips: the rectangles that have one, and the small window that
//! shows its text once the pointer has rested in one.

use std::cell::Cell;
use std::ffi::c_void;

use foundation::geometry::{NSPoint, NSRect, NSSize};
use objc::object::Id;
use objc::sel::Sel;

use crate::define::methods;

/// How long the pointer rests before a tooltip shows: the default of
/// `NSInitialToolTipDelay`.
const DELAY: f64 = 1.5;
/// How long one stays up with the pointer still in its rectangle.
const LIFETIME: f64 = 10.0;
/// A tooltip's distance below the pointer's hot spot, clear of the arrow.
const BELOW_POINTER: f64 = 20.0;
/// The space around the text.
const MARGIN: NSSize = NSSize {
    width: 6.0,
    height: 3.0,
};

/// One rectangle's tooltip: the tracking rectangle's owner, so `-mouseEntered:`
/// and `-mouseExited:` come here.
#[repr(C)]
struct ToolTip {
    isa: *const objc::class::Class,
    /// Weak: a tooltip waiting to show does not keep its view.
    view: Id,
    /// Who is asked for the text. Not retained, as AppKit's is not.
    owner: Id,
    data: *mut c_void,
    /// What `-addTrackingRect:...` answered.
    tag: isize,
}

pub const INSTANCE_SIZE: usize = size_of::<ToolTip>();

/// The key a view keeps its array of [`ToolTip`]s under.
static TIPS: u8 = 0;
/// The key a view keeps the tag of its `-setToolTip:` rectangle under.
static WHOLE: u8 = 0;

fn key(of: &'static u8) -> *const c_void {
    of as *const u8 as *const c_void
}

thread_local! {
    /// The tooltip on screen or waiting to be, for the main thread's use.
    static CURRENT: Cell<Id> = const { Cell::new(std::ptr::null_mut()) };
    static WINDOW: std::cell::OnceCell<(Id, Id)> = const { std::cell::OnceCell::new() };
}

fn tip_of<'a>(object: Id) -> &'a mut ToolTip {
    // SAFETY: an `NSToolTip`, which only this module makes and sends messages.
    unsafe { &mut *(object as *mut ToolTip) }
}

fn send(object: Id, selector: &str, argument: Id) {
    // SAFETY: each selector passed is `void (id, SEL, id)`.
    unsafe { objc::msg_send!(object, objc::sel::get(selector), argument => Id; ()) };
}

/// `-addToolTipRect:owner:userData:`.
unsafe extern "C" fn add(
    receiver: Id,
    _sel: Sel,
    rect: NSRect,
    owner: Id,
    data: *mut c_void,
) -> isize {
    let class = objc::class::lookup(c"NSToolTip").expect("declared in `classes`");
    let object = objc::object::create_instance(class, 0);
    let tip = tip_of(object);
    objc::arc::init_weak(&mut tip.view, receiver);
    tip.owner = owner;
    tip.data = data;
    // SAFETY: `-addTrackingRect:owner:userData:assumeInside:` is
    // `NSInteger (id, SEL, NSRect, id, void *, BOOL)`. Sent, not called: a view
    // that makes its own tooltip events overrides it to learn the owner.
    tip.tag = unsafe {
        let f: unsafe extern "C" fn(Id, Sel, NSRect, Id, *mut c_void, u8) -> isize =
            std::mem::transmute(objc::msg::entry());
        let sel = objc::sel::get("addTrackingRect:owner:userData:assumeInside:");
        f(receiver, sel, rect, object, data, 0)
    };
    let mut tips = tips(receiver);
    tips.push(object);
    set_tips(receiver, &tips);
    objc::arc::release(object);
    object as isize
}

fn tips(view: Id) -> Vec<Id> {
    crate::collection::elements(objc::arc::associated(view, key(&TIPS)))
}

fn set_tips(view: Id, tips: &[Id]) {
    let array = match tips.is_empty() {
        true => std::ptr::null_mut(),
        false => crate::collection::array(tips),
    };
    objc::arc::set_associated(view, key(&TIPS), array);
}

fn remove_one(view: Id, object: Id) {
    if CURRENT.get() == object {
        dismiss();
    }
    let tip = tip_of(object);
    tip.owner = std::ptr::null_mut();
    // SAFETY: `-removeTrackingRect:` is `void (id, SEL, NSInteger)`.
    unsafe {
        objc::msg_send!(view, objc::sel::get("removeTrackingRect:"), tip.tag => isize; ());
    }
}

/// `-removeToolTip:`.
unsafe extern "C" fn remove(receiver: Id, _sel: Sel, tag: isize) {
    let mut tips = tips(receiver);
    if let Some(at) = tips.iter().position(|tip| *tip as isize == tag) {
        remove_one(receiver, tips.remove(at));
        set_tips(receiver, &tips);
    }
}

/// `-removeAllToolTips`.
unsafe extern "C" fn remove_all(receiver: Id, _sel: Sel) {
    for tip in tips(receiver) {
        remove_one(receiver, tip);
    }
    set_tips(receiver, &[]);
}

/// `-setToolTip:`: one tooltip over the whole view.
unsafe extern "C" fn set_tool_tip(receiver: Id, sel: Sel, text: Id) {
    // SAFETY: the property's own setter; the text is an NSString or nil.
    unsafe { crate::props::set_copied(receiver, sel, text) };
    let old = objc::arc::associated(receiver, key(&WHOLE)) as isize;
    if (old != 0) == !text.is_null() {
        return;
    }
    let tag = match text.is_null() {
        true => {
            // SAFETY: a tag [`add`] answered for this view.
            unsafe { remove(receiver, sel, old) };
            0
        }
        // Larger than any view, so that it covers this one as it is resized;
        // a tracking rectangle is clipped to its view.
        // SAFETY: a live view; asking the view itself answers the property.
        false => unsafe {
            const FAR: f64 = 1e5;
            let everywhere = NSRect {
                origin: NSPoint { x: -FAR, y: -FAR },
                size: NSSize {
                    width: 2.0 * FAR,
                    height: 2.0 * FAR,
                },
            };
            add(receiver, sel, everywhere, receiver, std::ptr::null_mut())
        },
    };
    objc::arc::set_associated_word(receiver, key(&WHOLE), tag as usize);
}

/// The text of `tip` for the pointer at `point` in `view`'s coordinates.
fn text(object: Id, view: Id, point: NSPoint) -> Id {
    let tip = tip_of(object);
    if tip.owner.is_null() {
        return std::ptr::null_mut();
    }
    let sel = objc::sel::get("view:stringForToolTip:point:userData:");
    // SAFETY: the owner is live until its rectangle is removed, by the method's
    // contract; the selector is
    // `NSString *(id, SEL, NSView *, NSToolTipTag, NSPoint, void *)`.
    unsafe {
        if objc::object::class_of(tip.owner).is_some_and(|class| class.method(sel).is_some()) {
            let f: unsafe extern "C" fn(Id, Sel, Id, isize, NSPoint, *mut c_void) -> Id =
                std::mem::transmute(objc::msg::entry());
            return f(tip.owner, sel, view, object as isize, point, tip.data);
        }
        match tip.owner == view {
            true => objc::msg_send!(view, objc::sel::get("toolTip"); Id),
            // Any other owner's description is its text.
            false => objc::msg_send!(tip.owner, objc::sel::get("description"); Id),
        }
    }
}

/// Send the current tooltip `selector` after `delay`.
fn later(object: Id, selector: &str, delay: f64) {
    // SAFETY: `-performSelector:withObject:afterDelay:` is
    // `void (id, SEL, SEL, id, NSTimeInterval)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Sel, Id, f64) =
            std::mem::transmute(objc::msg::entry());
        let perform = objc::sel::get("performSelector:withObject:afterDelay:");
        let nil = std::ptr::null_mut();
        f(object, perform, objc::sel::get(selector), nil, delay);
    }
}

/// Take down the tooltip on screen and forget the one waiting.
pub(crate) fn dismiss() {
    let object = CURRENT.replace(std::ptr::null_mut());
    if object.is_null() {
        return;
    }
    let class = objc::class::lookup(c"NSToolTip").expect("declared in `classes`");
    send(
        class as *const objc::class::Class as Id,
        "cancelPreviousPerformRequestsWithTarget:",
        object,
    );
    if let Some((window, _)) = WINDOW.with(|made| made.get().copied()) {
        send(window, "orderOut:", std::ptr::null_mut());
    }
}

unsafe extern "C" fn mouse_entered(receiver: Id, _sel: Sel, _event: Id) {
    dismiss();
    CURRENT.set(receiver);
    later(receiver, "_show", DELAY);
}

unsafe extern "C" fn mouse_exited(receiver: Id, _sel: Sel, _event: Id) {
    if CURRENT.get() == receiver {
        dismiss();
    }
}

unsafe extern "C" fn hide(_receiver: Id, _sel: Sel) {
    dismiss();
}

/// The one window and label every tooltip shows in.
fn window() -> (Id, Id) {
    WINDOW.with(|made| {
        *made.get_or_init(|| {
            let label = objc::object::create_instance(
                objc::class::lookup(c"NSTextField").expect("declared in `classes`"),
                0,
            );
            let window = crate::window::make_overlay(NSRect::default());
            // SAFETY: `+toolTipsFontOfSize:` is `id (id, SEL, CGFloat)`, and the
            // setters take the types given.
            unsafe {
                let label = objc::msg_send!(label, objc::sel::get("init"); Id);
                for flag in [
                    "setEditable:",
                    "setSelectable:",
                    "setBezeled:",
                    "setBordered:",
                ] {
                    objc::msg_send!(label, objc::sel::get(flag), 0u8 => u8; ());
                }
                let font = objc::class::lookup(c"NSFont").expect("declared in `classes`");
                let font = objc::msg_send!(
                    font as *const objc::class::Class as Id,
                    objc::sel::get("toolTipsFontOfSize:"),
                    0.0 => f64; Id
                );
                send(label, "setFont:", font);
                let color = objc::class::lookup(c"NSColor").expect("declared in `classes`");
                let color = color as *const objc::class::Class as Id;
                let color = objc::msg_send!(color, objc::sel::get("windowBackgroundColor"); Id);
                send(label, "setBackgroundColor:", color);
                objc::msg_send!(label, objc::sel::get("setDrawsBackground:"), 1u8 => u8; ());
                send(window, "setContentView:", label);
                (window, label)
            }
        })
    })
}

/// Show the receiver's text below the pointer.
unsafe extern "C" fn show(receiver: Id, _sel: Sel) {
    let view = objc::arc::autorelease(objc::arc::load_weak_retained(&mut tip_of(receiver).view));
    if CURRENT.get() != receiver || view.is_null() {
        return;
    }
    // SAFETY: a live view.
    let host = unsafe { crate::view::window_of(view) };
    if host.is_null() {
        return;
    }
    let pointer = crate::window::pointer_location(host);
    let text = text(
        receiver,
        view,
        crate::view::point_from_window(view, pointer),
    );
    // SAFETY: an NSString or nil.
    if text.is_null() || unsafe { foundation::string::bytes(text) }.is_empty() {
        return;
    }
    let (window, label) = window();
    send(label, "setStringValue:", text);
    // SAFETY: `-intrinsicContentSize` is `NSSize (id, SEL)`.
    let size: NSSize = unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> NSSize =
            std::mem::transmute(objc::msg::entry_returning::<NSSize>());
        f(label, objc::sel::get("intrinsicContentSize"))
    };
    let size = NSSize {
        width: (size.width + 2.0 * MARGIN.width).ceil(),
        height: (size.height + 2.0 * MARGIN.height).ceil(),
    };
    let at = crate::window::point_to_screen(host, pointer);
    let frame = NSRect {
        origin: NSPoint {
            x: at.x,
            y: at.y - BELOW_POINTER - size.height,
        },
        size,
    };
    // SAFETY: `-setFrame:display:` is `void (id, SEL, NSRect, BOOL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, NSRect, u8) = std::mem::transmute(objc::msg::entry());
        f(window, objc::sel::get("setFrame:display:"), frame, 1);
    }
    send(window, "orderFront:", std::ptr::null_mut());
    later(receiver, "_hide", LIFETIME);
}

unsafe extern "C" fn dealloc(receiver: Id, _sel: Sel) {
    objc::arc::destroy_weak(&mut tip_of(receiver).view);
    objc::arc::finalize(receiver);
}

pub(crate) fn install() {
    let view = objc::class::lookup(c"NSView").expect("declared before its methods");
    methods!(view, {
        "toolTip" => crate::props::get_object, c"@16@0:8";
        "setToolTip:" => set_tool_tip, c"v24@0:8@16";
        "addToolTipRect:owner:userData:" => add,
            c"q64@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16@48^v56";
        "removeToolTip:" => remove, c"v24@0:8q16";
        "removeAllToolTips" => remove_all, c"v16@0:8";
    });
    let tip = objc::class::lookup(c"NSToolTip").expect("declared before its methods");
    methods!(tip, {
        "mouseEntered:" => mouse_entered, c"v24@0:8@16";
        "mouseExited:" => mouse_exited, c"v24@0:8@16";
        "_show" => show, c"v16@0:8";
        "_hide" => hide, c"v16@0:8";
        "dealloc" => dealloc, c"v16@0:8";
    });
}
