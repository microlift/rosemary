//! The host's Objective-C runtime, whichever one the guest has.

use std::ffi::{CStr, c_char, c_void};

/// An object, or class, of the host's runtime. Never handed to the guest.
pub type HostId = *mut c_void;
pub type HostSel = *const c_void;
pub type HostMethod = *const c_void;
pub type HostProtocol = *const c_void;

/// `struct objc_method_description`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MethodDescription {
    pub name: HostSel,
    pub types: *const c_char,
}

#[link(name = "objc")]
unsafe extern "C" {
    #[link_name = "objc_getClass"]
    fn get_class(name: *const c_char) -> HostId;
    #[link_name = "objc_getProtocol"]
    fn get_protocol(name: *const c_char) -> HostProtocol;
    #[link_name = "sel_registerName"]
    fn register_name(name: *const c_char) -> HostSel;
    #[link_name = "sel_getName"]
    fn selector_name(selector: HostSel) -> *const c_char;
    #[link_name = "objc_msgSend"]
    fn msg_send();
    #[link_name = "objc_retain"]
    fn retain_object(object: HostId) -> HostId;
    #[link_name = "objc_release"]
    fn release_object(object: HostId);
    #[link_name = "objc_autorelease"]
    fn autorelease_object(object: HostId) -> HostId;
    #[link_name = "objc_autoreleasePoolPush"]
    fn pool_push() -> *mut c_void;
    #[link_name = "objc_autoreleasePoolPop"]
    fn pool_pop(token: *mut c_void);
    #[link_name = "object_getClass"]
    pub fn class_of(object: HostId) -> HostId;
    #[link_name = "class_getSuperclass"]
    pub fn superclass_of(class: HostId) -> HostId;
    #[link_name = "class_copyMethodList"]
    fn copy_method_list(class: HostId, count: *mut u32) -> *mut HostMethod;
    #[link_name = "class_getInstanceMethod"]
    pub fn instance_method(class: HostId, selector: HostSel) -> HostMethod;
    #[link_name = "method_getName"]
    fn method_name(method: HostMethod) -> HostSel;
    #[link_name = "method_getImplementation"]
    pub fn implementation(method: HostMethod) -> *const c_void;
    #[link_name = "class_getName"]
    fn get_class_name(class: HostId) -> *const c_char;
    #[link_name = "objc_retainBlock"]
    pub fn retain_block(block: HostId) -> HostId;
    #[link_name = "method_getTypeEncoding"]
    fn method_types(method: HostMethod) -> *const c_char;
    #[link_name = "objc_allocateClassPair"]
    pub fn allocate_class(superclass: HostId, name: *const c_char, extra: usize) -> HostId;
    #[link_name = "objc_registerClassPair"]
    pub fn register_class(class: HostId);
    #[link_name = "class_addMethod"]
    pub fn add_method(
        class: HostId,
        selector: HostSel,
        implementation: *const c_void,
        types: *const c_char,
    ) -> bool;
    #[link_name = "protocol_getMethodDescription"]
    fn protocol_method(
        protocol: HostProtocol,
        selector: HostSel,
        required: bool,
        instance: bool,
    ) -> MethodDescription;
    /// Private, and what gives a protocol method's block arguments their
    /// signatures; `NSXPCInterface` is built on it.
    #[link_name = "_protocol_getMethodTypeEncoding"]
    fn protocol_types(
        protocol: HostProtocol,
        selector: HostSel,
        required: bool,
        instance: bool,
    ) -> *const c_char;
    #[link_name = "_objc_msgForward"]
    fn forward_entry();
}

/// Load the host's WebKit, which brings AppKit with it. Not linked, so that only
/// a guest that uses WebKit pays for it.
pub fn load() -> bool {
    const PATH: &CStr = c"/System/Library/Frameworks/WebKit.framework/WebKit";
    // SAFETY: a system framework, whose initializers run here as in any program.
    !unsafe { libc::dlopen(PATH.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL) }.is_null()
}

/// `objc_msgSend`, to be cast to a method's own signature.
pub fn entry() -> *const c_void {
    msg_send as unsafe extern "C" fn() as *const c_void
}

/// The `IMP` that puts a message through `-forwardInvocation:`.
pub fn forwarder() -> *const c_void {
    forward_entry as unsafe extern "C" fn() as *const c_void
}

/// Send a message to a host object:
/// `host_send!(receiver, c"selector:", argument => Type, ...; Return)`.
///
/// # Safety
///
/// The receiver must be nil or a live host object, and the types the
/// prototype of the method that will run.
macro_rules! host_send {
    ($receiver:expr, $sel:literal $(, $arg:expr => $ty:ty)* ; $ret:ty) => {{
        let f: unsafe extern "C" fn(
            $crate::mac::host::HostId,
            $crate::mac::host::HostSel
            $(, $ty)*
        ) -> $ret = std::mem::transmute($crate::mac::host::entry());
        f($receiver, $crate::mac::host::selector($sel) $(, $arg)*)
    }};
}
pub(super) use host_send;

pub fn class(name: &CStr) -> HostId {
    // SAFETY: a NUL-terminated name.
    unsafe { get_class(name.as_ptr()) }
}

pub fn selector(name: &CStr) -> HostSel {
    // SAFETY: a NUL-terminated name.
    unsafe { register_name(name.as_ptr()) }
}

pub fn name_of(selector: HostSel) -> &'static CStr {
    // SAFETY: a registered selector, whose name lives as long as the process.
    unsafe { CStr::from_ptr(selector_name(selector)) }
}

/// The type encoding of the method `class` answers `selector` with.
pub fn types_of(class: HostId, selector: HostSel) -> Option<&'static CStr> {
    // SAFETY: a class, and the method it has, whose encoding lives with it.
    unsafe {
        let method = instance_method(class, selector);
        if method.is_null() {
            return None;
        }
        let types = method_types(method);
        (!types.is_null()).then(|| CStr::from_ptr(types))
    }
}

/// `class` and its superclasses, by name.
pub fn lineage(class: HostId) -> impl Iterator<Item = &'static str> {
    let mut next = class;
    std::iter::from_fn(move || {
        if next.is_null() {
            return None;
        }
        // SAFETY: a class, whose name lives as long as it does.
        let name = unsafe { CStr::from_ptr(get_class_name(next)) };
        next = unsafe { superclass_of(next) };
        Some(name.to_str().unwrap_or_default())
    })
}

/// Each method `class` itself declares: its selector and type encoding.
pub fn methods_of(class: HostId) -> Vec<(HostSel, &'static CStr)> {
    let mut count = 0;
    // SAFETY: a class, or nil, which has no methods; the list is ours to free
    // and the methods are the class's.
    unsafe {
        let list = copy_method_list(class, &mut count);
        if list.is_null() {
            return Vec::new();
        }
        let methods = std::slice::from_raw_parts(list, count as usize)
            .iter()
            .filter(|&&method| !method_types(method).is_null())
            .map(|&method| (method_name(method), CStr::from_ptr(method_types(method))))
            .collect();
        libc::free(list.cast());
        methods
    }
}

/// The encoding of an instance method `protocol` declares, block signatures
/// included.
pub fn protocol_method_types(protocol: &CStr, selector: HostSel) -> Option<&'static CStr> {
    // SAFETY: a name, then a protocol this found.
    unsafe {
        let protocol = get_protocol(protocol.as_ptr());
        if protocol.is_null() {
            return None;
        }
        [true, false].into_iter().find_map(|required| {
            if protocol_method(protocol, selector, required, true)
                .name
                .is_null()
            {
                return None;
            }
            let types = protocol_types(protocol, selector, required, true);
            (!types.is_null()).then(|| CStr::from_ptr(types))
        })
    }
}

pub fn is_main_thread() -> bool {
    // SAFETY: takes nothing.
    unsafe { libc::pthread_main_np() != 0 }
}

/// Run `work` on the main thread: now when this is it, and otherwise when its
/// run loop next turns.
pub fn on_main(work: impl FnOnce() + 'static) {
    if is_main_thread() {
        return work();
    }
    extern "C" fn run(context: *mut c_void) {
        // SAFETY: the box leaked below, run once.
        unsafe { Box::from_raw(context.cast::<Box<dyn FnOnce()>>())() };
    }
    type Work = extern "C" fn(*mut c_void);
    let work: Box<Box<dyn FnOnce()>> = Box::new(Box::new(work));
    // SAFETY: libdispatch is part of every process. The main queue is an object
    // rather than a pointer to one, and `run` takes the context back.
    unsafe {
        let queue = libc::dlsym(libc::RTLD_DEFAULT, c"_dispatch_main_q".as_ptr());
        let send = libc::dlsym(libc::RTLD_DEFAULT, c"dispatch_async_f".as_ptr());
        assert!(!queue.is_null() && !send.is_null(), "no libdispatch");
        let send: unsafe extern "C" fn(*const c_void, *mut c_void, Work) =
            std::mem::transmute(send);
        send(queue, Box::into_raw(work).cast(), run);
    }
}

/// A reference to a host object.
pub struct Retained(HostId);

// SAFETY: a reference count is atomic, and the last release is sent to the
// main thread, where WebKit's objects have to be destroyed.
unsafe impl Send for Retained {}

impl Retained {
    /// Retain `object`.
    pub fn new(object: HostId) -> Retained {
        // SAFETY: nil or a live object.
        Retained(unsafe { retain_object(object) })
    }

    /// Take over a reference the caller owns.
    pub fn owned(object: HostId) -> Retained {
        Retained(object)
    }

    pub fn get(&self) -> HostId {
        self.0
    }

    /// Give the reference to the caller.
    pub fn into_raw(self) -> HostId {
        let object = self.0;
        std::mem::forget(self);
        object
    }
}

impl Drop for Retained {
    fn drop(&mut self) {
        let object = self.0 as usize;
        if object != 0 {
            // SAFETY: the reference this held.
            on_main(move || unsafe { release_object(object as HostId) });
        }
    }
}

/// Give a reference the caller owns to the current pool.
pub fn autorelease(object: HostId) -> HostId {
    // SAFETY: nil or an owned reference.
    unsafe { autorelease_object(object) }
}

/// A host autorelease pool.
pub struct Pool(*mut c_void);

impl Pool {
    pub fn new() -> Pool {
        // SAFETY: popped by this value's drop, on this thread.
        Pool(unsafe { pool_push() })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: the pool this pushed.
        unsafe { pool_pop(self.0) };
    }
}

pub fn is_kind(object: HostId, class_name: &CStr) -> bool {
    let class = class(class_name);
    // SAFETY: a live object, and a class.
    !object.is_null()
        && !class.is_null()
        && unsafe { host_send!(object, c"isKindOfClass:", class => HostId; bool) }
}

/// The name of an object's class, for a diagnostic.
pub fn class_name(object: HostId) -> String {
    #[link(name = "objc")]
    unsafe extern "C" {
        #[link_name = "object_getClassName"]
        fn object_class_name(object: HostId) -> *const c_char;
    }
    // SAFETY: nil or a live object; the name is the class's.
    unsafe { CStr::from_ptr(object_class_name(object)) }
        .to_string_lossy()
        .into_owned()
}
