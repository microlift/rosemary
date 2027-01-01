//! The guest's WebKit classes, whose objects each stand for one of the host's.
//!
//! Each class takes its methods from the host class of the same name, by their
//! type encodings; a message sent to it is converted and sent on.
// FIXME (ACCURACY): an exception the host raises, as for a second handler of
// one name, ends the process instead of reaching the guest. A guest subclass's
// overrides of a web view's event methods are not called, as the host's view
// takes the events.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_void};
use std::sync::{Mutex, MutexGuard, OnceLock};

use foundation::geometry::NSRect;
use objc::class::Class;
use objc::object::Id;
use objc::sel::Sel;

use super::call::{self, Registers, Reply, entry_point};
use super::encoding::{Signature, Type};
use super::host::{self, HostId, HostSel, Retained, host_send};
use super::{value, view, wrapper};
use crate::guest::{self, Weak, warn_once};

/// The forwarded classes that are not views.
const CLASSES: &[&CStr] = &[
    c"WKWebViewConfiguration",
    c"WKProcessPool",
    c"WKPreferences",
    c"WKWebpagePreferences",
    c"WKUserContentController",
    c"WKUserScript",
    c"WKContentWorld",
    c"WKWebsiteDataStore",
    c"WKWebsiteDataRecord",
    c"WKHTTPCookieStore",
    c"WKNavigation",
    c"WKNavigationAction",
    c"WKNavigationResponse",
    c"WKFrameInfo",
    c"WKSecurityOrigin",
    c"WKWindowFeatures",
    c"WKScriptMessage",
    c"WKBackForwardList",
    c"WKBackForwardListItem",
    c"WKContentRuleList",
    c"WKContentRuleListStore",
    c"WKSnapshotConfiguration",
    c"WKPDFConfiguration",
    c"WKFindConfiguration",
    c"WKFindResult",
    c"WKOpenPanelParameters",
    c"WKDownload",
    c"WKURLSchemeTaskImpl",
    c"WebFrame",
    c"WebDataSource",
    c"WebPreferences",
    // FIXME (ACCURACY): WebKit1's DOM classes descend from this one, and a
    // node reaches the guest as a plain script object.
    c"WebScriptObject",
    c"WebUndefined",
    c"WebFramePolicyListener",
    c"WebBackForwardList",
    c"WebHistory",
    c"WebHistoryItem",
    c"WebResource",
    c"WebArchive",
];

/// The forwarded classes that are views.
const VIEWS: &[&CStr] = &[c"WKWebView", c"WebView", c"WebFrameView"];

pub fn classes() -> impl Iterator<Item = &'static CStr> {
    CLASSES.iter().chain(VIEWS).copied()
}

pub fn forwards(class: &str) -> bool {
    forwarded_name(class).is_some()
}

fn forwarded_name(class: &str) -> Option<&'static CStr> {
    classes().find(|name| name.to_bytes() == class.as_bytes())
}

// -- Counterparts ------------------------------------------------------------

struct Proxy {
    host: Retained,
    /// Cleared before the guest's `-dealloc` starts, so that an object on its
    /// way out is not handed back.
    guest: Weak,
    /// The wrappers the host holds weakly, by the selector that set them or
    /// the object behind them.
    wrappers: Vec<(Key, Retained)>,
}

#[derive(PartialEq)]
enum Key {
    Setter(Sel),
    Observer(usize),
}

#[derive(Default)]
struct Table {
    proxies: HashMap<usize, Proxy>,
    /// The guest object standing for each host object.
    guests: HashMap<usize, usize>,
}

// SAFETY: weak slots are only reached under the lock.
unsafe impl Send for Table {}

impl Table {
    fn insert(&mut self, guest: Id, weak: Weak, host: Retained) {
        self.guests.insert(host.get() as usize, guest as usize);
        self.proxies.insert(
            guest as usize,
            Proxy {
                host,
                guest: weak,
                wrappers: Vec::new(),
            },
        );
    }

    /// The guest object that already stands for `host`, autoreleased.
    fn existing(&mut self, host: HostId) -> Option<Id> {
        let guest = *self.guests.get(&(host as usize))?;
        let object = self.proxies.get_mut(&guest)?.guest.get();
        (!object.is_null()).then_some(object)
    }
}

fn table() -> MutexGuard<'static, Table> {
    static TABLE: OnceLock<Mutex<Table>> = OnceLock::new();
    TABLE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Make `guest` stand for `host`, whose reference it takes.
pub fn adopt(guest: Id, host: Retained) {
    let weak = weak_to(guest);
    table().insert(guest, weak, host);
}

/// As [`adopt`], unless another thread's object came to stand for `host`
/// first: that one is answered then, autoreleased.
fn adopt_unless_known(guest: Id, host: Retained) -> Option<Id> {
    let weak = weak_to(guest);
    let mut table = table();
    let known = table.existing(host.get());
    if known.is_none() {
        table.insert(guest, weak, host);
    }
    known
}

fn weak_to(guest: Id) -> Weak {
    let mut weak = Weak::new();
    weak.set(guest);
    weak
}

/// The host object `guest` stands for.
pub fn host_of(guest: Id) -> Option<HostId> {
    table()
        .proxies
        .get(&(guest as usize))
        .map(|proxy| proxy.host.get())
}

/// The guest object that stands for `host`, autoreleased and made if need be;
/// `None` where `host` is not of a forwarded class.
pub fn guest_for(host: HostId) -> Option<Result<Id, String>> {
    let known = table().existing(host);
    if let Some(object) = known {
        return Some(Ok(object));
    }
    // SAFETY: a live host object.
    let name = host::lineage(unsafe { host::class_of(host) }).find_map(forwarded_name)?;
    // A web view is only ever made by the guest, and holds its page's place in
    // a window: a second one cannot stand for it.
    if name == c"WKWebView" || name == c"WebView" {
        return Some(Err("a web view the program has let go of".to_string()));
    }
    let object = objc::object::create_instance(guest_class(name), 0);
    let object = match name == c"WebFrameView" {
        // SAFETY: `NSView`'s designated initializer.
        true => unsafe { view::init_guest_view(object, NSRect::default()) },
        false => object,
    };
    let known = adopt_unless_known(object, Retained::new(host));
    let object = objc::arc::autorelease(object);
    Some(Ok(known.unwrap_or(object)))
}

fn guest_class(name: &CStr) -> &'static Class {
    objc::class::lookup(name).expect("registered during bootstrap")
}

/// The forwarded class `class` is or descends from.
fn forwarded_class(class: &'static Class) -> Option<&'static Class> {
    class.chain().find(|class| {
        forwarded_name(class.name_str()).is_some_and(|name| std::ptr::eq(guest_class(name), *class))
    })
}

/// The host class that instances of the guest's `class` stand for instances of.
fn host_class(class: &'static Class) -> Option<HostId> {
    forwarded_class(class).map(|class| {
        host::class(forwarded_name(class.name_str()).expect("it is a forwarded class"))
    })
}

fn class_of(object: Id) -> &'static Class {
    // SAFETY: a receiver of one of the methods installed here.
    unsafe { objc::object::class_of(object) }.expect("an object of a forwarded class")
}

// -- Forwarding --------------------------------------------------------------

/// Whether a method's result belongs to its caller, by the naming rule.
fn returns_owned(name: &str) -> bool {
    let name = name.trim_start_matches('_');
    ["new", "copy", "mutableCopy", "alloc", "init"]
        .iter()
        .any(|family| {
            name.strip_prefix(family)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_lowercase()))
        })
}

fn is_initializer(name: &str) -> bool {
    name.trim_start_matches('_')
        .strip_prefix("init")
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_lowercase()))
}

/// What is sent where an argument object cannot be converted by its class.
fn convert_argument(
    receiver: Id,
    selector: Sel,
    signature: &Signature,
    index: usize,
    object: Id,
) -> Result<HostId, String> {
    // SAFETY: a registered selector's name.
    let name = unsafe { CStr::from_ptr(objc::sel::name(selector)) }.to_string_lossy();
    let keep = |key: Key, wrapper: Retained| {
        let host = wrapper.get();
        let mut table = table();
        if let Some(proxy) = table.proxies.get_mut(&(receiver as usize)) {
            proxy.wrappers.retain(|(known, _)| *known != key);
            proxy.wrappers.push((key, wrapper));
        }
        host
    };
    if index == 0 {
        if name.starts_with("set") && name.ends_with("elegate:") {
            if object.is_null() {
                return Ok(std::ptr::null_mut());
            }
            // A delegate is often a web view of a subclass, which has a
            // counterpart; the host must still call the guest's methods.
            return Ok(keep(Key::Setter(selector), wrapper::weak(object)));
        }
        let handler =
            name.starts_with("addScriptMessageHandler") || name.starts_with("setURLSchemeHandler");
        if handler && !object.is_null() {
            return Ok(host::autorelease(wrapper::strong(object).into_raw()));
        }
        if name == "addObserver:" || name == "removeObserver:" {
            let key = Key::Observer(object as usize);
            let known = table()
                .proxies
                .get(&(receiver as usize))
                .and_then(|proxy| proxy.wrappers.iter().find(|(known, _)| *known == key))
                .map(|(_, wrapper)| wrapper.get());
            return Ok(known.unwrap_or_else(|| keep(key, wrapper::weak(object))));
        }
    }
    let converted = value::to_host(object);
    let forwarded = forwarded_class(class_of(receiver));
    let of = |class: &str| forwarded.is_some_and(|known| known.name_str() == class);
    if converted.is_err() {
        if of("WebScriptObject")
            && let Some(wrapped) = wrapper::script(object)
        {
            return Ok(host::autorelease(wrapped.into_raw()));
        }
        // An action's sender, which WebKit ignores.
        let action = signature.returns == Type::Void
            && signature.arguments.len() == 1
            && !name.starts_with("set")
            && !name.starts_with("take");
        if action && (of("WKWebView") || of("WebView")) {
            return Ok(std::ptr::null_mut());
        }
    }
    converted
}

/// Send the message a guest sent a proxy, or a forwarded class, to its
/// counterpart.
fn forward(receiver: Id, selector: Sel, arguments: &Registers) -> Reply {
    let _pool = host::Pool::new();
    try_forward(receiver, selector, arguments).unwrap_or_else(|why| {
        // SAFETY: a registered selector's name.
        let name = unsafe { CStr::from_ptr(objc::sel::name(selector)) }.to_string_lossy();
        warn_once(&format!(
            "[{} {name}] did nothing: {why} is not forwarded",
            class_of(receiver).name_str()
        ));
        if is_initializer(&name) {
            objc::arc::release(receiver);
        }
        Reply::default()
    })
}

fn try_forward(receiver: Id, selector: Sel, arguments: &Registers) -> Result<Reply, String> {
    let host_selector = value::selector_to_host(selector);
    let name = host::name_of(host_selector).to_string_lossy();
    let class = class_of(receiver);
    if guest::tracing() {
        eprintln!("rosemary: webkit: [{} {name}]", class.name_str());
    }
    if class.is_meta() {
        // SAFETY: the receiver of a class method is a class.
        let class = unsafe { objc::class::from_ptr(receiver as *const Class) };
        let target = class.and_then(host_class).ok_or("an unknown class")?;
        return message(receiver, selector, host_selector, target, arguments, &name);
    }
    if let Some(target) = host_of(receiver) {
        return message(receiver, selector, host_selector, target, arguments, &name);
    }
    if !is_initializer(&name) {
        return Err("an object that was not initialized".to_string());
    }
    let target = host_class(class).ok_or("an unknown class")?;
    let signature = signature_of(target, host_selector)?;
    let arguments = call::to_host(&signature, arguments, |index, object| {
        convert_argument(receiver, selector, &signature, index, object)
    })?;
    // SAFETY: the host's own class, initialized as its method is declared.
    let made = unsafe {
        let allocated = host_send!(target, c"alloc"; HostId);
        call::method(
            host::entry(),
            allocated as usize,
            host_selector as usize,
            &arguments,
            &signature.returns,
        )
    };
    let made = Retained::owned(made.word as HostId);
    Ok(Reply {
        word: initialized(receiver, made) as usize,
        ..Reply::default()
    })
}

/// What an initializer returns once the host's made `host`.
pub fn initialized(receiver: Id, host: Retained) -> Id {
    let known = match host.get().is_null() {
        true => Some(std::ptr::null_mut()),
        false => table().existing(host.get()),
    };
    match known {
        Some(object) => {
            objc::arc::release(receiver);
            objc::arc::retain(object)
        }
        None => {
            adopt(receiver, host);
            receiver
        }
    }
}

fn signature_of(class: HostId, selector: HostSel) -> Result<Signature, String> {
    host::types_of(class, selector)
        .and_then(|types| Signature::method(types.to_bytes()))
        .ok_or_else(|| "a method the host does not have".to_string())
}

fn message(
    receiver: Id,
    selector: Sel,
    host_selector: HostSel,
    target: HostId,
    arguments: &Registers,
    name: &str,
) -> Result<Reply, String> {
    // SAFETY: a live host object or class.
    let signature = signature_of(unsafe { host::class_of(target) }, host_selector)?;
    let arguments = call::to_host(&signature, arguments, |index, object| {
        convert_argument(receiver, selector, &signature, index, object)
    })?;
    // SAFETY: the method's own encoding says how it is called.
    let reply = unsafe {
        call::method(
            host::entry(),
            target as usize,
            host_selector as usize,
            &arguments,
            &signature.returns,
        )
    };
    let owned = matches!(signature.returns, Type::Object(_)) && returns_owned(name);
    // The reference the host's caller was given.
    let _held = owned.then(|| Retained::owned(reply.word as HostId));
    let converted = call::result_to_guest(reply, &signature.returns)?;
    if owned {
        objc::arc::retain(converted.word as Id);
    }
    Ok(converted)
}

entry_point!(
    forward_word(receiver: Id, selector: Sel) -> usize,
    |arguments| forward(receiver, selector, &arguments).word
);

entry_point!(
    forward_double(receiver: Id, selector: Sel) -> f64,
    |arguments| forward(receiver, selector, &arguments).double
);

/// The structures of four doubles that properties are of: `CGRect` and
/// `NSEdgeInsets`, which are passed alike.
type Quad = NSRect;

fn is_quad(encoding: &str) -> bool {
    encoding.starts_with("{CGRect=") || encoding.starts_with("{NSEdgeInsets=")
}

/// The function that runs `selector` on `receiver`'s counterpart.
fn counterpart_method(receiver: Id, selector: Sel) -> Option<(HostId, HostSel, *const c_void)> {
    let target = host_of(receiver)?;
    let selector = value::selector_to_host(selector);
    // SAFETY: a live host object, whose class the method was copied from.
    unsafe {
        let method = host::instance_method(host::class_of(target), selector);
        (!method.is_null()).then(|| (target, selector, host::implementation(method)))
    }
}

unsafe extern "C" fn quad_getter(receiver: Id, selector: Sel) -> Quad {
    let Some((target, selector, method)) = counterpart_method(receiver, selector) else {
        return Quad::default();
    };
    // SAFETY: installed for methods of this prototype alone.
    unsafe {
        let f: unsafe extern "C" fn(HostId, HostSel) -> Quad = std::mem::transmute(method);
        f(target, selector)
    }
}

unsafe extern "C" fn quad_setter(receiver: Id, selector: Sel, value: Quad) {
    if let Some((target, selector, method)) = counterpart_method(receiver, selector) {
        // SAFETY: as `quad_getter`.
        unsafe {
            let f: unsafe extern "C" fn(HostId, HostSel, Quad) = std::mem::transmute(method);
            f(target, selector, value);
        }
    }
}

/// The function a guest class runs for a host method, if it can be carried.
fn forwarder(signature: &Signature) -> Option<*const c_void> {
    if signature.unsupported().is_none() {
        return Some(match signature.returns {
            Type::Double => forward_double as *const c_void,
            _ => forward_word as *const c_void,
        });
    }
    match (&signature.returns, signature.arguments.as_slice()) {
        (Type::Unsupported(encoding), []) if is_quad(encoding) => {
            Some(quad_getter as *const c_void)
        }
        (Type::Void, [Type::Unsupported(encoding)]) if is_quad(encoding) => {
            Some(quad_setter as *const c_void)
        }
        _ => None,
    }
}

// -- Classes -----------------------------------------------------------------

/// The protocols through which AppKit drives a view. The host's drives the
/// host's view, and the guest's must not do so as well.
const VIEW_PROTOCOLS: &[&CStr] = &[
    c"NSTextInputClient",
    c"NSTextInputTraits",
    c"NSDraggingDestination",
    c"NSDraggingSource",
    c"NSFilePromiseProviderDelegate",
    c"NSUserInterfaceValidations",
    c"NSMenuItemValidation",
    c"NSAccessibility",
    c"NSCoding",
];

pub fn install() {
    for &name in CLASSES {
        let class = corefoundation::base::abstract_class(name, None);
        install_methods(class, name, |_| true);
        crate::methods!(class, {
            "init" => forward_word, c"@16@0:8";
        });
        install_common(class, name);
    }
    let view = objc::class::lookup(c"NSView").expect("AppKit registers NSView");
    let host_view = host::class(c"NSView");
    for &name in VIEWS {
        // No storage of its own: a guest subclass lays its instance variables
        // out after `NSView`'s, so everything is kept beside the object.
        let class = corefoundation::base::abstract_class(name, Some(view));
        install_methods(class, name, |selector| {
            // SAFETY: a class and a selector of the host's.
            unsafe { host::instance_method(host_view, selector) }.is_null()
                && view.method(value::selector_to_guest(selector)).is_none()
                && !VIEW_PROTOCOLS
                    .iter()
                    .any(|protocol| host::protocol_method_types(protocol, selector).is_some())
        });
        install_common(class, name);
    }
}

fn install_methods(class: &'static Class, name: &CStr, wanted: impl Fn(HostSel) -> bool) {
    let host = host::class(name);
    if host.is_null() {
        return;
    }
    let root = host::class(c"NSObject");
    // SAFETY: two classes of the host's.
    let metaclass = unsafe { host::class_of(host) };
    for (from, root, to) in [
        (host, root, class),
        // SAFETY: as above.
        (
            metaclass,
            unsafe { host::class_of(root) },
            class.metaclass(),
        ),
    ] {
        for (selector, types) in host::methods_of(from) {
            // SAFETY: a class and a selector.
            let inherited = !unsafe { host::instance_method(root, selector) }.is_null();
            // Compiler-made members, such as `.cxx_destruct`.
            let hidden = host::name_of(selector).to_bytes().starts_with(b".");
            if inherited || hidden || !wanted(selector) {
                continue;
            }
            let implementation =
                Signature::method(types.to_bytes()).and_then(|signature| forwarder(&signature));
            if let Some(implementation) = implementation {
                to.replace_method(value::selector_to_guest(selector), implementation, types);
            }
        }
    }
}

/// What every forwarded class answers itself.
fn install_common(class: &'static Class, name: &CStr) {
    crate::methods!(class, {
        "dealloc" => dealloc, c"v16@0:8";
        "setValue:forKey:" => set_value_for_key, c"v32@0:8@16@24";
        "valueForKey:" => value_for_key, c"@24@0:8@16";
    });
    let host = host::class(name);
    let copies =
        !host.is_null() && host::types_of(host, host::selector(c"copyWithZone:")).is_some();
    if copies {
        crate::methods!(class, {
            "copyWithZone:" => copy_with_zone, c"@24@0:8^{_NSZone=}16";
        });
    }
}

/// The method `receiver` would run were its class not forwarded.
pub fn inherited(receiver: Id, selector: Sel) -> Option<*const c_void> {
    let mut class = forwarded_class(class_of(receiver))?;
    while forwards(class.name_str()) {
        class = class.superclass()?;
    }
    class.method(selector).map(|method| method.implementation())
}

unsafe extern "C" fn dealloc(receiver: Id, selector: Sel) {
    view::forget(receiver);
    let proxy = {
        let mut table = table();
        let proxy = table.proxies.remove(&(receiver as usize));
        if let Some(proxy) = &proxy {
            let host = proxy.host.get() as usize;
            // Another object may stand for the same one by now.
            if table.guests.get(&host) == Some(&(receiver as usize)) {
                table.guests.remove(&host);
            }
        }
        proxy
    };
    // Outside the lock, as the host may call back from its own `-dealloc`.
    drop(proxy);
    match inherited(receiver, selector) {
        // SAFETY: `-dealloc` is `void (id, SEL)`.
        Some(method) => unsafe {
            let f: unsafe extern "C" fn(Id, Sel) = std::mem::transmute(method);
            f(receiver, selector);
        },
        None => objc::arc::finalize(receiver),
    }
}

unsafe extern "C" fn copy_with_zone(receiver: Id, _sel: Sel, _zone: *const c_void) -> Id {
    let _pool = host::Pool::new();
    let Some(host) = host_of(receiver) else {
        return std::ptr::null_mut();
    };
    // SAFETY: installed where the host's class copies.
    let copy = Retained::owned(unsafe { host_send!(host, c"copy"; HostId) });
    match guest_for(copy.get()) {
        Some(Ok(object)) => objc::arc::retain(object),
        _ => std::ptr::null_mut(),
    }
}

// -- Key-value coding --------------------------------------------------------

/// Whether the host's object answers any of `accessors`, each a pattern whose
/// `*` is the key and whose `+` is the key capitalized. A view's own accessors
/// are the guest's `NSView`'s.
fn host_accessor(receiver: Id, key: &str, accessors: &[&str]) -> Option<HostId> {
    let host = host_of(receiver)?;
    let mut letters = key.chars();
    let capitalized: String = letters.next()?.to_uppercase().chain(letters).collect();
    let view = host::class(c"NSView");
    accessors
        .iter()
        .any(|accessor| {
            let name = accessor.replace('*', key).replace('+', &capitalized);
            let Ok(name) = CString::new(name) else {
                return false;
            };
            let selector = host::selector(&name);
            // SAFETY: a live host object, and classes.
            unsafe {
                let class = host::class_of(host);
                !host::instance_method(class, selector).is_null()
                    && (!host::is_kind(host, c"NSView")
                        || host::instance_method(view, selector).is_null())
            }
        })
        .then_some(host)
}

/// Whether a class of the guest's own, below the forwarded one, has one of the
/// accessors.
fn guest_accessor(receiver: Id, key: &str, accessors: &[&str]) -> bool {
    let mut letters = key.chars();
    let capitalized: String = letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default();
    class_of(receiver)
        .chain()
        .take_while(|class| !forwards(class.name_str()))
        .any(|class| {
            accessors.iter().any(|accessor| {
                let name = accessor.replace('*', key).replace('+', &capitalized);
                class.own_method(objc::sel::get(&name)).is_some()
            })
        })
}

fn is_script_object(receiver: Id) -> bool {
    forwarded_class(class_of(receiver)).is_some_and(|c| c.name_str() == "WebScriptObject")
}

/// The counterpart to send a key-value message to; script objects take any key.
fn keyed(receiver: Id, key: &str, accessors: &[&str]) -> Option<HostId> {
    if is_script_object(receiver) {
        return host_of(receiver);
    }
    if guest_accessor(receiver, key, accessors) {
        return None;
    }
    host_accessor(receiver, key, accessors)
}

unsafe extern "C" fn set_value_for_key(receiver: Id, selector: Sel, value: Id, key: Id) {
    let text = guest::text_of(key);
    let Some(host) = keyed(receiver, &text, &["set+:", "_set+:"]) else {
        if let Some(method) = inherited(receiver, selector) {
            // SAFETY: `-setValue:forKey:` is `void (id, SEL, id, id)`.
            unsafe {
                let f: unsafe extern "C" fn(Id, Sel, Id, Id) = std::mem::transmute(method);
                f(receiver, selector, value, key);
            }
        }
        return;
    };
    let _pool = host::Pool::new();
    let signature = Signature {
        returns: Type::Void,
        arguments: vec![Type::Object(None); 2],
    };
    match convert_argument(receiver, selector, &signature, 0, value) {
        // SAFETY: the host's object, which has a setter for the key.
        Ok(value) => unsafe {
            host_send!(host, c"setValue:forKey:",
                value => HostId, value::host_string(&text) => HostId; ());
        },
        Err(what) => warn_once(&format!(
            "the value for {text:?} was not set: {what} is not forwarded"
        )),
    }
}

unsafe extern "C" fn value_for_key(receiver: Id, selector: Sel, key: Id) -> Id {
    let text = guest::text_of(key);
    let accessors = &["get+", "*", "is+", "_get+", "_*", "_is+"];
    let Some(host) = keyed(receiver, &text, accessors) else {
        return inherited(receiver, selector).map_or(std::ptr::null_mut(), |method| {
            // SAFETY: `-valueForKey:` is `id (id, SEL, id)`.
            unsafe {
                let f: unsafe extern "C" fn(Id, Sel, Id) -> Id = std::mem::transmute(method);
                f(receiver, selector, key)
            }
        });
    };
    let _pool = host::Pool::new();
    // SAFETY: the host's object, which has a getter for the key.
    let value =
        unsafe { host_send!(host, c"valueForKey:", value::host_string(&text) => HostId; HostId) };
    value::to_guest(value).unwrap_or_else(|what| {
        warn_once(&format!(
            "the value for {text:?} reads as nil: {what} is not forwarded"
        ));
        std::ptr::null_mut()
    })
}
