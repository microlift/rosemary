use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use foundation::geometry::{NSRect, NSSize};
use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};
use crate::props::properties;

#[repr(C)]
pub struct Layer {
    isa: *const c_void,
    /// `-contentsScale`. Never zero: see the module note.
    contents_scale: f64,
    /// The view whose layer this is, or null. Unretained, the mirror of the
    /// view's own retained reference: a layer never outlives the view that
    /// holds it, and a retain here would be a cycle neither side could break.
    ///
    /// AppKit spells this `-superlayer` and a real one is a layer, not a
    /// view. What the runtime actually needs it for is presentation: a
    /// `CAMetalLayer`'s frame reaches a window through the view that holds
    /// it, and nothing else in the object graph points that way.
    view: Id,
    /// `-delegate`, a `__weak` slot as Core Animation declares it: a view is
    /// the usual delegate and owns the layer, so a retain would be a cycle.
    delegate: Id,
    bounds: NSRect,
    /// `-mask`, retained: Core Animation declares the property `strong`, and a
    /// program that builds a mask layer, hands it over and drops its own
    /// reference expects the layer it set to still be there.
    mask: Id,
    opaque: u8,
    needs_display: u8,
    needs_layout: u8,
    /// `-needsDisplayOnBoundsChange`.
    needs_display_on_bounds_change: u8,
    autoresizing_mask: u32,
}

pub const INSTANCE_SIZE: usize = size_of::<Layer>();

#[repr(C)]
struct MetalLayer {
    layer: Layer,
    device: Id,
    pixel_format: u64,
    /// Set on the guest's render thread and read by the compositor's capture.
    drawable_size: DrawableSize,
    framebuffer_only: u8,
    display_sync_enabled: u8,
    /// The inverse of `-allowsNextDrawableTimeout`, so that a layer made with
    /// `alloc`/`init` has the default YES.
    no_next_drawable_timeout: u8,
}

pub const METAL_INSTANCE_SIZE: usize = size_of::<MetalLayer>();

/// `-drawableSize` as bit patterns. A capture racing a write may pair an old
/// width with a new height, which the write's scene invalidation repairs on
/// the next capture.
struct DrawableSize {
    width: AtomicU64,
    height: AtomicU64,
}

impl DrawableSize {
    fn get(&self) -> NSSize {
        NSSize {
            width: f64::from_bits(self.width.load(Ordering::Acquire)),
            height: f64::from_bits(self.height.load(Ordering::Acquire)),
        }
    }

    fn replace(&self, size: NSSize) -> NSSize {
        NSSize {
            width: f64::from_bits(self.width.swap(size.width.to_bits(), Ordering::AcqRel)),
            height: f64::from_bits(self.height.swap(size.height.to_bits(), Ordering::AcqRel)),
        }
    }
}

/// A `CAMetalLayer`'s drawable size, shared rather than through
/// [`metal_layer_of`]: other threads read it while the guest writes it.
fn drawable_size_cell<'a>(receiver: Id) -> &'a DrawableSize {
    // SAFETY: a CAMetalLayer, whose registered layout is MetalLayer.
    unsafe { &*std::ptr::addr_of!((*(receiver as *const MetalLayer)).drawable_size) }
}

fn layer_of<'a>(receiver: Id) -> &'a mut Layer {
    // SAFETY: a layer of this crate's, which is what every method here is sent
    // to.
    unsafe { &mut *(receiver as *mut Layer) }
}

fn metal_layer_of<'a>(receiver: Id) -> &'a mut MetalLayer {
    // SAFETY: a CAMetalLayer, whose registered layout is MetalLayer.
    unsafe { &mut *(receiver as *mut MetalLayer) }
}

/// `+[CALayer layer]`: `alloc`, `init` and `autorelease`, so that a subclass's
/// `-init` runs.
unsafe extern "C" fn new_layer(class: Id, _sel: Sel) -> Id {
    // SAFETY: `class` is `CALayer` or a subclass, and the object is this
    // call's to give away.
    unsafe {
        let object = objc::object::create_instance(
            objc::class::from_ptr(class as *const objc::class::Class).expect("a class"),
            0,
        );
        let object = objc::msg_send!(object, objc::sel::get("init"); Id);
        corefoundation::api::CFAutorelease(object as corefoundation::base::CFTypeRef) as Id
    }
}

/// `-init`: the defaults that are not zero.
pub(crate) unsafe extern "C" fn init(receiver: Id, _sel: Sel) -> Id {
    layer_of(receiver).contents_scale = 1.0;
    if is_metal(receiver) {
        let metal = metal_layer_of(receiver);
        // CAMetalLayer, unlike CALayer, defaults to opaque. The guest can
        // opt into alpha through -setOpaque: and the presenter must honor it.
        metal.layer.opaque = 1;
        metal.pixel_format = 80; // MTLPixelFormatBGRA8Unorm
        metal.framebuffer_only = 1;
        metal.display_sync_enabled = 1;
    }
    receiver
}

/// Record which view holds `layer`, as `-[NSView setLayer:]` decides it.
///
/// # Safety
///
/// `layer` is null or a layer of this crate's, and `view` is null or a view
/// of this crate's which outlives the layer.
pub unsafe fn set_view(layer: Id, view: Id) {
    if layer.is_null() || !is_layer(layer) {
        return;
    }
    if layer_of(layer).view == view {
        return;
    }
    layer_of(layer).view = view;
    // A retained CAMetalLayer can outlive its NSView attachment.
    notify_metal_view_changed(layer);
}

/// Notify native presenters after a layer's view or its view's window changes.
pub(crate) fn notify_metal_view_changed(layer: Id) {
    if !is_metal(layer) {
        return;
    }
    let hooks = METAL_VIEW_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    for hook in hooks {
        hook(layer);
    }
}

/// The view a layer was given to, or null.
///
/// # Safety
///
/// As [`set_view`].
pub unsafe fn view_of(layer: Id) -> Id {
    match !layer.is_null() && is_layer(layer) {
        true => layer_of(layer).view,
        false => std::ptr::null_mut(),
    }
}

/// A layer's `-bounds`, for the layer tree in `crate::coreanimation`.
pub(crate) fn bounds_of(layer: Id) -> NSRect {
    match is_layer(layer) {
        true => layer_of(layer).bounds,
        false => NSRect::default(),
    }
}

pub(crate) fn autoresizing_mask_of(layer: Id) -> u32 {
    match is_layer(layer) {
        true => layer_of(layer).autoresizing_mask,
        false => 0,
    }
}

pub(crate) fn set_bounds_of(layer: Id, bounds: NSRect) {
    if is_layer(layer) {
        store_bounds(layer, bounds);
    }
}

/// Give a view's layer the view's geometry, as AppKit does whenever the view's
/// frame changes: the view's bounds, and the position that puts the layer's
/// frame where the view's frame is. Updating the bounds alone leaves the
/// layer's frame where the view's first frame put it, which is wrong for a
/// program that sizes what it draws by `-[CALayer frame]`.
pub(crate) fn set_geometry_of(layer: Id, bounds: NSRect, frame: NSRect) {
    if is_layer(layer) {
        store_bounds(layer, bounds);
        crate::coreanimation::set_position_for_frame(layer, frame);
    }
}

/// Set `-bounds`, and ask for display when the layer was told to on a change.
fn store_bounds(receiver: Id, bounds: NSRect) {
    let layer = layer_of(receiver);
    let old = std::mem::replace(&mut layer.bounds, bounds);
    let changed = old != bounds;
    if changed {
        invalidate_layout(receiver);
    }
    if old.size != bounds.size {
        // SAFETY: `-resizeSublayersWithOldSize:` is `void (id, SEL, CGSize)`.
        unsafe {
            objc::msg_send!(
                receiver,
                objc::sel::get("resizeSublayersWithOldSize:"),
                old.size => NSSize; ()
            );
        }
    }
    if changed && layer.needs_display_on_bounds_change != 0 {
        // SAFETY: a layer of this crate's.
        unsafe { set_needs_display(receiver, objc::sel::get("setNeedsDisplay")) };
    }
}

pub(crate) fn set_masks_to_bounds_of(layer: Id, masks: bool) {
    if is_layer(layer) {
        crate::coreanimation::set_masks(layer, masks);
    }
}

/// A layer's `-contentsScale`, one for something that is not a layer.
pub(crate) fn contents_scale_of(layer: Id) -> f64 {
    match is_layer(layer) {
        true => layer_of(layer).contents_scale,
        false => 1.0,
    }
}

/// The CA `opaque` contract is a guarantee about a layer's drawable
/// contents; unlike opacity=1, this permits skipping alpha compositing.
pub(crate) fn opaque_of(layer: Id) -> bool {
    is_layer(layer) && layer_of(layer).opaque != 0
}

/// Whether `layer` is a `CAMetalLayer`, whose pixels are presented by Metal
/// rather than drawn by the window's views.
pub(crate) fn is_metal(layer: Id) -> bool {
    objc::class::lookup(c"CAMetalLayer").is_some_and(|metal| {
        // SAFETY: null or an object the runtime allocated.
        unsafe { objc::object::class_of(layer) }.is_some_and(|class| {
            class
                .chain()
                .any(|candidate| std::ptr::eq(candidate, metal))
        })
    })
}

/// A layer's `-delegate`, or null for something that is not a layer.
pub(crate) fn delegate_of(layer: Id) -> Id {
    match is_layer(layer) {
        true => layer_of(layer).delegate,
        false => std::ptr::null_mut(),
    }
}

pub(crate) fn set_delegate_of(layer: Id, delegate: Id) {
    if is_layer(layer) {
        objc::arc::store_weak(&mut layer_of(layer).delegate, delegate);
    }
}

/// Apply an `NSViewLayerContentsPlacement` to a backing layer, as AppKit maps
/// each placement to the `contentsGravity` of the same name.
pub(crate) fn set_contents_gravity_for_placement(layer: Id, placement: isize) {
    use crate::coreanimation::Gravity;
    let gravity = match placement {
        1 => Gravity::ResizeAspect,
        2 => Gravity::ResizeAspectFill,
        3 => Gravity::Center,
        4 => Gravity::Top,
        5 => Gravity::TopRight,
        6 => Gravity::Right,
        7 => Gravity::BottomRight,
        8 => Gravity::Bottom,
        9 => Gravity::BottomLeft,
        10 => Gravity::Left,
        11 => Gravity::TopLeft,
        _ => Gravity::Resize,
    };
    if is_layer(layer) {
        crate::coreanimation::set_gravity(layer, gravity);
    }
}

fn is_layer(object: Id) -> bool {
    objc::class::lookup(c"CALayer").is_some_and(|base| {
        // SAFETY: null or an object the runtime allocated.
        unsafe { objc::object::class_of(object) }
            .is_some_and(|class| class.chain().any(|candidate| std::ptr::eq(candidate, base)))
    })
}

unsafe extern "C" fn contents_scale(receiver: Id, _sel: Sel) -> f64 {
    layer_of(receiver).contents_scale
}

/// `-setContentsScale:`, which refuses a scale of zero.
///
/// A caller that reads the scale back and multiplies by it is the reason the
/// class is here at all, and a zero stored on the way in would reintroduce the
/// bug from the other side. Apple's clamps too.
unsafe extern "C" fn set_contents_scale(receiver: Id, _sel: Sel, scale: f64) {
    if scale > 0.0 {
        layer_of(receiver).contents_scale = scale;
    }
}

unsafe extern "C" fn set_autoresizing_mask(receiver: Id, _sel: Sel, mask: u32) {
    layer_of(receiver).autoresizing_mask = mask;
}

unsafe extern "C" fn autoresizing_mask(receiver: Id, _sel: Sel) -> u32 {
    layer_of(receiver).autoresizing_mask
}

unsafe extern "C" fn set_opaque(receiver: Id, _sel: Sel, opaque: u8) {
    let changed = (layer_of(receiver).opaque != 0) != (opaque != 0);
    layer_of(receiver).opaque = u8::from(opaque != 0);
    if changed {
        crate::coreanimation::changed(receiver);
    }
}

unsafe extern "C" fn is_opaque(receiver: Id, _sel: Sel) -> u8 {
    layer_of(receiver).opaque
}

unsafe extern "C" fn bounds(receiver: Id, _sel: Sel) -> NSRect {
    layer_of(receiver).bounds
}

unsafe extern "C" fn set_bounds(receiver: Id, _sel: Sel, bounds: NSRect) {
    store_bounds(receiver, bounds);
    crate::coreanimation::changed(receiver);
}

unsafe extern "C" fn set_needs_display_on_bounds_change(receiver: Id, _sel: Sel, value: u8) {
    layer_of(receiver).needs_display_on_bounds_change = u8::from(value != 0);
}

unsafe extern "C" fn needs_display_on_bounds_change(receiver: Id, _sel: Sel) -> u8 {
    layer_of(receiver).needs_display_on_bounds_change
}

unsafe extern "C" fn set_delegate(receiver: Id, _sel: Sel, delegate: Id) {
    objc::arc::store_weak(&mut layer_of(receiver).delegate, delegate);
}

unsafe extern "C" fn delegate(receiver: Id, _sel: Sel) -> Id {
    layer_of(receiver).delegate
}

/// The layer's delegate, if it implements `name`.
///
/// Checked here rather than left to the send: every `CALayerDelegate` method
/// is optional, and a missing one selects a different path, not a no-op.
fn delegate_responding(receiver: Id, name: &str) -> Option<(Id, Sel)> {
    let delegate = layer_of(receiver).delegate;
    let sel = objc::sel::get(name);
    // SAFETY: null or a live object, which the weak slot guarantees.
    unsafe { objc::object::class_of(delegate) }?.method(sel)?;
    Some((delegate, sel))
}

fn send_void(receiver: Id, name: &str) {
    // SAFETY: a `void (id, SEL)` method on a live layer.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) = std::mem::transmute(objc::msg::entry());
        f(receiver, objc::sel::get(name));
    }
}

/// `-display`: the delegate's `-displayLayer:` if it has one, otherwise a
/// context sized to the bounds for `-drawInContext:`.
///
/// What `-drawInContext:` draws is discarded rather than becoming the layer's
/// `contents`, which needs `CGBitmapContextCreateImage`; the calls are made
/// because guests put their state updates in them. A delegate that sets
/// `contents` itself from `-displayLayer:` is drawn.
unsafe extern "C" fn display(receiver: Id, _sel: Sel) {
    layer_of(receiver).needs_display = 0;
    if let Some((delegate, sel)) = delegate_responding(receiver, "displayLayer:") {
        // SAFETY: `-displayLayer:` is `void (id, SEL, CALayer *)`.
        unsafe {
            objc::msg_send!(delegate, sel, receiver => Id; ());
        }
        return;
    }
    if let Some((delegate, sel)) = delegate_responding(receiver, "layerWillDraw:") {
        // SAFETY: `-layerWillDraw:` is `void (id, SEL, CALayer *)`.
        unsafe {
            objc::msg_send!(delegate, sel, receiver => Id; ());
        }
    }
    let layer = layer_of(receiver);
    let scale = layer.contents_scale;
    let width = (layer.bounds.size.width * scale).ceil();
    let height = (layer.bounds.size.height * scale).ceil();
    if !(width >= 1.0 && height >= 1.0) {
        return;
    }
    // SAFETY: an owned buffer of the given size; 1 is premultiplied RGBA.
    let context = unsafe {
        crate::cgcontext::CGBitmapContextCreate(
            std::ptr::null_mut(),
            width as usize,
            height as usize,
            8,
            0,
            std::ptr::null(),
            1,
        )
    };
    if context.is_null() {
        return;
    }
    // SAFETY: `-drawInContext:` is `void (id, SEL, CGContextRef)`, and the
    // context is released only after the send returns.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, *const c_void) =
            std::mem::transmute(objc::msg::entry());
        f(receiver, objc::sel::get("drawInContext:"), context.cast());
        corefoundation::api::CFRelease(context);
    }
}

/// `-drawInContext:`, whose base implementation is the delegate's
/// `-drawLayer:inContext:`.
unsafe extern "C" fn draw_in_context(receiver: Id, _sel: Sel, context: *const c_void) {
    if let Some((delegate, sel)) = delegate_responding(receiver, "drawLayer:inContext:") {
        // SAFETY: `-drawLayer:inContext:` is `void (id, SEL, CALayer *, CGContextRef)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, Id, *const c_void) =
                std::mem::transmute(objc::msg::entry());
            f(delegate, sel, receiver, context);
        }
    }
}

/// `-setNeedsDisplay`. The layer is sent `-display` in the next display pass
/// of the window it is in: with its view if it is a view's own, and in
/// [`commit`] if it is somewhere below one.
unsafe extern "C" fn set_needs_display(receiver: Id, _sel: Sel) {
    let layer = layer_of(receiver);
    layer.needs_display = 1;
    if layer.view.is_null() {
        schedule_commit(receiver);
    } else {
        crate::backing::needs_display(layer.view);
    }
}

/// `-setNeedsDisplayInRect:`. A layer is displayed whole, whatever part of it
/// asked.
unsafe extern "C" fn set_needs_display_in_rect(receiver: Id, sel: Sel, _rect: NSRect) {
    // SAFETY: as this method's own caller guarantees.
    unsafe { set_needs_display(receiver, sel) };
}

/// Have the layer tree `layer` is in committed in the next display pass, if a
/// view shows it.
fn schedule_commit(layer: Id) {
    let view = crate::coreanimation::owning_view(layer);
    if !view.is_null() {
        crate::backing::layers_need_commit(view);
    }
}

/// Have `layer` lay its sublayers out in the next display pass, as Core
/// Animation does when its bounds or its sublayers change.
pub(crate) fn invalidate_layout(layer: Id) {
    if is_layer(layer) {
        layer_of(layer).needs_layout = 1;
        schedule_commit(layer);
    }
}

/// Lay out, then display, each layer of `root`'s tree that needs it: the half
/// of a transaction's commit that calls into the program. Layers of other
/// views are those views' to commit.
pub(crate) fn commit(root: Id) {
    for_each_in_tree(root, &mut |layer| {
        // SAFETY: a live layer.
        unsafe { layout_if_needed(layer, objc::sel::get("layoutIfNeeded")) };
    });
    for_each_in_tree(root, &mut |layer| {
        // SAFETY: a live layer.
        unsafe { display_if_needed(layer, objc::sel::get("displayIfNeeded")) };
    });
}

/// Calls `f` on `root` and the layers below it, parents first, each kept alive
/// across its call. `f` may change the tree: sublayers are read after it.
fn for_each_in_tree(root: Id, f: &mut dyn FnMut(Id)) {
    if !is_layer(root) {
        return;
    }
    objc::arc::retain(root);
    f(root);
    let sublayers = crate::coreanimation::retained_sublayers(root);
    for layer in sublayers {
        if layer_of(layer).view.is_null() {
            for_each_in_tree(layer, f);
        }
        objc::arc::release(layer);
    }
    objc::arc::release(root);
}

unsafe extern "C" fn needs_display(receiver: Id, _sel: Sel) -> u8 {
    layer_of(receiver).needs_display
}

/// `-displayIfNeeded`.
unsafe extern "C" fn display_if_needed(receiver: Id, _sel: Sel) {
    if layer_of(receiver).needs_display != 0 {
        send_void(receiver, "display");
    }
}

/// `-layoutSublayers`, whose base implementation is the delegate's
/// `-layoutSublayersOfLayer:`.
unsafe extern "C" fn layout_sublayers(receiver: Id, _sel: Sel) {
    if let Some((delegate, sel)) = delegate_responding(receiver, "layoutSublayersOfLayer:") {
        // SAFETY: `-layoutSublayersOfLayer:` is `void (id, SEL, CALayer *)`.
        unsafe {
            objc::msg_send!(delegate, sel, receiver => Id; ());
        }
    }
}

unsafe extern "C" fn set_needs_layout(receiver: Id, _sel: Sel) {
    invalidate_layout(receiver);
}

unsafe extern "C" fn needs_layout(receiver: Id, _sel: Sel) -> u8 {
    layer_of(receiver).needs_layout
}

unsafe extern "C" fn layout_if_needed(receiver: Id, _sel: Sel) {
    let layer = layer_of(receiver);
    if layer.needs_layout != 0 {
        layer.needs_layout = 0;
        send_void(receiver, "layoutSublayers");
    }
}

/// The delegate's action for `key`, or null for one it leaves to the layer.
fn delegate_action(receiver: Id, key: Id) -> Id {
    let Some((delegate, sel)) = delegate_responding(receiver, "actionForLayer:forKey:") else {
        return std::ptr::null_mut();
    };
    // SAFETY: `-actionForLayer:forKey:` is `id (id, SEL, CALayer *, NSString *)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id, Id) -> Id =
            std::mem::transmute(objc::msg::entry());
        f(delegate, sel, receiver, key)
    }
}

/// `-actionForKey:`. The delegate is asked first and the `actions` dictionary
/// next, and an `NSNull` from either means "no action" without falling
/// through. Nothing animates here, so there is no default action.
unsafe extern "C" fn action_for_key(receiver: Id, _sel: Sel, key: Id) -> Id {
    let action = match delegate_action(receiver, key) {
        // SAFETY: a copied property's getter, and a dictionary or nil.
        action if action.is_null() => unsafe {
            let actions = crate::props::get_object(receiver, objc::sel::get("actions"));
            objc::msg_send!(actions, objc::sel::get("objectForKey:"), key => Id; Id)
        },
        action => action,
    };
    let null = objc::class::lookup(c"NSNull");
    // SAFETY: null or an object the delegate returned.
    match unsafe { objc::object::class_of(action) } {
        Some(class) if null.is_some_and(|null| class.chain().any(|c| std::ptr::eq(c, null))) => {
            std::ptr::null_mut()
        }
        _ => action,
    }
}

/// External Metal presenter cleanup is registered here instead of replacing
/// the guest CALayer deallocator: AppKit must still release its device and
/// weak delegate in the normal order.
static METAL_VIEW_HOOKS: std::sync::Mutex<Vec<fn(Id)>> = std::sync::Mutex::new(Vec::new());

/// A callback on every CAMetalLayer/NSView attachment change. The native
/// presenter uses this to retire stale SDL views even when the old CALayer is
/// legitimately retained by the guest. Callbacks run without the hook lock.
pub fn add_metal_view_hook(hook: fn(Id)) {
    let mut hooks = METAL_VIEW_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    if !hooks.iter().any(|item| std::ptr::fn_addr_eq(*item, hook)) {
        hooks.push(hook);
    }
}

static METAL_DEALLOC_HOOKS: std::sync::Mutex<Vec<fn(Id)>> = std::sync::Mutex::new(Vec::new());

pub fn add_metal_dealloc_hook(hook: fn(Id)) {
    let mut hooks = METAL_DEALLOC_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !hooks
        .iter()
        .any(|existing| std::ptr::fn_addr_eq(*existing, hook))
    {
        hooks.push(hook);
    }
}

/// `-dealloc`, which must unregister the weak delegate slot before the memory
/// holding it is freed.
unsafe extern "C" fn dealloc(receiver: Id, _sel: Sel) {
    crate::coreanimation::forget(receiver);
    objc::arc::destroy_weak(&mut layer_of(receiver).delegate);
    let mask = std::mem::replace(&mut layer_of(receiver).mask, std::ptr::null_mut());
    objc::arc::release(mask);
    if objc::class::lookup(c"CAMetalLayer").is_some_and(|metal| {
        // SAFETY: a live layer being deallocated.
        unsafe { objc::object::class_of(receiver) }.is_some_and(|class| {
            class
                .chain()
                .any(|candidate| std::ptr::eq(candidate, metal))
        })
    }) {
        // Never invoke a foreign presenter while holding the registry mutex:
        // releasing host layers can invoke arbitrary Objective-C teardown.
        let hooks = METAL_DEALLOC_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for hook in hooks {
            hook(receiver);
        }
        let device = std::mem::replace(&mut metal_layer_of(receiver).device, std::ptr::null_mut());
        objc::arc::release(device);
    }
    objc::arc::finalize(receiver);
}

/// `-setMask:`, the layer whose alpha clips this one.
///
/// Stored, retained and answered - and nothing is clipped. Nothing in this tree
/// composites a layer tree: a view draws itself, and a `CAMetalLayer` hands its
/// drawable to the window. A mask is a *property* here, which is what a program
/// that sets one, reads it back, and animates its bounds actually depends on;
/// pixels outside it are not cut, and a program whose visual effect is entirely
/// the mask gets an unclipped layer rather than a wrong one.
///
/// A layer masking *itself* is refused rather than stored: Core Animation calls
/// it undefined, and the retain it would take here is one the layer holds on
/// itself - a cycle that never comes apart. Refused quietly, because a real
/// AppKit draws such a layer wrongly rather than killing the program, and this
/// runtime has no drawing to get wrong.
unsafe extern "C" fn set_mask(receiver: Id, _sel: Sel, mask: Id) {
    if mask == receiver {
        return;
    }
    let layer = layer_of(receiver);
    if layer.mask != mask {
        let old = layer.mask;
        layer.mask = objc::arc::retain(mask);
        objc::arc::release(old);
    }
}

unsafe extern "C" fn mask(receiver: Id, _sel: Sel) -> Id {
    layer_of(receiver).mask
}

unsafe extern "C" fn set_device(receiver: Id, _sel: Sel, device: Id) {
    let layer = metal_layer_of(receiver);
    if layer.device != device {
        let old = layer.device;
        layer.device = objc::arc::retain(device);
        objc::arc::release(old);
    }
}

unsafe extern "C" fn device(receiver: Id, _sel: Sel) -> Id {
    metal_layer_of(receiver).device
}

unsafe extern "C" fn set_pixel_format(receiver: Id, _sel: Sel, format: u64) {
    metal_layer_of(receiver).pixel_format = format;
}

unsafe extern "C" fn pixel_format(receiver: Id, _sel: Sel) -> u64 {
    metal_layer_of(receiver).pixel_format
}

unsafe extern "C" fn set_drawable_size(receiver: Id, _sel: Sel, size: NSSize) {
    let old = drawable_size_cell(receiver).replace(size);
    // Under any gravity but `resize` the drawable's size decides where it
    // lands, which the compositor's scene must hear about.
    if old != size {
        crate::view::invalidate_metal_scene(false);
    }
}

/// A `CAMetalLayer`'s `-drawableSize`.
pub(crate) fn drawable_size_of(layer: Id) -> NSSize {
    drawable_size_cell(layer).get()
}

unsafe extern "C" fn drawable_size(receiver: Id, _sel: Sel) -> NSSize {
    drawable_size_cell(receiver).get()
}

unsafe extern "C" fn set_framebuffer_only(receiver: Id, _sel: Sel, value: u8) {
    metal_layer_of(receiver).framebuffer_only = value;
}

unsafe extern "C" fn framebuffer_only(receiver: Id, _sel: Sel) -> u8 {
    metal_layer_of(receiver).framebuffer_only
}

unsafe extern "C" fn set_display_sync_enabled(receiver: Id, _sel: Sel, value: u8) {
    metal_layer_of(receiver).display_sync_enabled = value;
}

unsafe extern "C" fn display_sync_enabled(receiver: Id, _sel: Sel) -> u8 {
    metal_layer_of(receiver).display_sync_enabled
}

unsafe extern "C" fn set_allows_next_drawable_timeout(receiver: Id, _sel: Sel, value: u8) {
    metal_layer_of(receiver).no_next_drawable_timeout = u8::from(value == 0);
}

unsafe extern "C" fn allows_next_drawable_timeout(receiver: Id, _sel: Sel) -> u8 {
    u8::from(metal_layer_of(receiver).no_next_drawable_timeout == 0)
}

pub(crate) fn install() {
    let class = objc::class::lookup(c"CALayer").expect("declared before its methods");
    class_methods!(class, {
        "layer" => new_layer, c"@16@0:8";
    });
    methods!(class, {
        "init" => init, c"@16@0:8";
        "contentsScale" => contents_scale, c"d16@0:8";
        "setContentsScale:" => set_contents_scale, c"v24@0:8d16";
        "autoresizingMask" => autoresizing_mask, c"I16@0:8";
        "resizeSublayersWithOldSize:" => crate::coreanimation::resize_sublayers,
            c"v32@0:8{CGSize=dd}16";
        "resizeWithOldSuperlayerSize:" => crate::coreanimation::resize_with_old_superlayer_size,
            c"v32@0:8{CGSize=dd}16";
        "setAutoresizingMask:" => set_autoresizing_mask, c"v20@0:8I16";
        "setOpaque:" => set_opaque, c"v20@0:8c16";
        "isOpaque" => is_opaque, c"c16@0:8";
        "bounds" => bounds, c"{CGRect={CGPoint=dd}{CGSize=dd}}16@0:8";
        "setBounds:" => set_bounds, c"v48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
        "mask" => mask, c"@16@0:8";
        "setMask:" => set_mask, c"v24@0:8@16";
        "delegate" => delegate, c"@16@0:8";
        "setDelegate:" => set_delegate, c"v24@0:8@16";
        "display" => display, c"v16@0:8";
        "drawInContext:" => draw_in_context, c"v24@0:8^{CGContext=}16";
        "setNeedsDisplay" => set_needs_display, c"v16@0:8";
        "setNeedsDisplayInRect:" => set_needs_display_in_rect, c"v48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
        "needsDisplay" => needs_display, c"c16@0:8";
        "setNeedsDisplayOnBoundsChange:" => set_needs_display_on_bounds_change, c"v20@0:8c16";
        "needsDisplayOnBoundsChange" => needs_display_on_bounds_change, c"c16@0:8";
        "displayIfNeeded" => display_if_needed, c"v16@0:8";
        "layoutSublayers" => layout_sublayers, c"v16@0:8";
        "setNeedsLayout" => set_needs_layout, c"v16@0:8";
        "needsLayout" => needs_layout, c"c16@0:8";
        "layoutIfNeeded" => layout_if_needed, c"v16@0:8";
        "actionForKey:" => action_for_key, c"@24@0:8@16";
        "dealloc" => dealloc, c"v16@0:8";
        // Accepted and not kept. A filter only matters when contents are
        // scaled to the bounds, and the compositor here scales with its own;
        // asynchronous drawing is a scheduling hint.
        "setMagnificationFilter:" => ignore_object, c"v24@0:8@16";
        "setMinificationFilter:" => ignore_object, c"v24@0:8@16";
        "setDrawsAsynchronously:" => ignore_flag, c"v20@0:8c16";
        // FIXME (ACCURACY): the compositor never antialiases a layer's edges,
        // so which edges may be is not kept.
        "setEdgeAntialiasingMask:" => ignore_integer, c"v20@0:8I16";
    });
    properties!(class, {
        copied "name", "setName:";
        copied "actions", "setActions:";
    });
    let metal = objc::class::lookup(c"CAMetalLayer").expect("declared before its methods");
    methods!(metal, {
        "setDevice:" => set_device, c"v24@0:8@16";
        "device" => device, c"@16@0:8";
        "setPixelFormat:" => set_pixel_format, c"v24@0:8Q16";
        "pixelFormat" => pixel_format, c"Q16@0:8";
        "setDrawableSize:" => set_drawable_size, c"v32@0:8{CGSize=dd}16";
        "drawableSize" => drawable_size, c"{CGSize=dd}16@0:8";
        "setFramebufferOnly:" => set_framebuffer_only, c"v20@0:8c16";
        "framebufferOnly" => framebuffer_only, c"c16@0:8";
        "setDisplaySyncEnabled:" => set_display_sync_enabled, c"v20@0:8c16";
        "displaySyncEnabled" => display_sync_enabled, c"c16@0:8";
        "setAllowsNextDrawableTimeout:" => set_allows_next_drawable_timeout, c"v20@0:8c16";
        "allowsNextDrawableTimeout" => allows_next_drawable_timeout, c"c16@0:8";
        // FIXME (ACCURACY): presentation never joins a Core Animation
        // transaction; the flag only reads back.
        "presentsWithTransaction" => crate::props::get_bool, c"c16@0:8";
        "setPresentsWithTransaction:" => crate::props::set_bool, c"v20@0:8c16";
        // Every drawable is presented in the colour space it was drawn in.
        "setColorspace:" => ignore_object, c"v24@0:8^{CGColorSpace=}16";
        // FIXME (ACCURACY): presentation is SDR only. SDL sets this on every
        // swapchain, and to YES only for an HDR composition it asked for.
        "setWantsExtendedDynamicRangeContent:" => ignore_flag, c"v20@0:8c16";
        // Every display here is shown standard range, so neither changes a
        // pixel; both read back.
        "preferredDynamicRange" => crate::props::get_object, c"@16@0:8";
        "setPreferredDynamicRange:" => crate::props::set_copied, c"v24@0:8@16";
        "contentsHeadroom" => crate::props::get_double, c"d16@0:8";
        "setContentsHeadroom:" => crate::props::set_double, c"v24@0:8d16";
    });
}

unsafe extern "C" fn ignore_object(_receiver: Id, _sel: Sel, _value: Id) {}

unsafe extern "C" fn ignore_flag(_receiver: Id, _sel: Sel, _value: u8) {}

unsafe extern "C" fn ignore_integer(_receiver: Id, _sel: Sel, _value: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn send_id(receiver: Id, name: &str, argument: Id) {
        // SAFETY: a `void (id, SEL, id)` method on a live layer.
        unsafe {
            objc::msg_send!(receiver, objc::sel::get(name), argument => Id; ());
        }
    }

    fn layer() -> Id {
        crate::bootstrap();
        let class = objc::class::lookup(c"CALayer").expect("CALayer");
        // SAFETY: the class this crate declared.
        unsafe { new_layer(objc::class::ptr(class) as Id, objc::sel::get("layer")) }
    }

    #[test]
    fn a_metal_layer_inherits_the_autoresizing_mask() {
        crate::bootstrap();
        let class = objc::class::lookup(c"CAMetalLayer").unwrap();
        let layer = objc::object::create_instance(class, 0);
        const WIDTH_AND_HEIGHT: u32 = (1 << 1) | (1 << 4);
        // SAFETY: CAAutoresizingMask is an unsigned int.
        unsafe {
            let set: unsafe extern "C" fn(Id, Sel, u32) = std::mem::transmute(objc::msg::entry());
            let get: unsafe extern "C" fn(Id, Sel) -> u32 = std::mem::transmute(objc::msg::entry());
            let mask = objc::sel::get("autoresizingMask");
            assert_eq!(get(layer, mask), 0);
            set(
                layer,
                objc::sel::get("setAutoresizingMask:"),
                WIDTH_AND_HEIGHT,
            );
            assert_eq!(get(layer, mask), WIDTH_AND_HEIGHT);
            objc::arc::release(layer);
        }
    }

    #[test]
    fn a_sublayer_follows_its_superlayers_size_by_its_mask() {
        const WIDTH_AND_HEIGHT: u32 = (1 << 1) | (1 << 4);
        let (parent, child, fixed) = (layer(), layer(), layer());
        for sublayer in [child, fixed] {
            send_id(parent, "addSublayer:", sublayer);
        }
        // SAFETY: CAAutoresizingMask is an unsigned int.
        unsafe {
            set_autoresizing_mask(
                child,
                objc::sel::get("setAutoresizingMask:"),
                WIDTH_AND_HEIGHT,
            )
        };
        let size = NSSize {
            width: 1200.0,
            height: 900.0,
        };
        let bounds = NSRect {
            origin: Default::default(),
            size,
        };
        // SAFETY: a layer this test made.
        unsafe { set_bounds(parent, objc::sel::get("setBounds:"), bounds) };
        assert_eq!(bounds_of(child).size, size);
        assert_eq!(bounds_of(fixed).size, NSSize::default());
    }

    /// A mask is a strong property: the layer that was set is the layer that
    /// comes back, and it survives the setter dropping its own reference.
    #[test]
    fn a_layer_keeps_the_mask_it_was_given() {
        let masked = layer();
        let first = layer();
        let second = layer();
        let get = objc::sel::get("mask");
        let set = objc::sel::get("setMask:");
        let before = objc::arc::retain_count(first);
        // SAFETY: `-mask` and `-setMask:` on layers this test made.
        unsafe {
            assert!(mask(masked, get).is_null(), "a fresh layer has no mask");
            set_mask(masked, set, first);
            assert_eq!(mask(masked, get), first);
            assert_eq!(
                objc::arc::retain_count(first),
                before + 1,
                "the layer holds the mask it was given"
            );
            // Replacing one releases the old and retains the new.
            set_mask(masked, set, second);
            assert_eq!(mask(masked, get), second);
            assert_eq!(objc::arc::retain_count(first), before);
            // Setting the same mask twice does not retain it twice.
            let held = objc::arc::retain_count(second);
            set_mask(masked, set, second);
            assert_eq!(objc::arc::retain_count(second), held);
            // And nil clears it, releasing what was there.
            set_mask(masked, set, std::ptr::null_mut());
            assert!(mask(masked, get).is_null());
            assert_eq!(objc::arc::retain_count(second), held - 1);
        }
    }

    /// A layer that masked itself would hold a reference to itself, which no
    /// release could ever reach.
    #[test]
    fn a_layer_does_not_mask_itself() {
        let layer = layer();
        let before = objc::arc::retain_count(layer);
        // SAFETY: `-setMask:` is `void (id, SEL, CALayer *)`.
        unsafe {
            set_mask(layer, objc::sel::get("setMask:"), layer);
            assert!(mask(layer, objc::sel::get("mask")).is_null());
        }
        assert_eq!(objc::arc::retain_count(layer), before, "no cycle taken");
    }

    /// The mask goes when the layer does, which is what makes the retain above
    /// an ownership rather than a leak.
    #[test]
    fn deallocating_a_layer_releases_its_mask() {
        crate::bootstrap();
        let class = objc::class::lookup(c"CALayer").expect("CALayer");
        let owner = objc::object::create_instance(class, 0);
        let mask_layer = layer();
        let held = objc::arc::retain_count(mask_layer);
        // SAFETY: `-setMask:` on a layer this test owns outright.
        unsafe { set_mask(owner, objc::sel::get("setMask:"), mask_layer) };
        assert_eq!(objc::arc::retain_count(mask_layer), held + 1);
        objc::arc::release(owner);
        assert_eq!(
            objc::arc::retain_count(mask_layer),
            held,
            "-dealloc gave the mask back"
        );
    }

    /// The whole reason the class exists: a scale of zero is what a message to
    /// nil answers, and a caller multiplying its bounds by it gets nothing.
    #[test]
    fn a_new_layer_has_a_scale_of_one() {
        let layer = layer();
        // SAFETY: a layer this test made.
        assert_eq!(unsafe { contents_scale(layer, objc::sel::get("x")) }, 1.0);
    }

    #[test]
    fn a_metal_layer_inherits_the_layer_constructor() {
        crate::bootstrap();
        let class = objc::class::lookup(c"CAMetalLayer").expect("CAMetalLayer");
        let selector = objc::sel::get("layer");
        let implementation = class
            .metaclass()
            .method(selector)
            .expect("CAMetalLayer inherits +[CALayer layer]")
            .implementation();
        // SAFETY: the inherited method is `id (Class, SEL)`.
        let call: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(implementation) };
        let object = unsafe { call(objc::class::ptr(class) as Id, selector) };
        // SAFETY: a live object returned by `+layer`.
        assert!(
            unsafe { objc::object::class_of(object) }.is_some_and(|actual| {
                actual
                    .chain()
                    .any(|candidate| std::ptr::eq(candidate, class))
            })
        );
    }

    #[test]
    fn a_scale_reads_back_and_zero_is_refused() {
        let layer = layer();
        let sel = objc::sel::get("x");
        // SAFETY: a layer this test made.
        unsafe {
            set_contents_scale(layer, sel, 2.0);
            assert_eq!(contents_scale(layer, sel), 2.0);
            set_contents_scale(layer, sel, 0.0);
            assert_eq!(contents_scale(layer, sel), 2.0, "zero must not be stored");
        }
    }

    thread_local! {
        static CALLS: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record(name: &'static str) {
        CALLS.with(|calls| calls.borrow_mut().push(name));
    }

    fn take_calls() -> Vec<&'static str> {
        CALLS.with(|calls| std::mem::take(&mut *calls.borrow_mut()))
    }

    unsafe extern "C" fn will_draw(_: Id, _: Sel, _: Id) {
        record("layerWillDraw:");
    }

    unsafe extern "C" fn draw_layer(_: Id, _: Sel, _: Id, context: *const c_void) {
        assert!(!context.is_null());
        record("drawLayer:inContext:");
    }

    unsafe extern "C" fn display_layer(_: Id, _: Sel, _: Id) {
        record("displayLayer:");
    }

    unsafe extern "C" fn layout_layer(_: Id, _: Sel, _: Id) {
        record("layoutSublayersOfLayer:");
    }

    unsafe extern "C" fn null_action(_: Id, _: Sel, _: Id, _: Id) -> Id {
        let class = objc::class::lookup(c"NSNull").expect("NSNull");
        // SAFETY: `+null` is `id (Class, SEL)`.
        unsafe { objc::msg_send!(objc::class::ptr(class) as Id, objc::sel::get("null"); Id) }
    }

    fn delegate_class(name: &std::ffi::CStr, displays: bool) -> &'static objc::class::Class {
        static REGISTERING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        crate::bootstrap();
        let _guard = REGISTERING.lock().unwrap();
        objc::class::lookup(name).unwrap_or_else(|| {
            let base = objc::class::lookup(c"NSObject").expect("NSObject");
            let class = objc::class::allocate_pair(Some(base), name, 0).expect("a fresh class");
            let add = |sel: &str, imp: *const c_void, types: &std::ffi::CStr| {
                assert!(class.add_method(objc::sel::get(sel), imp as objc::class::Imp, types));
            };
            add("layerWillDraw:", will_draw as *const c_void, c"v24@0:8@16");
            add(
                "drawLayer:inContext:",
                draw_layer as *const c_void,
                c"v32@0:8@16^v24",
            );
            add(
                "layoutSublayersOfLayer:",
                layout_layer as *const c_void,
                c"v24@0:8@16",
            );
            add(
                "actionForLayer:forKey:",
                null_action as *const c_void,
                c"@32@0:8@16@24",
            );
            if displays {
                add(
                    "displayLayer:",
                    display_layer as *const c_void,
                    c"v24@0:8@16",
                );
            }
            objc::class::register_pair(class);
            class
        })
    }

    fn layer_with_delegate(name: &std::ffi::CStr, displays: bool) -> (Id, Id) {
        let layer = layer();
        let delegate = objc::object::create_instance(delegate_class(name, displays), 0);
        // SAFETY: a layer this test made.
        unsafe { set_delegate(layer, objc::sel::get("setDelegate:"), delegate) };
        take_calls();
        (layer, delegate)
    }

    #[test]
    fn display_prefers_the_delegates_display_layer() {
        let (layer, _delegate) = layer_with_delegate(c"RosemaryDisplayingLayerDelegate", true);
        let sel = objc::sel::get("x");
        // SAFETY: a layer this test made.
        unsafe {
            set_bounds(
                layer,
                sel,
                NSRect {
                    size: NSSize {
                        width: 4.0,
                        height: 4.0,
                    },
                    ..Default::default()
                },
            );
            display(layer, sel);
        }
        assert_eq!(take_calls(), ["displayLayer:"]);
    }

    /// A commit displays a flagged layer wherever it is in the tree, and lays
    /// out one whose bounds changed, before displaying anything.
    #[test]
    fn a_commit_reaches_the_sublayers_that_need_it() {
        let (root, root_delegate) = layer_with_delegate(c"RosemaryCommitRootDelegate", false);
        let (child, child_delegate) = layer_with_delegate(c"RosemaryCommitChildDelegate", true);
        send_id(root, "addSublayer:", child);
        let mut bounds = NSRect::default();
        bounds.size.width = 8.0;
        // SAFETY: a live layer.
        unsafe { set_bounds(root, objc::sel::get("setBounds:"), bounds) };
        send_void(child, "setNeedsDisplay");
        take_calls();
        commit(root);
        assert_eq!(
            take_calls(),
            ["layoutSublayersOfLayer:", "displayLayer:"],
            "the root is laid out and the child displayed"
        );
        commit(root);
        assert!(take_calls().is_empty(), "and neither is owed again");
        for object in [root_delegate, child_delegate] {
            objc::arc::release(object);
        }
    }

    #[test]
    fn an_initialized_layer_has_the_defaults_of_a_made_one() {
        objc::bootstrap();
        crate::bootstrap();
        for name in [c"CALayer", c"CAMetalLayer"] {
            let class = objc::class::lookup(name).expect("a layer class");
            let layer = objc::object::create_instance(class, 0);
            send_void(layer, "init");
            assert_eq!(contents_scale_of(layer), 1.0);
            objc::arc::release(layer);
        }
    }

    #[test]
    fn a_layers_name_is_copied_and_read_back() {
        let layer = layer();
        let name = foundation::string::from_str("content");
        send_id(layer, "setName:", name);
        assert_eq!(crate::props::object(layer, "name"), name);
    }

    #[test]
    fn display_draws_through_the_delegate_into_a_context() {
        let (layer, delegate) = layer_with_delegate(c"RosemaryDrawingLayerDelegate", false);
        let sel = objc::sel::get("x");
        // SAFETY: a layer this test made.
        unsafe {
            assert_eq!(delegate_of(layer), delegate);
            set_bounds(
                layer,
                sel,
                NSRect {
                    size: NSSize {
                        width: 4.0,
                        height: 4.0,
                    },
                    ..Default::default()
                },
            );
            set_needs_display(layer, sel);
            display_if_needed(layer, sel);
            display_if_needed(layer, sel);
        }
        assert_eq!(take_calls(), ["layerWillDraw:", "drawLayer:inContext:"]);
    }

    #[test]
    fn layout_and_actions_consult_the_delegate() {
        let (layer, _delegate) = layer_with_delegate(c"RosemaryDrawingLayerDelegate", false);
        let sel = objc::sel::get("x");
        // SAFETY: a layer this test made.
        unsafe {
            set_needs_layout(layer, sel);
            layout_if_needed(layer, sel);
            layout_if_needed(layer, sel);
            assert!(action_for_key(layer, sel, std::ptr::null_mut()).is_null());
        }
        assert_eq!(take_calls(), ["layoutSublayersOfLayer:"]);
    }

    #[test]
    fn the_delegate_is_not_retained_and_is_zeroed_when_it_goes() {
        let (layer, delegate) = layer_with_delegate(c"RosemaryDrawingLayerDelegate", false);
        assert_eq!(objc::arc::retain_count(delegate), 1);
        objc::arc::release(delegate);
        // SAFETY: a layer this test made.
        assert!(unsafe { delegate_of(layer) }.is_null());
    }

    unsafe fn delegate_of(layer: Id) -> Id {
        // SAFETY: as the caller's.
        unsafe { delegate(layer, objc::sel::get("delegate")) }
    }
}
