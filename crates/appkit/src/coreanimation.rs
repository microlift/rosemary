//! Core Animation's layer tree and basic animations, drawn by the compositor.
//!
//! A layer here has geometry, a background colour with rounded corners,
//! `contents` (an `IOSurfaceRef`, a `CGImageRef` or an `NSImage`) placed by
//! `contentsGravity`, sublayers, `masksToBounds`, opacity and running
//! animations. That is what a program builds a progress bar, a spinner, a badge
//! or a highlight out of, and what a layer-backed view's content arrives as.
//! Borders, shadows, `contentsRect` and transforms are not fully rendered.
//! The software CA contents painter currently clips to rectangular bounds;
//! the separate retained Metal scene honors rounded `masksToBounds` ancestors.
//! Full native Core Animation masking and transforms remain unsupported.
//!
//! The state lives in side tables keyed by object address rather than in
//! `crate::layer::Layer`, whose layout a `CAMetalLayer` extends.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use corefoundation::base::CFTypeRef;
use foundation::geometry::{NSPoint, NSRect, NSSize};
use objc::object::Id;
use objc::sel::Sel;

use crate::backing::{Rect, Store};
use crate::define::{class_methods, methods};
use crate::transform3d::{self, Axis, CATransform3D};

/// The `kCAMediaTimingFunction...` names, published as data by `crate::lib`.
pub const LINEAR: &str = "linear";
pub const EASE_IN: &str = "easeIn";
pub const EASE_OUT: &str = "easeOut";
pub const EASE_IN_EASE_OUT: &str = "easeInEaseOut";
pub const DEFAULT: &str = "default";

/// `kCAFillMode...`, likewise.
pub const FILL_FORWARDS: &str = "forwards";
pub const FILL_BACKWARDS: &str = "backwards";
pub const FILL_BOTH: &str = "both";
pub const FILL_REMOVED: &str = "removed";

/// `kCAFilter...`, likewise.
pub const FILTER_NEAREST: &str = "nearest";
pub const FILTER_LINEAR: &str = "linear";
pub const FILTER_TRILINEAR: &str = "trilinear";

/// `kCAGravity...`, likewise.
pub const GRAVITIES: &[(&str, &str, Gravity)] = &[
    ("_kCAGravityCenter", "center", Gravity::Center),
    ("_kCAGravityTop", "top", Gravity::Top),
    ("_kCAGravityBottom", "bottom", Gravity::Bottom),
    ("_kCAGravityLeft", "left", Gravity::Left),
    ("_kCAGravityRight", "right", Gravity::Right),
    ("_kCAGravityTopLeft", "topLeft", Gravity::TopLeft),
    ("_kCAGravityTopRight", "topRight", Gravity::TopRight),
    ("_kCAGravityBottomLeft", "bottomLeft", Gravity::BottomLeft),
    (
        "_kCAGravityBottomRight",
        "bottomRight",
        Gravity::BottomRight,
    ),
    ("_kCAGravityResize", "resize", Gravity::Resize),
    (
        "_kCAGravityResizeAspect",
        "resizeAspect",
        Gravity::ResizeAspect,
    ),
    (
        "_kCAGravityResizeAspectFill",
        "resizeAspectFill",
        Gravity::ResizeAspectFill,
    ),
];

/// Where a layer's contents sit in its bounds. The edges are the ones a
/// person sees: `Top` is the top of the view on screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Gravity {
    #[default]
    Resize,
    ResizeAspect,
    ResizeAspectFill,
    Center,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Gravity {
    /// The gravity that lands contents where `self` would once the layer is
    /// mirrored in x and y.
    fn mirrored(self, (x, y): (bool, bool)) -> Gravity {
        use Gravity::*;
        let horizontal = |g| match (x, g) {
            (true, Left) => Right,
            (true, Right) => Left,
            (true, TopLeft) => TopRight,
            (true, TopRight) => TopLeft,
            (true, BottomLeft) => BottomRight,
            (true, BottomRight) => BottomLeft,
            (_, g) => g,
        };
        let vertical = |g| match (y, g) {
            (true, Top) => Bottom,
            (true, Bottom) => Top,
            (true, TopLeft) => BottomLeft,
            (true, BottomLeft) => TopLeft,
            (true, TopRight) => BottomRight,
            (true, BottomRight) => TopRight,
            (_, g) => g,
        };
        vertical(horizontal(self))
    }
}

/// `CACornerMask`, in the layer's own coordinates.
const MIN_X_MIN_Y_CORNER: u64 = 1 << 0;
const MAX_X_MIN_Y_CORNER: u64 = 1 << 1;
const MIN_X_MAX_Y_CORNER: u64 = 1 << 2;
const MAX_X_MAX_Y_CORNER: u64 = 1 << 3;
const ALL_CORNERS: u64 =
    MIN_X_MIN_Y_CORNER | MAX_X_MIN_Y_CORNER | MIN_X_MAX_Y_CORNER | MAX_X_MAX_Y_CORNER;

/// Rounded corners of a shape in window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rounding {
    radius: f64,
    top_left: bool,
    top_right: bool,
    bottom_left: bool,
    bottom_right: bool,
}

impl Rounding {
    /// `radius` pixels at the `masked` corners of a layer whose x axis runs
    /// rightwards on screen as `x_right` says, and y axis downwards as
    /// `y_down` says.
    fn of_layer(radius: f64, masked: u64, x_right: bool, y_down: bool) -> Rounding {
        let corner = |left: bool, top: bool| {
            let min_x = left == x_right;
            let min_y = top == y_down;
            let bit = match (min_x, min_y) {
                (true, true) => MIN_X_MIN_Y_CORNER,
                (false, true) => MAX_X_MIN_Y_CORNER,
                (true, false) => MIN_X_MAX_Y_CORNER,
                (false, false) => MAX_X_MAX_Y_CORNER,
            };
            masked & bit != 0
        };
        Rounding {
            radius: radius.max(0.0),
            top_left: corner(true, true),
            top_right: corner(false, true),
            bottom_left: corner(true, false),
            bottom_right: corner(false, false),
        }
    }

    fn is_square(&self) -> bool {
        self.radius < 0.5
            || !(self.top_left || self.top_right || self.bottom_left || self.bottom_right)
    }

    fn rounds(&self, left: bool, top: bool) -> bool {
        match (left, top) {
            (true, true) => self.top_left,
            (false, true) => self.top_right,
            (true, false) => self.bottom_left,
            (false, false) => self.bottom_right,
        }
    }
}

/// The control points of each named timing function, as Apple defines them.
fn named_timing(name: &str) -> Option<[f64; 4]> {
    Some(match name {
        LINEAR => [0.0, 0.0, 1.0, 1.0],
        EASE_IN => [0.42, 0.0, 1.0, 1.0],
        EASE_OUT => [0.0, 0.0, 0.58, 1.0],
        EASE_IN_EASE_OUT => [0.42, 0.0, 0.58, 1.0],
        DEFAULT => [0.25, 0.1, 0.25, 1.0],
        _ => return None,
    })
}

//
// Layers
//

struct Node {
    position: NSPoint,
    anchor: NSPoint,
    /// Premultiplied-later straight RGBA, or `None` for no background.
    background: Option<[f64; 4]>,
    /// The `CGColorRef` `-backgroundColor` answers, retained.
    background_object: usize,
    /// Retained.
    sublayers: Vec<usize>,
    superlayer: usize,
    masks_to_bounds: bool,
    hidden: bool,
    opacity: f64,
    /// `-cornerRadius`, in points.
    corner_radius: f64,
    /// `-zPosition`, which orders this layer among its siblings when drawn.
    z_position: f64,
    /// Metadata affecting CA sublayers may alter an ancestor's raster image,
    /// even though that sublayer's own opacity is a scene-only property.
    metadata_revision: u64,
    animations: Vec<(String, Running)>,
    /// `-contents`, retained. A surface also holds a use count while it is
    /// here, which is what tells its owner it is on screen.
    contents: usize,
    contents_revision: u64,
    active_contents_reads: usize,
    /// Advance after each completed compositor contents read, including draws
    /// which began before an overlapping setContents: assignment.
    completed_contents_reads: u64,
    surface_snapshot: Option<iosurface::Snapshot>,
    surface_publication: Option<iosurface::Publication>,
    surface_retry: bool,
    /// The GPU scene last showed the contents straight from the surface's
    /// memory, so new ones need no snapshot.
    shown_from_memory: bool,
    /// Pixels of `surface_snapshot` changed since the compositor last took damage.
    contents_delta: Vec<Rect>,
    /// Names the picture in `surface_snapshot`, for a GPU source made of it.
    gpu_picture: u64,
    /// Since picture `.0`, the snapshot's pixels changed only within `.1`.
    gpu_damage: Option<(u64, Rect)>,
    /// The scene revision last handed out, the crop and the picture it showed.
    gpu_published: Option<(u64, Rect, u64)>,
    gravity: Gravity,
    /// `contents` as premultiplied BGRA, for the kinds that are not already:
    /// the object it was made from, its width and height, and its pixels.
    decoded: Option<(usize, usize, usize, Vec<u8>)>,
    /// Applied about the anchor point.
    transform: CATransform3D,
    /// Applied to the sublayers, about the anchor point.
    sublayer_transform: CATransform3D,
    /// The sublayers' y axis runs the other way through the bounds.
    geometry_flipped: bool,
    /// `kCALayer...Corner` bits naming the corners `cornerRadius` rounds.
    masked_corners: u64,
    /// The contents' alpha is ignored and the layer is drawn opaque.
    contents_opaque: bool,
    /// The part of the contents shown, in units of their size.
    contents_rect: NSRect,
    /// A `CATransformLayer`: opacity applies to each sublayer, not to a group.
    transform_only: bool,
}

/// All of a layer's contents, as `-contentsRect` names it.
const WHOLE_CONTENTS: NSRect = NSRect {
    origin: NSPoint { x: 0.0, y: 0.0 },
    size: NSSize {
        width: 1.0,
        height: 1.0,
    },
};

impl Default for Node {
    fn default() -> Node {
        Node {
            position: NSPoint::default(),
            anchor: NSPoint { x: 0.5, y: 0.5 },
            background: None,
            background_object: 0,
            sublayers: Vec::new(),
            superlayer: 0,
            masks_to_bounds: false,
            hidden: false,
            opacity: 1.0,
            corner_radius: 0.0,
            z_position: 0.0,
            metadata_revision: 0,
            animations: Vec::new(),
            contents: 0,
            contents_revision: 0,
            active_contents_reads: 0,
            completed_contents_reads: 0,
            surface_snapshot: None,
            surface_publication: None,
            surface_retry: false,
            shown_from_memory: false,
            contents_delta: Vec::new(),
            gpu_picture: 0,
            gpu_damage: None,
            gpu_published: None,
            gravity: Gravity::Resize,
            decoded: None,
            transform: transform3d::IDENTITY,
            sublayer_transform: transform3d::IDENTITY,
            geometry_flipped: false,
            masked_corners: ALL_CORNERS,
            contents_opaque: false,
            contents_rect: WHOLE_CONTENTS,
            transform_only: false,
        }
    }
}

/// An animation as `-addAnimation:forKey:` copied it, and when it began.
struct Running {
    /// The object added, retained so `-animationForKey:` can answer it.
    object: usize,
    spec: Spec,
    start: f64,
}

static NODES: Mutex<Option<HashMap<usize, Node>>> = Mutex::new(None);

/// Only layers animating presentation properties consumed by retained Metal.
/// Static windows never scan their full CA hierarchy in the event pump.
static SCENE_ANIMATION_LAYERS: std::sync::LazyLock<Mutex<std::collections::HashSet<usize>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));
static SCENE_ANIMATION_COUNT: AtomicUsize = AtomicUsize::new(0);

fn update_scene_animation_registry(layer: Id) {
    let active = read_node(layer, |node| {
        node.is_some_and(|node| {
            node.animations
                .iter()
                .any(|(_, a)| is_animatable(&a.spec.key_path))
        })
    });
    let mut registered = SCENE_ANIMATION_LAYERS
        .lock()
        .expect("CA scene animation registry");
    if active {
        registered.insert(layer as usize);
    } else {
        registered.remove(&(layer as usize));
    }
    SCENE_ANIMATION_COUNT.store(registered.len(), Ordering::Release);
}

fn with_node<T>(layer: Id, f: impl FnOnce(&mut Node) -> T) -> T {
    let mut nodes = NODES.lock().unwrap_or_else(|e| e.into_inner());
    f(nodes
        .get_or_insert_with(HashMap::new)
        .entry(layer as usize)
        .or_default())
}

fn read_node<T>(layer: Id, f: impl FnOnce(Option<&Node>) -> T) -> T {
    let nodes = NODES.lock().unwrap_or_else(|e| e.into_inner());
    f(nodes
        .as_ref()
        .and_then(|nodes| nodes.get(&(layer as usize))))
}

/// Drop a layer's tree state as it is deallocated.
pub(crate) fn forget(layer: Id) {
    let node = NODES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|nodes| nodes.remove(&(layer as usize)));
    let Some(node) = node else {
        return;
    };
    {
        let mut registered = SCENE_ANIMATION_LAYERS
            .lock()
            .expect("CA scene animation registry");
        registered.remove(&(layer as usize));
        SCENE_ANIMATION_COUNT.store(registered.len(), Ordering::Release);
    }
    for sublayer in &node.sublayers {
        with_node(*sublayer as Id, |child| child.superlayer = 0);
        objc::arc::release(*sublayer as Id);
    }
    for (_, running) in &node.animations {
        objc::arc::release(running.object as Id);
    }
    objc::arc::release(node.background_object as Id);
    count_surface_layers(0, node.contents);
    let_go_of_contents(node.contents);
}

/// The layer at the top of `layer`'s tree.
/// Local CA state up to (but excluding) the nearest ancestor NSView layer.
/// When that ancestor also appears in the child's CA superlayer chain its
/// opacity has already been applied by the parent view traversal.
/// A missing ancestor link is intentional: NSView backing layers need not be
/// structurally linked as Core Animation superlayers.
pub(crate) fn scene_properties_below(layer: Id, ancestor: Id, now: f64) -> (bool, f32) {
    scene_properties_below_excluding(layer, ancestor, now, &[])
}

/// `layer`'s own presented opacity, as [`scene_properties_below`] counts it.
pub(crate) fn own_scene_opacity(layer: Id, now: f64) -> f32 {
    let superlayer = read_node(layer, |node| node.map_or(0, |node| node.superlayer));
    scene_properties_below(layer, superlayer as Id, now).1
}

pub(crate) fn scene_properties_below_excluding(
    layer: Id,
    ancestor: Id,
    now: f64,
    group_ids: &[usize],
) -> (bool, f32) {
    let nodes = NODES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(nodes) = nodes.as_ref() else {
        return (false, 1.0);
    };
    let mut at = layer as usize;
    let mut opacity = 1.0f64;
    let mut hidden = false;
    for _ in 0..256 {
        if at == 0 || (!ancestor.is_null() && at == ancestor as usize) {
            break;
        }
        let Some(node) = nodes.get(&at) else { break };
        hidden |= node.hidden;
        if !group_ids.contains(&at) {
            opacity *= presented(&node.animations, "opacity", node.opacity, now);
        }
        at = node.superlayer;
    }
    (hidden, opacity.clamp(0.0, 1.0) as f32)
}

/// Masks in the actual CALayer chain between a view's backing layer and
/// its enclosing view-associated backing layer. Each rectangle is in the
/// enclosing layer's bounds coordinates. NSView clipping alone misses these
/// guest-inserted intermediate superlayers.
pub(crate) fn scene_masks_below(layer: Id, ancestor: Id, now: f64) -> Vec<(NSRect, f64)> {
    if layer.is_null() || ancestor.is_null() || layer == ancestor {
        return Vec::new();
    }
    let mut ids = Vec::new();
    read_all_nodes(|nodes| {
        let mut at = layer as usize;
        for _ in 0..256 {
            if at == ancestor as usize {
                break;
            }
            let Some(node) = nodes.get(&at) else {
                return;
            };
            ids.push(at);
            at = node.superlayer;
        }
        if at != ancestor as usize {
            ids.clear();
        }
    });
    if ids.is_empty() {
        return Vec::new();
    }
    // Outermost frame coordinates are already relative to ancestor bounds.
    // The projection into window pixels subtracts that bounds origin once.
    let mut space = Space::translation(NSPoint::default());
    let mut result = Vec::new();
    // Outermost to innermost: each child's frame is expressed in the bounds
    // coordinates of its immediate CA parent, not the NSView tree.
    for id in ids.into_iter().rev() {
        let node = presentation(id as Id, now);
        let Some(own) = node.own_space(&space) else {
            break;
        };
        if id != layer as usize && node.masks_to_bounds {
            result.push((own.map_rect(node.bounds()), node.corner_radius));
        }
        let Some(inner) = node.sublayer_space(&own) else {
            break;
        };
        space = inner;
    }
    result
}

pub(crate) fn scene_has_rounded_masks_below(layer: Id, ancestor: Id) -> bool {
    scene_masks_below(layer, ancestor, darwin::mach::media_time())
        .iter()
        .any(|(_, radius)| *radius > 0.0)
}

/// Value-only CA presentation properties consumed by the Metal scene.
/// A superlayer's visibility and opacity apply to its entire subtree, just as
/// an enclosing NSView's properties do. Traverse a single immutable snapshot
/// under one lock to avoid mixing two layer-tree revisions.
/// Whether this CA layer clips the sublayers/views it contains. The AppKit
/// scene snapshots the boolean on its mutator thread, not on the GPU worker.
pub(crate) fn scene_masks_to_bounds(layer: Id) -> bool {
    read_node(layer, |node| node.is_some_and(|node| node.masks_to_bounds))
}

/// Whether `layer`'s sublayers are blended together before its opacity applies.
pub(crate) fn composites_as_group(layer: Id) -> bool {
    read_node(layer, |node| node.is_none_or(|node| !node.transform_only))
}

pub(crate) fn scene_corner_radius(layer: Id) -> f64 {
    read_node(layer, |node| node.map_or(0.0, |node| node.corner_radius))
}

#[cfg(test)]
pub(crate) fn scene_hidden(layer: Id) -> bool {
    let nodes = NODES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(nodes) = nodes.as_ref() else {
        return false;
    };
    let mut at = layer as usize;
    for _ in 0..256 {
        let Some(node) = nodes.get(&at) else { break };
        if node.hidden {
            return true;
        }
        if node.superlayer == 0 {
            break;
        }
        at = node.superlayer;
    }
    false
}

#[cfg(test)]
pub(crate) fn scene_opacity(layer: Id) -> f32 {
    let nodes = NODES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(nodes) = nodes.as_ref() else {
        return 1.0;
    };
    let mut at = layer as usize;
    let mut opacity = 1.0f64;
    for _ in 0..256 {
        let Some(node) = nodes.get(&at) else { break };
        opacity *= node.opacity;
        if node.superlayer == 0 {
            break;
        }
        at = node.superlayer;
    }
    opacity.clamp(0.0, 1.0) as f32
}

#[cfg(test)]
pub(crate) fn set_underlay_animation_for_test(layer: Id, fraction: Option<f64>) {
    with_node(layer, |node| {
        node.background = Some([1.0, 0.0, 0.0, 1.0]);
        node.animations.clear();
        if let Some(fraction) = fraction {
            node.animations.push((
                "underlay-opacity".into(),
                Running {
                    object: 0,
                    spec: Spec {
                        key_path: "opacity".into(),
                        from: Some(0.0),
                        to: Some(1.0),
                        duration: 20.0,
                        ..Spec::default()
                    },
                    start: darwin::mach::media_time() - 20.0 * fraction,
                },
            ));
        }
    });
    update_scene_animation_registry(layer);
}

#[cfg(test)]
pub(crate) unsafe fn set_opacity_for_test(layer: Id, opacity: f32) {
    unsafe { set_opacity(layer, objc::sel::get("setOpacity:"), opacity) };
}

/// Resolve CA ancestry by its synchronized side-table identifiers only.
/// A queued change never keeps or dereferences a guest Objective-C pointer.
fn scene_root_key(nodes: &HashMap<usize, Node>, layer: usize) -> usize {
    let mut at = layer;
    for _ in 0..256 {
        let Some(node) = nodes.get(&at) else { break };
        if node.superlayer == 0 {
            break;
        }
        at = node.superlayer;
    }
    at
}

/// Source-local raster revision. A mutation in another window cannot force
/// this view to repaint its unchanged immutable CPU capture.
pub(crate) fn native_scene_content_revision(layer: Id) -> u64 {
    read_node(layer, |node| node.map_or(0, |node| node.contents_revision))
}

/// Only descendants contribute their metadata to an ancestor's CPU pixels.
/// Root opacity/clip/position is applied by the GPU scene placement instead.
pub(crate) fn native_scene_descendant_revision(layer: Id) -> u64 {
    if layer.is_null() {
        return 0;
    }
    read_all_nodes(|nodes| {
        fn fold(nodes: &HashMap<usize, Node>, id: usize, depth: usize) -> u64 {
            if depth >= 64 {
                return 0;
            }
            let Some(node) = nodes.get(&id) else {
                return 0;
            };
            (node.contents_revision ^ node.metadata_revision.wrapping_mul(0x9e3779b97f4a7c15))
                ^ node
                    .sublayers
                    .iter()
                    .enumerate()
                    .fold(0u64, |sum, (index, child)| {
                        sum.wrapping_add(
                            (index as u64 + 1).wrapping_mul(0xbf58476d1ce4e5b9)
                                ^ fold(nodes, *child, depth + 1),
                        )
                    })
        }
        nodes.get(&(layer as usize)).map_or(0, |node| {
            node.sublayers
                .iter()
                .enumerate()
                .fold(0u64, |sum, (index, child)| {
                    sum.wrapping_add(
                        (index as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15)
                            ^ fold(nodes, *child, 1),
                    )
                })
        })
    })
}

/// Revision of a view's whole raster underlay, including root contents.
/// Unlike the process-wide epoch, independent foreground siblings do not
/// invalidate a different view's already accepted bottom image.
pub(crate) fn native_scene_tree_revision(layer: Id) -> u64 {
    if layer.is_null() {
        return 0;
    }
    read_all_nodes(|nodes| {
        fn fold(nodes: &HashMap<usize, Node>, id: usize, depth: usize) -> u64 {
            if depth >= 64 {
                return 0;
            }
            let Some(node) = nodes.get(&id) else {
                return 0;
            };
            let mut value =
                node.contents_revision ^ node.metadata_revision.wrapping_mul(0x9e3779b97f4a7c15);
            for (index, child) in node.sublayers.iter().enumerate() {
                value = value.wrapping_add(
                    ((index as u64) + 1).wrapping_mul(0xbf58476d1ce4e5b9)
                        ^ fold(nodes, *child, depth + 1),
                );
            }
            value
        }
        fold(nodes, layer as usize, 0)
    })
}

/// The view's root opacity is applied by the Metal scene, but animation of a
/// descendant, its color or its transform changes the CPU-rendered pixels.
/// Such images must not be memoized using the unchanged model content epoch.
pub(crate) fn native_scene_content_animating(layer: Id, now: f64) -> bool {
    scene_content_animating(layer, now, false)
}

/// Unlike independently composed native sources, flattened backgrounds have
/// already applied their root CA opacity to pixels below the Metal drawable.
pub(crate) fn flattened_underlay_content_animating(layer: Id, now: f64) -> bool {
    scene_content_animating(layer, now, true)
}

fn scene_content_animating(layer: Id, now: f64, root_opacity: bool) -> bool {
    if layer.is_null() {
        return false;
    }
    read_all_nodes(|nodes| {
        fn visit(
            nodes: &HashMap<usize, Node>,
            id: usize,
            root: bool,
            root_opacity: bool,
            now: f64,
            depth: usize,
        ) -> bool {
            if depth >= 64 {
                return false;
            }
            let Some(node) = nodes.get(&id) else {
                return false;
            };
            node.animations.iter().any(|(_, running)| {
                (root_opacity || !root || running.spec.key_path != "opacity")
                    && !progress(&running.spec, running.start, now).1
            }) || node
                .sublayers
                .iter()
                .any(|child| visit(nodes, *child, false, root_opacity, now, depth + 1))
        }
        visit(nodes, layer as usize, true, root_opacity, now, 0)
    })
}

pub(crate) fn changed(layer: Id) {
    // Conservative content invalidation for CA background, contents and
    // subtree changes. Metadata-only setters call changed_metadata instead.
    with_node(layer, |node| {
        node.contents_revision = node.contents_revision.wrapping_add(1);
    });
    changed_metadata(layer);
}

/// Past this many pending rectangles a layer merges them into one.
const MAX_CONTENTS_DELTAS: usize = 16;

/// `layer`'s new contents differ from the old only within `delta`, in the
/// contents' own pixels.
fn push_contents_delta(node: &mut Node, mut delta: Rect) {
    if node.contents_delta.len() >= MAX_CONTENTS_DELTAS {
        let all = node.contents_delta.drain(..);
        delta = all.fold(delta, |all, rect| all.union(&rect));
    }
    node.contents_delta.push(delta);
}

fn invalidate_contents(layer: Id) {
    // Window compose never draws a Metal view's tree, so nothing would take
    // the rectangle there. A node still in the table is a layer not yet freed.
    let (root, under_metal) = read_all_nodes(|nodes| {
        let above = |at: &usize| {
            nodes
                .get(at)
                .map(|node| node.superlayer)
                .filter(|&at| at != 0)
        };
        let under_metal = std::iter::successors(Some(layer as usize), above)
            .take(256)
            .any(|at| crate::layer::is_metal(at as Id));
        (scene_root_key(nodes, layer as usize), under_metal)
    });
    match under_metal {
        true => crate::view::invalidate_ca_layer(root),
        false => crate::view::invalidate_ca_layer_contents(root),
    }
}

fn changed_contents_within(layer: Id, delta: Rect) {
    with_node(layer, |node| {
        node.contents_revision = node.contents_revision.wrapping_add(1);
        node.metadata_revision = node.metadata_revision.wrapping_add(1);
        push_contents_delta(node, delta);
    });
    invalidate_contents(layer);
}

fn changed_metadata(layer: Id) {
    // A root's metadata is composited in the GPU scene, but an embedded CA
    // descendant's metadata changes the native source pixels of that root.
    if let Some(node) = NODES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|nodes| nodes.get_mut(&(layer as usize)))
    {
        node.metadata_revision = node.metadata_revision.wrapping_add(1);
    }
    let root = read_all_nodes(|nodes| scene_root_key(nodes, layer as usize));
    crate::view::invalidate_ca_layer(root);
}

/// Whether a currently progressing CA presentation animation needs a retained
/// scene at the next video-thread pump, independent of drawable submissions.
pub(crate) fn scene_animation_roots(now: f64) -> Vec<usize> {
    if SCENE_ANIMATION_COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    // Snapshot only registered layer IDs, not the full CA hierarchy. Never
    // hold the registry lock while reading NODES or evaluating animations.
    let ids: Vec<_> = SCENE_ANIMATION_LAYERS
        .lock()
        .expect("CA scene animation registry")
        .iter()
        .copied()
        .collect();
    let (mut active, expired) = read_all_nodes(|nodes| {
        let mut active = Vec::new();
        let mut expired = Vec::new();
        for id in &ids {
            let running = nodes.get(id).is_some_and(|node| {
                node.animations.iter().any(|(_, animation)| {
                    is_animatable(&animation.spec.key_path)
                        && !progress(&animation.spec, animation.start, now).1
                })
            });
            if running {
                active.push(scene_root_key(nodes, *id));
            } else {
                expired.push(*id);
            }
        }
        (active, expired)
    });
    if !expired.is_empty() {
        // A completed position/bounds animation restores model geometry
        // even if an unrelated animation remains live. Schedule the exact
        // owner's final frame before removing its registry entry.
        active.extend(read_all_nodes(|nodes| {
            expired
                .iter()
                .map(|id| scene_root_key(nodes, *id))
                .collect::<Vec<_>>()
        }));
        let mut registered = SCENE_ANIMATION_LAYERS
            .lock()
            .expect("CA scene animation registry");
        // A new animation may have been added after the node snapshot.
        // Re-check only expired IDs, preserving a concurrent replacement.
        let expired: Vec<_> = read_all_nodes(|nodes| {
            expired
                .into_iter()
                .filter(|id| {
                    !nodes.get(id).is_some_and(|node| {
                        node.animations.iter().any(|(_, a)| {
                            is_animatable(&a.spec.key_path) && !progress(&a.spec, a.start, now).1
                        })
                    })
                })
                .collect()
        });
        for id in expired {
            registered.remove(&id);
        }
        SCENE_ANIMATION_COUNT.store(registered.len(), Ordering::Release);
    }
    active
}

/// `sublayers` in the order they are drawn: by `zPosition`, and in array
/// order among equals, as Core Animation draws them.
fn drawing_order(nodes: &HashMap<usize, Node>, sublayers: &[usize]) -> Vec<usize> {
    let z = |layer: &usize| nodes.get(layer).map_or(0.0, |node| node.z_position);
    let mut ordered = sublayers.to_vec();
    ordered.sort_by(|a, b| z(a).total_cmp(&z(b)));
    ordered
}

fn read_all_nodes<T>(f: impl FnOnce(&HashMap<usize, Node>) -> T) -> T {
    let nodes = NODES.lock().unwrap_or_else(|e| e.into_inner());
    match nodes.as_ref() {
        Some(nodes) => f(nodes),
        None => f(&HashMap::new()),
    }
}

unsafe extern "C" fn frame(receiver: Id, _sel: Sel) -> NSRect {
    frame_of(receiver)
}

/// `-frame`: the bounds as the transform, about the anchor point, leaves
/// them in the superlayer.
fn frame_of(receiver: Id) -> NSRect {
    let bounds = crate::layer::bounds_of(receiver);
    let (position, anchor, transform) = read_node(receiver, |node| {
        node.map_or(
            (
                NSPoint::default(),
                NSPoint { x: 0.5, y: 0.5 },
                transform3d::IDENTITY,
            ),
            |node| (node.position, node.anchor, node.transform),
        )
    });
    let around_anchor = NSRect {
        origin: NSPoint {
            x: -anchor.x * bounds.size.width,
            y: -anchor.y * bounds.size.height,
        },
        size: bounds.size,
    };
    // SAFETY: pure geometry.
    let moved = unsafe {
        crate::cgcontext::CGRectApplyAffineTransform(
            around_anchor,
            transform3d::CATransform3DGetAffineTransform(transform),
        )
    };
    NSRect {
        origin: NSPoint {
            x: position.x + moved.origin.x,
            y: position.y + moved.origin.y,
        },
        size: moved.size,
    }
}

/// `-setFrame:`: the bounds take the size, and the position is placed so the
/// anchor point lands where the frame puts it.
unsafe extern "C" fn set_frame(receiver: Id, _sel: Sel, frame: NSRect) {
    let mut bounds = crate::layer::bounds_of(receiver);
    bounds.size = frame.size;
    crate::layer::set_bounds_of(receiver, bounds);
    with_node(receiver, |node| {
        node.position = anchored(frame, node.anchor)
    });
    changed(receiver);
}

/// Where a layer whose frame is `frame` has its position.
fn anchored(frame: NSRect, anchor: NSPoint) -> NSPoint {
    NSPoint {
        x: frame.origin.x + anchor.x * frame.size.width,
        y: frame.origin.y + anchor.y * frame.size.height,
    }
}

/// Move `layer` so its frame starts where `frame` does, for a layer whose
/// bounds already have `frame`'s size: the half of `-setFrame:` that is not
/// the bounds.
pub(crate) fn set_position_for_frame(layer: Id, frame: NSRect) {
    let moved = with_node(layer, |node| {
        let position = anchored(frame, node.anchor);
        std::mem::replace(&mut node.position, position) != position
    });
    if moved {
        changed_metadata(layer);
    }
}

unsafe extern "C" fn position(receiver: Id, _sel: Sel) -> NSPoint {
    read_node(receiver, |node| {
        node.map_or(NSPoint::default(), |node| node.position)
    })
}

unsafe extern "C" fn set_position(receiver: Id, _sel: Sel, position: NSPoint) {
    with_node(receiver, |node| node.position = position);
    changed_metadata(receiver);
}

unsafe extern "C" fn anchor_point(receiver: Id, _sel: Sel) -> NSPoint {
    read_node(receiver, |node| {
        node.map_or(NSPoint { x: 0.5, y: 0.5 }, |node| node.anchor)
    })
}

unsafe extern "C" fn set_anchor_point(receiver: Id, _sel: Sel, anchor: NSPoint) {
    with_node(receiver, |node| node.anchor = anchor);
    changed_metadata(receiver);
}

unsafe extern "C" fn background_color(receiver: Id, _sel: Sel) -> CFTypeRef {
    read_node(receiver, |node| {
        node.map_or(std::ptr::null(), |node| node.background_object as CFTypeRef)
    })
}

/// `-setBackgroundColor:`, a `CGColorRef`.
unsafe extern "C" fn set_background_color(receiver: Id, _sel: Sel, color: CFTypeRef) {
    // SAFETY: null or a `CGColor`.
    let components = unsafe { crate::cgcontext::CGColorGetComponents(color) };
    let background = (!components.is_null()).then(|| {
        // SAFETY: a colour here always has four components.
        let c = unsafe { std::slice::from_raw_parts(components, 4) };
        [c[0], c[1], c[2], c[3]]
    });
    let retained = objc::arc::retain(color as Id) as usize;
    let old = with_node(receiver, |node| {
        node.background = background;
        std::mem::replace(&mut node.background_object, retained)
    });
    objc::arc::release(old as Id);
    changed(receiver);
}

unsafe extern "C" fn sublayers(receiver: Id, _sel: Sel) -> Id {
    let children: Vec<CFTypeRef> = read_node(receiver, |node| {
        node.map_or_else(Vec::new, |node| {
            node.sublayers.iter().map(|l| *l as CFTypeRef).collect()
        })
    });
    if children.is_empty() {
        return std::ptr::null_mut();
    }
    let array = corefoundation::collections::new_array(
        &children,
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    // SAFETY: a fresh array.
    unsafe { corefoundation::api::CFAutorelease(array) as Id }
}

unsafe extern "C" fn superlayer(receiver: Id, _sel: Sel) -> Id {
    read_node(receiver, |node| node.map_or(0, |node| node.superlayer)) as Id
}

/// Take `layer` out of its superlayer's list, releasing the list's reference.
fn detach(layer: Id) {
    let parent = with_node(layer, |node| std::mem::take(&mut node.superlayer));
    if parent == 0 {
        return;
    }
    let removed = with_node(parent as Id, |node| {
        let before = node.sublayers.len();
        node.sublayers.retain(|child| *child != layer as usize);
        before != node.sublayers.len()
    });
    changed(parent as Id);
    if removed {
        objc::arc::release(layer);
    }
}

/// The view whose layer tree `layer` is in, or null.
pub(crate) fn owning_view(layer: Id) -> Id {
    read_all_nodes(|nodes| {
        let above = |at: &usize| {
            nodes
                .get(at)
                .map(|node| node.superlayer)
                .filter(|&at| at != 0)
        };
        std::iter::successors(Some(layer as usize), above)
            .take(256)
            // SAFETY: the layer itself, and layers in the table, which leave
            // it before they are freed.
            .map(|at| unsafe { crate::layer::view_of(at as Id) })
            .find(|view| !view.is_null())
            .unwrap_or(std::ptr::null_mut())
    })
}

/// `layer`'s sublayers in order, each retained for the caller.
pub(crate) fn retained_sublayers(layer: Id) -> Vec<Id> {
    read_node(layer, |node| {
        node.map_or_else(Vec::new, |node| {
            node.sublayers
                .iter()
                .map(|&sublayer| objc::arc::retain(sublayer as Id))
                .collect()
        })
    })
}

/// `-resizeSublayersWithOldSize:`.
pub(crate) unsafe extern "C" fn resize_sublayers(receiver: Id, _sel: Sel, old: NSSize) {
    let resize = objc::sel::get("resizeWithOldSuperlayerSize:");
    for sublayer in retained_sublayers(receiver) {
        // SAFETY: `-resizeWithOldSuperlayerSize:` is `void (id, SEL, CGSize)`
        // on a layer held across the call.
        unsafe {
            objc::msg_send!(sublayer, resize, old => NSSize; ());
            objc::arc::release(sublayer);
        }
    }
}

/// `-resizeWithOldSuperlayerSize:`: put this layer where its autoresizing mask
/// says, its superlayer having been `old`.
pub(crate) unsafe extern "C" fn resize_with_old_superlayer_size(
    receiver: Id,
    _sel: Sel,
    old: NSSize,
) {
    let superlayer = read_node(receiver, |node| node.map_or(0, |node| node.superlayer)) as Id;
    if superlayer.is_null() {
        return;
    }
    let before = frame_of(receiver);
    let new = crate::layer::bounds_of(superlayer).size;
    let mask = crate::layer::autoresizing_mask_of(receiver);
    let after = crate::view::autoresized(mask as usize, before, old, new);
    if after != before {
        // SAFETY: `-setFrame:` is `void (id, SEL, CGRect)`.
        unsafe { objc::msg_send!(receiver, objc::sel::get("setFrame:"), after => NSRect; ()) };
    }
}

fn insert(receiver: Id, layer: Id, index: Option<usize>) {
    if layer.is_null() || layer == receiver {
        return;
    }
    objc::arc::retain(layer);
    detach(layer);
    with_node(receiver, |node| {
        let at = index
            .unwrap_or(node.sublayers.len())
            .min(node.sublayers.len());
        node.sublayers.insert(at, layer as usize);
    });
    with_node(layer, |node| node.superlayer = receiver as usize);
    changed(receiver);
    crate::layer::invalidate_layout(receiver);
}

unsafe extern "C" fn add_sublayer(receiver: Id, _sel: Sel, layer: Id) {
    insert(receiver, layer, None);
}

unsafe extern "C" fn insert_sublayer_at_index(receiver: Id, _sel: Sel, layer: Id, index: u32) {
    insert(receiver, layer, Some(index as usize));
}

/// Insert `layer` `past` places after `sibling`, or on top of everything when
/// that is not one of the receiver's.
fn insert_beside(receiver: Id, layer: Id, sibling: Id, past: usize) {
    if layer == sibling {
        return;
    }
    // Out of the list first, since leaving it can move the sibling.
    objc::arc::retain(layer);
    detach(layer);
    let at = read_node(receiver, |node| {
        node.and_then(|node| node.sublayers.iter().position(|l| *l == sibling as usize))
    });
    insert(receiver, layer, at.map(|at| at + past));
    objc::arc::release(layer);
}

unsafe extern "C" fn insert_sublayer_above(receiver: Id, _sel: Sel, layer: Id, sibling: Id) {
    insert_beside(receiver, layer, sibling, 1);
}

unsafe extern "C" fn insert_sublayer_below(receiver: Id, _sel: Sel, layer: Id, sibling: Id) {
    insert_beside(receiver, layer, sibling, 0);
}

/// `-setContentsChanged`: the contents object is the same one with new pixels.
unsafe extern "C" fn set_contents_changed(receiver: Id, _sel: Sel) {
    changed(receiver);
}

unsafe extern "C" fn remove_from_superlayer(receiver: Id, _sel: Sel) {
    detach(receiver);
}

unsafe extern "C" fn transform_layer_init(receiver: Id, sel: Sel) -> Id {
    // SAFETY: `-init` on an object `+alloc` made.
    let receiver = unsafe { crate::layer::init(receiver, sel) };
    with_node(receiver, |node| node.transform_only = true);
    receiver
}

/// `-setSublayers:`: the old sublayers leave, and `layers` (or none, for
/// nil) take their place in order.
unsafe extern "C" fn set_sublayers(receiver: Id, _sel: Sel, layers: Id) {
    let incoming: Vec<Id> = match layers.is_null() {
        true => Vec::new(),
        // SAFETY: an NSArray of layers.
        false => unsafe {
            (0..corefoundation::api::CFArrayGetCount(layers as CFTypeRef))
                .map(|i| corefoundation::api::CFArrayGetValueAtIndex(layers as CFTypeRef, i) as Id)
                .collect()
        },
    };
    // A layer moving within the list must survive leaving it.
    for &layer in &incoming {
        objc::arc::retain(layer);
    }
    let outgoing = read_node(receiver, |node| {
        node.map_or_else(Vec::new, |node| node.sublayers.clone())
    });
    for layer in outgoing {
        detach(layer as Id);
    }
    for &layer in &incoming {
        insert(receiver, layer, None);
        objc::arc::release(layer);
    }
}

unsafe extern "C" fn transform(receiver: Id, _sel: Sel) -> CATransform3D {
    read_node(receiver, |node| {
        node.map_or(transform3d::IDENTITY, |node| node.transform)
    })
}

unsafe extern "C" fn set_transform(receiver: Id, _sel: Sel, value: CATransform3D) {
    with_node(receiver, |node| node.transform = value);
    changed_metadata(receiver);
}

unsafe extern "C" fn affine_transform(
    receiver: Id,
    sel: Sel,
) -> crate::cgcontext::CGAffineTransform {
    // SAFETY: forwards to the CATransform3D accessors.
    unsafe { transform3d::CATransform3DGetAffineTransform(transform(receiver, sel)) }
}

unsafe extern "C" fn set_affine_transform(
    receiver: Id,
    sel: Sel,
    value: crate::cgcontext::CGAffineTransform,
) {
    // SAFETY: as above.
    unsafe {
        set_transform(
            receiver,
            sel,
            transform3d::CATransform3DMakeAffineTransform(value),
        )
    }
}

unsafe extern "C" fn sublayer_transform(receiver: Id, _sel: Sel) -> CATransform3D {
    read_node(receiver, |node| {
        node.map_or(transform3d::IDENTITY, |node| node.sublayer_transform)
    })
}

unsafe extern "C" fn set_sublayer_transform(receiver: Id, _sel: Sel, value: CATransform3D) {
    with_node(receiver, |node| node.sublayer_transform = value);
    changed_metadata(receiver);
}

unsafe extern "C" fn is_geometry_flipped(receiver: Id, _sel: Sel) -> u8 {
    read_node(receiver, |node| {
        u8::from(node.is_some_and(|node| node.geometry_flipped))
    })
}

unsafe extern "C" fn set_geometry_flipped(receiver: Id, _sel: Sel, value: u8) {
    with_node(receiver, |node| node.geometry_flipped = value != 0);
    changed_metadata(receiver);
}

unsafe extern "C" fn masked_corners(receiver: Id, _sel: Sel) -> u64 {
    read_node(receiver, |node| {
        node.map_or(ALL_CORNERS, |node| node.masked_corners)
    })
}

unsafe extern "C" fn set_masked_corners(receiver: Id, _sel: Sel, value: u64) {
    with_node(receiver, |node| node.masked_corners = value & ALL_CORNERS);
    changed_metadata(receiver);
}

unsafe extern "C" fn contents_unit_rect(receiver: Id, _sel: Sel) -> NSRect {
    read_node(receiver, |node| {
        node.map_or(WHOLE_CONTENTS, |node| node.contents_rect)
    })
}

unsafe extern "C" fn set_contents_unit_rect(receiver: Id, _sel: Sel, rect: NSRect) {
    if rect != WHOLE_CONTENTS {
        eprintln!("rosemary: appkit: layer contentsRect {rect:?} is not drawn");
    }
    if with_node(receiver, |node| {
        std::mem::replace(&mut node.contents_rect, rect)
    }) != rect
    {
        changed(receiver);
    }
}

unsafe extern "C" fn contents_opaque(receiver: Id, _sel: Sel) -> u8 {
    read_node(receiver, |node| {
        u8::from(node.is_some_and(|node| node.contents_opaque))
    })
}

unsafe extern "C" fn set_contents_opaque(receiver: Id, _sel: Sel, value: u8) {
    let opaque = value != 0;
    with_node(receiver, |node| {
        if std::mem::replace(&mut node.contents_opaque, opaque) != opaque {
            new_gpu_picture(node, None);
        }
    });
    changed(receiver);
}

unsafe extern "C" fn masks_to_bounds(receiver: Id, _sel: Sel) -> u8 {
    read_node(receiver, |node| {
        u8::from(node.is_some_and(|node| node.masks_to_bounds))
    })
}

pub(crate) fn set_masks(layer: Id, masks: bool) {
    with_node(layer, |node| node.masks_to_bounds = masks);
    changed_metadata(layer);
}

unsafe extern "C" fn set_masks_to_bounds(receiver: Id, _sel: Sel, value: u8) {
    set_masks(receiver, value != 0);
}

unsafe extern "C" fn corner_radius(receiver: Id, _sel: Sel) -> f64 {
    read_node(receiver, |node| node.map_or(0.0, |node| node.corner_radius))
}

unsafe extern "C" fn set_corner_radius(receiver: Id, _sel: Sel, value: f64) {
    with_node(receiver, |node| node.corner_radius = value.max(0.0));
    changed_metadata(receiver);
}

unsafe extern "C" fn z_position(receiver: Id, _sel: Sel) -> f64 {
    read_node(receiver, |node| node.map_or(0.0, |node| node.z_position))
}

unsafe extern "C" fn set_z_position(receiver: Id, _sel: Sel, value: f64) {
    let superlayer = with_node(receiver, |node| {
        node.z_position = value;
        node.superlayer
    });
    changed_metadata(receiver);
    // The order is the superlayer's to draw.
    if superlayer != 0 {
        changed_metadata(superlayer as Id);
    }
}

unsafe extern "C" fn is_hidden(receiver: Id, _sel: Sel) -> u8 {
    read_node(receiver, |node| {
        u8::from(node.is_some_and(|node| node.hidden))
    })
}

unsafe extern "C" fn set_hidden(receiver: Id, _sel: Sel, value: u8) {
    with_node(receiver, |node| node.hidden = value != 0);
    changed_metadata(receiver);
}

unsafe extern "C" fn opacity(receiver: Id, _sel: Sel) -> f32 {
    read_node(receiver, |node| node.map_or(1.0, |node| node.opacity)) as f32
}

unsafe extern "C" fn set_opacity(receiver: Id, _sel: Sel, value: f32) {
    with_node(receiver, |node| {
        node.opacity = f64::from(value).clamp(0.0, 1.0)
    });
    changed_metadata(receiver);
}

/// Layers whose contents are an IOSurface. The compositor scans layer trees
/// for surface publications on every pump, which is wasted while this is 0.
static SURFACE_LAYERS: AtomicUsize = AtomicUsize::new(0);

/// Called as a layer's contents change, while both objects are still alive.
fn count_surface_layers(shown: usize, dropped: usize) {
    if iosurface::is_surface(shown as CFTypeRef) {
        SURFACE_LAYERS.fetch_add(1, Ordering::Relaxed);
    }
    if iosurface::is_surface(dropped as CFTypeRef) {
        SURFACE_LAYERS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Stop showing `contents`: its use count and the layer's reference go.
fn let_go_of_contents(contents: usize) {
    if contents == 0 {
        return;
    }
    if iosurface::is_surface(contents as CFTypeRef) {
        // SAFETY: a live surface this layer retained.
        unsafe { iosurface::IOSurfaceDecrementUseCount(contents as CFTypeRef) };
    }
    objc::arc::release(contents as Id);
}

unsafe extern "C" fn contents(receiver: Id, _sel: Sel) -> Id {
    read_node(receiver, |node| node.map_or(0, |node| node.contents)) as Id
}

/// A setter may replace a layer after its pixels have been sampled but before
/// the old image has finished drawing. Track that interval across all exits.
struct ContentsRead {
    layer: Id,
    revision: u64,
}

impl Drop for ContentsRead {
    fn drop(&mut self) {
        let superseded = {
            let mut nodes = NODES.lock().unwrap_or_else(|e| e.into_inner());
            nodes
                .as_mut()
                .and_then(|nodes| nodes.get_mut(&(self.layer as usize)))
                .is_some_and(|node| {
                    node.active_contents_reads -= 1;
                    node.completed_contents_reads = node.completed_contents_reads.wrapping_add(1);
                    node.contents_revision != self.revision
                })
        };
        if superseded {
            // The setter's damage may have been consumed by this very draw.
            changed(self.layer);
        }
        give_back(self.layer as usize, false);
    }
}

struct HeldContents(usize);

impl HeldContents {
    fn new(contents: usize) -> Self {
        let retained = objc::arc::retain(contents as Id) as usize;
        if iosurface::is_surface(retained as CFTypeRef) {
            // SAFETY: retained above, through the guard's lifetime.
            unsafe { iosurface::IOSurfaceIncrementUseCount(retained as CFTypeRef) };
        }
        Self(retained)
    }
}

impl Drop for HeldContents {
    fn drop(&mut self) {
        give_back(self.0, true);
    }
}

thread_local! {
    /// References the compositor let go of while `defer_releases` was active.
    static OWED: std::cell::RefCell<Option<Vec<(usize, bool)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Release a reference the compositor held, unless the release is deferred:
/// a last release runs -dealloc, guest code included, which can reach backing
/// state whose locks the compositor holds while it renders.
fn give_back(object: usize, contents: bool) {
    let queued = OWED.with_borrow_mut(|owed| {
        owed.as_mut()
            .map(|owed| owed.push((object, contents)))
            .is_some()
    });
    if queued {
        return;
    }
    match contents {
        true => let_go_of_contents(object),
        false => objc::arc::release(object as Id),
    }
}

/// Hold this thread's compositor releases until the guard drops.
pub(crate) struct DeferReleases {
    outermost: bool,
}

pub(crate) fn defer_releases() -> DeferReleases {
    let outermost = OWED.with_borrow_mut(|owed| {
        let outermost = owed.is_none();
        owed.get_or_insert_with(Vec::new);
        outermost
    });
    DeferReleases { outermost }
}

impl Drop for DeferReleases {
    fn drop(&mut self) {
        if !self.outermost {
            return;
        }
        for (object, contents) in OWED.with_borrow_mut(Option::take).unwrap_or_default() {
            give_back(object, contents);
        }
    }
}

/// `-setContents:`. A surface shown by a layer is in use for as long as it is
/// shown, as the window server's use of one is on a Mac.
unsafe extern "C" fn set_contents(receiver: Id, _sel: Sel, contents: Id) {
    replace_contents(receiver, contents);
}

/// What `replace_contents` found a surface's new contents to be.
enum FoundContents {
    Snapshot(iosurface::Snapshot),
    /// A writer was painting the surface.
    Busy,
    /// Tracked by its publications rather than by its bytes.
    Published(Result<iosurface::Publication, iosurface::SnapshotError>),
}

fn replace_contents(receiver: Id, contents: Id) -> bool {
    // Reserve a revision before doing any expensive pixel work, but do not
    // block unrelated layers on the global NODES mutex while comparing bytes.
    let mut held = HeldContents::new(contents as usize);
    let (revision, previous, published, completed_reads, from_memory) =
        with_node(receiver, |node| {
            node.contents_revision = node.contents_revision.wrapping_add(1);
            (
                node.contents_revision,
                node.surface_snapshot.clone(),
                node.surface_publication
                    .clone()
                    .filter(|_| node.contents == held.0),
                node.completed_contents_reads,
                node.shown_from_memory,
            )
        });
    // The GPU copies these contents straight out of the surface, so only
    // its publications are tracked, as an oversized surface's are.
    let (found, mut delta) = if from_memory
        && crate::backing::surface_dmabuf(held.0 as CFTypeRef, false).is_some()
    {
        let publication = iosurface::publication(held.0 as CFTypeRef);
        // The same surface with nothing published since is the same picture.
        let unchanged = matches!(
            (&publication, &published),
            (Ok(now), Some(before)) if now == before
        );
        let delta = if unchanged {
            Some(Rect::default())
        } else {
            iosurface::pixels(held.0 as CFTypeRef).map(|pixels| Rect {
                x: 0,
                y: 0,
                width: pixels.width as i64,
                height: pixels.height as i64,
            })
        };
        (FoundContents::Published(publication), delta)
    } else {
        // SAFETY: held retains the object for the entire CPU comparison.
        match unsafe { iosurface::snapshot_revalidated(held.0 as CFTypeRef, previous.as_ref()) } {
            Ok((snapshot, changed_rect)) => (
                FoundContents::Snapshot(snapshot),
                changed_rect.map(|(x, y, width, height)| Rect {
                    x: x as i64,
                    y: y as i64,
                    width: width as i64,
                    height: height as i64,
                }),
            ),
            Err(iosurface::SnapshotError::Busy) => (FoundContents::Busy, None),
            Err(iosurface::SnapshotError::Unsupported) => (
                FoundContents::Published(iosurface::publication(held.0 as CFTypeRef)),
                None,
            ),
        }
    };
    #[cfg(test)]
    tests::pause_after_setter_snapshot();
    let (old, unchanged, committed) = with_node(receiver, |node| {
        if node.contents_revision != revision {
            // A newer assignment superseded this one while it was comparing.
            return (0, false, false);
        }
        // A read since may have drawn an image newer than `previous`.
        if node.active_contents_reads != 0 || node.completed_contents_reads != completed_reads {
            delta = None;
        }
        if delta.is_none() {
            // Rectangles of an older image may not fit this one.
            node.contents_delta.clear();
        }
        // The same bytes are the same picture, published or not.
        let unchanged = delta.is_some_and(|delta| delta.is_empty());
        node.surface_retry = matches!(
            found,
            FoundContents::Busy | FoundContents::Published(Err(iosurface::SnapshotError::Busy))
        );
        let from_published = matches!(found, FoundContents::Published(_));
        match found {
            FoundContents::Snapshot(snapshot) => {
                node.surface_snapshot = Some(snapshot);
                node.surface_publication = None;
            }
            FoundContents::Busy => {
                // The last complete image stands in while the writer paints,
                // but only one of the new surface's size and format: another
                // would be placed by its own geometry while damage follows
                // the new one's. With none, the live pixels draw instead.
                let fits = iosurface::pixels(contents as CFTypeRef).is_some_and(|p| {
                    node.surface_snapshot.as_ref().is_some_and(|s| {
                        (s.width, s.height, s.pixel_format) == (p.width, p.height, p.pixel_format)
                    })
                });
                if !fits {
                    node.surface_snapshot = None;
                }
                node.surface_publication = None;
            }
            FoundContents::Published(publication) => {
                node.surface_snapshot = None;
                node.surface_publication = publication.ok();
            }
        }
        node.decoded = None;
        if !unchanged {
            new_gpu_picture(node, (!from_published).then_some(delta).flatten());
        }
        (
            std::mem::replace(&mut node.contents, std::mem::replace(&mut held.0, 0)),
            unchanged,
            true,
        )
    });
    if committed {
        count_surface_layers(contents as usize, old);
    }
    let_go_of_contents(old);
    // `held` releases the superseded assignment, or has been transferred to
    // the layer without changing its IOSurface use-count.
    drop(held);
    if committed && !unchanged {
        match delta {
            Some(delta) => changed_contents_within(receiver, delta),
            None => changed(receiver),
        }
    }
    committed && unchanged
}

/// Revisions of GPU sources made of layer contents, unique to the process so
/// that a layer replacing another on the same view never repeats one.
static GPU_REVISIONS: AtomicU64 = AtomicU64::new(1);

/// `node`'s snapshot is a new picture, which differs from the last only
/// within `delta` when that is known.
fn new_gpu_picture(node: &mut Node, delta: Option<Rect>) {
    node.gpu_damage = delta
        .zip(node.gpu_damage)
        .map(|(delta, (from, seen))| (from, seen.union(&delta)));
    node.gpu_picture = GPU_REVISIONS.fetch_add(1, Ordering::Relaxed);
}

/// What a GPU compositor can show of `view`'s layer instead of drawing it: an
/// IOSurface snapshot placed one to one over the layer's background, and
/// nothing else of the layer drawn.
pub(crate) struct GpuContents {
    /// The layer fills a background color under the contents.
    pub(crate) background: bool,
    /// None where the contents are shown straight from `picture`.
    pub(crate) snapshot: Option<iosurface::Snapshot>,
    /// Where the snapshot lands, in window pixels.
    pub(crate) area: Rect,
    /// The layer ignores the contents' alpha.
    pub(crate) opaque: bool,
    /// Drawn at another size than its own, which only a GPU copy of
    /// `picture` scales as draw_contents does.
    pub(crate) scaled: bool,
    /// The surface's own memory, where the GPU can copy its pixels out
    /// without a copy on the CPU.
    pub(crate) picture: Option<std::sync::Arc<crate::backing::Dmabuf>>,
    /// The picture these contents are, read with them: the layer's may have
    /// moved on since.
    pub(crate) generation: u64,
}

/// What [`Pass::BackgroundColor`] draws of `layer`, apart from where its
/// view is placed.
pub(crate) fn background_color_fingerprint(layer: Id) -> impl std::hash::Hash {
    let presented = presentation(layer, darwin::mach::media_time());
    (
        presented.hidden,
        presented.background.map(|color| color.map(f64::to_bits)),
        presented.opacity.to_bits(),
        presented.corner_radius.to_bits(),
        presented.masked_corners,
    )
}

/// `view`'s contents as [`GpuContents`], for a view placed at `rect` in
/// window pixels; `None` wherever only draw_contents gives the same pixels.
pub(crate) fn gpu_contents(view: Id, rect: Rect) -> Option<GpuContents> {
    if SURFACE_LAYERS.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let root = crate::view::layer_of(view);
    if root.is_null() || crate::layer::is_metal(root) {
        return None;
    }
    let (contents, snapshot, publication, generation, gravity, background, opaque) =
        read_node(root, |node| {
            let node = node?;
            if node.hidden || !node.sublayers.is_empty() || node.surface_retry {
                return None;
            }
            Some((
                HeldContents::new(node.contents),
                node.surface_snapshot.clone(),
                node.surface_publication.clone(),
                node.gpu_picture,
                node.gravity,
                node.background.is_some_and(|color| color[3] > 0.0),
                node.contents_opaque,
            ))
        })?;
    let surface = contents.0 as CFTypeRef;
    // Without a snapshot only the surface's own memory can be shown.
    let (width, height, current) = match (&snapshot, &publication) {
        (Some(snapshot), _) => (
            snapshot.width,
            snapshot.height,
            iosurface::snapshot_is_current(surface, snapshot),
        ),
        (None, Some(publication)) => {
            let pixels = iosurface::pixels(surface)?;
            let current = iosurface::publication_is_current(surface, publication);
            (pixels.width, pixels.height, current)
        }
        (None, None) => return None,
    };
    let mapping = Mapping::for_view(view, rect)?;
    let contents_scale = crate::layer::contents_scale_of(root);
    let placed = place(
        gravity,
        mapping.to_pixels(mapping.view_bounds),
        width as f64 / contents_scale * mapping.scale_x,
        height as f64 / contents_scale * mapping.scale_y,
    );
    let area = source_area(placed)?;
    let scaled = (area.width, area.height) != (width as i64, height as i64);
    let picture = crate::backing::surface_dmabuf(surface, opaque);
    let generation = match current {
        true => generation,
        false => written_in_place(root, contents.0)?,
    };
    Some(GpuContents {
        background,
        area,
        opaque,
        scaled,
        picture,
        snapshot,
        generation,
    })
}

/// The guest wrote `layer`'s surface in place since its contents were set:
/// the scene shows that straight from the surface's memory as a new picture,
/// whose id this is, and a snapshot only by being set again.
fn written_in_place(layer: Id, contents: usize) -> Option<u64> {
    let full = iosurface::pixels(contents as CFTypeRef).map(|pixels| Rect {
        x: 0,
        y: 0,
        width: pixels.width as i64,
        height: pixels.height as i64,
    });
    let picture = with_node(layer, |node| {
        if node.contents != contents || !node.shown_from_memory || node.surface_snapshot.is_some() {
            return None;
        }
        node.surface_publication = Some(iosurface::publication(contents as CFTypeRef).ok()?);
        new_gpu_picture(node, None);
        if let Some(delta) = full {
            // Do not bump `contents_revision`: an in-flight `setContents:` uses
            // it to tell whether a newer assignment superseded it.
            node.metadata_revision = node.metadata_revision.wrapping_add(1);
            push_contents_delta(node, delta);
        }
        Some(node.gpu_picture)
    })?;
    match full {
        Some(_) => invalidate_contents(layer),
        None => changed_metadata(layer),
    }
    Some(picture)
}

/// Which of `count` source pixels spread over `extent` device pixels the
/// pixel at `at` samples, in exact integer arithmetic matching the GPU shader.
fn source_pixel(at: usize, extent: usize, count: usize) -> usize {
    ((((2 * at as u64 + 1) * count as u64) / (2 * extent as u64)) as usize).min(count - 1)
}

/// The GPU scene shows `layer` straight from its surface's memory, or no
/// longer does: new contents then need no CPU copy of their own.
pub(crate) fn set_shown_from_memory(layer: Id, shown: bool) {
    with_node(layer, |node| node.shown_from_memory = shown);
}

/// The scene revision for `crop` of `layer`'s GPU contents `picture`, and
/// when known, the revision handed out before it with the part of `crop`
/// changed since, in `crop`'s own pixels.
pub(crate) fn gpu_contents_revision(
    layer: Id,
    crop: Rect,
    picture: u64,
) -> (u64, Option<(u64, Rect)>) {
    with_node(layer, |node| {
        let previous = node.gpu_published.filter(|&(_, at, _)| at == crop);
        let result = match (previous, node.gpu_damage) {
            (Some((revision, _, shown)), _) if shown == picture => (revision, None),
            (Some((revision, _, shown)), Some((from, changed))) if shown == from => {
                let changed = changed.intersection(&crop);
                match changed.is_empty() {
                    // Nothing in the crop changed, so the shown image stands.
                    true => (revision, None),
                    false => (
                        GPU_REVISIONS.fetch_add(1, Ordering::Relaxed),
                        Some((
                            revision,
                            Rect {
                                x: changed.x - crop.x,
                                y: changed.y - crop.y,
                                ..changed
                            },
                        )),
                    ),
                }
            }
            _ => (GPU_REVISIONS.fetch_add(1, Ordering::Relaxed), None),
        };
        node.gpu_published = Some((result.0, crop, picture));
        // Changes since a picture that is already out of date stay to come.
        if picture == node.gpu_picture {
            node.gpu_damage = Some((picture, Rect::default()));
        }
        result
    })
}

/// Called before the compositor consumes window damage. Use the same pixel
/// mapping as rendering so subpixel layers never cause unconsumable damage.
pub(crate) fn surface_contents_damage(view: Id, rect: Rect, clip: Rect) -> Vec<Rect> {
    let mut damage = Vec::new();
    if SURFACE_LAYERS.load(Ordering::Relaxed) == 0 {
        return damage;
    }
    let root = crate::view::layer_of(view);
    if root.is_null() || crate::layer::is_metal(root) || clip.is_empty() {
        return damage;
    }
    let Some(mapping) = Mapping::for_view(view, rect) else {
        return damage;
    };
    scan_surface_tree(
        root,
        &mapping,
        clip,
        darwin::mach::media_time(),
        &mut damage,
    );
    damage
}

pub(crate) fn metal_surface_publication_changed(view: Id, rect: Rect, clip: Rect) -> bool {
    if SURFACE_LAYERS.load(Ordering::Relaxed) == 0 || clip.is_empty() {
        return false;
    }
    let root = crate::view::layer_of(view);
    if root.is_null() || !crate::layer::is_metal(root) {
        return false;
    }
    let Some(mapping) = Mapping::for_view(view, rect) else {
        return false;
    };
    let now = darwin::mach::media_time();
    let presented = presentation(root, now);
    if presented.hidden || presented.opacity <= 0.0 {
        return false;
    }
    let excluded = crate::view::descendant_view_layers(view);
    let clip = if presented.masks_to_bounds {
        clip.intersection(&mapping.to_pixels(mapping.view_bounds))
    } else {
        clip
    };
    let Some(space) = presented.root_sublayer_space(mapping.view_bounds) else {
        return false;
    };
    let mut damage = Vec::new();
    for child in presented.sublayers {
        scan_surface_layer_filtered(
            child as Id,
            &mapping,
            &space,
            clip,
            1.0,
            now,
            0,
            &mut damage,
            &excluded,
        );
    }
    !damage.is_empty()
}

pub(crate) fn has_surface_publications() -> bool {
    SURFACE_LAYERS.load(Ordering::Relaxed) > 0
}

/// Check an attached Metal owner when its scene is captured, never on the
/// high-frequency event pump. In-place IOSurface writes still poll the owner.
pub(crate) fn metal_subtree_has_surface(root: Id) -> bool {
    if !has_surface_publications() || root.is_null() {
        return false;
    }
    read_all_nodes(|nodes| {
        fn visit(nodes: &HashMap<usize, Node>, id: usize, depth: usize) -> bool {
            if depth >= 64 {
                return false;
            }
            let Some(node) = nodes.get(&id) else {
                return false;
            };
            iosurface::is_surface(node.contents as CFTypeRef)
                || node
                    .sublayers
                    .iter()
                    .any(|child| visit(nodes, *child, depth + 1))
        }
        visit(nodes, root as usize, 0)
    })
}

#[cfg(test)]
fn surface_contents_changed(view: Id, rect: Rect, clip: Rect) -> bool {
    !surface_contents_damage(view, rect, clip).is_empty()
}

/// Where `layer`'s surface needs redrawing: all of it (`None` to `drawable`)
/// after a publication, else its pending rectangles, of which `drawable`
/// keeps what it could not show.
fn surface_publication_damage(
    layer: Id,
    drawable: impl FnOnce(usize, Option<&mut Vec<Rect>>) -> Option<Rect>,
) -> Option<Rect> {
    let (contents, snapshot, publication, retry) = read_node(layer, |node| {
        node.filter(|node| iosurface::is_surface(node.contents as CFTypeRef))
            .map(|node| {
                (
                    HeldContents::new(node.contents),
                    node.surface_snapshot.clone(),
                    node.surface_publication.clone(),
                    node.surface_retry,
                )
            })
    })?;
    if iosurface::cpu_access_active(contents.0 as CFTypeRef) {
        return None;
    }
    if retry
        || snapshot.as_ref().is_some_and(|snapshot| {
            !iosurface::snapshot_is_current(contents.0 as CFTypeRef, snapshot)
        })
        || publication.as_ref().is_some_and(|publication| {
            !iosurface::publication_is_current(contents.0 as CFTypeRef, publication)
        })
    {
        with_node(layer, |node| node.contents_delta.clear());
        return drawable(contents.0, None);
    }
    let mut delta = with_node(layer, |node| std::mem::take(&mut node.contents_delta));
    if delta.is_empty() {
        return None;
    }
    let area = drawable(contents.0, Some(&mut delta));
    with_node(layer, |node| node.contents_delta.append(&mut delta));
    area
}

fn scan_surface_tree(root: Id, mapping: &Mapping, clip: Rect, now: f64, damage: &mut Vec<Rect>) {
    let presented = presentation(root, now);
    if presented.hidden || presented.opacity <= 0.0 || clip.is_empty() {
        return;
    }
    let whole = mapping.to_pixels(mapping.view_bounds);
    if !whole.is_empty()
        && let Some(area) = surface_publication_damage(root, |contents, delta| {
            contents_damage(
                contents,
                root,
                presented.gravity,
                whole,
                (mapping.scale_x, mapping.scale_y),
                clip,
                (false, false),
                delta,
            )
        })
    {
        damage.push(area);
    }
    let clip = if presented.masks_to_bounds {
        clip.intersection(&whole)
    } else {
        clip
    };
    if clip.is_empty() {
        return;
    }
    let Some(space) = presented.root_sublayer_space(mapping.view_bounds) else {
        return;
    };
    for child in presented.sublayers {
        scan_surface_layer(
            child as Id,
            mapping,
            &space,
            clip,
            presented.opacity,
            now,
            0,
            damage,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_surface_layer(
    layer: Id,
    mapping: &Mapping,
    space: &Space,
    clip: Rect,
    opacity: f64,
    now: f64,
    depth: usize,
    damage: &mut Vec<Rect>,
) {
    scan_surface_layer_filtered(
        layer,
        mapping,
        space,
        clip,
        opacity,
        now,
        depth,
        damage,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn scan_surface_layer_filtered(
    layer: Id,
    mapping: &Mapping,
    space: &Space,
    clip: Rect,
    opacity: f64,
    now: f64,
    depth: usize,
    damage: &mut Vec<Rect>,
    excluded: &[usize],
) {
    if layer.is_null() || depth > 64 || clip.is_empty() || excluded.contains(&(layer as usize)) {
        return;
    }
    let presented = presentation(layer, now);
    if presented.hidden {
        return;
    }
    let Some(own) = presented.own_space(space) else {
        return;
    };
    let pixels = mapping.to_pixels(own.map_rect(presented.bounds()));
    let opacity = opacity * presented.opacity;
    if opacity > 0.0
        && let Some(area) = surface_publication_damage(layer, |contents, delta| {
            contents_damage(
                contents,
                layer,
                presented.gravity.mirrored(own.mirror),
                pixels,
                own.pixel_scale(mapping),
                clip,
                own.mirror,
                delta,
            )
        })
    {
        damage.push(area);
    }
    let clip = if presented.masks_to_bounds {
        clip.intersection(&pixels)
    } else {
        clip
    };
    let Some(inner) = presented.sublayer_space(&own) else {
        return;
    };
    for child in presented.sublayers {
        scan_surface_layer_filtered(
            child as Id,
            mapping,
            &inner,
            clip,
            opacity,
            now,
            depth + 1,
            damage,
            excluded,
        );
    }
}

// Synthetic root for tests that inspect a CALayer without an attached NSView.
#[cfg(test)]
fn surface_tree_changed(layer: Id, _depth: usize) -> bool {
    let bounds = NSRect {
        origin: NSPoint::default(),
        size: NSSize {
            width: 8.0,
            height: 8.0,
        },
    };
    let whole = Rect {
        x: 0,
        y: 0,
        width: 8,
        height: 8,
    };
    let mapping = Mapping {
        view_bounds: bounds,
        rect: whole,
        scale_x: 1.0,
        scale_y: 1.0,
        flipped: false,
    };
    let mut damage = Vec::new();
    scan_surface_tree(
        layer,
        &mapping,
        whole,
        darwin::mach::media_time(),
        &mut damage,
    );
    !damage.is_empty()
}

unsafe extern "C" fn contents_gravity(receiver: Id, _sel: Sel) -> Id {
    let gravity = read_node(receiver, |node| {
        node.map_or(Gravity::Resize, |node| node.gravity)
    });
    let name = GRAVITIES
        .iter()
        .find(|(_, _, g)| *g == gravity)
        .map_or("resize", |(_, name, _)| name);
    corefoundation::base::interned_name(name) as usize as Id
}

/// `-setContentsGravity:`, whose names are Core Animation's; one it does not
/// define leaves the gravity as it was.
unsafe extern "C" fn set_contents_gravity(receiver: Id, _sel: Sel, name: Id) {
    // SAFETY: an `NSString`, or nil.
    let name = unsafe { text(name) };
    if let Some((_, _, gravity)) = GRAVITIES.iter().find(|(_, n, _)| *n == name) {
        set_gravity(receiver, *gravity);
    }
}

pub(crate) fn set_gravity(layer: Id, gravity: Gravity) {
    if with_node(layer, |node| std::mem::replace(&mut node.gravity, gravity)) != gravity {
        changed(layer);
    }
}

//
// Animations
//

/// What an animation object says, copied into a layer when it is added.
#[derive(Clone)]
struct Spec {
    key_path: String,
    from: Option<f64>,
    to: Option<f64>,
    by: Option<f64>,
    /// The value objects, retained, for the getters.
    from_object: usize,
    to_object: usize,
    by_object: usize,
    duration: f64,
    repeat_count: f64,
    repeat_duration: f64,
    autoreverses: bool,
    speed: f64,
    begin_time: f64,
    timing: [f64; 4],
    timing_object: usize,
    removed_on_completion: bool,
    fill_mode: String,
    delegate: usize,
}

impl Default for Spec {
    fn default() -> Spec {
        Spec {
            key_path: String::new(),
            from: None,
            to: None,
            by: None,
            from_object: 0,
            to_object: 0,
            by_object: 0,
            duration: 0.0,
            repeat_count: 0.0,
            repeat_duration: 0.0,
            autoreverses: false,
            speed: 1.0,
            begin_time: 0.0,
            timing: [0.0, 0.0, 1.0, 1.0],
            timing_object: 0,
            removed_on_completion: true,
            fill_mode: FILL_REMOVED.to_string(),
            delegate: 0,
        }
    }
}

impl Spec {
    fn objects(&self) -> [usize; 4] {
        [
            self.from_object,
            self.to_object,
            self.by_object,
            self.timing_object,
        ]
    }

    fn retain_objects(&self) {
        for object in self.objects() {
            objc::arc::retain(object as Id);
        }
    }

    fn release_objects(&self) {
        for object in self.objects() {
            objc::arc::release(object as Id);
        }
    }
}

static SPECS: Mutex<Option<HashMap<usize, Spec>>> = Mutex::new(None);

fn with_spec<T>(animation: Id, f: impl FnOnce(&mut Spec) -> T) -> T {
    let mut specs = SPECS.lock().unwrap_or_else(|e| e.into_inner());
    f(specs
        .get_or_insert_with(HashMap::new)
        .entry(animation as usize)
        .or_default())
}

fn new_object(class: Id) -> Id {
    // SAFETY: the receiver of a class method is a class object.
    let class =
        unsafe { objc::class::from_ptr(class as *const objc::class::Class) }.expect("a class");
    objc::object::create_instance(class, 0)
}

/// `+animation`.
unsafe extern "C" fn animation(class: Id, _sel: Sel) -> Id {
    let object = new_object(class);
    with_spec(object, |_| ());
    objc::arc::autorelease(object)
}

/// `+animationWithKeyPath:`.
unsafe extern "C" fn animation_with_key_path(class: Id, _sel: Sel, key_path: Id) -> Id {
    let object = new_object(class);
    // SAFETY: an `NSString`, or nil.
    let key_path = unsafe { text(key_path) };
    with_spec(object, |spec| spec.key_path = key_path);
    objc::arc::autorelease(object)
}

unsafe extern "C" fn animation_init(receiver: Id, _sel: Sel) -> Id {
    with_spec(receiver, |_| ());
    receiver
}

unsafe extern "C" fn animation_dealloc(receiver: Id, _sel: Sel) {
    let spec = SPECS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|specs| specs.remove(&(receiver as usize)));
    if let Some(spec) = spec {
        spec.release_objects();
    }
    objc::arc::finalize(receiver);
}

/// # Safety
///
/// `string` is null or an `NSString`.
unsafe fn text(string: Id) -> String {
    match string.is_null() {
        true => String::new(),
        false => {
            String::from_utf8_lossy(&unsafe { foundation::string::bytes(string) }).into_owned()
        }
    }
}

fn autoreleased_string(value: &str) -> Id {
    let string = foundation::string::from_str(value);
    // SAFETY: a fresh string.
    unsafe { corefoundation::api::CFAutorelease(string as CFTypeRef) as Id }
}

/// A scalar animation value: an `NSNumber`, read by `-doubleValue`.
fn number(value: Id) -> Option<f64> {
    if value.is_null() {
        return None;
    }
    let number = objc::class::lookup(c"NSNumber")?;
    // SAFETY: an object the runtime allocated.
    let is_number = unsafe { objc::object::class_of(value) }
        .is_some_and(|class| class.chain().any(|c| std::ptr::eq(c, number)));
    if !is_number {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            eprintln!(
                "rosemary: appkit: a CABasicAnimation value that is not an NSNumber is not \
                 interpolated here; the property keeps its model value"
            );
        });
        return None;
    }
    // SAFETY: `-doubleValue` is `double (id, SEL)`.
    Some(unsafe { objc::msg_send!(value, objc::sel::get("doubleValue"); f64) })
}

unsafe extern "C" fn key_path(receiver: Id, _sel: Sel) -> Id {
    autoreleased_string(&with_spec(receiver, |spec| spec.key_path.clone()))
}

unsafe extern "C" fn set_key_path(receiver: Id, _sel: Sel, value: Id) {
    // SAFETY: an `NSString`, or nil.
    let value = unsafe { text(value) };
    with_spec(receiver, |spec| spec.key_path = value);
}

fn set_value(
    receiver: Id,
    value: Id,
    slot: impl FnOnce(&mut Spec) -> (&mut usize, &mut Option<f64>),
) {
    let parsed = number(value);
    let retained = objc::arc::retain(value) as usize;
    let old = with_spec(receiver, |spec| {
        let (object, number) = slot(spec);
        *number = parsed;
        std::mem::replace(object, retained)
    });
    objc::arc::release(old as Id);
}

unsafe extern "C" fn set_from_value(receiver: Id, _sel: Sel, value: Id) {
    set_value(receiver, value, |spec| {
        (&mut spec.from_object, &mut spec.from)
    });
}

unsafe extern "C" fn from_value(receiver: Id, _sel: Sel) -> Id {
    with_spec(receiver, |spec| spec.from_object) as Id
}

unsafe extern "C" fn set_to_value(receiver: Id, _sel: Sel, value: Id) {
    set_value(receiver, value, |spec| (&mut spec.to_object, &mut spec.to));
}

unsafe extern "C" fn to_value(receiver: Id, _sel: Sel) -> Id {
    with_spec(receiver, |spec| spec.to_object) as Id
}

unsafe extern "C" fn set_by_value(receiver: Id, _sel: Sel, value: Id) {
    set_value(receiver, value, |spec| (&mut spec.by_object, &mut spec.by));
}

unsafe extern "C" fn by_value(receiver: Id, _sel: Sel) -> Id {
    with_spec(receiver, |spec| spec.by_object) as Id
}

unsafe extern "C" fn set_duration(receiver: Id, _sel: Sel, value: f64) {
    with_spec(receiver, |spec| spec.duration = value);
}

unsafe extern "C" fn duration(receiver: Id, _sel: Sel) -> f64 {
    with_spec(receiver, |spec| spec.duration)
}

unsafe extern "C" fn set_repeat_count(receiver: Id, _sel: Sel, value: f32) {
    with_spec(receiver, |spec| spec.repeat_count = f64::from(value));
}

unsafe extern "C" fn repeat_count(receiver: Id, _sel: Sel) -> f32 {
    with_spec(receiver, |spec| spec.repeat_count) as f32
}

unsafe extern "C" fn set_repeat_duration(receiver: Id, _sel: Sel, value: f64) {
    with_spec(receiver, |spec| spec.repeat_duration = value);
}

unsafe extern "C" fn repeat_duration(receiver: Id, _sel: Sel) -> f64 {
    with_spec(receiver, |spec| spec.repeat_duration)
}

unsafe extern "C" fn set_autoreverses(receiver: Id, _sel: Sel, value: u8) {
    with_spec(receiver, |spec| spec.autoreverses = value != 0);
}

unsafe extern "C" fn autoreverses(receiver: Id, _sel: Sel) -> u8 {
    with_spec(receiver, |spec| u8::from(spec.autoreverses))
}

unsafe extern "C" fn set_speed(receiver: Id, _sel: Sel, value: f32) {
    with_spec(receiver, |spec| spec.speed = f64::from(value));
}

unsafe extern "C" fn speed(receiver: Id, _sel: Sel) -> f32 {
    with_spec(receiver, |spec| spec.speed) as f32
}

unsafe extern "C" fn set_begin_time(receiver: Id, _sel: Sel, value: f64) {
    with_spec(receiver, |spec| spec.begin_time = value);
}

unsafe extern "C" fn begin_time(receiver: Id, _sel: Sel) -> f64 {
    with_spec(receiver, |spec| spec.begin_time)
}

unsafe extern "C" fn set_removed_on_completion(receiver: Id, _sel: Sel, value: u8) {
    with_spec(receiver, |spec| spec.removed_on_completion = value != 0);
}

unsafe extern "C" fn is_removed_on_completion(receiver: Id, _sel: Sel) -> u8 {
    with_spec(receiver, |spec| u8::from(spec.removed_on_completion))
}

unsafe extern "C" fn set_fill_mode(receiver: Id, _sel: Sel, value: Id) {
    // SAFETY: an `NSString`, or nil.
    let value = unsafe { text(value) };
    with_spec(receiver, |spec| spec.fill_mode = value);
}

unsafe extern "C" fn fill_mode(receiver: Id, _sel: Sel) -> Id {
    autoreleased_string(&with_spec(receiver, |spec| spec.fill_mode.clone()))
}

/// `-setDelegate:`. Kept for the getter; `-animationDidStart:` and
/// `-animationDidStop:finished:` are not sent.
unsafe extern "C" fn set_animation_delegate(receiver: Id, _sel: Sel, value: Id) {
    let retained = objc::arc::retain(value) as usize;
    let old = with_spec(receiver, |spec| {
        std::mem::replace(&mut spec.delegate, retained)
    });
    objc::arc::release(old as Id);
}

unsafe extern "C" fn animation_delegate(receiver: Id, _sel: Sel) -> Id {
    with_spec(receiver, |spec| spec.delegate) as Id
}

unsafe extern "C" fn set_timing_function(receiver: Id, _sel: Sel, function: Id) {
    let points = timing_points(function).unwrap_or([0.0, 0.0, 1.0, 1.0]);
    let retained = objc::arc::retain(function) as usize;
    let old = with_spec(receiver, |spec| {
        spec.timing = points;
        std::mem::replace(&mut spec.timing_object, retained)
    });
    objc::arc::release(old as Id);
}

unsafe extern "C" fn timing_function(receiver: Id, _sel: Sel) -> Id {
    with_spec(receiver, |spec| spec.timing_object) as Id
}

/// `-copyWithZone:`: a new animation saying the same things.
unsafe extern "C" fn animation_copy(receiver: Id, _sel: Sel, _zone: *mut std::ffi::c_void) -> Id {
    // SAFETY: an object the runtime allocated.
    let class = unsafe { objc::object::class_of(receiver) }.expect("an object");
    let copy = objc::object::create_instance(class, 0);
    let spec = with_spec(receiver, |spec| spec.clone());
    spec.retain_objects();
    objc::arc::retain(spec.delegate as Id);
    with_spec(copy, |slot| *slot = spec);
    copy
}

unsafe extern "C" fn animation_copy_plain(receiver: Id, sel: Sel) -> Id {
    // SAFETY: as `-copyWithZone:`.
    unsafe { animation_copy(receiver, sel, std::ptr::null_mut()) }
}

unsafe extern "C" fn add_animation(receiver: Id, _sel: Sel, animation: Id, key: Id) {
    if animation.is_null() {
        return;
    }
    let spec = with_spec(animation, |spec| spec.clone());
    if !is_animatable(&spec.key_path) {
        say_unanimated(&spec.key_path);
    }
    spec.retain_objects();
    // SAFETY: an `NSString`, or nil; a nil key is a key of its own.
    let key = unsafe { text(key) };
    let start = match spec.begin_time {
        0.0 => darwin::mach::media_time(),
        begin => begin,
    };
    let running = Running {
        object: objc::arc::retain(animation) as usize,
        spec,
        start,
    };
    let replaced = with_node(receiver, |node| {
        let old = node
            .animations
            .iter()
            .position(|(k, _)| *k == key)
            .map(|at| node.animations.remove(at).1);
        node.animations.push((key, running));
        old
    });
    if let Some(old) = replaced {
        release_running(&old);
    }
    update_scene_animation_registry(receiver);
    changed(receiver);
}

fn release_running(running: &Running) {
    running.spec.release_objects();
    objc::arc::release(running.object as Id);
}

unsafe extern "C" fn animation_for_key(receiver: Id, _sel: Sel, key: Id) -> Id {
    // SAFETY: an `NSString`, or nil.
    let key = unsafe { text(key) };
    read_node(receiver, |node| {
        node.and_then(|node| node.animations.iter().find(|(k, _)| *k == key))
            .map_or(0, |(_, running)| running.object)
    }) as Id
}

unsafe extern "C" fn remove_animation_for_key(receiver: Id, _sel: Sel, key: Id) {
    // SAFETY: an `NSString`, or nil.
    let key = unsafe { text(key) };
    let removed = with_node(receiver, |node| {
        node.animations
            .iter()
            .position(|(k, _)| *k == key)
            .map(|at| node.animations.remove(at).1)
    });
    if let Some(running) = removed {
        release_running(&running);
        update_scene_animation_registry(receiver);
        changed(receiver);
    }
}

unsafe extern "C" fn remove_all_animations(receiver: Id, _sel: Sel) {
    let removed = with_node(receiver, |node| std::mem::take(&mut node.animations));
    for (_, running) in &removed {
        release_running(running);
    }
    update_scene_animation_registry(receiver);
    changed(receiver);
}

unsafe extern "C" fn animation_keys(receiver: Id, _sel: Sel) -> Id {
    let keys: Vec<String> = read_node(receiver, |node| {
        node.map_or_else(Vec::new, |node| {
            node.animations.iter().map(|(k, _)| k.clone()).collect()
        })
    });
    if keys.is_empty() {
        return std::ptr::null_mut();
    }
    let strings: Vec<CFTypeRef> = keys
        .iter()
        .map(|k| foundation::string::from_str(k) as CFTypeRef)
        .collect();
    let array = corefoundation::collections::new_array(
        &strings,
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    for string in strings {
        objc::arc::release(string as Id);
    }
    // SAFETY: a fresh array.
    unsafe { corefoundation::api::CFAutorelease(array) as Id }
}

/// The key paths this module interpolates.
fn is_animatable(key_path: &str) -> bool {
    matches!(
        key_path,
        "position.x" | "position.y" | "opacity" | "bounds.size.width" | "bounds.size.height"
    )
}

/// Name a key path that is not animated here, once each.
fn say_unanimated(key_path: &str) {
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.iter().any(|k| k == key_path) {
        return;
    }
    said.push(key_path.to_string());
    eprintln!(
        "rosemary: appkit: a CABasicAnimation of {key_path:?} is not animated here; the layer \
         shows its model value"
    );
}

//
// Timing functions
//

static TIMINGS: Mutex<Option<HashMap<usize, [f64; 4]>>> = Mutex::new(None);

fn timing_points(function: Id) -> Option<[f64; 4]> {
    TIMINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()?
        .get(&(function as usize))
        .copied()
}

fn new_timing(class: Id, points: [f64; 4]) -> Id {
    let object = new_object(class);
    TIMINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(object as usize, points);
    objc::arc::autorelease(object)
}

/// `+functionWithName:`, nil for a name Core Animation does not define.
unsafe extern "C" fn function_with_name(class: Id, _sel: Sel, name: Id) -> Id {
    // SAFETY: an `NSString`, or nil.
    match named_timing(&unsafe { text(name) }) {
        Some(points) => new_timing(class, points),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn function_with_control_points(
    class: Id,
    _sel: Sel,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
) -> Id {
    new_timing(class, [x1, y1, x2, y2].map(f64::from))
}

unsafe extern "C" fn init_with_control_points(
    receiver: Id,
    _sel: Sel,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
) -> Id {
    TIMINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(receiver as usize, [x1, y1, x2, y2].map(f64::from));
    receiver
}

unsafe extern "C" fn get_control_point(receiver: Id, _sel: Sel, index: usize, out: *mut f32) {
    if out.is_null() {
        return;
    }
    let [x1, y1, x2, y2] = timing_points(receiver).unwrap_or([0.0, 0.0, 1.0, 1.0]);
    let (x, y) = match index {
        1 => (x1, y1),
        2 => (x2, y2),
        3 => (1.0, 1.0),
        _ => (0.0, 0.0),
    };
    // SAFETY: the caller's `float[2]`.
    unsafe {
        *out = x as f32;
        *out.add(1) = y as f32;
    }
}

unsafe extern "C" fn timing_dealloc(receiver: Id, _sel: Sel) {
    if let Some(timings) = TIMINGS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        timings.remove(&(receiver as usize));
    }
    objc::arc::finalize(receiver);
}

/// The cubic Bezier from (0,0) through the control points to (1,1), evaluated
/// at `x`: the curve's parameter is found by bisection, since x is monotonic.
fn ease(points: [f64; 4], x: f64) -> f64 {
    let [x1, y1, x2, y2] = points;
    let bezier = |t: f64, a: f64, b: f64| {
        let u = 1.0 - t;
        3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
    };
    let x = x.clamp(0.0, 1.0);
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..48 {
        let mid = (low + high) / 2.0;
        if bezier(mid, x1, x2) < x {
            low = mid;
        } else {
            high = mid;
        }
    }
    bezier((low + high) / 2.0, y1, y2)
}

/// Where an animation is at `now`: `Some(fraction)` of the way from its start
/// value to its end value, or `None` when it shows the model value. The
/// second value says whether it has finished.
fn progress(spec: &Spec, start: f64, now: f64) -> (Option<f64>, bool) {
    let fills_forwards = matches!(spec.fill_mode.as_str(), FILL_FORWARDS | FILL_BOTH);
    let fills_backwards = matches!(spec.fill_mode.as_str(), FILL_BACKWARDS | FILL_BOTH);
    let duration = match spec.duration > 0.0 {
        true => spec.duration,
        // Core Animation's default.
        false => 0.25,
    };
    let local = (now - start) * spec.speed;
    if local < 0.0 {
        return (fills_backwards.then(|| ease(spec.timing, 0.0)), false);
    }
    let cycle = duration * if spec.autoreverses { 2.0 } else { 1.0 };
    let total = match (spec.repeat_count > 0.0, spec.repeat_duration > 0.0) {
        (true, _) => spec.repeat_count * cycle,
        (false, true) => spec.repeat_duration,
        (false, false) => cycle,
    };
    let (phase, finished) = match local >= total {
        true => (total - (total / cycle).floor() * cycle, true),
        false => (local % cycle, false),
    };
    // A finished animation lands on its last frame, which is the end of a
    // cycle rather than the start of the next one.
    let phase = match finished && phase == 0.0 {
        true => cycle,
        false => phase,
    };
    let mut fraction = phase / duration;
    if fraction > 1.0 {
        fraction = 2.0 - fraction;
    }
    let value = ease(spec.timing, fraction);
    match finished {
        true => (fills_forwards.then_some(value), true),
        false => (Some(value), false),
    }
}

/// The value `key_path` shows at `now`, given its model value.
fn presented(animations: &[(String, Running)], key_path: &str, model: f64, now: f64) -> f64 {
    let mut value = model;
    for (_, running) in animations {
        let spec = &running.spec;
        if spec.key_path != key_path {
            continue;
        }
        let (Some(fraction), _) = progress(spec, running.start, now) else {
            continue;
        };
        let from = spec.from.unwrap_or(match (spec.to, spec.by) {
            (Some(to), Some(by)) => to - by,
            _ => model,
        });
        let to = spec.to.or(spec.by.map(|by| from + by)).unwrap_or(model);
        value = from + (to - from) * fraction;
    }
    value
}

/// Drop animations that have finished and asked to be removed; whether any
/// are still running.
fn retire(layer: Id, now: f64) -> bool {
    let (done, running) = with_node(layer, |node| {
        let mut done = Vec::new();
        node.animations.retain(|(_, running)| {
            let (_, finished) = progress(&running.spec, running.start, now);
            let remove = finished && running.spec.removed_on_completion;
            if remove {
                done.push((running.object, running.spec.clone()));
            }
            !remove
        });
        let running = node
            .animations
            .iter()
            .any(|(_, r)| !progress(&r.spec, r.start, now).1);
        (done, running)
    });
    let removed = !done.is_empty();
    for (object, spec) in done {
        spec.release_objects();
        objc::arc::release(object as Id);
    }
    // Static CA layers are rendered far more often than animations change.
    // Registry refreshes belong to a real removal, not every draw traversal.
    if removed {
        update_scene_animation_registry(layer);
    }
    running
}

//
// Drawing
//

/// A layer's geometry as it is presented at `now`.
struct Presented {
    /// The untransformed frame.
    frame: NSRect,
    position: NSPoint,
    anchor: NSPoint,
    bounds_origin: NSPoint,
    background: Option<[f64; 4]>,
    opacity: f64,
    hidden: bool,
    masks_to_bounds: bool,
    corner_radius: f64,
    masked_corners: u64,
    gravity: Gravity,
    contents_opaque: bool,
    sublayers: Vec<usize>,
    /// `None` for a transform this cannot draw.
    transform: Option<Axis>,
    sublayer_transform: Option<Axis>,
    geometry_flipped: bool,
}

/// Where a layer's coordinates land in its root layer's, the space of the
/// view's bounds. Contents are mirrored only by transforms: a flipped
/// geometry moves sublayers but leaves contents upright, as Core Animation's
/// `contentsAreFlipped` describes.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Space {
    map: Axis,
    mirror: (bool, bool),
}

impl Space {
    fn translation(offset: NSPoint) -> Space {
        Space {
            map: Axis::translation(offset.x, offset.y),
            mirror: (false, false),
        }
    }

    /// `local` in this space's coordinates, then `self`.
    fn after(&self, local: Axis, mirrors: (bool, bool)) -> Space {
        Space {
            map: local.then(self.map),
            mirror: (self.mirror.0 ^ mirrors.0, self.mirror.1 ^ mirrors.1),
        }
    }

    fn map_rect(&self, rect: NSRect) -> NSRect {
        let a = self.map.apply(rect.origin);
        let b = self.map.apply(NSPoint {
            x: rect.origin.x + rect.size.width,
            y: rect.origin.y + rect.size.height,
        });
        NSRect {
            origin: NSPoint {
                x: a.x.min(b.x),
                y: a.y.min(b.y),
            },
            size: NSSize {
                width: (b.x - a.x).abs(),
                height: (b.y - a.y).abs(),
            },
        }
    }

    /// Window pixels to the layer's point, in x and y.
    fn pixel_scale(&self, mapping: &Mapping) -> (f64, f64) {
        (
            mapping.scale_x * self.map.scale.0.abs(),
            mapping.scale_y * self.map.scale.1.abs(),
        )
    }

    /// Where the layer's corners fall on screen, for `Rounding::of_layer`.
    fn rounding(&self, mapping: &Mapping, radius: f64, masked: u64) -> Rounding {
        let scale = mapping.scale_x.min(mapping.scale_y)
            * self.map.scale.0.abs().min(self.map.scale.1.abs());
        let y_increases = self.map.scale.1 > 0.0;
        Rounding::of_layer(
            radius * scale,
            masked,
            self.map.scale.0 > 0.0,
            y_increases == mapping.flipped,
        )
    }
}

/// Say once that a layer is not drawn because of its transform.
fn say_untransformable() {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        eprintln!(
            "rosemary: appkit: a CALayer transform rotates, shears or projects the layer; only \
             scales and translations are drawn, so that layer and its sublayers are not"
        );
    }
}

impl Presented {
    fn bounds(&self) -> NSRect {
        NSRect {
            origin: self.bounds_origin,
            size: self.frame.size,
        }
    }

    /// The anchor point in the layer's bounds coordinates.
    fn anchor_in_bounds(&self) -> NSPoint {
        NSPoint {
            x: self.bounds_origin.x + self.anchor.x * self.frame.size.width,
            y: self.bounds_origin.y + self.anchor.y * self.frame.size.height,
        }
    }

    /// The layer's own space, given its superlayer's sublayer space.
    fn own_space(&self, superlayer: &Space) -> Option<Space> {
        let Some(transform) = self.transform else {
            say_untransformable();
            return None;
        };
        let anchor = self.anchor_in_bounds();
        let local = Axis::translation(-anchor.x, -anchor.y)
            .then(transform)
            .then(Axis::translation(self.position.x, self.position.y));
        Some(superlayer.after(local, transform.mirrors()))
    }

    /// The space the layer's sublayers are placed in. A view's backing
    /// layer takes its orientation from the view, so `flip` is false there.
    fn sublayer_space_with(&self, own: &Space, flip: bool) -> Option<Space> {
        let Some(transform) = self.sublayer_transform else {
            say_untransformable();
            return None;
        };
        let anchor = self.anchor_in_bounds();
        let flipped = match flip {
            true => Axis {
                scale: (1.0, -1.0),
                offset: (0.0, 2.0 * self.bounds_origin.y + self.frame.size.height),
            },
            false => Axis::IDENTITY,
        };
        let local = flipped
            .then(Axis::translation(-anchor.x, -anchor.y))
            .then(transform)
            .then(Axis::translation(anchor.x, anchor.y));
        Some(own.after(local, transform.mirrors()))
    }

    fn sublayer_space(&self, own: &Space) -> Option<Space> {
        self.sublayer_space_with(own, self.geometry_flipped)
    }

    /// The root layer's sublayer space: its bounds fill the view's.
    fn root_sublayer_space(&self, view_bounds: NSRect) -> Option<Space> {
        let own = Space::translation(NSPoint {
            x: view_bounds.origin.x - self.bounds_origin.x,
            y: view_bounds.origin.y - self.bounds_origin.y,
        });
        self.sublayer_space_with(&own, false)
    }
}

fn presentation(layer: Id, now: f64) -> Presented {
    let bounds = crate::layer::bounds_of(layer);
    read_all_nodes(|nodes| {
        let fallback = Node::default();
        let node = nodes.get(&(layer as usize)).unwrap_or(&fallback);
        let animations = &node.animations;
        let width = presented(animations, "bounds.size.width", bounds.size.width, now);
        let height = presented(animations, "bounds.size.height", bounds.size.height, now);
        let x = presented(animations, "position.x", node.position.x, now);
        let y = presented(animations, "position.y", node.position.y, now);
        Presented {
            frame: NSRect {
                origin: NSPoint {
                    x: x - node.anchor.x * width,
                    y: y - node.anchor.y * height,
                },
                size: NSSize { width, height },
            },
            position: NSPoint { x, y },
            anchor: node.anchor,
            bounds_origin: bounds.origin,
            background: node.background,
            opacity: presented(animations, "opacity", node.opacity, now).clamp(0.0, 1.0),
            hidden: node.hidden,
            masks_to_bounds: node.masks_to_bounds,
            corner_radius: node.corner_radius,
            masked_corners: node.masked_corners,
            gravity: node.gravity,
            contents_opaque: node.contents_opaque,
            sublayers: drawing_order(nodes, &node.sublayers),
            transform: node.transform.axis_aligned(),
            sublayer_transform: node.sublayer_transform.axis_aligned(),
            geometry_flipped: node.geometry_flipped,
        }
    })
}

/// How a view's layer tree lands in its window's pixels.
struct Mapping {
    view_bounds: NSRect,
    rect: Rect,
    scale_x: f64,
    scale_y: f64,
    flipped: bool,
}

impl Mapping {
    fn for_view(view: Id, rect: Rect) -> Option<Self> {
        let view_bounds = crate::view::bounds_of(view);
        if view_bounds.size.width <= 0.0 || view_bounds.size.height <= 0.0 {
            return None;
        }
        Some(Self {
            view_bounds,
            rect,
            scale_x: rect.width as f64 / view_bounds.size.width,
            scale_y: rect.height as f64 / view_bounds.size.height,
            flipped: crate::view::is_flipped(view),
        })
    }

    /// A rectangle in the root layer's (the view's bounds') coordinates, in
    /// window pixels.
    fn to_pixels(&self, r: NSRect) -> Rect {
        let left = self.rect.x as f64 + (r.origin.x - self.view_bounds.origin.x) * self.scale_x;
        let top = match self.flipped {
            true => self.rect.y as f64 + (r.origin.y - self.view_bounds.origin.y) * self.scale_y,
            false => {
                let max_y = self.view_bounds.origin.y + self.view_bounds.size.height;
                self.rect.y as f64 + (max_y - (r.origin.y + r.size.height)) * self.scale_y
            }
        };
        let right = left + r.size.width * self.scale_x;
        let bottom = top + r.size.height * self.scale_y;
        Rect {
            x: left.round() as i64,
            y: top.round() as i64,
            width: (right.round() - left.round()) as i64,
            height: (bottom.round() - top.round()) as i64,
        }
    }
}

/// Source-over a straight-alpha colour into `store` over `rect`.
fn fill(store: &mut Store, rect: Rect, color: [f64; 4], opacity: f64) {
    let bounds = Rect {
        x: 0,
        y: 0,
        width: i64::from(store.width),
        height: i64::from(store.height),
    };
    let rect = rect.intersection(&bounds);
    let alpha = (color[3] * opacity).clamp(0.0, 1.0);
    if rect.is_empty() || alpha <= 0.0 {
        return;
    }
    let source = [color[2], color[1], color[0]].map(|c| c.clamp(0.0, 1.0) * alpha * 255.0);
    let keep = 1.0 - alpha;
    for row in rect.y..rect.y + rect.height {
        let start = (row as usize * store.width as usize + rect.x as usize) * 4;
        let end = start + rect.width as usize * 4;
        for pixel in store.pixels[start..end].as_chunks_mut::<4>().0 {
            for channel in 0..3 {
                pixel[channel] = (source[channel] + f64::from(pixel[channel]) * keep).round() as u8;
            }
            pixel[3] = (alpha * 255.0 + f64::from(pixel[3]) * keep).round() as u8;
        }
    }
}

/// How much of pixel `x`, `y` lies inside `shape` with its corners rounded.
fn rounded_coverage(shape: Rect, rounding: Rounding, x: i64, y: i64) -> f64 {
    // Native Core Animation honors cornerRadius beyond half the layer size.
    // Its edge raster uses a wider coverage transition than a single pixel.
    if rounding.is_square() {
        return 1.0;
    }
    let radius = rounding.radius;
    let cx = x as f64 + 0.5;
    let cy = y as f64 + 0.5;
    let left = shape.x as f64;
    let top = shape.y as f64;
    let right = left + shape.width as f64;
    let bottom = top + shape.height as f64;
    if !rounding.rounds(cx < (left + right) / 2.0, cy < (top + bottom) / 2.0) {
        return 1.0;
    }
    // The straight top/bottom edge already covers the central pixel strip.
    if radius <= shape.width as f64 / 2.0 && cx >= left + radius - 1.0 && cx <= right - radius + 1.0
    {
        return 1.0;
    }
    let dy = (top + radius - cy).max(cy - (bottom - radius)).max(0.0);
    // Native CA's center band has no corner cutoff, even if the radius
    // exceeds half the layer width (M2 CARenderer 10x50, radius=8).
    if dy <= 0.0 {
        return 1.0;
    }
    let dx = (left + radius - cx).max(cx - (right - radius)).max(0.0);
    (0.5 + (radius - (dx * dx + dy * dy).sqrt()) / std::f64::consts::SQRT_2).clamp(0.0, 1.0)
}

/// [`fill`] `shape` with its corners rounded, within `clip`.
fn fill_rounded(
    store: &mut Store,
    shape: Rect,
    clip: Rect,
    color: [f64; 4],
    opacity: f64,
    rounding: Rounding,
) {
    if rounding.is_square() {
        fill(store, shape.intersection(&clip), color, opacity);
        return;
    }
    let radius = rounding.radius;
    let bounds = Rect {
        x: 0,
        y: 0,
        width: i64::from(store.width),
        height: i64::from(store.height),
    };
    let area = shape.intersection(&clip).intersection(&bounds);
    if area.is_empty() {
        return;
    }
    let top = shape.y as f64;
    let bottom = top + shape.height as f64;
    for row in area.y..area.y + area.height {
        let cy = row as f64 + 0.5;
        let dy = (top + radius - cy).max(cy - (bottom - radius)).max(0.0);
        if dy <= 0.0 {
            // The center band has no corner cutoff, including when the
            // radius is wider than half the shape (native CA 10x50/r8).
            fill(
                store,
                Rect {
                    x: area.x,
                    y: row,
                    width: area.width,
                    height: 1,
                },
                color,
                opacity,
            );
            continue;
        }
        for column in area.x..area.x + area.width {
            let coverage = rounded_coverage(shape, rounding, column, row);
            if coverage > 0.0 {
                fill(
                    store,
                    Rect {
                        x: column,
                        y: row,
                        width: 1,
                        height: 1,
                    },
                    color,
                    opacity * coverage,
                );
            }
        }
    }
}

/// A layer's contents as pixels to draw: premultiplied B, G, R, A rows, or
/// R, G, B, A where `swap` says so.
struct Source<'a> {
    width: usize,
    height: usize,
    stride: usize,
    bytes: &'a [u8],
    swap: bool,
}

/// Say once that a surface in `format` is not drawn.
fn say_undrawn_format(format: u32) {
    static SAID: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.contains(&format) {
        said.push(format);
        eprintln!(
            "rosemary: appkit: layer contents in IOSurface pixel format {:?} are not drawn; only \
             'BGRA' and 'RGBA' are",
            String::from_utf8_lossy(&format.to_be_bytes())
        );
    }
}

/// Premultiplied BGRA pixels of a `CGImage` or an `NSImage`, top row first.
fn decode_contents(contents: usize) -> Option<(usize, usize, Vec<u8>)> {
    if let Some(decoded) = crate::graphics::image_bgra(contents as CFTypeRef) {
        return Some(decoded);
    }
    let bitmap = crate::image::bitmap(contents as Id)?;
    let mut pixels = bitmap.pixels;
    for texel in pixels.as_chunks_mut::<4>().0 {
        let a = u16::from(texel[3]);
        let scale = |c: u8| ((u16::from(c) * a + 127) / 255) as u8;
        *texel = [scale(texel[2]), scale(texel[1]), scale(texel[0]), texel[3]];
    }
    Some((bitmap.width as usize, bitmap.height as usize, pixels))
}

fn snapshot_source(snapshot: &iosurface::Snapshot) -> Source<'_> {
    Source {
        width: snapshot.width,
        height: snapshot.height,
        stride: snapshot.width * 4,
        bytes: snapshot.bytes(),
        swap: snapshot.pixel_format != iosurface::PIXEL_FORMAT_BGRA,
    }
}

/// Run `f` over `layer`'s contents, if it has any this can draw.
fn with_contents<T>(layer: Id, f: impl FnOnce(Source) -> T) -> Option<T> {
    let (held, cached, previous, revision, _reading) = with_node(layer, |node| {
        // Drawn here, it needs a snapshot of new contents again.
        node.shown_from_memory = false;
        let cached = node
            .decoded
            .as_ref()
            .is_some_and(|(object, ..)| *object == node.contents);
        let reading = (node.contents != 0).then(|| {
            node.active_contents_reads += 1;
            // Retain while the compositor uses the layer outside NODES.
            objc::arc::retain(layer);
            ContentsRead {
                layer,
                revision: node.contents_revision,
            }
        });
        (
            HeldContents::new(node.contents),
            cached,
            node.surface_snapshot.clone(),
            node.contents_revision,
            reading,
        )
    });
    let contents = held.0;
    if contents == 0 {
        return None;
    }
    if iosurface::is_surface(contents as CFTypeRef) {
        // SAFETY: held pins both the allocation and its compositor use count.
        let snapshot = unsafe { iosurface::snapshot(contents as CFTypeRef, previous.as_ref()) };
        #[cfg(test)]
        tests::pause_after_snapshot();
        match snapshot {
            Ok(snapshot) => {
                with_node(layer, |node| {
                    if node.contents_revision == revision {
                        if !(node.surface_snapshot.as_ref())
                            .is_some_and(|old| old.same_bytes(&snapshot))
                        {
                            new_gpu_picture(node, None);
                        }
                        node.surface_snapshot = Some(snapshot.clone());
                        node.surface_publication = None;
                        node.surface_retry = false;
                    }
                });
                return Some(f(snapshot_source(&snapshot)));
            }
            Err(iosurface::SnapshotError::Busy) => {
                with_node(layer, |node| {
                    if node.contents_revision == revision {
                        node.surface_retry = true;
                    }
                });
                // Keep the last committed image while a producer is painting;
                // with none yet, the live pixels below beat a blank layer.
                if let Some(snapshot) = previous {
                    return Some(f(snapshot_source(&snapshot)));
                }
            }
            // Large packed IOSurfaces still need generation tracking, even
            // when retaining their full pixel image would be excessive.
            Err(iosurface::SnapshotError::Unsupported) => {}
        }
    }
    if let Some(surface) = iosurface::pixels(contents as CFTypeRef) {
        let swap = match surface.pixel_format {
            iosurface::PIXEL_FORMAT_BGRA => false,
            iosurface::PIXEL_FORMAT_RGBA => true,
            format => {
                say_undrawn_format(format);
                return None;
            }
        };
        if surface.planar
            || surface.bytes_per_element != 4
            || surface.width == 0
            || surface.height == 0
        {
            return None;
        }
        // SAFETY: the surface is retained by the layer, and its allocation
        // covers `bytes_per_row` bytes for each of its rows.
        let bytes = unsafe {
            std::slice::from_raw_parts(surface.data, surface.bytes_per_row * surface.height)
        };
        let publication = iosurface::publication(contents as CFTypeRef);
        let drawn = f(Source {
            width: surface.width,
            height: surface.height,
            stride: surface.bytes_per_row,
            bytes,
            swap,
        });
        with_node(layer, |node| {
            if node.contents_revision == revision {
                node.surface_snapshot = None;
                // A writer still holds the surface, so these pixels may be
                // half painted: draw again once it unlocks.
                node.surface_retry = matches!(publication, Err(iosurface::SnapshotError::Busy));
                node.surface_publication = publication.ok();
            }
        });
        return Some(drawn);
    }
    if !cached {
        let decoded = decode_contents(contents)?;
        with_node(layer, |node| {
            if node.contents == contents {
                node.decoded = Some((contents, decoded.0, decoded.1, decoded.2));
            }
        });
    }
    read_node(layer, |node| {
        let (_, width, height, pixels) = node?.decoded.as_ref()?;
        Some(f(Source {
            width: *width,
            height: *height,
            stride: width * 4,
            bytes: pixels,
            swap: false,
        }))
    })
}

/// Where contents of `width` by `height` window pixels land in `bounds`.
fn place(gravity: Gravity, bounds: Rect, width: f64, height: f64) -> (f64, f64, f64, f64) {
    let (bx, by) = (bounds.x as f64, bounds.y as f64);
    let (bw, bh) = (bounds.width as f64, bounds.height as f64);
    let fit = |scale: f64| {
        let (w, h) = (width * scale, height * scale);
        (bx + (bw - w) / 2.0, by + (bh - h) / 2.0, w, h)
    };
    match gravity {
        Gravity::Resize => return (bx, by, bw, bh),
        Gravity::ResizeAspect => return fit((bw / width).min(bh / height)),
        Gravity::ResizeAspectFill => return fit((bw / width).max(bh / height)),
        _ => {}
    }
    let x = match gravity {
        Gravity::Left | Gravity::TopLeft | Gravity::BottomLeft => bx,
        Gravity::Right | Gravity::TopRight | Gravity::BottomRight => bx + bw - width,
        _ => bx + (bw - width) / 2.0,
    };
    let y = match gravity {
        Gravity::Top | Gravity::TopLeft | Gravity::TopRight => by,
        Gravity::Bottom | Gravity::BottomLeft | Gravity::BottomRight => by + bh - height,
        _ => by + (bh - height) / 2.0,
    };
    (x, y, width, height)
}

/// The window pixels contents of `width` by `height` pixels cover when
/// `layer`'s bounds fill `bounds`, `scale` window pixels to the point: the
/// bounds themselves under the default `resize` gravity, and otherwise the
/// contents at their own size, `contentsScale` pixels to the point, placed
/// as the gravity says. `None` for contents with no area.
pub(crate) fn contents_rect(
    layer: Id,
    bounds: Rect,
    scale: (f64, f64),
    (width, height): (u32, u32),
) -> Option<Rect> {
    let gravity = read_node(layer, |node| {
        node.map_or(Gravity::Resize, |node| node.gravity)
    });
    let contents_scale = crate::layer::contents_scale_of(layer);
    source_area(place(
        gravity,
        bounds,
        f64::from(width) / contents_scale * scale.0,
        f64::from(height) / contents_scale * scale.1,
    ))
}

/// Whether an image of `source` pixels placed at `placed` is drawn with each
/// of its pixels on one of the window's, in the same order.
fn drawn_one_to_one(
    (x, y, width, height): (f64, f64, f64, f64),
    source: (usize, usize),
    mirror: (bool, bool),
) -> bool {
    mirror == (false, false)
        && (x - x.round()).abs() < 1e-9
        && (y - y.round()).abs() < 1e-9
        && width == source.0 as f64
        && height == source.1 as f64
}

/// Use the same gravity and pixel-edge rounding as draw_contents, without
/// snapshotting the IOSurface just to check whether it can paint any pixels.
/// `delta` confines the answer to those source rectangles and keeps what
/// `clip` hid. Contents not drawn one to one are answered whole.
#[allow(clippy::too_many_arguments)]
fn contents_damage(
    contents: usize,
    layer: Id,
    gravity: Gravity,
    bounds: Rect,
    scale: (f64, f64),
    clip: Rect,
    mirror: (bool, bool),
    delta: Option<&mut Vec<Rect>>,
) -> Option<Rect> {
    let source = iosurface::pixels(contents as CFTypeRef)?;
    let contents_scale = crate::layer::contents_scale_of(layer);
    let placed = place(
        gravity,
        bounds,
        source.width as f64 / contents_scale * scale.0,
        source.height as f64 / contents_scale * scale.1,
    );
    let mut area = source_area(placed)?.intersection(&clip);
    if let Some(delta) = delta {
        if drawn_one_to_one(placed, (source.width, source.height), mirror) {
            let (left, top) = (placed.0.round() as i64, placed.1.round() as i64);
            let moved = |rect: Rect, x, y| Rect {
                x: rect.x + x,
                y: rect.y + y,
                ..rect
            };
            let shown = delta.iter().fold(Rect::default(), |shown, rect| {
                shown.union(&moved(*rect, left, top).intersection(&area))
            });
            let hiding = [moved(clip, -left, -top)];
            *delta = delta
                .iter()
                .flat_map(|rect| rect.subtract(&hiding))
                .collect();
            area = shown;
        } else if !area.is_empty() {
            // As a publication: shown in part is shown.
            delta.clear();
        }
    }
    (!area.is_empty()).then_some(area)
}

/// The exact integer pixel rectangle which draw_contents can sample, for an
/// image placed by `place`.
fn source_area((x, y, width, height): (f64, f64, f64, f64)) -> Option<Rect> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let area = Rect {
        x: x.round() as i64,
        y: y.round() as i64,
        width: ((x + width).round() - x.round()) as i64,
        height: ((y + height).round() - y.round()) as i64,
    };
    (!area.is_empty()).then_some(area)
}

fn contents_stay_in_bounds(gravity: Gravity) -> bool {
    matches!(gravity, Gravity::Resize | Gravity::ResizeAspect)
}

/// Draw `layer`'s contents into `store` for a layer at `bounds` in window
/// pixels, `scale` window pixels to the point, within `clip`, source-over,
/// mirrored in x and y as `mirror` says. `opaque` contents have their alpha
/// ignored.
#[allow(clippy::too_many_arguments)]
fn draw_contents(
    store: &mut Store,
    layer: Id,
    bounds: Rect,
    scale: (f64, f64),
    clip: Rect,
    opacity: f64,
    mirror: (bool, bool),
    opaque: bool,
) {
    if opacity <= 0.0 || bounds.is_empty() || clip.is_empty() {
        return;
    }
    let gravity = read_node(layer, |node| {
        node.map_or(Gravity::Resize, |node| node.gravity)
    })
    .mirrored(mirror);
    // Do not advance the snapshot of a surface unless its *source image*
    // intersects the pixels actually being repainted. Checking layer bounds
    // alone is insufficient for aspect-fit letterboxing and overhang gravity.
    let held = read_node(layer, |node| {
        node.map(|node| HeldContents::new(node.contents))
    });
    if let Some(held) = held {
        if iosurface::is_surface(held.0 as CFTypeRef) {
            if contents_damage(held.0, layer, gravity, bounds, scale, clip, mirror, None).is_none()
            {
                return;
            }
        } else if contents_stay_in_bounds(gravity) && bounds.intersection(&clip).is_empty() {
            return;
        }
    } else if contents_stay_in_bounds(gravity) && bounds.intersection(&clip).is_empty() {
        return;
    }
    let contents_scale = crate::layer::contents_scale_of(layer);
    with_contents(layer, |source| {
        let placed = place(
            gravity,
            bounds,
            source.width as f64 / contents_scale * scale.0,
            source.height as f64 / contents_scale * scale.1,
        );
        let Some(placed_area) = source_area(placed) else {
            return;
        };
        let area = placed_area.intersection(&clip).intersection(&Rect {
            x: 0,
            y: 0,
            width: i64::from(store.width),
            height: i64::from(store.height),
        });
        if area.is_empty() {
            return;
        }
        // A pixel-aligned, unscaled BGRA image needs no nearest-neighbour
        // coordinate calculation. Opaque rows can be copied directly.
        if !source.swap
            && drawn_one_to_one(placed, (source.width, source.height), mirror)
            && opacity >= 1.0
        {
            composite_identity_bgra(store, &source, area, placed_area.x, placed_area.y, opaque);
            return;
        }
        let sample = |at: usize, extent: usize, count: usize, mirrored: bool| {
            let index = source_pixel(at, extent, count);
            match mirrored {
                true => count - 1 - index,
                false => index,
            }
        };
        let columns: Vec<usize> = (area.x..area.x + area.width)
            .map(|column| {
                sample(
                    (column - placed_area.x) as usize,
                    placed_area.width as usize,
                    source.width,
                    mirror.0,
                )
            })
            .collect();
        let fraction = (opacity.min(1.0) * 256.0).round() as u32;
        for row in area.y..area.y + area.height {
            let from = sample(
                (row - placed_area.y) as usize,
                placed_area.height as usize,
                source.height,
                mirror.1,
            );
            let from = &source.bytes[from * source.stride..from * source.stride + source.width * 4];
            let base = (row as usize * store.width as usize + area.x as usize) * 4;
            let to = &mut store.pixels[base..base + area.width as usize * 4];
            for (target, &column) in to.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
                let t = &from[column * 4..column * 4 + 4];
                let alpha = if opaque { u8::MAX } else { t[3] };
                let texel = match source.swap {
                    true => [t[2], t[1], t[0], alpha],
                    false => [t[0], t[1], t[2], alpha],
                };
                if fraction >= 256 && texel[3] == 255 {
                    *target = texel;
                    continue;
                }
                let alpha = u32::from(texel[3]) * fraction / 256;
                for channel in 0..4 {
                    let s = u32::from(texel[channel]) * fraction / 256;
                    let d = u32::from(target[channel]) * (255 - alpha) / 255;
                    target[channel] = (s + d).min(255) as u8;
                }
            }
        }
    });
}

/// Draw a pixel-aligned BGRA source at native scale, clipping to `area`.
fn composite_identity_bgra(
    store: &mut Store,
    source: &Source<'_>,
    area: Rect,
    x: i64,
    y: i64,
    opaque: bool,
) {
    for row in area.y..area.y + area.height {
        let from = (row - y) as usize * source.stride + (area.x - x) as usize * 4;
        let length = area.width as usize * 4;
        let source_row = &source.bytes[from..from + length];
        let to = (row as usize * store.width as usize + area.x as usize) * 4;
        let target_row = &mut store.pixels[to..to + length];
        if opaque {
            target_row.copy_from_slice(source_row);
            for pixel in target_row.as_chunks_mut::<4>().0 {
                pixel[3] = u8::MAX;
            }
        } else {
            source_over(target_row, source_row);
        }
    }
}

/// Pixels [`source_over`] classifies at once: enough for its reductions to
/// vectorize, few enough that a mixed block costs little.
const SOURCE_OVER_BLOCK: usize = 16;

/// Blend premultiplied BGRA `source` over `target`. A toolkit's window-sized
/// layer is mostly opaque or clear, so whole blocks of those are copied or
/// skipped, and only blocks with partial pixels are blended one by one.
fn source_over(target: &mut [u8], source: &[u8]) {
    let target = target.as_chunks_mut::<4>().0;
    let source = source.as_chunks::<4>().0;
    for (target, source) in target
        .chunks_mut(SOURCE_OVER_BLOCK)
        .zip(source.chunks(SOURCE_OVER_BLOCK))
    {
        let (all, any) = source.iter().fold((u32::MAX, 0), |(all, any), pixel| {
            let pixel = u32::from_le_bytes(*pixel);
            (all & pixel, any | pixel)
        });
        if all >> 24 == u32::from(u8::MAX) {
            target.copy_from_slice(source);
            continue;
        }
        if any == 0 {
            continue;
        }
        for (target, source) in target.iter_mut().zip(source) {
            let keep = 255 - u32::from(source[3]);
            for channel in 0..4 {
                let blended = u32::from(source[channel]) + u32::from(target[channel]) * keep / 255;
                target[channel] = blended.min(255) as u8;
            }
        }
    }
}

/// Which part of a view's layer tree [`render`] draws: the root layer's own
/// background and contents go under the view's drawing, the sublayers over it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pass {
    Background,
    /// The root layer's background color alone, under contents a GPU
    /// surface shows.
    BackgroundColor,
    Sublayers,
}

/// Draw `view`'s layer tree into `store`, where the view sits at `rect` and
/// may show within `clip`. Whether anything in it is still animating.
// Bound aggregate CA mask and opacity-isolation snapshots separately
// from the output Store.
const CA_CAPTURE_SCRATCH_BUDGET: usize = 32 * 1024 * 1024;

fn capture_scratch_clips(root: Id, store: &Store, clip: Rect) -> Vec<Rect> {
    let area = clip.intersection(&Rect {
        x: 0,
        y: 0,
        width: i64::from(store.width),
        height: i64::from(store.height),
    });
    if area.is_empty() {
        return Vec::new();
    }
    let max_snapshots = read_all_nodes(|nodes| {
        fn walk(nodes: &HashMap<usize, Node>, id: usize, depth: usize) -> usize {
            if depth > 64 {
                return 0;
            }
            let Some(node) = nodes.get(&id) else { return 0 };
            let local = usize::from(node.masks_to_bounds)
                + usize::from(node.opacity != 1.0 || !node.animations.is_empty());
            local
                + node
                    .sublayers
                    .iter()
                    .map(|child| walk(nodes, *child, depth + 1))
                    .max()
                    .unwrap_or(0)
        }
        walk(nodes, root as usize, 0)
    });
    if max_snapshots == 0
        || (area.width as u64)
            .saturating_mul(area.height as u64)
            .saturating_mul(4)
            .saturating_mul(max_snapshots as u64)
            <= CA_CAPTURE_SCRATCH_BUDGET as u64
    {
        return vec![area];
    }
    let pixels = CA_CAPTURE_SCRATCH_BUDGET / (4 * max_snapshots);
    let edge = (pixels as f64).sqrt().floor().max(1.0) as i64;
    let mut clips = Vec::new();
    let mut y = area.y;
    while y < area.y + area.height {
        let mut x = area.x;
        while x < area.x + area.width {
            clips.push(Rect {
                x,
                y,
                width: edge.min(area.x + area.width - x),
                height: edge.min(area.y + area.height - y),
            });
            x += edge;
        }
        y += edge;
    }
    clips
}

#[cfg(test)]
thread_local! {
    static LIVE_CA_CAPTURE_SCRATCH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PEAK_CA_CAPTURE_SCRATCH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct CaptureScratchCharge {
    #[cfg(test)]
    bytes: usize,
}
impl CaptureScratchCharge {
    fn new(bytes: usize) -> Self {
        #[cfg(test)]
        LIVE_CA_CAPTURE_SCRATCH.with(|live| {
            let value = live
                .get()
                .checked_add(bytes)
                .expect("scratch accounting overflow");
            live.set(value);
            PEAK_CA_CAPTURE_SCRATCH.with(|peak| peak.set(peak.get().max(value)));
        });
        #[cfg(not(test))]
        let _ = bytes;
        Self {
            #[cfg(test)]
            bytes,
        }
    }
}
impl Drop for CaptureScratchCharge {
    fn drop(&mut self) {
        #[cfg(test)]
        LIVE_CA_CAPTURE_SCRATCH.with(|live| live.set(live.get() - self.bytes));
    }
}

pub(crate) fn render(view: Id, store: &mut Store, rect: Rect, clip: Rect, pass: Pass) -> bool {
    render_with_root_opacity(view, store, rect, clip, pass, None)
}

/// A retained native view is rendered at unit root CA opacity; the retained
/// scene subsequently applies effective view/root/ancestor opacity to *all*
/// of its content, including NSView pixels and Core Animation sublayers.
/// Without this split, CA backgrounds were faded twice while drawRect pixels
/// were not faded by the native layer's opacity at all.
pub(crate) fn render_with_root_opacity(
    view: Id,
    store: &mut Store,
    rect: Rect,
    clip: Rect,
    pass: Pass,
    root_opacity: Option<f64>,
) -> bool {
    let root = crate::view::layer_of(view);
    if root.is_null() || crate::layer::is_metal(root) {
        return false;
    }
    let Some(mapping) = Mapping::for_view(view, rect) else {
        return false;
    };
    let view_bounds = mapping.view_bounds;
    let now = darwin::mach::media_time();
    let mut root_presented = presentation(root, now);
    if let Some(root_opacity) = root_opacity {
        root_presented.opacity = root_opacity;
    }
    if root_presented.hidden {
        return false;
    }
    match pass {
        Pass::Background | Pass::BackgroundColor => {
            let whole = mapping.to_pixels(view_bounds);
            if let Some(color) = root_presented.background {
                let own = Space::translation(NSPoint::default());
                fill_rounded(
                    store,
                    whole,
                    clip,
                    color,
                    root_presented.opacity,
                    own.rounding(
                        &mapping,
                        root_presented.corner_radius,
                        root_presented.masked_corners,
                    ),
                );
            }
            if pass == Pass::Background {
                draw_contents(
                    store,
                    root,
                    whole,
                    (mapping.scale_x, mapping.scale_y),
                    clip,
                    root_presented.opacity,
                    (false, false),
                    root_presented.contents_opaque,
                );
            }
            false
        }
        Pass::Sublayers => {
            let clip = match root_presented.masks_to_bounds {
                true => clip.intersection(&mapping.to_pixels(view_bounds)),
                false => clip,
            };
            let mut animating = retire(root, now);
            let Some(space) = root_presented.root_sublayer_space(view_bounds) else {
                return animating;
            };
            for tile in capture_scratch_clips(root, store, clip) {
                for &child in &root_presented.sublayers {
                    animating |= draw_layer(
                        store,
                        &mapping,
                        child as Id,
                        &space,
                        tile,
                        root_presented.opacity,
                        now,
                        0,
                    );
                }
            }
            animating
        }
    }
}

/// Draw `layer`, whose superlayer places its sublayers in `space`, and its
/// sublayers.
#[allow(clippy::too_many_arguments)]
fn draw_layer(
    store: &mut Store,
    mapping: &Mapping,
    layer: Id,
    space: &Space,
    clip: Rect,
    opacity: f64,
    now: f64,
    depth: usize,
) -> bool {
    draw_layer_filtered(
        store,
        mapping,
        layer,
        space,
        clip,
        opacity,
        now,
        depth,
        &[],
        &[],
        &[],
    )
}

/// A selected CPU run may implement a CALayer opacity group only when it
/// owns all rendered descendants. A segment cut by an NSView-backed source
/// cannot blend that missing source into the CPU group.
fn owns_complete_opacity_group(layer: Id, selected: &[usize], excluded: &[usize]) -> bool {
    if selected.is_empty() && excluded.is_empty() {
        return true;
    }
    read_all_nodes(|nodes| {
        fn scan(
            nodes: &HashMap<usize, Node>,
            id: usize,
            selected: &[usize],
            excluded: &[usize],
            depth: usize,
        ) -> bool {
            if depth > 64 || excluded.contains(&id) {
                return false;
            }
            let Some(node) = nodes.get(&id) else {
                return true;
            };
            if (node.background.is_some_and(|c| c[3] > 0.0) || node.contents != 0)
                && !selected.contains(&id)
            {
                return false;
            }
            node.sublayers
                .iter()
                .all(|&child| scan(nodes, child, selected, excluded, depth + 1))
        }
        scan(nodes, layer as usize, selected, excluded, 0)
    })
}

/// Preserve premultiplied BGRA destination pixels outside a CA round clip.
/// Apply the mask to the source-over *contribution*, so both opaque and
/// translucent contents retain their original over compositing semantics.
fn paint_rounded_contribution(
    store: &mut Store,
    shape: Rect,
    clip: Rect,
    rounding: Rounding,
    paint: impl FnOnce(&mut Store),
) {
    if rounding.is_square() {
        paint(store);
        return;
    }
    let area = shape.intersection(&clip).intersection(&Rect {
        x: 0,
        y: 0,
        width: i64::from(store.width),
        height: i64::from(store.height),
    });
    if area.is_empty() {
        return;
    }
    let row_bytes = area.width as usize * 4;
    let mut before = Vec::with_capacity(row_bytes * area.height as usize);
    for row in area.y..area.y + area.height {
        let start = (row as usize * store.width as usize + area.x as usize) * 4;
        before.extend_from_slice(&store.pixels[start..start + row_bytes]);
    }
    let _scratch = CaptureScratchCharge::new(before.len());
    paint(store);
    for (row, source) in before.chunks_exact(row_bytes).enumerate() {
        let y = area.y + row as i64;
        let start = (y as usize * store.width as usize + area.x as usize) * 4;
        let after = &mut store.pixels[start..start + row_bytes];
        for (column, (prior, current)) in source
            .as_chunks::<4>()
            .0
            .iter()
            .zip(after.as_chunks_mut::<4>().0.iter_mut())
            .enumerate()
        {
            let coverage = rounded_coverage(shape, rounding, area.x + column as i64, y);
            if coverage < 1.0 {
                for channel in 0..4 {
                    current[channel] = (f64::from(prior[channel]) * (1.0 - coverage)
                        + f64::from(current[channel]) * coverage)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_layer_filtered(
    store: &mut Store,
    mapping: &Mapping,
    layer: Id,
    space: &Space,
    clip: Rect,
    opacity: f64,
    now: f64,
    depth: usize,
    excluded: &[usize],
    selected: &[usize],
    gpu_groups: &[usize],
) -> bool {
    if excluded.contains(&(layer as usize)) {
        return false;
    }
    if depth > 64 {
        return false;
    }
    let mut animating = retire(layer, now);
    let presented = presentation(layer, now);
    if presented.hidden {
        return animating;
    }
    let Some(own) = presented.own_space(space) else {
        return animating;
    };
    let pixels = mapping.to_pixels(own.map_rect(presented.bounds()));
    let contents_scale = own.pixel_scale(mapping);
    // The Metal compositor isolates any CA group whose contents include
    // independently backed NSViews. The CPU run contributes unattenuated
    // source pixels to that same retained GPU group.
    let isolated_on_gpu = gpu_groups.contains(&(layer as usize));
    let group_alpha = presented.opacity.clamp(0.0, 1.0);
    let isolated = !isolated_on_gpu
        && group_alpha < 1.0
        && group_alpha > 0.0
        && !presented.sublayers.is_empty()
        && composites_as_group(layer)
        && owns_complete_opacity_group(layer, selected, excluded);
    // The native CA compositor applies a container opacity after its children
    // are composed. Remember the destination and temporarily draw at unit
    // group opacity; this avoids a second full-size backing-store allocation.
    let target = if isolated {
        layer_paint_extent(
            layer,
            mapping,
            space,
            Some(clip),
            excluded,
            selected,
            now,
            depth,
        )
        .unwrap_or_default()
    } else {
        Rect::default()
    }
    .intersection(&Rect {
        x: 0,
        y: 0,
        width: i64::from(store.width),
        height: i64::from(store.height),
    });
    let before = (isolated && !target.is_empty()).then(|| {
        let mut saved = Vec::with_capacity(target.width as usize * target.height as usize * 4);
        for row in target.y..target.y + target.height {
            let offset = (row as usize * store.width as usize + target.x as usize) * 4;
            saved.extend_from_slice(&store.pixels[offset..offset + target.width as usize * 4]);
        }
        saved
    });
    let _opacity_scratch = CaptureScratchCharge::new(before.as_ref().map_or(0, Vec::len));
    let opacity = opacity
        * if isolated || isolated_on_gpu {
            1.0
        } else {
            presented.opacity
        };
    let contents_clip = if presented.masks_to_bounds {
        clip.intersection(&pixels)
    } else {
        clip
    };
    let rounding = own.rounding(mapping, presented.corner_radius, presented.masked_corners);
    if selected.is_empty() || selected.contains(&(layer as usize)) {
        if let Some(color) = presented.background {
            fill_rounded(store, pixels, clip, color, opacity, rounding);
        }
        let has_contents = read_node(layer, |node| node.is_some_and(|node| node.contents != 0));
        let paint = |store: &mut Store| {
            draw_contents(
                store,
                layer,
                pixels,
                contents_scale,
                contents_clip,
                opacity,
                own.mirror,
                presented.contents_opaque,
            )
        };
        if has_contents && presented.masks_to_bounds {
            paint_rounded_contribution(store, pixels, contents_clip, rounding, paint);
        } else if has_contents {
            paint(store);
        }
    }
    let (inner, sublayers) = match presented.sublayer_space(&own) {
        Some(inner) => (inner, presented.sublayers),
        None => (own, Vec::new()),
    };
    if presented.masks_to_bounds && !sublayers.is_empty() {
        paint_rounded_contribution(store, pixels, contents_clip, rounding, |store| {
            for child in sublayers {
                animating |= draw_layer_filtered(
                    store,
                    mapping,
                    child as Id,
                    &inner,
                    contents_clip,
                    opacity,
                    now,
                    depth + 1,
                    excluded,
                    selected,
                    gpu_groups,
                );
            }
        });
    } else {
        for child in sublayers {
            animating |= draw_layer_filtered(
                store,
                mapping,
                child as Id,
                &inner,
                clip,
                opacity,
                now,
                depth + 1,
                excluded,
                selected,
                gpu_groups,
            );
        }
    }
    if let Some(before) = before {
        for (row, source) in before.chunks_exact(target.width as usize * 4).enumerate() {
            let offset = ((target.y as usize + row) * store.width as usize + target.x as usize) * 4;
            let after = &mut store.pixels[offset..offset + source.len()];
            for (&prior, pixel) in source.iter().zip(after.iter_mut()) {
                *pixel = (f64::from(prior) * (1.0 - group_alpha) + f64::from(*pixel) * group_alpha)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
        }
    }
    animating
}

/// A Metal root's own background/contents are not an overlay; its ordinary
/// non-view descendants are composited above its retained drawable.
pub(crate) fn has_renderable_sublayers(layer: Id) -> bool {
    read_node(layer, |node| {
        node.is_some_and(|node| !node.sublayers.is_empty())
    })
}

/// The paint order of a Metal root may interleave ordinary CALayers with
/// NSView-owned CALayers. Each native run must be represented independently.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MetalPaintStep {
    Native {
        selected: Vec<usize>,
        groups: Vec<crate::view::OpacityGroup>,
    },
    View {
        id: usize,
        groups: Vec<crate::view::OpacityGroup>,
    },
}

pub(crate) fn metal_paint_steps(root: Id, view_layers: &[usize], now: f64) -> Vec<MetalPaintStep> {
    read_all_nodes(|nodes| {
        fn contains_backed_view(
            nodes: &HashMap<usize, Node>,
            at: usize,
            view_layers: &[usize],
            depth: usize,
        ) -> bool {
            if depth >= 64 {
                return false;
            }
            if view_layers.contains(&at) {
                return true;
            }
            nodes.get(&at).is_some_and(|node| {
                node.sublayers
                    .iter()
                    .any(|&child| contains_backed_view(nodes, child, view_layers, depth + 1))
            })
        }
        fn walk(
            nodes: &HashMap<usize, Node>,
            at: usize,
            view_layers: &[usize],
            now: f64,
            groups: &mut Vec<crate::view::OpacityGroup>,
            depth: usize,
            out: &mut Vec<MetalPaintStep>,
        ) {
            if depth >= 64 {
                return;
            }
            if view_layers.contains(&at) {
                out.push(MetalPaintStep::View {
                    id: at,
                    groups: groups.clone(),
                });
                return;
            }
            let Some(node) = nodes.get(&at) else {
                return;
            };
            let alpha =
                presented(&node.animations, "opacity", node.opacity, now).clamp(0.0, 1.0) as f32;
            if alpha <= 0.0 || node.hidden {
                return;
            }
            // A fully CPU-owned ordinary group is handled by the existing
            // CA rasterizer. Cross-source groups need a separate GPU target.
            let isolate = alpha > 0.0
                && alpha < 1.0
                && !node.transform_only
                && contains_backed_view(nodes, at, view_layers, depth);
            if isolate {
                groups.push(crate::view::OpacityGroup {
                    id: at,
                    opacity: alpha,
                });
            }
            if node.background.is_some_and(|color| color[3] > 0.0) || node.contents != 0 {
                match out.last_mut() {
                    Some(MetalPaintStep::Native {
                        selected,
                        groups: previous,
                    }) if previous == groups => selected.push(at),
                    _ => out.push(MetalPaintStep::Native {
                        selected: vec![at],
                        groups: groups.clone(),
                    }),
                }
            }
            for child in drawing_order(nodes, &node.sublayers) {
                walk(nodes, child, view_layers, now, groups, depth + 1, out);
            }
            if isolate {
                groups.pop();
            }
        }
        let mut steps = Vec::new();
        if let Some(root) = nodes.get(&(root as usize)) {
            let mut groups = Vec::new();
            for child in drawing_order(nodes, &root.sublayers) {
                walk(nodes, child, view_layers, now, &mut groups, 0, &mut steps);
            }
        }
        steps
    })
}

/// Conservative physical extent of independently rasterized descendants.
/// A Metal root's children may escape its bounds when masksToBounds is false.
#[cfg(test)]
pub(crate) fn metal_sublayers_extent(view: Id, rect: Rect) -> Option<Rect> {
    metal_sublayers_extent_selected(view, rect, &[])
}

fn layer_paint_extent(
    layer: Id,
    mapping: &Mapping,
    space: &Space,
    clip: Option<Rect>,
    excluded: &[usize],
    selected: &[usize],
    now: f64,
    depth: usize,
) -> Option<Rect> {
    if depth >= 64 || excluded.contains(&(layer as usize)) {
        return None;
    }
    let shown = presentation(layer, now);
    if shown.hidden {
        return None;
    }
    let layer_space = shown.own_space(space)?;
    let pixels = mapping.to_pixels(layer_space.map_rect(shown.bounds()));
    let pixel_scale = layer_space.pixel_scale(mapping);
    // Empty CA containers contribute no source pixels themselves. Child
    // contents may, independently, exceed this frame under CA gravity.
    let (has_background, contents) = read_node(layer, |node| {
        node.map_or((false, 0), |node| {
            (node.background.is_some_and(|c| c[3] > 0.0), node.contents)
        })
    });
    let own = if shown.opacity <= 0.0
        || (!selected.is_empty() && !selected.contains(&(layer as usize)))
    {
        None
    } else {
        let mut own = has_background.then_some(pixels);
        if contents != 0 {
            let scale = crate::layer::contents_scale_of(layer);
            let source = if let Some(source) = iosurface::pixels(contents as CFTypeRef) {
                Some((source.width, source.height))
            } else {
                with_contents(layer, |source| (source.width, source.height))
            };
            let coverage = source
                .and_then(|(w, h)| {
                    source_area(place(
                        shown.gravity.mirrored(layer_space.mirror),
                        pixels,
                        w as f64 / scale * pixel_scale.0,
                        h as f64 / scale * pixel_scale.1,
                    ))
                })
                .or(Some(pixels));
            if let Some(coverage) = coverage {
                own = Some(own.map_or(coverage, |area| area.union(&coverage)));
            }
        }
        own.map(|area| clip.map_or(area, |clip| area.intersection(&clip)))
            .filter(|area| !area.is_empty())
    };
    let mut union = own;
    let child_clip = if shown.masks_to_bounds {
        Some(clip.map_or(pixels, |clip| clip.intersection(&pixels)))
    } else {
        clip
    };
    let Some(inner) = shown.sublayer_space(&layer_space) else {
        return union;
    };
    for child in shown.sublayers {
        if let Some(part) = layer_paint_extent(
            child as Id,
            mapping,
            &inner,
            child_clip,
            excluded,
            selected,
            now,
            depth + 1,
        ) {
            union = Some(union.map_or(part, |old| old.union(&part)));
        }
    }
    union
}

pub(crate) fn metal_sublayers_extent_selected(
    view: Id,
    rect: Rect,
    selected: &[usize],
) -> Option<Rect> {
    let root = crate::view::layer_of(view);
    let mapping = Mapping::for_view(view, rect)?;
    let now = darwin::mach::media_time();
    let presented = presentation(root, now);
    if presented.hidden {
        return None;
    }
    let excluded = crate::view::descendant_view_layers(view);
    let root_clip = presented
        .masks_to_bounds
        .then_some(mapping.to_pixels(mapping.view_bounds));
    let space = presented.root_sublayer_space(mapping.view_bounds)?;

    let mut union: Option<Rect> = None;
    for child in presented.sublayers {
        if let Some(part) = layer_paint_extent(
            child as Id,
            &mapping,
            &space,
            root_clip,
            &excluded,
            selected,
            now,
            0,
        ) {
            union = Some(union.map_or(part, |old| old.union(&part)));
        }
    }
    union
}

pub(crate) fn render_metal_sublayers_selected(
    view: Id,
    store: &mut Store,
    rect: Rect,
    clip: Rect,
    selected: &[usize],
    gpu_groups: &[usize],
) -> bool {
    let root = crate::view::layer_of(view);
    if root.is_null() || !crate::layer::is_metal(root) {
        return false;
    }
    let Some(mapping) = Mapping::for_view(view, rect) else {
        return false;
    };
    let now = darwin::mach::media_time();
    let presented = presentation(root, now);
    if presented.hidden {
        return false;
    }
    let excluded = crate::view::descendant_view_layers(view);
    let clip = if presented.masks_to_bounds {
        clip.intersection(&mapping.to_pixels(mapping.view_bounds))
    } else {
        clip
    };
    let Some(space) = presented.root_sublayer_space(mapping.view_bounds) else {
        return false;
    };
    let mut animating = false;
    for tile in capture_scratch_clips(root, store, clip) {
        for &child in &presented.sublayers {
            if excluded.contains(&child) {
                continue;
            }
            animating |= draw_layer_filtered(
                store,
                &mapping,
                child as Id,
                &space,
                tile,
                1.0,
                now,
                0,
                &excluded,
                selected,
                gpu_groups,
            );
        }
    }
    animating
}

/// Whether `layer`'s tree has anything to draw beyond the view's own pixels.
/// The layer tree under `layer`, for [`crate::view::describe`].
pub(crate) fn describe(layer: Id, depth: usize, out: &mut String) {
    use std::fmt::Write;

    // SAFETY: the layer a view or a parent layer holds.
    let class = unsafe { objc::object::class_of(layer) }.map_or("?", objc::class::Class::name_str);
    let rect = frame_of(layer);
    let children = read_node(layer, |node| {
        let node = node?;
        let contents = match iosurface::pixels(node.contents as CFTypeRef) {
            _ if node.contents == 0 => "none".to_string(),
            Some(pixels) => format!("surface {}x{}", pixels.width, pixels.height),
            None => format!("{:#x}", node.contents),
        };
        let _ = writeln!(
            out,
            "rosemary: appkit: {:indent$}[{class}] {layer:p} frame {}x{} at ({},{}) contents \
             {contents} opacity {}{}",
            "",
            rect.size.width,
            rect.size.height,
            rect.origin.x,
            rect.origin.y,
            node.opacity,
            if node.hidden { " hidden" } else { "" },
            indent = depth * 2,
        );
        Some(node.sublayers.clone())
    });
    for child in children.unwrap_or_default() {
        describe(child as Id, depth + 1, out);
    }
}

pub(crate) fn has_tree(layer: Id) -> bool {
    read_node(layer, |node| {
        node.is_some_and(|node| {
            node.background.is_some() || node.contents != 0 || !node.sublayers.is_empty()
        })
    })
}

pub(crate) fn install() {
    let layer = objc::class::lookup(c"CALayer").expect("declared before its methods");
    methods!(layer, {
        "frame" => frame, c"{CGRect={CGPoint=dd}{CGSize=dd}}16@0:8";
        "setFrame:" => set_frame, c"v48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
        "position" => position, c"{CGPoint=dd}16@0:8";
        "setPosition:" => set_position, c"v32@0:8{CGPoint=dd}16";
        "anchorPoint" => anchor_point, c"{CGPoint=dd}16@0:8";
        "setAnchorPoint:" => set_anchor_point, c"v32@0:8{CGPoint=dd}16";
        "backgroundColor" => background_color, c"^{CGColor=}16@0:8";
        "setBackgroundColor:" => set_background_color, c"v24@0:8^{CGColor=}16";
        "sublayers" => sublayers, c"@16@0:8";
        "superlayer" => superlayer, c"@16@0:8";
        "addSublayer:" => add_sublayer, c"v24@0:8@16";
        "setSublayers:" => set_sublayers, c"v24@0:8@16";
        "transform" => transform, c"{CATransform3D=dddddddddddddddd}16@0:8";
        "setTransform:" => set_transform, c"v144@0:8{CATransform3D=dddddddddddddddd}16";
        "affineTransform" => affine_transform, c"{CGAffineTransform=dddddd}16@0:8";
        "setAffineTransform:" => set_affine_transform, c"v64@0:8{CGAffineTransform=dddddd}16";
        "sublayerTransform" => sublayer_transform, c"{CATransform3D=dddddddddddddddd}16@0:8";
        "setSublayerTransform:" => set_sublayer_transform, c"v144@0:8{CATransform3D=dddddddddddddddd}16";
        "isGeometryFlipped" => is_geometry_flipped, c"c16@0:8";
        "setGeometryFlipped:" => set_geometry_flipped, c"v20@0:8c16";
        "maskedCorners" => masked_corners, c"Q16@0:8";
        "setMaskedCorners:" => set_masked_corners, c"v24@0:8Q16";
        "contentsRect" => contents_unit_rect, c"{CGRect={CGPoint=dd}{CGSize=dd}}16@0:8";
        "setContentsRect:" => set_contents_unit_rect,
            c"v48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
        "contentsOpaque" => contents_opaque, c"c16@0:8";
        "setContentsOpaque:" => set_contents_opaque, c"v20@0:8c16";
        "insertSublayer:atIndex:" => insert_sublayer_at_index, c"v28@0:8@16I24";
        "insertSublayer:above:" => insert_sublayer_above, c"v32@0:8@16@24";
        "insertSublayer:below:" => insert_sublayer_below, c"v32@0:8@16@24";
        "setContentsChanged" => set_contents_changed, c"v16@0:8";
        "removeFromSuperlayer" => remove_from_superlayer, c"v16@0:8";
        "masksToBounds" => masks_to_bounds, c"c16@0:8";
        "setMasksToBounds:" => set_masks_to_bounds, c"v20@0:8c16";
        "cornerRadius" => corner_radius, c"d16@0:8";
        "setCornerRadius:" => set_corner_radius, c"v24@0:8d16";
        "zPosition" => z_position, c"d16@0:8";
        "setZPosition:" => set_z_position, c"v24@0:8d16";
        "isHidden" => is_hidden, c"c16@0:8";
        "setHidden:" => set_hidden, c"v20@0:8c16";
        "opacity" => opacity, c"f16@0:8";
        "contents" => contents, c"@16@0:8";
        "setContents:" => set_contents, c"v24@0:8@16";
        "contentsGravity" => contents_gravity, c"@16@0:8";
        "setContentsGravity:" => set_contents_gravity, c"v24@0:8@16";
        "setOpacity:" => set_opacity, c"v20@0:8f16";
        "addAnimation:forKey:" => add_animation, c"v32@0:8@16@24";
        "animationForKey:" => animation_for_key, c"@24@0:8@16";
        "removeAnimationForKey:" => remove_animation_for_key, c"v24@0:8@16";
        "removeAllAnimations" => remove_all_animations, c"v16@0:8";
        "animationKeys" => animation_keys, c"@16@0:8";
    });

    // Core Animation ignores what a transform layer would itself draw or clip.
    // The values read back, but stay out of the `Node` that drawing consults.
    let transform = objc::class::lookup(c"CATransformLayer").expect("declared before its methods");
    methods!(transform, {
        "init" => transform_layer_init, c"@16@0:8";
        "backgroundColor" => crate::props::get_object, c"^{CGColor=}16@0:8";
        "setBackgroundColor:" => crate::props::set_retained, c"v24@0:8^{CGColor=}16";
        "contents" => crate::props::get_object, c"@16@0:8";
        "setContents:" => crate::props::set_retained, c"v24@0:8@16";
        "masksToBounds" => crate::props::get_bool, c"c16@0:8";
        "setMasksToBounds:" => crate::props::set_bool, c"v20@0:8c16";
        "cornerRadius" => crate::props::get_double, c"d16@0:8";
        "setCornerRadius:" => crate::props::set_double, c"v24@0:8d16";
    });

    let base = objc::class::lookup(c"CAAnimation").expect("declared before its methods");
    class_methods!(base, {
        "animation" => animation, c"@16@0:8";
    });
    methods!(base, {
        "init" => animation_init, c"@16@0:8";
        "dealloc" => animation_dealloc, c"v16@0:8";
        "copy" => animation_copy_plain, c"@16@0:8";
        "copyWithZone:" => animation_copy, c"@24@0:8^v16";
        "setDuration:" => set_duration, c"v24@0:8d16";
        "duration" => duration, c"d16@0:8";
        "setRepeatCount:" => set_repeat_count, c"v20@0:8f16";
        "repeatCount" => repeat_count, c"f16@0:8";
        "setRepeatDuration:" => set_repeat_duration, c"v24@0:8d16";
        "repeatDuration" => repeat_duration, c"d16@0:8";
        "setAutoreverses:" => set_autoreverses, c"v20@0:8c16";
        "autoreverses" => autoreverses, c"c16@0:8";
        "setSpeed:" => set_speed, c"v20@0:8f16";
        "speed" => speed, c"f16@0:8";
        "setBeginTime:" => set_begin_time, c"v24@0:8d16";
        "beginTime" => begin_time, c"d16@0:8";
        "setRemovedOnCompletion:" => set_removed_on_completion, c"v20@0:8c16";
        "isRemovedOnCompletion" => is_removed_on_completion, c"c16@0:8";
        "setFillMode:" => set_fill_mode, c"v24@0:8@16";
        "fillMode" => fill_mode, c"@16@0:8";
        "setTimingFunction:" => set_timing_function, c"v24@0:8@16";
        "timingFunction" => timing_function, c"@16@0:8";
        "setDelegate:" => set_animation_delegate, c"v24@0:8@16";
        "delegate" => animation_delegate, c"@16@0:8";
    });

    let property =
        objc::class::lookup(c"CAPropertyAnimation").expect("declared before its methods");
    class_methods!(property, {
        "animationWithKeyPath:" => animation_with_key_path, c"@24@0:8@16";
    });
    methods!(property, {
        "keyPath" => key_path, c"@16@0:8";
        "setKeyPath:" => set_key_path, c"v24@0:8@16";
    });

    let basic = objc::class::lookup(c"CABasicAnimation").expect("declared before its methods");
    methods!(basic, {
        "setFromValue:" => set_from_value, c"v24@0:8@16";
        "fromValue" => from_value, c"@16@0:8";
        "setToValue:" => set_to_value, c"v24@0:8@16";
        "toValue" => to_value, c"@16@0:8";
        "setByValue:" => set_by_value, c"v24@0:8@16";
        "byValue" => by_value, c"@16@0:8";
    });

    let timing =
        objc::class::lookup(c"CAMediaTimingFunction").expect("declared before its methods");
    class_methods!(timing, {
        "functionWithName:" => function_with_name, c"@24@0:8@16";
        "functionWithControlPoints::::" => function_with_control_points, c"@32@0:8f16f20f24f28";
    });
    methods!(timing, {
        "initWithControlPoints::::" => init_with_control_points, c"@32@0:8f16f20f24f28";
        "getControlPointAtIndex:values:" => get_control_point, c"v32@0:8Q16^f24";
        "dealloc" => timing_dealloc, c"v16@0:8";
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::status::send_rect_stret;

    use super::*;

    #[test]
    fn source_over_copies_skips_and_blends_by_block() {
        let (opaque, clear, partial) = ([10, 20, 30, 255], [0; 4], [40, 50, 60, 100]);
        let under = [1, 200, 100, 255];
        // An opaque block, a clear one, one with a partial pixel, and a tail.
        let mut source = [[opaque; SOURCE_OVER_BLOCK], [clear; SOURCE_OVER_BLOCK]].concat();
        source.extend([opaque; SOURCE_OVER_BLOCK]);
        source[2 * SOURCE_OVER_BLOCK + 3] = partial;
        source.extend([partial, opaque, clear]);
        let expected: Vec<[u8; 4]> = source
            .iter()
            .map(|&pixel| match pixel {
                [.., 255] => pixel,
                [0, 0, 0, 0] => under,
                // partial + under * (255 - 100) / 255
                _ => [40, 171, 120, 255],
            })
            .collect();
        let mut target = vec![under; source.len()].concat();
        source_over(&mut target, &source.concat());
        assert_eq!(target, expected.concat());
    }

    thread_local! {
        static SNAPSHOT_PAUSE: std::cell::RefCell<Option<(
            std::sync::Arc<std::sync::Barrier>,
            std::sync::Arc<std::sync::Barrier>,
        )>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn pause_after_snapshot() {
        SNAPSHOT_PAUSE.with(|pause| {
            if let Some((ready, resume)) = pause.borrow().as_ref() {
                ready.wait();
                resume.wait();
            }
        });
    }

    thread_local! {
        static SETTER_PAUSE: std::cell::RefCell<Option<(
            std::sync::Arc<std::sync::Barrier>,
            std::sync::Arc<std::sync::Barrier>,
        )>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn pause_after_setter_snapshot() {
        SETTER_PAUSE.with(|pause| {
            if let Some((ready, resume)) = pause.borrow().as_ref() {
                ready.wait();
                resume.wait();
            }
        });
    }

    #[test]
    fn metal_scene_inherits_superlayer_visibility_and_opacity() {
        // Side-table-only fixtures: the traversal must not dereference an
        // Objective-C object or publish a live window during this test.
        let parent = 0x2001usize as Id;
        let child = 0x2002usize as Id;
        with_node(parent, |node| {
            node.opacity = 0.5;
            node.hidden = false;
        });
        with_node(child, |node| {
            node.superlayer = parent as usize;
            node.opacity = 0.25;
            node.hidden = false;
        });
        assert!(!scene_hidden(child));
        assert_eq!(scene_opacity(child), 0.125);
        with_node(parent, |node| node.hidden = true);
        assert!(scene_hidden(child));
        with_node(parent, |node| node.hidden = false);
        with_node(child, |node| node.hidden = true);
        assert!(scene_hidden(child));
        with_node(child, |node| node.hidden = false);
        let mut nodes = NODES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(nodes) = nodes.as_mut() {
            nodes.remove(&(child as usize));
            nodes.remove(&(parent as usize));
        }
    }

    fn spec(duration: f64, repeat_count: f64) -> Spec {
        Spec {
            key_path: "position.x".into(),
            from: Some(0.0),
            to: Some(100.0),
            duration,
            repeat_count,
            ..Spec::default()
        }
    }

    #[test]
    fn a_linear_animation_moves_evenly_and_repeats() {
        let spec = spec(2.0, f64::INFINITY);
        let running = |start| {
            vec![(
                String::new(),
                Running {
                    object: 0,
                    spec: spec.clone(),
                    start,
                },
            )]
        };
        assert_eq!(
            presented(&running(10.0), "position.x", 5.0, 11.0).round(),
            50.0
        );
        // A second cycle starts over.
        assert_eq!(
            presented(&running(10.0), "position.x", 5.0, 13.0).round(),
            50.0
        );
        // Other key paths keep their model value.
        assert_eq!(presented(&running(10.0), "opacity", 0.5, 11.0), 0.5);
    }

    #[test]
    fn a_finished_animation_returns_to_the_model_value_unless_it_fills_forwards() {
        let mut spec = spec(1.0, 0.0);
        assert_eq!(progress(&spec, 0.0, 2.0), (None, true));
        spec.fill_mode = FILL_FORWARDS.into();
        assert_eq!(progress(&spec, 0.0, 2.0), (Some(1.0), true));
    }

    #[test]
    fn the_ease_curves_keep_their_ends_and_bend_the_middle() {
        let ease_in = named_timing(EASE_IN).unwrap();
        assert!(ease(ease_in, 0.0).abs() < 1e-9);
        assert!((ease(ease_in, 1.0) - 1.0).abs() < 1e-9);
        assert!(ease(ease_in, 0.5) < 0.5);
        let linear = named_timing(LINEAR).unwrap();
        assert!((ease(linear, 0.3) - 0.3).abs() < 1e-6);
    }

    fn send<A, R>(receiver: Id, selector: &str, argument: A) -> R {
        // SAFETY: each test sends a selector whose prototype is `(id, SEL, A)`.
        unsafe {
            let f: unsafe extern "C" fn(Id, Sel, A) -> R =
                std::mem::transmute(objc::msg::entry_returning::<R>());
            f(receiver, objc::sel::get(selector), argument)
        }
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
        NSRect {
            origin: NSPoint { x, y },
            size: NSSize { width, height },
        }
    }

    fn red_columns(store: &Store) -> Vec<usize> {
        (0..store.width as usize)
            .filter(|x| store.pixels[x * 4 + 2] == 255)
            .collect()
    }

    #[test]
    fn a_views_sublayer_is_drawn_at_its_animated_position() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 10.0, 4.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        assert!(!root.is_null());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 2.0, 4.0));
        // SAFETY: a fresh colour, retained by the layer below.
        let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1.0, 0.0, 0.0, 1.0) };
        send::<CFTypeRef, ()>(child, "setBackgroundColor:", red);
        send::<Id, ()>(root, "addSublayer:", child);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 4,
        };

        let mut store = Store::for_tests(10, 4);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert_eq!(red_columns(&store), [0, 1]);

        // Halfway through a slide of `position.x` from 1 to 9: at 5, so the
        // two-point-wide layer covers 4 and 5.
        let animation_class =
            objc::class::ptr(objc::class::lookup(c"CABasicAnimation").unwrap()) as Id;
        let key = foundation::string::from_str("position.x");
        let animation: Id = send(animation_class, "animationWithKeyPath:", key);
        let number = |value: f64| {
            corefoundation::collections::new_number(corefoundation::collections::Number::Float(
                value,
            )) as Id
        };
        let (from, to) = (number(1.0), number(9.0));
        send::<Id, ()>(animation, "setFromValue:", from);
        send::<Id, ()>(animation, "setToValue:", to);
        send::<f64, ()>(animation, "setDuration:", 100.0);
        send::<f64, ()>(
            animation,
            "setBeginTime:",
            darwin::mach::media_time() - 50.0,
        );
        // SAFETY: `-addAnimation:forKey:` is `void (id, SEL, id, id)`.
        unsafe {
            add_animation(
                child,
                objc::sel::get("addAnimation:forKey:"),
                animation,
                key,
            )
        };

        let mut store = Store::for_tests(10, 4);
        let animating = render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(animating);
        assert_eq!(red_columns(&store), [4, 5]);
        for object in [key, from, to] {
            objc::arc::release(object);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn identity_bgra_contents_match_per_pixel_blending_and_clip() {
        let mut store = Store::for_tests(5, 4);
        store.pixels.fill(17);
        let mut source_bytes = vec![0u8; 4 * 4 * 4];
        for (i, pixel) in source_bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *pixel = [
                ((i * 7) % 256) as u8,
                40,
                100,
                if i % 5 == 0 { 128 } else { 255 },
            ];
            if i % 7 == 3 {
                *pixel = [0; 4];
            }
        }
        let source = Source {
            width: 4,
            height: 4,
            stride: 16,
            bytes: &source_bytes,
            swap: false,
        };
        composite_identity_bgra(
            &mut store,
            &source,
            Rect {
                x: 2,
                y: 1,
                width: 3,
                height: 3,
            },
            1,
            0,
            false,
        );
        for row in 0..4usize {
            for col in 0..5usize {
                let mut expected = [17u8; 4];
                if (1..4).contains(&row) && (2..5).contains(&col) {
                    let sy = row;
                    let sx = col - 1;
                    let src: [u8; 4] = source_bytes[(sy * 4 + sx) * 4..(sy * 4 + sx + 1) * 4]
                        .try_into()
                        .unwrap();
                    if src[3] == 255 {
                        expected = src;
                    } else {
                        let keep = 255 - u32::from(src[3]);
                        for c in 0..4 {
                            expected[c] = (u32::from(src[c]) + u32::from(expected[c]) * keep / 255)
                                .min(255) as u8;
                        }
                    }
                }
                assert_eq!(
                    &store.pixels[(row * 5 + col) * 4..(row * 5 + col + 1) * 4],
                    &expected,
                    "pixel {col},{row}"
                );
            }
        }
    }

    #[test]
    fn a_fill_blends_over_what_is_there() {
        let mut store = Store::for_tests(2, 1);
        fill(
            &mut store,
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            [1.0, 0.0, 0.0, 0.5],
            1.0,
        );
        assert_eq!(&store.pixels[0..4], &[0, 0, 128, 128]);
        assert_eq!(&store.pixels[4..8], &[0, 0, 0, 0]);
    }

    /// A 2x1 BGRA surface: a red pixel then a green one.
    fn surface() -> CFTypeRef {
        surface_sized(2, 1)
    }

    /// A BGRA surface of two pixels, starting red then green.
    fn surface_sized(width: i64, height: i64) -> CFTypeRef {
        assert_eq!(width * height, 2);
        let surface = test_surface(width, height, iosurface::PIXEL_FORMAT_BGRA);
        // SAFETY: a surface four bytes a pixel.
        unsafe {
            let base = iosurface::IOSurfaceGetBaseAddress(surface) as *mut u8;
            std::ptr::copy_nonoverlapping([0, 0, 255, 255, 0, 255, 0, 255].as_ptr(), base, 8);
        }
        surface
    }

    /// A surface of `width` x `height` four-byte pixels in `format`.
    pub(crate) fn test_surface(width: i64, height: i64, format: u32) -> CFTypeRef {
        let number = |value: i64| {
            corefoundation::collections::new_number(corefoundation::collections::Number::Integer(
                value,
            ))
        };
        let key = |text: &str| corefoundation::base::interned_name(text) as usize as CFTypeRef;
        let options = corefoundation::collections::new_dictionary(
            &[
                (key("IOSurfaceWidth"), number(width)),
                (key("IOSurfaceHeight"), number(height)),
                (key("IOSurfaceBytesPerElement"), number(4)),
                (key("IOSurfacePixelFormat"), number(i64::from(format))),
            ],
            corefoundation::callbacks::Policy::from_key_callbacks(),
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        );
        // SAFETY: a dictionary of numbers.
        unsafe { iosurface::IOSurfaceCreate(options) }
    }

    unsafe extern "C" fn metal_backing_layer(_receiver: Id, _sel: Sel) -> Id {
        let class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        send(class, "layer", ())
    }

    /// `-setWantsLayer:` makes the layer with the view's own
    /// `-makeBackingLayer`, as Qt's `QNSView` relies on to get a
    /// `CAMetalLayer`, and the view becomes its delegate.
    #[test]
    fn a_wanted_layer_comes_from_the_views_make_backing_layer() {
        crate::bootstrap();
        let class = objc::class::lookup(c"RosemaryMetalBackedView").unwrap_or_else(|| {
            let class = corefoundation::base::register(
                c"RosemaryMetalBackedView",
                objc::class::lookup(c"NSView"),
                crate::view::INSTANCE_SIZE,
                false,
            );
            methods!(class, {
                "makeBackingLayer" => metal_backing_layer, c"@16@0:8";
            });
            class
        });
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(class, 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 10.0, 4.0));
        assert_eq!(send::<(), u8>(view, "wantsLayer", ()), 0);
        send::<u8, ()>(view, "setWantsLayer:", 1);
        assert_eq!(send::<(), u8>(view, "wantsLayer", ()), 1);
        let layer: Id = send(view, "layer", ());
        assert!(crate::layer::is_metal(layer));
        assert_eq!(crate::layer::delegate_of(layer), view);
        assert_eq!(crate::layer::bounds_of(layer).size.width, 10.0);
        send::<u8, ()>(view, "setWantsLayer:", 0);
        assert!(
            send::<(), Id>(view, "layer", ()).is_null(),
            "AppKit's layer goes"
        );
        objc::arc::pool_pop(pool);
    }

    /// A layer shows a surface at its top-left corner when its gravity says
    /// so, and holds a use count on it for as long as it does.
    #[test]
    fn a_surface_is_drawn_by_gravity_and_in_use_while_shown() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 4.0, 2.0));
        send::<isize, ()>(view, "setLayerContentsPlacement:", 11);
        assert_eq!(send::<(), isize>(view, "layerContentsPlacement", ()), 11);
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let layer: Id = send(view, "layer", ());
        let surface = surface();
        send::<Id, ()>(layer, "setContents:", surface as Id);
        // SAFETY: a live surface.
        assert_eq!(unsafe { iosurface::IOSurfaceIsInUse(surface) }, 1);

        let whole = Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        };
        let mut store = Store::for_tests(4, 2);
        render(view, &mut store, whole, whole, Pass::Background);
        // Top-left, unscaled: red, green, then nothing; the second row empty.
        assert_eq!(&store.pixels[0..8], &[0, 0, 255, 255, 0, 255, 0, 255]);
        assert_eq!(&store.pixels[8..32], &[0; 24]);

        send::<Id, ()>(layer, "setContents:", std::ptr::null_mut());
        // SAFETY: a live surface.
        unsafe {
            assert_eq!(iosurface::IOSurfaceIsInUse(surface), 0);
            corefoundation::api::CFRelease(surface);
        }
        objc::arc::pool_pop(pool);
    }

    /// Writes `pixels`, rows as wide as `surface`, under a CPU write lock.
    pub(crate) fn publish(surface: CFTypeRef, pixels: &[u8]) {
        // SAFETY: the test owns `surface`, four bytes a pixel, and brackets its CPU writes.
        unsafe {
            assert_eq!(
                iosurface::IOSurfaceLock(surface, 0, std::ptr::null_mut()),
                0
            );
            let base = iosurface::IOSurfaceGetBaseAddress(surface) as *mut u8;
            let stride = iosurface::IOSurfaceGetBytesPerRow(surface);
            let row_bytes = iosurface::IOSurfaceGetWidth(surface) * 4;
            for (index, row) in pixels.chunks(row_bytes).enumerate() {
                std::ptr::copy_nonoverlapping(row.as_ptr(), base.add(index * stride), row.len());
            }
            assert_eq!(
                iosurface::IOSurfaceUnlock(surface, 0, std::ptr::null_mut()),
                0
            );
        }
    }

    fn layer_image(layer: Id) -> Vec<u8> {
        with_contents(layer, |source| source.bytes[..8].to_vec()).unwrap()
    }

    /// Runs `test` on a new layer and a 2x1 surface, then releases both.
    fn with_layer_and_surface(test: impl FnOnce(Id, CFTypeRef)) {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let a = surface();
        test(send(class, "layer", ()), a);
        // SAFETY: the surface made above.
        unsafe { corefoundation::api::CFRelease(a) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_surface_shown_from_memory_set_again_unwritten_is_unchanged() {
        with_layer_and_surface(|layer, a| {
            if crate::backing::surface_dmabuf(a, false).is_none() {
                // This host cannot show a surface from its memory.
                return;
            }
            publish(a, &[1; 8]);
            replace_contents(layer, a as Id);
            set_shown_from_memory(layer, true);
            assert!(!replace_contents(layer, a as Id));
            assert!(replace_contents(layer, a as Id));
            publish(a, &[2; 8]);
            assert!(!replace_contents(layer, a as Id));
        });
    }

    #[test]
    fn a_surface_shown_from_memory_written_in_place_is_a_new_picture() {
        with_layer_and_surface(|layer, a| {
            if crate::backing::surface_dmabuf(a, false).is_none() {
                // This host cannot show a surface from its memory.
                return;
            }
            publish(a, &[1; 8]);
            replace_contents(layer, a as Id);
            assert_eq!(written_in_place(layer, a as usize), None);
            set_shown_from_memory(layer, true);
            replace_contents(layer, a as Id);
            let before = gpu_picture(layer);
            publish(a, &[2; 8]);
            let after = written_in_place(layer, a as usize).unwrap();
            assert_ne!(after, before);
            assert_eq!(gpu_picture(layer), after);
            assert!(replace_contents(layer, a as Id));
        });
    }

    #[test]
    fn a_scaled_pixel_centre_on_a_source_edge_picks_the_pixel_after_it() {
        // 7.5 of 11 is 15 of 22 exactly, which dividing first misses.
        assert_eq!(source_pixel(7, 11, 22), 15);
    }

    /// Publishes two pixels to `a` and sets it as `layer`'s contents again.
    fn show(layer: Id, a: CFTypeRef, left: [u8; 4], right: [u8; 4]) {
        publish(a, &[left, right].concat());
        replace_contents(layer, a as Id);
    }

    fn row(x: i64, width: i64) -> Rect {
        pixel_rect(x, 0, width, 1)
    }

    fn gpu_picture(layer: Id) -> u64 {
        read_node(layer, |node| node.unwrap().gpu_picture)
    }

    #[test]
    fn gpu_revisions_carry_what_changed_in_their_crop() {
        with_layer_and_surface(|layer, a| {
            let (red, green, blue) = ([0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]);
            let revision = |crop| gpu_contents_revision(layer, crop, gpu_picture(layer));
            show(layer, a, red, red);
            let (first, damage) = revision(row(0, 2));
            assert_eq!(damage, None);
            assert_eq!(revision(row(0, 2)), (first, None));
            show(layer, a, red, blue);
            let (second, damage) = revision(row(0, 2));
            assert_ne!(second, first);
            assert_eq!(damage, Some((first, row(1, 1))));
            // Another crop is another image, with nothing to patch.
            let (right, damage) = revision(row(1, 1));
            assert!(right != second && damage.is_none());
            // A change outside the crop leaves its image as it was.
            show(layer, a, green, blue);
            assert_eq!(revision(row(1, 1)), (right, None));
            show(layer, a, green, red);
            assert_eq!(revision(row(1, 1)).1, Some((right, row(0, 1))));
        });
    }

    #[test]
    fn a_revision_published_late_leaves_the_later_change_to_patch() {
        with_layer_and_surface(|layer, a| {
            let red = [0, 0, 255, 255];
            show(layer, a, red, red);
            let (first, _) = gpu_contents_revision(layer, row(0, 2), gpu_picture(layer));
            let read = gpu_picture(layer);
            show(layer, a, red, [255, 0, 0, 255]);
            // A capture that read its contents before the change publishes them.
            assert_eq!(gpu_contents_revision(layer, row(0, 2), read), (first, None));
            let (second, damage) = gpu_contents_revision(layer, row(0, 2), gpu_picture(layer));
            assert_ne!(second, first);
            assert_eq!(damage, Some((first, row(1, 1))));
        });
    }

    #[test]
    fn dedup_compares_against_owned_publication_and_detects_later_writes() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let a = surface();
        let b = surface();
        let red = [0, 0, 255, 255, 0, 0, 255, 255];
        let blue = [255, 0, 0, 255, 255, 0, 0, 255];
        publish(a, &red);
        publish(b, &red);
        assert!(!replace_contents(layer, a as Id));
        assert_eq!(layer_image(layer), red);
        assert!(replace_contents(layer, b as Id));
        assert!(!surface_tree_changed(layer, 0));

        // A producer changes the newly installed surface after deduplication.
        publish(b, &blue);
        assert!(surface_tree_changed(layer, 0));
        assert_eq!(layer_image(layer), blue);
        assert!(!surface_tree_changed(layer, 0));

        // Two live buffers can now agree while the last published image differs.
        publish(b, &red);
        assert!(!replace_contents(layer, a as Id));
        assert_eq!(layer_image(layer), red);
        assert!(replace_contents(layer, b as Id));
        assert!(read_node(layer, |node| node
            .unwrap()
            .surface_snapshot
            .is_some()));
        unsafe {
            corefoundation::api::CFRelease(a);
            corefoundation::api::CFRelease(b);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn initial_unpublished_surface_is_redrawn_after_first_cpu_publication() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let initial = surface();
        let first = [0, 0, 255, 255, 0, 255, 0, 255];
        let second = [255, 0, 0, 255, 255, 0, 0, 255];

        // The constructor populated visible bytes without ever publishing.
        assert!(!replace_contents(layer, initial as Id));
        assert_eq!(layer_image(layer), first);
        assert!(!surface_tree_changed(layer, 0));

        // The producer keeps its contents pointer and publishes its first frame.
        publish(initial, &second);
        assert!(
            surface_tree_changed(layer, 0),
            "first publication must invalidate"
        );
        assert_eq!(layer_image(layer), second);
        assert!(!surface_tree_changed(layer, 0));

        // A no-op publication is still a publication, but never compared
        // for deduplication against a previously untracked initial image.
        let another = surface();
        assert!(!replace_contents(layer, another as Id));
        assert_eq!(layer_image(layer), first);
        publish(another, &first);
        assert!(surface_tree_changed(layer, 0));
        assert_eq!(layer_image(layer), first);
        assert!(!surface_tree_changed(layer, 0));
        unsafe {
            corefoundation::api::CFRelease(initial);
            corefoundation::api::CFRelease(another);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn in_place_surface_reuse_updates_the_published_image() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let surface = surface();
        publish(surface, &[7; 8]);
        assert!(!replace_contents(layer, surface as Id));
        publish(surface, &[9; 8]);
        assert!(!replace_contents(layer, surface as Id));
        assert_eq!(layer_image(layer), [9; 8]);
        publish(surface, &[9; 8]);
        assert!(replace_contents(layer, surface as Id));
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_busy_replacement_keeps_the_last_image_and_retries_after_unlock() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let old = surface();
        let next = surface();
        publish(old, &[4; 8]);
        replace_contents(layer, old as Id);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let next_address = next as usize;
        let writer = std::thread::spawn(move || unsafe {
            let next = next_address as CFTypeRef;
            iosurface::IOSurfaceLock(next, 0, std::ptr::null_mut());
            let base = iosurface::IOSurfaceGetBaseAddress(next) as *mut u8;
            std::ptr::write_bytes(base, 8, 4);
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            std::ptr::write_bytes(base.add(4), 8, 4);
            iosurface::IOSurfaceUnlock(next, 0, std::ptr::null_mut());
        });
        started_rx.recv().unwrap();
        assert!(!replace_contents(layer, next as Id));
        unsafe { corefoundation::api::CFRelease(old) };
        assert_eq!(layer_image(layer), [4; 8]);
        assert!(!surface_tree_changed(layer, 0)); // Still locked: no complete image.
        finish_tx.send(()).unwrap();
        writer.join().unwrap();
        assert!(surface_tree_changed(layer, 0));
        assert_eq!(layer_image(layer), [8; 8]);
        assert!(!surface_tree_changed(layer, 0));
        unsafe {
            assert_eq!(iosurface::IOSurfaceIsInUse(next), 1);
            corefoundation::api::CFRelease(next);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn replacing_during_an_inflight_snapshot_cannot_suppress_damage() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let a = surface();
        let b = surface();
        let red = [0, 0, 255, 255, 0, 0, 255, 255];
        let blue = [255, 0, 0, 255, 255, 0, 0, 255];
        publish(a, &red);
        publish(b, &red);
        assert!(!replace_contents(layer, a as Id));
        publish(a, &blue);
        let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
        let resume = std::sync::Arc::new(std::sync::Barrier::new(2));
        let thread_ready = ready.clone();
        let thread_resume = resume.clone();
        let address = layer as usize;
        let painter = std::thread::spawn(move || {
            SNAPSHOT_PAUSE.with(|pause| *pause.borrow_mut() = Some((thread_ready, thread_resume)));
            with_contents(address as Id, |source| source.bytes[..8].to_vec()).unwrap()
        });
        ready.wait();
        let suppressed = replace_contents(layer, b as Id);
        resume.wait();
        let rendered = painter.join().unwrap();
        assert_eq!(rendered, blue);
        assert!(!suppressed, "an in-flight old image must force damage");
        assert_eq!(layer_image(layer), red);
        assert!(!surface_tree_changed(layer, 0));
        unsafe {
            corefoundation::api::CFRelease(a);
            corefoundation::api::CFRelease(b);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn completed_draw_during_setter_comparison_prevents_false_deduplication() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let previous = surface();
        let replacement = surface();
        let red = [0, 0, 255, 255, 0, 0, 255, 255];
        let blue = [255, 0, 0, 255, 255, 0, 0, 255];
        publish(previous, &red);
        publish(replacement, &red);
        assert!(!replace_contents(layer, previous as Id));
        assert_eq!(layer_image(layer), red);
        let before = read_node(layer, |node| node.unwrap().completed_contents_reads);
        let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
        let resume = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (thread_ready, thread_resume) = (ready.clone(), resume.clone());
        let (address, replacement_address) = (layer as usize, replacement as usize);
        let setter = std::thread::spawn(move || {
            SETTER_PAUSE.with(|pause| *pause.borrow_mut() = Some((thread_ready, thread_resume)));
            replace_contents(address as Id, replacement_address as Id)
        });
        ready.wait();
        // The setter has already compared red against red, and is paused.
        // A complete compositor read of blue invalidates that comparison.
        publish(previous, &blue);
        assert_eq!(layer_image(layer), blue);
        assert!(read_node(layer, |node| node.unwrap().completed_contents_reads) > before);
        resume.wait();
        assert!(
            !setter.join().unwrap(),
            "an intervening completed draw must force damage"
        );
        assert_eq!(
            read_node(layer, |node| node.unwrap().contents),
            replacement as usize
        );
        assert_eq!(layer_image(layer), red);
        unsafe {
            corefoundation::api::CFRelease(previous);
            corefoundation::api::CFRelease(replacement);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn completed_window_draw_during_setter_comparison_requires_repaint() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        send::<NSRect, ()>(layer, "setFrame:", rect(0.0, 0.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", layer);
        let a = surface();
        let b = surface();
        let red = [0, 0, 255, 255, 0, 0, 255, 255];
        let blue = [255, 0, 0, 255, 255, 0, 0, 255];
        publish(a, &red);
        publish(b, &red);
        assert!(!replace_contents(layer, a as Id));
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        let color = |store: &Store| -> [u8; 8] {
            store.pixels[(7 * 8 * 4)..(7 * 8 * 4 + 8)]
                .try_into()
                .unwrap()
        };
        assert_eq!(color(&store), red);

        let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
        let resume = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (thread_ready, thread_resume) = (ready.clone(), resume.clone());
        let (layer_addr, b_addr) = (layer as usize, b as usize);
        let setter = std::thread::spawn(move || {
            SETTER_PAUSE.with(|pause| *pause.borrow_mut() = Some((thread_ready, thread_resume)));
            replace_contents(layer_addr as Id, b_addr as Id)
        });
        ready.wait();
        publish(a, &blue);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert_eq!(color(&store), blue);
        resume.wait();
        assert!(
            !setter.join().unwrap(),
            "rendered blue must be repainted with B red"
        );
        assert_eq!(read_node(layer, |node| node.unwrap().contents), b as usize);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert_eq!(color(&store), red);
        unsafe {
            corefoundation::api::CFRelease(a);
            corefoundation::api::CFRelease(b);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn clipped_aspect_render_preserves_undrawn_surface_publication() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<Id, ()>(root, "addSublayer:", child);
        with_node(child, |node| node.gravity = Gravity::ResizeAspect);
        let image = surface();
        let red = [0, 0, 255, 255, 0, 0, 255, 255];
        let blue = [255, 0, 0, 255, 255, 0, 0, 255];
        publish(image, &red);
        assert!(!replace_contents(child, image as Id));
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let top_row = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 1,
        };
        let image_rect = Rect {
            x: 0,
            y: 2,
            width: 8,
            height: 4,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        let pixel = |store: &Store| -> [u8; 4] {
            store.pixels[(3 * 8 + 4) * 4..(3 * 8 + 5) * 4]
                .try_into()
                .unwrap()
        };
        assert_eq!(pixel(&store), [0, 0, 255, 255]);
        publish(image, &blue);
        assert_eq!(
            surface_contents_damage(view, whole, whole),
            vec![image_rect]
        );
        // A publication arriving after the scan but before another partial
        // view redraw must not be consumed if its pixels are still clipped.
        render(view, &mut store, whole, top_row, Pass::Sublayers);
        assert_eq!(pixel(&store), [0, 0, 255, 255]);
        assert_eq!(
            surface_contents_damage(view, whole, whole),
            vec![image_rect]
        );
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert_eq!(pixel(&store), [255, 0, 0, 255]);
        assert!(surface_contents_damage(view, whole, whole).is_empty());
        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn hidden_sublayers_do_not_repeatedly_invalidate_parent_views() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let parent: Id = send(class, "layer", ());
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 2.0, 1.0));
        send::<Id, ()>(parent, "addSublayer:", child);
        let surface = surface();
        publish(surface, &[1; 8]);
        replace_contents(child, surface as Id);
        assert_eq!(layer_image(child), [1; 8]);
        with_node(child, |node| node.hidden = true);
        publish(surface, &[2; 8]);
        for _ in 0..3 {
            assert!(!surface_tree_changed(parent, 0));
        }
        with_node(child, |node| node.hidden = false);
        assert!(surface_tree_changed(parent, 0));
        assert_eq!(layer_image(child), [2; 8]);
        assert!(!surface_tree_changed(parent, 0));
        with_node(child, |node| node.opacity = 0.0);
        publish(surface, &[3; 8]);
        assert!(!surface_tree_changed(parent, 0));
        with_node(child, |node| node.opacity = 1.0);
        assert!(surface_tree_changed(parent, 0));
        assert_eq!(layer_image(child), [3; 8]);
        assert!(!surface_tree_changed(parent, 0));
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn zero_sized_sublayers_do_not_repeatedly_invalidate_a_visible_view() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 0.0, 0.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let image = surface();
        publish(image, &[1; 8]);
        replace_contents(child, image as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Background);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_tree_changed(root, 0));

        publish(image, &[2; 8]);
        for _ in 0..5 {
            // An invisible layer must not re-invalidate the parent every pump.
            assert!(!surface_tree_changed(root, 0));
            render(view, &mut store, whole, whole, Pass::Background);
            render(view, &mut store, whole, whole, Pass::Sublayers);
        }
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 2.0, 1.0));
        assert!(surface_tree_changed(root, 0));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_tree_changed(root, 0));
        assert_eq!(layer_image(child), [2; 8]);

        // A zero width or height is independently sufficient to suppress
        // publication damage until the missing dimension becomes positive.
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 0.0, 1.0));
        publish(image, &[3; 8]);
        assert!(!surface_tree_changed(root, 0));
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 2.0, 0.0));
        assert!(!surface_tree_changed(root, 0));
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 2.0, 1.0));
        assert!(surface_tree_changed(root, 0));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_tree_changed(root, 0));
        assert_eq!(layer_image(child), [3; 8]);

        // The model width is still zero, but animation makes it drawable.
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 0.0, 1.0));
        publish(image, &[4; 8]);
        assert!(!surface_tree_changed(root, 0));
        with_node(child, |node| {
            node.animations.push((
                "animated-width".into(),
                Running {
                    object: 0,
                    spec: Spec {
                        key_path: "bounds.size.width".into(),
                        from: Some(0.0),
                        // Two points wide halfway, clear of a pixel-rounding edge.
                        to: Some(4.0),
                        duration: 10.0,
                        ..Spec::default()
                    },
                    start: darwin::mach::media_time() - 5.0,
                },
            ));
        });
        assert!(surface_tree_changed(root, 0));
        with_node(child, |node| node.animations.clear());

        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn empty_opacity_animation_registry_does_not_lock_static_ca_hierarchy() {
        // Other unit tests may animate CALayers concurrently. Verify the
        // uncontended O(1) contract in a fresh subprocess rather than making
        // a globally shared count an intermittently failing CI assertion.
        if std::env::var_os("ROSEMARY_CA_STATIC_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "coreanimation::tests::empty_opacity_animation_registry_does_not_lock_static_ca_hierarchy", "--nocapture"])
                .env("ROSEMARY_CA_STATIC_CHILD", "1")
                .output().expect("isolated CA registry benchmark");
            assert!(
                output.status.success(),
                "CA registry test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::bootstrap();
        // Simulate a large static layer table. With zero opacity animations,
        // the video-thread check must not even contend for its mutex.
        let inserted: Vec<usize> = (0..20_000).map(|i| usize::MAX - i - 10).collect();
        {
            let mut nodes = NODES.lock().expect("CA nodes");
            let nodes = nodes.get_or_insert_with(HashMap::new);
            for &id in &inserted {
                nodes.insert(id, Node::default());
            }
        }
        assert_eq!(SCENE_ANIMATION_COUNT.load(Ordering::Acquire), 0);
        let nodes = NODES.lock().expect("CA nodes held during event-pump tick");
        let start = std::time::Instant::now();
        for _ in 0..10_000 {
            assert!(scene_animation_roots(darwin::mach::media_time()).is_empty());
        }
        let elapsed = start.elapsed();
        drop(nodes);
        let mut nodes = NODES.lock().expect("CA nodes");
        if let Some(nodes) = nodes.as_mut() {
            for id in inserted {
                nodes.remove(&id);
            }
        }
        eprintln!(
            "static 20k-CA-node/10k-opactity-ticks wall_us={:.1}",
            elapsed.as_secs_f64() * 1e6
        );
    }

    #[test]
    fn fractional_sublayers_follow_pixel_rounding_at_multiple_scales() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 0.1, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let surface = surface();
        publish(surface, &[1; 8]);
        replace_contents(child, surface as Id);
        let one = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let two = Rect {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
        };
        let mut store = Store::for_tests(16, 16);
        render(view, &mut store, one, one, Pass::Sublayers);
        publish(surface, &[2; 8]);
        for _ in 0..5 {
            assert!(
                !surface_contents_changed(view, one, one),
                "fractional width rounds to zero at 1x"
            );
            render(view, &mut store, one, one, Pass::Sublayers);
        }
        for _ in 0..5 {
            assert!(
                !surface_contents_changed(view, two, two),
                "fractional width rounds to zero at 2x"
            );
            render(view, &mut store, two, two, Pass::Sublayers);
        }
        // 0.4pt is still too small at 1x but rounds to one pixel at 2x.
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 0.4, 1.0));
        assert!(!surface_contents_changed(view, one, one));
        assert!(surface_contents_changed(view, two, two));
        render(view, &mut store, two, two, Pass::Sublayers);
        assert!(!surface_contents_changed(view, two, two));
        assert_eq!(layer_image(child), [2; 8]);

        publish(surface, &[3; 8]);
        let clipped = Rect {
            x: 4,
            y: 0,
            width: 4,
            height: 8,
        };
        assert!(!surface_contents_changed(view, one, clipped));
        assert!(!surface_contents_changed(
            view,
            two,
            Rect {
                x: 8,
                y: 0,
                width: 8,
                height: 16
            }
        ));
        assert!(surface_contents_changed(view, two, two));
        render(view, &mut store, two, two, Pass::Sublayers);
        assert!(!surface_contents_changed(view, two, two));

        // A fractional-height layer is independently undrawable at 1x.
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 1.0, 0.1));
        publish(surface, &[4; 8]);
        for _ in 0..5 {
            assert!(!surface_contents_changed(view, one, one));
            render(view, &mut store, one, one, Pass::Sublayers);
        }
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 1.0, 1.0));
        assert!(surface_contents_changed(view, one, one));
        render(view, &mut store, one, one, Pass::Sublayers);
        assert!(!surface_contents_changed(view, one, one));
        assert_eq!(layer_image(child), [4; 8]);
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn fractional_clipped_parents_preserve_descendant_publications() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let parent: Id = send(class, "layer", ());
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(parent, "setFrame:", rect(0.0, 0.0, 0.1, 2.0));
        send::<NSRect, ()>(child, "setFrame:", rect(1.0, 0.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", parent);
        send::<Id, ()>(parent, "addSublayer:", child);
        let surface = surface();
        publish(surface, &[1; 8]);
        replace_contents(child, surface as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        publish(surface, &[2; 8]);
        with_node(parent, |node| node.masks_to_bounds = true);
        for _ in 0..5 {
            assert!(!surface_contents_changed(view, whole, whole));
            render(view, &mut store, whole, whole, Pass::Sublayers);
        }
        // A subpixel parent does not clip descendants when masksToBounds is off.
        with_node(parent, |node| node.masks_to_bounds = false);
        assert!(surface_contents_changed(view, whole, whole));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_contents_changed(view, whole, whole));
        assert_eq!(layer_image(child), [2; 8]);

        publish(surface, &[3; 8]);
        with_node(parent, |node| node.masks_to_bounds = true);
        send::<NSRect, ()>(parent, "setFrame:", rect(0.0, 0.0, 1.0, 2.0));
        // The child sits to the right of the parent's pixel clip.
        assert!(!surface_contents_changed(view, whole, whole));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_contents_changed(view, whole, whole));
        send::<NSRect, ()>(parent, "setFrame:", rect(0.0, 0.0, 4.0, 2.0));
        assert!(surface_contents_changed(view, whole, whole));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_contents_changed(view, whole, whole));
        assert_eq!(layer_image(child), [3; 8]);
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn fractional_position_can_make_a_tiny_layer_drawable() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(0.1, 0.0, 0.1, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let surface = surface();
        publish(surface, &[1; 8]);
        replace_contents(child, surface as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        publish(surface, &[2; 8]);
        assert!(!surface_contents_changed(view, whole, whole));
        // Rounding two endpoints, rather than just the width, makes this 1px.
        send::<NSRect, ()>(child, "setFrame:", rect(0.45, 0.0, 0.1, 1.0));
        assert!(surface_contents_changed(view, whole, whole));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_contents_changed(view, whole, whole));
        assert_eq!(layer_image(child), [2; 8]);
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn clipped_native_capture_reuses_only_matching_full_logical_geometry() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0., 0., 4., 2.));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let layer: Id = send(view, "layer", ());
        let surface = surface();
        send::<Id, ()>(layer, "setContents:", surface as Id);
        set_gravity(layer, Gravity::Right);
        let crop = Rect {
            x: 0,
            y: 0,
            width: 3,
            height: 2,
        };
        let first = crate::backing::native_scene_pixels_cropped(view, 4, 2, crop)
            .expect("right-anchored contents visible in clipped crop");
        let before = crate::backing::native_render_count_for_tests();
        let cached = crate::backing::native_scene_pixels_cropped(view, 4, 2, crop)
            .expect("same source dimensions should reuse capture");
        assert!(std::sync::Arc::ptr_eq(&first.0, &cached.0));
        assert_eq!(crate::backing::native_render_count_for_tests(), before);
        send::<NSRect, ()>(view, "setFrame:", rect(0., 0., 8., 2.));
        // The viewport/crop stays identical but the source's right edge
        // moves four pixels, so gravity must move this surface offscreen.
        let changed = crate::backing::native_scene_pixels_cropped(view, 8, 2, crop);
        assert!(
            changed.is_none(),
            "reused stale pixels from prior 4px-wide view"
        );
        assert!(crate::backing::native_render_count_for_tests() > before);
        send::<NSRect, ()>(view, "setFrame:", rect(0., 0., 4., 2.));
        let restored = crate::backing::native_scene_pixels_cropped(view, 4, 2, crop).unwrap();
        assert_eq!(&*restored.0, &*first.0);
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn metal_group_opacity_is_applied_after_overlapping_child_composition() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let object = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(object, "initWithFrame:", rect(0., 0., 8., 8.));
        let metal_class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ca_class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let metal: Id = send(metal_class, "layer", ());
        let group: Id = send(ca_class, "layer", ());
        let bottom: Id = send(ca_class, "layer", ());
        let top: Id = send(ca_class, "layer", ());
        send::<Id, ()>(view, "setLayer:", metal);
        for child in [group, bottom, top] {
            send::<NSRect, ()>(child, "setFrame:", rect(0., 0., 8., 8.));
        }
        let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1., 0., 0., 1.) };
        let blue = unsafe { crate::cgcontext::CGColorCreateGenericRGB(0., 0., 1., 1.) };
        send::<CFTypeRef, ()>(bottom, "setBackgroundColor:", red);
        send::<CFTypeRef, ()>(top, "setBackgroundColor:", blue);
        send::<f32, ()>(group, "setOpacity:", 0.5);
        send::<Id, ()>(metal, "addSublayer:", group);
        send::<Id, ()>(group, "addSublayer:", bottom);
        send::<Id, ()>(group, "addSublayer:", top);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut image = Store::for_tests(8, 8);
        render_metal_sublayers_selected(view, &mut image, whole, whole, &[], &[]);
        let actual = &image.pixels[(4 * 8 + 4) * 4..(4 * 8 + 5) * 4];
        // Native Apple M2 26.5 offscreen CARenderer: opaque blue above
        // opaque red in a half-opacity group appears as half blue over
        // unmodified static Metal green: BGRA [128,127,0,255].
        // The group's independent premultiplied source is [128,0,0,128].
        assert_eq!(actual, &[128, 0, 0, 128]);
        let mut green = Store::for_tests(8, 8);
        for pixel in green.pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 255, 0, 255]);
        }
        render_metal_sublayers_selected(view, &mut green, whole, whole, &[], &[]);
        let blended = &green.pixels[(4 * 8 + 4) * 4..(4 * 8 + 5) * 4];
        // Native Apple M2 output [128,127,0,255] over opaque green.
        assert_eq!(blended[0], 128);
        assert!((127..=128).contains(&blended[1]));
        assert_eq!(&blended[2..], &[0, 255]);
        send::<u8, ()>(top, "setHidden:", 1);
        let mut just_red = Store::for_tests(8, 8);
        render_metal_sublayers_selected(view, &mut just_red, whole, whole, &[], &[]);
        assert_eq!(
            &just_red.pixels[(4 * 8 + 4) * 4..(4 * 8 + 5) * 4],
            &[0, 0, 128, 128]
        );
        send::<f32, ()>(group, "setOpacity:", 0.0);
        assert!(
            metal_paint_steps(metal, &[], darwin::mach::media_time()).is_empty(),
            "fully invisible ordinary CA subtrees should not request retained sources"
        );
        let mut invisible = Store::for_tests(8, 8);
        for pixel in invisible.pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 255, 0, 255]);
        }
        render_metal_sublayers_selected(view, &mut invisible, whole, whole, &[], &[]);
        assert_eq!(
            &invisible.pixels[(4 * 8 + 4) * 4..(4 * 8 + 5) * 4],
            &[0, 255, 0, 255]
        );
        send::<f32, ()>(group, "setOpacity:", 0.5);
        assert!(
            !metal_paint_steps(metal, &[], darwin::mach::media_time()).is_empty(),
            "a visible opacity transition must rediscover previously hidden descendants"
        );
        objc::arc::pool_pop(pool);
    }

    /// Expected pixels are an Apple silicon `CARenderer`'s over white.
    #[test]
    fn transform_layer_draws_only_its_sublayers() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let object = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(object, "initWithFrame:", rect(0., 0., 8., 8.));
        let class = |name| objc::class::ptr(objc::class::lookup(name).unwrap()) as Id;
        let metal: Id = send(class(c"CAMetalLayer"), "layer", ());
        let group: Id = send(class(c"CATransformLayer"), "layer", ());
        let bottom: Id = send(class(c"CALayer"), "layer", ());
        let top: Id = send(class(c"CALayer"), "layer", ());
        send::<Id, ()>(view, "setLayer:", metal);
        send::<NSRect, ()>(group, "setFrame:", rect(0., 0., 2., 2.));
        for child in [bottom, top] {
            send::<NSRect, ()>(child, "setFrame:", rect(0., 0., 8., 8.));
        }
        let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1., 0., 0., 1.) };
        let blue = unsafe { crate::cgcontext::CGColorCreateGenericRGB(0., 0., 1., 1.) };
        send::<CFTypeRef, ()>(group, "setBackgroundColor:", red);
        send::<u8, ()>(group, "setMasksToBounds:", 1);
        assert_eq!(send::<(), CFTypeRef>(group, "backgroundColor", ()), red);
        assert_eq!(send::<(), u8>(group, "masksToBounds", ()), 1);
        send::<f32, ()>(group, "setOpacity:", 0.5);
        send::<Id, ()>(metal, "addSublayer:", group);
        let middle = || {
            let whole = Rect {
                x: 0,
                y: 0,
                width: 8,
                height: 8,
            };
            let mut image = Store::for_tests(8, 8);
            image.pixels.fill(255);
            render_metal_sublayers_selected(view, &mut image, whole, whole, &[], &[]);
            <[u8; 4]>::try_from(&image.pixels[(4 * 8 + 4) * 4..(4 * 8 + 5) * 4]).unwrap()
        };
        assert_eq!(middle(), [255; 4], "its own background is not drawn");
        send::<CFTypeRef, ()>(bottom, "setBackgroundColor:", red);
        send::<CFTypeRef, ()>(top, "setBackgroundColor:", blue);
        send::<Id, ()>(group, "addSublayer:", bottom);
        send::<Id, ()>(group, "addSublayer:", top);
        for (channel, expected) in middle().into_iter().zip([191u8, 63, 127, 255]) {
            assert!(channel.abs_diff(expected) <= 1, "{channel} for {expected}");
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn rounded_mask_on_ordinary_ca_container_clips_metal_descendants() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let object = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(object, "initWithFrame:", rect(0., 0., 12., 12.));
        let metal_class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ca_class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let metal: Id = send(metal_class, "layer", ());
        let mask: Id = send(ca_class, "layer", ());
        let child: Id = send(ca_class, "layer", ());
        send::<Id, ()>(view, "setLayer:", metal);
        for layer in [mask, child] {
            send::<NSRect, ()>(layer, "setFrame:", rect(0., 0., 12., 12.));
        }
        let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1., 0., 0., 1.) };
        send::<CFTypeRef, ()>(child, "setBackgroundColor:", red);
        send::<u8, ()>(mask, "setMasksToBounds:", 1);
        send::<f64, ()>(mask, "setCornerRadius:", 5.);
        send::<Id, ()>(metal, "addSublayer:", mask);
        send::<Id, ()>(mask, "addSublayer:", child);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 12,
            height: 12,
        };
        let render = || {
            let mut image = Store::for_tests(12, 12);
            for pixel in image.pixels.as_chunks_mut::<4>().0 {
                pixel.copy_from_slice(&[0, 255, 0, 255]);
            }
            render_metal_sublayers_selected(view, &mut image, whole, whole, &[], &[]);
            image
        };
        let pixel = |image: &Store, x: usize, y: usize| -> [u8; 4] {
            image.pixels[(y * 12 + x) * 4..(y * 12 + x + 1) * 4]
                .try_into()
                .unwrap()
        };
        let first = render();
        assert_eq!(
            pixel(&first, 0, 0),
            [0, 255, 0, 255],
            "rounded corner must expose the retained green Metal background"
        );
        assert_eq!(pixel(&first, 6, 6), [0, 0, 255, 255]);
        // Differential reference captured from Apple M2's native
        // CARenderer (macOS 26.5): r=5 on a 12x12 masked layer over green.
        for ((x, y), expected_red) in [
            ((0, 1), 1u8),
            ((0, 2), 97),
            ((1, 1), 136),
            ((3, 0), 176),
            ((4, 0), 255),
        ] {
            let actual = pixel(&first, x, y)[2];
            assert!(
                actual.abs_diff(expected_red) <= 12,
                "native Core Animation edge ({x},{y}) red {expected_red}, got {actual}"
            );
        }
        let aa = pixel(&first, 0, 2);
        assert!(
            aa[1] > 0 && aa[1] < 255 && aa[2] > 0 && aa[2] < 255,
            "edge must be antialiased red over green: {aa:?}"
        );
        // Native Apple M2/macOS 26.5 CARenderer: r=8 on 12x12
        // does not get clamped to six. The top-left edge at x4/y0
        // stays mostly green (BGRA [0,183,72,255]), unlike a
        // half-width-clamped square corner.
        send::<f64, ()>(mask, "setCornerRadius:", 8.);
        let oversized = render();
        let apple_edge = [0u8, 183, 72, 255];
        let actual_edge = pixel(&oversized, 4, 0);
        assert!(
            actual_edge
                .iter()
                .zip(apple_edge)
                .all(|(actual, native)| actual.abs_diff(native) <= 18),
            "oversized native CALayer radius edge {actual_edge:?} vs {apple_edge:?}"
        );
        assert_eq!(pixel(&oversized, 0, 0), [0, 255, 0, 255]);
        send::<f64, ()>(mask, "setCornerRadius:", 0.);
        let square = render();
        assert_eq!(
            pixel(&square, 0, 0),
            [0, 0, 255, 255],
            "radius animation/update must invalidate rounded clipping"
        );
        send::<f64, ()>(mask, "setCornerRadius:", 5.);
        send::<u8, ()>(mask, "setMasksToBounds:", 0);
        let unclipped = render();
        assert_eq!(
            pixel(&unclipped, 0, 0),
            [0, 0, 255, 255],
            "unmasked ordinary descendants must not be rounded"
        );
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn rounded_ca_mask_clips_own_cgimage_and_iosurface_contents() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view: Id = send(
            objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0),
            "initWithFrame:",
            rect(0., 0., 12., 12.),
        );
        let metal_class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ca_class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let metal: Id = send(metal_class, "layer", ());
        let layer: Id = send(ca_class, "layer", ());
        send::<Id, ()>(view, "setLayer:", metal);
        send::<NSRect, ()>(layer, "setFrame:", rect(0., 0., 12., 12.));
        send::<u8, ()>(layer, "setMasksToBounds:", 1);
        send::<f64, ()>(layer, "setCornerRadius:", 8.);
        send::<Id, ()>(metal, "addSublayer:", layer);

        let cg_pixels = [0u8, 0, 255, 255].repeat(12 * 12);
        let provider = unsafe {
            crate::graphics::CGDataProviderCreateWithData(
                std::ptr::null_mut(),
                cg_pixels.as_ptr().cast(),
                cg_pixels.len(),
                None,
            )
        };
        let image = unsafe {
            crate::graphics::CGImageCreate(
                12,
                12,
                8,
                32,
                48,
                std::ptr::null(),
                0x2002,
                provider,
                std::ptr::null(),
                0,
                0,
            )
        };
        assert!(!image.is_null());
        unsafe { crate::graphics::CGDataProviderRelease(provider) };

        let frame = Rect {
            x: 0,
            y: 0,
            width: 12,
            height: 12,
        };
        let render = || {
            let mut pixels = Store::for_tests(12, 12);
            for pixel in pixels.pixels.as_chunks_mut::<4>().0 {
                pixel.copy_from_slice(&[0, 255, 0, 255]);
            }
            render_metal_sublayers_selected(view, &mut pixels, frame, frame, &[], &[]);
            pixels
        };
        let sample = |store: &Store, x: usize, y: usize| -> [u8; 4] {
            store.pixels[(y * 12 + x) * 4..(y * 12 + x + 1) * 4]
                .try_into()
                .unwrap()
        };
        let assert_native = |store: &Store| {
            // Native Apple M2/macOS 26.5 CA own CGImage and IOSurface
            // share these BGRA8 values at radius 8 on a 12x12 layer.
            for (x, y, expected) in [
                (0, 0, [0, 255, 0, 255]),
                (1, 2, [0, 222, 33, 255]),
                (4, 0, [0, 183, 72, 255]),
                (5, 0, [0, 109, 146, 255]),
                (6, 6, [0, 0, 255, 255]),
            ] {
                let pixel = sample(store, x, y);
                assert!(
                    pixel.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 18),
                    "native rounded contents ({x},{y}): {pixel:?}, expected {expected:?}"
                );
            }
        };
        send::<Id, ()>(layer, "setContents:", image as Id);
        assert_native(&render());
        // A radius-only update must not require a new image publication.
        send::<f64, ()>(layer, "setCornerRadius:", 0.);
        assert_eq!(sample(&render(), 0, 0), [0, 0, 255, 255]);
        send::<f64, ()>(layer, "setCornerRadius:", 8.);

        let surface = surface();
        publish(surface, &[0, 0, 255, 255, 0, 0, 255, 255]);
        send::<Id, ()>(layer, "setContents:", surface as Id);
        assert_native(&render());
        send::<u8, ()>(layer, "setMasksToBounds:", 0);
        assert_eq!(sample(&render(), 0, 0), [0, 0, 255, 255]);
        send::<Id, ()>(layer, "setContents:", std::ptr::null_mut());
        unsafe {
            corefoundation::api::CFRelease(image);
            corefoundation::api::CFRelease(surface);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn narrow_tall_round_background_never_overpaints_middle_row_corners() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view: Id = send(
            objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0),
            "initWithFrame:",
            rect(0., 0., 10., 50.),
        );
        let metal_class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ca_class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let metal: Id = send(metal_class, "layer", ());
        let layer: Id = send(ca_class, "layer", ());
        send::<Id, ()>(view, "setLayer:", metal);
        send::<NSRect, ()>(layer, "setFrame:", rect(0., 0., 10., 50.));
        send::<f64, ()>(layer, "setCornerRadius:", 8.);
        let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1., 0., 0., 1.) };
        send::<CFTypeRef, ()>(layer, "setBackgroundColor:", red);
        send::<Id, ()>(metal, "addSublayer:", layer);
        let frame = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 50,
        };
        let mut pixels = Store::for_tests(10, 50);
        for pixel in pixels.pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 255, 0, 255]);
        }
        render_metal_sublayers_selected(view, &mut pixels, frame, frame, &[], &[]);
        let sample = |x: usize, y: usize| &pixels.pixels[(y * 10 + x) * 4..(y * 10 + x + 1) * 4];
        let left = sample(0, 25);
        // Measured on Apple M2/macOS 26.5: the 10x50 radius8 middle row
        // is fully opaque even at x=0. Rounded clipping applies near the
        // top/bottom corners, not throughout the long center band.
        assert_eq!(
            left,
            &[0, 0, 255, 255],
            "native CA fully covers the center strip, including its edges"
        );
        assert_eq!(sample(5, 25), &[0, 0, 255, 255]);
        assert_eq!(sample(0, 0), &[0, 255, 0, 255]);
        objc::arc::pool_pop(pool);
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "SDL's Cocoa video needs the main thread, which libtest gives no test"
    )]
    fn iosurface_poll_tracks_only_owner_view_through_reparent_and_many_idle_pumps() {
        if !sdl3::isolated::run_here() {
            return;
        }
        crate::bootstrap();
        if !sdl3::may_pump() {
            return;
        }
        let pool = objc::arc::pool_push();
        let view = |width, height| {
            let object = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
            send::<NSRect, Id>(object, "initWithFrame:", rect(0., 0., width, height))
        };
        let window = |title: &'static str| {
            let w = objc::object::create_instance(objc::class::lookup(c"NSWindow").unwrap(), 0);
            assert!(
                unsafe {
                    crate::window::init_with_content_rect_for_tests(w, rect(0., 0., 64., 48.))
                },
                "{title}"
            );
            w
        };
        let a = window("surface owner A");
        let b = window("unrelated idle B");
        let a_sdl = unsafe { crate::window::sdl_window(a) };
        let b_sdl = unsafe { crate::window::sdl_window(b) };
        let ca_cls = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let metal_cls = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let content_a = view(64., 48.);
        let content_b = view(64., 48.);
        let owner_a = view(64., 48.);
        let owner_b = view(64., 48.);
        let metal_a: Id = send(metal_cls, "layer", ());
        let metal_b: Id = send(metal_cls, "layer", ());
        send::<Id, ()>(a, "setContentView:", content_a);
        send::<Id, ()>(b, "setContentView:", content_b);
        send::<Id, ()>(owner_a, "setLayer:", metal_a);
        send::<Id, ()>(owner_b, "setLayer:", metal_b);
        send::<Id, ()>(content_a, "addSubview:", owner_a);
        send::<Id, ()>(content_b, "addSubview:", owner_b);
        for _ in 0..128 {
            let idle = view(3., 3.);
            send::<Id, ()>(content_b, "addSubview:", idle);
        }
        let child: Id = send(ca_cls, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(6., 7., 2., 1.));
        send::<Id, ()>(metal_a, "addSublayer:", child);
        let surface = surface();
        publish(surface, &[2, 4, 6, 255, 2, 4, 6, 255]);
        replace_contents(child, surface as Id);
        crate::view::flush_metal_scenes();
        assert_eq!(crate::view::surface_poll_owner_count_for_test(a_sdl), 1);
        assert_eq!(crate::view::surface_poll_owner_count_for_test(b_sdl), 0);
        let started = std::time::Instant::now();
        let visits = crate::view::surface_poll_visits_for_test();
        for _ in 0..128 {
            crate::view::flush_metal_scenes();
        }
        let delta = crate::view::surface_poll_visits_for_test() - visits;
        assert_eq!(
            delta, 128,
            "idle event pumps must poll only the one registered owner, not 128 unrelated NSViews"
        );
        eprintln!(
            "idle 128-pump, two-window IOSurface polling: {:?}, {delta} owners polled",
            started.elapsed()
        );

        send::<Id, ()>(metal_b, "addSublayer:", child);
        crate::view::flush_metal_scenes();
        assert_eq!(crate::view::surface_poll_owner_count_for_test(a_sdl), 0);
        assert_eq!(crate::view::surface_poll_owner_count_for_test(b_sdl), 1);
        let previous = crate::view::metal_scene(b_sdl).unwrap();
        let revision = previous
            .iter()
            .find(|item| item.native_pixels.is_some())
            .unwrap()
            .native_revision;
        publish(surface, &[12, 24, 36, 255, 12, 24, 36, 255]);
        crate::view::flush_metal_scenes();
        let updated = crate::view::metal_scene(b_sdl).unwrap();
        let source = updated
            .iter()
            .find(|item| item.native_pixels.is_some())
            .unwrap();
        assert_ne!(source.native_revision, revision);
        assert_eq!(
            &source.native_pixels.as_ref().unwrap()[..4],
            &[12, 24, 36, 255]
        );

        unsafe { remove_from_superlayer(child, objc::sel::get("removeFromSuperlayer")) };
        crate::view::flush_metal_scenes();
        assert_eq!(crate::view::surface_poll_owner_count_for_test(a_sdl), 0);
        assert_eq!(crate::view::surface_poll_owner_count_for_test(b_sdl), 0);
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::release(a);
        objc::arc::release(b);
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn deep_large_rounded_masks_bound_aggregate_cpu_scratch_and_match_untiled_pixels() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view_class = objc::class::lookup(c"NSView").unwrap();
        let metal_class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ca_class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let green = [0, 255, 0, 255];
        for (depth, width, height, metal_backed) in [
            (24usize, 3840usize, 2160usize, true),
            (64, 2048, 2048, true),
            (64, 1024, 1024, false),
        ] {
            let view: Id = send(
                objc::object::create_instance(view_class, 0),
                "initWithFrame:",
                rect(0., 0., width as f64, height as f64),
            );
            let root: Id = send(
                if metal_backed { metal_class } else { ca_class },
                "layer",
                (),
            );
            send::<Id, ()>(view, "setLayer:", root);
            let mut parent = root;
            for n in 0..depth {
                let layer: Id = send(ca_class, "layer", ());
                send::<NSRect, ()>(
                    layer,
                    "setFrame:",
                    rect(0., 0., width as f64, height as f64),
                );
                send::<u8, ()>(layer, "setMasksToBounds:", 1);
                send::<f64, ()>(layer, "setCornerRadius:", 32.);
                if n % 8 == 0 {
                    send::<f32, ()>(layer, "setOpacity:", 0.75);
                }
                send::<Id, ()>(parent, "addSublayer:", layer);
                parent = layer;
            }
            let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1., 0., 0., 1.) };
            let blue = unsafe { crate::cgcontext::CGColorCreateGenericRGB(0., 0., 1., 0.5) };
            for color in [red, blue] {
                let child: Id = send(ca_class, "layer", ());
                send::<NSRect, ()>(
                    child,
                    "setFrame:",
                    rect(0., 0., width as f64, height as f64),
                );
                send::<CFTypeRef, ()>(child, "setBackgroundColor:", color);
                send::<Id, ()>(parent, "addSublayer:", child);
            }
            let entire = Rect {
                x: 0,
                y: 0,
                width: width as i64,
                height: height as i64,
            };
            let make_store = || {
                let mut store = Store::for_tests(width as u32, height as u32);
                for pixel in store.pixels.as_chunks_mut::<4>().0 {
                    pixel.copy_from_slice(&green);
                }
                store
            };
            let mut tiled = make_store();
            LIVE_CA_CAPTURE_SCRATCH.with(|live| assert_eq!(live.get(), 0));
            PEAK_CA_CAPTURE_SCRATCH.with(|peak| peak.set(0));
            let began = std::time::Instant::now();
            if metal_backed {
                render_metal_sublayers_selected(view, &mut tiled, entire, entire, &[], &[]);
            } else {
                render(view, &mut tiled, entire, entire, Pass::Sublayers);
            }
            let duration = began.elapsed();
            let peak = PEAK_CA_CAPTURE_SCRATCH.with(|peak| peak.get());
            let live = LIVE_CA_CAPTURE_SCRATCH.with(|live| live.get());
            assert_eq!(live, 0, "scratch must retire after capture");
            assert!(
                peak <= CA_CAPTURE_SCRATCH_BUDGET,
                "depth={depth}: accumulated {peak} CPU scratch bytes exceeded {}",
                CA_CAPTURE_SCRATCH_BUDGET
            );
            let mut reference = make_store();
            for region in [
                Rect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                },
                Rect {
                    x: width as i64 / 2 - 32,
                    y: height as i64 / 2 - 32,
                    width: 64,
                    height: 64,
                },
                Rect {
                    x: width as i64 - 64,
                    y: height as i64 - 64,
                    width: 64,
                    height: 64,
                },
            ] {
                // An exact, untiled 64x64 subtree render of the SAME
                // geometry is an independent pixel oracle for each tile.
                if metal_backed {
                    render_metal_sublayers_selected(view, &mut reference, entire, region, &[], &[]);
                } else {
                    render(view, &mut reference, entire, region, Pass::Sublayers);
                }
                for y in region.y as usize..(region.y + region.height) as usize {
                    let start = (y * width + region.x as usize) * 4;
                    let end = start + region.width as usize * 4;
                    assert_eq!(
                        &tiled.pixels[start..end],
                        &reference.pixels[start..end],
                        "depth={depth}, mismatched premultiplied nested mask at y={y}"
                    );
                }
            }
            eprintln!(
                "nested CPU rounded mask: {width}x{height}, depth={depth}, metal={metal_backed}, peak_scratch={peak} bytes, capture={duration:?}"
            );
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn nested_ordinary_ca_rounded_masks_preserve_native_corner_composition() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let object = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(object, "initWithFrame:", rect(0., 0., 20., 20.));
        let metal_class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ca_class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let metal: Id = send(metal_class, "layer", ());
        let outer: Id = send(ca_class, "layer", ());
        let inner: Id = send(ca_class, "layer", ());
        let child: Id = send(ca_class, "layer", ());
        send::<Id, ()>(view, "setLayer:", metal);
        send::<NSRect, ()>(outer, "setFrame:", rect(0., 0., 20., 20.));
        send::<NSRect, ()>(inner, "setFrame:", rect(2., 2., 16., 16.));
        send::<NSRect, ()>(child, "setFrame:", rect(0., 0., 16., 16.));
        send::<u8, ()>(outer, "setMasksToBounds:", 1);
        send::<u8, ()>(inner, "setMasksToBounds:", 1);
        send::<f64, ()>(outer, "setCornerRadius:", 7.);
        send::<f64, ()>(inner, "setCornerRadius:", 4.);
        let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1., 0., 0., 1.) };
        send::<CFTypeRef, ()>(child, "setBackgroundColor:", red);
        send::<Id, ()>(metal, "addSublayer:", outer);
        send::<Id, ()>(outer, "addSublayer:", inner);
        send::<Id, ()>(inner, "addSublayer:", child);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 20,
            height: 20,
        };
        let mut store = Store::for_tests(20, 20);
        for pixel in store.pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[0, 255, 0, 255]);
        }
        render_metal_sublayers_selected(view, &mut store, whole, whole, &[], &[]);
        let at = |x: usize, y: usize| -> [u8; 4] {
            store.pixels[(y * 20 + x) * 4..(y * 20 + x + 1) * 4]
                .try_into()
                .unwrap()
        };
        assert_eq!(at(0, 0), [0, 255, 0, 255]);
        assert_eq!(at(5, 3), [0, 0, 255, 255]);
        assert_eq!(at(17, 17), [0, 255, 0, 255]);
        // Native macOS 26.5 M2 CARenderer, pixel +4,+2 from the
        // 20x20 masked ancestor: premultiplied BGRA [0,85,170,255].
        let sample = at(4, 2);
        assert!(
            sample[1].abs_diff(85) <= 16 && sample[2].abs_diff(170) <= 16,
            "nested native rounded mask should be green/red edge: {sample:?}"
        );
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn metal_ca_iosurface_in_place_publication_invalidates_cached_pixels() {
        if !sdl3::isolated::run_here() {
            return;
        }
        crate::bootstrap();
        if !sdl3::may_pump() {
            return;
        }
        let pool = objc::arc::pool_push();
        let window = objc::object::create_instance(objc::class::lookup(c"NSWindow").unwrap(), 0);
        if !unsafe {
            crate::window::init_with_content_rect_for_tests(window, rect(0., 0., 64., 48.))
        } {
            return;
        }
        let sdl = unsafe { crate::window::sdl_window(window) };
        let view = |width, height| {
            let object = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
            send::<NSRect, Id>(object, "initWithFrame:", rect(0., 0., width, height))
        };
        let content = view(64., 48.);
        let metal_view = view(64., 48.);
        let class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ordinary = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let metal: Id = send(class, "layer", ());
        let child: Id = send(ordinary, "layer", ());
        send::<Id, ()>(window, "setContentView:", content);
        send::<Id, ()>(metal_view, "setLayer:", metal);
        send::<Id, ()>(content, "addSubview:", metal_view);
        send::<NSRect, ()>(child, "setFrame:", rect(6., 7., 2., 1.));
        send::<Id, ()>(metal, "addSublayer:", child);
        let surface = surface();
        publish(surface, &[4, 8, 12, 255, 4, 8, 12, 255]);
        replace_contents(child, surface as Id);
        crate::view::flush_metal_scenes();
        let initial = crate::view::metal_scene(sdl).unwrap();
        let native = initial
            .iter()
            .find(|item| item.native_pixels.is_some())
            .unwrap();
        let pixels = std::sync::Arc::clone(native.native_pixels.as_ref().unwrap());
        let revision = native.native_revision;
        assert_eq!(&pixels[..4], &[4, 8, 12, 255]);
        // The exact same IOSurface object and CALayer contents pointer are kept.
        publish(surface, &[14, 28, 42, 255, 14, 28, 42, 255]);
        crate::view::flush_metal_scenes();
        let updated = crate::view::metal_scene(sdl).unwrap();
        let next = updated
            .iter()
            .find(|item| item.native_pixels.is_some())
            .unwrap();
        assert_ne!(next.native_revision, revision);
        assert_eq!(
            &next.native_pixels.as_ref().unwrap()[..4],
            &[14, 28, 42, 255]
        );
        assert_eq!(&pixels[..4], &[4, 8, 12, 255]);
        crate::view::flush_metal_scenes();
        let stable = crate::view::metal_scene(sdl).unwrap();
        assert_eq!(
            stable
                .iter()
                .find(|i| i.native_pixels.is_some())
                .unwrap()
                .native_revision,
            next.native_revision
        );
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::release(window);
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn metal_extent_includes_gravity_overhang_from_offscreen_layer() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0., 0., 8., 8.));
        let metal = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ordinary = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let root: Id = send(metal, "layer", ());
        let child: Id = send(ordinary, "layer", ());
        send::<Id, ()>(view, "setLayer:", root);
        send::<NSRect, ()>(child, "setFrame:", rect(8., 1., 1., 1.));
        send::<Id, ()>(root, "addSublayer:", child);
        let surface = surface();
        publish(surface, &[255; 8]);
        replace_contents(child, surface as Id);
        set_gravity(child, Gravity::Right);
        let frame = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let extent = metal_sublayers_extent(view, frame).unwrap();
        assert_eq!(
            extent,
            Rect {
                x: 7,
                y: 6,
                width: 2,
                height: 1
            }
        );
        let cropped = crate::backing::metal_sublayers_pixels_cropped(
            view,
            8,
            8,
            Rect {
                x: 7,
                y: 6,
                width: 1,
                height: 1,
            },
        )
        .expect("overhanging foreground missing");
        assert_ne!(&cropped.0[..4], &[0u8; 4]);
        set_gravity(child, Gravity::Resize);
        assert_eq!(
            metal_sublayers_extent(view, frame).unwrap(),
            Rect {
                x: 8,
                y: 6,
                width: 1,
                height: 1
            }
        );
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn empty_ca_container_does_not_expand_metal_raster_extent() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0., 0., 1600., 1200.));
        let metal = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let ordinary = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let root: Id = send(metal, "layer", ());
        let container: Id = send(ordinary, "layer", ());
        let child: Id = send(ordinary, "layer", ());
        send::<Id, ()>(view, "setLayer:", root);
        send::<NSRect, ()>(container, "setFrame:", rect(0., 0., 1600., 1200.));
        send::<NSRect, ()>(child, "setFrame:", rect(10., 20., 4., 3.));
        let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1., 0., 0., 1.) };
        send::<CFTypeRef, ()>(child, "setBackgroundColor:", red);
        send::<Id, ()>(root, "addSublayer:", container);
        send::<Id, ()>(container, "addSublayer:", child);
        let frame = Rect {
            x: 0,
            y: 0,
            width: 1600,
            height: 1200,
        };
        let full = metal_sublayers_extent(view, frame).unwrap();
        assert_eq!(
            full,
            Rect {
                x: 10,
                y: 1177,
                width: 4,
                height: 3
            }
        );
        send::<NSRect, ()>(container, "setFrame:", rect(0., 0., 15., 30.));
        let tight = metal_sublayers_extent(view, frame).unwrap();
        assert_eq!((tight.width, tight.height), (4, 3));
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn overflowing_contents_gravity_can_show_past_the_pixel_bounds() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        // Bounds round to [8, 9), outside the viewport. Right gravity
        // puts the two-pixel IOSurface at [7, 9), so one pixel is visible.
        send::<NSRect, ()>(child, "setFrame:", rect(7.6, 0.0, 1.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let image = surface();
        publish(image, &[0, 0, 255, 255, 0, 0, 255, 255]);
        replace_contents(child, image as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        publish(image, &[0, 255, 0, 255, 0, 255, 0, 255]);
        assert!(!surface_contents_changed(view, whole, whole));
        with_node(child, |node| node.gravity = Gravity::Right);
        assert!(surface_contents_changed(view, whole, whole));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_contents_changed(view, whole, whole));
        assert_eq!(layer_image(child), [0, 255, 0, 255, 0, 255, 0, 255]);
        // The overhanging left texel is now visible at the viewport's edge.
        assert_eq!(
            &store.pixels[(7 * 8 + 7) * 4..(7 * 8 + 8) * 4],
            &[0, 255, 0, 255]
        );
        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn offscreen_right_gravity_does_not_invalidate_visible_view() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(20.0, 0.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        with_node(child, |node| node.gravity = Gravity::Right);
        let surface = surface();
        publish(surface, &[1; 8]);
        replace_contents(child, surface as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        publish(surface, &[2; 8]);
        for _ in 0..5 {
            assert!(
                !surface_contents_changed(view, whole, whole),
                "offscreen publication damaged view"
            );
            render(view, &mut store, whole, whole, Pass::Sublayers);
        }
        // Moving an existing publication on-screen must not require another setContents.
        send::<NSRect, ()>(child, "setFrame:", rect(7.0, 0.0, 2.0, 1.0));
        assert!(surface_contents_changed(view, whole, whole));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_contents_changed(view, whole, whole));
        assert_eq!(layer_image(child), [2; 8]);
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn offscreen_gravities_skip_unpaintable_publications() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(20.0, 20.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let image = surface();
        publish(image, &[1; 8]);
        replace_contents(child, image as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        publish(image, &[2; 8]);
        for gravity in [
            Gravity::Resize,
            Gravity::ResizeAspect,
            Gravity::ResizeAspectFill,
            Gravity::Center,
            Gravity::Top,
            Gravity::Bottom,
            Gravity::Left,
            Gravity::Right,
            Gravity::TopLeft,
            Gravity::TopRight,
            Gravity::BottomLeft,
            Gravity::BottomRight,
        ] {
            with_node(child, |node| node.gravity = gravity);
            assert!(!surface_contents_changed(view, whole, whole), "{gravity:?}");
            render(view, &mut store, whole, whole, Pass::Sublayers);
            assert!(!surface_contents_changed(view, whole, whole), "{gravity:?}");
        }
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 2.0, 1.0));
        assert!(surface_contents_changed(view, whole, whole));
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(!surface_contents_changed(view, whole, whole));
        assert_eq!(layer_image(child), [2; 8]);
        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn repeated_set_contents_detects_lockless_base_address_changes() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let image = surface();
        publish(image, &[1; 8]);
        assert!(!replace_contents(layer, image as Id));
        assert_eq!(layer_image(layer), [1; 8]);
        unsafe {
            std::ptr::copy_nonoverlapping(
                [3; 8].as_ptr(),
                iosurface::IOSurfaceGetBaseAddress(image) as *mut u8,
                8,
            );
        }
        assert!(
            !replace_contents(layer, image as Id),
            "a different image must trigger damage"
        );
        assert_eq!(layer_image(layer), [3; 8]);
        assert!(
            replace_contents(layer, image as Id),
            "truly identical image can be deduplicated"
        );
        // The same guarantee applies when replacing with a different surface object.
        let next = surface();
        publish(next, &[3; 8]);
        assert!(replace_contents(layer, next as Id));
        unsafe {
            corefoundation::api::CFRelease(image);
            corefoundation::api::CFRelease(next);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn public_set_contents_redraws_lockless_base_address_updates() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let image = surface();
        publish(image, &[1; 8]);
        send::<Id, ()>(child, "setContents:", image as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert_eq!(layer_image(child), [1; 8]);
        unsafe {
            std::ptr::copy_nonoverlapping(
                [3; 8].as_ptr(),
                iosurface::IOSurfaceGetBaseAddress(image) as *mut u8,
                8,
            );
        }
        send::<Id, ()>(child, "setContents:", image as Id);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert_eq!(layer_image(child), [3; 8]);
        // The scan, not the render, takes the assignment's rectangle, once.
        assert!(surface_contents_changed(view, whole, whole));
        assert!(!surface_contents_changed(view, whole, whole));
        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn zero_sized_unmasked_parents_still_track_drawable_descendants() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let root: Id = send(class, "layer", ());
        let zero: Id = send(class, "layer", ());
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(zero, "setFrame:", rect(0.0, 0.0, 0.0, 0.0));
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", zero);
        send::<Id, ()>(zero, "addSublayer:", child);
        let image = surface();
        publish(image, &[1; 8]);
        replace_contents(child, image as Id);
        assert_eq!(layer_image(child), [1; 8]);
        publish(image, &[2; 8]);
        assert!(surface_tree_changed(root, 0));
        with_node(zero, |node| node.masks_to_bounds = true);
        assert!(!surface_tree_changed(root, 0));
        with_node(zero, |node| node.masks_to_bounds = false);
        assert!(surface_tree_changed(root, 0));
        assert_eq!(layer_image(child), [2; 8]);
        assert!(!surface_tree_changed(root, 0));
        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn small_surface_publication_damages_only_its_pixel_rectangle() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(3.0, 1.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let image = surface();
        publish(image, &[1; 8]);
        replace_contents(child, image as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        publish(image, &[2; 8]);
        assert_eq!(
            surface_contents_damage(view, whole, whole),
            vec![Rect {
                x: 3,
                y: 6,
                width: 2,
                height: 1
            }]
        );
        let smaller_clip = Rect {
            x: 4,
            y: 6,
            width: 2,
            height: 1,
        };
        assert_eq!(
            surface_contents_damage(view, whole, smaller_clip),
            vec![Rect {
                x: 4,
                y: 6,
                width: 1,
                height: 1
            }]
        );
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(surface_contents_damage(view, whole, whole).is_empty());
        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    fn pixel_rect(x: i64, y: i64, width: i64, height: i64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn replaced_surface_contents_damage_only_the_pixels_that_differ() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(8.0, 8.0);
        let child = new_layer(rect(3.0, 1.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let (first, second) = (surface(), surface());
        publish(first, &[1; 8]);
        publish(second, &[1, 1, 1, 1, 2, 2, 2, 2]);
        replace_contents(child, first as Id);
        replace_contents(child, second as Id);
        let whole = pixel_rect(0, 0, 8, 8);
        let second_pixel = pixel_rect(4, 6, 1, 1);
        assert_eq!(
            surface_contents_damage(view, whole, whole),
            vec![second_pixel]
        );
        assert!(surface_contents_damage(view, whole, whole).is_empty());
        unsafe {
            corefoundation::api::CFRelease(first);
            corefoundation::api::CFRelease(second);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn contents_the_gpu_shows_from_memory_are_not_copied() {
        let pool = objc::arc::pool_push();
        let (_view, root) = layered_view(8.0, 8.0);
        let (first, second) = (surface(), surface());
        publish(first, &[1; 8]);
        publish(second, &[2; 8]);
        let copied = || read_node(root, |node| node.unwrap().surface_snapshot.is_some());
        replace_contents(root, first as Id);
        set_shown_from_memory(root, true);
        replace_contents(root, second as Id);
        let shares_memory = crate::backing::surface_dmabuf(second, false).is_some();
        assert_eq!(copied(), !shares_memory);
        // Drawn on the CPU, its next contents are copied again.
        with_contents(root, |_| ());
        replace_contents(root, first as Id);
        assert!(copied());
        unsafe {
            corefoundation::api::CFRelease(first);
            corefoundation::api::CFRelease(second);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_change_the_clip_hides_is_damaged_once_the_clip_shows_it() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(8.0, 8.0);
        let child = new_layer(rect(3.0, 1.0, 2.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let (first, second) = (surface(), surface());
        publish(first, &[1; 8]);
        publish(second, &[2; 8]);
        replace_contents(child, first as Id);
        replace_contents(child, second as Id);
        let pixel = |x| pixel_rect(x, 6, 1, 1);
        let whole = pixel_rect(0, 0, 8, 8);
        assert_eq!(
            surface_contents_damage(view, whole, pixel(3)),
            vec![pixel(3)]
        );
        assert_eq!(surface_contents_damage(view, whole, whole), vec![pixel(4)]);
        assert!(surface_contents_damage(view, whole, whole).is_empty());
        unsafe {
            corefoundation::api::CFRelease(first);
            corefoundation::api::CFRelease(second);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_scaled_sublayers_replaced_contents_damage_every_pixel_they_change() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(8.0, 8.0);
        let child = new_layer(rect(2.0, 2.0, 2.0, 1.0));
        set_gravity(child, Gravity::TopLeft);
        // SAFETY: pure geometry.
        let doubled = unsafe { transform3d::CATransform3DMakeScale(2.0, 2.0, 1.0) };
        with_node(child, |node| node.transform = doubled);
        send::<Id, ()>(root, "addSublayer:", child);
        let (first, second) = (surface(), surface());
        publish(first, &[1; 8]);
        publish(second, &[1, 1, 1, 1, 2, 2, 2, 2]);
        replace_contents(child, first as Id);
        let before = render_sublayers(view, 8, 8);
        replace_contents(child, second as Id);
        let whole = pixel_rect(0, 0, 8, 8);
        let damage = surface_contents_damage(view, whole, whole);
        let after = render_sublayers(view, 8, 8);
        let changed: Vec<Rect> = (0..64)
            .filter(|at| before.pixels[at * 4..at * 4 + 4] != after.pixels[at * 4..at * 4 + 4])
            .map(|at| pixel_rect(at as i64 % 8, at as i64 / 8, 1, 1))
            .collect();
        assert!(!changed.is_empty());
        for pixel in changed {
            assert!(
                damage.iter().any(|rect| rect.intersection(&pixel) == pixel),
                "{pixel:?} changed outside {damage:?}"
            );
        }
        unsafe {
            corefoundation::api::CFRelease(first);
            corefoundation::api::CFRelease(second);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn an_oversized_surface_publication_invalidates_after_a_render() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let child: Id = send(class, "layer", ());
        send::<NSRect, ()>(child, "setFrame:", rect(0.0, 0.0, 8.0, 8.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let number = |value: i64| {
            corefoundation::collections::new_number(corefoundation::collections::Number::Integer(
                value,
            ))
        };
        let key = |value: &str| corefoundation::base::interned_name(value) as usize as CFTypeRef;
        let options = corefoundation::collections::new_dictionary(
            &[
                (key("IOSurfaceWidth"), number(4096)),
                (key("IOSurfaceHeight"), number(2160)),
                (key("IOSurfaceBytesPerElement"), number(4)),
                (
                    key("IOSurfacePixelFormat"),
                    number(i64::from(iosurface::PIXEL_FORMAT_BGRA)),
                ),
            ],
            corefoundation::callbacks::Policy::from_key_callbacks(),
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        );
        let image = unsafe { iosurface::IOSurfaceCreate(options) };
        assert!(!image.is_null());
        assert!(matches!(
            unsafe { iosurface::snapshot(image, None) },
            Err(iosurface::SnapshotError::Unsupported)
        ));
        replace_contents(child, image as Id);
        let whole = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut store = Store::for_tests(8, 8);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(surface_contents_damage(view, whole, whole).is_empty());
        unsafe {
            assert_eq!(iosurface::IOSurfaceLock(image, 0, std::ptr::null_mut()), 0);
            let bytes = iosurface::IOSurfaceGetBaseAddress(image) as *mut u8;
            bytes.write(255);
            assert_eq!(
                iosurface::IOSurfaceUnlock(image, 0, std::ptr::null_mut()),
                0
            );
        }
        assert_eq!(surface_contents_damage(view, whole, whole), vec![whole]);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        assert!(surface_contents_damage(view, whole, whole).is_empty());
        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn superseded_snapshot_assignment_never_overwrites_newer_layer_contents() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let first = surface();
        let later = surface();
        publish(first, &[1; 8]);
        publish(later, &[2; 8]);
        let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
        let resume = std::sync::Arc::new(std::sync::Barrier::new(2));
        let address = layer as usize;
        let old_image = first as usize;
        let thread_ready = ready.clone();
        let thread_resume = resume.clone();
        let old = std::thread::spawn(move || {
            SETTER_PAUSE.with(|pause| *pause.borrow_mut() = Some((thread_ready, thread_resume)));
            replace_contents(address as Id, old_image as Id)
        });
        ready.wait();
        // Tests running in parallel take NODES briefly; the paused setter
        // would hold it for good.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while NODES.try_lock().is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "setter held global NODES while snapshotting"
            );
            std::thread::yield_now();
        }
        assert!(!replace_contents(layer, later as Id));
        resume.wait();
        assert!(!old.join().unwrap());
        assert_eq!(layer_image(layer), [2; 8]);
        assert_eq!(
            read_node(layer, |node| node.unwrap().contents),
            later as usize
        );
        unsafe {
            corefoundation::api::CFRelease(first);
            corefoundation::api::CFRelease(later);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn gravity_places_contents_in_the_bounds() {
        let bounds = Rect {
            x: 10,
            y: 20,
            width: 100,
            height: 50,
        };
        assert_eq!(
            place(Gravity::Resize, bounds, 5.0, 5.0),
            (10.0, 20.0, 100.0, 50.0)
        );
        assert_eq!(
            place(Gravity::TopLeft, bounds, 5.0, 5.0),
            (10.0, 20.0, 5.0, 5.0)
        );
        assert_eq!(
            place(Gravity::BottomRight, bounds, 5.0, 5.0),
            (105.0, 65.0, 5.0, 5.0)
        );
        // Fitting a square into a wide rectangle: as tall as it, centred.
        assert_eq!(
            place(Gravity::ResizeAspect, bounds, 10.0, 10.0),
            (35.0, 20.0, 50.0, 50.0)
        );
        assert_eq!(
            place(Gravity::ResizeAspectFill, bounds, 10.0, 10.0),
            (10.0, -5.0, 100.0, 100.0)
        );
    }

    #[test]
    fn a_locked_surface_with_no_complete_image_draws_its_live_pixels() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let image = surface();
        // SAFETY: this test owns the 2x1 surface.
        unsafe {
            assert_eq!(iosurface::IOSurfaceLock(image, 0, std::ptr::null_mut()), 0);
            std::ptr::write_bytes(iosurface::IOSurfaceGetBaseAddress(image) as *mut u8, 6, 8);
        }
        assert!(!replace_contents(layer, image as Id));
        // Live bytes, as before snapshots existed, rather than a blank layer.
        assert_eq!(layer_image(layer), [6; 8]);
        unsafe {
            assert_eq!(
                iosurface::IOSurfaceUnlock(image, 0, std::ptr::null_mut()),
                0
            )
        };
        assert!(surface_tree_changed(layer, 0));
        assert_eq!(layer_image(layer), [6; 8]);
        assert!(!surface_tree_changed(layer, 0));
        unsafe { corefoundation::api::CFRelease(image) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_busy_replacement_of_another_size_does_not_show_the_old_image() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let old = surface_sized(2, 1);
        let next = surface_sized(1, 2);
        publish(old, &[4; 8]);
        replace_contents(layer, old as Id);
        assert_eq!(layer_image(layer), [4; 8]);
        // SAFETY: this test owns the 1x2 surface.
        unsafe {
            assert_eq!(iosurface::IOSurfaceLock(next, 0, std::ptr::null_mut()), 0);
            std::ptr::write_bytes(iosurface::IOSurfaceGetBaseAddress(next) as *mut u8, 8, 4);
        }
        assert!(!replace_contents(layer, next as Id));
        let (width, height) = with_contents(layer, |source| (source.width, source.height)).unwrap();
        assert_eq!((width, height), (1, 2));
        unsafe {
            assert_eq!(iosurface::IOSurfaceUnlock(next, 0, std::ptr::null_mut()), 0);
            corefoundation::api::CFRelease(old);
            corefoundation::api::CFRelease(next);
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn compositor_releases_wait_until_the_outermost_deferral_ends() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let object = objc::object::create_instance(objc::class::lookup(c"NSObject").unwrap(), 0);
        objc::arc::retain(object);
        let before = objc::arc::retain_count(object);
        {
            let _outer = defer_releases();
            give_back(object as usize, false);
            drop(defer_releases());
            assert_eq!(objc::arc::retain_count(object), before);
        }
        assert_eq!(objc::arc::retain_count(object), before - 1);
        objc::arc::release(object);
        objc::arc::pool_pop(pool);
    }

    /// AppKit keeps a view's backing layer on the view's frame, so a program
    /// that sizes what it draws by `-[CALayer frame]` sees every resize.
    #[test]
    fn a_backing_layer_frame_follows_its_view() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0., 0., 100., 100.));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let layer: Id = send(view, "layer", ());
        // SAFETY: `-frame` of a layer this test made.
        let frame_of = |layer| unsafe { frame(layer, objc::sel::get("frame")) };
        assert_eq!(frame_of(layer), rect(0., 0., 100., 100.));
        let size = NSSize {
            width: 1200.,
            height: 750.,
        };
        send::<NSSize, ()>(view, "setFrameSize:", size);
        assert_eq!(frame_of(layer), rect(0., 0., 1200., 750.));
        send::<NSRect, ()>(view, "setFrame:", rect(10., 20., 30., 40.));
        assert_eq!(frame_of(layer), rect(10., 20., 30., 40.));
        objc::arc::release(view);
        objc::arc::pool_pop(pool);
    }

    /// A drawable larger than its layer, as a program that rounds its drawable
    /// size up allocates, shows at its own size from where the gravity puts
    /// it; under the default gravity it is scaled to the bounds.
    #[test]
    fn oversized_contents_land_where_the_gravity_puts_them() {
        crate::bootstrap();
        let pool = objc::arc::pool_push();
        let class = objc::class::ptr(objc::class::lookup(c"CAMetalLayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        let bounds = Rect {
            x: 0,
            y: 28,
            width: 1200,
            height: 750,
        };
        let drawable = (1280, 768);
        assert_eq!(
            contents_rect(layer, bounds, (1., 1.), drawable),
            Some(bounds)
        );
        set_gravity(layer, Gravity::TopLeft);
        let natural = Rect {
            width: 1280,
            height: 768,
            ..bounds
        };
        assert_eq!(
            contents_rect(layer, bounds, (1., 1.), drawable),
            Some(natural)
        );
        send::<f64, ()>(layer, "setContentsScale:", 2.);
        let halved = Rect {
            width: 640,
            height: 384,
            ..bounds
        };
        assert_eq!(
            contents_rect(layer, bounds, (1., 1.), drawable),
            Some(halved)
        );
        objc::arc::pool_pop(pool);
    }

    /// A layer-backed view of `width` by `height` points and its root layer.
    fn layered_view(width: f64, height: f64) -> (Id, Id) {
        crate::bootstrap();
        let view = objc::object::create_instance(objc::class::lookup(c"NSView").unwrap(), 0);
        let view: Id = send(view, "initWithFrame:", rect(0.0, 0.0, width, height));
        send::<u8, ()>(view, "setWantsLayer:", 1);
        let root: Id = send(view, "layer", ());
        (view, root)
    }

    fn new_layer(frame: NSRect) -> Id {
        let class = objc::class::ptr(objc::class::lookup(c"CALayer").unwrap()) as Id;
        let layer: Id = send(class, "layer", ());
        send::<NSRect, ()>(layer, "setFrame:", frame);
        layer
    }

    fn red_layer(frame: NSRect) -> Id {
        let layer = new_layer(frame);
        // SAFETY: a fresh colour, retained by the layer.
        let red = unsafe { crate::cgcontext::CGColorCreateGenericRGB(1.0, 0.0, 0.0, 1.0) };
        send::<CFTypeRef, ()>(layer, "setBackgroundColor:", red);
        layer
    }

    fn render_sublayers(view: Id, width: i64, height: i64) -> Store {
        let whole = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let mut store = Store::for_tests(width as u32, height as u32);
        render(view, &mut store, whole, whole, Pass::Sublayers);
        store
    }

    fn red_rows(store: &Store) -> Vec<usize> {
        (0..store.height as usize)
            .filter(|y| store.pixels[y * store.width as usize * 4 + 2] == 255)
            .collect()
    }

    #[test]
    fn a_transform_scales_and_moves_a_layer_about_its_anchor() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(10.0, 4.0);
        let child = red_layer(rect(0.0, 0.0, 2.0, 4.0));
        send::<Id, ()>(root, "addSublayer:", child);
        // SAFETY: pure geometry.
        let wider = unsafe { transform3d::CATransform3DMakeScale(2.0, 1.0, 1.0) };
        send::<CATransform3D, ()>(child, "setTransform:", wider);
        send::<NSPoint, ()>(child, "setPosition:", NSPoint { x: 3.0, y: 2.0 });

        assert_eq!(red_columns(&render_sublayers(view, 10, 4)), [1, 2, 3, 4]);
        let frame: NSRect = send_rect_stret(child, "frame");
        assert_eq!((frame.origin.x, frame.size.width), (1.0, 4.0));
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_rotated_layer_is_not_drawn() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(10.0, 4.0);
        let child = red_layer(rect(0.0, 0.0, 2.0, 4.0));
        send::<Id, ()>(root, "addSublayer:", child);
        let quarter_turn = crate::cgcontext::CGAffineTransform {
            a: 0.0,
            b: 1.0,
            c: -1.0,
            d: 0.0,
            tx: 0.0,
            ty: 0.0,
        };
        send::<crate::cgcontext::CGAffineTransform, ()>(child, "setAffineTransform:", quarter_turn);

        assert!(red_columns(&render_sublayers(view, 10, 4)).is_empty());
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_flipped_geometry_places_sublayers_from_the_top() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(1.0, 4.0);
        let container = new_layer(rect(0.0, 0.0, 1.0, 4.0));
        send::<Id, ()>(root, "addSublayer:", container);
        send::<Id, ()>(
            container,
            "addSublayer:",
            red_layer(rect(0.0, 0.0, 1.0, 1.0)),
        );

        // An unflipped view counts y from the bottom.
        assert_eq!(red_rows(&render_sublayers(view, 1, 4)), [3]);
        send::<u8, ()>(container, "setGeometryFlipped:", 1);
        assert_eq!(send::<(), u8>(container, "isGeometryFlipped", ()), 1);
        assert_eq!(red_rows(&render_sublayers(view, 1, 4)), [0]);
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_sublayer_transform_moves_the_sublayers_only() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(10.0, 1.0);
        let container = red_layer(rect(0.0, 0.0, 1.0, 1.0));
        send::<Id, ()>(root, "addSublayer:", container);
        send::<Id, ()>(
            container,
            "addSublayer:",
            red_layer(rect(0.0, 0.0, 1.0, 1.0)),
        );
        // SAFETY: pure geometry.
        let shift = unsafe { transform3d::CATransform3DMakeTranslation(5.0, 0.0, 0.0) };
        send::<CATransform3D, ()>(container, "setSublayerTransform:", shift);

        assert_eq!(red_columns(&render_sublayers(view, 10, 1)), [0, 5]);
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn a_mirroring_transform_mirrors_the_contents() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(2.0, 1.0);
        let child = new_layer(rect(0.0, 0.0, 2.0, 1.0));
        let surface = surface();
        send::<Id, ()>(child, "setContents:", surface as Id);
        send::<Id, ()>(root, "addSublayer:", child);

        let store = render_sublayers(view, 2, 1);
        assert_eq!(&store.pixels[..], &[0, 0, 255, 255, 0, 255, 0, 255]);
        // SAFETY: pure geometry.
        let mirror = unsafe { transform3d::CATransform3DMakeScale(-1.0, 1.0, 1.0) };
        send::<CATransform3D, ()>(child, "setTransform:", mirror);
        let store = render_sublayers(view, 2, 1);
        assert_eq!(&store.pixels[..], &[0, 255, 0, 255, 0, 0, 255, 255]);

        send::<Id, ()>(child, "setContents:", std::ptr::null_mut());
        // SAFETY: this test's surface.
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn opaque_contents_ignore_their_alpha() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(2.0, 1.0);
        let child = new_layer(rect(0.0, 0.0, 2.0, 1.0));
        let surface = surface();
        publish(surface, &[0, 0, 0, 0, 0, 0, 128, 128]);
        send::<Id, ()>(child, "setContents:", surface as Id);
        send::<Id, ()>(root, "addSublayer:", child);
        send::<u8, ()>(child, "setContentsOpaque:", 1);

        let store = render_sublayers(view, 2, 1);
        assert_eq!(&store.pixels[..], &[0, 0, 0, 255, 0, 0, 128, 255]);

        send::<Id, ()>(child, "setContents:", std::ptr::null_mut());
        // SAFETY: this test's surface.
        unsafe { corefoundation::api::CFRelease(surface) };
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn masked_corners_round_only_the_corners_named() {
        let pool = objc::arc::pool_push();
        let (view, root) = layered_view(8.0, 8.0);
        let child = red_layer(rect(0.0, 0.0, 8.0, 8.0));
        send::<f64, ()>(child, "setCornerRadius:", 4.0);
        send::<u64, ()>(child, "setMaskedCorners:", MIN_X_MIN_Y_CORNER);
        send::<Id, ()>(root, "addSublayer:", child);

        let store = render_sublayers(view, 8, 8);
        let alpha = |x: usize, y: usize| store.pixels[(y * 8 + x) * 4 + 3];
        // An unflipped layer's minimum y is at the bottom of the view.
        assert!(alpha(0, 7) < 255);
        for (x, y) in [(0, 0), (7, 0), (7, 7)] {
            assert_eq!(alpha(x, y), 255, "corner {x}, {y}");
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn setting_sublayers_replaces_the_old_ones() {
        let pool = objc::arc::pool_push();
        let parent = new_layer(rect(0.0, 0.0, 1.0, 1.0));
        let (first, second, third) = (
            new_layer(rect(0.0, 0.0, 1.0, 1.0)),
            new_layer(rect(0.0, 0.0, 1.0, 1.0)),
            new_layer(rect(0.0, 0.0, 1.0, 1.0)),
        );
        send::<Id, ()>(parent, "addSublayer:", first);
        send::<Id, ()>(parent, "addSublayer:", second);
        let array = corefoundation::collections::new_array(
            &[third as CFTypeRef, second as CFTypeRef],
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        );
        send::<Id, ()>(parent, "setSublayers:", array as Id);

        let order = read_node(parent, |node| node.unwrap().sublayers.clone());
        assert_eq!(order, [third as usize, second as usize]);
        assert!(send::<(), Id>(first, "superlayer", ()).is_null());
        assert_eq!(send::<(), Id>(second, "superlayer", ()), parent);

        send::<Id, ()>(parent, "setSublayers:", std::ptr::null_mut());
        assert!(send::<(), Id>(parent, "sublayers", ()).is_null());
        assert!(send::<(), Id>(third, "superlayer", ()).is_null());
        objc::arc::release(array as Id);
        objc::arc::pool_pop(pool);
    }
}
