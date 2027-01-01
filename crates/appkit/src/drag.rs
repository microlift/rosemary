//! Dragging: `-dragImage:at:...` and the messages it sends the source of a
//! drag and the views it passes over.
//!
//! FIXME (ACCURACY): a drag stays within the program. Nothing is offered to
//! the host's other windows, and what they drag is not offered to a guest.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use foundation::geometry::{NSPoint, NSRect, NSSize};
use objc::object::Id;
use objc::sel::Sel;

use crate::define::methods;
use crate::keymap::{flags, vk};
use crate::nsevent::kind;

/// `NSDragOperation`.
mod operation {
    pub const NONE: usize = 0;
    pub const COPY: usize = 1;
    pub const LINK: usize = 2;
    pub const GENERIC: usize = 4;
    pub const PRIVATE: usize = 8;
}

/// `NSDraggingContextWithinApplication`.
const WITHIN_APPLICATION: isize = 1;

/// The events a drag takes, with the release that ends it; the rest wait in
/// the queue until then, another button's press and release among them.
const TRACKED: u64 = 1 << kind::LEFT_MOUSE_DRAGGED
    | 1 << kind::RIGHT_MOUSE_DRAGGED
    | 1 << kind::OTHER_MOUSE_DRAGGED
    | 1 << kind::KEY_DOWN
    | 1 << kind::KEY_UP
    | 1 << kind::FLAGS_CHANGED;

/// How often a destination hears `-draggingUpdated:` while nothing moves.
const PERIODIC_UPDATE: Duration = Duration::from_millis(50);

thread_local! {
    /// `-registerForDraggedTypes:`, by view or window. The main thread's, where
    /// views are made and dragged over.
    static REGISTERED: RefCell<HashMap<usize, Vec<Vec<u8>>>> = RefCell::default();
    static CURRENT: RefCell<Option<Drag>> = const { RefCell::new(None) };
}

/// The drag in progress. There is one pointer, so there is one of these.
#[derive(Clone, Copy)]
struct Drag {
    /// The object destinations are passed, their `NSDraggingInfo`.
    info: Id,
    /// The `NSDraggingSession` the source is passed.
    session: Id,
    pasteboard: Id,
    source: Id,
    image: Id,
    /// The image's lower left corner from the pointer.
    image_offset: NSPoint,
    sequence: isize,
    /// The event type of the release that ends the drag.
    release: u64,
    /// The pointer on the screen, and the modifier keys held.
    at: NSPoint,
    modifiers: u64,
    /// The view or window under the pointer that takes this drag, the window
    /// it is in, and what it last answered.
    destination: Id,
    window: Id,
    answer: usize,
}

fn current() -> Option<Drag> {
    CURRENT.with_borrow(|drag| *drag)
}

fn update(change: impl FnOnce(&mut Drag)) {
    CURRENT.with_borrow_mut(|drag| drag.as_mut().map(change));
}

/// `-registerForDraggedTypes:`, which adds to what was registered before.
pub(crate) unsafe extern "C" fn register(receiver: Id, _sel: Sel, types: Id) {
    let types = strings(types);
    REGISTERED.with_borrow_mut(|all| {
        let registered = all.entry(receiver as usize).or_default();
        for ty in types {
            if !registered.contains(&ty) {
                registered.push(ty);
            }
        }
    });
}

pub(crate) unsafe extern "C" fn unregister(receiver: Id, _sel: Sel) {
    REGISTERED.with_borrow_mut(|all| all.remove(&(receiver as usize)));
}

/// `receiver` is being freed.
pub(crate) fn forget(receiver: Id) {
    // A view can outlive the thread's storage at exit.
    let _ = REGISTERED.try_with(|all| all.borrow_mut().remove(&(receiver as usize)));
    let _ = CURRENT.try_with(|drag| {
        if let Some(drag) = drag.borrow_mut().as_mut() {
            if drag.destination == receiver {
                drag.destination = std::ptr::null_mut();
                drag.answer = operation::NONE;
            }
            if drag.window == receiver {
                drag.window = std::ptr::null_mut();
            }
        }
    });
}

/// The strings of an `NSArray` of them.
fn strings(array: Id) -> Vec<Vec<u8>> {
    // SAFETY: null or an array of string objects, as every caller's selector
    // declares.
    unsafe { corefoundation::collections::array(array as *const std::ffi::c_void) }
        .map(|array| {
            array
                .values
                .iter()
                .map(|value| unsafe { foundation::string::bytes(*value as Id) }.to_vec())
                .collect()
        })
        .unwrap_or_default()
}

fn implements(object: Id, selector: &str) -> bool {
    // SAFETY: null or a live object this runtime allocated.
    unsafe { objc::object::class_of(object) }
        .is_some_and(|class| class.method(objc::sel::get(selector)).is_some())
}

/// Ask `receiver`, a destination, about the drag; `None` when it does not
/// implement `selector`.
fn ask(receiver: Id, selector: &str, info: Id) -> Option<usize> {
    if !implements(receiver, selector) {
        return None;
    }
    // SAFETY: each destination method takes the `NSDraggingInfo` and answers an
    // `NSDragOperation` or nothing.
    Some(unsafe { objc::msg_send!(receiver, objc::sel::get(selector), info => Id; usize) })
}

/// As [`ask`], for the methods that answer a `BOOL`.
fn agrees(receiver: Id, selector: &str, info: Id) -> Option<bool> {
    if !implements(receiver, selector) {
        return None;
    }
    // SAFETY: `BOOL (id, SEL, id<NSDraggingInfo>)`.
    Some(unsafe { objc::msg_send!(receiver, objc::sel::get(selector), info => Id; u8) } != 0)
}

/// What the source lets a destination in this program do.
fn source_mask(drag: &Drag) -> usize {
    let source = drag.source;
    if implements(
        source,
        "draggingSession:sourceOperationMaskForDraggingContext:",
    ) {
        // SAFETY: `NSDragOperation (id, SEL, NSDraggingSession *, NSInteger)`.
        return unsafe {
            objc::msg_send!(
                source,
                objc::sel::get("draggingSession:sourceOperationMaskForDraggingContext:"),
                drag.session => Id, WITHIN_APPLICATION => isize; usize
            )
        };
    }
    if implements(source, "draggingSourceOperationMaskForLocal:") {
        // SAFETY: `NSDragOperation (id, SEL, BOOL)`.
        return unsafe {
            objc::msg_send!(
                source,
                objc::sel::get("draggingSourceOperationMaskForLocal:"),
                1 => u8; usize
            )
        };
    }
    operation::COPY | operation::LINK | operation::GENERIC | operation::PRIVATE
}

fn ignores_modifiers(drag: &Drag) -> bool {
    agrees(
        drag.source,
        "ignoreModifierKeysForDraggingSession:",
        drag.session,
    )
    .or_else(|| {
        implements(drag.source, "ignoreModifierKeysWhileDragging")
            .then(|| crate::event::answers(drag.source, "ignoreModifierKeysWhileDragging"))
    })
    .unwrap_or(false)
}

/// The operations open to a destination: the source's, or of those the one the
/// held modifier key picks.
fn allowed(drag: &Drag) -> usize {
    let mask = source_mask(drag);
    let picked = match drag.modifiers {
        held if held & flags::CONTROL != 0 => operation::LINK,
        held if held & flags::OPTION != 0 => operation::COPY,
        held if held & flags::COMMAND != 0 => operation::GENERIC,
        _ => return mask,
    };
    match ignores_modifiers(drag) {
        true => mask,
        false => mask & picked,
    }
}

/// The deepest view of `window` under the pointer that registered for a type
/// the drag carries, or the window itself.
fn destination_in(window: Id, drag: &Drag) -> Id {
    // SAFETY: `-types` is `NSArray *(id, SEL)` on a pasteboard.
    let carried = strings(unsafe { objc::msg_send!(drag.pasteboard, objc::sel::get("types"); Id) });
    let takes = |candidate: Id| {
        REGISTERED.with_borrow(|all| {
            all.get(&(candidate as usize))
                .is_some_and(|types| types.iter().any(|ty| carried.contains(ty)))
        })
    };
    let at = crate::window::point_from_screen(window, drag.at);
    // SAFETY: a window's root view, and the views above the one it finds.
    unsafe {
        let mut view = crate::view::hit_test(crate::window::content_view_of(window), at);
        while !view.is_null() {
            if takes(view) {
                return view;
            }
            view = crate::view::superview_of(view);
        }
    }
    match takes(window) {
        true => window,
        false => std::ptr::null_mut(),
    }
}

fn moved(at: NSPoint, modifiers: u64) {
    moved_over(crate::window::frontmost_at(at), at, modifiers);
}

/// Tell the destination under the pointer in `window` about it, and the last
/// one that the drag left when that is another.
fn moved_over(window: Id, at: NSPoint, modifiers: u64) {
    update(|drag| (drag.at, drag.modifiers) = (at, modifiers));
    let Some(drag) = current() else { return };
    let destination = match window.is_null() {
        true => std::ptr::null_mut(),
        false => destination_in(window, &drag),
    };
    if destination != drag.destination {
        ask_exited(&drag);
        update(|drag| {
            (drag.destination, drag.window) = (destination, window);
            drag.answer = operation::NONE;
        });
        let answer = ask(destination, "draggingEntered:", drag.info);
        if crate::event::tracing() {
            // SAFETY: null or a live object this runtime allocated.
            let class = unsafe { objc::object::class_of(destination) };
            eprintln!(
                "rosemary: appkit: drag: over {destination:p} ({}), which answers {answer:?}",
                class.map_or("nil", |class| class.name_str())
            );
        }
        // Unless answering freed it.
        update(|drag| {
            if drag.destination == destination {
                drag.answer = answer.unwrap_or(operation::NONE);
            }
        });
    } else if let Some(answer) = ask(destination, "draggingUpdated:", drag.info) {
        update(|drag| drag.answer = answer);
    }
}

fn ask_exited(drag: &Drag) {
    if implements(drag.destination, "draggingExited:") {
        send(drag.destination, "draggingExited:", drag.info);
    }
}

fn send(receiver: Id, selector: &str, argument: Id) {
    // SAFETY: every selector this is used with is `void (id, SEL, id)`.
    unsafe { objc::msg_send!(receiver, objc::sel::get(selector), argument => Id; ()) };
}

/// Let go over the destination, or over nothing. What was done with the drag.
fn dropped() -> usize {
    let Some(drag) = current() else {
        return operation::NONE;
    };
    let operation = drag.answer & allowed(&drag);
    if operation == operation::NONE {
        ask_exited(&drag);
        return operation::NONE;
    }
    let target = drag.destination;
    let performed = agrees(target, "prepareForDragOperation:", drag.info).unwrap_or(true)
        && agrees(target, "performDragOperation:", drag.info).unwrap_or(false);
    if !performed {
        return operation::NONE;
    }
    if implements(target, "concludeDragOperation:") {
        send(target, "concludeDragOperation:", drag.info);
    }
    operation
}

/// Tell the source how it ended.
fn ended(drag: &Drag, operation: usize) {
    let source = drag.source;
    if implements(source, "draggingSession:endedAtPoint:operation:") {
        // SAFETY: `void (id, SEL, NSDraggingSession *, NSPoint, NSDragOperation)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, Id, NSPoint, usize) =
                std::mem::transmute(objc::msg::entry());
            f(
                source,
                objc::sel::get("draggingSession:endedAtPoint:operation:"),
                drag.session,
                drag.at,
                operation,
            );
        }
    } else if implements(source, "draggedImage:endedAt:operation:") {
        // SAFETY: `void (id, SEL, NSImage *, NSPoint, NSDragOperation)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, Id, NSPoint, usize) =
                std::mem::transmute(objc::msg::entry());
            f(
                source,
                objc::sel::get("draggedImage:endedAt:operation:"),
                drag.image,
                image_origin(drag),
                operation,
            );
        }
    }
}

fn image_origin(drag: &Drag) -> NSPoint {
    NSPoint {
        x: drag.at.x + drag.image_offset.x,
        y: drag.at.y + drag.image_offset.y,
    }
}

/// The window the dragged image is shown in, which the pointer looks through,
/// on the screen until this is dropped.
struct ImageWindow(Id);

/// The one window and image view every drag shows its image in.
fn image_window() -> (Id, Id) {
    thread_local! {
        static MADE: std::cell::OnceCell<(Id, Id)> = const { std::cell::OnceCell::new() };
    }
    MADE.with(|made| {
        *made.get_or_init(|| {
            let view = instance(c"NSImageView");
            let window = crate::window::make_overlay(NSRect::default());
            send(window, "setContentView:", view);
            (window, view)
        })
    })
}

impl ImageWindow {
    fn new(drag: &Drag) -> Option<Self> {
        if drag.image.is_null() {
            return None;
        }
        // SAFETY: `-size` is `NSSize (id, SEL)` on an image.
        let size: NSSize = unsafe {
            let f: unsafe extern "C" fn(Id, Sel) -> NSSize =
                std::mem::transmute(objc::msg::entry_returning::<NSSize>());
            f(drag.image, objc::sel::get("size"))
        };
        if crate::event::tracing() {
            eprintln!(
                "rosemary: appkit: drag: image {} x {}",
                size.width, size.height
            );
        }
        if size.width < 1.0 || size.height < 1.0 {
            return None;
        }
        let frame = NSRect {
            origin: image_origin(drag),
            size,
        };
        let (window, view) = image_window();
        // SAFETY: `-setFrame:display:` is `void (id, SEL, NSRect, BOOL)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, NSRect, u8) =
                std::mem::transmute(objc::msg::entry());
            f(window, objc::sel::get("setFrame:display:"), frame, 0);
        }
        send(view, "setImage:", drag.image);
        send(window, "orderFront:", std::ptr::null_mut());
        Some(ImageWindow(window))
    }

    fn follow(&self, drag: &Drag) {
        // SAFETY: `-setFrameOrigin:` is `void (id, SEL, NSPoint)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, NSPoint) = std::mem::transmute(objc::msg::entry());
            f(
                self.0,
                objc::sel::get("setFrameOrigin:"),
                image_origin(drag),
            );
        }
    }
}

impl Drop for ImageWindow {
    fn drop(&mut self) {
        send(self.0, "orderOut:", std::ptr::null_mut());
        send(image_window().1, "setImage:", std::ptr::null_mut());
    }
}

/// Follow the pointer until its button comes up or Escape calls the drag off.
/// What was done with the drag.
fn track(image: Option<&ImageWindow>) -> usize {
    let mut told = Instant::now();
    let mut shown_at = current().map(|drag| drag.at);
    let tracked = TRACKED | current().map_or(0, |drag| 1 << drag.release);
    loop {
        let pool = objc::arc::pool_push();
        let event = crate::application::tracking_event(tracked);
        let fields = crate::nsevent::fields_of(event);
        let finished = match fields {
            Some(fields) => {
                let at = match current() {
                    Some(drag) if crate::nsevent::outlived_window(event) => drag.at,
                    _ if fields.window.is_null() => fields.location,
                    _ => crate::window::point_to_screen(fields.window, fields.location),
                };
                let done = follow(fields.kind, fields.key_code, at, fields.modifiers);
                told = Instant::now();
                done
            }
            None => {
                if told.elapsed() >= PERIODIC_UPDATE {
                    told = Instant::now();
                    repeat();
                }
                None
            }
        };
        if let (Some(image), Some(drag)) = (image, current())
            && shown_at != Some(drag.at)
        {
            image.follow(&drag);
            shown_at = Some(drag.at);
        }
        objc::arc::pool_pop(pool);
        if let Some(operation) = finished {
            return operation;
        }
    }
}

/// Tell a destination that wants to hear it that nothing changed.
fn repeat() {
    let Some(drag) = current() else { return };
    let wants = !implements(drag.destination, "wantsPeriodicDraggingUpdates")
        || crate::event::answers(drag.destination, "wantsPeriodicDraggingUpdates");
    if wants {
        moved(drag.at, drag.modifiers);
    }
}

/// Carry the drag one event further. What was done with it, once it is over.
fn follow(event: u64, key: u16, at: NSPoint, modifiers: u64) -> Option<usize> {
    match event {
        kind::LEFT_MOUSE_DRAGGED | kind::RIGHT_MOUSE_DRAGGED | kind::OTHER_MOUSE_DRAGGED => {
            moved(at, modifiers);
            None
        }
        kind::LEFT_MOUSE_UP | kind::RIGHT_MOUSE_UP | kind::OTHER_MOUSE_UP => {
            moved(at, modifiers);
            Some(dropped())
        }
        kind::KEY_DOWN if key == vk::ESCAPE => {
            if let Some(drag) = current() {
                ask_exited(&drag);
            }
            Some(operation::NONE)
        }
        kind::FLAGS_CHANGED => {
            if let Some(drag) = current() {
                moved(drag.at, modifiers);
            }
            None
        }
        _ => None,
    }
}

fn instance(name: &std::ffi::CStr) -> Id {
    objc::object::create_instance(objc::class::lookup(name).expect("declared in `classes`"), 0)
}

/// The event type of the release of the button that `event`, which starts a
/// drag, has down: the button held now when the event is not about one.
fn release_after(event: Id) -> u64 {
    match crate::nsevent::kind_of(event) {
        kind::RIGHT_MOUSE_DOWN | kind::RIGHT_MOUSE_DRAGGED => kind::RIGHT_MOUSE_UP,
        kind::OTHER_MOUSE_DOWN | kind::OTHER_MOUSE_DRAGGED => kind::OTHER_MOUSE_UP,
        kind::LEFT_MOUSE_DOWN | kind::LEFT_MOUSE_DRAGGED => kind::LEFT_MOUSE_UP,
        _ => {
            let held = crate::event::held_button().unwrap_or(sdl3::mouse::LEFT);
            crate::button::event_kind(held, false)
        }
    }
}

/// Start a drag at `at` on the screen, with its image's corner at `image_at`.
fn begin(
    source: Id,
    pasteboard: Id,
    image: Id,
    at: NSPoint,
    image_at: NSPoint,
    release: u64,
) -> Drag {
    static SEQUENCE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(1);
    let drag = Drag {
        info: instance(c"NSDragDestination"),
        session: instance(c"NSDraggingSession"),
        pasteboard: objc::arc::retain(pasteboard),
        source: objc::arc::retain(source),
        image: objc::arc::retain(image),
        image_offset: NSPoint {
            x: image_at.x - at.x,
            y: image_at.y - at.y,
        },
        sequence: SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        release,
        at,
        modifiers: 0,
        destination: std::ptr::null_mut(),
        window: std::ptr::null_mut(),
        answer: operation::NONE,
    };
    CURRENT.set(Some(drag));
    drag
}

/// Tell the source the drag is over, and let go of what it held.
fn finish(operation: usize) {
    let Some(drag) = current() else { return };
    if crate::event::tracing() {
        eprintln!("rosemary: appkit: drag: ended with operation {operation}");
    }
    ended(&drag, operation);
    CURRENT.set(None);
    for object in [
        drag.info,
        drag.session,
        drag.pasteboard,
        drag.source,
        drag.image,
    ] {
        objc::arc::release(object);
    }
}

/// `-[NSWindow dragImage:at:offset:event:pasteboard:source:slideBack:]`, which
/// returns once the drag is over. `at` is the image's lower left corner in the
/// receiver's coordinates; the offset has been ignored since Mac OS X 10.4.
///
/// FIXME (ACCURACY): an image nothing took disappears where it was let go
/// instead of sliding back.
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn window_drag_image(
    receiver: Id,
    _sel: Sel,
    image: Id,
    at: NSPoint,
    _offset: NSSize,
    event: Id,
    pasteboard: Id,
    source: Id,
    _slide_back: u8,
) {
    // One pointer cannot start a second drag.
    if current().is_some() {
        return;
    }
    let pointer = match crate::nsevent::fields_of(event) {
        Some(fields) => fields.location,
        None => crate::window::pointer_location(receiver),
    };
    let on_screen = |point| crate::window::point_to_screen(receiver, point);
    let drag = begin(
        source,
        pasteboard,
        image,
        on_screen(pointer),
        on_screen(at),
        release_after(event),
    );
    let shown = ImageWindow::new(&drag);
    let operation = track(shown.as_ref());
    drop(shown);
    finish(operation);
}

/// `-[NSView dragImage:...]`: the window's, from the view's coordinates.
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn view_drag_image(
    receiver: Id,
    sel: Sel,
    image: Id,
    at: NSPoint,
    offset: NSSize,
    event: Id,
    pasteboard: Id,
    source: Id,
    slide_back: u8,
) {
    // SAFETY: a view of this crate's.
    let window = unsafe { crate::view::window_of(receiver) };
    if window.is_null() {
        return;
    }
    let at = crate::view::point_to_window(receiver, at);
    // SAFETY: the arguments this was called with, for the window it is in.
    unsafe {
        window_drag_image(
            window, sel, image, at, offset, event, pasteboard, source, slide_back,
        )
    };
}

/// The key an `NSDraggingItem` keeps its image's frame under.
static ITEM_FRAME: u8 = 0;

unsafe extern "C" fn item_with_writer(receiver: Id, _sel: Sel, writer: Id) -> Id {
    // SAFETY: the property's own setter.
    unsafe { crate::props::set_retained(receiver, objc::sel::get("setItem:"), writer) };
    receiver
}

/// `-setDraggingFrame:contents:`: the image, in the coordinates of the view
/// the session starts in.
unsafe extern "C" fn set_dragging_frame(receiver: Id, _sel: Sel, frame: NSRect, contents: Id) {
    let numbers = [
        frame.origin.x,
        frame.origin.y,
        frame.size.width,
        frame.size.height,
    ];
    let bytes = numbers.into_iter().flat_map(f64::to_ne_bytes).collect();
    let data = corefoundation::collections::new_data(bytes) as Id;
    let key = &ITEM_FRAME as *const u8 as *const std::ffi::c_void;
    objc::arc::set_associated(receiver, key, data);
    objc::arc::release(data);
    // SAFETY: the property's own setter.
    unsafe { crate::props::set_retained(receiver, objc::sel::get("setContents:"), contents) };
}

unsafe extern "C" fn dragging_frame(receiver: Id, _sel: Sel) -> NSRect {
    let key = &ITEM_FRAME as *const u8 as *const std::ffi::c_void;
    // SAFETY: nil or the data `set_dragging_frame` stored.
    let data =
        unsafe { corefoundation::collections::data(objc::arc::associated(receiver, key) as _) };
    let number = |at: usize| {
        let start = at * size_of::<f64>();
        let bytes = data.as_ref()?.get(start..start + size_of::<f64>())?;
        Some(f64::from_ne_bytes(bytes.try_into().ok()?))
    };
    let number = |at| number(at).unwrap_or_default();
    NSRect {
        origin: NSPoint {
            x: number(0),
            y: number(1),
        },
        size: NSSize {
            width: number(2),
            height: number(3),
        },
    }
}

/// `-[NSView beginDraggingSessionWithItems:event:source:]`, which returns
/// before the drag starts: it is followed from the next turn of the loop.
///
/// FIXME (ACCURACY): only the first item's image is shown.
unsafe extern "C" fn begin_dragging_session(
    receiver: Id,
    _sel: Sel,
    items: Id,
    event: Id,
    source: Id,
) -> Id {
    // SAFETY: a view of this crate's.
    let window = unsafe { crate::view::window_of(receiver) };
    let items = crate::collection::elements(items);
    if current().is_some() || window.is_null() || items.is_empty() {
        return std::ptr::null_mut();
    }
    let writers: Vec<Id> = items
        .iter()
        .map(|item| crate::props::object(*item, "item"))
        .collect();
    let pasteboard = crate::pasteboard::for_dragging();
    // SAFETY: `-writeObjects:` is `BOOL (id, SEL, NSArray *)`.
    unsafe {
        let writers = crate::collection::array(&writers);
        objc::msg_send!(pasteboard, objc::sel::get("writeObjects:"), writers => Id; u8);
    }
    let pointer = match crate::nsevent::fields_of(event) {
        Some(fields) => fields.location,
        None => crate::window::pointer_location(window),
    };
    // SAFETY: an `NSDraggingItem`.
    let frame = unsafe { dragging_frame(items[0], objc::sel::get("draggingFrame")) };
    let contents = crate::props::object(items[0], "contents");
    let image = objc::class::lookup(c"NSImage").expect("declared in `classes`");
    // SAFETY: null or a live object.
    let is_image = unsafe { objc::object::class_of(contents) }
        .is_some_and(|class| class.chain().any(|c| std::ptr::eq(c, image)));
    // The image's lower left corner in the window, whichever way up the view is.
    let corners = [
        frame.origin,
        NSPoint {
            x: frame.origin.x,
            y: frame.origin.y + frame.size.height,
        },
    ]
    .map(|point| crate::view::point_to_window(receiver, point));
    let corner = NSPoint {
        x: corners[0].x,
        y: corners[0].y.min(corners[1].y),
    };
    let on_screen = |point| crate::window::point_to_screen(window, point);
    let drag = begin(
        source,
        pasteboard,
        if is_image {
            contents
        } else {
            std::ptr::null_mut()
        },
        on_screen(pointer),
        on_screen(corner),
        release_after(event),
    );
    // SAFETY: `-performSelector:withObject:afterDelay:` is
    // `void (id, SEL, SEL, id, NSTimeInterval)`; it retains the session.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Sel, Id, f64) =
            std::mem::transmute(objc::msg::entry());
        f(
            drag.session,
            objc::sel::get("performSelector:withObject:afterDelay:"),
            objc::sel::get("_track"),
            std::ptr::null_mut(),
            0.0,
        );
    }
    drag.session
}

/// Follow the session [`begin_dragging_session`] began, to its end.
unsafe extern "C" fn track_session(receiver: Id, _sel: Sel) {
    let Some(drag) = current().filter(|drag| drag.session == receiver) else {
        return;
    };
    let will_begin = "draggingSession:willBeginAtPoint:";
    if implements(drag.source, will_begin) {
        // SAFETY: `void (id, SEL, NSDraggingSession *, NSPoint)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, Id, NSPoint) =
                std::mem::transmute(objc::msg::entry());
            f(
                drag.source,
                objc::sel::get(will_begin),
                drag.session,
                drag.at,
            );
        }
    }
    let shown = ImageWindow::new(&drag);
    let operation = track(shown.as_ref());
    drop(shown);
    finish(operation);
}

fn of_current(field: impl FnOnce(&Drag) -> Id) -> Id {
    current().map_or(std::ptr::null_mut(), |drag| field(&drag))
}

unsafe extern "C" fn dragging_pasteboard(_receiver: Id, _sel: Sel) -> Id {
    of_current(|drag| drag.pasteboard)
}

unsafe extern "C" fn dragging_source(_receiver: Id, _sel: Sel) -> Id {
    of_current(|drag| drag.source)
}

unsafe extern "C" fn dragging_destination_window(_receiver: Id, _sel: Sel) -> Id {
    of_current(|drag| drag.window)
}

unsafe extern "C" fn dragged_image(_receiver: Id, _sel: Sel) -> Id {
    of_current(|drag| drag.image)
}

unsafe extern "C" fn dragging_source_operation_mask(_receiver: Id, _sel: Sel) -> usize {
    current().map_or(operation::NONE, |drag| allowed(&drag))
}

unsafe extern "C" fn dragging_sequence_number(_receiver: Id, _sel: Sel) -> isize {
    current().map_or(0, |drag| drag.sequence)
}

/// `-draggingLocation`, in the destination window's base coordinates.
unsafe extern "C" fn location_in_window(_receiver: Id, _sel: Sel) -> NSPoint {
    current()
        .filter(|drag| !drag.window.is_null())
        .map_or(NSPoint::default(), |drag| {
            crate::window::point_from_screen(drag.window, drag.at)
        })
}

/// `-[NSDraggingSession draggingLocation]`, on the screen.
unsafe extern "C" fn location_on_screen(_receiver: Id, _sel: Sel) -> NSPoint {
    current().map_or(NSPoint::default(), |drag| drag.at)
}

pub(crate) fn install() {
    let class = |name| objc::class::lookup(name).expect("declared in `classes`");
    methods!(class(c"NSWindow"), {
        "registerForDraggedTypes:" => register, c"v24@0:8@16";
        "unregisterDraggedTypes" => unregister, c"v16@0:8";
        "dragImage:at:offset:event:pasteboard:source:slideBack:" => window_drag_image,
            c"v84@0:8@16{CGPoint=dd}24{CGSize=dd}40@56@64@72c80";
    });
    methods!(class(c"NSView"), {
        "registerForDraggedTypes:" => register, c"v24@0:8@16";
        "unregisterDraggedTypes" => unregister, c"v16@0:8";
        "dragImage:at:offset:event:pasteboard:source:slideBack:" => view_drag_image,
            c"v84@0:8@16{CGPoint=dd}24{CGSize=dd}40@56@64@72c80";
        "beginDraggingSessionWithItems:event:source:" => begin_dragging_session,
            c"@40@0:8@16@24@32";
    });
    methods!(class(c"NSDragDestination"), {
        "draggingPasteboard" => dragging_pasteboard, c"@16@0:8";
        "draggingSource" => dragging_source, c"@16@0:8";
        "draggingDestinationWindow" => dragging_destination_window, c"@16@0:8";
        "draggedImage" => dragged_image, c"@16@0:8";
        "draggingSourceOperationMask" => dragging_source_operation_mask, c"Q16@0:8";
        "draggingSequenceNumber" => dragging_sequence_number, c"q16@0:8";
        "draggingLocation" => location_in_window, c"{CGPoint=dd}16@0:8";
    });
    methods!(class(c"NSDraggingItem"), {
        "initWithPasteboardWriter:" => item_with_writer, c"@24@0:8@16";
        "item" => crate::props::get_object, c"@16@0:8";
        "setDraggingFrame:contents:" => set_dragging_frame,
            c"v56@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16@48";
        "draggingFrame" => dragging_frame, c"{CGRect={CGPoint=dd}{CGSize=dd}}16@0:8";
    });
    crate::props::properties!(class(c"NSDraggingSession"), {
        integer "draggingFormation", "setDraggingFormation:";
        bool "animatesToStartingPositionsOnCancelOrFail",
            "setAnimatesToStartingPositionsOnCancelOrFail:";
    });
    methods!(class(c"NSDraggingSession"), {
        "_track" => track_session, c"v16@0:8";
        "draggingPasteboard" => dragging_pasteboard, c"@16@0:8";
        "draggingSequenceNumber" => dragging_sequence_number, c"q16@0:8";
        "draggingLocation" => location_on_screen, c"{CGPoint=dd}16@0:8";
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc::class::Imp;

    const CARRIED: &str = "com.example.carried";

    thread_local! {
        static HEARD: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    fn hear(what: &'static str) {
        HEARD.with_borrow_mut(|heard| heard.push(what));
    }

    fn heard() -> Vec<&'static str> {
        HEARD.take()
    }

    unsafe extern "C" fn entered(_receiver: Id, _sel: Sel, info: Id) -> usize {
        hear("entered");
        // SAFETY: `NSDragOperation (id, SEL)` on the info this module made.
        unsafe { objc::msg_send!(info, objc::sel::get("draggingSourceOperationMask"); usize) }
    }

    unsafe extern "C" fn exited(_receiver: Id, _sel: Sel, _info: Id) {
        hear("exited");
    }

    unsafe extern "C" fn perform(_receiver: Id, _sel: Sel, _info: Id) -> u8 {
        hear("perform");
        1
    }

    unsafe extern "C" fn copy_or_link(_receiver: Id, _sel: Sel, _session: Id, _at: isize) -> usize {
        operation::COPY | operation::LINK
    }

    fn class_with(name: &std::ffi::CStr, base: &std::ffi::CStr, methods: &[(&str, Imp)]) -> Id {
        let base = objc::class::lookup(base).unwrap();
        // Tests share the process, and the first to run declares the class.
        if let Some(class) = objc::class::allocate_pair(Some(base), name, 0) {
            for (selector, imp) in methods {
                class.add_method(objc::sel::get(selector), *imp, c"Q24@0:8@16");
            }
            objc::class::register_pair(class);
        }
        instance(name)
    }

    fn array_of(text: &str) -> Id {
        let text = foundation::string::from_str(text);
        let array = corefoundation::collections::new_array(
            &[text as corefoundation::base::CFTypeRef],
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        );
        objc::arc::release(text);
        array as Id
    }

    /// A window whose content view takes `registered`, with a drag begun on a
    /// pasteboard that carries [`CARRIED`].
    fn drag_over_a_view_taking(registered: &str) -> Id {
        crate::bootstrap();
        heard();
        let view = class_with(
            c"DragDestinationView",
            c"NSView",
            &[
                ("draggingEntered:", entered as Imp),
                ("draggingExited:", exited as Imp),
                ("performDragOperation:", perform as Imp),
            ],
        );
        let source = class_with(
            c"DragSource",
            c"NSObject",
            &[(
                "draggingSession:sourceOperationMaskForDraggingContext:",
                copy_or_link as Imp,
            )],
        );
        let window = instance(c"NSWindow");
        send(window, "setContentView:", view);
        // SAFETY: `-setFrame:` is `void (id, SEL, NSRect)`; the rest are this
        // crate's own methods called with what they declare.
        let board = unsafe {
            let f: unsafe extern "C" fn(Id, Sel, NSRect) = std::mem::transmute(objc::msg::entry());
            let size = NSSize {
                width: 100.0,
                height: 100.0,
            };
            let frame = NSRect {
                size,
                ..NSRect::default()
            };
            f(view, objc::sel::get("setFrame:"), frame);
            register(view, objc::sel::get("x"), array_of(registered));
            let class = objc::class::lookup(c"NSPasteboard").unwrap();
            let board = objc::msg_send!(
                class as *const objc::class::Class as Id,
                objc::sel::get("pasteboardWithUniqueName"); Id
            );
            let owner: Id = std::ptr::null_mut();
            objc::msg_send!(
                board, objc::sel::get("declareTypes:owner:"),
                array_of(CARRIED) => Id, owner => Id; isize
            );
            board
        };
        let start = NSPoint::default();
        begin(
            source,
            board,
            std::ptr::null_mut(),
            start,
            start,
            kind::LEFT_MOUSE_UP,
        );
        window
    }

    const INSIDE: NSPoint = NSPoint { x: 50.0, y: 50.0 };
    const OUTSIDE: NSPoint = NSPoint { x: 500.0, y: 50.0 };

    fn inside(window: Id) -> NSPoint {
        crate::window::point_to_screen(window, INSIDE)
    }

    #[test]
    fn a_view_that_registered_for_the_drag_performs_it() {
        let window = drag_over_a_view_taking(CARRIED);
        moved_over(window, inside(window), 0);
        // SAFETY: the info of the drag begun above.
        let at = unsafe { location_in_window(current().unwrap().info, objc::sel::get("x")) };
        assert_eq!((at.x, at.y), (INSIDE.x, INSIDE.y));
        assert_eq!(dropped(), operation::COPY | operation::LINK);
        assert_eq!(heard(), ["entered", "perform"]);
        finish(operation::NONE);
    }

    #[test]
    fn a_drag_that_leaves_a_view_is_not_dropped_on_it() {
        let window = drag_over_a_view_taking(CARRIED);
        moved_over(window, inside(window), 0);
        moved_over(window, crate::window::point_to_screen(window, OUTSIDE), 0);
        assert_eq!(dropped(), operation::NONE);
        assert_eq!(heard(), ["entered", "exited"]);
        finish(operation::NONE);
    }

    #[test]
    fn a_view_that_registered_for_other_types_hears_nothing() {
        let window = drag_over_a_view_taking("com.example.other");
        moved_over(window, inside(window), 0);
        assert_eq!(dropped(), operation::NONE);
        assert!(heard().is_empty());
        finish(operation::NONE);
    }

    #[test]
    fn a_held_modifier_picks_one_of_the_sources_operations() {
        let window = drag_over_a_view_taking(CARRIED);
        for (held, expected) in [
            (flags::CONTROL, operation::LINK),
            (flags::OPTION, operation::COPY),
            // The source above does not offer a generic drag.
            (flags::COMMAND, operation::NONE),
        ] {
            moved_over(window, inside(window), held);
            assert_eq!(allowed(&current().unwrap()), expected);
        }
        finish(operation::NONE);
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "SDL's Cocoa video needs the main thread, which libtest gives no test"
    )]
    fn a_click_with_another_button_waits_for_the_drag_to_end() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        drag_over_a_view_taking(CARRIED);
        let click = [kind::RIGHT_MOUSE_DOWN, kind::RIGHT_MOUSE_UP];
        for kind in click.into_iter().chain([kind::LEFT_MOUSE_UP]) {
            crate::application::enqueue_input(crate::nsevent::make(crate::nsevent::Fields {
                kind,
                ..Default::default()
            }));
        }
        track(None);
        let waiting =
            [(); 3].map(|()| crate::nsevent::kind_of(crate::application::tracking_event(u64::MAX)));
        assert_eq!(waiting, [click[0], click[1], 0]);
        finish(operation::NONE);
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "SDL's Cocoa video needs the main thread, which libtest gives no test"
    )]
    fn a_release_whose_window_is_gone_drops_where_the_drag_was() {
        if !sdl3::isolated::run_here_with_dummy_video() {
            return;
        }
        drag_over_a_view_taking(CARRIED);
        let last = NSPoint { x: 700.0, y: 600.0 };
        update(|drag| drag.at = last);
        let window = instance(c"NSWindow");
        crate::application::enqueue_input(crate::nsevent::make(crate::nsevent::Fields {
            kind: kind::LEFT_MOUSE_UP,
            location: INSIDE,
            window,
            ..Default::default()
        }));
        objc::arc::release(window);
        track(None);
        let at = current().unwrap().at;
        assert_eq!((at.x, at.y), (last.x, last.y));
        finish(operation::NONE);
    }

    #[test]
    fn a_drag_ends_with_the_button_that_started_it() {
        if !sdl3::isolated::run_here() {
            return;
        }
        crate::bootstrap();
        let after = |kind| {
            release_after(crate::nsevent::make(crate::nsevent::Fields {
                kind,
                ..Default::default()
            }))
        };
        assert_eq!(after(kind::LEFT_MOUSE_DRAGGED), kind::LEFT_MOUSE_UP);
        assert_eq!(after(kind::RIGHT_MOUSE_DOWN), kind::RIGHT_MOUSE_UP);
        assert_eq!(after(kind::OTHER_MOUSE_DRAGGED), kind::OTHER_MOUSE_UP);
        let none = std::ptr::null_mut();
        assert_eq!(release_after(none), kind::LEFT_MOUSE_UP);
        crate::event::note_button(sdl3::mouse::RIGHT, true);
        assert_eq!(release_after(none), kind::RIGHT_MOUSE_UP);
        assert_eq!(after(kind::MOUSE_MOVED), kind::RIGHT_MOUSE_UP);
        assert_eq!(after(kind::LEFT_MOUSE_DOWN), kind::LEFT_MOUSE_UP);
    }

    #[test]
    fn escape_calls_a_drag_off() {
        let window = drag_over_a_view_taking(CARRIED);
        moved_over(window, inside(window), 0);
        let ended = follow(kind::KEY_DOWN, vk::ESCAPE, INSIDE, 0);
        assert_eq!(ended, Some(operation::NONE));
        assert_eq!(heard(), ["entered", "exited"]);
        finish(operation::NONE);
    }
}
