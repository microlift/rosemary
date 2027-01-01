//! Guest objects as the host's WebKit sees them: delegates, message and scheme
//! handlers, observers, and objects given to a page's script.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Mutex, MutexGuard, OnceLock};

use objc::object::Id;

use super::call::{self, Registers};
use super::encoding::{DOUBLES, Signature, Type, WORDS};
use super::host::{self, HostId, HostSel, Retained, host_send};
use super::value;
use crate::guest::{self, Weak, warn_once};

enum Held {
    /// As WebKit holds a delegate: nil once the guest's object is gone.
    Weak(Weak),
    Strong(usize),
}

// SAFETY: references are counted atomically, and a weak slot is only reached
// under the table's lock.
unsafe impl Send for Held {}

impl Drop for Held {
    fn drop(&mut self) {
        if let Held::Strong(object) = *self {
            host::on_main(move || call::in_guest(|| objc::arc::release(object as Id)));
        }
    }
}

/// The object behind each wrapper.
fn table() -> MutexGuard<'static, HashMap<usize, Held>> {
    static TABLE: OnceLock<Mutex<HashMap<usize, Held>>> = OnceLock::new();
    TABLE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn make(class: HostId, held: Held) -> Retained {
    // SAFETY: a subclass of `NSObject` made here.
    let wrapper = Retained::owned(unsafe { host_send!(class, c"new"; HostId) });
    table().insert(wrapper.get() as usize, held);
    wrapper
}

/// A wrapper that does not keep `object` alive.
pub fn weak(object: Id) -> Retained {
    let mut slot = Weak::new();
    slot.set(object);
    make(class(), Held::Weak(slot))
}

/// A wrapper that keeps `object` alive.
pub fn strong(object: Id) -> Retained {
    make(class(), Held::Strong(objc::arc::retain(object) as usize))
}

/// The object behind `wrapper`, autoreleased, which is nil once it is gone;
/// `None` where this is not a wrapper.
pub fn guest_of(wrapper: HostId) -> Option<Id> {
    Some(match table().get_mut(&(wrapper as usize))? {
        Held::Weak(slot) => slot.get(),
        Held::Strong(object) => objc::arc::autorelease(objc::arc::retain(*object as Id)),
    })
}

fn guest_class_of(object: Id) -> Option<&'static objc::class::Class> {
    // SAFETY: nil or a live object of the guest's.
    (!object.is_null()).then(|| unsafe { objc::object::class_of(object) })?
}

// -- Signatures --------------------------------------------------------------

/// The protocols whose methods say what their blocks take.
const PROTOCOLS: &[&CStr] = &[
    c"WKNavigationDelegate",
    c"WKUIDelegate",
    c"WKURLSchemeHandler",
    c"WKScriptMessageHandler",
    c"WKScriptMessageHandlerWithReply",
    c"WKHTTPCookieStoreObserver",
    c"WKDownloadDelegate",
];

/// Methods with a block, of protocols WebKit itself does not reference, which
/// leaves the runtime without a description of them.
const UNDESCRIBED: &[(&CStr, &CStr)] = &[
    (
        c"userContentController:didReceiveScriptMessage:replyHandler:",
        c"v@:@\"WKUserContentController\"@\"WKScriptMessage\"@?<v@?@@\"NSString\">",
    ),
    (
        c"download:decideDestinationUsingResponse:suggestedFilename:completionHandler:",
        c"v@:@\"WKDownload\"@\"NSURLResponse\"@\"NSString\"@?<v@?@\"NSURL\">",
    ),
    (
        c"download:willPerformHTTPRedirection:newRequest:decisionHandler:",
        c"v@:@\"WKDownload\"@\"NSHTTPURLResponse\"@\"NSURLRequest\"@?<v@?q>",
    ),
];

/// How the host will call `object`'s method `selector`, where it has one.
fn encoding(object: Id, selector: HostSel) -> Option<&'static CStr> {
    let name = host::name_of(selector);
    PROTOCOLS
        .iter()
        .find_map(|protocol| host::protocol_method_types(protocol, selector))
        .or_else(|| {
            UNDESCRIBED
                .iter()
                .find(|(method, _)| *method == name)
                .map(|(_, types)| *types)
        })
        .or_else(|| {
            let method = guest_class_of(object)?.method(objc::sel::register(name))?;
            let types = method.types();
            // SAFETY: a method's encoding lives as long as its class, and the
            // object answering this keeps its class.
            (!types.is_null()).then(|| unsafe { CStr::from_ptr(types) })
        })
}

/// What keeps a call of this signature from being carried across.
fn refusal(signature: &Signature) -> Option<String> {
    signature.unsupported().or_else(|| {
        signature
            .arguments
            .iter()
            .find_map(|argument| match argument {
                Type::Object(Some(class)) if !value::crosses(class) => Some(class.clone()),
                Type::Block(Some(block)) => refusal(block),
                Type::Block(None) => Some("a block of unknown signature".to_string()),
                _ => None,
            })
    })
}

// -- The wrapper class -------------------------------------------------------

fn class() -> HostId {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| {
        let class = subclass(host::class(c"NSObject"), c"RosemaryGuestObject");
        let methods: [(&CStr, *const c_void, &CStr); 5] = [
            (c"respondsToSelector:", responds as *const c_void, c"B@::"),
            (
                c"methodSignatureForSelector:",
                method_signature as *const c_void,
                c"@@::",
            ),
            (c"forwardInvocation:", forward as *const c_void, c"v@:@"),
            (c"description", description as *const c_void, c"@@:"),
            (c"dealloc", dealloc as *const c_void, c"v@:"),
        ];
        for (selector, implementation, types) in methods {
            add(class, selector, implementation, types);
        }
        // SAFETY: the pair allocated above.
        unsafe { host::register_class(class) };
        class as usize
    }) as HostId
}

fn subclass(superclass: HostId, name: &CStr) -> HostId {
    // SAFETY: a class and a name; no other class is called this.
    let class = unsafe { host::allocate_class(superclass, name.as_ptr(), 0) };
    assert!(
        !class.is_null(),
        "{name:?} is already a class of the host's"
    );
    class
}

fn add(class: HostId, selector: &CStr, implementation: *const c_void, types: &CStr) {
    // SAFETY: a function of the prototype `types` describes.
    unsafe {
        host::add_method(
            class,
            host::selector(selector),
            implementation,
            types.as_ptr(),
        )
    };
}

extern "C" fn responds(wrapper: HostId, _sel: HostSel, selector: HostSel) -> bool {
    if selector.is_null() {
        return false;
    }
    // SAFETY: the wrapper's class.
    if !unsafe { host::instance_method(host::class_of(wrapper), selector) }.is_null() {
        return true;
    }
    call::in_guest(|| {
        let Some(object) = guest_of(wrapper) else {
            return false;
        };
        let name = host::name_of(selector).to_string_lossy();
        if !guest::responds(object, &name) {
            return false;
        }
        let refusal = match encoding(object, selector).map(|e| Signature::method(e.to_bytes())) {
            Some(Some(signature)) => refusal(&signature),
            _ => Some("a method of unknown signature".to_string()),
        };
        if let Some(what) = &refusal {
            warn_once(&format!("-{name} is not called: {what} is not forwarded"));
        }
        refusal.is_none()
    })
}

extern "C" fn method_signature(wrapper: HostId, _sel: HostSel, selector: HostSel) -> HostId {
    let types = call::in_guest(|| {
        guest_of(wrapper)
            .and_then(|object| encoding(object, selector))
            // The object went away after the host asked whether it responds. A
            // message to nil does nothing, and so does `forward`.
            .unwrap_or(c"v@:")
    });
    // SAFETY: `+signatureWithObjCTypes:` takes a C string it copies.
    unsafe {
        host_send!(host::class(c"NSMethodSignature"), c"signatureWithObjCTypes:",
            types.as_ptr() => *const c_char; HostId)
    }
}

/// The first two arguments of an invocation are the receiver and selector.
const IMPLICIT_ARGUMENTS: isize = 2;

extern "C" fn forward(wrapper: HostId, _sel: HostSel, invocation: HostId) {
    // SAFETY: the invocation being forwarded, whose signature came from
    // `method_signature`; each argument is read into room for the largest.
    unsafe {
        let selector = host_send!(invocation, c"selector"; HostSel);
        let name = host::name_of(selector);
        call::in_guest(|| {
            let object = guest_of(wrapper).unwrap_or(std::ptr::null_mut());
            let Some(signature) = encoding(object, selector)
                .filter(|_| !object.is_null())
                .and_then(|types| Signature::method(types.to_bytes()))
            else {
                return;
            };
            let mut arguments = Registers::default();
            let (mut words, mut doubles) = (0, 0);
            for (index, ty) in signature.arguments.iter().enumerate() {
                let (slot, used): (*mut c_void, _) = match ty {
                    Type::Double | Type::Pair => {
                        let used = if *ty == Type::Pair { 2 } else { 1 };
                        if doubles + used > DOUBLES {
                            return;
                        }
                        ((&raw mut arguments.doubles[doubles]).cast(), (0, used))
                    }
                    _ if words == WORDS => return,
                    _ => ((&raw mut arguments.words[words]).cast(), (1, 0)),
                };
                host_send!(invocation, c"getArgument:atIndex:",
                    slot => *mut c_void, index as isize + IMPLICIT_ARGUMENTS => isize; ());
                words += used.0;
                doubles += used.1;
            }
            match perform(object, name, &signature, &arguments) {
                Ok(reply) => {
                    let result: *const c_void = match signature.returns {
                        Type::Void => return,
                        Type::Double => (&raw const reply.double).cast(),
                        _ => (&raw const reply.word).cast(),
                    };
                    host_send!(invocation, c"setReturnValue:",
                        result.cast_mut() => *mut c_void; ());
                }
                Err(what) => warn_once(&format!(
                    "-{} was not called: {what} is not forwarded",
                    name.to_string_lossy()
                )),
            }
        });
    }
}

/// Send `object` a message with a host call's arguments.
fn perform(
    object: Id,
    name: &CStr,
    signature: &Signature,
    arguments: &Registers,
) -> Result<call::Reply, String> {
    let mut blocks = Vec::new();
    let arguments = call::to_guest(signature, arguments, &mut blocks)?;
    // SAFETY: a live object, sent what its own or its protocol's encoding says.
    let reply = unsafe {
        call::method(
            objc::msg::entry(),
            object as usize,
            objc::sel::register(name) as usize,
            &arguments,
            &signature.returns,
        )
    };
    call::result_to_host(reply, &signature.returns)
}

extern "C" fn description(wrapper: HostId, _sel: HostSel) -> HostId {
    let text = call::in_guest(|| {
        guest_class_of(guest_of(wrapper).unwrap_or(std::ptr::null_mut()))
            .map_or("nil", |class| class.name_str())
            .to_string()
    });
    value::host_string(&format!("<{text}>"))
}

extern "C" fn dealloc(wrapper: HostId, sel: HostSel) {
    // Dropped after the lock is, as that may run the guest's `-dealloc`.
    let held = table().remove(&(wrapper as usize));
    drop(held);
    // SAFETY: the superclass's `-dealloc`, which is `void (id, SEL)`.
    unsafe {
        let inherited = host::instance_method(host::class(c"NSObject"), sel);
        let f: unsafe extern "C" fn(HostId, HostSel) =
            std::mem::transmute(host::implementation(inherited));
        f(wrapper, sel);
    }
}

// -- Objects given to script -------------------------------------------------

/// What a class answers to say which of its members script can reach.
/// `isSelectorExcludedFromWebScript:` and `isKeyExcludedFromWebScript:` return
/// a `BOOL`; the other two, a name.
const SCRIPT_POLICY: [(&CStr, &CStr); 4] = [
    (c"isSelectorExcludedFromWebScript:", c"B@::"),
    (c"webScriptNameForSelector:", c"@@::"),
    (c"isKeyExcludedFromWebScript:", c"B@:r*"),
    (c"webScriptNameForKey:", c"@@:r*"),
];

/// A wrapper whose class lists the methods of `object`'s, as WebKit1 binds an
/// object to a page by its class's method list. Keeps `object` alive.
// FIXME (ACCURACY): instance variables are not listed, so script sees methods
// but no properties.
pub fn script(object: Id) -> Option<Retained> {
    let class = guest_class_of(object)?;
    Some(make(
        script_class(class),
        Held::Strong(objc::arc::retain(object) as usize),
    ))
}

fn script_class(guest: &'static objc::class::Class) -> HostId {
    static CLASSES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
    let mut classes = CLASSES.lock().unwrap_or_else(|e| e.into_inner());
    let key = std::ptr::from_ref(guest) as usize;
    if let Some((_, class)) = classes.iter().find(|(known, _)| *known == key) {
        return *class as HostId;
    }
    let name = CString::new(format!("RosemaryScript_{}", guest.name_str()))
        .expect("a class name has no NUL");
    let made = subclass(class(), &name);
    for class in guest.chain().take_while(|c| c.name_str() != "NSObject") {
        for method in class.own_methods() {
            // SAFETY: a registered method's name and encoding.
            let (selector, types) = unsafe {
                if method.types().is_null() {
                    continue;
                }
                (
                    CStr::from_ptr(objc::sel::name(method.sel)),
                    CStr::from_ptr(method.types()),
                )
            };
            // The wrapper's own, above all `-dealloc`.
            let own = unsafe {
                host::instance_method(host::class(c"NSObject"), host::selector(selector))
            };
            if own.is_null() {
                add(made, selector, host::forwarder(), types);
            }
        }
    }
    // SAFETY: the pair allocated above; class methods go on its metaclass.
    unsafe {
        for (selector, types) in SCRIPT_POLICY {
            if guest
                .metaclass()
                .method(objc::sel::register(selector))
                .is_some()
            {
                add(
                    host::class_of(made),
                    selector,
                    script_policy as *const c_void,
                    types,
                );
            }
        }
        host::register_class(made);
    }
    classes.push((key, made as usize));
    made
}

/// Any of [`SCRIPT_POLICY`], asked of the guest's class.
extern "C" fn script_policy(class: HostId, selector: HostSel, subject: *const c_void) -> usize {
    let name = host::name_of(selector);
    let guest = host::lineage(class)
        .next()
        .and_then(|name| name.strip_prefix("RosemaryScript_"))
        .and_then(|name| objc::class::lookup(&CString::new(name).ok()?));
    let Some(guest) = guest else { return 0 };
    let by_selector = name.to_string_lossy().contains("Selector");
    call::in_guest(|| {
        let subject = match by_selector {
            true => value::selector_to_guest(subject) as usize,
            false => subject as usize,
        };
        // SAFETY: a class method the guest declares, which takes one pointer.
        let answer = unsafe {
            let send: unsafe extern "C" fn(Id, objc::sel::Sel, usize) -> usize =
                std::mem::transmute(objc::msg::entry());
            send(
                objc::class::ptr(guest) as Id,
                objc::sel::register(name),
                subject,
            )
        };
        match name.to_bytes().starts_with(b"is") {
            true => usize::from(answer as u8 != 0),
            false => value::to_host(answer as Id).map_or(0, |name| name as usize),
        }
    })
}
