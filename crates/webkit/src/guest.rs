//! Guest objects and values, as every web engine here needs them.

use std::sync::OnceLock;

use objc::object::Id;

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

/// A zeroing weak reference, boxed so that its slot keeps its address while
/// the view list moves.
pub(crate) struct Weak(Box<Id>);

impl Weak {
    pub fn new() -> Weak {
        Weak(Box::new(std::ptr::null_mut()))
    }

    pub fn set(&mut self, object: Id) {
        objc::arc::store_weak(&mut *self.0, object);
    }

    /// The object, autoreleased, or nil once it is gone.
    pub fn get(&mut self) -> Id {
        let object = objc::arc::load_weak_retained(&mut *self.0);
        match object.is_null() {
            true => object,
            false => objc::arc::autorelease(object),
        }
    }
}

impl Drop for Weak {
    fn drop(&mut self) {
        objc::arc::destroy_weak(&mut *self.0);
    }
}

/// A `file:` URL with its path respelled by `respell`; anything else as is.
fn respell_file_url(url: &str, respell: impl FnOnce(&str) -> Option<String>) -> String {
    if !url.starts_with("file://") {
        return url.to_string();
    }
    let at = url.find(['?', '#']).unwrap_or(url.len());
    let (address, suffix) = url.split_at(at);
    let parsed = corefoundation::url::new(address);
    // SAFETY: a URL this call just made.
    let path = unsafe { corefoundation::url::as_url(parsed) }.and_then(|u| u.file_path());
    unsafe { corefoundation::api::CFRelease(parsed) };
    let Some(respelled) = path.and_then(|p| respell(&p)) else {
        return url.to_string();
    };
    let rebuilt = corefoundation::url::new_file_url(&respelled, address.ends_with('/'));
    // SAFETY: as above.
    let text = unsafe { corefoundation::url::as_url(rebuilt) }.map(|u| u.text.clone());
    unsafe { corefoundation::api::CFRelease(rebuilt) };
    text.map_or_else(|| url.to_string(), |text| text + suffix)
}

/// A guest's `file:` URL as the web process, a host process, has to open it.
pub(crate) fn host_url(url: &str) -> String {
    respell_file_url(url, |path| {
        Some(prefix::ns::host_path(path).to_string_lossy().into_owned())
    })
}

/// A `file:` URL the web engine reports, as the guest spells it.
pub(crate) fn guest_url(url: &str) -> String {
    respell_file_url(url, |path| {
        prefix::ns::to_guest(std::path::Path::new(path)).map(|p| p.to_string_lossy().into_owned())
    })
}
