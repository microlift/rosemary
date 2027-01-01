//! `NSColorPanel`: the shared panel a program shows to let the user choose a
//! colour, and the picker view that is its content.
//!
//! The picker is a hue and saturation wheel, a brightness bar, an opacity bar
//! when the panel shows alpha, and a swatch with the colour's hex value, drawn
//! by this module and dragged with the mouse. Its colour is kept as hue,
//! saturation and brightness so that dragging brightness to zero and back does
//! not lose the hue.
//!
//! FIXME (ACCURACY): one picker stands for every mode a Mac's panel has
//! (wheel, sliders, palettes, spectrum, pencils); `-mode` is remembered and
//! answered, but changes nothing drawn. There is no eyedropper, no colour
//! list, and an accessory view is kept but not shown.

use std::cell::RefCell;

use foundation::geometry::{NSPoint, NSRect, NSSize};
use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};

/// `NSColorPanelColorDidChangeNotification`.
const COLOR_DID_CHANGE: &str = "NSColorPanelColorDidChangeNotification";

/// `NSWindowStyleMask`: a titled window that can be closed.
const STYLE_TITLED: usize = 1 << 0;
const STYLE_CLOSABLE: usize = 1 << 1;
/// `NSBackingStoreBuffered`.
const BACKING_BUFFERED: usize = 2;

/// `NSColorPanelModeWheel`, the mode a fresh panel opens in.
const MODE_WHEEL: isize = 6;

/// The picker's size when the panel makes it; a program that takes the view
/// into its own may give it another, and the layout follows.
const PICKER_SIZE: NSSize = NSSize {
    width: 240.0,
    height: 330.0,
};
const MARGIN: f32 = 12.0;
const GAP: f32 = 10.0;
const BAR_HEIGHT: f32 = 16.0;
const FOOTER_HEIGHT: f32 = 24.0;
const SWATCH_WIDTH: f32 = 48.0;
const HEX_TEXT_SIZE: f32 = 13.0;
const CHECKER: f32 = 4.0;

/// Hue, saturation and brightness, each from 0 to 1, and opacity.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Hsb {
    hue: f64,
    saturation: f64,
    brightness: f64,
    alpha: f64,
}

impl Hsb {
    fn from_rgb(red: f64, green: f64, blue: f64, alpha: f64) -> Self {
        let (red, green, blue) = (
            red.clamp(0.0, 1.0),
            green.clamp(0.0, 1.0),
            blue.clamp(0.0, 1.0),
        );
        let max = red.max(green).max(blue);
        let min = red.min(green).min(blue);
        let delta = max - min;
        let hue = match delta {
            0.0 => 0.0,
            _ if max == red => ((green - blue) / delta).rem_euclid(6.0) / 6.0,
            _ if max == green => ((blue - red) / delta + 2.0) / 6.0,
            _ => ((red - green) / delta + 4.0) / 6.0,
        };
        let saturation = if max == 0.0 { 0.0 } else { delta / max };
        Hsb {
            hue,
            saturation,
            brightness: max,
            alpha: alpha.clamp(0.0, 1.0),
        }
    }

    fn rgb(self) -> (f64, f64, f64) {
        hsb_to_rgb(self.hue, self.saturation, self.brightness)
    }
}

fn hsb_to_rgb(hue: f64, saturation: f64, brightness: f64) -> (f64, f64, f64) {
    let sector = (hue.rem_euclid(1.0)) * 6.0;
    let chroma = brightness * saturation;
    let x = chroma * (1.0 - (sector.rem_euclid(2.0) - 1.0).abs());
    let (r, g, b) = match sector as u32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let lift = brightness - chroma;
    (r + lift, g + lift, b + lift)
}

/// The part of the picker a drag began in, which it keeps changing until the
/// button comes up wherever the pointer goes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Part {
    Wheel,
    Brightness,
    Alpha,
}

struct Panel {
    /// Retained for the process, as the shared panel is.
    panel: Id,
    picker: Id,
    color: Hsb,
    shows_alpha: bool,
    continuous: bool,
    mode: isize,
    target: Id,
    action: usize,
    /// Retained.
    accessory: Id,
    dragging: Option<Part>,
}

thread_local! {
    /// AppKit's panel is the main thread's, as every window is.
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}

fn with_panel<R>(f: impl FnOnce(&mut Panel) -> R) -> Option<R> {
    PANEL.with_borrow_mut(|panel| panel.as_mut().map(f))
}

/// Where each part of the picker lies, in points from the view's top left.
#[derive(Debug, PartialEq)]
struct Layout {
    center: (f32, f32),
    radius: f32,
    brightness: chrome::Rect,
    alpha: Option<chrome::Rect>,
    swatch: chrome::Rect,
    hex_origin: (f32, f32),
}

fn layout(width: f32, height: f32, shows_alpha: bool) -> Layout {
    let bars = if shows_alpha { 2.0 } else { 1.0 };
    let below = bars * (BAR_HEIGHT + GAP) + FOOTER_HEIGHT + GAP;
    let diameter = (width - 2.0 * MARGIN)
        .min(height - 2.0 * MARGIN - below)
        .max(0.0);
    let center = (width / 2.0, MARGIN + diameter / 2.0);
    let bar =
        |top: f32| chrome::Rect::new(MARGIN, top, (width - 2.0 * MARGIN).max(0.0), BAR_HEIGHT);
    let brightness = bar(MARGIN + diameter + GAP);
    let alpha = shows_alpha.then(|| bar(brightness.y + BAR_HEIGHT + GAP));
    let footer = alpha.unwrap_or(brightness).y + BAR_HEIGHT + GAP;
    Layout {
        center,
        radius: diameter / 2.0,
        brightness,
        alpha,
        swatch: chrome::Rect::new(MARGIN, footer, SWATCH_WIDTH, FOOTER_HEIGHT),
        hex_origin: (
            MARGIN + SWATCH_WIDTH + GAP,
            footer + FOOTER_HEIGHT / 2.0 + HEX_TEXT_SIZE / 3.0,
        ),
    }
}

fn contains(rect: chrome::Rect, (x, y): (f32, f32)) -> bool {
    x >= rect.x && x <= rect.x + rect.width && y >= rect.y && y <= rect.y + rect.height
}

/// The part under a press at `at`, from the view's top left. The wheel's own
/// circle only, so a press in its corners is nothing.
fn part_at(layout: &Layout, at: (f32, f32)) -> Option<Part> {
    let (dx, dy) = (at.0 - layout.center.0, at.1 - layout.center.1);
    if (dx * dx + dy * dy).sqrt() <= layout.radius {
        return Some(Part::Wheel);
    }
    if contains(layout.brightness, at) {
        return Some(Part::Brightness);
    }
    layout
        .alpha
        .filter(|rect| contains(*rect, at))
        .map(|_| Part::Alpha)
}

/// `color` with `part` moved to the pointer at `at`; a drag past the part's
/// edge holds the nearest value.
fn drag(color: Hsb, layout: &Layout, part: Part, at: (f32, f32)) -> Hsb {
    let along = |rect: chrome::Rect| match rect.width {
        0.0 => 0.0,
        width => f64::from(((at.0 - rect.x) / width).clamp(0.0, 1.0)),
    };
    match part {
        Part::Wheel => {
            let (dx, dy) = (at.0 - layout.center.0, layout.center.1 - at.1);
            let radius = layout.radius.max(f32::EPSILON);
            Hsb {
                hue: f64::from(dy.atan2(dx) / std::f32::consts::TAU).rem_euclid(1.0),
                saturation: f64::from(((dx * dx + dy * dy).sqrt() / radius).min(1.0)),
                ..color
            }
        }
        Part::Brightness => Hsb {
            brightness: along(layout.brightness),
            ..color
        },
        Part::Alpha => Hsb {
            alpha: layout.alpha.map_or(color.alpha, along),
            ..color
        },
    }
}

fn hex(color: Hsb) -> String {
    let (r, g, b) = color.rgb();
    let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02X}{:02X}{:02X}", byte(r), byte(g), byte(b))
}

/// A canvas over premultiplied BGRA pixels, which the wheel and bars are
/// written into directly.
struct Pixels<'a> {
    data: &'a mut [u8],
    width: usize,
    height: usize,
    density: f32,
}

impl Pixels<'_> {
    /// Every device pixel inside `rect`, as its centre in points.
    fn each(&mut self, rect: chrome::Rect, mut paint: impl FnMut(f32, f32) -> Option<[f32; 4]>) {
        let d = self.density;
        let x0 = ((rect.x * d).floor().max(0.0)) as usize;
        let y0 = ((rect.y * d).floor().max(0.0)) as usize;
        let x1 = (((rect.x + rect.width) * d).ceil() as usize).min(self.width);
        let y1 = (((rect.y + rect.height) * d).ceil() as usize).min(self.height);
        for y in y0..y1 {
            for x in x0..x1 {
                let Some([r, g, b, a]) = paint((x as f32 + 0.5) / d, (y as f32 + 0.5) / d) else {
                    continue;
                };
                let at = (y * self.width + x) * 4;
                let texel = &mut self.data[at..at + 4];
                let keep = 1.0 - a;
                for (channel, value) in [b, g, r].into_iter().enumerate() {
                    let over = value * a * 255.0 + f32::from(texel[channel]) * keep;
                    texel[channel] = over.round().clamp(0.0, 255.0) as u8;
                }
                texel[3] = (a * 255.0 + f32::from(texel[3]) * keep)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn checker(x: f32, y: f32) -> f32 {
    match ((x / CHECKER) as i32 + (y / CHECKER) as i32) % 2 {
        0 => 1.0,
        _ => 0.8,
    }
}

fn rgba(rgb: (f64, f64, f64), alpha: f32) -> [f32; 4] {
    [rgb.0 as f32, rgb.1 as f32, rgb.2 as f32, alpha]
}

/// Draw the picker for `color` into `pixels`.
fn paint(pixels: &mut Pixels, layout: &Layout, color: Hsb) {
    let (cx, cy, radius) = (layout.center.0, layout.center.1, layout.radius);
    let wheel = chrome::Rect::new(cx - radius, cy - radius, 2.0 * radius, 2.0 * radius);
    pixels.each(wheel, |x, y| {
        let (dx, dy) = (x - cx, cy - y);
        let distance = (dx * dx + dy * dy).sqrt();
        // A pixel wide of antialiasing at the rim.
        let coverage = ((radius - distance) * pixels_density_hint() + 0.5).clamp(0.0, 1.0);
        (coverage > 0.0).then(|| {
            let hue = f64::from(dy.atan2(dx) / std::f32::consts::TAU).rem_euclid(1.0);
            let saturation = f64::from((distance / radius.max(f32::EPSILON)).min(1.0));
            rgba(hsb_to_rgb(hue, saturation, color.brightness), coverage)
        })
    });
    let full = hsb_to_rgb(color.hue, color.saturation, 1.0);
    let bar = layout.brightness;
    pixels.each(bar, |x, _| {
        let t = f64::from(((x - bar.x) / bar.width.max(f32::EPSILON)).clamp(0.0, 1.0));
        Some(rgba((full.0 * t, full.1 * t, full.2 * t), 1.0))
    });
    if let Some(bar) = layout.alpha {
        let rgb = color.rgb();
        pixels.each(bar, |x, y| {
            let t = ((x - bar.x) / bar.width.max(f32::EPSILON)).clamp(0.0, 1.0);
            let back = checker(x, y);
            let over = |c: f64| f64::from(back) * f64::from(1.0 - t) + c * f64::from(t);
            Some(rgba((over(rgb.0), over(rgb.1), over(rgb.2)), 1.0))
        });
    }
    let rgb = color.rgb();
    let alpha = color.alpha as f32;
    pixels.each(layout.swatch, |x, y| {
        let back = checker(x, y);
        let over = |c: f64| f64::from(back) * f64::from(1.0 - alpha) + c * f64::from(alpha);
        Some(rgba((over(rgb.0), over(rgb.1), over(rgb.2)), 1.0))
    });
}

thread_local! {
    static DENSITY: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

/// Device pixels per point while a picker draws, for the wheel's rim.
fn pixels_density_hint() -> f32 {
    DENSITY.get()
}

/// The markers, swatch border and hex text, drawn over the pixels.
fn decorate(canvas: &mut chrome::Canvas, layout: &Layout, color: Hsb) {
    let dark = crate::appearance::is_dark();
    let line = match dark {
        true => chrome::Color::rgba(255, 255, 255, 0.35),
        false => chrome::Color::rgba(0, 0, 0, 0.25),
    };
    let white = chrome::Color::rgb(255, 255, 255);
    let black = chrome::Color::rgba(0, 0, 0, 0.6);
    let angle = color.hue as f32 * std::f32::consts::TAU;
    let distance = color.saturation as f32 * layout.radius;
    let mark = chrome::Point::new(
        layout.center.0 + angle.cos() * distance,
        layout.center.1 - angle.sin() * distance,
    );
    let ring = |canvas: &mut chrome::Canvas, at: chrome::Point, r: f32| {
        let square = chrome::Rect::new(at.x - r, at.y - r, 2.0 * r, 2.0 * r);
        canvas.stroke_rounded_rect(square, r, 2.0, black);
        let inner = chrome::Rect::new(at.x - r + 1.0, at.y - r + 1.0, 2.0 * r - 2.0, 2.0 * r - 2.0);
        canvas.stroke_rounded_rect(inner, r - 1.0, 1.5, white);
    };
    ring(canvas, mark, 5.0);
    let knob = |canvas: &mut chrome::Canvas, bar: chrome::Rect, t: f64| {
        let x = bar.x + bar.width * t as f32;
        let handle = chrome::Rect::new(x - 3.0, bar.y - 2.0, 6.0, bar.height + 4.0);
        canvas.stroke_rounded_rect(handle, 2.0, 2.0, black);
        canvas.stroke_rounded_rect(handle, 2.0, 1.0, white);
    };
    canvas.stroke_rounded_rect(layout.brightness, 3.0, 1.0, line);
    knob(canvas, layout.brightness, color.brightness);
    if let Some(bar) = layout.alpha {
        canvas.stroke_rounded_rect(bar, 3.0, 1.0, line);
        knob(canvas, bar, color.alpha);
    }
    canvas.stroke_rounded_rect(layout.swatch, 3.0, 1.0, line);
    if let Some(font) = chrome::Font::system(400) {
        let text = match dark {
            true => chrome::Color::rgba(255, 255, 255, 0.85),
            false => chrome::Color::rgba(0, 0, 0, 0.85),
        };
        let mut label = hex(color);
        if layout.alpha.is_some() {
            label.push_str(&format!("  {:.0}%", color.alpha * 100.0));
        }
        let origin = chrome::Point::new(layout.hex_origin.0, layout.hex_origin.1);
        canvas.draw_text(&label, &font, HEX_TEXT_SIZE, origin, text);
    }
}

/// `-[_NSColorPanelPicker drawRect:]`.
unsafe extern "C" fn picker_draw_rect(receiver: Id, _sel: Sel, _dirty: NSRect) {
    let Some((color, shows_alpha)) = with_panel(|p| (p.color, p.shows_alpha)) else {
        return;
    };
    let bounds = crate::view::bounds_of(receiver);
    let density = crate::backing::focus_density();
    let width = (bounds.size.width * density).ceil() as usize;
    let height = (bounds.size.height * density).ceil() as usize;
    if width == 0 || height == 0 {
        return;
    }
    let (w, h) = (bounds.size.width as f32, bounds.size.height as f32);
    let layout = layout(w, h, shows_alpha);
    let mut data = vec![0u8; width * height * 4];
    DENSITY.set(density as f32);
    paint(
        &mut Pixels {
            data: &mut data,
            width,
            height,
            density: density as f32,
        },
        &layout,
        color,
    );
    let mut canvas = chrome::Canvas::new(&mut data, width, height, width * 4, density as f32);
    decorate(&mut canvas, &layout, color);
    crate::backing::draw_image(
        &data,
        width,
        height,
        bounds.size,
        bounds,
        NSRect {
            origin: NSPoint::default(),
            size: bounds.size,
        },
        // Source-over.
        2,
        1.0,
        true,
    );
}

/// The pointer of `event` in `view`, from the view's top left.
fn location(view: Id, event: Id) -> (f32, f32) {
    // SAFETY: `-locationInWindow` answers an `NSPoint`, and
    // `-convertPoint:fromView:` is the view's own.
    let point = unsafe {
        let location: unsafe extern "C" fn(Id, Sel) -> NSPoint =
            std::mem::transmute(objc::msg::entry_returning::<NSPoint>());
        let convert: unsafe extern "C" fn(Id, Sel, NSPoint, Id) -> NSPoint =
            std::mem::transmute(objc::msg::entry_returning::<NSPoint>());
        convert(
            view,
            objc::sel::get("convertPoint:fromView:"),
            location(event, objc::sel::get("locationInWindow")),
            std::ptr::null_mut(),
        )
    };
    let bounds = crate::view::bounds_of(view);
    (point.x as f32, (bounds.size.height - point.y) as f32)
}

/// Move the dragged part to `event`'s pointer, and tell whoever listens.
fn track(view: Id, event: Id, part: Option<Part>) {
    let bounds = crate::view::bounds_of(view);
    let at = location(view, event);
    let changed = with_panel(|p| {
        let layout = layout(
            bounds.size.width as f32,
            bounds.size.height as f32,
            p.shows_alpha,
        );
        let part = part.or(p.dragging)?;
        p.dragging = Some(part);
        let moved = drag(p.color, &layout, part, at);
        (moved != p.color).then(|| {
            p.color = moved;
            p.continuous
        })
    })
    .flatten();
    if let Some(continuous) = changed {
        crate::backing::needs_display(view);
        if continuous {
            color_changed();
        }
    }
}

unsafe extern "C" fn picker_mouse_down(receiver: Id, _sel: Sel, event: Id) {
    let bounds = crate::view::bounds_of(receiver);
    let at = location(receiver, event);
    let part = with_panel(|p| {
        let layout = layout(
            bounds.size.width as f32,
            bounds.size.height as f32,
            p.shows_alpha,
        );
        part_at(&layout, at)
    })
    .flatten();
    if part.is_some() {
        track(receiver, event, part);
    }
}

unsafe extern "C" fn picker_mouse_dragged(receiver: Id, _sel: Sel, event: Id) {
    track(receiver, event, None);
}

/// The end of a drag; a panel that is not continuous tells its listeners now.
unsafe extern "C" fn picker_mouse_up(receiver: Id, _sel: Sel, event: Id) {
    track(receiver, event, None);
    let ended = with_panel(|p| p.dragging.take().map(|_| !p.continuous)).flatten();
    if ended == Some(true) {
        color_changed();
    }
}

unsafe extern "C" fn yes_for_event(_receiver: Id, _sel: Sel, _event: Id) -> u8 {
    1
}

/// Post `NSColorPanelColorDidChangeNotification` and send the action to the
/// target, as the panel does whenever its colour changes.
fn color_changed() {
    let Some((panel, target, action)) = with_panel(|p| (p.panel, p.target, p.action)) else {
        return;
    };
    foundation::notification::post(COLOR_DID_CHANGE, panel, std::ptr::null_mut());
    let app = crate::application::shared();
    if action == 0 || app.is_null() {
        return;
    }
    // SAFETY: `-sendAction:to:from:` is `BOOL (id, SEL, SEL, id, id)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Sel, Id, Id) -> u8 =
            std::mem::transmute(objc::msg::entry());
        f(
            app,
            objc::sel::get("sendAction:to:from:"),
            action as Sel,
            target,
            panel,
        );
    }
}

fn class(name: &std::ffi::CStr) -> &'static objc::class::Class {
    objc::class::lookup(name).expect("declared before the colour panel")
}

/// The shared panel, made on first use.
fn shared() -> Id {
    if let Some(panel) = with_panel(|p| p.panel) {
        return panel;
    }
    let frame = NSRect {
        origin: NSPoint::default(),
        size: PICKER_SIZE,
    };
    let panel = objc::object::create_instance(class(c"NSColorPanel"), 0);
    // SAFETY: `-initWithContentRect:styleMask:backing:defer:` is
    // `id (id, SEL, NSRect, NSUInteger, NSUInteger, BOOL)`, and
    // `-initWithFrame:` is `id (id, SEL, NSRect)`.
    let (panel, picker) = unsafe {
        let init_window: unsafe extern "C" fn(Id, Sel, NSRect, usize, usize, u8) -> Id =
            std::mem::transmute(objc::msg::entry());
        let panel = init_window(
            panel,
            objc::sel::get("initWithContentRect:styleMask:backing:defer:"),
            frame,
            STYLE_TITLED | STYLE_CLOSABLE,
            BACKING_BUFFERED,
            0,
        );
        let init_view: unsafe extern "C" fn(Id, Sel, NSRect) -> Id =
            std::mem::transmute(objc::msg::entry());
        let picker = init_view(
            objc::object::create_instance(class(c"_NSColorPanelPicker"), 0),
            objc::sel::get("initWithFrame:"),
            frame,
        );
        (panel, picker)
    };
    if panel.is_null() || picker.is_null() {
        return std::ptr::null_mut();
    }
    PANEL.with_borrow_mut(|slot| {
        *slot = Some(Panel {
            panel,
            picker,
            color: Hsb {
                hue: 0.0,
                saturation: 0.0,
                brightness: 1.0,
                alpha: 1.0,
            },
            shows_alpha: false,
            continuous: true,
            mode: MODE_WHEEL,
            target: std::ptr::null_mut(),
            action: 0,
            accessory: std::ptr::null_mut(),
            dragging: None,
        })
    });
    // SAFETY: `void (id, SEL, id)` and `void (id, SEL, BOOL)`, the window's own.
    unsafe {
        let set_object: unsafe extern "C" fn(Id, Sel, Id) = std::mem::transmute(objc::msg::entry());
        set_object(panel, objc::sel::get("setContentView:"), picker);
        set_object(
            panel,
            objc::sel::get("setTitle:"),
            foundation::string::from_str("Colors"),
        );
        let set_flag: unsafe extern "C" fn(Id, Sel, u8) = std::mem::transmute(objc::msg::entry());
        set_flag(panel, objc::sel::get("setReleasedWhenClosed:"), 0);
        set_flag(panel, objc::sel::get("setHidesOnDeactivate:"), 1);
        set_flag(panel, objc::sel::get("setWorksWhenModal:"), 1);
    }
    panel
}

unsafe extern "C" fn shared_color_panel(_receiver: Id, _sel: Sel) -> Id {
    shared()
}

unsafe extern "C" fn shared_color_panel_exists(_receiver: Id, _sel: Sel) -> u8 {
    u8::from(with_panel(|_| ()).is_some())
}

/// `+setPickerMask:` and `+setPickerMode:`: which pickers a panel made later
/// offers, and which it opens in; there is one picker here.
unsafe extern "C" fn set_picker_option(_receiver: Id, _sel: Sel, _value: usize) {}

unsafe extern "C" fn color(_receiver: Id, _sel: Sel) -> Id {
    let color = with_panel(|p| p.color).unwrap_or(Hsb {
        hue: 0.0,
        saturation: 0.0,
        brightness: 1.0,
        alpha: 1.0,
    });
    let (r, g, b) = color.rgb();
    objc::arc::autorelease(objc::arc::retain(crate::color::rgba(r, g, b, color.alpha)))
}

/// `-setColor:`, which tells the panel's listeners as a change by the user does.
unsafe extern "C" fn set_color(_receiver: Id, _sel: Sel, color: Id) {
    if color.is_null() {
        return;
    }
    // SAFETY: the caller passes an `NSColor`; anything else reads as black.
    let (r, g, b, a) = unsafe { crate::color::components(color) };
    let picked = Hsb::from_rgb(r, g, b, a);
    let picker = with_panel(|p| {
        // An unsaturated or black colour has no hue of its own: keep the one shown.
        p.color = Hsb {
            hue: match picked.saturation == 0.0 || picked.brightness == 0.0 {
                true => p.color.hue,
                false => picked.hue,
            },
            ..picked
        };
        p.picker
    });
    if let Some(picker) = picker {
        crate::backing::needs_display(picker);
        color_changed();
    }
}

unsafe extern "C" fn alpha(_receiver: Id, _sel: Sel) -> f64 {
    with_panel(|p| if p.shows_alpha { p.color.alpha } else { 1.0 }).unwrap_or(1.0)
}

unsafe extern "C" fn shows_alpha(_receiver: Id, _sel: Sel) -> u8 {
    u8::from(with_panel(|p| p.shows_alpha).unwrap_or(false))
}

unsafe extern "C" fn set_shows_alpha(_receiver: Id, _sel: Sel, shows: u8) {
    if let Some(picker) = with_panel(|p| {
        p.shows_alpha = shows != 0;
        p.picker
    }) {
        crate::backing::needs_display(picker);
    }
}

unsafe extern "C" fn is_continuous(_receiver: Id, _sel: Sel) -> u8 {
    u8::from(with_panel(|p| p.continuous).unwrap_or(true))
}

unsafe extern "C" fn set_continuous(_receiver: Id, _sel: Sel, continuous: u8) {
    with_panel(|p| p.continuous = continuous != 0);
}

unsafe extern "C" fn mode(_receiver: Id, _sel: Sel) -> isize {
    with_panel(|p| p.mode).unwrap_or(MODE_WHEEL)
}

unsafe extern "C" fn set_mode(_receiver: Id, _sel: Sel, mode: isize) {
    with_panel(|p| p.mode = mode);
}

/// `-setTarget:`; not retained, as a control's target is not.
unsafe extern "C" fn set_target(_receiver: Id, _sel: Sel, target: Id) {
    with_panel(|p| p.target = target);
}

unsafe extern "C" fn set_action(_receiver: Id, _sel: Sel, action: Sel) {
    with_panel(|p| p.action = action as usize);
}

unsafe extern "C" fn accessory_view(_receiver: Id, _sel: Sel) -> Id {
    with_panel(|p| p.accessory).unwrap_or(std::ptr::null_mut())
}

unsafe extern "C" fn set_accessory_view(_receiver: Id, _sel: Sel, view: Id) {
    let old = with_panel(|p| {
        std::mem::replace(
            &mut p.accessory,
            match view.is_null() {
                true => view,
                false => objc::arc::retain(view),
            },
        )
    });
    if let Some(old) = old.filter(|old| !old.is_null()) {
        objc::arc::release(old);
    }
}

unsafe extern "C" fn set_accessory_view_disclosed(_receiver: Id, _sel: Sel, _disclosed: u8) {}

pub(crate) fn install() {
    let panel = class(c"NSColorPanel");
    class_methods!(panel, {
        "sharedColorPanel" => shared_color_panel, c"@16@0:8";
        "sharedColorPanelExists" => shared_color_panel_exists, c"c16@0:8";
        "setPickerMask:" => set_picker_option, c"v24@0:8Q16";
        "setPickerMode:" => set_picker_option, c"v24@0:8q16";
    });
    methods!(panel, {
        "color" => color, c"@16@0:8";
        "setColor:" => set_color, c"v24@0:8@16";
        "alpha" => alpha, c"d16@0:8";
        "showsAlpha" => shows_alpha, c"c16@0:8";
        "setShowsAlpha:" => set_shows_alpha, c"v20@0:8c16";
        "isContinuous" => is_continuous, c"c16@0:8";
        "setContinuous:" => set_continuous, c"v20@0:8c16";
        "mode" => mode, c"q16@0:8";
        "setMode:" => set_mode, c"v24@0:8q16";
        "setTarget:" => set_target, c"v24@0:8@16";
        "setAction:" => set_action, c"v24@0:8:16";
        "accessoryView" => accessory_view, c"@16@0:8";
        "setAccessoryView:" => set_accessory_view, c"v24@0:8@16";
        "setAccessoryViewDisclosed:" => set_accessory_view_disclosed, c"v20@0:8c16";
    });
    let picker = class(c"_NSColorPanelPicker");
    methods!(picker, {
        "drawRect:" => picker_draw_rect, c"v48@0:8{CGRect={CGPoint=dd}{CGSize=dd}}16";
        "mouseDown:" => picker_mouse_down, c"v24@0:8@16";
        "mouseDragged:" => picker_mouse_dragged, c"v24@0:8@16";
        "mouseUp:" => picker_mouse_up, c"v24@0:8@16";
        "acceptsFirstMouse:" => yes_for_event, c"c24@0:8@16";
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn rgb_survives_a_trip_through_hue_saturation_and_brightness() {
        for (r, g, b) in [
            (1.0, 0.0, 0.0),
            (0.2, 0.6, 0.9),
            (0.5, 0.5, 0.5),
            (0.0, 0.0, 0.0),
            (0.9, 0.9, 0.1),
            (0.3, 0.0, 0.7),
        ] {
            let (r2, g2, b2) = Hsb::from_rgb(r, g, b, 1.0).rgb();
            assert!(
                close(r, r2) && close(g, g2) && close(b, b2),
                "{r},{g},{b} -> {r2},{g2},{b2}"
            );
        }
    }

    #[test]
    fn the_hex_value_is_the_colour_in_bytes() {
        assert_eq!(hex(Hsb::from_rgb(1.0, 0.5, 0.0, 1.0)), "#FF8000");
    }

    #[test]
    fn dragging_to_the_wheel_centre_desaturates_and_to_its_rim_saturates() {
        let layout = layout(PICKER_SIZE.width as f32, PICKER_SIZE.height as f32, false);
        let start = Hsb::from_rgb(0.5, 0.5, 0.5, 1.0);
        let centre = drag(start, &layout, Part::Wheel, layout.center);
        assert!(close(centre.saturation, 0.0));
        let rim = (layout.center.0 + layout.radius, layout.center.1);
        let red = drag(start, &layout, Part::Wheel, rim);
        assert!(close(red.saturation, 1.0) && close(red.hue, 0.0), "{red:?}");
        // Straight up from the centre is a quarter turn: chartreuse-green.
        let up = (layout.center.0, layout.center.1 - layout.radius);
        assert!(close(drag(start, &layout, Part::Wheel, up).hue, 0.25));
    }

    #[test]
    fn a_bar_drag_past_its_end_holds_the_end_value() {
        let layout = layout(PICKER_SIZE.width as f32, PICKER_SIZE.height as f32, true);
        let color = Hsb::from_rgb(0.2, 0.4, 0.6, 0.5);
        let bar = layout.brightness;
        let past = drag(
            color,
            &layout,
            Part::Brightness,
            (bar.x + bar.width + 50.0, bar.y),
        );
        assert!(close(past.brightness, 1.0));
        let alpha = layout.alpha.expect("shows alpha");
        let before = drag(color, &layout, Part::Alpha, (alpha.x - 50.0, alpha.y));
        assert!(close(before.alpha, 0.0));
    }

    #[test]
    fn a_press_finds_the_part_under_it() {
        let layout = layout(PICKER_SIZE.width as f32, PICKER_SIZE.height as f32, false);
        assert_eq!(part_at(&layout, layout.center), Some(Part::Wheel));
        let bar = layout.brightness;
        assert_eq!(
            part_at(&layout, (bar.x + 1.0, bar.y + 1.0)),
            Some(Part::Brightness)
        );
        assert_eq!(
            part_at(&layout, (0.0, 0.0)),
            None,
            "outside the wheel's circle"
        );
        assert!(layout.alpha.is_none());
    }

    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "SDL's Cocoa video needs the main thread, which libtest gives no test"
    )]
    fn the_panel_is_shared_and_answers_the_colour_it_was_given() {
        crate::bootstrap();
        let class = objc::class::ptr(class(c"NSColorPanel")) as Id;
        // SAFETY: the class methods and accessors this module installs.
        unsafe {
            let first = shared_color_panel(class, objc::sel::get("sharedColorPanel"));
            assert!(!first.is_null());
            assert_eq!(
                first,
                shared_color_panel(class, objc::sel::get("sharedColorPanel"))
            );
            assert_eq!(
                shared_color_panel_exists(class, objc::sel::get("sharedColorPanelExists")),
                1
            );
            assert!(crate::event::answers(first, "worksWhenModal"));
            set_color(
                first,
                objc::sel::get("setColor:"),
                crate::color::rgba(0.2, 0.4, 0.6, 1.0),
            );
            let (r, g, b, a) = crate::color::components(color(first, objc::sel::get("color")));
            assert!(close(r, 0.2) && close(g, 0.4) && close(b, 0.6) && close(a, 1.0));
        }
    }
}
