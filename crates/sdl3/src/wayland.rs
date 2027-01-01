//! Left-button presses on SDL's Wayland surfaces, seen through a `wl_pointer`
//! of this crate's own.
//!
//! A press in a region SDL's hit test calls draggable goes straight to the
//! compositor as an interactive move, and SDL reports nothing of it - so a
//! double click on a client-side titlebar would never be seen. Every
//! `wl_pointer` of a seat gets the seat's events, so a second one on SDL's
//! display sees the presses SDL keeps to itself. Its events arrive on the
//! display's default queue, which SDL dispatches while pumping events.
//!
//! The same pointers say which surface the pointer is over and where, and can
//! be warped through a momentary pointer lock (see [`warp_through_lock`]).

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::{Mutex, OnceLock};

/// What a pointer did that SDL may not report.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PointerEvent {
    /// The left button went down.
    Press {
        /// The `wl_surface` it landed on.
        surface: usize,
        /// Surface-local, which is SDL's window coordinates.
        x: f32,
        y: f32,
        /// The compositor's timestamp, in milliseconds.
        time: u32,
    },
    /// The left button came up over one of the client's surfaces. A
    /// compositor moving a window keeps this to itself.
    Release,
    /// The pointer came onto `surface`, which is also how a compositor hands
    /// the pointer back after moving a window.
    Enter { surface: usize },
}

#[allow(non_snake_case)]
struct Client {
    wl_proxy_marshal_flags:
        unsafe extern "C" fn(*mut c_void, u32, *const c_void, u32, u32, ...) -> *mut c_void,
    wl_proxy_add_listener: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) -> c_int,
    wl_proxy_get_version: unsafe extern "C" fn(*mut c_void) -> u32,
    wl_proxy_create_wrapper: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    wl_proxy_wrapper_destroy: unsafe extern "C" fn(*mut c_void),
    wl_proxy_set_queue: unsafe extern "C" fn(*mut c_void, *mut c_void),
    wl_proxy_destroy: unsafe extern "C" fn(*mut c_void),
    wl_display_create_queue: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    wl_display_roundtrip_queue: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    wl_registry_interface: *const c_void,
    wl_seat_interface: *const c_void,
    wl_pointer_interface: *const c_void,
    wl_compositor_interface: *const c_void,
    wl_region_interface: *const c_void,
}

/// `struct wl_message`.
#[repr(C)]
struct Message {
    name: *const c_char,
    signature: *const c_char,
    types: *const *const Interface,
}

/// `struct wl_interface`.
#[repr(C)]
struct Interface {
    name: *const c_char,
    version: c_int,
    method_count: c_int,
    methods: *const Message,
    event_count: c_int,
    events: *const Message,
}

#[repr(transparent)]
struct Types<const N: usize>([*const Interface; N]);

// SAFETY: immutable descriptions pointing only at other statics, the shape
// wayland-scanner emits as plain C globals.
unsafe impl Sync for Message {}
unsafe impl Sync for Interface {}
unsafe impl<const N: usize> Sync for Types<N> {}

const NO_TYPES: *const *const Interface = std::ptr::null();

/// `zwp_pointer_constraints_v1`. SDL builds its copy with hidden visibility.
/// Object arguments are untyped: libwayland reads a request's types only to
/// name a new object in `WAYLAND_DEBUG` output.
static POINTER_CONSTRAINTS_INTERFACE: Interface = Interface {
    name: c"zwp_pointer_constraints_v1".as_ptr(),
    version: 1,
    method_count: 3,
    methods: (&raw const POINTER_CONSTRAINTS_REQUESTS).cast(),
    event_count: 0,
    events: std::ptr::null(),
};
static POINTER_CONSTRAINTS_REQUESTS: [Message; 3] = [
    Message {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NO_TYPES,
    },
    Message {
        name: c"lock_pointer".as_ptr(),
        signature: c"noo?ou".as_ptr(),
        types: (&raw const LOCK_POINTER_TYPES).cast(),
    },
    Message {
        name: c"confine_pointer".as_ptr(),
        signature: c"noo?ou".as_ptr(),
        types: (&raw const UNTYPED_FIVE).cast(),
    },
];
static LOCK_POINTER_TYPES: Types<5> = Types([
    &raw const LOCKED_POINTER_INTERFACE,
    std::ptr::null(),
    std::ptr::null(),
    std::ptr::null(),
    std::ptr::null(),
]);
static UNTYPED_FIVE: Types<5> = Types([std::ptr::null(); 5]);

/// `zwp_locked_pointer_v1`. Its events are described so libwayland can
/// discard the ones that arrive after the proxy is gone.
static LOCKED_POINTER_INTERFACE: Interface = Interface {
    name: c"zwp_locked_pointer_v1".as_ptr(),
    version: 1,
    method_count: 3,
    methods: (&raw const LOCKED_POINTER_REQUESTS).cast(),
    event_count: 2,
    events: (&raw const LOCKED_POINTER_EVENTS).cast(),
};
static LOCKED_POINTER_REQUESTS: [Message; 3] = [
    Message {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NO_TYPES,
    },
    Message {
        name: c"set_cursor_position_hint".as_ptr(),
        signature: c"ff".as_ptr(),
        types: (&raw const UNTYPED_PAIR).cast(),
    },
    Message {
        name: c"set_region".as_ptr(),
        signature: c"?o".as_ptr(),
        types: (&raw const UNTYPED_PAIR).cast(),
    },
];
static LOCKED_POINTER_EVENTS: [Message; 2] = [
    Message {
        name: c"locked".as_ptr(),
        signature: c"".as_ptr(),
        types: NO_TYPES,
    },
    Message {
        name: c"unlocked".as_ptr(),
        signature: c"".as_ptr(),
        types: NO_TYPES,
    },
];
static UNTYPED_PAIR: Types<2> = Types([std::ptr::null(); 2]);

/// `org_kde_kwin_appmenu_manager`, KWin's way for a surface to name the
/// dbusmenu object that holds its window's menus.
static APPMENU_MANAGER_INTERFACE: Interface = Interface {
    name: c"org_kde_kwin_appmenu_manager".as_ptr(),
    version: 2,
    method_count: 2,
    methods: (&raw const APPMENU_MANAGER_REQUESTS).cast(),
    event_count: 0,
    events: std::ptr::null(),
};
static APPMENU_MANAGER_REQUESTS: [Message; 2] = [
    Message {
        name: c"create".as_ptr(),
        signature: c"no".as_ptr(),
        types: (&raw const APPMENU_CREATE_TYPES).cast(),
    },
    Message {
        name: c"release".as_ptr(),
        signature: c"2".as_ptr(),
        types: NO_TYPES,
    },
];
static APPMENU_CREATE_TYPES: Types<2> = Types([&raw const APPMENU_INTERFACE, std::ptr::null()]);

/// `org_kde_kwin_appmenu`.
static APPMENU_INTERFACE: Interface = Interface {
    name: c"org_kde_kwin_appmenu".as_ptr(),
    version: 2,
    method_count: 2,
    methods: (&raw const APPMENU_REQUESTS).cast(),
    event_count: 0,
    events: std::ptr::null(),
};
static APPMENU_REQUESTS: [Message; 2] = [
    Message {
        name: c"set_address".as_ptr(),
        signature: c"ss".as_ptr(),
        types: (&raw const UNTYPED_PAIR).cast(),
    },
    Message {
        name: c"release".as_ptr(),
        signature: c"".as_ptr(),
        types: NO_TYPES,
    },
];

/// `xdg_toplevel_tag_manager_v1`, a name for a toplevel that the compositor can
/// repeat to others.
static TOPLEVEL_TAG_MANAGER_INTERFACE: Interface = Interface {
    name: c"xdg_toplevel_tag_manager_v1".as_ptr(),
    version: 1,
    method_count: 3,
    methods: (&raw const TOPLEVEL_TAG_MANAGER_REQUESTS).cast(),
    event_count: 0,
    events: std::ptr::null(),
};
static TOPLEVEL_TAG_MANAGER_REQUESTS: [Message; 3] = [
    Message {
        name: c"destroy".as_ptr(),
        signature: c"".as_ptr(),
        types: NO_TYPES,
    },
    Message {
        name: c"set_toplevel_tag".as_ptr(),
        signature: c"os".as_ptr(),
        types: (&raw const UNTYPED_PAIR).cast(),
    },
    Message {
        name: c"set_toplevel_description".as_ptr(),
        signature: c"os".as_ptr(),
        types: (&raw const UNTYPED_PAIR).cast(),
    },
];

// SAFETY: function pointers and pointers to libwayland's static interface
// descriptions.
unsafe impl Send for Client {}
unsafe impl Sync for Client {}

fn client() -> Option<&'static Client> {
    static CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            // SAFETY: a NUL-terminated soname. SDL has it loaded already when
            // it runs on Wayland; never closed, as with every other `dlopen`
            // in this crate.
            let handle = unsafe {
                libc::dlopen(
                    c"libwayland-client.so.0".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_GLOBAL,
                )
            };
            if handle.is_null() {
                return None;
            }
            let symbol = |name: &CStr| {
                // SAFETY: a handle from `dlopen` and a NUL-terminated name.
                let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
                (!found.is_null()).then_some(found)
            };
            // SAFETY: each is the prototype wayland-client.h declares.
            unsafe {
                Some(Client {
                    wl_proxy_marshal_flags: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(
                            *mut c_void,
                            u32,
                            *const c_void,
                            u32,
                            u32,
                            ...
                        ) -> *mut c_void,
                    >(symbol(
                        c"wl_proxy_marshal_flags",
                    )?),
                    wl_proxy_add_listener: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) -> c_int,
                    >(symbol(c"wl_proxy_add_listener")?),
                    wl_proxy_get_version: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void) -> u32,
                    >(symbol(c"wl_proxy_get_version")?),
                    wl_proxy_create_wrapper: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void) -> *mut c_void,
                    >(symbol(
                        c"wl_proxy_create_wrapper",
                    )?),
                    wl_proxy_wrapper_destroy: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void),
                    >(symbol(
                        c"wl_proxy_wrapper_destroy",
                    )?),
                    wl_proxy_set_queue: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void, *mut c_void),
                    >(symbol(c"wl_proxy_set_queue")?),
                    wl_proxy_destroy: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void),
                    >(symbol(c"wl_proxy_destroy")?),
                    wl_display_create_queue: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void) -> *mut c_void,
                    >(symbol(
                        c"wl_display_create_queue",
                    )?),
                    wl_display_roundtrip_queue: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
                    >(symbol(
                        c"wl_display_roundtrip_queue",
                    )?),
                    wl_registry_interface: symbol(c"wl_registry_interface")?,
                    wl_seat_interface: symbol(c"wl_seat_interface")?,
                    wl_pointer_interface: symbol(c"wl_pointer_interface")?,
                    wl_compositor_interface: symbol(c"wl_compositor_interface")?,
                    wl_region_interface: symbol(c"wl_region_interface")?,
                })
            }
        })
        .as_ref()
}

const WL_DISPLAY_GET_REGISTRY: u32 = 1;
const WL_REGISTRY_BIND: u32 = 0;
const WL_SEAT_GET_POINTER: u32 = 0;
const WL_COMPOSITOR_CREATE_REGION: u32 = 1;
const WL_REGION_DESTROY: u32 = 0;
const WL_REGION_ADD: u32 = 1;
const WL_SURFACE_SET_INPUT_REGION: u32 = 5;
const WL_SURFACE_COMMIT: u32 = 6;
const WL_MARSHAL_FLAG_DESTROY: u32 = 1;
const ORG_KDE_KWIN_APPMENU_MANAGER_CREATE: u32 = 0;
const ORG_KDE_KWIN_APPMENU_SET_ADDRESS: u32 = 0;
const ORG_KDE_KWIN_APPMENU_RELEASE: u32 = 1;
const XDG_TOPLEVEL_TAG_MANAGER_V1_SET_TOPLEVEL_TAG: u32 = 1;
const ZWP_POINTER_CONSTRAINTS_V1_LOCK_POINTER: u32 = 1;
const ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_ONESHOT: u32 = 1;
const ZWP_LOCKED_POINTER_V1_DESTROY: u32 = 0;
const ZWP_LOCKED_POINTER_V1_SET_CURSOR_POSITION_HINT: u32 = 1;
const WL_SEAT_CAPABILITY_POINTER: u32 = 1;
const BTN_LEFT: u32 = 0x110;
const PRESSED: u32 = 1;

#[derive(Default)]
struct State {
    /// The surface each of this crate's pointers is over, by pointer.
    focus: Vec<(usize, usize, f32, f32)>,
    /// Seats already given a pointer.
    seats: Vec<usize>,
    /// The display's `zwp_pointer_constraints_v1`, once bound.
    constraints: usize,
    /// The display's `wl_compositor`, once bound.
    compositor: usize,
    /// Surfaces a pointer came onto since [`take_entered`] last asked.
    entered: Vec<usize>,
    events: Vec<PointerEvent>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(State::default))
}

/// Start watching `display`'s pointers. Only the first display is watched:
/// SDL has one.
pub fn watch(display: *mut c_void) {
    static WATCHED: OnceLock<()> = OnceLock::new();
    if display.is_null() || WATCHED.get().is_some() {
        return;
    }
    WATCHED.get_or_init(|| ());
    let Some(client) = client() else {
        return;
    };
    // SAFETY: SDL's live display; `wl_display_get_registry` spelled as the
    // header's inline wrapper spells it.
    unsafe {
        let registry = (client.wl_proxy_marshal_flags)(
            display,
            WL_DISPLAY_GET_REGISTRY,
            client.wl_registry_interface,
            (client.wl_proxy_get_version)(display),
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if registry.is_null() {
            return;
        }
        (client.wl_proxy_add_listener)(
            registry,
            (&raw const REGISTRY_LISTENER).cast(),
            std::ptr::null_mut(),
        );
    }
}

/// The surfaces a pointer came onto since the last call, each once.
///
/// Apart from [`take_events`], which belongs to the titlebar. SDL reports no
/// entry of its own for a relative-mode window it still counts as the mouse
/// focus.
pub fn take_entered() -> Vec<usize> {
    with_state(|state| std::mem::take(&mut state.entered))
}

/// Where a pointer is on `surface`, surface-local, or `None` when none is
/// over it. A locked pointer stays where it was locked, and so does this.
pub fn pointer_at(surface: *mut c_void) -> Option<(f32, f32)> {
    with_state(|state| {
        state
            .focus
            .iter()
            .find(|focus| focus.1 == surface as usize)
            .map(|focus| (focus.2, focus.3))
    })
}

/// Whether the compositor offers `zwp_pointer_constraints_v1`.
pub fn has_pointer_constraints() -> bool {
    with_state(|state| state.constraints != 0)
}

/// Commit pending state on a live SDL surface, ordered against presentation.
pub(crate) fn commit(surface: *mut c_void) {
    let Some(client) = client() else {
        return;
    };
    let _commits = crate::compositor::guard();
    // SAFETY: the caller owns the live surface and this is wl_surface.commit.
    unsafe {
        (client.wl_proxy_marshal_flags)(
            surface,
            WL_SURFACE_COMMIT,
            std::ptr::null(),
            (client.wl_proxy_get_version)(surface),
            0,
        );
    }
}

/// Take pointer input on `surface` only inside `rects`, surface-local: what
/// lands anywhere else goes to whatever the compositor has under it. Takes
/// effect at once rather than with the surface's next frame.
///
/// False until the display's `wl_compositor` is known, a turn of SDL's event
/// pump after the first window is made.
pub(crate) fn set_input_region(surface: *mut c_void, rects: &[crate::Rect]) -> bool {
    let Some(client) = client() else {
        return false;
    };
    let compositor = with_state(|state| state.compositor) as *mut c_void;
    if compositor.is_null() {
        return false;
    }
    let _commits = crate::compositor::guard();
    // SAFETY: the caller's live surface and this module's live compositor;
    // each request is spelled as the header's inline wrapper spells it.
    unsafe {
        let region = (client.wl_proxy_marshal_flags)(
            compositor,
            WL_COMPOSITOR_CREATE_REGION,
            client.wl_region_interface,
            (client.wl_proxy_get_version)(compositor),
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if region.is_null() {
            return false;
        }
        let version = (client.wl_proxy_get_version)(region);
        for rect in rects {
            (client.wl_proxy_marshal_flags)(
                region,
                WL_REGION_ADD,
                std::ptr::null(),
                version,
                0,
                rect.x,
                rect.y,
                rect.w,
                rect.h,
            );
        }
        (client.wl_proxy_marshal_flags)(
            surface,
            WL_SURFACE_SET_INPUT_REGION,
            std::ptr::null(),
            (client.wl_proxy_get_version)(surface),
            0,
            region,
        );
        // The surface keeps a copy.
        (client.wl_proxy_marshal_flags)(
            region,
            WL_REGION_DESTROY,
            std::ptr::null(),
            version,
            WL_MARSHAL_FLAG_DESTROY,
        );
    }
    commit(surface);
    true
}

/// Put the pointer at `(x, y)` on `surface`, surface-local, by locking it
/// with that position as the hint and unlocking it at once.
///
/// A compositor applies a lock's hint when an active lock goes, without the
/// policy it may hold `wp_pointer_warp_v1` to: mutter warps through that only
/// for a client clicked since the pointer entered it. SDL warps this way too,
/// but only when the compositor lacks `wp_pointer_warp_v1`.
///
/// The caller must have lifted every constraint SDL holds on `surface`: a
/// second one for the seat is a protocol error, which ends the connection.
/// False when none of this crate's pointers is over `surface` or the
/// compositor has no pointer constraints.
pub fn warp_through_lock(surface: *mut c_void, x: f32, y: f32) -> bool {
    let Some(client) = client() else {
        return false;
    };
    let (constraints, pointer) = with_state(|state| {
        let pointer = state
            .focus
            .iter()
            .find(|focus| focus.1 == surface as usize)
            .map(|focus| focus.0);
        (state.constraints, pointer)
    });
    let (Some(pointer), false) = (pointer, constraints == 0) else {
        return false;
    };
    let (constraints, pointer) = (constraints as Proxy, pointer as Proxy);
    // The hint is double-buffered surface state, applied by a commit.
    let _commits = crate::compositor::guard();
    // SAFETY: live proxies on SDL's display, with each request spelled as the
    // protocol's generated inline wrapper spells it.
    unsafe {
        let lock = (client.wl_proxy_marshal_flags)(
            constraints,
            ZWP_POINTER_CONSTRAINTS_V1_LOCK_POINTER,
            (&raw const LOCKED_POINTER_INTERFACE).cast(),
            (client.wl_proxy_get_version)(constraints),
            0,
            std::ptr::null_mut::<c_void>(),
            surface,
            pointer,
            std::ptr::null_mut::<c_void>(),
            ZWP_POINTER_CONSTRAINTS_V1_LIFETIME_ONESHOT,
        );
        if lock.is_null() {
            return false;
        }
        (client.wl_proxy_marshal_flags)(
            lock,
            ZWP_LOCKED_POINTER_V1_SET_CURSOR_POSITION_HINT,
            std::ptr::null(),
            (client.wl_proxy_get_version)(lock),
            0,
            to_fixed(x),
            to_fixed(y),
        );
        commit(surface);
        (client.wl_proxy_marshal_flags)(
            lock,
            ZWP_LOCKED_POINTER_V1_DESTROY,
            std::ptr::null(),
            (client.wl_proxy_get_version)(lock),
            WL_MARSHAL_FLAG_DESTROY,
        );
        // KWin applies the unlock, and with it the hint, on the next commit.
        // Without this one, that is the commit after the caller locks again
        // for SDL, and the hint is lost to the new lock.
        commit(surface);
    }
    // The compositor need not report the move, and a caller comparing
    // against the old position would warp again every time it asked.
    with_state(|state| {
        if let Some(focus) = state.focus.iter_mut().find(|f| f.0 == pointer as usize) {
            (focus.2, focus.3) = (x, y);
        }
    });
    true
}

/// The events seen since the last call, oldest first.
pub fn take_events() -> Vec<PointerEvent> {
    with_state(|state| std::mem::take(&mut state.events))
}

fn record(state: &mut State, event: PointerEvent) {
    // Only the latest few matter: a double click and what follows it.
    if state.events.len() >= 16 {
        state.events.remove(0);
    }
    state.events.push(event);
}

type Proxy = *mut c_void;

/// `wl_registry_listener`.
#[repr(C)]
struct RegistryListener {
    global: unsafe extern "C" fn(*mut c_void, Proxy, u32, *const c_char, u32),
    global_remove: unsafe extern "C" fn(*mut c_void, Proxy, u32),
}

/// `wl_seat_listener`, as far as version 1.
#[repr(C)]
struct SeatListener {
    capabilities: unsafe extern "C" fn(*mut c_void, Proxy, u32),
}

/// `wl_pointer_listener`, as far as version 1.
#[repr(C)]
struct PointerListener {
    enter: unsafe extern "C" fn(*mut c_void, Proxy, u32, Proxy, i32, i32),
    leave: unsafe extern "C" fn(*mut c_void, Proxy, u32, Proxy),
    motion: unsafe extern "C" fn(*mut c_void, Proxy, u32, i32, i32),
    button: unsafe extern "C" fn(*mut c_void, Proxy, u32, u32, u32, u32),
    axis: unsafe extern "C" fn(*mut c_void, Proxy, u32, u32, i32),
}

static REGISTRY_LISTENER: RegistryListener = RegistryListener {
    global,
    global_remove,
};
static SEAT_LISTENER: SeatListener = SeatListener { capabilities };
static POINTER_LISTENER: PointerListener = PointerListener {
    enter,
    leave,
    motion,
    button,
    axis,
};

unsafe extern "C" fn global(
    _data: *mut c_void,
    registry: *mut c_void,
    name: u32,
    interface: *const c_char,
    _version: u32,
) {
    let Some(client) = client() else {
        return;
    };
    if interface.is_null() {
        return;
    }
    // SAFETY: libwayland passes the interface's NUL-terminated name.
    let interface = unsafe { CStr::from_ptr(interface) };
    if interface == c"zwp_pointer_constraints_v1" {
        bind_pointer_constraints(client, registry, name);
        return;
    }
    if interface == c"wl_compositor" {
        bind_compositor(client, registry, name);
        return;
    }
    if interface != c"wl_seat" {
        return;
    }
    // Version 1 has every event this needs and the fewest to listen for.
    let version = 1u32;
    // SAFETY: `wl_registry_bind` as the header's inline wrapper spells it;
    // the interface's first field is its name.
    unsafe {
        let interface_name = *(client.wl_seat_interface as *const *const c_char);
        let seat = (client.wl_proxy_marshal_flags)(
            registry,
            WL_REGISTRY_BIND,
            client.wl_seat_interface,
            version,
            0,
            name,
            interface_name,
            version,
            std::ptr::null_mut::<c_void>(),
        );
        if !seat.is_null() {
            (client.wl_proxy_add_listener)(
                seat,
                (&raw const SEAT_LISTENER).cast(),
                std::ptr::null_mut(),
            );
        }
    }
}

fn bind_pointer_constraints(client: &Client, registry: Proxy, name: u32) {
    let version = 1u32;
    // SAFETY: `wl_registry_bind` as the header's inline wrapper spells it.
    let constraints = unsafe {
        (client.wl_proxy_marshal_flags)(
            registry,
            WL_REGISTRY_BIND,
            (&raw const POINTER_CONSTRAINTS_INTERFACE).cast(),
            version,
            0,
            name,
            POINTER_CONSTRAINTS_INTERFACE.name,
            version,
            std::ptr::null_mut::<c_void>(),
        )
    };
    if !constraints.is_null() {
        with_state(|state| state.constraints = constraints as usize);
    }
}

fn bind_compositor(client: &Client, registry: Proxy, name: u32) {
    // Regions are all this asks of it, and version 1 makes them.
    let version = 1u32;
    // SAFETY: `wl_registry_bind` as the header's inline wrapper spells it;
    // the interface's first field is its name.
    let compositor = unsafe {
        (client.wl_proxy_marshal_flags)(
            registry,
            WL_REGISTRY_BIND,
            client.wl_compositor_interface,
            version,
            0,
            name,
            *(client.wl_compositor_interface as *const *const c_char),
            version,
            std::ptr::null_mut::<c_void>(),
        )
    };
    if !compositor.is_null() {
        with_state(|state| state.compositor = compositor as usize);
    }
}

unsafe extern "C" fn global_remove(_data: *mut c_void, _registry: *mut c_void, _name: u32) {}

unsafe extern "C" fn capabilities(_data: *mut c_void, seat: *mut c_void, capabilities: u32) {
    let Some(client) = client() else {
        return;
    };
    // A seat that loses its pointer keeps the proxy, inert; one that gains it
    // back is not given a second.
    if capabilities & WL_SEAT_CAPABILITY_POINTER == 0
        || with_state(|state| {
            let known = state.seats.contains(&(seat as usize));
            state.seats.push(seat as usize);
            known
        })
    {
        return;
    }
    // SAFETY: `wl_seat_get_pointer` as the header's inline wrapper spells it.
    unsafe {
        let pointer = (client.wl_proxy_marshal_flags)(
            seat,
            WL_SEAT_GET_POINTER,
            client.wl_pointer_interface,
            (client.wl_proxy_get_version)(seat),
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if !pointer.is_null() {
            (client.wl_proxy_add_listener)(
                pointer,
                (&raw const POINTER_LISTENER).cast(),
                std::ptr::null_mut(),
            );
        }
    }
}

fn fixed(value: i32) -> f32 {
    value as f32 / 256.0
}

/// `wl_fixed_from_double`.
fn to_fixed(value: f32) -> i32 {
    (f64::from(value) * 256.0).round() as i32
}

fn set_focus(pointer: *mut c_void, surface: usize, x: f32, y: f32) {
    with_state(|state| {
        state.focus.retain(|(p, ..)| *p != pointer as usize);
        if surface != 0 {
            state.focus.push((pointer as usize, surface, x, y));
        }
    });
}

unsafe extern "C" fn enter(
    _data: *mut c_void,
    pointer: *mut c_void,
    _serial: u32,
    surface: *mut c_void,
    x: i32,
    y: i32,
) {
    set_focus(pointer, surface as usize, fixed(x), fixed(y));
    with_state(|state| {
        if !state.entered.contains(&(surface as usize)) {
            state.entered.push(surface as usize);
        }
        record(
            state,
            PointerEvent::Enter {
                surface: surface as usize,
            },
        )
    });
}

unsafe extern "C" fn leave(
    _data: *mut c_void,
    pointer: *mut c_void,
    _serial: u32,
    _surface: *mut c_void,
) {
    set_focus(pointer, 0, 0.0, 0.0);
}

unsafe extern "C" fn motion(_data: *mut c_void, pointer: *mut c_void, _time: u32, x: i32, y: i32) {
    with_state(|state| {
        if let Some(focus) = state.focus.iter_mut().find(|f| f.0 == pointer as usize) {
            (focus.2, focus.3) = (fixed(x), fixed(y));
        }
    });
}

unsafe extern "C" fn button(
    _data: *mut c_void,
    pointer: *mut c_void,
    _serial: u32,
    time: u32,
    button: u32,
    state: u32,
) {
    if button != BTN_LEFT {
        return;
    }
    let pressed = state == PRESSED;
    with_state(|state| {
        if !pressed {
            record(state, PointerEvent::Release);
            return;
        }
        if let Some(&(_, surface, x, y)) = state.focus.iter().find(|f| f.0 == pointer as usize) {
            record(
                state,
                PointerEvent::Press {
                    surface,
                    x,
                    y,
                    time,
                },
            );
        }
    });
}

unsafe extern "C" fn axis(
    _data: *mut c_void,
    _pointer: *mut c_void,
    _time: u32,
    _axis: u32,
    _value: i32,
) {
}

/// The display's `org_kde_kwin_appmenu_manager`, bound on first use; `None`
/// when the compositor has none.
pub fn appmenu_manager(display: *mut c_void) -> Option<usize> {
    static MANAGER: OnceLock<usize> = OnceLock::new();
    bound_manager(display, &APPMENU_MANAGER_INTERFACE, &MANAGER)
}

/// Name `toplevel`, an `xdg_toplevel`, to the compositor as `tag`.
pub fn set_toplevel_tag(display: *mut c_void, toplevel: *mut c_void, tag: &CStr) {
    static MANAGER: OnceLock<usize> = OnceLock::new();
    let manager = bound_manager(display, &TOPLEVEL_TAG_MANAGER_INTERFACE, &MANAGER);
    let (Some(client), Some(manager)) = (client(), manager) else {
        return;
    };
    let manager = manager as Proxy;
    // SAFETY: the bound manager and the caller's live toplevel, as the
    // protocol's generated inline wrapper spells the request.
    unsafe {
        (client.wl_proxy_marshal_flags)(
            manager,
            XDG_TOPLEVEL_TAG_MANAGER_V1_SET_TOPLEVEL_TAG,
            std::ptr::null(),
            (client.wl_proxy_get_version)(manager),
            0,
            toplevel,
            tag.as_ptr(),
        );
    }
}

/// The display's global of `interface`, bound into `bound` on first use.
///
/// Bound through a queue of its own and a roundtrip on it, so the answer is
/// known at once and SDL's queue is left alone. Neither the manager nor the
/// objects it makes have events, so that queue is never dispatched again.
fn bound_manager(
    display: *mut c_void,
    interface: &'static Interface,
    bound: &OnceLock<usize>,
) -> Option<usize> {
    let manager = *bound.get_or_init(|| {
        let Some(client) = client() else {
            return 0;
        };
        if display.is_null() {
            return 0;
        }
        let mut found = (interface, 0);
        // SAFETY: SDL's live display. Each request is spelled as the
        // header's inline wrapper spells it, and the registry's listener
        // only runs inside the roundtrip, while `found` is alive.
        unsafe {
            let queue = (client.wl_display_create_queue)(display);
            if queue.is_null() {
                return 0;
            }
            let wrapper = (client.wl_proxy_create_wrapper)(display);
            if wrapper.is_null() {
                return 0;
            }
            (client.wl_proxy_set_queue)(wrapper, queue);
            let registry = (client.wl_proxy_marshal_flags)(
                wrapper,
                WL_DISPLAY_GET_REGISTRY,
                client.wl_registry_interface,
                (client.wl_proxy_get_version)(wrapper),
                0,
                std::ptr::null_mut::<c_void>(),
            );
            (client.wl_proxy_wrapper_destroy)(wrapper);
            if registry.is_null() {
                return 0;
            }
            (client.wl_proxy_add_listener)(
                registry,
                (&raw const MANAGER_REGISTRY_LISTENER).cast(),
                (&raw mut found).cast(),
            );
            (client.wl_display_roundtrip_queue)(display, queue);
            // wl_registry has no destructor request; this forgets it here.
            (client.wl_proxy_destroy)(registry);
        }
        found.1
    });
    (manager != 0).then_some(manager)
}

static MANAGER_REGISTRY_LISTENER: RegistryListener = RegistryListener {
    global: manager_global,
    global_remove,
};

unsafe extern "C" fn manager_global(
    data: *mut c_void,
    registry: *mut c_void,
    name: u32,
    interface: *const c_char,
    version: u32,
) {
    let Some(client) = client() else {
        return;
    };
    // SAFETY: the pair `bound_manager` waits on.
    let (wanted, found) = unsafe { &mut *data.cast::<(&'static Interface, usize)>() };
    // SAFETY: NUL-terminated names, one of them from libwayland.
    if interface.is_null() || unsafe { CStr::from_ptr(interface) != CStr::from_ptr(wanted.name) } {
        return;
    }
    let version = version.min(wanted.version as u32);
    // SAFETY: `wl_registry_bind` as the header's inline wrapper spells it.
    unsafe {
        let manager = (client.wl_proxy_marshal_flags)(
            registry,
            WL_REGISTRY_BIND,
            (&raw const **wanted).cast(),
            version,
            0,
            name,
            wanted.name,
            version,
            std::ptr::null_mut::<c_void>(),
        );
        *found = manager as usize;
    }
}

/// Tell the compositor that `surface`'s menus are the dbusmenu object at
/// `path` of the bus connection `service`. The answer is the object to
/// [`release_appmenu`] before the surface goes.
pub fn set_appmenu(manager: usize, surface: *mut c_void, service: &CStr, path: &CStr) -> usize {
    let Some(client) = client() else {
        return 0;
    };
    let manager = manager as Proxy;
    // SAFETY: the bound manager and the caller's live surface, with each
    // request spelled as the protocol's generated inline wrapper spells it.
    unsafe {
        let appmenu = (client.wl_proxy_marshal_flags)(
            manager,
            ORG_KDE_KWIN_APPMENU_MANAGER_CREATE,
            (&raw const APPMENU_INTERFACE).cast(),
            (client.wl_proxy_get_version)(manager),
            0,
            std::ptr::null_mut::<c_void>(),
            surface,
        );
        if appmenu.is_null() {
            return 0;
        }
        (client.wl_proxy_marshal_flags)(
            appmenu,
            ORG_KDE_KWIN_APPMENU_SET_ADDRESS,
            std::ptr::null(),
            (client.wl_proxy_get_version)(appmenu),
            0,
            service.as_ptr(),
            path.as_ptr(),
        );
        appmenu as usize
    }
}

/// Destroy an object [`set_appmenu`] made.
pub fn release_appmenu(appmenu: usize) {
    let Some(client) = client() else {
        return;
    };
    if appmenu == 0 {
        return;
    }
    let appmenu = appmenu as Proxy;
    // SAFETY: a live appmenu object of this module's.
    unsafe {
        (client.wl_proxy_marshal_flags)(
            appmenu,
            ORG_KDE_KWIN_APPMENU_RELEASE,
            std::ptr::null(),
            (client.wl_proxy_get_version)(appmenu),
            WL_MARSHAL_FLAG_DESTROY,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_position_hint_is_in_wl_fixed() {
        assert_eq!(to_fixed(1024.0), 1024 * 256);
        assert_eq!(to_fixed(531.2), 135_987);
        assert_eq!(fixed(to_fixed(-3.5)), -3.5);
    }
}
