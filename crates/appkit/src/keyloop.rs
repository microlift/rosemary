//! `NSWindow`'s way round the key view loop.

use foundation::geometry::{NSPoint, NSRect};
use objc::object::Id;
use objc::sel::Sel;

use crate::define::methods;

/// `NSSelectionDirection`: which way the loop is being followed while a view
/// is made first responder, and direct the rest of the time.
mod direction {
    pub const DIRECT: isize = 0;
    pub const NEXT: isize = 1;
    pub const PREVIOUS: isize = 2;
}

const DIRECTION: &str = "keyViewSelectionDirection";

unsafe extern "C" fn selection_direction(receiver: Id, _sel: Sel) -> isize {
    crate::props::integer(receiver, DIRECTION) as isize
}

fn ask(object: Id, selector: &str) -> Id {
    // SAFETY: each selector passed is `id (id, SEL)`.
    unsafe { objc::msg_send!(object, objc::sel::get(selector); Id) }
}

/// Make the view one step from `view` the first responder.
fn select(window: Id, view: Id, step: &str, direction: isize) {
    let target = match view.is_null() {
        true => std::ptr::null_mut(),
        false => ask(view, step),
    };
    if target.is_null() {
        return;
    }
    crate::props::set_integer_of(window, DIRECTION, direction as usize);
    // SAFETY: `-makeFirstResponder:` is `BOOL (id, SEL, id)`.
    unsafe {
        let sel = objc::sel::get("makeFirstResponder:");
        objc::msg_send!(window, sel, target => Id; u8);
    }
    crate::props::set_integer_of(window, DIRECTION, direction::DIRECT as usize);
}

/// The view the loop is followed from: the first responder when it is a view,
/// or a field's editor's field, and the window's initial one otherwise.
fn current(window: Id) -> Id {
    let responder = ask(window, "firstResponder");
    let view = objc::class::lookup(c"NSView").expect("declared in `classes`");
    // SAFETY: nil or a live responder.
    let is_view = unsafe { objc::object::class_of(responder) }
        .is_some_and(|class| class.chain().any(|c| std::ptr::eq(c, view)));
    match is_view {
        true => crate::text::owner_of_editor(responder).unwrap_or(responder),
        false => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn select_next(receiver: Id, _sel: Sel, _sender: Id) {
    let view = current(receiver);
    match view.is_null() {
        // SAFETY: `-makeFirstResponder:` is `BOOL (id, SEL, id)`.
        true => unsafe {
            let initial = ask(receiver, "initialFirstResponder");
            let sel = objc::sel::get("makeFirstResponder:");
            objc::msg_send!(receiver, sel, initial => Id; u8);
        },
        false => select(receiver, view, "nextValidKeyView", direction::NEXT),
    }
}

unsafe extern "C" fn select_previous(receiver: Id, _sel: Sel, _sender: Id) {
    let view = current(receiver);
    select(receiver, view, "previousValidKeyView", direction::PREVIOUS);
}

unsafe extern "C" fn select_following(receiver: Id, _sel: Sel, view: Id) {
    select(receiver, view, "nextValidKeyView", direction::NEXT);
}

unsafe extern "C" fn select_preceding(receiver: Id, _sel: Sel, view: Id) {
    select(receiver, view, "previousValidKeyView", direction::PREVIOUS);
}

/// `-animationResizeTime:`: how long a resize to `frame` is animated for.
///
/// Nothing: `-setFrame:display:animate:` sets the frame at once here.
unsafe extern "C" fn resize_time(_receiver: Id, _sel: Sel, _frame: NSRect) -> f64 {
    0.0
}

/// `-isZoomable`: a window that can be resized has a zoom button.
unsafe extern "C" fn is_zoomable(receiver: Id, _sel: Sel) -> u8 {
    const RESIZABLE: usize = 1 << 3;
    // SAFETY: `-styleMask` is `NSUInteger (id, SEL)`.
    let style = unsafe { objc::msg_send!(receiver, objc::sel::get("styleMask"); usize) };
    u8::from(style & RESIZABLE != 0)
}

/// `-contentViewController`, the one [`set_content_view_controller`] kept.
unsafe extern "C" fn set_content_view_controller(receiver: Id, sel: Sel, controller: Id) {
    // SAFETY: the property's own setter, and `id (id, SEL)` and
    // `void (id, SEL, id)` on a controller and a window.
    unsafe {
        crate::props::set_retained(receiver, sel, controller);
        if !controller.is_null() {
            let view = ask(controller, "view");
            objc::msg_send!(receiver, objc::sel::get("setContentView:"), view => Id; ());
        }
    }
}

/// How far each cascaded window is from the last, right and down: a titlebar's
/// height.
const CASCADE: f64 = 29.0;

/// `-cascadeTopLeftFromPoint:`: put the window's top left at `point` and answer
/// where the next one goes. A zero point leaves the window where it is.
unsafe extern "C" fn cascade(receiver: Id, _sel: Sel, point: NSPoint) -> NSPoint {
    if point.x != 0.0 || point.y != 0.0 {
        // SAFETY: `-setFrameTopLeftPoint:` is `void (id, SEL, NSPoint)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, NSPoint) = std::mem::transmute(objc::msg::entry());
            f(receiver, objc::sel::get("setFrameTopLeftPoint:"), point);
        }
    }
    // SAFETY: `-frame` is `NSRect (id, SEL)`.
    let frame: NSRect = unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> NSRect =
            std::mem::transmute(objc::msg::entry_stret());
        f(receiver, objc::sel::get("frame"))
    };
    NSPoint {
        x: frame.origin.x + CASCADE,
        y: frame.origin.y + frame.size.height - CASCADE,
    }
}

pub(crate) fn install() {
    let window = objc::class::lookup(c"NSWindow").expect("declared before its methods");
    methods!(window, {
        "keyViewSelectionDirection" => selection_direction, c"Q16@0:8";
        "selectNextKeyView:" => select_next, c"v24@0:8@16";
        "selectPreviousKeyView:" => select_previous, c"v24@0:8@16";
        "selectKeyViewFollowingView:" => select_following, c"v24@0:8@16";
        "selectKeyViewPrecedingView:" => select_preceding, c"v24@0:8@16";
        "animationResizeTime:" => resize_time, c"d48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
        "isZoomable" => is_zoomable, c"c16@0:8";
        "contentViewController" => crate::props::get_object, c"@16@0:8";
        "setContentViewController:" => set_content_view_controller, c"v24@0:8@16";
        "cascadeTopLeftFromPoint:" => cascade, c"{CGPoint=dd}32@0:8{CGPoint=dd}16";
    });
}
