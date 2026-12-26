use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};
use crate::props::{self, properties};

static SHARED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
static CURRENT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

pub const WILL_SLEEP: &str = "NSWorkspaceWillSleepNotification";
pub const DID_WAKE: &str = "NSWorkspaceDidWakeNotification";
pub const SCREENS_DID_SLEEP: &str = "NSWorkspaceScreensDidSleepNotification";
pub const SCREENS_DID_WAKE: &str = "NSWorkspaceScreensDidWakeNotification";

/// The `NSWorkspaceLaunchConfiguration...` keys, published as data in
/// `crate::STRING_GLOBALS`.
pub const LAUNCH_ARGUMENTS: &str = "NSWorkspaceLaunchConfigurationArguments";
pub const LAUNCH_ENVIRONMENT: &str = "NSWorkspaceLaunchConfigurationEnvironment";
pub const LAUNCH_APPLE_EVENT: &str = "NSWorkspaceLaunchConfigurationAppleEvent";
pub const LAUNCH_ARCHITECTURE: &str = "NSWorkspaceLaunchConfigurationArchitecture";

/// What an `NSRunningApplication` for a process this one launched knows about
/// it, by object address. Anything not listed here is this process.
struct Launched {
    pid: i32,
    /// The bundle as the guest spells it, when the process server knows it.
    bundle: Option<String>,
    identifier: Option<String>,
    name: Option<String>,
}

static LAUNCHED: std::sync::Mutex<Vec<(usize, Launched)>> = std::sync::Mutex::new(Vec::new());

fn launched<T>(receiver: Id, read: impl FnOnce(&Launched) -> T) -> Option<T> {
    LAUNCHED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(object, _)| *object == receiver as usize)
        .map(|(_, launched)| read(launched))
}

/// `+[NSWorkspace sharedWorkspace]`.
///
/// The workspace is a process-lifetime singleton. Its individual services are
/// installed as they acquire host equivalents; callers must still be able to
/// obtain the object before asking for one of them.
unsafe extern "C" fn shared_workspace(class: Id, _sel: Sel) -> Id {
    *SHARED.get_or_init(|| {
        // SAFETY: the receiver is the `NSWorkspace` class this crate declared.
        let workspace = unsafe {
            objc::object::create_instance(
                objc::class::from_ptr(class as *const objc::class::Class).expect("a class"),
                0,
            )
        };
        // A singleton is not transferred to the caller and must survive a
        // guest incorrectly balancing it with `release`.
        objc::arc::retain(workspace);
        workspace as usize
    }) as Id
}

/// `-URLForApplicationToOpenURL:` and `-URLForApplicationToOpenContentType:`.
///
/// Host desktop applications are not Mach-O bundles loaded by this runtime, so
/// there is no truthful application URL to return. Cocoa callers use nil to
/// mean that Launch Services has no registered handler and are required to
/// handle that result.
unsafe extern "C" fn application_url_for_url(_receiver: Id, _sel: Sel, _url: Id) -> Id {
    std::ptr::null_mut()
}

/// `-URLForApplicationWithBundleIdentifier:`; see
/// [`crate::launchservices::application_url`].
unsafe extern "C" fn application_url_for_identifier(
    _receiver: Id,
    _sel: Sel,
    identifier: Id,
) -> Id {
    // SAFETY: an `NSString` or nil.
    let identifier = unsafe { foundation::string::bytes(identifier) };
    std::str::from_utf8(&identifier)
        .ok()
        .and_then(crate::launchservices::application_url)
        .map_or(std::ptr::null_mut(), |url| {
            objc::arc::autorelease(url as Id)
        })
}

/// `-fullPathForApplication:`: nil unless `name` names a registered
/// application; see [`crate::launchservices::application_path`].
unsafe extern "C" fn full_path_for_application(_receiver: Id, _sel: Sel, name: Id) -> Id {
    if name.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: an `NSString`.
    let name = unsafe { text(name) };
    crate::launchservices::application_path(&name).map_or(std::ptr::null_mut(), |path| {
        autoreleased(&path.to_string_lossy())
    })
}

/// `-[NSWorkspace openURL:]`: to this application when it is the scheme's
/// handler, as LaunchServices sends a running handler the URL, and to the
/// host's registered handler otherwise.
unsafe extern "C" fn open_url(_receiver: Id, _sel: Sel, url: Id) -> u8 {
    let Some(url) = (unsafe { corefoundation::url::as_url(url as *const std::ffi::c_void) }) else {
        return 0;
    };
    if crate::launchservices::handled_here(url) {
        return 1;
    }
    let Some(target) = open_target(url) else {
        return 0;
    };
    u8::from(sdl3::open_url(&target))
}

unsafe extern "C" fn open_file(_receiver: Id, _sel: Sel, path: Id) -> u8 {
    if path.is_null() {
        return 0;
    }
    // SAFETY: an `NSString`.
    let bytes = unsafe { foundation::string::bytes(path) };
    let Ok(guest) = std::str::from_utf8(&bytes) else {
        return 0;
    };
    let host = prefix::ns::host_path(guest);
    let url = corefoundation::url::new_file_url(&host.to_string_lossy(), host.is_dir());
    let text = unsafe { corefoundation::url::as_url(url) }.map(|u| u.text.clone());
    unsafe { corefoundation::api::CFRelease(url) };
    text.is_some_and(|text| sdl3::open_url(&text)).into()
}

unsafe extern "C" fn open_file_with(receiver: Id, sel: Sel, path: Id, _application: Id) -> u8 {
    unsafe { open_file(receiver, sel, path) }
}

pub(crate) fn open_target(url: &corefoundation::url::Contents) -> Option<String> {
    if url.scheme().is_empty() {
        return None;
    }
    let Some(path) = url.file_path() else {
        return Some(url.text.clone());
    };
    let host = prefix::ns::host_path(&path);
    let file_url =
        corefoundation::url::new_file_url(&host.to_string_lossy(), url.text.ends_with('/'));
    let text = unsafe { corefoundation::url::as_url(file_url) }?
        .text
        .clone();
    unsafe { corefoundation::api::CFRelease(file_url) };
    Some(text)
}

/// `-[NSWorkspace notificationCenter]`.
///
/// Workspace notifications share Foundation's process-wide center in this
/// runtime. It provides the same observer semantics while host sleep and wake
/// events remain unavailable.
unsafe extern "C" fn notification_center(_receiver: Id, _sel: Sel) -> Id {
    foundation::notification::default_center_object()
}

/// `-[NSWorkspace frontmostApplication]`: this process.
///
/// The same answer as `-[NSApplication isActive]`, which never resigns because
/// no other application here can be in front. A program comparing this against
/// its own process to decide whether it has focus must not find a stranger.
unsafe extern "C" fn frontmost_application(_receiver: Id, _sel: Sel) -> Id {
    current()
}

/// `-[NSWorkspace runningApplications]`: this process, and every other
/// application running in the prefix.
unsafe extern "C" fn workspace_running_applications(_receiver: Id, _sel: Sel) -> Id {
    let _host = darwin::syscall::ScopedHostSyscallContext::new();
    let mut objects = vec![current()];
    for application in server::client::applications(None).unwrap_or_default() {
        let object = object_for(&application);
        if !objects.contains(&object) {
            objects.push(object);
        }
    }
    autoreleased_array(&objects)
}

fn autoreleased_array(objects: &[Id]) -> Id {
    let values: Vec<*const std::ffi::c_void> = objects.iter().map(|o| *o as _).collect();
    let array = corefoundation::collections::new_array(
        &values,
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    // SAFETY: a fresh CFArray, toll-free bridged to NSArray.
    unsafe { corefoundation::api::CFAutorelease(array) as Id }
}

/// The `NSRunningApplication` for a running application: this process's own,
/// or one kept for the pid, so a program comparing them finds one object.
fn object_for(application: &server::protocol::Application) -> Id {
    if application.pid == std::process::id() as i32 {
        return current();
    }
    let mut launched = LAUNCHED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((object, _)) = launched.iter().find(|(_, app)| app.pid == application.pid) {
        return *object as Id;
    }
    let class = objc::class::lookup(c"NSRunningApplication").expect("declared before its methods");
    let object = objc::object::create_instance(class, 0);
    // The table outlives the object's address only as long as the object is
    // kept, which is for the process: applications are few.
    objc::arc::retain(object);
    launched.push((
        object as usize,
        Launched {
            pid: application.pid,
            bundle: Some(application.bundle.clone()),
            identifier: application.identifier.clone(),
            name: application.name.clone(),
        },
    ));
    object
}

/// `-[NSWorkspace iconForFileType:]`, `-iconForFile:` and
/// `-iconForContentType:`: a blank 32x32 image.
///
/// Apple never answers nil - a type it knows nothing about gets the generic
/// document icon - and a program puts the result straight into a cell or menu
/// item without checking. There is no icon theme to take artwork from here, so
/// the image is the right size with nothing in it, which draws as nothing.
unsafe extern "C" fn icon_for_file_type(_receiver: Id, _sel: Sel, _type: Id) -> Id {
    let image = crate::image::empty(foundation::geometry::NSSize {
        width: 32.0,
        height: 32.0,
    });
    objc::arc::autorelease(image)
}

/// The `NSRunningApplication` for this process, a process-lifetime singleton.
fn current() -> Id {
    *CURRENT.get_or_init(|| {
        let class =
            objc::class::lookup(c"NSRunningApplication").expect("declared before its methods");
        let object = objc::object::create_instance(class, 0);
        objc::arc::retain(object);
        object as usize
    }) as Id
}

/// `+[NSRunningApplication currentApplication]`.
unsafe extern "C" fn current_application(_class: Id, _sel: Sel) -> Id {
    current()
}

fn autoreleased(text: &str) -> Id {
    let string = foundation::string::from_str(text);
    // SAFETY: a fresh CFString, toll-free bridged to NSString.
    unsafe { corefoundation::api::CFAutorelease(string as _) as Id }
}

/// `-processIdentifier`: this process, or one it launched.
unsafe extern "C" fn process_identifier(receiver: Id, _sel: Sel) -> i32 {
    launched(receiver, |app| app.pid).unwrap_or(std::process::id() as i32)
}

/// `-bundleIdentifier`: nil for an executable outside a bundle, as on macOS.
unsafe extern "C" fn bundle_identifier(receiver: Id, _sel: Sel) -> Id {
    if let Some(identifier) = launched(receiver, |app| app.identifier.clone()) {
        return identifier.map_or(std::ptr::null_mut(), |id| autoreleased(&id));
    }
    match foundation::bundle::main().and_then(|b| b.identifier()) {
        Some(identifier) => autoreleased(identifier),
        None => std::ptr::null_mut(),
    }
}

/// `-bundleURL`: the bundle's `file:` URL, nil for an executable outside one.
///
/// A program that keeps itself to one instance compares it with its own before
/// handing over to the instance it found.
unsafe extern "C" fn running_bundle_url(receiver: Id, _sel: Sel) -> Id {
    let path = match launched(receiver, |app| app.bundle.clone()) {
        Some(bundle) => bundle,
        None => foundation::bundle::main()
            .and_then(|b| prefix::ns::to_guest(&b.root))
            .map(|p| p.to_string_lossy().into_owned()),
    };
    match path {
        Some(path) if !path.is_empty() => {
            // SAFETY: a URL this call just made.
            unsafe {
                corefoundation::api::CFAutorelease(corefoundation::url::new_file_url(&path, true))
                    as Id
            }
        }
        _ => std::ptr::null_mut(),
    }
}

/// `-isHidden`: nothing here hides an application.
unsafe extern "C" fn running_is_hidden(_receiver: Id, _sel: Sel) -> u8 {
    0
}

/// `-unhide`: there is nothing hidden to show, which Apple reports as success.
unsafe extern "C" fn running_unhide(_receiver: Id, _sel: Sel) -> u8 {
    1
}

/// `-isTerminated`: the process has gone.
unsafe extern "C" fn running_is_terminated(receiver: Id, _sel: Sel) -> u8 {
    u8::from(launched(receiver, |app| !darwin::process::visible(app.pid)).unwrap_or(false))
}

/// Signal the process an `NSRunningApplication` names, in Darwin's numbering.
/// This process's own object is never signalled: Apple refuses that too.
fn signal_application(receiver: Id, signal: i32) -> u8 {
    let Some(pid) = launched(receiver, |app| app.pid) else {
        return 0;
    };
    u8::from(darwin::signal::entry::kill_(pid, signal) == 0)
}

/// `-terminate`: asks the application to quit.
unsafe extern "C" fn running_terminate(receiver: Id, _sel: Sel) -> u8 {
    signal_application(receiver, 15)
}

/// `-forceTerminate`.
unsafe extern "C" fn running_force_terminate(receiver: Id, _sel: Sel) -> u8 {
    signal_application(receiver, 9)
}

/// `-localizedName`: the bundle's display name, else the executable's name.
unsafe extern "C" fn localized_name(receiver: Id, _sel: Sel) -> Id {
    if let Some(name) = launched(receiver, |app| app.name.clone()) {
        return name.map_or(std::ptr::null_mut(), |name| autoreleased(&name));
    }
    if let Some(name) = foundation::bundle::main().and_then(|b| b.display_name()) {
        return autoreleased(name);
    }
    let name = std::env::args_os().next().and_then(|arg| {
        std::path::Path::new(&arg)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    });
    match name {
        Some(name) => autoreleased(&name),
        None => std::ptr::null_mut(),
    }
}

/// `-isActive`: always for this process, for the reason given at
/// [`frontmost_application`]; never for one it launched, which has its own
/// windows this process knows nothing of.
unsafe extern "C" fn running_is_active(receiver: Id, _sel: Sel) -> u8 {
    u8::from(launched(receiver, |_| ()).is_none())
}

/// `-ownsMenuBar`: the active application does.
unsafe extern "C" fn running_owns_menu_bar(receiver: Id, sel: Sel) -> u8 {
    // SAFETY: as `running_is_active`.
    unsafe { running_is_active(receiver, sel) }
}

/// `-activateWithOptions:`: this process is already active, which Apple
/// reports as success; another application is asked to come forward.
unsafe extern "C" fn activate_with_options(receiver: Id, _sel: Sel, _options: usize) -> u8 {
    match launched(receiver, |app| app.pid) {
        Some(pid) => u8::from(crate::launch::activate(pid)),
        None => 1,
    }
}

/// The strings of an `NSArray`, or nothing for nil.
///
/// # Safety
///
/// `list` is null or an array of strings.
unsafe fn strings_of(list: Id) -> Vec<String> {
    // SAFETY: the caller's array, or nil.
    unsafe { corefoundation::collections::array(list as *const std::ffi::c_void) }.map_or_else(
        Vec::new,
        |array| {
            array
                .values
                .iter()
                .map(|value| unsafe { text(*value as Id) })
                .collect()
        },
    )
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

fn launch_error(error: *mut Id, message: &str) -> Id {
    if !error.is_null() {
        // SAFETY: the caller's writable `NSError **`.
        unsafe { *error = foundation::error::make("NSCocoaErrorDomain", 4, message) };
    }
    std::ptr::null_mut()
}

/// `NSWorkspaceLaunchNewInstance`, which is `kLSLaunchNewInstance`.
pub(crate) const LAUNCH_NEW_INSTANCE: usize = 0x0008_0000;

/// `-launchApplicationAtURL:options:configuration:error:`: LaunchServices'
/// launch of a bundle, answered with its `NSRunningApplication`.
///
/// The other launch options are about activation and Dock behaviour, which
/// have no meaning here. Of the configuration only the arguments are applied;
/// another key is named, not silently dropped.
unsafe extern "C" fn launch_application(
    _receiver: Id,
    _sel: Sel,
    url: Id,
    options: usize,
    configuration: Id,
    error: *mut Id,
) -> Id {
    let mut arguments = Vec::new();
    // SAFETY: an `NSDictionary`, or nil.
    if let Some(dictionary) =
        unsafe { corefoundation::collections::dictionary(configuration as *const std::ffi::c_void) }
    {
        for (key, value) in dictionary.entries() {
            // SAFETY: the keys are strings.
            match unsafe { text(*key as Id) }.as_str() {
                LAUNCH_ARGUMENTS => arguments = unsafe { strings_of(*value as Id) },
                other => eprintln!(
                    "rosemary: appkit: -launchApplicationAtURL: does not apply {other}; \
                     launching without it"
                ),
            }
        }
    }
    // SAFETY: an `NSURL`, or nil.
    match unsafe { open_application(url, &arguments, options & LAUNCH_NEW_INSTANCE != 0) } {
        Ok(running) => objc::arc::autorelease(objc::arc::retain(running)),
        Err(why) => launch_error(error, &why),
    }
}

/// Launch the bundle `url` names, answering its `NSRunningApplication`.
///
/// An instance already running is the application (see [`crate::launch`]): it
/// is reopened and brought forward, and the arguments are dropped, as they are
/// on a Mac. Otherwise this runtime runs the bundle, which claims the
/// application itself, so two launches at once still make one instance.
///
/// # Safety
///
/// `url` is null or an `NSURL`.
unsafe fn open_application(
    url: Id,
    arguments: &[String],
    new_instance: bool,
) -> Result<Id, String> {
    // SAFETY: the caller's `NSURL`, or nil.
    let Some(path) = (unsafe { corefoundation::url::as_url(url as *const std::ffi::c_void) })
        .and_then(|url| url.file_path())
    else {
        return Err("the application URL is not a file URL".to_owned());
    };
    let host = prefix::ns::host_path(&path);
    if foundation::bundle::Layout::at(&host).is_none() {
        return Err(format!("{path} is not an application bundle"));
    }
    let mode = match new_instance {
        true => crate::launch::Launch::NewInstance,
        false => crate::launch::Launch::Open,
    };
    if let Some(running) = crate::launch::running_instance(&host, mode) {
        crate::launch::hand_over(running.pid, &[]);
        return Ok(object_for(&running));
    }
    match spawn_application(&path, arguments, new_instance) {
        Ok(running) => Ok(object_for(&running)),
        Err(why) => Err(format!("could not launch {path}: {why}")),
    }
}

/// `+[NSWorkspaceOpenConfiguration configuration]`.
unsafe extern "C" fn open_configuration(class: Id, _sel: Sel) -> Id {
    // SAFETY: the class this crate declared.
    let class =
        unsafe { objc::class::from_ptr(class as *const objc::class::Class) }.expect("a class");
    objc::arc::autorelease(objc::object::create_instance(class, 0))
}

/// Where `-activates` is kept, inverted so that a fresh configuration
/// activates, as Apple's does. Remembered only: nothing here is brought
/// forward on launch.
fn does_not_activate() -> *const std::ffi::c_void {
    objc::sel::get("doesNotActivate") as *const std::ffi::c_void
}

unsafe extern "C" fn activates(receiver: Id, _sel: Sel) -> u8 {
    objc::arc::associated(receiver, does_not_activate()).is_null() as u8
}

unsafe extern "C" fn set_activates(receiver: Id, _sel: Sel, value: u8) {
    objc::arc::set_associated_word(receiver, does_not_activate(), (value == 0) as usize);
}

/// What `-openApplicationAtURL:configuration:completionHandler:` hands its
/// handler, off the calling thread.
struct Completion {
    handler: Id,
    application: Id,
    error: Id,
}

unsafe extern "C" fn complete_open(context: *mut std::ffi::c_void) {
    // SAFETY: the box `open_application_at_url` made, consumed once here.
    let done = *unsafe { Box::from_raw(context.cast::<Completion>()) };
    // SAFETY: `void (^)(NSRunningApplication *, NSError *)`, as the selector
    // declares.
    if let Some(invoke) = unsafe { objc::block::invoke(done.handler) } {
        unsafe {
            let f: unsafe extern "C" fn(Id, Id, Id) = std::mem::transmute(invoke);
            darwin::call_as_darwin!(f(done.handler, done.application, done.error));
        }
    }
    objc::block::release(done.handler);
    for object in [done.application, done.error] {
        if !object.is_null() {
            objc::arc::release(object);
        }
    }
}

/// `-openApplicationAtURL:configuration:completionHandler:`: as
/// `-launchApplicationAtURL:`, with the handler called on a concurrent queue
/// once the launch is decided.
///
/// The arguments and whether to make a new instance are applied; activation
/// has no meaning here, and a non-empty environment is named, not silently
/// dropped.
unsafe extern "C" fn open_application_at_url(
    _receiver: Id,
    _sel: Sel,
    url: Id,
    configuration: Id,
    handler: Id,
) {
    let (arguments, new_instance) = match configuration.is_null() {
        true => (Vec::new(), false),
        false => {
            // SAFETY: an `NSArray` of strings, or nil.
            let arguments = unsafe { strings_of(props::object(configuration, "arguments")) };
            let new_instance = props::integer(configuration, "createsNewApplicationInstance") != 0;
            let environment = props::object(configuration, "environment");
            // SAFETY: an `NSDictionary`, or nil.
            let entries = unsafe {
                corefoundation::collections::dictionary(environment as *const std::ffi::c_void)
            }
            .map_or(0, |d| d.entries().len());
            if entries > 0 {
                eprintln!(
                    "rosemary: appkit: -openApplicationAtURL: does not apply the configuration's \
                     environment; launching with this process's"
                );
            }
            (arguments, new_instance)
        }
    };
    // SAFETY: an `NSURL`, or nil.
    let (application, error) = match unsafe { open_application(url, &arguments, new_instance) } {
        Ok(running) => (objc::arc::retain(running), std::ptr::null_mut()),
        Err(why) => {
            let mut error = std::ptr::null_mut();
            launch_error(&mut error, &why);
            (std::ptr::null_mut(), objc::arc::retain(error))
        }
    };
    if handler.is_null() {
        for object in [application, error] {
            if !object.is_null() {
                objc::arc::release(object);
            }
        }
        return;
    }
    let context = Box::into_raw(Box::new(Completion {
        handler: objc::block::copy(handler),
        application,
        error,
    }));
    // SAFETY: the box is consumed exactly once by `complete_open`.
    unsafe {
        darwin::dispatch::queue::async_f(
            darwin::dispatch::queue::get_global_queue(0, 0),
            context as u64,
            complete_open as *const () as u64,
        )
    };
}

/// Run the bundle at the guest path `bundle` through this runtime, which
/// claims the application or hands the launch over; see
/// `darwin::spawn::spawn_application`.
pub(crate) fn spawn_application(
    bundle: &str,
    arguments: &[String],
    new_instance: bool,
) -> Result<server::protocol::Application, std::io::Error> {
    let cstring = |text: &str| std::ffi::CString::new(text).unwrap_or_default();
    let argv: Vec<std::ffi::CString> = arguments.iter().map(|a| cstring(a)).collect();
    let pid = darwin::spawn::spawn_application(&cstring(bundle), &argv, new_instance)
        .map_err(libc::os::error::from_errno)?;
    // An application is not the launcher's to wait for, but its exit status
    // still has to be collected by somebody.
    std::thread::spawn(move || darwin::spawn::wait_child(pid, true));
    let layout = foundation::bundle::Layout::at(&prefix::ns::host_path(bundle));
    Ok(server::protocol::Application {
        pid,
        bundle: bundle.to_owned(),
        identifier: layout
            .as_ref()
            .and_then(|l| l.identifier().map(str::to_owned)),
        name: layout.as_ref().and_then(|l| {
            l.display_name()
                .map(str::to_owned)
                .or_else(|| Some(l.root.file_stem()?.to_string_lossy().into_owned()))
        }),
        prohibited: false,
    })
}

/// `+[NSRunningApplication runningApplicationsWithBundleIdentifier:]`: every
/// instance in the prefix, this process's included, oldest first.
///
/// What a program that keeps itself to one instance asks: finding another, it
/// activates that one and quits.
unsafe extern "C" fn running_applications(_class: Id, _sel: Sel, identifier: Id) -> Id {
    let _host = darwin::syscall::ScopedHostSyscallContext::new();
    if identifier.is_null() {
        return autoreleased_array(&[]);
    }
    // SAFETY: an `NSString`.
    let wanted = unsafe { text(identifier) };
    let mut objects: Vec<Id> = server::client::applications(Some(&wanted))
        .unwrap_or_default()
        .iter()
        .map(object_for)
        .collect();
    let mine = foundation::bundle::main().and_then(|b| b.identifier()) == Some(wanted.as_str());
    if mine && !objects.contains(&current()) {
        objects.push(current());
    }
    autoreleased_array(&objects)
}

/// `+[NSRunningApplication runningApplicationWithProcessIdentifier:]`: nil
/// for a pid that is no application, as Launch Services knows only those.
unsafe extern "C" fn running_application_with_pid(_class: Id, _sel: Sel, pid: i32) -> Id {
    if pid == std::process::id() as i32 {
        return current();
    }
    let _host = darwin::syscall::ScopedHostSyscallContext::new();
    server::client::applications(None)
        .unwrap_or_default()
        .iter()
        .find(|application| application.pid == pid)
        .map_or(std::ptr::null_mut(), object_for)
}

unsafe extern "C" fn is_file_package(_receiver: Id, _sel: Sel, path: Id) -> u8 {
    const PACKAGES: &[&str] = &[
        "app",
        "bundle",
        "framework",
        "plugin",
        "kext",
        "pkg",
        "rtfd",
    ];
    if path.is_null() {
        return 0;
    }
    // SAFETY: an `NSString`.
    let bytes = unsafe { foundation::string::bytes(path) };
    let Ok(guest) = std::str::from_utf8(&bytes) else {
        return 0;
    };
    let host = prefix::ns::host_path(guest);
    let package = host
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| PACKAGES.iter().any(|p| p.eq_ignore_ascii_case(e)));
    u8::from(package && host.is_dir())
}

/// `-isVoiceOverEnabled`: no screen reader is attached to a guest.
unsafe extern "C" fn voice_over_enabled(_receiver: Id, _sel: Sel) -> u8 {
    0
}

/// `-accessibilityDisplayShould...`: the display options as a fresh account
/// has them, all off.
///
/// FIXME (ACCURACY): the host's own contrast, motion, transparency and
/// inversion settings are not read.
unsafe extern "C" fn display_option_off(_receiver: Id, _sel: Sel) -> u8 {
    0
}

/// `-setIcon:forFile:options:`: NO, the icon was not set. A custom icon is
/// Finder metadata, which no host file manager reads.
unsafe extern "C" fn set_icon_for_file(
    _receiver: Id,
    _sel: Sel,
    _image: Id,
    _path: Id,
    _options: usize,
) -> u8 {
    0
}

pub(crate) fn install() {
    let class = objc::class::lookup(c"NSWorkspace").expect("declared before its methods");
    class_methods!(class, {
        "sharedWorkspace" => shared_workspace, c"@16@0:8";
    });
    methods!(class, {
        "URLForApplicationToOpenURL:" => application_url_for_url, c"@24@0:8@16";
        "URLForApplicationToOpenContentType:" => application_url_for_url, c"@24@0:8@16";
        "URLForApplicationWithBundleIdentifier:" => application_url_for_identifier,
            c"@24@0:8@16";
        "fullPathForApplication:" => full_path_for_application, c"@24@0:8@16";
        "openURL:" => open_url, c"c24@0:8@16";
        "isVoiceOverEnabled" => voice_over_enabled, c"c16@0:8";
        "accessibilityDisplayShouldIncreaseContrast" => display_option_off, c"c16@0:8";
        "accessibilityDisplayShouldDifferentiateWithoutColor" => display_option_off,
            c"c16@0:8";
        "accessibilityDisplayShouldReduceTransparency" => display_option_off, c"c16@0:8";
        "accessibilityDisplayShouldReduceMotion" => display_option_off, c"c16@0:8";
        "accessibilityDisplayShouldInvertColors" => display_option_off, c"c16@0:8";
        "openFile:" => open_file, c"c24@0:8@16";
        "openFile:withApplication:" => open_file_with, c"c32@0:8@16@24";
        "notificationCenter" => notification_center, c"@16@0:8";
        "frontmostApplication" => frontmost_application, c"@16@0:8";
        "runningApplications" => workspace_running_applications, c"@16@0:8";
        "launchApplicationAtURL:options:configuration:error:" => launch_application,
            c"@48@0:8@16Q24@32^@40";
        "openApplicationAtURL:configuration:completionHandler:" => open_application_at_url,
            c"v40@0:8@16@24@?32";
        "iconForFileType:" => icon_for_file_type, c"@24@0:8@16";
        "iconForFile:" => icon_for_file_type, c"@24@0:8@16";
        "iconForContentType:" => icon_for_file_type, c"@24@0:8@16";
        "isFilePackageAtPath:" => is_file_package, c"c24@0:8@16";
        "setIcon:forFile:options:" => set_icon_for_file, c"c40@0:8@16@24Q32";
    });

    let configuration =
        objc::class::lookup(c"NSWorkspaceOpenConfiguration").expect("declared before its methods");
    class_methods!(configuration, {
        "configuration" => open_configuration, c"@16@0:8";
    });
    methods!(configuration, {
        "activates" => activates, c"c16@0:8";
        "setActivates:" => set_activates, c"v20@0:8c16";
    });
    properties!(configuration, {
        copied "arguments", "setArguments:";
        copied "environment", "setEnvironment:";
        bool "createsNewApplicationInstance", "setCreatesNewApplicationInstance:";
    });

    let running =
        objc::class::lookup(c"NSRunningApplication").expect("declared before its methods");
    class_methods!(running, {
        "runningApplicationsWithBundleIdentifier:" => running_applications, c"@24@0:8@16";
        "runningApplicationWithProcessIdentifier:" => running_application_with_pid,
            c"@20@0:8i16";
        "currentApplication" => current_application, c"@16@0:8";
    });
    methods!(running, {
        "processIdentifier" => process_identifier, c"i16@0:8";
        "bundleIdentifier" => bundle_identifier, c"@16@0:8";
        "localizedName" => localized_name, c"@16@0:8";
        "isActive" => running_is_active, c"c16@0:8";
        "ownsMenuBar" => running_owns_menu_bar, c"c16@0:8";
        "activateWithOptions:" => activate_with_options, c"c24@0:8Q16";
        "bundleURL" => running_bundle_url, c"@16@0:8";
        "isHidden" => running_is_hidden, c"c16@0:8";
        "unhide" => running_unhide, c"c16@0:8";
        "isTerminated" => running_is_terminated, c"c16@0:8";
        "terminate" => running_terminate, c"c16@0:8";
        "forceTerminate" => running_force_terminate, c"c16@0:8";
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_url_rejects_nil_and_text_without_a_scheme() {
        crate::bootstrap();
        let result = unsafe {
            open_url(
                std::ptr::null_mut(),
                objc::sel::get("openURL:"),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(result, 0);

        let url = corefoundation::url::new("not a URL");
        let contents = unsafe { corefoundation::url::as_url(url) }.unwrap();
        assert!(open_target(contents).is_none());
        unsafe { corefoundation::api::CFRelease(url) };
    }

    #[test]
    fn open_url_passes_web_urls_and_maps_file_urls() {
        crate::bootstrap();
        let class = objc::class::lookup(c"NSWorkspace").unwrap();
        assert!(class.method(objc::sel::get("openURL:")).is_some());

        let web = corefoundation::url::new("https://example.com/a?b=c");
        let contents = unsafe { corefoundation::url::as_url(web) }.unwrap();
        assert_eq!(
            open_target(contents),
            Some("https://example.com/a?b=c".to_string())
        );
        unsafe { corefoundation::api::CFRelease(web) };

        let file = corefoundation::url::new_file_url("/tmp/a file.txt", false);
        let contents = unsafe { corefoundation::url::as_url(file) }.unwrap();
        assert_eq!(
            open_target(contents),
            Some("file:///tmp/a%20file.txt".to_string())
        );
        unsafe { corefoundation::api::CFRelease(file) };
    }

    #[test]
    fn another_instance_answers_its_bundle_url() {
        crate::bootstrap();
        let object = object_for(&server::protocol::Application {
            pid: i32::MAX,
            bundle: "/Applications/Some App.app".into(),
            identifier: Some("com.example.app".into()),
            ..Default::default()
        });
        // SAFETY: `-bundleURL` takes no explicit arguments.
        let url = unsafe { running_bundle_url(object, objc::sel::get("bundleURL")) };
        assert!(!url.is_null());
        let contents = unsafe { corefoundation::url::as_url(url as _) }.unwrap();
        assert_eq!(
            open_target(contents),
            Some("file:///Applications/Some%20App.app/".to_string())
        );
        // SAFETY: as above.
        let hidden = unsafe { running_is_hidden(object, objc::sel::get("isHidden")) };
        assert_eq!(hidden, 0);
    }

    #[test]
    fn full_path_for_an_unregistered_application_is_nil() {
        crate::bootstrap();
        let name = foundation::string::from_str("No Such Application");
        // SAFETY: `-fullPathForApplication:` takes one `NSString`.
        let path = unsafe {
            full_path_for_application(
                std::ptr::null_mut(),
                objc::sel::get("fullPathForApplication:"),
                name as Id,
            )
        };
        assert!(path.is_null());
        // SAFETY: the string this test made.
        unsafe { corefoundation::api::CFRelease(name as _) };
    }

    #[test]
    fn shared_workspace_is_one_process_lifetime_object() {
        crate::bootstrap();
        let class =
            objc::class::ptr(objc::class::lookup(c"NSWorkspace").expect("NSWorkspace")) as Id;
        // SAFETY: `+sharedWorkspace` is `id (Class, SEL)`.
        let first = unsafe { shared_workspace(class, objc::sel::get("sharedWorkspace")) };
        let second = unsafe { shared_workspace(class, objc::sel::get("sharedWorkspace")) };
        assert!(!first.is_null());
        assert_eq!(first, second);
        // SAFETY: `-notificationCenter` takes no explicit arguments.
        let center = unsafe { notification_center(first, objc::sel::get("notificationCenter")) };
        assert!(!center.is_null());
        assert_eq!(center, foundation::notification::default_center_object());
    }

    #[test]
    fn a_file_type_icon_is_an_image_even_for_an_unknown_type() {
        crate::bootstrap();
        let kind = foundation::string::from_str("rosemary-no-such-type");
        // SAFETY: `-iconForFileType:` is `id (id, SEL, id)`.
        let icon = unsafe {
            icon_for_file_type(
                std::ptr::null_mut(),
                objc::sel::get("iconForFileType:"),
                kind,
            )
        };
        assert!(!icon.is_null());
        assert_eq!(crate::image::declared_size(icon).width, 32.0);
    }

    #[test]
    fn frontmost_application_is_this_process() {
        crate::bootstrap();
        // SAFETY: both take no explicit arguments.
        let frontmost = unsafe {
            frontmost_application(std::ptr::null_mut(), objc::sel::get("frontmostApplication"))
        };
        let current = unsafe {
            current_application(std::ptr::null_mut(), objc::sel::get("currentApplication"))
        };
        assert!(!frontmost.is_null());
        assert_eq!(frontmost, current);
        // SAFETY: `-processIdentifier` takes no explicit arguments.
        let pid = unsafe { process_identifier(frontmost, objc::sel::get("processIdentifier")) };
        assert_eq!(pid, std::process::id() as i32);
    }

    #[test]
    fn running_applications_lists_this_process() {
        crate::bootstrap();
        // SAFETY: both take no explicit arguments.
        let list = unsafe {
            workspace_running_applications(
                std::ptr::null_mut(),
                objc::sel::get("runningApplications"),
            )
        };
        let current = unsafe {
            current_application(std::ptr::null_mut(), objc::sel::get("currentApplication"))
        };
        // SAFETY: the answer is a CFArray.
        let array = unsafe { corefoundation::collections::array(list as *const _) }.unwrap();
        assert_eq!(
            array.values,
            vec![current as corefoundation::base::CFTypeRef]
        );
    }
}
