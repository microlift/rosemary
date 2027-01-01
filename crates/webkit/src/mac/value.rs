//! Objects copied from one runtime into the other, and the forwarded classes'
//! objects, which cross as their counterparts.

use std::ffi::{CStr, CString};

use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections::{self, Number};
use objc::object::Id;
use objc::sel::Sel;

use super::host::{self, HostId, HostSel, host_send};
use super::{proxy, wrapper};
use crate::guest::{self, warn_once};
use crate::send;

/// The Foundation and AppKit classes carried across by value.
const COPIED: &[&str] = &[
    "NSString",
    "NSNumber",
    "NSURL",
    "NSURLRequest",
    "NSURLResponse",
    "NSHTTPURLResponse",
    "NSData",
    "NSDate",
    "NSArray",
    "NSDictionary",
    "NSSet",
    "NSError",
    "NSNull",
    "NSHTTPCookie",
    "NSUUID",
    "NSImage",
    "NSColor",
];

/// Whether objects an encoding names `class` can cross.
pub fn crosses(class: &str) -> bool {
    match class.strip_prefix('<') {
        Some(protocol) => protocol.trim_end_matches('>') == "WKURLSchemeTask",
        None => COPIED.contains(&class) || proxy::forwards(class),
    }
}

#[repr(C)]
struct Range {
    location: usize,
    length: usize,
}

/// `NSUTF8StringEncoding`.
const UTF8: usize = 4;
/// `NSBitmapImageFileTypePNG`.
const PNG: usize = 4;

pub fn host_string(text: &str) -> HostId {
    // SAFETY: bytes the string copies; the result is autoreleased.
    unsafe {
        let string = host_send!(host::class(c"NSString"), c"alloc"; HostId);
        host::autorelease(host_send!(string, c"initWithBytes:length:encoding:",
            text.as_ptr() => *const u8, text.len() => usize, UTF8 => usize; HostId))
    }
}

/// The characters of a host string, or empty for nil.
pub fn host_text(string: HostId) -> String {
    String::from_utf16_lossy(&host_units(string))
}

fn host_units(string: HostId) -> Vec<u16> {
    if string.is_null() {
        return Vec::new();
    }
    // SAFETY: a live string, and a buffer as long as it says it is.
    unsafe {
        let length = host_send!(string, c"length"; usize);
        let mut units = vec![0u16; length];
        host_send!(string, c"getCharacters:range:",
            units.as_mut_ptr() => *mut u16, Range { location: 0, length } => Range; ());
        units
    }
}

pub fn selector_to_host(selector: Sel) -> HostSel {
    if selector.is_null() {
        return std::ptr::null();
    }
    // SAFETY: a selector's name is a C string that lives with the process.
    host::selector(unsafe { CStr::from_ptr(objc::sel::name(selector)) })
}

pub fn selector_to_guest(selector: HostSel) -> Sel {
    if selector.is_null() {
        return std::ptr::null();
    }
    objc::sel::register(host::name_of(selector))
}

fn is_kind(object: Id, class: &CStr) -> bool {
    objc::class::lookup(class)
        // SAFETY: every caller passes a live object of the guest's.
        .is_some_and(|class| unsafe {
            corefoundation::base::is_kind_of(object as CFTypeRef, class)
        })
}

fn guest_class(name: &CStr) -> Id {
    objc::class::ptr(objc::class::lookup(name).expect("registered during bootstrap")) as Id
}

fn guest_class_name(object: Id) -> String {
    // SAFETY: as `is_kind`.
    unsafe { objc::object::class_of(object) }
        .map_or("an unknown class", |class| class.name_str())
        .to_string()
}

/// A guest object as the host takes it, in the current host pool.
pub fn to_host(object: Id) -> Result<HostId, String> {
    if object.is_null() {
        return Ok(std::ptr::null_mut());
    }
    if let Some(host) = proxy::host_of(object) {
        return Ok(host);
    }
    let send_host = |class: &CStr| host::class(class);
    // SAFETY: each message is sent to an object of the class that declares
    // it, with the prototype it declares.
    unsafe {
        if is_kind(object, c"NSString") {
            let units = match corefoundation::string::as_string(object as CFTypeRef) {
                Some(string) => string.units(),
                None => guest::text_of(object).encode_utf16().collect(),
            };
            return Ok(
                host_send!(send_host(c"NSString"), c"stringWithCharacters:length:",
                units.as_ptr() => *const u16, units.len() => usize; HostId),
            );
        }
        if is_kind(object, c"NSNumber") {
            return Ok(number_to_host(object));
        }
        if is_kind(object, c"NSURL") {
            let text = guest::host_url(&guest::text_of(send!(object, "absoluteString"; Id)));
            return Ok(host_send!(send_host(c"NSURL"), c"URLWithString:",
                host_string(&text) => HostId; HostId));
        }
        if is_kind(object, c"NSURLRequest") {
            return request_to_host(object);
        }
        if is_kind(object, c"NSURLResponse") {
            return response_to_host(object);
        }
        if is_kind(object, c"NSData") {
            return Ok(host_send!(send_host(c"NSData"), c"dataWithBytes:length:",
                send!(object, "bytes"; *const u8) => *const u8,
                send!(object, "length"; usize) => usize; HostId));
        }
        if is_kind(object, c"NSDate") {
            let seconds = send!(object, "timeIntervalSince1970"; f64);
            return Ok(
                host_send!(send_host(c"NSDate"), c"dateWithTimeIntervalSince1970:",
                seconds => f64; HostId),
            );
        }
        if is_kind(object, c"NSArray") {
            let array = host_send!(send_host(c"NSMutableArray"), c"array"; HostId);
            for item in guest_items(object) {
                host_send!(array, c"addObject:", to_host(item)? => HostId; ());
            }
            return Ok(array);
        }
        if is_kind(object, c"NSSet") {
            let items = to_host(send!(object, "allObjects"; Id))?;
            return Ok(host_send!(send_host(c"NSSet"), c"setWithArray:", items => HostId; HostId));
        }
        if is_kind(object, c"NSDictionary") {
            let dictionary = host_send!(send_host(c"NSMutableDictionary"), c"dictionary"; HostId);
            for key in guest_items(send!(object, "allKeys"; Id)) {
                let value = to_host(send!(object, "objectForKey:", key => Id; Id))?;
                host_send!(dictionary, c"setObject:forKey:",
                    value => HostId, to_host(key)? => HostId; ());
            }
            return Ok(dictionary);
        }
        if is_kind(object, c"NSNull") {
            return Ok(host_send!(send_host(c"NSNull"), c"null"; HostId));
        }
        if is_kind(object, c"NSError") {
            return Ok(
                host_send!(send_host(c"NSError"), c"errorWithDomain:code:userInfo:",
                to_host(send!(object, "domain"; Id))? => HostId,
                send!(object, "code"; isize) => isize,
                known_entries(send!(object, "userInfo"; Id)) => HostId; HostId),
            );
        }
        if is_kind(object, c"NSHTTPCookie") {
            return cookie_to_host(object);
        }
        if is_kind(object, c"NSUUID") {
            let uuid = host_send!(send_host(c"NSUUID"), c"alloc"; HostId);
            return Ok(host::autorelease(host_send!(uuid, c"initWithUUIDString:",
                to_host(send!(object, "UUIDString"; Id))? => HostId; HostId)));
        }
        if is_kind(object, c"NSColor") {
            let [mut red, mut green, mut blue, mut alpha] = [0f64; 4];
            send!(object, "getRed:green:blue:alpha:", &mut red => *mut f64,
                &mut green => *mut f64, &mut blue => *mut f64, &mut alpha => *mut f64; ());
            return Ok(
                host_send!(send_host(c"NSColor"), c"colorWithSRGBRed:green:blue:alpha:",
                red => f64, green => f64, blue => f64, alpha => f64; HostId),
            );
        }
    }
    Err(guest_class_name(object))
}

/// What a guest error's user info holds that can cross.
unsafe fn known_entries(dictionary: Id) -> HostId {
    // SAFETY: nil, whose messages answer nil, or a dictionary.
    unsafe {
        let entries = host_send!(host::class(c"NSMutableDictionary"), c"dictionary"; HostId);
        if dictionary.is_null() {
            return entries;
        }
        for key in guest_items(send!(dictionary, "allKeys"; Id)) {
            let value = send!(dictionary, "objectForKey:", key => Id; Id);
            if let (Ok(key), Ok(value)) = (to_host(key), to_host(value)) {
                host_send!(entries, c"setObject:forKey:", value => HostId, key => HostId; ());
            }
        }
        entries
    }
}

/// A guest array's objects.
unsafe fn guest_items(array: Id) -> Vec<Id> {
    // SAFETY: an array.
    unsafe {
        (0..send!(array, "count"; usize))
            .map(|index| send!(array, "objectAtIndex:", index => usize; Id))
            .collect()
    }
}

/// A host array's objects, which it keeps alive.
unsafe fn host_items(array: HostId) -> Vec<HostId> {
    // SAFETY: an array.
    unsafe {
        (0..host_send!(array, c"count"; usize))
            .map(|index| host_send!(array, c"objectAtIndex:", index => usize; HostId))
            .collect()
    }
}

unsafe fn number_to_host(number: Id) -> HostId {
    let class = host::class(c"NSNumber");
    // SAFETY: a number of the guest's.
    unsafe {
        if corefoundation::base::is_kind_of(number as CFTypeRef, collections::boolean_class()) {
            let truth = send!(number, "boolValue"; u8) != 0;
            return host_send!(class, c"numberWithBool:", truth => bool; HostId);
        }
        let encoding = send!(number, "objCType"; *const std::ffi::c_char);
        match CStr::from_ptr(encoding).to_bytes() {
            b"d" | b"f" => host_send!(class, c"numberWithDouble:",
                send!(number, "doubleValue"; f64) => f64; HostId),
            _ => host_send!(class, c"numberWithLongLong:",
                send!(number, "longLongValue"; i64) => i64; HostId),
        }
    }
}

/// The text of `NSHTTPCookieName` and the other property keys.
const COOKIE_NAME: &str = "Name";
const COOKIE_VALUE: &str = "Value";
const COOKIE_DOMAIN: &str = "Domain";
const COOKIE_PATH: &str = "Path";
const COOKIE_SECURE: &str = "Secure";
const COOKIE_EXPIRES: &str = "Expires";
const COOKIE_HTTP_ONLY: &str = "HttpOnly";
const COOKIE_SAME_SITE: &str = "SameSite";

unsafe fn cookie_to_host(cookie: Id) -> Result<HostId, String> {
    // SAFETY: a cookie of the guest's.
    unsafe {
        let properties = host_send!(host::class(c"NSMutableDictionary"),
            c"dictionary"; HostId);
        let set = |key: &str, value: HostId| {
            if !value.is_null() {
                host_send!(properties, c"setObject:forKey:",
                    value => HostId, host_string(key) => HostId; ());
            }
        };
        set(COOKIE_NAME, to_host(send!(cookie, "name"; Id))?);
        set(COOKIE_VALUE, to_host(send!(cookie, "value"; Id))?);
        set(COOKIE_DOMAIN, to_host(send!(cookie, "domain"; Id))?);
        set(COOKIE_PATH, to_host(send!(cookie, "path"; Id))?);
        set(COOKIE_EXPIRES, to_host(send!(cookie, "expiresDate"; Id))?);
        if send!(cookie, "isSecure"; u8) != 0 {
            set(COOKIE_SECURE, host_string("TRUE"));
        }
        if send!(cookie, "isHTTPOnly"; u8) != 0 {
            set(COOKIE_HTTP_ONLY, host_string("TRUE"));
        }
        set(
            COOKIE_SAME_SITE,
            to_host(send!(cookie, "sameSitePolicy"; Id))?,
        );
        Ok(
            host_send!(host::class(c"NSHTTPCookie"), c"cookieWithProperties:",
            properties => HostId; HostId),
        )
    }
}

unsafe fn cookie_to_guest(cookie: HostId) -> Result<Id, String> {
    // SAFETY: a cookie of the host's.
    unsafe {
        let mut pairs = Vec::new();
        for (key, value) in [
            (COOKIE_NAME, host_send!(cookie, c"name"; HostId)),
            (COOKIE_VALUE, host_send!(cookie, c"value"; HostId)),
            (COOKIE_DOMAIN, host_send!(cookie, c"domain"; HostId)),
            (COOKIE_PATH, host_send!(cookie, c"path"; HostId)),
            (COOKIE_EXPIRES, host_send!(cookie, c"expiresDate"; HostId)),
            (
                COOKIE_SAME_SITE,
                host_send!(cookie, c"sameSitePolicy"; HostId),
            ),
        ] {
            if !value.is_null() {
                pairs.push((guest::string(key), to_guest(value)?));
            }
        }
        if host_send!(cookie, c"isSecure"; bool) {
            pairs.push((guest::string(COOKIE_SECURE), guest::string("TRUE")));
        }
        if host_send!(cookie, c"isHTTPOnly"; bool) {
            pairs.push((guest::string(COOKIE_HTTP_ONLY), guest::string("TRUE")));
        }
        Ok(send!(guest_class(c"NSHTTPCookie"), "cookieWithProperties:",
            new_guest_dictionary(&pairs) => Id; Id))
    }
}

fn new_guest_dictionary(pairs: &[(Id, Id)]) -> Id {
    let pairs: Vec<(CFTypeRef, CFTypeRef)> = pairs
        .iter()
        .map(|&(key, value)| (key as CFTypeRef, value as CFTypeRef))
        .collect();
    let policy = Policy::from_type_callbacks;
    let dictionary = collections::new_dictionary(&pairs, policy(), policy(), false);
    objc::arc::autorelease(dictionary as Id)
}

unsafe fn request_to_host(request: Id) -> Result<HostId, String> {
    // SAFETY: a request of the guest's.
    unsafe {
        let url = to_host(send!(request, "URL"; Id))?;
        let copy = host_send!(host::class(c"NSMutableURLRequest"),
            c"requestWithURL:cachePolicy:timeoutInterval:",
            url => HostId,
            send!(request, "cachePolicy"; usize) => usize,
            send!(request, "timeoutInterval"; f64) => f64; HostId);
        host_send!(copy, c"setHTTPMethod:",
            to_host(send!(request, "HTTPMethod"; Id))? => HostId; ());
        host_send!(copy, c"setAllHTTPHeaderFields:",
            to_host(send!(request, "allHTTPHeaderFields"; Id))? => HostId; ());
        let body = send!(request, "HTTPBody"; Id);
        if !body.is_null() {
            host_send!(copy, c"setHTTPBody:", to_host(body)? => HostId; ());
        }
        Ok(copy)
    }
}

unsafe fn response_to_host(response: Id) -> Result<HostId, String> {
    // SAFETY: a response of the guest's.
    unsafe {
        let url = to_host(send!(response, "URL"; Id))?;
        if is_kind(response, c"NSHTTPURLResponse") {
            let copy = host_send!(host::class(c"NSHTTPURLResponse"), c"alloc"; HostId);
            return Ok(host::autorelease(host_send!(copy,
                c"initWithURL:statusCode:HTTPVersion:headerFields:",
                url => HostId,
                send!(response, "statusCode"; isize) => isize,
                host_string("HTTP/1.1") => HostId,
                to_host(send!(response, "allHeaderFields"; Id))? => HostId; HostId)));
        }
        let copy = host_send!(host::class(c"NSURLResponse"), c"alloc"; HostId);
        Ok(host::autorelease(host_send!(copy,
            c"initWithURL:MIMEType:expectedContentLength:textEncodingName:",
            url => HostId,
            to_host(send!(response, "MIMEType"; Id))? => HostId,
            send!(response, "expectedContentLength"; i64) as isize => isize,
            to_host(send!(response, "textEncodingName"; Id))? => HostId; HostId)))
    }
}

/// A host object as the guest takes it, autoreleased.
pub fn to_guest(object: HostId) -> Result<Id, String> {
    if object.is_null() {
        return Ok(std::ptr::null_mut());
    }
    if let Some(wrapped) = wrapper::guest_of(object) {
        return Ok(wrapped);
    }
    if let Some(forwarded) = proxy::guest_for(object) {
        return forwarded;
    }
    let is = |class: &CStr| host::is_kind(object, class);
    // SAFETY: as `to_host`, the other way about.
    unsafe {
        if is(c"NSString") {
            let units = host_units(object);
            return Ok(objc::arc::autorelease(
                corefoundation::string::from_utf16(&units) as Id,
            ));
        }
        if is(c"NSNumber") {
            return Ok(number_to_guest(object));
        }
        if is(c"NSURL") {
            let text = host_text(host_send!(object, c"absoluteString"; HostId));
            return Ok(objc::arc::autorelease(
                corefoundation::url::new(&guest::guest_url(&text)) as Id,
            ));
        }
        if is(c"NSURLRequest") {
            return request_to_guest(object);
        }
        if is(c"NSURLResponse") {
            return response_to_guest(object);
        }
        if is(c"NSData") {
            return Ok(data_to_guest(object));
        }
        if is(c"NSDate") {
            let seconds = host_send!(object, c"timeIntervalSince1970"; f64);
            return Ok(foundation::timer::date_since_1970(seconds));
        }
        if is(c"NSArray") {
            let items = host_items(object)
                .into_iter()
                .map(|item| Ok(to_guest(item)? as CFTypeRef))
                .collect::<Result<Vec<_>, String>>()?;
            let array = collections::new_array(&items, Policy::from_type_callbacks(), false);
            return Ok(objc::arc::autorelease(array as Id));
        }
        if is(c"NSSet") {
            let items = to_guest(host_send!(object, c"allObjects"; HostId))?;
            return Ok(send!(guest_class(c"NSSet"), "setWithArray:", items => Id; Id));
        }
        if is(c"NSDictionary") {
            return dictionary_to_guest(object);
        }
        if is(c"NSNull") {
            return Ok(send!(guest_class(c"NSNull"), "null"; Id));
        }
        if is(c"NSError") {
            return Ok(error_to_guest(object));
        }
        if is(c"NSHTTPCookie") {
            return cookie_to_guest(object);
        }
        if is(c"NSUUID") {
            let text = to_guest(host_send!(object, c"UUIDString"; HostId))?;
            let uuid = send!(guest_class(c"NSUUID"), "alloc"; Id);
            return Ok(objc::arc::autorelease(
                send!(uuid, "initWithUUIDString:", text => Id; Id),
            ));
        }
        if is(c"NSImage") {
            // As PNG, which AppKit here decodes whatever the host's pixels are.
            let tiff = host_send!(object, c"TIFFRepresentation"; HostId);
            let bitmap = host_send!(host::class(c"NSBitmapImageRep"), c"imageRepWithData:",
                tiff => HostId; HostId);
            let options = host_send!(host::class(c"NSDictionary"), c"dictionary"; HostId);
            let png = host_send!(bitmap, c"representationUsingType:properties:",
                PNG => usize, options => HostId; HostId);
            let data = data_to_guest(png);
            let image = send!(guest_class(c"NSImage"), "alloc"; Id);
            let image = send!(image, "initWithData:", data => Id; Id);
            if !image.is_null() {
                let size = host_send!(object, c"size"; foundation::geometry::NSSize);
                send!(image, "setSize:", size => foundation::geometry::NSSize; ());
            }
            return Ok(objc::arc::autorelease(image));
        }
        if is(c"NSColor") {
            let space = host_send!(host::class(c"NSColorSpace"), c"sRGBColorSpace"; HostId);
            let color = host_send!(object, c"colorUsingColorSpace:", space => HostId; HostId);
            if color.is_null() {
                return Err("a color with no sRGB equivalent".to_string());
            }
            return Ok(
                send!(guest_class(c"NSColor"), "colorWithSRGBRed:green:blue:alpha:",
                host_send!(color, c"redComponent"; f64) => f64,
                host_send!(color, c"greenComponent"; f64) => f64,
                host_send!(color, c"blueComponent"; f64) => f64,
                host_send!(color, c"alphaComponent"; f64) => f64; Id),
            );
        }
    }
    Err(host::class_name(object))
}

unsafe fn data_to_guest(data: HostId) -> Id {
    if data.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: data, which owns as many bytes as it says; an empty one may
    // have none to point at.
    let bytes = unsafe {
        let (start, length) = (
            host_send!(data, c"bytes"; *const u8),
            host_send!(data, c"length"; usize),
        );
        match start.is_null() {
            true => Vec::new(),
            false => std::slice::from_raw_parts(start, length).to_vec(),
        }
    };
    objc::arc::autorelease(collections::new_data(bytes) as Id)
}

unsafe fn number_to_guest(number: HostId) -> Id {
    // SAFETY: a number of the host's.
    unsafe {
        if host::is_kind(number, c"__NSCFBoolean") {
            return collections::boolean(host_send!(number, c"boolValue"; bool)) as Id;
        }
        let encoding = host_send!(number, c"objCType"; *const std::ffi::c_char);
        let value = match CStr::from_ptr(encoding).to_bytes() {
            b"d" | b"f" => Number::Float(host_send!(number, c"doubleValue"; f64)),
            _ => Number::Integer(host_send!(number, c"longLongValue"; i64)),
        };
        objc::arc::autorelease(collections::new_number(value) as Id)
    }
}

unsafe fn request_to_guest(request: HostId) -> Result<Id, String> {
    // SAFETY: a request of the host's.
    unsafe {
        let url = host_send!(request, c"URL"; HostId);
        let text = host_text(host_send!(url, c"absoluteString"; HostId));
        let copy = foundation::urlsession::request_for(&guest::guest_url(&text));
        send!(copy, "setHTTPMethod:",
            to_guest(host_send!(request, c"HTTPMethod"; HostId))? => Id; ());
        let fields = host_send!(request, c"allHTTPHeaderFields"; HostId);
        if !fields.is_null() {
            for key in host_items(host_send!(fields, c"allKeys"; HostId)) {
                let value = host_send!(fields, c"objectForKey:", key => HostId; HostId);
                send!(copy, "setValue:forHTTPHeaderField:",
                    to_guest(value)? => Id, to_guest(key)? => Id; ());
            }
        }
        let body = host_send!(request, c"HTTPBody"; HostId);
        if !body.is_null() {
            send!(copy, "setHTTPBody:", to_guest(body)? => Id; ());
        }
        Ok(copy)
    }
}

unsafe fn response_to_guest(response: HostId) -> Result<Id, String> {
    // SAFETY: a response of the host's.
    unsafe {
        let url = host_send!(response, c"URL"; HostId);
        let url = guest::guest_url(&host_text(host_send!(url, c"absoluteString"; HostId)));
        if !host::is_kind(response, c"NSHTTPURLResponse") {
            return Ok(foundation::urlsession::plain_response(
                &url,
                &host_text(host_send!(response, c"MIMEType"; HostId)),
                host_send!(response, c"expectedContentLength"; i64),
                &host_text(host_send!(response, c"textEncodingName"; HostId)),
            ));
        }
        let status = host_send!(response, c"statusCode"; isize);
        let fields = host_send!(response, c"allHeaderFields"; HostId);
        let headers = host_items(host_send!(fields, c"allKeys"; HostId))
            .into_iter()
            .map(|key| {
                let value = host_send!(fields, c"objectForKey:", key => HostId; HostId);
                (host_text(key), host_text(value))
            })
            .collect();
        let status = u16::try_from(status).unwrap_or_default();
        Ok(foundation::urlsession::http_response(&url, status, headers))
    }
}

/// A dictionary, less the entries the guest has no class for: the values of
/// WebKit1's information dictionaries include events and DOM nodes.
unsafe fn dictionary_to_guest(dictionary: HostId) -> Result<Id, String> {
    let mut pairs = Vec::new();
    // SAFETY: a dictionary of the host's.
    for key in unsafe { host_items(host_send!(dictionary, c"allKeys"; HostId)) } {
        let value = unsafe { host_send!(dictionary, c"objectForKey:", key => HostId; HostId) };
        match (to_guest(key), to_guest(value)) {
            (Ok(key), Ok(value)) => pairs.push((key, value)),
            (_, Err(class)) | (Err(class), _) => warn_once(&format!(
                "a dictionary entry was left out: {class} is not forwarded"
            )),
        }
    }
    Ok(new_guest_dictionary(&pairs))
}

unsafe fn error_to_guest(error: HostId) -> Id {
    // SAFETY: an error of the host's, whose user info is never nil.
    unsafe {
        let information = host_send!(error, c"userInfo"; HostId);
        let mut entries = Vec::new();
        for key in host_items(host_send!(information, c"allKeys"; HostId)) {
            let value = host_send!(information, c"objectForKey:", key => HostId; HostId);
            if let Ok(value) = to_guest(value) {
                entries.push((host_text(key), value));
            }
        }
        let entries: Vec<(&str, Id)> = entries
            .iter()
            .map(|(key, value)| (key.as_str(), *value))
            .collect();
        objc::arc::autorelease(foundation::error::create(
            &host_text(host_send!(error, c"domain"; HostId)),
            host_send!(error, c"code"; isize) as i64,
            &host_text(host_send!(error, c"localizedDescription"; HostId)),
            &entries,
        ))
    }
}

/// The text of the host's `NSString` constant `name`, where it has one.
pub fn host_constant(name: &str) -> Option<String> {
    let name = CString::new(name).ok()?;
    // SAFETY: a symbol of a loaded framework, which is an `NSString *const`.
    unsafe {
        let cell = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) as *const HostId;
        (!cell.is_null()).then(|| host_text(*cell))
    }
}
