//! Window chrome the runtime draws itself: the Mac-style titlebar a
//! client-side decorated window gets, the application's menu bar, and the
//! menus it opens.
//!
//! Drawing is `chrome`'s; this module decides which windows get what, keeps
//! the pixels each window's presentation path composites, answers the window
//! manager's hit tests, and runs menu tracking.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrome::menu::{Item, Panel, PanelLayout};
use chrome::titlebar::{Bar, BarLayout, Lights, MenuTitle, Part};
use chrome::{Canvas, Point, Rect, Theme, View};
use objc::object::Id;
use static_init::dynamic;

/// `ROSEMARY_DECORATIONS`: `client` (the default) draws the titlebar here;
/// `server` leaves it to the host's window manager.
pub const DECORATIONS_ENV: &str = "ROSEMARY_DECORATIONS";
/// `ROSEMARY_MENU`: `global` (the default), `titlebar`, `strip` or `none`.
pub const MENU_ENV: &str = "ROSEMARY_MENU";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decorations {
    Client,
    Server,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuPlacement {
    /// In the titlebar, after the window buttons.
    Titlebar,
    /// In a row of its own under the titlebar.
    Strip,
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub decorations: Decorations,
    /// Where the windows' own chrome shows the menus.
    pub menu: MenuPlacement,
    /// Whether the desktop's global menu bar shows them instead, while it
    /// has one.
    pub global: bool,
}

impl Config {
    /// The configuration the two variables' values ask for; anything
    /// unrecognised is the default, with a warning.
    pub fn parse(decorations: Option<&str>, menu: Option<&str>) -> Config {
        let warn = |name: &str, value: &str| {
            eprintln!("rosemary: appkit: {name}={value} is not recognised; using the default");
        };
        let decorations = match decorations.map(|v| v.trim().to_ascii_lowercase()) {
            None => Decorations::Client,
            Some(v) if v == "client" || v.is_empty() => Decorations::Client,
            Some(v) if v == "server" => Decorations::Server,
            Some(v) => {
                warn(DECORATIONS_ENV, &v);
                Decorations::Client
            }
        };
        let default_menu = match decorations {
            Decorations::Client => MenuPlacement::Titlebar,
            // There is no titlebar of this runtime's to put them in.
            Decorations::Server => MenuPlacement::Strip,
        };
        let (menu, global) = match menu.map(|v| v.trim().to_ascii_lowercase()) {
            None => (default_menu, true),
            Some(v) if v.is_empty() || v == "global" => (default_menu, true),
            Some(v) if v == "titlebar" => (default_menu, false),
            Some(v) if v == "strip" => (MenuPlacement::Strip, false),
            Some(v) if v == "none" => (MenuPlacement::Hidden, false),
            Some(v) => {
                warn(MENU_ENV, &v);
                (default_menu, true)
            }
        };
        Config {
            decorations,
            menu,
            global,
        }
    }

    /// Where the windows show the menus now: nowhere while the desktop's
    /// global menu bar has them, except over a full-screen window, which
    /// hides that bar.
    pub fn shown_menu(self, full_screen: bool) -> MenuPlacement {
        self.placement(!full_screen && crate::globalmenu::in_use())
    }

    fn placement(self, on_desktop: bool) -> MenuPlacement {
        match self.global && on_desktop {
            true => MenuPlacement::Hidden,
            false => self.menu,
        }
    }
}

pub fn config() -> Config {
    #[dynamic]
    static CONFIG: Config = {
        let read = |name| std::env::var(name).ok();
        let config = Config::parse(read(DECORATIONS_ENV).as_deref(), read(MENU_ENV).as_deref());
        match config.decorations == Decorations::Server && sdl3::desktop::active() {
            // No window manager decorates a window on the virtual desktop.
            true => {
                eprintln!(
                    "rosemary: appkit: {DECORATIONS_ENV}=server has no effect on the virtual \
                     desktop; using client"
                );
                Config::parse(None, read(MENU_ENV).as_deref())
            }
            false => config,
        }
    };
    *CONFIG
}

/// Whether the chrome is drawn dark. The chrome is the host's, not the
/// guest's, so it follows the desktop even though AppKit here answers Aqua.
static DARK: AtomicBool = AtomicBool::new(false);

fn theme() -> &'static Theme {
    static LIGHT: OnceLock<Theme> = OnceLock::new();
    static DARK_THEME: OnceLock<Theme> = OnceLock::new();
    match DARK.load(Ordering::Relaxed) {
        true => DARK_THEME.get_or_init(Theme::dark),
        false => LIGHT.get_or_init(Theme::light),
    }
}

/// Follow the desktop's theme; true when it flipped. An unknown theme keeps
/// the light chrome.
fn follow_system_theme() -> bool {
    let dark = sdl3::video::system_theme() == sdl3::video::SystemTheme::Dark;
    DARK.swap(dark, Ordering::Relaxed) != dark
}

/// Set what has to be decided before SDL's video subsystem starts.
pub(crate) fn install() {
    if config().decorations == Decorations::Client {
        // libdecor's GTK plugin loads GTK 3 into the process, which cannot
        // share it with the GTK 4 that WebKit loads. Nothing of libdecor's is
        // needed once the chrome is drawn here.
        sdl3::video::set_hint(sdl3::video::HINT_WAYLAND_ALLOW_LIBDECOR, c"0");
        sdl3::video::set_hint(sdl3::video::HINT_WAYLAND_PREFER_LIBDECOR, c"0");
    }
}

/// What a window's chrome is drawn from, read off the window.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Facts {
    pub sdl: usize,
    pub titled: bool,
    pub closable: bool,
    pub miniaturizable: bool,
    pub resizable: bool,
    /// A window with no menu bar of its own.
    pub menuless: bool,
    pub fullscreen: bool,
    /// Drawn as the full-screen reveal, as if the window were not full screen.
    pub revealed: bool,
    pub shown: bool,
    pub key: bool,
    pub title: String,
    /// `-titleVisibility` is `NSWindowTitleHidden`.
    pub title_hidden: bool,
    /// Straight RGBA the titlebar is filled with, for a window whose titlebar
    /// appears transparent; `None` draws the usual bar.
    pub titlebar_color: Option<[u8; 4]>,
    /// `NSWindowStyleMaskFullSizeContentView`: the content runs under the
    /// titlebar, which shows only the window buttons.
    pub full_size: bool,
}

/// The height of chrome above a window's content, in points. A full-size
/// content window's content reaches up under its titlebar, so only the menu
/// strip is above it.
pub(crate) fn inset_for(
    config: Config,
    titled: bool,
    menuless: bool,
    fullscreen: bool,
    full_size: bool,
) -> f64 {
    match titled && !fullscreen {
        true => chrome_height(config, menuless, false, full_size),
        false => 0.0,
    }
}

/// The height of a titled window's chrome, drawn above its content or, when
/// `revealed`, over a full-screen window.
fn chrome_height(config: Config, menuless: bool, revealed: bool, full_size: bool) -> f64 {
    let theme = theme();
    let titlebar = match config.decorations == Decorations::Client && !full_size {
        true => theme.titlebar_height,
        false => 0.0,
    };
    let strip = match strip_menus(config, revealed, full_size) && !menuless {
        true => theme.strip_height,
        false => 0.0,
    };
    f64::from(titlebar + strip)
}

/// Whether the menus are in a strip of their own: a full-size content
/// window's titlebar is the guest's, so they cannot share it.
fn strip_menus(config: Config, revealed: bool, full_size: bool) -> bool {
    match config.shown_menu(revealed) {
        MenuPlacement::Strip => true,
        MenuPlacement::Titlebar => full_size,
        MenuPlacement::Hidden => false,
    }
}

/// The height of the titlebar a full-size content window's content runs
/// under, in points: the window buttons are drawn over the content there.
pub(crate) fn overlaid_titlebar_height(config: Config, titled: bool, fullscreen: bool) -> f64 {
    match config.decorations == Decorations::Client && titled && !fullscreen {
        true => f64::from(theme().titlebar_height),
        false => 0.0,
    }
}

/// The rows of a window's chrome drawn above its content: the titlebar's
/// and the strip's heights.
fn rows(config: Config, facts: &Facts) -> (f32, f32) {
    let theme = theme();
    let inset = match facts.titled && !facts.fullscreen {
        true => chrome_height(config, facts.menuless, facts.revealed, facts.full_size),
        false => 0.0,
    } as f32;
    let titlebar =
        match config.decorations == Decorations::Client && !facts.full_size && inset > 0.0 {
            true => theme.titlebar_height,
            false => 0.0,
        };
    (titlebar, inset - titlebar)
}

/// Whether a window's buttons are drawn over its content, in a popup of
/// their own, rather than in a titlebar above it.
fn overlays_buttons(config: Config, facts: &Facts) -> bool {
    facts.full_size
        && overlaid_titlebar_height(config, facts.titled, facts.fullscreen) > 0.0
        && (facts.closable || facts.miniaturizable || facts.resizable)
}

/// A window's chrome, painted: the top rows of its presentation.
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    /// Premultiplied B, G, R, A, top row first.
    pub pixels: Vec<u8>,
    /// Changes whenever the pixels do.
    pub generation: u64,
    /// The radius of the window's rounded corners in pixels, or 0 for square
    /// ones. The top corners are already cut out of `pixels`; the bottom ones
    /// are the presenter's to cut.
    pub radius: f32,
}

/// Keyed by SDL window address, for whichever thread presents it.
static PIXELS: Mutex<Option<HashMap<usize, Arc<Pixels>>>> = Mutex::new(None);

/// The chrome to composite over the top of `sdl`, if it has any.
pub fn pixels(sdl: sdl3::Window) -> Option<Arc<Pixels>> {
    PIXELS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()?
        .get(&(sdl as usize))
        .cloned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Titlebar,
    Strip,
}

/// Where the window manager may move or resize a window from, for SDL's hit
/// test, in window points.
#[derive(Clone, Debug, Default)]
struct HitMap {
    width: f32,
    height: f32,
    /// Everything above this that is not a control drags the window.
    drag_bottom: f32,
    controls: Vec<Rect>,
    resizable: bool,
    /// The window's `wl_surface`, on Wayland.
    surface: usize,
}

static HIT_MAPS: Mutex<Option<HashMap<usize, HitMap>>> = Mutex::new(None);

/// How far in from a window's edge a drag resizes it.
const RESIZE_EDGE: f32 = 5.0;

unsafe extern "C" fn hit_test(
    window: sdl3::Window,
    point: *const sdl3::video::Point,
    _data: *mut std::ffi::c_void,
) -> sdl3::video::HitTestResult {
    use sdl3::video::HitTestResult as R;
    // SAFETY: SDL passes a live point for the duration of the call.
    let Some(point) = (unsafe { point.as_ref() }) else {
        return R::Normal;
    };
    let maps = HIT_MAPS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = maps.as_ref().and_then(|maps| maps.get(&(window as usize))) else {
        return R::Normal;
    };
    classify(map, window, point.x as f32, point.y as f32)
}

fn classify(map: &HitMap, window: sdl3::Window, x: f32, y: f32) -> sdl3::video::HitTestResult {
    use sdl3::video::HitTestResult as R;
    let maximized = sdl3::video::window_flags(window) & sdl3::video::flags::MAXIMIZED != 0;
    if map.resizable && !maximized {
        let left = x < RESIZE_EDGE;
        let right = x >= map.width - RESIZE_EDGE;
        let top = y < RESIZE_EDGE;
        let bottom = y >= map.height - RESIZE_EDGE;
        match (top, bottom, left, right) {
            (true, _, true, _) => return R::ResizeTopLeft,
            (true, _, _, true) => return R::ResizeTopRight,
            (_, true, true, _) => return R::ResizeBottomLeft,
            (_, true, _, true) => return R::ResizeBottomRight,
            (true, ..) => return R::ResizeTop,
            (_, true, ..) => return R::ResizeBottom,
            (_, _, true, _) => return R::ResizeLeft,
            (_, _, _, true) => return R::ResizeRight,
            _ => {}
        }
    }
    let at = Point::new(x, y);
    if y < map.drag_bottom && !map.controls.iter().any(|rect| rect.contains(at)) {
        return R::Draggable;
    }
    R::Normal
}

/// SDL windows a presenter shows opaque whatever their alpha, whose corners
/// therefore stay square.
static OPAQUE: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// `sdl` is presented through a path that ignores alpha from now on. Its
/// corners are drawn square: cut out, they would show black.
pub fn presented_opaque(sdl: sdl3::Window) {
    let mut opaque = OPAQUE.lock().unwrap_or_else(|e| e.into_inner());
    if !opaque.contains(&(sdl as usize)) {
        opaque.push(sdl as usize);
    }
}

/// Drop everything kept for an SDL window that is being destroyed: its
/// presenter goes with it, and its address may be reused.
pub(crate) fn destroyed(sdl: sdl3::Window) {
    forget_sdl(sdl);
    forget_overlays_of(sdl);
    crate::globalmenu::destroyed(sdl);
    OPAQUE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|opaque| *opaque != sdl as usize);
}

/// Whether a decorated window's corners are rounded: it has to be see-through
/// where they are cut, and a maximized window fills its space edge to edge.
fn rounds(sdl: sdl3::Window) -> bool {
    let flags = sdl3::video::window_flags(sdl);
    flags & sdl3::video::flags::TRANSPARENT != 0
        && flags & (sdl3::video::flags::MAXIMIZED | sdl3::video::flags::FULLSCREEN) == 0
        && !OPAQUE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(sdl as usize))
}

/// Have the host's window server round a decorated window whose pixels are
/// not cut to its corners. A Mac squares them only in full screen.
fn round_host_corners(config: Config, facts: &Facts) {
    let sdl = facts.sdl as sdl3::Window;
    let rounded = config.decorations == Decorations::Client
        && facts.titled
        && !facts.fullscreen
        && sdl3::video::window_flags(sdl) & sdl3::video::flags::TRANSPARENT == 0;
    let radius = match rounded {
        true => f64::from(theme().window_corner_radius),
        false => 0.0,
    };
    sdl3::video::round_corners(sdl, radius);
}

/// The last press on a titlebar outside its controls, which the window
/// manager took for a drag, as (SDL window, x, y, milliseconds).
static LAST_TITLEBAR_PRESS: Mutex<Option<(usize, f32, f32, u64)>> = Mutex::new(None);

/// SDL's defaults for what makes two presses one double click.
const DOUBLE_CLICK_MILLISECONDS: u64 = 500;
const DOUBLE_CLICK_RADIUS: f32 = 32.0;

/// A press the window manager was handed at `x`, `y` of `sdl`; true when it
/// is the second of a double click, which zooms the window as a Mac's
/// titlebar does.
fn titlebar_pressed(sdl: sdl3::Window, x: f32, y: f32, time: u64) -> bool {
    let draggable = HIT_MAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|maps| maps.get(&(sdl as usize)))
        .is_some_and(|map| classify(map, sdl, x, y) == sdl3::video::HitTestResult::Draggable);
    let mut last = LAST_TITLEBAR_PRESS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let double = draggable
        && last.is_some_and(|(window, last_x, last_y, last_time)| {
            window == sdl as usize
                && time.wrapping_sub(last_time) <= DOUBLE_CLICK_MILLISECONDS
                && (x - last_x).hypot(y - last_y) <= DOUBLE_CLICK_RADIUS
        });
    *last = match draggable && !double {
        true => Some((sdl as usize, x, y, time)),
        false => None,
    };
    double
}

fn zoom(sdl: sdl3::Window) {
    let window = crate::event::object_for(sdl3::video::window_id(sdl));
    if !window.is_null() {
        send(window, "zoom:");
    }
}

/// SDL reported a press its hit test gave the window manager, which only X11
/// does; the pointer has not moved since.
pub(crate) fn hit_test_pressed(id: u32) {
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    // FIXME: only wayland and the virtual desktop support this for now
    if !sdl3::video::is_wayland() && !sdl3::desktop::active() {
        return;
    }
    let window = crate::event::object_for(id);
    let Some((x, y, _)) = sdl3::video::mouse_state() else {
        return;
    };
    if window.is_null() {
        return;
    }
    // SAFETY: a window this crate made.
    let sdl = unsafe { crate::window::sdl_window(window) };
    let time = START.get_or_init(Instant::now).elapsed().as_millis() as u64;
    if titlebar_pressed(sdl, x, y, time) {
        zoom(sdl);
    }
}

/// A double click on a titlebar whose zoom waits for the compositor to
/// finish the move its second press began, as (SDL window, when).
static PENDING_ZOOM: Mutex<Option<(usize, std::time::Instant)>> = Mutex::new(None);

/// How long after a double click the move it began may take to end for the
/// zoom still to happen. Longer, and the second press was the start of a drag.
const PENDING_ZOOM_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);

/// The pointer events a Wayland compositor delivered since the last pump. SDL
/// never reports a press on a titlebar, so they are watched for separately.
///
/// The second press of a double click has already started an interactive
/// move by the time it is seen here, and a compositor asked to maximize a
/// window it is moving resizes it without maximizing it. So the zoom waits
/// for the move to end: the release, or the pointer coming back.
fn wayland_pointer_events() {
    use sdl3::wayland::PointerEvent;
    let sdl_for = |surface: usize| {
        HIT_MAPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|maps| {
                maps.iter()
                    .find(|(_, map)| map.surface == surface)
                    .map(|(sdl, _)| *sdl)
            })
    };
    let mut pending = PENDING_ZOOM.lock().unwrap_or_else(|e| e.into_inner());
    for event in sdl3::wayland::take_events() {
        match event {
            PointerEvent::Press {
                surface,
                x,
                y,
                time,
            } => {
                *pending = sdl_for(surface).and_then(|sdl| {
                    titlebar_pressed(sdl as sdl3::Window, x, y, u64::from(time))
                        .then(|| (sdl, std::time::Instant::now()))
                });
            }
            PointerEvent::Release | PointerEvent::Enter { .. } => {
                if let Some((sdl, since)) = pending.take()
                    && since.elapsed() <= PENDING_ZOOM_LIMIT
                {
                    zoom(sdl as sdl3::Window);
                }
            }
        }
    }
    if pending.is_some_and(|(_, since)| since.elapsed() > PENDING_ZOOM_LIMIT) {
        *pending = None;
    }
}

/// One decorated window's chrome, as last painted.
struct Chrome {
    sdl: usize,
    size: (u32, u32),
    titlebar: Option<Bar>,
    strip: Option<Bar>,
    titlebar_layout: BarLayout,
    strip_layout: BarLayout,
    hover: Option<(Row, Part)>,
    pressed: Option<(Row, Part)>,
    dark: bool,
    rounded: bool,
    /// Drawn for a full-screen window's reveal rather than over its top rows.
    revealed: bool,
    /// The height of the rows, in points.
    height: f32,
    pixels: Arc<Pixels>,
    /// The window buttons of a full-size content window, shown over its
    /// content in a popup; see [`step_overlays`].
    overlay: Option<Arc<Pixels>>,
    generation: u64,
}

/// Keyed by `NSWindow` address. Touched only from the event pump.
static CHROMES: Mutex<Option<HashMap<usize, Chrome>>> = Mutex::new(None);

fn with_chromes<T>(f: impl FnOnce(&mut HashMap<usize, Chrome>) -> T) -> T {
    let mut chromes = CHROMES.lock().unwrap_or_else(|e| e.into_inner());
    f(chromes.get_or_insert_with(HashMap::new))
}

/// The main menu's items that show in the bar, and the titles they show.
///
/// The first is the application menu, which AppKit titles with the
/// application's name whatever the item itself says.
fn menu_titles() -> Vec<(Id, MenuTitle)> {
    let main = crate::menu::main_menu();
    if main.is_null() {
        return Vec::new();
    }
    crate::menu::shown_items(main)
        .into_iter()
        .enumerate()
        .map(|(at, item)| {
            let title = match at {
                0 => crate::metadata::name().to_string_lossy().into_owned(),
                _ => crate::menu::display_title(item),
            };
            let enabled = crate::menu::is_enabled_flag(item);
            (item, MenuTitle { title, enabled })
        })
        .collect()
}

fn models(config: Config, facts: &Facts, window: Id) -> (Option<Bar>, Option<Bar>) {
    let (titlebar_height, strip_height) = rows(config, facts);
    let hidden = config.shown_menu(facts.revealed) == MenuPlacement::Hidden;
    let menus: Vec<MenuTitle> = match hidden || facts.menuless {
        true => Vec::new(),
        false => menu_titles().into_iter().map(|(_, title)| title).collect(),
    };
    let open = TRACKING.with(|tracking| {
        tracking
            .borrow()
            .as_ref()
            .filter(|t| t.window == window)
            .map(|t| (t.row, t.title))
    });
    // A window whose menu is open is still the one being worked in, even
    // when the host gave the menu the keyboard.
    let active = facts.key || open.is_some();
    // A titled window that can be neither closed, minimized nor zoomed shows
    // no window buttons at all on a Mac, rather than three disabled ones.
    let lights = (facts.closable || facts.miniaturizable || facts.resizable).then_some(Lights {
        closable: facts.closable,
        minimizable: facts.miniaturizable,
        zoomable: facts.resizable,
    });
    let strip = |menus| {
        (strip_height > 0.0).then(|| Bar {
            menus,
            active,
            open: open.and_then(|(row, title)| (row == Row::Strip).then_some(title)),
            separator: true,
            ..Bar::default()
        })
    };
    if overlays_buttons(config, facts) {
        // Only the buttons: the rest of the titlebar is the guest's content.
        let titlebar = Bar {
            show_title: false,
            lights,
            background: Some(chrome::Color::rgba(0, 0, 0, 0.0)),
            active,
            ..Bar::default()
        };
        return (Some(titlebar), strip(menus));
    }
    let titlebar = (titlebar_height > 0.0).then(|| Bar {
        title: facts.title.clone(),
        show_title: !facts.title_hidden,
        lights,
        background: facts
            .titlebar_color
            .map(|[r, g, b, a]| chrome::Color::rgba(r, g, b, f32::from(a) / 255.0)),
        menus: match strip_height > 0.0 {
            true => Vec::new(),
            false => menus.clone(),
        },
        active,
        open: open.and_then(|(row, title)| (row == Row::Titlebar).then_some(title)),
        separator: strip_height <= 0.0 && facts.titlebar_color.is_none(),
        ..Bar::default()
    });
    (titlebar, strip(menus))
}

/// A full-size content window's buttons in window points: in the titlebar
/// it overlays, under the strip, and only as wide as the buttons, so the
/// content beside them stays the guest's.
fn buttons_layout(bar: &Bar, top: f32, height: f32, width: f32, theme: &Theme) -> BarLayout {
    let wide = bar.layout(Rect::new(0.0, top, width, height), theme);
    let lights = || wide.parts.iter().map(|(_, rect)| rect);
    let right = lights().map(|rect| rect.right()).fold(0.0, f32::max);
    // As much room after the last button as before the first.
    let margin = lights().map(|rect| rect.x).fold(right, f32::min);
    bar.layout(
        Rect::new(0.0, top, (right + margin).min(width), height),
        theme,
    )
}

/// The window buttons where a window shows them unmoved, in points from the
/// frame's top left.
pub(crate) fn standard_buttons(window: Id) -> Option<BarLayout> {
    let facts = crate::window::facts(window)?;
    let (titlebar, _) = models(config(), &facts, window);
    let (width, _) = sdl3::video::window_size(facts.sdl as sdl3::Window)?;
    let theme = theme();
    let layout = buttons_layout(&titlebar?, 0.0, theme.titlebar_height, width as f32, theme);
    (!layout.parts.is_empty()).then_some(layout)
}

/// The close button where a window shows it unmoved, in points from the
/// frame's top left.
pub(crate) fn standard_close_button(window: Id) -> Option<Rect> {
    close_of(&standard_buttons(window)?)
}

/// The close button's slot, which the other buttons are placed from.
fn close_of(layout: &BarLayout) -> Option<Rect> {
    layout
        .rect_of(Part::Close)
        .or_else(|| layout.parts.first().map(|(_, rect)| *rect))
}

/// A full-size content window's buttons moved to where its frame view puts
/// the close button, `top` points below the SDL window's top; no buttons if
/// that is above the frame, as AppKit hides them there.
fn place_buttons(standard: BarLayout, window: Id, top: f32) -> BarLayout {
    let Some(close) = close_of(&standard) else {
        return standard;
    };
    let Some(at) = crate::window::close_button_position(window, f64::from(close.height)) else {
        return standard;
    };
    let (dx, dy) = (at.x as f32 - close.x, top + at.y as f32 - close.y);
    let moved = |rect: Rect| Rect::new(rect.x + dx, rect.y + dy, rect.width, rect.height);
    let bounds = moved(standard.bounds);
    if bounds.y + bounds.height <= top {
        return BarLayout::default();
    }
    BarLayout {
        bounds,
        parts: standard
            .parts
            .into_iter()
            .map(|(part, rect)| (part, moved(rect)))
            .collect(),
        title: None,
    }
}

/// A full-screen window's facts as its reveal draws it: as if the window
/// were not full screen, under a titlebar of AppKit's own, so a standard bar
/// with buttons the guest's frame view does not move.
fn reveal_facts(facts: &mut Facts) {
    facts.fullscreen = false;
    facts.revealed = true;
    // AppKit disables minimizing a full-screen window.
    facts.miniaturizable = false;
    facts.full_size = false;
    facts.titlebar_color = None;
}

/// Paint a full-size content window's buttons onto a transparent popup's
/// pixels, `bounds` in window points.
fn paint_buttons(bar: &Bar, bounds: Rect, scale: f32, generation: u64, theme: &Theme) -> Pixels {
    let width = (bounds.width * scale).ceil().max(1.0) as usize;
    let height = (bounds.height * scale).ceil().max(1.0) as usize;
    let mut pixels = vec![0u8; width * height * 4];
    let layout = bar.layout(Rect::new(0.0, 0.0, bounds.width, bounds.height), theme);
    bar.paint(
        &mut Canvas::new(&mut pixels, width, height, width * 4, scale),
        &layout,
        theme,
    );
    Pixels {
        width: width as u32,
        height: height as u32,
        pixels,
        generation,
        radius: 0.0,
    }
}

/// Bring every decorated window's chrome up to date, before the stores are
/// composed.
pub(crate) fn pump() {
    let config = config();
    wayland_pointer_events();
    if follow_system_theme() {
        repaint_menus();
    }
    let dark = DARK.load(Ordering::Relaxed);
    let mut live = Vec::new();
    let revealing = revealing_window();
    for window in crate::window::all() {
        let Some(mut facts) = crate::window::facts(window) else {
            continue;
        };
        round_host_corners(config, &facts);
        // A full-screen window's chrome is drawn only while it slides in, as
        // if the window were not full screen, and shown in a popup of its own.
        let revealed = facts.fullscreen && revealing == Some(window);
        if revealed {
            reveal_facts(&mut facts);
        }
        let (titlebar_height, strip_height) = rows(config, &facts);
        let overlaid = overlays_buttons(config, &facts);
        if !facts.shown || (titlebar_height + strip_height <= 0.0 && !overlaid) {
            continue;
        }
        let sdl = facts.sdl as sdl3::Window;
        let (Some((width, height)), Some((pixel_width, _))) = (
            sdl3::video::window_size(sdl),
            sdl3::video::window_size_in_pixels(sdl),
        ) else {
            continue;
        };
        live.push(window as usize);
        let (mut titlebar, mut strip) = models(config, &facts, window);
        let scale = match width > 0 {
            true => pixel_width as f32 / width as f32,
            false => 1.0,
        };
        let inset = titlebar_height + strip_height;
        let rounded = config.decorations == Decorations::Client && rounds(sdl);
        let size = (
            pixel_width.max(1) as u32,
            (inset * scale).round().max(1.0) as u32,
        );
        let theme = theme();
        let points = width as f32;
        // Asked outside the chromes' lock: the frame view may be the guest's.
        let buttons = titlebar.as_ref().filter(|_| overlaid).map(|bar| {
            let height = overlaid_titlebar_height(config, facts.titled, facts.fullscreen) as f32;
            place_buttons(
                buttons_layout(bar, strip_height, height, points, theme),
                window,
                strip_height,
            )
        });
        let painted = with_chromes(|chromes| {
            let existing = chromes.get(&(window as usize));
            let (hover, pressed) = existing.map_or((None, None), |c| (c.hover, c.pressed));
            for (row, bar) in [(Row::Titlebar, &mut titlebar), (Row::Strip, &mut strip)] {
                if let Some(bar) = bar {
                    bar.hover = hover.filter(|(r, _)| *r == row).map(|(_, p)| p);
                    bar.pressed = pressed.filter(|(r, _)| *r == row).map(|(_, p)| p);
                }
            }
            let unchanged = existing.is_some_and(|c| {
                c.sdl == sdl as usize
                    && c.dark == dark
                    && c.rounded == rounded
                    && c.revealed == revealed
                    && c.size == size
                    && c.titlebar == titlebar
                    && c.strip == strip
                    && buttons.as_ref().is_none_or(|b| *b == c.titlebar_layout)
            });
            if unchanged {
                return None;
            }
            let titlebar_layout = match &buttons {
                Some(buttons) => buttons.clone(),
                None => titlebar.as_ref().map_or_else(BarLayout::default, |bar| {
                    bar.layout(Rect::new(0.0, 0.0, points, titlebar_height), theme)
                }),
            };
            let strip_layout = strip.as_ref().map_or_else(BarLayout::default, |bar| {
                bar.layout(Rect::new(0.0, titlebar_height, points, strip_height), theme)
            });
            let mut pixels = vec![0u8; size.0 as usize * size.1 as usize * 4];
            {
                let mut canvas = Canvas::new(
                    &mut pixels,
                    size.0 as usize,
                    size.1 as usize,
                    size.0 as usize * 4,
                    scale,
                );
                if let Some(bar) = titlebar.as_ref().filter(|_| !overlaid) {
                    bar.paint(&mut canvas, &titlebar_layout, theme);
                }
                if let Some(bar) = &strip {
                    bar.paint(&mut canvas, &strip_layout, theme);
                }
            }
            let radius = match rounded {
                true => theme.window_corner_radius * scale,
                false => 0.0,
            };
            chrome::corners::clip(
                &mut pixels,
                size.0 as usize,
                size.1 as usize,
                size.0 as usize * 4,
                radius,
                true,
                false,
            );
            let generation = existing.map_or(1, |c| c.generation + 1);
            let overlay = titlebar
                .as_ref()
                .filter(|_| overlaid && !titlebar_layout.parts.is_empty())
                .map(|bar| {
                    let bounds = titlebar_layout.bounds;
                    Arc::new(paint_buttons(bar, bounds, scale, generation, theme))
                });
            let controls: Vec<Rect> = titlebar_layout
                .parts
                .iter()
                .chain(&strip_layout.parts)
                .map(|(_, rect)| *rect)
                .collect();
            let pixels = Arc::new(Pixels {
                width: size.0,
                height: size.1,
                pixels,
                generation,
                radius,
            });
            chromes.insert(
                window as usize,
                Chrome {
                    sdl: sdl as usize,
                    size,
                    titlebar,
                    strip,
                    titlebar_layout,
                    strip_layout,
                    hover,
                    pressed,
                    dark,
                    rounded,
                    revealed,
                    height: inset,
                    pixels: pixels.clone(),
                    overlay,
                    generation,
                },
            );
            Some((pixels, controls))
        });
        let Some((pixels, controls)) = painted else {
            continue;
        };
        if revealed || inset <= 0.0 {
            // The content fills the window; nothing is composited over it.
            forget_sdl(sdl);
            continue;
        }
        PIXELS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(sdl as usize, pixels);
        if config.decorations == Decorations::Client {
            let wayland = sdl3::video::wayland_surface(sdl);
            if let Some((display, _)) = wayland {
                sdl3::wayland::watch(display);
            }
            let map = HitMap {
                width: width as f32,
                height: height as f32,
                drag_bottom: inset,
                controls,
                resizable: facts.resizable,
                surface: wayland.map_or(0, |(_, surface)| surface as usize),
            };
            let fresh = HIT_MAPS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(HashMap::new)
                .insert(sdl as usize, map)
                .is_none();
            if fresh {
                sdl3::video::set_window_hit_test(sdl, Some(hit_test));
            }
        }
        crate::backing::chrome_changed(sdl);
    }
    // Windows that closed, lost their titlebar or went full screen.
    let gone: Vec<(usize, usize)> = with_chromes(|chromes| {
        let gone: Vec<(usize, usize)> = chromes
            .iter()
            .filter(|(window, _)| !live.contains(window))
            .map(|(window, chrome)| (*window, chrome.sdl))
            .collect();
        for (window, _) in &gone {
            chromes.remove(window);
        }
        gone
    });
    for (_, sdl) in gone {
        forget_sdl(sdl as sdl3::Window);
    }
    step_reveal();
    step_overlays();
}

/// Drop everything kept for an SDL window, before it is destroyed or when it
/// no longer has chrome.
pub(crate) fn forget_sdl(sdl: sdl3::Window) {
    let had_pixels = PIXELS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|pixels| pixels.remove(&(sdl as usize)))
        .is_some();
    let had_map = HIT_MAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|maps| maps.remove(&(sdl as usize)))
        .is_some();
    if had_map {
        sdl3::video::set_window_hit_test(sdl, None);
    }
    if had_pixels {
        crate::backing::chrome_changed(sdl);
    }
}

/// Which row and part of a window's chrome a point in window points is on.
fn locate(window: Id, x: f32, y: f32) -> Option<(Row, Option<Part>)> {
    with_chromes(|chromes| {
        let chrome = chromes.get(&(window as usize))?;
        let point = Point::new(x, y);
        let in_titlebar =
            chrome.titlebar.is_some() && chrome.titlebar_layout.bounds.contains(point);
        let in_strip = chrome.strip.is_some() && chrome.strip_layout.bounds.contains(point);
        match (in_titlebar, in_strip) {
            (true, _) => Some((
                Row::Titlebar,
                chrome
                    .titlebar
                    .as_ref()
                    .and_then(|bar| bar.hit(&chrome.titlebar_layout, point)),
            )),
            (_, true) => Some((
                Row::Strip,
                chrome
                    .strip
                    .as_ref()
                    .and_then(|bar| bar.hit(&chrome.strip_layout, point)),
            )),
            _ => None,
        }
    })
}

fn set_hover(window: Id, hover: Option<(Row, Part)>) {
    with_chromes(|chromes| {
        if let Some(chrome) = chromes.get_mut(&(window as usize)) {
            chrome.hover = hover;
        }
    });
}

fn set_pressed(window: Id, pressed: Option<(Row, Part)>) -> Option<(Row, Part)> {
    with_chromes(|chromes| {
        chromes
            .get_mut(&(window as usize))
            .and_then(|chrome| std::mem::replace(&mut chrome.pressed, pressed))
    })
}

fn part_rect(window: Id, row: Row, part: Part) -> Option<Rect> {
    with_chromes(|chromes| {
        let chrome = chromes.get(&(window as usize))?;
        match row {
            Row::Titlebar => chrome.titlebar_layout.rect_of(part),
            Row::Strip => chrome.strip_layout.rect_of(part),
        }
    })
}

/// Pointer motion; true when the chrome took it and the guest must not see
/// it.
pub(crate) fn pointer_moved(id: u32, x: f32, y: f32) -> bool {
    if tracking_popup(id) {
        tracking_motion(id, x, y);
        return true;
    }
    let (window, x, y) = match chrome_of_popup(id) {
        Some((window, origin)) => (window, x + origin.x, y + origin.y),
        None => {
            let window = crate::event::object_for(id);
            if window.is_null() {
                return false;
            }
            // Under the reveal the chrome is the popup's, and the rest is
            // the guest's.
            if crate::window::is_full_screen_titled(window) {
                full_screen_pointer(window, y);
                return false;
            }
            (window, x, y)
        }
    };
    let Some((row, part)) = locate(window, x, y) else {
        set_hover(window, None);
        return false;
    };
    let hover = part.map(|part| (row, part));
    set_hover(window, hover);
    // With a menu open, moving across the other titles opens theirs.
    if let Some((row, Part::Menu(title))) = hover
        && tracking_window() == Some(window)
        && tracking_title() != Some((row, title))
    {
        open_menu(window, row, title);
    }
    true
}

/// Whether `id` is one of the chrome's own popups: an open menu, the
/// full-screen reveal or a window's buttons.
pub(crate) fn is_chrome_popup(id: u32) -> bool {
    tracking_popup(id) || chrome_of_popup(id).is_some()
}

/// Present a chrome popup's pixels again once the host has shown or moved
/// it. A Wayland popup shows nothing presented before its first configure,
/// and moves only with the commit after one, and these popups are otherwise
/// presented only when their pixels change. The reveal presents every step.
pub(crate) fn present_popup_again(id: u32) {
    TRACKING.with(|tracking| {
        if let Some(tracking) = tracking.borrow().as_ref() {
            for level in tracking.levels.iter().filter(|l| l.popup_id == id) {
                paint_level(level);
            }
        }
    });
    let Some(window) = OVERLAYS.with(|overlays| {
        overlays
            .borrow()
            .iter()
            .find(|(_, overlay)| overlay.popup.is_some_and(|(_, popup)| popup == id))
            .map(|(window, _)| *window)
    }) else {
        return;
    };
    let Some(buttons) = with_chromes(|chromes| chromes.get(&window)?.overlay.clone()) else {
        return;
    };
    OVERLAYS.with(|overlays| {
        if let Some(overlay) = overlays.borrow_mut().get_mut(&window)
            && let Some((popup, _)) = overlay.popup
        {
            overlay.generation = buttons.generation;
            paint_overlay(popup, &buttons);
        }
    });
}

/// The window a popup showing its chrome belongs to, and where the popup's
/// top-left is in the window's chrome, in points.
fn chrome_of_popup(id: u32) -> Option<(Id, Point)> {
    reveal_of_popup(id)
        .map(|(window, offset)| (window, Point::new(0.0, offset)))
        .or_else(|| overlay_of_popup(id))
}

/// The pointer left a window.
pub(crate) fn pointer_left(id: u32) {
    let window = match chrome_of_popup(id) {
        Some((window, _)) => window,
        None => crate::event::object_for(id),
    };
    if !window.is_null() {
        set_hover(window, None);
    }
}

/// A button press or release; true when the chrome took it.
pub(crate) fn pointer_button(id: u32, button: u8, down: bool, clicks: u8, x: f32, y: f32) -> bool {
    const LEFT: u8 = 1;
    const RIGHT: u8 = 3;
    if tracking_popup(id) {
        if !down && button == LEFT {
            tracking_release(id, x, y);
        }
        return true;
    }
    let (window, located) = match chrome_of_popup(id) {
        Some((window, origin)) => (window, locate(window, x + origin.x, y + origin.y)),
        None => {
            let window = crate::event::object_for(id);
            let located = match window.is_null() || crate::window::is_full_screen_titled(window) {
                true => None,
                false => locate(window, x, y),
            };
            (window, located)
        }
    };
    let full_screen = crate::window::is_full_screen_titled(window);
    // A press anywhere but on a menu title ends menu tracking, and does
    // nothing else: it is the click that dismisses the menu.
    if down && tracking_window().is_some() {
        let on_title = matches!(located, Some((_, Some(Part::Menu(_) | Part::Overflow(_)))));
        if !on_title {
            close_menus();
            return true;
        }
    }
    let Some((row, part)) = located else {
        // A release that started in the chrome still belongs to it.
        return !down && set_pressed(window, None).is_some();
    };
    match (down, part) {
        (true, Some(part @ (Part::Close | Part::Minimize | Part::Zoom))) if button == LEFT => {
            set_pressed(window, Some((row, part)));
        }
        (true, Some(Part::Menu(title))) if button == LEFT => {
            match tracking_title() == Some((row, title)) && tracking_window() == Some(window) {
                true => close_menus(),
                false => open_menu(window, row, title),
            }
        }
        (true, Some(Part::Overflow(first))) if button == LEFT => {
            match tracking_window() == Some(window) {
                true => close_menus(),
                false => open_overflow(window, row, first),
            }
        }
        (true, None) if button == LEFT && clicks >= 2 && row == Row::Titlebar && !full_screen => {
            send(window, "zoom:");
        }
        (true, None) if button == RIGHT && row == Row::Titlebar && !full_screen => {
            // SAFETY: a window this crate made.
            let sdl = unsafe { crate::window::sdl_window(window) };
            sdl3::video::show_window_system_menu(sdl, x as i32, y as i32);
        }
        (false, part) => {
            let pressed = set_pressed(window, None);
            if let (Some((_, pressed)), Some(part)) = (pressed, part)
                && pressed == part
            {
                match part {
                    Part::Close if crate::application::blocked_by_modal(window) => {}
                    Part::Close => send(window, "performClose:"),
                    Part::Minimize => send(window, "performMiniaturize:"),
                    // A full-screen window's green button leaves full screen.
                    Part::Zoom if full_screen => send(window, "toggleFullScreen:"),
                    Part::Zoom => send(window, "performZoom:"),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    true
}

/// Send `-selector:` with the window as sender, through the real dispatch
/// so a subclass's override runs.
fn send(window: Id, selector: &str) {
    // SAFETY: every selector sent here is `void (id, SEL, id)` on NSWindow.
    unsafe {
        objc::msg_send!(window, objc::sel::get(selector), window => Id; ());
    }
}

/// A key while a menu is open; true when the menu took it.
pub(crate) fn key(scancode: u32, down: bool) -> bool {
    use sdl3::keycodes::scancode as sc;
    if tracking_window().is_none() {
        return false;
    }
    if !down {
        return true;
    }
    match scancode {
        sc::ESCAPE => close_menus(),
        sc::UP => move_highlight(-1),
        sc::DOWN => move_highlight(1),
        sc::RIGHT => enter_or_next(1),
        sc::LEFT => leave_or_next(-1),
        sc::RETURN | sc::KP_ENTER | sc::SPACE => choose_highlighted(),
        _ => {}
    }
    true
}

/// A window was asked to close; true when it was one of the menus'.
pub(crate) fn window_closed(id: u32) -> bool {
    if tracking_popup(id) {
        close_menus();
        return true;
    }
    // A compositor dismissing the reveal's popup.
    if reveal_of_popup(id).is_some() {
        end_reveal();
        return true;
    }
    false
}

/// Focus moved to a window of the program's other than the one tracking a
/// menu, which is the program being used elsewhere.
pub(crate) fn focus_changed(id: u32, gained: bool) {
    if !gained || tracking_popup(id) {
        return;
    }
    let window = crate::event::object_for(id);
    if !window.is_null() && tracking_window().is_some_and(|tracking| tracking != window) {
        close_menus();
    }
}

// The full-screen reveal: a full-screen window has no chrome until the
// pointer reaches the top of the screen, when its titlebar slides down over
// the content as a Mac's does. It is a popup of its own rather than rows of
// the window's presentation, so it neither disturbs the content under it nor
// waits for the guest to present a frame, which a game may not do while idle.

/// How near the top of a full-screen window the pointer reveals the chrome,
/// in points.
const REVEAL_EDGE: f32 = 3.0;

/// How long the chrome takes to slide all the way in or out.
const REVEAL_SECONDS: f32 = 0.25;

struct Reveal {
    window: Id,
    /// Whether the pointer wants the chrome shown.
    wanted: bool,
    /// How far in the chrome has slid, from 0 to 1, linear in time.
    progress: f32,
    last: std::time::Instant,
    popup: Option<(sdl3::Window, u32)>,
    /// The chrome generation and height in points the popup last showed.
    shown: (u64, i32),
    /// The visible height in points, from the last step.
    visible: i32,
}

thread_local! {
    static REVEAL: RefCell<Option<Reveal>> = const { RefCell::new(None) };
}

/// The window whose chrome is revealed or on its way in or out.
fn revealing_window() -> Option<Id> {
    REVEAL.with(|r| r.borrow().as_ref().map(|r| r.window))
}

/// The window a reveal popup belongs to, and how far its top is below the
/// top of the chrome, in points.
fn reveal_of_popup(id: u32) -> Option<(Id, f32)> {
    let (window, visible) = REVEAL.with(|r| {
        let r = r.borrow();
        let r = r.as_ref()?;
        (r.popup?.1 == id).then_some((r.window, r.visible))
    })?;
    let height = with_chromes(|chromes| chromes.get(&(window as usize)).map(|c| c.height))?;
    Some((window, height - visible as f32))
}

/// The reveal's popup, for a script to drive.
pub(crate) fn reveal_popup() -> Option<sdl3::Window> {
    REVEAL.with(|r| r.borrow().as_ref()?.popup.map(|(popup, _)| popup))
}

/// Pointer motion over a full-screen window's content, at `y` points from
/// its top: at the top edge the chrome slides in, and once the pointer is
/// below it again the chrome slides out.
fn full_screen_pointer(window: Id, y: f32) {
    if chrome_height(config(), false, true, false) <= 0.0 {
        return;
    }
    // SAFETY: a window this crate made.
    let sdl = unsafe { crate::window::sdl_window(window) };
    // A game that has taken the pointer, or a drag in progress, is not
    // reaching for the chrome.
    let held = sdl3::video::mouse_state().is_some_and(|(_, _, buttons)| buttons != 0);
    let captured = sdl3::video::relative_mouse_mode(sdl);
    let height = with_chromes(|chromes| chromes.get(&(window as usize)).map(|c| c.height));
    REVEAL.with(|r| {
        let mut r = r.borrow_mut();
        match r.as_mut().filter(|r| r.window == window) {
            Some(reveal) => {
                if y < REVEAL_EDGE && !captured && !held {
                    reveal.wanted = true;
                } else if height.is_some_and(|height| y >= height) {
                    reveal.wanted = false;
                }
            }
            None if y < REVEAL_EDGE && !captured && !held => {
                if let Some(old) = r.take() {
                    destroy_reveal(old);
                }
                *r = Some(Reveal {
                    window,
                    wanted: true,
                    progress: 0.0,
                    last: std::time::Instant::now(),
                    popup: None,
                    shown: (0, 0),
                    visible: 0,
                });
            }
            None => {}
        }
    });
}

/// Take the reveal down at once.
fn end_reveal() {
    if let Some(reveal) = REVEAL.with(|r| r.borrow_mut().take()) {
        destroy_reveal(reveal);
    }
}

fn destroy_reveal(reveal: Reveal) {
    if let Some((popup, _)) = reveal.popup {
        sdl3::video::destroy_window(popup);
    }
    if tracking_window() == Some(reveal.window) {
        close_menus();
    }
    set_hover(reveal.window, None);
    set_pressed(reveal.window, None);
}

/// Move `progress` toward `wanted` by `seconds` of sliding.
fn advance(progress: f32, wanted: bool, seconds: f32) -> f32 {
    let step = seconds / REVEAL_SECONDS;
    match wanted {
        true => (progress + step).min(1.0),
        false => (progress - step).max(0.0),
    }
}

/// How much of `height` points of chrome shows `progress` of the way in:
/// eased at both ends, and never nothing while it is on its way.
fn visible_height(progress: f32, height: f32) -> i32 {
    let eased = progress * progress * (3.0 - 2.0 * progress);
    ((eased * height).round() as i32).clamp(1, height.ceil().max(1.0) as i32)
}

/// Slide the reveal one step and show it, once per pump after the chrome is
/// painted.
fn step_reveal() {
    let Some(window) = revealing_window() else {
        return;
    };
    let facts = crate::window::facts(window);
    let chrome = with_chromes(|chromes| {
        chromes
            .get(&(window as usize))
            .filter(|c| c.revealed)
            .map(|c| (c.pixels.clone(), c.height))
    });
    // The window left full screen, closed or was hidden.
    let (Some(facts), Some((pixels, height))) = (facts, chrome) else {
        end_reveal();
        return;
    };
    if !facts.fullscreen || !facts.shown {
        end_reveal();
        return;
    }
    let sdl = facts.sdl as sdl3::Window;
    let Some((width, _)) = sdl3::video::window_size(sdl) else {
        return;
    };
    // A menu hanging from the chrome keeps it in.
    let menu_open = tracking_window() == Some(window);
    let done = REVEAL.with(|r| {
        let mut r = r.borrow_mut();
        let Some(reveal) = r.as_mut() else {
            return false;
        };
        let now = std::time::Instant::now();
        let seconds = now.duration_since(reveal.last).as_secs_f32();
        reveal.last = now;
        reveal.progress = advance(reveal.progress, reveal.wanted || menu_open, seconds);
        if reveal.progress <= 0.0 {
            return true;
        }
        let visible = visible_height(reveal.progress, height);
        reveal.visible = visible;
        let popup = match reveal.popup {
            Some((popup, _)) => {
                if sdl3::video::window_size(popup) != Some((width, visible)) {
                    sdl3::video::set_window_size(popup, width, visible);
                }
                popup
            }
            None => {
                // Not focusable: the keyboard stays with the game under it.
                let flags = sdl3::video::flags::POPUP_MENU
                    | sdl3::video::flags::NOT_FOCUSABLE
                    | sdl3::video::flags::HIGH_PIXEL_DENSITY;
                // Unconstrained: the window covers any panel at the top edge.
                let Some(popup) = sdl3::video::create_unconstrained_popup_window(
                    sdl, 0, 0, width, visible, flags,
                ) else {
                    crate::window::trace(format_args!(
                        "the full-screen reveal could not be made: {}",
                        sdl3::error()
                    ));
                    return true;
                };
                reveal.popup = Some((popup, sdl3::video::window_id(popup)));
                reveal.shown = (0, 0);
                popup
            }
        };
        if reveal.shown != (pixels.generation, visible) {
            reveal.shown = (pixels.generation, visible);
            paint_reveal(popup, &pixels);
        }
        false
    });
    if done {
        end_reveal();
    }
}

/// Show the bottom rows of the chrome that fit in the popup: the chrome
/// slides down from above the top of the screen.
fn paint_reveal(popup: sdl3::Window, chrome: &Pixels) {
    sdl3::video::present_window(popup, |surface| {
        let rows = (surface.height.max(0) as usize).min(chrome.height as usize);
        let columns = (surface.width.max(0) as usize).min(chrome.width as usize);
        let skip = chrome.height as usize - rows;
        let length = surface.pitch as usize * surface.height.max(0) as usize;
        // SAFETY: SDL reported `pitch` bytes per row for `height` rows, and
        // the surface is locked for the duration of this call.
        let pixels = unsafe { std::slice::from_raw_parts_mut(surface.pixels, length) };
        for row in 0..rows {
            let from = (skip + row) * chrome.width as usize * 4;
            let to = row * surface.pitch as usize;
            pixels[to..to + columns * 4].copy_from_slice(&chrome.pixels[from..from + columns * 4]);
        }
        dump_popup("reveal", sdl3::video::window_id(popup), surface, pixels);
        rows > 0 && columns > 0
    });
}

// A full-size content window's buttons sit over the guest's content, which
// the presenters composite opaque under the chrome's rows. They are shown in
// a transparent child of the window instead: on Wayland a subsurface, which
// takes no input, so the window hit-tests the buttons as its own chrome;
// elsewhere a popup, as the reveal is.

struct Overlay {
    /// The SDL window the buttons are shown over.
    parent: usize,
    /// The popup showing them and its id, or none for a subsurface.
    popup: Option<(sdl3::Window, u32)>,
    /// Where the buttons are, in the parent's points.
    rect: Rect,
    /// The parent's size when the popup was placed: a macOS host keeps a
    /// child window's offset from its parent's bottom left, so resizing the
    /// parent moves the popup off its top left.
    parent_size: Option<(i32, i32)>,
    generation: u64,
}

thread_local! {
    /// Keyed by `NSWindow` address.
    static OVERLAYS: RefCell<HashMap<usize, Overlay>> = RefCell::new(HashMap::new());
}

/// The window a buttons popup belongs to, and where the popup is in it.
fn overlay_of_popup(id: u32) -> Option<(Id, Point)> {
    OVERLAYS.with(|overlays| {
        overlays
            .borrow()
            .iter()
            .find(|(_, overlay)| overlay.popup.is_some_and(|(_, popup)| popup == id))
            .map(|(window, overlay)| (*window as Id, Point::new(overlay.rect.x, overlay.rect.y)))
    })
}

/// A window buttons popup, for a script to drive.
pub(crate) fn buttons_popup() -> Option<sdl3::Window> {
    OVERLAYS.with(|overlays| {
        overlays
            .borrow()
            .values()
            .find_map(|overlay| overlay.popup.map(|(popup, _)| popup))
    })
}

/// Show `bar`'s buttons at `rect` in a subsurface of `sdl`, painted at the
/// whole scale a Wayland buffer has; false where there is none to show
/// them in.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn show_in_subsurface(sdl: sdl3::Window, rect: Rect, bar: &Bar) -> bool {
    let scale = match (
        sdl3::video::window_size(sdl),
        sdl3::video::window_size_in_pixels(sdl),
    ) {
        (Some((width, _)), Some((pixels, _))) if width > 0 => {
            (pixels as f32 / width as f32).ceil().max(1.0)
        }
        _ => 1.0,
    };
    let buttons = paint_buttons(bar, rect, scale, 0, theme());
    sdl3::wayland_overlay::show(
        sdl,
        &sdl3::wayland_overlay::Picture {
            x: rect.x.round() as i32,
            y: rect.y.round() as i32,
            scale: scale as i32,
            width: buttons.width as usize,
            height: buttons.height as usize,
            pixels: &buttons.pixels,
        },
    )
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn show_in_subsurface(_sdl: sdl3::Window, _rect: Rect, _bar: &Bar) -> bool {
    false
}

fn forget_subsurface(sdl: sdl3::Window) {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    sdl3::wayland_overlay::forget(sdl);
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let _ = sdl;
}

/// Hide a window's buttons.
fn remove_overlay(overlay: &Overlay) {
    match overlay.popup {
        Some((popup, _)) => sdl3::video::destroy_window(popup),
        None => forget_subsurface(overlay.parent as sdl3::Window),
    }
}

/// Show each full-size content window's buttons as last painted, once per
/// pump after the chrome is.
fn step_overlays() {
    let wanted: Vec<(usize, usize, Rect, Arc<Pixels>, Bar)> = with_chromes(|chromes| {
        chromes
            .iter()
            .filter_map(|(window, chrome)| {
                let pixels = chrome.overlay.clone()?;
                let bar = chrome.titlebar.clone()?;
                Some((
                    *window,
                    chrome.sdl,
                    chrome.titlebar_layout.bounds,
                    pixels,
                    bar,
                ))
            })
            .collect()
    });
    OVERLAYS.with(|overlays| {
        let mut overlays = overlays.borrow_mut();
        overlays.retain(|window, overlay| {
            let keep = wanted
                .iter()
                .any(|(w, sdl, ..)| w == window && *sdl == overlay.parent);
            if !keep {
                remove_overlay(overlay);
            }
            keep
        });
        for (window, sdl, rect, pixels, bar) in wanted {
            let (x, y) = (rect.x.round() as i32, rect.y.round() as i32);
            let (width, height) = (rect.width.ceil() as i32, rect.height.ceil() as i32);
            let overlay = match overlays.entry(window) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let parent = sdl as sdl3::Window;
                    let popup = match show_in_subsurface(parent, rect, &bar) {
                        true => None,
                        false => {
                            // Not focusable: clicking a button leaves the
                            // keyboard with the window.
                            let flags = sdl3::video::flags::POPUP_MENU
                                | sdl3::video::flags::NOT_FOCUSABLE
                                | sdl3::video::flags::TRANSPARENT
                                | sdl3::video::flags::HIGH_PIXEL_DENSITY;
                            let Some(popup) = sdl3::video::create_popup_window(
                                parent, x, y, width, height, flags,
                            ) else {
                                crate::window::trace(format_args!(
                                    "the window buttons' popup could not be made: {}",
                                    sdl3::error()
                                ));
                                continue;
                            };
                            Some((popup, sdl3::video::window_id(popup)))
                        }
                    };
                    entry.insert(Overlay {
                        parent: sdl,
                        popup,
                        rect,
                        parent_size: sdl3::video::window_size(parent),
                        generation: match popup {
                            Some(_) => 0,
                            None => pixels.generation,
                        },
                    })
                }
            };
            let moved = overlay.rect != rect;
            overlay.rect = rect;
            let Some((popup, _)) = overlay.popup else {
                if moved || overlay.generation != pixels.generation {
                    overlay.generation = pixels.generation;
                    if !show_in_subsurface(sdl as sdl3::Window, rect, &bar) {
                        crate::window::trace(format_args!(
                            "the window buttons' subsurface could not be updated"
                        ));
                    }
                }
                continue;
            };
            let parent_size = sdl3::video::window_size(sdl as sdl3::Window);
            if moved {
                sdl3::video::set_window_size(popup, width, height);
            }
            if moved || overlay.parent_size != parent_size {
                overlay.parent_size = parent_size;
                sdl3::video::set_window_position(popup, x, y);
            }
            if overlay.generation != pixels.generation {
                overlay.generation = pixels.generation;
                paint_overlay(popup, &pixels);
            }
        }
    });
}

fn paint_overlay(popup: sdl3::Window, buttons: &Pixels) {
    sdl3::video::present_window(popup, |surface| {
        let rows = (surface.height.max(0) as usize).min(buttons.height as usize);
        let columns = (surface.width.max(0) as usize).min(buttons.width as usize);
        let length = surface.pitch as usize * surface.height.max(0) as usize;
        // SAFETY: SDL reported `pitch` bytes per row for `height` rows, and
        // the surface is locked for the duration of this call.
        let pixels = unsafe { std::slice::from_raw_parts_mut(surface.pixels, length) };
        pixels.fill(0);
        for row in 0..rows {
            let from = row * buttons.width as usize * 4;
            let to = row * surface.pitch as usize;
            pixels[to..to + columns * 4].copy_from_slice(&buttons.pixels[from..from + columns * 4]);
        }
        dump_popup("buttons", sdl3::video::window_id(popup), surface, pixels);
        rows > 0 && columns > 0
    });
}

/// Forget the popups an SDL window going away takes with it, as its parent
/// or as the popup itself; SDL destroys them.
fn forget_overlays_of(sdl: sdl3::Window) {
    forget_subsurface(sdl);
    OVERLAYS.with(|overlays| {
        overlays.borrow_mut().retain(|_, overlay| {
            overlay.parent != sdl as usize && overlay.popup.is_none_or(|(popup, _)| popup != sdl)
        })
    });
}

// Menu tracking.

/// One open menu panel.
struct Level {
    /// The items shown, retained, in panel order.
    items: Vec<Id>,
    /// The menu each item was read from, for its delegate.
    menu: Id,
    panel: Panel,
    layout: PanelLayout,
    popup: sdl3::Window,
    popup_id: u32,
}

struct Tracking {
    window: Id,
    row: Row,
    /// The bar title the menus hang from.
    title: usize,
    levels: Vec<Level>,
    /// The panel the arrow keys move in: the one the pointer was last in,
    /// or the one the keyboard last entered.
    focus: usize,
    /// The pop-up button these menus belong to, which is told what was
    /// chosen; zero for the menu bar's.
    chooser: usize,
}

/// `title` for menus that hang from no bar title.
const NO_TITLE: usize = usize::MAX;

/// Pop `menu` up at `(x, y)` points from `window`'s top left, as a pop-up
/// button does; choosing an item is reported to `chooser` through
/// [`crate::popup::chose`].
pub(crate) fn pop_up(window: Id, menu: Id, x: f32, y: f32, chooser: Id) {
    close_menus();
    // SAFETY: a window this crate made.
    let parent = unsafe { crate::window::sdl_window(window) };
    let items = crate::menu::prepare(menu);
    let Some(level) = make_level(parent, x, y, menu, items) else {
        return;
    };
    TRACKING.with(|t| {
        *t.borrow_mut() = Some(Tracking {
            window,
            row: Row::Titlebar,
            title: NO_TITLE,
            levels: vec![level],
            focus: 0,
            chooser: chooser as usize,
        })
    });
}

/// `+[NSMenu popUpContextMenu:withEvent:forView:]` and
/// `-[NSMenu popUpMenuPositioningItem:atLocation:inView:]`: `menu` opened at
/// `x`, `y` in `window`'s SDL coordinates, and the main loop run in the event
/// tracking mode until it closes, as AppKit returns only then. Whether an
/// item was chosen.
pub(crate) fn track_modally(window: Id, menu: Id, x: f32, y: f32) -> bool {
    pop_up(window, menu, x, y, std::ptr::null_mut());
    run_while_open(menu)
}

/// Run the main loop in the event tracking mode while `menu` is the open
/// top-level panel. Whether it closed by choosing an item.
pub(crate) fn run_while_open(menu: Id) -> bool {
    CHOSEN.set(false);
    let app = crate::application::shared();
    while TRACKING.with(|t| {
        t.borrow()
            .as_ref()
            .is_some_and(|t| t.levels[0].menu == menu)
    }) {
        // SAFETY: the shared application.
        unsafe { crate::application::turn(app, crate::application::EVENT_TRACKING_MODE) };
    }
    CHOSEN.get()
}

thread_local! {
    static TRACKING: RefCell<Option<Tracking>> = const { RefCell::new(None) };
    /// Whether the last menu closed by choosing an item, for
    /// [`track_modally`].
    static CHOSEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The innermost open menu's popup, for a script to drive.
pub(crate) fn menu_popup() -> Option<sdl3::Window> {
    TRACKING.with(|t| t.borrow().as_ref()?.levels.last().map(|level| level.popup))
}

/// Whether a menu of `window`'s chrome is open.
pub(crate) fn menu_open_over(window: Id) -> bool {
    !window.is_null() && tracking_window() == Some(window)
}

fn tracking_window() -> Option<Id> {
    TRACKING.with(|t| t.borrow().as_ref().map(|t| t.window))
}

fn tracking_title() -> Option<(Row, usize)> {
    TRACKING.with(|t| t.borrow().as_ref().map(|t| (t.row, t.title)))
}

fn tracking_popup(id: u32) -> bool {
    TRACKING.with(|t| {
        t.borrow()
            .as_ref()
            .is_some_and(|t| t.levels.iter().any(|level| level.popup_id == id))
    })
}

/// Open the menu under a bar title, closing whichever was open.
fn open_menu(window: Id, row: Row, title: usize) {
    close_menus();
    let titles = menu_titles();
    let Some((item, _)) = titles.get(title) else {
        return;
    };
    let submenu = crate::menu::submenu_of(*item);
    if submenu.is_null() {
        return;
    }
    let Some(anchor) = part_rect(window, row, Part::Menu(title)) else {
        return;
    };
    let items = crate::menu::prepare(submenu);
    begin(window, row, title, anchor, submenu, items);
}

/// Open the chevron's panel: the bar titles that did not fit, each leading to
/// its menu.
fn open_overflow(window: Id, row: Row, first: usize) {
    close_menus();
    let main = crate::menu::main_menu();
    let Some(anchor) = part_rect(window, row, Part::Overflow(first)) else {
        return;
    };
    let items: Vec<Id> = crate::menu::shown_items(main)
        .into_iter()
        .skip(first)
        .collect();
    begin(window, row, first, anchor, main, items);
}

fn begin(window: Id, row: Row, title: usize, anchor: Rect, menu: Id, items: Vec<Id>) {
    // SAFETY: a window this crate made.
    let parent = unsafe { crate::window::sdl_window(window) };
    let Some(level) = make_level(parent, anchor.x, anchor.bottom(), menu, items) else {
        return;
    };
    TRACKING.with(|t| {
        *t.borrow_mut() = Some(Tracking {
            window,
            row,
            title,
            levels: vec![level],
            focus: 0,
            chooser: 0,
        })
    });
}

/// Build a panel for `items` and show it in a popup of `parent` at the given
/// offset.
fn make_level(parent: sdl3::Window, x: f32, y: f32, menu: Id, items: Vec<Id>) -> Option<Level> {
    if parent.is_null() {
        crate::menu::release_items(items);
        return None;
    }
    let panel = Panel {
        items: items.iter().map(|item| panel_item(*item)).collect(),
        highlighted: None,
    };
    let theme = theme();
    let layout = panel.layout(Rect::new(0.0, 0.0, 0.0, 0.0), theme);
    let flags = sdl3::video::flags::POPUP_MENU | sdl3::video::flags::HIGH_PIXEL_DENSITY;
    let Some(popup) = sdl3::video::create_popup_window(
        parent,
        x.round() as i32,
        y.round() as i32,
        layout.bounds.width.ceil() as i32,
        layout.bounds.height.ceil() as i32,
        flags,
    ) else {
        crate::window::trace(format_args!(
            "a menu's popup could not be made: {}",
            sdl3::error()
        ));
        crate::menu::release_items(items);
        return None;
    };
    crate::menu::will_open(menu);
    let level = Level {
        items,
        menu,
        panel,
        layout,
        popup,
        popup_id: sdl3::video::window_id(popup),
    };
    paint_level(&level);
    Some(level)
}

fn panel_item(item: Id) -> Item {
    if crate::menu::is_separator(item) {
        return Item::separator();
    }
    let submenu = !crate::menu::submenu_of(item).is_null();
    // Validation first: a validator may retitle the item, as a window does
    // "Enter Full Screen".
    let enabled = crate::menu::is_item_enabled(item);
    Item {
        title: crate::menu::display_title(item),
        shortcut: crate::menu::shortcut_label(item),
        enabled,
        state: match crate::menu::state_of(item) {
            1 => chrome::menu::State::On,
            -1 => chrome::menu::State::Mixed,
            _ => chrome::menu::State::Off,
        },
        submenu,
        separator: false,
        indent: crate::menu::indentation(item).min(15) as u8,
    }
}

fn paint_level(level: &Level) {
    let theme = theme();
    let Some((width, _)) = sdl3::video::window_size(level.popup) else {
        return;
    };
    sdl3::video::present_window(level.popup, |surface| {
        let scale = match width > 0 {
            true => surface.width as f32 / width as f32,
            false => 1.0,
        };
        let length = surface.pitch as usize * surface.height as usize;
        // SAFETY: SDL reported `pitch` bytes per row for `height` rows, and
        // the surface is locked for the duration of this call.
        let pixels = unsafe { std::slice::from_raw_parts_mut(surface.pixels, length) };
        let mut canvas = Canvas::new(
            pixels,
            surface.width as usize,
            surface.height as usize,
            surface.pitch as usize,
            scale,
        );
        level.panel.paint(&mut canvas, &level.layout, theme);
        dump_popup("menu", level.popup_id, surface, pixels);
        true
    });
}

/// Repaint the open menus, after the theme changed under them.
fn repaint_menus() {
    TRACKING.with(|tracking| {
        if let Some(tracking) = tracking.borrow().as_ref() {
            tracking.levels.iter().for_each(paint_level);
        }
    });
}

/// `ROSEMARY_STORE_OUT=DIR` writes each menu panel and full-screen reveal as
/// it is painted, beside the window stores, for a session with no screen to
/// look at.
fn dump_popup(kind: &str, id: u32, surface: &sdl3::video::Presentation, pixels: &[u8]) {
    let Some(directory) = std::env::var_os("ROSEMARY_STORE_OUT") else {
        return;
    };
    let (width, height) = (surface.width as usize, surface.height as usize);
    let mut out = format!("P6\n{width} {height}\n255\n").into_bytes();
    for row in 0..height {
        let start = row * surface.pitch as usize;
        for texel in pixels[start..start + width * 4].as_chunks::<4>().0 {
            out.extend_from_slice(&[texel[2], texel[1], texel[0]]);
        }
    }
    let _ = std::fs::write(
        std::path::Path::new(&directory).join(format!("{kind}-{id}.ppm")),
        out,
    );
}

/// Tear down every open panel, telling each menu's delegate.
pub(crate) fn close_menus() {
    let Some(tracking) = TRACKING.with(|t| t.borrow_mut().take()) else {
        return;
    };
    for level in tracking.levels.into_iter().rev() {
        close_level(level);
    }
}

/// `-[NSMenu cancelTracking]`: end all tracking if `menu` is one of the
/// panels open.
pub(crate) fn cancel_tracking(menu: Id) {
    let open = TRACKING.with(|t| {
        t.borrow()
            .as_ref()
            .is_some_and(|t| t.levels.iter().any(|level| level.menu == menu))
    });
    if open {
        close_menus();
    }
}

fn close_level(level: Level) {
    sdl3::video::destroy_window(level.popup);
    crate::menu::did_close(level.menu);
    crate::menu::release_items(level.items);
}

/// Close every panel deeper than `depth`.
fn truncate_levels(depth: usize) {
    let closed: Vec<Level> = TRACKING.with(|t| {
        t.borrow_mut()
            .as_mut()
            .map(|t| {
                t.focus = t.focus.min(depth.saturating_sub(1));
                t.levels.split_off(depth.min(t.levels.len()))
            })
            .unwrap_or_default()
    });
    for level in closed.into_iter().rev() {
        close_level(level);
    }
}

/// Change the highlighted row of the panel at `depth`, and open or close the
/// submenu that goes with it.
fn highlight(depth: usize, row: Option<usize>) {
    let changed = TRACKING.with(|t| {
        let mut t = t.borrow_mut();
        let level = t.as_mut()?.levels.get_mut(depth)?;
        if level.panel.highlighted == row {
            return Some(false);
        }
        level.panel.highlighted = row;
        paint_level(level);
        Some(true)
    });
    if changed != Some(true) {
        return;
    }
    truncate_levels(depth + 1);
    let Some(row) = row else {
        return;
    };
    // The highlighted row's submenu opens beside it.
    let child = TRACKING.with(|t| {
        let t = t.borrow();
        let level = t.as_ref()?.levels.get(depth)?;
        let item = *level.items.get(row)?;
        let submenu = crate::menu::submenu_of(item);
        (!submenu.is_null() && level.panel.selectable(row)).then(|| {
            let rect = level.layout.rows[row];
            let theme = theme();
            (
                level.popup,
                level.layout.bounds.width - 4.0,
                rect.y - theme.panel_padding,
                submenu,
            )
        })
    });
    let Some((parent, x, y, submenu)) = child else {
        return;
    };
    let items = crate::menu::prepare(submenu);
    if let Some(level) = make_level(parent, x, y, submenu, items) {
        TRACKING.with(|t| {
            if let Some(t) = t.borrow_mut().as_mut() {
                t.levels.push(level);
            }
        });
    }
}

fn level_of_popup(id: u32) -> Option<usize> {
    TRACKING.with(|t| {
        t.borrow()
            .as_ref()?
            .levels
            .iter()
            .position(|level| level.popup_id == id)
    })
}

fn row_at(depth: usize, x: f32, y: f32) -> Option<usize> {
    TRACKING.with(|t| {
        let t = t.borrow();
        let level = t.as_ref()?.levels.get(depth)?;
        level.panel.hit(&level.layout, Point::new(x, y))
    })
}

fn tracking_motion(id: u32, x: f32, y: f32) {
    let Some(depth) = level_of_popup(id) else {
        return;
    };
    TRACKING.with(|t| {
        if let Some(t) = t.borrow_mut().as_mut() {
            t.focus = depth;
        }
    });
    let row = row_at(depth, x, y);
    // Leaving a panel for its submenu keeps the row that opened it lit.
    if row.is_none()
        && depth + 1 < TRACKING.with(|t| t.borrow().as_ref().map_or(0, |t| t.levels.len()))
    {
        return;
    }
    highlight(depth, row);
}

fn tracking_release(id: u32, x: f32, y: f32) {
    let Some(depth) = level_of_popup(id) else {
        return;
    };
    if let Some(row) = row_at(depth, x, y) {
        choose(depth, row);
    }
}

/// Choose the item at `row` of the panel at `depth`, if it can be chosen.
fn choose(depth: usize, row: usize) {
    let chosen = TRACKING.with(|t| {
        let t = t.borrow();
        let t = t.as_ref()?;
        let level = t.levels.get(depth)?;
        let item = *level.items.get(row)?;
        (level.panel.selectable(row) && crate::menu::submenu_of(item).is_null())
            .then(|| (objc::arc::retain(item), objc::arc::retain(t.chooser as Id)))
    });
    let Some((item, chooser)) = chosen else {
        return;
    };
    CHOSEN.set(true);
    // Closed before the action runs: an action may run a modal loop, which
    // pumps events, and the menu must not be open underneath it.
    close_menus();
    match chooser.is_null() {
        true => crate::menu::perform(item),
        false => crate::popup::chose(chooser, item),
    }
    objc::arc::release(chooser);
    objc::arc::release(item);
}

fn choose_highlighted() {
    let highlighted = TRACKING.with(|t| {
        let t = t.borrow();
        let t = t.as_ref()?;
        Some((t.focus, t.levels.get(t.focus)?.panel.highlighted?))
    });
    if let Some((depth, row)) = highlighted {
        choose(depth, row);
    }
}

/// Move the focused panel's highlight by one row that can be highlighted.
fn move_highlight(step: isize) {
    let target = TRACKING.with(|t| {
        let t = t.borrow();
        let t = t.as_ref()?;
        let panel = &t.levels.get(t.focus)?.panel;
        let count = panel.items.len() as isize;
        if count == 0 {
            return None;
        }
        let start = panel
            .highlighted
            .map_or(if step > 0 { -1 } else { count }, |at| at as isize);
        (1..=count)
            .map(|n| (start + step * n).rem_euclid(count) as usize)
            .find(|at| panel.selectable(*at) || panel.items[*at].submenu)
            .map(|at| (t.focus, at))
    });
    if let Some((depth, row)) = target {
        highlight(depth, Some(row));
    }
}

/// Right arrow: into the open submenu, or on to the next bar title.
fn enter_or_next(step: isize) {
    let child = TRACKING.with(|t| {
        let mut t = t.borrow_mut();
        let t = t.as_mut()?;
        (t.focus + 1 < t.levels.len()).then(|| {
            t.focus += 1;
            t.focus
        })
    });
    match child {
        Some(depth) => highlight_first(depth),
        None => next_title(step),
    }
}

/// Left arrow: out of a submenu, or back to the previous bar title.
fn leave_or_next(step: isize) {
    let focus = TRACKING.with(|t| t.borrow().as_ref().map_or(0, |t| t.focus));
    match focus > 0 {
        true => truncate_levels(focus),
        false => next_title(step),
    }
}

fn highlight_first(depth: usize) {
    let row = TRACKING.with(|t| {
        let t = t.borrow();
        let panel = &t.as_ref()?.levels.get(depth)?.panel;
        (0..panel.items.len()).find(|at| panel.selectable(*at) || panel.items[*at].submenu)
    });
    if row.is_some() {
        highlight(depth, row);
    }
}

/// Open the bar title `step` along from the open one.
fn next_title(step: isize) {
    let Some((window, (row, title))) = tracking_window().zip(tracking_title()) else {
        return;
    };
    if title == NO_TITLE {
        return;
    }
    let count = with_chromes(|chromes| {
        let chrome = chromes.get(&(window as usize))?;
        let layout = match row {
            Row::Titlebar => &chrome.titlebar_layout,
            Row::Strip => &chrome.strip_layout,
        };
        Some(
            layout
                .parts
                .iter()
                .filter(|(part, _)| matches!(part, Part::Menu(_)))
                .count(),
        )
    });
    let Some(count) = count.filter(|count| *count > 0) else {
        return;
    };
    let next = (title as isize + step).rem_euclid(count as isize) as usize;
    open_menu(window, row, next);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassigning_the_main_menu_preserves_tracking_until_the_menu_changes() {
        crate::bootstrap();
        let app_class = objc::class::lookup(c"NSApplication").expect("NSApplication");
        let menu_class = objc::class::lookup(c"NSMenu").expect("NSMenu");
        let app = objc::object::create_instance(app_class, 0);
        let first = objc::object::create_instance(menu_class, 0);
        let second = objc::object::create_instance(menu_class, 0);
        let selector = objc::sel::get("setMainMenu:");
        // SAFETY: -setMainMenu: is void (id, SEL, id) on NSApplication
        let set_main_menu: unsafe extern "C" fn(Id, objc::sel::Sel, Id) =
            unsafe { std::mem::transmute(objc::msg::entry()) };
        // SAFETY: The receiver is an application and both menus are live
        unsafe {
            set_main_menu(app, selector, first);
            // An empty tracking session observes teardown without an SDL surface
            TRACKING.with(|tracking| {
                assert!(tracking.borrow().is_none());
                *tracking.borrow_mut() = Some(Tracking {
                    window: std::ptr::null_mut(),
                    row: Row::Titlebar,
                    title: NO_TITLE,
                    levels: Vec::new(),
                    focus: 0,
                    chooser: 0,
                });
            });
            set_main_menu(app, selector, first);
            assert!(
                TRACKING.with(|tracking| tracking.borrow().is_some()),
                "reassigning the same menu must preserve tracking"
            );
            set_main_menu(app, selector, second);
            assert!(
                TRACKING.with(|tracking| tracking.borrow().is_none()),
                "replacing the menu must end tracking"
            );
            set_main_menu(app, selector, std::ptr::null_mut());
        }
        objc::arc::release(first);
        objc::arc::release(second);
        objc::arc::release(app);
    }

    #[test]
    fn client_decorations_are_the_default() {
        let config = Config::parse(None, None);
        assert_eq!(config.decorations, Decorations::Client);
        assert_eq!(config.menu, MenuPlacement::Titlebar);
    }

    #[test]
    fn the_global_menu_is_the_default_with_the_window_menus_as_fallback() {
        assert!(Config::parse(None, None).global);
        let config = Config::parse(Some("server"), Some("global"));
        assert!(config.global);
        assert_eq!(config.menu, MenuPlacement::Strip);
        for menu in ["titlebar", "strip", "none"] {
            assert!(!Config::parse(None, Some(menu)).global, "{menu}");
        }
    }

    #[test]
    fn the_desktop_menu_bar_takes_the_menus_only_in_global_mode() {
        let global = Config::parse(Some("server"), None);
        assert_eq!(global.placement(true), MenuPlacement::Hidden);
        assert_eq!(global.placement(false), MenuPlacement::Strip);
        let strip = Config::parse(Some("server"), Some("strip"));
        assert_eq!(strip.placement(true), MenuPlacement::Strip);
    }

    #[test]
    fn server_decorations_put_the_menus_in_a_strip() {
        let config = Config::parse(Some("server"), None);
        assert_eq!(config.menu, MenuPlacement::Strip);
        // The titlebar is the host's, so there is nowhere else to put them.
        let config = Config::parse(Some("server"), Some("titlebar"));
        assert_eq!(config.menu, MenuPlacement::Strip);
        let config = Config::parse(Some("Server"), Some("none"));
        assert_eq!(config.menu, MenuPlacement::Hidden);
    }

    #[test]
    fn an_unknown_value_is_the_default() {
        let config = Config::parse(Some("sideways"), Some("everywhere"));
        assert_eq!(config, Config::parse(None, None));
    }

    #[test]
    fn the_inset_is_the_rows_a_window_draws() {
        let theme = theme();
        let client = Config::parse(None, None);
        let titlebar = f64::from(theme.titlebar_height);
        let strip = f64::from(theme.strip_height);
        assert_eq!(inset_for(client, true, false, false, false), titlebar);
        assert_eq!(inset_for(client, false, false, false, false), 0.0);
        assert_eq!(
            inset_for(client, true, false, true, false),
            0.0,
            "full screen"
        );

        let client_strip = Config::parse(None, Some("strip"));
        assert_eq!(
            inset_for(client_strip, true, false, false, false),
            titlebar + strip
        );
        // A panel has no menu bar of its own.
        assert_eq!(inset_for(client_strip, true, true, false, false), titlebar);

        let server = Config::parse(Some("server"), None);
        assert_eq!(inset_for(server, true, false, false, false), strip);
        assert_eq!(inset_for(server, true, true, false, false), 0.0);
        let server_bare = Config::parse(Some("server"), Some("none"));
        assert_eq!(inset_for(server_bare, true, false, false, false), 0.0);
    }

    /// A full-size content window's content runs under its titlebar, so
    /// only a menu strip is above it, and its menus go there rather than
    /// over the content.
    #[test]
    fn a_full_size_content_window_is_inset_only_by_the_strip() {
        let strip = f64::from(theme().strip_height);
        let client = Config::parse(None, Some("titlebar"));
        assert_eq!(inset_for(client, true, false, false, true), strip);
        assert_eq!(inset_for(client, true, true, false, true), 0.0, "panel");
        assert_eq!(
            inset_for(client, true, false, true, true),
            0.0,
            "full screen"
        );
        let none = Config::parse(None, Some("none"));
        assert_eq!(inset_for(none, true, false, false, true), 0.0);
        let titlebar = f64::from(theme().titlebar_height);
        assert_eq!(overlaid_titlebar_height(client, true, false), titlebar);
        let server = Config::parse(Some("server"), Some("titlebar"));
        assert_eq!(overlaid_titlebar_height(server, true, false), 0.0);
    }

    /// A full-size content window's reveal is a standard titlebar, not the
    /// guest's buttons overlaid where its frame view moved them.
    #[test]
    fn a_full_size_content_windows_reveal_draws_a_standard_titlebar() {
        let client = Config::parse(None, Some("titlebar"));
        let mut facts = Facts {
            titled: true,
            closable: true,
            fullscreen: true,
            shown: true,
            titlebar_color: Some([0, 0, 0, 0]),
            full_size: true,
            ..Facts::default()
        };
        reveal_facts(&mut facts);
        assert!(!overlays_buttons(client, &facts));
        let (titlebar, _) = rows(client, &facts);
        assert_eq!(titlebar, theme().titlebar_height);
        assert_eq!(facts.titlebar_color, None);
    }

    /// The reveal slides in and out over `REVEAL_SECONDS`, may turn back
    /// part of the way, and shows at least a row while it moves.
    #[test]
    fn the_full_screen_reveal_slides_in_and_out() {
        let quarter = REVEAL_SECONDS / 4.0;
        let mut progress = 0.0;
        for _ in 0..2 {
            progress = advance(progress, true, quarter);
        }
        assert_eq!(progress, 0.5);
        assert_eq!(visible_height(progress, 28.0), 14);
        progress = advance(progress, false, quarter);
        assert_eq!(progress, 0.25);
        assert_eq!(advance(progress, false, REVEAL_SECONDS), 0.0);
        assert_eq!(advance(progress, true, REVEAL_SECONDS * 2.0), 1.0);

        assert_eq!(visible_height(0.01, 28.0), 1, "a sliver while moving");
        assert_eq!(visible_height(1.0, 28.0), 28);
        // Eased: slow to start, so less than a linear slide.
        assert!(visible_height(0.25, 28.0) < 7);
    }

    #[test]
    fn the_hit_test_drags_from_the_titlebar_and_resizes_from_the_edges() {
        use sdl3::video::HitTestResult as R;
        let key = 0x5eed_usize;
        HIT_MAPS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(
                key,
                HitMap {
                    width: 400.0,
                    height: 300.0,
                    drag_bottom: 28.0,
                    controls: vec![Rect::new(8.0, 8.0, 12.0, 12.0)],
                    resizable: true,
                    surface: 0,
                },
            );
        let at = |x, y| {
            let point = sdl3::video::Point { x, y };
            // SAFETY: a live point; the window is only used as a key and to
            // read flags, which SDL answers as zero for one it does not know.
            unsafe { hit_test(key as sdl3::Window, &point, std::ptr::null_mut()) }
        };
        assert_eq!(at(200, 14), R::Draggable);
        assert_eq!(at(12, 12), R::Normal, "a window button is a control");
        assert_eq!(at(200, 100), R::Normal, "the content is the guest's");
        assert_eq!(at(0, 150), R::ResizeLeft);
        assert_eq!(at(399, 299), R::ResizeBottomRight);
        assert_eq!(at(200, 1), R::ResizeTop);
        HIT_MAPS.lock().unwrap().as_mut().unwrap().remove(&key);
    }
}
