//! The C half of `NSAccessibility`.
//!
//! No assistive technology connects to a guest here, so posting a
//! notification reaches nobody - which is what it does on a Mac with none
//! running. The functions that answer questions answer them from the element.
#![allow(non_snake_case)]

use foundation::geometry::NSRect;
use objc::object::Id;
use objc::sel::Sel;

fn responds(receiver: Id, selector: Sel) -> bool {
    // SAFETY: a live object or nil.
    unsafe { objc::object::class_of(receiver) }.is_some_and(|c| c.method(selector).is_some())
}

/// `void NSAccessibilityPostNotification(id element, NSString *notification)`.
pub extern "C" fn NSAccessibilityPostNotification(_element: Id, _notification: Id) {}

/// `void NSAccessibilityPostNotificationWithUserInfo(id, NSString *, NSDictionary *)`.
pub extern "C" fn NSAccessibilityPostNotificationWithUserInfo(
    _element: Id,
    _notification: Id,
    _user_info: Id,
) {
}

/// The words of an `AX` name, lowercased: `AXPress` is "press" and
/// `AXRadioButton` "radio button", which is Apple's English description.
fn describe(name: Id) -> Id {
    if name.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: an NSString, by the callers' prototypes.
    let text = String::from_utf8_lossy(&unsafe { foundation::string::bytes(name) }).into_owned();
    let text = text.strip_prefix("AX").unwrap_or(&text);
    let mut out = String::new();
    for (i, c) in text.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push(' ');
        }
        out.extend(c.to_lowercase());
    }
    objc::arc::autorelease(foundation::string::from_str(&out))
}

/// `NSString *NSAccessibilityActionDescription(NSString *action)`.
pub extern "C" fn NSAccessibilityActionDescription(action: Id) -> Id {
    describe(action)
}

/// `NSString *NSAccessibilityRoleDescription(NSString *role, NSString *subrole)`.
pub extern "C" fn NSAccessibilityRoleDescription(role: Id, subrole: Id) -> Id {
    describe(if subrole.is_null() { role } else { subrole })
}

/// `NSString *NSAccessibilityRoleDescriptionForUIElement(id element)`.
pub extern "C" fn NSAccessibilityRoleDescriptionForUIElement(element: Id) -> Id {
    let selector = objc::sel::get("accessibilityRole");
    if !responds(element, selector) {
        return std::ptr::null_mut();
    }
    // SAFETY: `-accessibilityRole` returns an NSString.
    let role = unsafe { objc::msg_send!(element, selector; Id) };
    describe(role)
}

/// `id NSAccessibilityUnignoredAncestor(id element)`: the element itself
/// unless it says it is ignored, then its parent, and so on.
pub extern "C" fn NSAccessibilityUnignoredAncestor(element: Id) -> Id {
    let ignored = objc::sel::get("isAccessibilityElement");
    let parent = objc::sel::get("accessibilityParent");
    let mut at = element;
    for _ in 0..64 {
        if at.is_null() || !responds(at, ignored) {
            return at;
        }
        // SAFETY: `-isAccessibilityElement` returns BOOL.
        let is_element = unsafe {
            let f: unsafe extern "C" fn(Id, Sel) -> i8 = std::mem::transmute(objc::msg::entry());
            f(at, ignored)
        };
        if is_element != 0 || !responds(at, parent) {
            return at;
        }
        // SAFETY: `-accessibilityParent` returns an object.
        at = unsafe { objc::msg_send!(at, parent; Id) };
    }
    at
}

/// `NSArray *NSAccessibilityUnignoredChildren(NSArray *)`: each child, or for
/// one that says it is ignored, its own unignored children in its place.
pub extern "C" fn NSAccessibilityUnignoredChildren(children: Id) -> Id {
    fn gather(children: Id, depth: usize, out: &mut Vec<Id>) {
        /// Deeper than any interface; a tree that is its own child ends here.
        const DEEPEST: usize = 64;
        let own = objc::sel::get("accessibilityChildren");
        for child in crate::collection::elements(children) {
            let ignored = NSAccessibilityUnignoredAncestor(child) != child;
            if !ignored {
                out.push(child);
            } else if depth < DEEPEST && responds(child, own) {
                // SAFETY: `-accessibilityChildren` returns an NSArray.
                gather(unsafe { objc::msg_send!(child, own; Id) }, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    gather(children, 0, &mut out);
    crate::collection::array(&out)
}

/// `NSRect NSAccessibilityFrameInView(NSView *, NSRect)`: the rectangle in
/// screen coordinates.
pub unsafe extern "C" fn NSAccessibilityFrameInView(view: Id, rect: NSRect) -> NSRect {
    if view.is_null() {
        return rect;
    }
    // SAFETY: NSView's and NSWindow's documented signatures; both return an
    // NSRect, which travels through the `_stret` entry.
    unsafe {
        let convert: unsafe extern "C" fn(Id, Sel, NSRect, Id) -> NSRect =
            std::mem::transmute(objc::msg::entry_stret());
        let in_window = convert(
            view,
            objc::sel::get("convertRect:toView:"),
            rect,
            std::ptr::null_mut(),
        );
        let window: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc::msg::entry());
        let window = window(view, objc::sel::get("window"));
        if window.is_null() {
            return in_window;
        }
        let to_screen: unsafe extern "C" fn(Id, Sel, NSRect) -> NSRect =
            std::mem::transmute(objc::msg::entry_stret());
        to_screen(window, objc::sel::get("convertRectToScreen:"), in_window)
    }
}

/// The `NSAccessibility` protocol's properties, kept for whoever reads them
/// back. Nothing else reads them: no assistive technology is attached.
macro_rules! object_properties {
    ($( $getter:literal, $setter:literal, $policy:expr );* $(;)?) => {
        fn install_properties(class: &'static objc::class::Class) {
            $(
                {
                    static KEY: u8 = 0;
                    unsafe extern "C" fn get(receiver: Id, _sel: Sel) -> Id {
                        objc::arc::associated(receiver, &KEY as *const u8 as *const std::ffi::c_void)
                    }
                    unsafe extern "C" fn set(receiver: Id, _sel: Sel, value: Id) {
                        objc::arc::set_associated_with_policy(
                            receiver,
                            &KEY as *const u8 as *const std::ffi::c_void,
                            value,
                            $policy,
                        );
                    }
                    crate::define::methods!(class, {
                        $getter => get, c"@16@0:8";
                        $setter => set, c"v24@0:8@16";
                    });
                }
            )*
        }
    };
}

/// `OBJC_ASSOCIATION_RETAIN_NONATOMIC`, `_COPY_NONATOMIC` and `_ASSIGN`.
const RETAIN: usize = 1;
const COPY: usize = 3;
const ASSIGN: usize = 0;

object_properties! {
    "accessibilityRole", "setAccessibilityRole:", COPY;
    "accessibilitySubrole", "setAccessibilitySubrole:", COPY;
    "accessibilityRoleDescription", "setAccessibilityRoleDescription:", COPY;
    "accessibilityLabel", "setAccessibilityLabel:", COPY;
    "accessibilityTitle", "setAccessibilityTitle:", COPY;
    "accessibilityHelp", "setAccessibilityHelp:", COPY;
    "accessibilityIdentifier", "setAccessibilityIdentifier:", COPY;
    "accessibilityValueDescription", "setAccessibilityValueDescription:", COPY;
    "accessibilityPlaceholderValue", "setAccessibilityPlaceholderValue:", COPY;
    "accessibilityValue", "setAccessibilityValue:", RETAIN;
    "accessibilityChildren", "setAccessibilityChildren:", COPY;
    "accessibilitySelectedChildren", "setAccessibilitySelectedChildren:", COPY;
    "accessibilityTitleUIElement", "setAccessibilityTitleUIElement:", ASSIGN;
    "accessibilityParent", "setAccessibilityParent:", ASSIGN;
}

/// `-isAccessibilityElement` and its setter. Absent means the default, which
/// the receiver's class decides; this keeps only an explicit answer.
static ELEMENT: u8 = 0;

unsafe extern "C" fn is_accessibility_element(receiver: Id, _sel: Sel) -> u8 {
    let value = objc::arc::associated(receiver, &ELEMENT as *const u8 as *const std::ffi::c_void);
    // Stored as 1 for NO and 2 for YES, which no object is.
    (value as usize == 2) as u8
}

unsafe extern "C" fn set_accessibility_element(receiver: Id, _sel: Sel, element: u8) {
    objc::arc::set_associated(
        receiver,
        &ELEMENT as *const u8 as *const std::ffi::c_void,
        (if element != 0 { 2usize } else { 1 }) as Id,
    );
}

unsafe extern "C" fn accessibility_enabled(_receiver: Id, _sel: Sel) -> u8 {
    1
}

unsafe extern "C" fn set_ignored_flag(_receiver: Id, _sel: Sel, _flag: u8) {}

/// `-accessibilityFrame`: the frame a program set, or for an element placed in
/// its parent, that frame on the screen. A view or window that set neither
/// overrides this.
unsafe extern "C" fn element_frame(receiver: Id, _sel: Sel) -> NSRect {
    let kept = frame_in(receiver, &FRAME);
    let Some(inside) = frame_in(receiver, &FRAME_IN_PARENT) else {
        return kept.unwrap_or_default();
    };
    // SAFETY: `-accessibilityParent` is `id (id, SEL)` and `-accessibilityFrame`
    // `NSRect (id, SEL)`.
    let parent: NSRect = unsafe {
        let parent = objc::msg_send!(receiver, objc::sel::get("accessibilityParent"); Id);
        if parent.is_null() {
            return inside;
        }
        let f: unsafe extern "C" fn(Id, Sel) -> NSRect =
            std::mem::transmute(objc::msg::entry_stret());
        f(parent, objc::sel::get("accessibilityFrame"))
    };
    NSRect {
        origin: foundation::geometry::NSPoint {
            x: parent.origin.x + inside.origin.x,
            y: parent.origin.y + inside.origin.y,
        },
        size: inside.size,
    }
}

/// Where an element's frames are kept, as four numbers each.
static FRAME: u8 = 0;
static FRAME_IN_PARENT: u8 = 0;

fn frame_in(element: Id, key: &'static u8) -> Option<NSRect> {
    let data = objc::arc::associated(element, key as *const u8 as *const std::ffi::c_void);
    // SAFETY: nil or the data [`keep_frame`] stored.
    let bytes = unsafe { corefoundation::collections::data(data as _) }?;
    let numbers: Vec<f64> = bytes
        .as_chunks::<{ size_of::<f64>() }>()
        .0
        .iter()
        .map(|b| f64::from_ne_bytes(*b))
        .collect();
    let [x, y, width, height] = numbers[..] else {
        return None;
    };
    Some(NSRect {
        origin: foundation::geometry::NSPoint { x, y },
        size: foundation::geometry::NSSize { width, height },
    })
}

fn keep_frame(element: Id, key: &'static u8, frame: NSRect) {
    let (at, size) = (frame.origin, frame.size);
    let bytes: Vec<u8> = [at.x, at.y, size.width, size.height]
        .into_iter()
        .flat_map(f64::to_ne_bytes)
        .collect();
    let data = corefoundation::collections::new_data(bytes) as Id;
    objc::arc::set_associated(element, key as *const u8 as *const std::ffi::c_void, data);
    objc::arc::release(data);
}

unsafe extern "C" fn set_element_frame(receiver: Id, _sel: Sel, frame: NSRect) {
    keep_frame(receiver, &FRAME, frame);
}

unsafe extern "C" fn frame_in_parent(receiver: Id, _sel: Sel) -> NSRect {
    frame_in(receiver, &FRAME_IN_PARENT).unwrap_or_default()
}

unsafe extern "C" fn set_frame_in_parent(receiver: Id, _sel: Sel, frame: NSRect) {
    keep_frame(receiver, &FRAME_IN_PARENT, frame);
}

/// `-accessibilityAddChildElement:`.
unsafe extern "C" fn add_child_element(receiver: Id, _sel: Sel, child: Id) {
    // SAFETY: the accessibility properties of two elements.
    unsafe {
        let children = objc::msg_send!(receiver, objc::sel::get("accessibilityChildren"); Id);
        let mut children = crate::collection::elements(children);
        children.push(child);
        let children = crate::collection::array(&children);
        let set = objc::sel::get("setAccessibilityChildren:");
        objc::msg_send!(receiver, set, children => Id; ());
        let set = objc::sel::get("setAccessibilityParent:");
        objc::msg_send!(child, set, receiver => Id; ());
    }
}

/// `+accessibilityElementWithRole:frame:label:parent:`.
unsafe extern "C" fn element_with_role(
    class: Id,
    _sel: Sel,
    role: Id,
    frame: NSRect,
    label: Id,
    parent: Id,
) -> Id {
    // SAFETY: a class this runtime declared or a subclass of it, and the
    // properties installed on it.
    unsafe {
        let element = objc::msg_send!(class, objc::sel::get("alloc"); Id);
        let element = objc::msg_send!(element, objc::sel::get("init"); Id);
        for (selector, value) in [
            ("setAccessibilityRole:", role),
            ("setAccessibilityLabel:", label),
            ("setAccessibilityParent:", parent),
        ] {
            objc::msg_send!(element, objc::sel::get(selector), value => Id; ());
        }
        keep_frame(element, &FRAME, frame);
        objc::arc::autorelease(element)
    }
}

fn install_element() {
    let class = objc::class::lookup(c"NSAccessibilityElement").expect("declared in `classes`");
    crate::define::class_methods!(class, {
        "accessibilityElementWithRole:frame:label:parent:" => element_with_role,
            c"@72@0:8@16{CGRect={CGPoint=dd}{CGSize=dd}}24@56@64";
    });
    crate::define::methods!(class, {
        "accessibilityFrame" => element_frame, c"{CGRect={CGPoint=dd}{CGSize=dd}}16@0:8";
        "setAccessibilityFrame:" => set_element_frame,
            c"v48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
        "accessibilityFrameInParentSpace" => frame_in_parent,
            c"{CGRect={CGPoint=dd}{CGSize=dd}}16@0:8";
        "setAccessibilityFrameInParentSpace:" => set_frame_in_parent,
            c"v48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
        "accessibilityAddChildElement:" => add_child_element, c"v24@0:8@16";
    });
}

pub(crate) fn install() {
    install_element();
    for name in [
        c"NSView",
        c"NSWindow",
        c"NSCell",
        c"NSApplication",
        c"NSAccessibilityElement",
    ] {
        let Some(class) = objc::class::lookup(name) else {
            continue;
        };
        install_properties(class);
        crate::define::methods!(class, {
            "isAccessibilityElement" => is_accessibility_element, c"c16@0:8";
            "setAccessibilityElement:" => set_accessibility_element, c"v20@0:8c16";
            "isAccessibilityEnabled" => accessibility_enabled, c"c16@0:8";
            "setAccessibilityEnabled:" => set_ignored_flag, c"v20@0:8c16";
        });
    }
}
