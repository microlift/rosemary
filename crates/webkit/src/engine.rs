#[cfg(all(target_os = "linux", target_env = "gnu"))]
use std::cell::Cell;
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::OnceLock;

use objc::object::Id;

use crate::compositor::{Composition, Compositor};
use crate::gtk::{self, Api, Ptr};

pub struct Engine {
    pub api: &'static Api,
    /// Where GTK's windows are shown: every view's pictures and input go
    /// through it.
    pub compositor: Compositor,
    /// The `WebKitNetworkSession` every view shares, as every `WKWebView` with
    /// the default data store shares one cookie jar.
    pub session: usize,
    thread: u32,
}

static ENGINE: OnceLock<Result<Engine, String>> = OnceLock::new();

/// The engine, started on first use; `None` where WebKitGTK is missing or
/// cannot open a display, or on a thread other than the one it runs on.
pub fn get() -> Option<&'static Engine> {
    let engine = ENGINE.get_or_init(|| {
        let started = start();
        if let Err(why) = &started {
            eprintln!("rosemary: webkit: web views will have no content: {why}");
        }
        started
    });
    let engine = engine.as_ref().ok()?;
    if engine.thread != darwin::pthread::id() {
        warn_once("a web view was used off the thread WebKitGTK runs on; ignored");
        return None;
    }
    Some(engine)
}

/// The engine if something has already started it, without starting it.
fn running() -> Option<&'static Engine> {
    let engine = ENGINE.get()?.as_ref().ok()?;
    (engine.thread == darwin::pthread::id()).then_some(engine)
}

fn start() -> Result<Engine, String> {
    if std::env::var_os("ROSEMARY_WEBKIT").is_some_and(|value| value == "0") {
        return Err("disabled by ROSEMARY_WEBKIT=0".to_string());
    }
    if appkit::decor::config().decorations == appkit::decor::Decorations::Server
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
    {
        // SDL may have loaded libdecor's GTK 3 plugin for the host titlebar,
        // and GTK 3 and the GTK 4 loaded next cannot share a process.
        warn_once(
            "ROSEMARY_DECORATIONS=server lets libdecor load GTK 3 next to \
             WebKit's GTK 4; if the program crashes, use the default client decorations",
        );
    }
    let api = gtk::api()?;
    let mode = std::env::var("ROSEMARY_WEBKIT_GPU").unwrap_or("gtk".into());
    let composition = match mode.as_str() {
        "0" => Composition::Cpu,
        _ => Composition::Gpu(appkit::backing::importer()),
    };
    let compositor = Compositor::start(wake, composition)?;
    // GTK would otherwise call `setlocale(LC_ALL, "")`, which changes how the
    // host's C library formats numbers under the guest's feet.
    // SAFETY: safe to call before anything else in GTK.
    unsafe { (api.gtk_disable_setlocale)() };
    if let Some(app_id) = flatpak_app_id() {
        // Inside Flatpak, WebKit starts its web processes through the Flatpak
        // portal, which only lets them own a11y bus names under the sandbox's
        // app ID. WebKit names them after the program name when that is a
        // valid app ID, and after a hash of the executable path otherwise.
        let app_id = gtk::c_string(&app_id);
        // SAFETY: a NUL-terminated name, which GLib copies.
        unsafe { (api.g_set_prgname)(app_id.as_ptr()) };
    }
    // GTK's display is the compositor, never the host's. GTK opens its
    // display in `gtk_init` from the environment alone, and refuses to have
    // one opened for it earlier, so the environment says where the compositor
    // is for that one call. The guest reads its own copy of the environment,
    // which this does not touch.
    let socket = compositor.socket.clone();
    let mut variables = vec![
        ("WAYLAND_DISPLAY", socket.as_os_str()),
        ("GDK_BACKEND", std::ffi::OsStr::new("wayland")),
    ];
    // GTK draws with cairo unless asked: its GPU renderers take WebKit's
    // pages as dma-bufs, and that costs a page a frame of latency - about 70
    // frames a second where cairo keeps up with 110 on a 144 Hz display.
    // Without a GPU compositor they could only run in software anyway.
    if !compositor.gpu || mode != "gtk" {
        variables.push(("GDK_DISABLE", std::ffi::OsStr::new("gl,vulkan")));
    }
    let started = with_environment(
        &variables,
        // SAFETY: both are safe to call before anything else in GTK.
        || unsafe {
            (api.gdk_set_allowed_backends)(c"wayland".as_ptr());
            (api.gtk_init_check)() != 0
        },
    );
    if !started {
        return Err("GTK could not connect to the web view compositor".to_string());
    }
    // SAFETY: the display manager GTK just set up.
    let display =
        unsafe { (api.gdk_display_manager_get_default_display)((api.gdk_display_manager_get)()) };
    // SAFETY: the display GTK now runs on.
    unsafe { gtk::make_windows_transparent(api, display) };
    let identifier = foundation::bundle::main()
        .and_then(|bundle| bundle.identifier())
        .unwrap_or("rosemary")
        .to_string();
    let home = foundation::host_home_directory();
    let data = home.join("Library/WebKit").join(&identifier);
    let cache = home.join("Library/Caches").join(&identifier).join("WebKit");
    let data = gtk::c_string(&data.to_string_lossy());
    let cache = gtk::c_string(&cache.to_string_lossy());
    // SAFETY: two NUL-terminated paths, which the session copies.
    let session = unsafe { (api.webkit_network_session_new)(data.as_ptr(), cache.as_ptr()) };
    if session.is_null() {
        return Err("WebKitGTK made no network session".to_string());
    }
    appkit::event::add_pump_hook(pump);
    Ok(Engine {
        api,
        compositor,
        session: session as usize,
        thread: darwin::pthread::id(),
    })
}

/// WebKit and GTK can both probe graphics drivers on a small app fiber.
pub(crate) fn with_large_stack<T>(f: impl FnOnce() -> T) -> std::io::Result<T> {
    // musl lacks the ucontext functions needed to switch stacks.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if !pthread_stack_has_room() {
        return with_stack(f);
    }
    Ok(f())
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
/// Match the host main thread's usual stack allowance.
const HOST_STACK_SIZE: usize = 8 * 1024 * 1024;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
struct StackMapping {
    base: *mut libc::c_void,
    len: usize,
    stack: *mut libc::c_void,
    stack_len: usize,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl StackMapping {
    fn new() -> std::io::Result<Self> {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        let guard = page as usize;
        let stack_len = HOST_STACK_SIZE.next_multiple_of(guard);
        let len = guard + stack_len;
        // SAFETY: an anonymous reservation owned by this value.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the stack is the writable part of our reservation.
        // The lower page remains guarded.
        let stack = unsafe { base.cast::<u8>().add(guard).cast() };
        if unsafe { libc::mprotect(stack, stack_len, libc::PROT_READ | libc::PROT_WRITE) } != 0 {
            let error = std::io::Error::last_os_error();
            unsafe { libc::munmap(base, len) };
            return Err(error);
        }
        Ok(Self {
            base,
            len,
            stack,
            stack_len,
        })
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl Drop for StackMapping {
    fn drop(&mut self) {
        // SAFETY: this value owns the mapping.
        unsafe { libc::munmap(self.base, self.len) };
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
struct StackTask {
    invoke: unsafe fn(*mut libc::c_void),
    context: *mut libc::c_void,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
thread_local! {
    static STACK_TASK: Cell<*mut StackTask> = const { Cell::new(std::ptr::null_mut()) };
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
extern "C" fn run_stack_task() {
    let task = STACK_TASK.with(Cell::get);
    if task.is_null() {
        std::process::abort();
    }
    // SAFETY: `with_stack` publishes a live task until this context returns.
    unsafe { ((*task).invoke)((*task).context) };
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
struct StackCall<'a, T> {
    f: Option<Box<dyn FnOnce() -> T + 'a>>,
    result: std::mem::MaybeUninit<Result<T, Box<dyn std::any::Any + Send>>>,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe fn invoke_stack_call<T>(context: *mut libc::c_void) {
    // SAFETY: `context` points to the live `StackCall` in `with_stack`.
    let call = unsafe { &mut *context.cast::<StackCall<'_, T>>() };
    let f = call.f.take().expect("stack task runs once");
    call.result
        .write(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn with_stack<T>(f: impl FnOnce() -> T) -> std::io::Result<T> {
    use std::mem::MaybeUninit;

    let stack = StackMapping::new()?;
    let mut caller = MaybeUninit::<libc::ucontext_t>::zeroed();
    let mut callee = MaybeUninit::<libc::ucontext_t>::zeroed();
    // SAFETY: `getcontext` initializes the context used as the new stack's template.
    if unsafe { libc::getcontext(callee.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: initialized above; the stack mapping and caller context outlive the switch.
    unsafe {
        let callee = callee.assume_init_mut();
        callee.uc_stack.ss_sp = stack.stack;
        callee.uc_stack.ss_size = stack.stack_len;
        callee.uc_stack.ss_flags = 0;
        callee.uc_link = caller.as_mut_ptr();
        libc::makecontext(callee, run_stack_task, 0);
    }

    let mut call: StackCall<'_, T> = StackCall {
        f: Some(Box::new(f)),
        result: MaybeUninit::uninit(),
    };
    let mut task = StackTask {
        invoke: invoke_stack_call::<T>,
        context: (&mut call as *mut StackCall<'_, T>).cast(),
    };
    let previous = STACK_TASK.with(|active| active.replace(&mut task));
    // SAFETY: `caller` is filled before `callee` returns through `uc_link`.
    let result = unsafe { libc::swapcontext(caller.as_mut_ptr(), callee.as_ptr()) };
    STACK_TASK.with(|active| active.set(previous));
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the task returned through `uc_link`, after writing its result.
    match unsafe { call.result.assume_init_read() } {
        Ok(value) => Ok(value),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn pthread_stack_has_room() -> bool {
    use std::mem::MaybeUninit;

    let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
    // SAFETY: `pthread_getattr_np` initializes `attr` on success.
    if unsafe { libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: the successful call above initialized it.
    let mut attr = unsafe { attr.assume_init() };
    let (mut base, mut size) = (std::ptr::null_mut(), 0);
    // SAFETY: `attr` is initialized and both out-pointers are valid.
    let result = unsafe { libc::pthread_attr_getstack(&attr, &mut base, &mut size) };
    // SAFETY: `attr` was initialized by `pthread_getattr_np` and is no longer used.
    unsafe { libc::pthread_attr_destroy(&mut attr) };
    if result != 0 {
        return false;
    }
    let base = base as usize;
    let Some(end) = base.checked_add(size) else {
        return false;
    };
    let marker = 0u8;
    let here = std::ptr::addr_of!(marker) as usize;
    (base..end).contains(&here) && here - base >= HOST_STACK_SIZE
}

/// The app ID of the Flatpak sandbox this process runs in, if it runs in one.
fn flatpak_app_id() -> Option<String> {
    let info = std::fs::read_to_string(FLATPAK_INFO).ok()?;
    flatpak_info_app_id(&info)
}

/// Where Flatpak describes the sandbox to the processes inside it.
const FLATPAK_INFO: &str = "/.flatpak-info";

/// The `name` key of the `[Application]` group of a `.flatpak-info` key file.
fn flatpak_info_app_id(info: &str) -> Option<String> {
    let mut in_application = false;
    for line in info.lines().map(str::trim) {
        if line.starts_with('[') {
            in_application = line == "[Application]";
        } else if in_application
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "name"
        {
            return Some(value.trim().to_string()).filter(|name| !name.is_empty());
        }
    }
    None
}

/// Run `f` with `variables` set in the host's environment, then put back
/// what was there.
fn with_environment<T>(variables: &[(&str, &std::ffi::OsStr)], f: impl FnOnce() -> T) -> T {
    let saved: Vec<_> = variables
        .iter()
        .map(|(name, _)| (*name, std::env::var_os(name)))
        .collect();
    for (name, value) in variables {
        // SAFETY: not strictly - another host thread could be reading the
        // environment. The window is one `gtk_init` long, at the first web
        // view, and no other host code reads these two variables.
        unsafe { std::env::set_var(name, value) };
    }
    let result = f();
    for (name, value) in saved {
        // SAFETY: as above.
        unsafe {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
    result
}

/// Get the main thread to the pump, from the compositor's thread.
fn wake() {
    corefoundation::runloop::main().wake();
}

pub fn warn_once(message: &str) {
    static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if !warned.iter().any(|seen| seen == message) {
        eprintln!("rosemary: webkit: {message}");
        warned.push(message.to_string());
    }
}

pub fn tracing() -> bool {
    static TRACE: OnceLock<bool> = OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("ROSEMARY_TRACE_WEBKIT").is_some())
}

thread_local! {
    static DEFERRED: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

/// Run `work` at the next turn of the pump.
///
/// For a completion handler WebKit calls asynchronously: calling one before
/// the method that took it has returned is a reentrancy its caller does not
/// expect.
pub fn defer(work: impl FnOnce() + 'static) {
    DEFERRED.with(|deferred| deferred.borrow_mut().push(Box::new(work)));
}

fn pump() {
    let Some(engine) = running() else {
        return;
    };
    let pool = objc::arc::pool_push();
    // Bounded, as `drain_main` is: a context that always has work would
    // otherwise keep the run loop from ever getting back to input and drawing.
    for _ in 0..64 {
        // SAFETY: the default context, iterated on the thread GTK runs on.
        if unsafe { (engine.api.g_main_context_iteration)(std::ptr::null_mut(), 0) } == 0 {
            break;
        }
    }
    let work = DEFERRED.with(|deferred| std::mem::take(&mut *deferred.borrow_mut()));
    for item in work {
        item();
    }
    crate::web_view::tick(engine);
    restore_guest_gl(engine.api);
    objc::arc::pool_pop(pool);
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod stack_tests {
    use super::*;

    #[inline(never)]
    fn stack_marker() -> usize {
        let marker = 0u8;
        std::ptr::addr_of!(marker) as usize
    }

    #[test]
    fn stack_switch_uses_the_same_thread_and_restores_the_caller() {
        let thread = unsafe { libc::pthread_self() };
        let caller_stack = stack_marker();
        let result = with_stack(|| {
            assert_eq!(unsafe { libc::pthread_self() }, thread);
            assert_ne!(stack_marker(), caller_stack);
            42
        })
        .expect("switch stack");
        assert_eq!(result, 42);
        assert_eq!(stack_marker(), caller_stack);
    }

    #[test]
    fn stack_switch_resumes_panics_on_the_callers_stack() {
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_stack::<()>(|| panic!("test panic")).expect("switch stack");
        }));
        assert!(panic.is_err());
    }

    #[test]
    fn large_stack_switches_again_when_called_from_a_fiber() {
        let caller = unsafe { libc::pthread_self() };
        let result = with_stack(|| {
            let outer = stack_marker();
            with_large_stack(|| {
                assert_ne!(stack_marker(), outer);
                assert_eq!(unsafe { libc::pthread_self() }, caller);
                42
            })
            .expect("switch to a larger stack")
        })
        .expect("switch to a fiber");
        assert_eq!(result, 42);
    }

    #[test]
    fn large_stack_switches_from_a_small_pthread_stack() {
        let thread = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let caller = unsafe { libc::pthread_self() };
                let outer = stack_marker();
                with_large_stack(|| {
                    assert_ne!(stack_marker(), outer);
                    assert_eq!(unsafe { libc::pthread_self() }, caller);
                })
                .expect("switch to a larger stack");
                assert_eq!(stack_marker(), outer);
            })
            .expect("start a small-stack thread");
        thread.join().expect("small-stack thread");
    }
}

/// GTK and the embedded compositor bind EGL directly, bypassing SDL's TLS.
/// Clear both libraries' bookkeeping before restoring the guest's binding;
/// otherwise SDL may skip the native bind because its cached pointers match.
fn restore_guest_gl(api: &Api) {
    let context = sdl3::video::gl_current_context();
    let window = sdl3::video::gl_current_window();
    // SAFETY: called on GTK's thread after its rendering work has returned.
    unsafe { (api.gdk_gl_context_clear_current)() };
    if !context.is_null() && !sdl3::video::egl::backs(context) {
        sdl3::video::gl_make_current(std::ptr::null_mut(), std::ptr::null_mut());
        if !sdl3::video::gl_make_current(window, context) {
            warn_once("could not restore the guest OpenGL context after web rendering");
        }
    }
}

/// A guest block kept past the call that passed it.
pub struct Block(usize);

impl Block {
    pub fn copy(block: Id) -> Option<Block> {
        (!block.is_null()).then(|| Block(objc::block::copy(block) as usize))
    }

    fn invoke(&self) -> usize {
        // SAFETY: a block literal, whose `invoke` is its third word.
        unsafe { *((self.0 as *const u8).add(BLOCK_INVOKE_OFFSET) as *const usize) }
    }

    /// Call a `void (^)(id)`.
    pub fn call1(&self, first: Id) {
        let invoke = self.invoke();
        if invoke == 0 {
            return;
        }
        // SAFETY: the caller took this block for a handler of this prototype.
        unsafe {
            let f: unsafe extern "C" fn(Id, Id) = std::mem::transmute(invoke);
            f(self.0 as Id, first);
        }
    }

    /// Call a `void (^)(id, id)`.
    pub fn call2(&self, first: Id, second: Id) {
        let invoke = self.invoke();
        if invoke == 0 {
            return;
        }
        unsafe {
            let f: unsafe extern "C" fn(Id, Id, Id) = std::mem::transmute(invoke);
            f(self.0 as Id, first, second);
        }
    }

    /// Call a `void (^)(void)`.
    pub fn call0(&self) {
        let invoke = self.invoke();
        if invoke == 0 {
            return;
        }
        unsafe {
            let f: unsafe extern "C" fn(Id) = std::mem::transmute(invoke);
            f(self.0 as Id);
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        objc::block::release(self.0 as Id);
    }
}

/// `isa`, `flags`, `reserved`, then `invoke`.
const BLOCK_INVOKE_OFFSET: usize = 16;

#[repr(C)]
struct Descriptor {
    reserved: u64,
    size: u64,
}

/// A block made here for a guest to call, carrying `context` after the
/// literal's fields.
#[repr(C)]
pub struct HostBlock<T> {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: *const c_void,
    descriptor: *const Descriptor,
    pub context: T,
}

/// A block whose `invoke` is `invoke`, which receives the block itself first.
///
/// Marked global, so a guest's copy of it is the block itself and a release
/// does nothing. It is leaked: a guest may hold it, and release it, after it has
/// been called, and a few words per navigation is the price of never freeing
/// it under someone.
pub fn host_block<T>(invoke: *const c_void, context: T) -> Id {
    let isa = objc::class::lookup(c"__NSGlobalBlock__")
        .map(|class| objc::class::ptr(class) as *const c_void)
        .expect("registered by `objc::block`");
    let descriptor = Box::leak(Box::new(Descriptor {
        reserved: 0,
        size: size_of::<HostBlock<T>>() as u64,
    }));
    Box::leak(Box::new(HostBlock {
        isa,
        // `BLOCK_IS_GLOBAL`.
        flags: 1 << 28,
        reserved: 0,
        invoke,
        descriptor,
        context,
    })) as *mut HostBlock<T> as Id
}

/// Whether `object` answers `selector`, asked the way a caller would ask, so
/// that a proxy's forwarding is honoured.
pub fn responds(object: Id, selector: &str) -> bool {
    if object.is_null() {
        return false;
    }
    // SAFETY: a live object; `-respondsToSelector:` is `BOOL (id, SEL, SEL)`.
    unsafe {
        let send: unsafe extern "C" fn(Id, objc::sel::Sel, objc::sel::Sel) -> u8 =
            std::mem::transmute(objc::msg::entry());
        send(
            object,
            objc::sel::get("respondsToSelector:"),
            objc::sel::get(selector),
        ) != 0
    }
}

/// An autoreleased string.
pub fn string(text: &str) -> Id {
    objc::arc::autorelease(foundation::string::from_str(text))
}

/// A string object's text, or empty for nil.
pub fn text_of(string: Id) -> String {
    if string.is_null() {
        return String::new();
    }
    // SAFETY: null or a string object, which every caller passes.
    String::from_utf8_lossy(&unsafe { foundation::string::bytes(string) }).into_owned()
}

/// Release a GObject reference held as an address.
pub fn unref(api: &Api, object: usize) {
    if object != 0 {
        // SAFETY: a reference the caller owns.
        unsafe { (api.g_object_unref)(object as Ptr) };
    }
}

#[cfg(all(test, target_os = "linux"))]
mod gl_tests {
    use super::*;

    #[test]
    #[ignore = "requires a host EGL driver and WebKitGTK"]
    fn web_rendering_restores_native_gl_even_when_sdl_cached_state_matches() {
        appkit::bootstrap();
        let api = gtk::api().expect("WebKitGTK");
        let window = sdl3::video::create_window(
            c"GL restoration test",
            2,
            2,
            sdl3::video::flags::OPENGL | sdl3::video::flags::HIDDEN,
        )
        .expect("GL window");
        let guest = sdl3::video::gl_create_context(window).expect("guest context");
        let foreign = sdl3::video::gl_create_context(window).expect("foreign context");
        assert!(sdl3::video::egl::backs(foreign), "test needs EGL");
        assert!(sdl3::video::gl_make_current(window, guest));
        let symbol = |name: &std::ffi::CStr| {
            // SAFETY: a static symbol name in the EGL driver already loaded by SDL.
            let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
            assert!(!address.is_null(), "missing {name:?}");
            address
        };
        // SAFETY: checked EGL entry points, with their declared prototypes.
        unsafe {
            let current_display: unsafe extern "C" fn() -> Ptr =
                std::mem::transmute(symbol(c"eglGetCurrentDisplay"));
            let current_surface: unsafe extern "C" fn(u32) -> Ptr =
                std::mem::transmute(symbol(c"eglGetCurrentSurface"));
            let make_current: unsafe extern "C" fn(Ptr, Ptr, Ptr, Ptr) -> u32 =
                std::mem::transmute(symbol(c"eglMakeCurrent"));
            const EGL_DRAW: u32 = 0x3059;
            const EGL_READ: u32 = 0x305A;
            assert_ne!(
                make_current(
                    current_display(),
                    current_surface(EGL_DRAW),
                    current_surface(EGL_READ),
                    foreign
                ),
                0
            );
        }
        assert_eq!(sdl3::video::gl_current_context(), guest);
        assert!(sdl3::video::egl::backs(foreign));
        restore_guest_gl(api);
        assert_eq!(sdl3::video::gl_current_context(), guest);
        assert_eq!(sdl3::video::gl_current_window(), window);
        assert!(sdl3::video::egl::backs(guest));
        sdl3::video::gl_make_current(std::ptr::null_mut(), std::ptr::null_mut());
        sdl3::video::gl_destroy_context(foreign);
        sdl3::video::gl_destroy_context(guest);
        sdl3::video::destroy_window(window);
    }
}
