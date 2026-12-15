//! `NSKeyedArchiver` and `NSKeyedUnarchiver` for property-list objects.
//!
//! A keyed archive is a binary property list. `$objects` holds each object
//! once, by `CF$UID`: strings, numbers, booleans and data sit there as they
//! are, and collections, dates, `NSNull` and mutable strings are dictionaries
//! naming their class. Any other object archives itself through `NSCoding`,
//! which this runtime does not implement, so archiving or unarchiving one
//! fails with an error naming its class rather than dropping it.

use std::collections::{BTreeMap, HashMap};

use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections::{self, Number};
use corefoundation::plist::Value;
use objc::object::Id;
use objc::sel::Sel;

use crate::define::class_methods;
use crate::unarchiver::{Archive, Uid};

/// `NSKeyedArchiver`'s archive format version.
const ARCHIVE_VERSION: i64 = 100_000;
/// What `$objects[0]` holds, which `CF$UID` 0 names: nil.
const NULL_MARKER: &str = "$null";
/// How deep a graph may nest before it is refused as malformed.
const MAX_DEPTH: usize = 512;

/// `NSCocoaErrorDomain` codes from `FoundationErrors.h`.
const COCOA_ERROR_DOMAIN: &str = "NSCocoaErrorDomain";
const CODER_READ_CORRUPT_ERROR: i64 = 4864;
const CODER_INVALID_VALUE_ERROR: i64 = 4866;

/// The classes `NSKeyedUnarchiver` lets through under secure coding even when
/// the caller did not name them, as Foundation does (logging that it did).
const SAFE_PLIST_CLASSES: &[&str] = &[
    "NSArray",
    "NSMutableArray",
    "NSDictionary",
    "NSMutableDictionary",
    "NSString",
    "NSMutableString",
    "NSNumber",
    "NSData",
    "NSMutableData",
    "NSDate",
];

fn send_id(receiver: Id, selector: &str) -> Id {
    // SAFETY: every selector sent here is `id (id, SEL)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc::msg::entry());
        f(receiver, objc::sel::get(selector))
    }
}

fn send_id_id(receiver: Id, selector: &str, argument: Id) -> Id {
    // SAFETY: every selector sent here is `id (id, SEL, id)`.
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Id) -> Id = std::mem::transmute(objc::msg::entry());
        f(receiver, objc::sel::get(selector), argument)
    }
}

fn class_named(name: &std::ffi::CStr) -> Option<&'static objc::class::Class> {
    objc::class::lookup(name)
}

/// Whether `object` is an instance of the class named `name`.
fn is_a(object: CFTypeRef, name: &std::ffi::CStr) -> bool {
    // SAFETY: `object` is a live object.
    class_named(name)
        .is_some_and(|class| unsafe { corefoundation::base::is_kind_of(object, class) })
}

fn class_name_of(object: CFTypeRef) -> String {
    // SAFETY: a live object.
    unsafe { objc::object::class_of(object as Id) }
        .map(|class| class.name_str().to_owned())
        .unwrap_or_else(|| "an object of no class".to_owned())
}

/// The `$objects` table being built for one archive.
struct Encoder {
    objects: Vec<Value>,
    /// Objects already written, by identity, as Foundation shares them.
    written: HashMap<usize, u64>,
    /// Class records already written, by class name.
    classes: HashMap<&'static str, u64>,
}

impl Encoder {
    fn new() -> Encoder {
        Encoder {
            objects: vec![Value::String(NULL_MARKER.to_owned())],
            written: HashMap::new(),
            classes: HashMap::new(),
        }
    }

    fn push(&mut self, value: Value) -> u64 {
        self.objects.push(value);
        (self.objects.len() - 1) as u64
    }

    /// The record of a class and its ancestors, written once.
    fn class(&mut self, chain: &'static [&'static str]) -> Value {
        let name = chain[0];
        let uid = match self.classes.get(name) {
            Some(&uid) => uid,
            None => {
                let mut record = BTreeMap::new();
                record.insert("$classname".to_owned(), Value::String(name.to_owned()));
                record.insert(
                    "$classes".to_owned(),
                    Value::Array(
                        chain
                            .iter()
                            .map(|c| Value::String((*c).to_owned()))
                            .collect(),
                    ),
                );
                let uid = self.push(Value::Dictionary(record));
                self.classes.insert(name, uid);
                uid
            }
        };
        Value::Uid(uid)
    }

    /// An object written as a dictionary of `fields` and its class. The slot
    /// is taken before the fields are encoded, as Foundation numbers them.
    fn record(
        &mut self,
        object: CFTypeRef,
        chain: &'static [&'static str],
        fields: impl FnOnce(&mut Encoder) -> Result<Vec<(&'static str, Value)>, String>,
    ) -> Result<u64, String> {
        let uid = self.push(Value::Null);
        self.written.insert(object as usize, uid);
        let mut record: BTreeMap<String, Value> = fields(self)?
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
        record.insert("$class".to_owned(), self.class(chain));
        self.objects[uid as usize] = Value::Dictionary(record);
        Ok(uid)
    }

    fn references(&mut self, objects: &[CFTypeRef], depth: usize) -> Result<Value, String> {
        let uids = objects
            .iter()
            .map(|&object| self.encode(object, depth + 1).map(Value::Uid))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Value::Array(uids))
    }

    fn encode(&mut self, object: CFTypeRef, depth: usize) -> Result<u64, String> {
        if object.is_null() {
            return Ok(0);
        }
        if depth > MAX_DEPTH {
            return Err(format!(
                "the object graph nests deeper than {MAX_DEPTH} levels"
            ));
        }
        if let Some(&uid) = self.written.get(&(object as usize)) {
            return Ok(uid);
        }
        // SAFETY: `object` is a live object, for each probe below.
        unsafe {
            if let Some(string) = corefoundation::string::as_string(object) {
                let text = String::from_utf8_lossy(&string.utf8()).into_owned();
                if corefoundation::string::is_mutable(object) {
                    const CHAIN: &[&str] = &["NSMutableString", "NSString", "NSObject"];
                    return self.record(object, CHAIN, |_| {
                        Ok(vec![("NS.string", Value::String(text))])
                    });
                }
                let uid = self.push(Value::String(text));
                self.written.insert(object as usize, uid);
                return Ok(uid);
            }
            if std::ptr::eq(object, collections::boolean(true))
                || std::ptr::eq(object, collections::boolean(false))
            {
                let value = std::ptr::eq(object, collections::boolean(true));
                let uid = self.push(Value::Bool(value));
                self.written.insert(object as usize, uid);
                return Ok(uid);
            }
            if let Some((number, _)) = collections::number_value(object) {
                let uid = self.push(match number {
                    Number::Integer(v) => Value::Integer(v),
                    Number::Float(v) => Value::Real(v),
                });
                self.written.insert(object as usize, uid);
                return Ok(uid);
            }
            // FIXME (ACCURACY): `NSMutableData` is written as `NSData`: this
            // runtime's data objects do not record which they are.
            if let Some(bytes) = collections::data(object) {
                let uid = self.push(Value::Data(bytes.clone()));
                self.written.insert(object as usize, uid);
                return Ok(uid);
            }
            if let Some(array) = collections::array(object) {
                let values = array.values.clone();
                const ARRAY: &[&str] = &["NSArray", "NSObject"];
                const MUTABLE: &[&str] = &["NSMutableArray", "NSArray", "NSObject"];
                let chain = if array.mutable { MUTABLE } else { ARRAY };
                return self.record(object, chain, |e| {
                    Ok(vec![("NS.objects", e.references(&values, depth)?)])
                });
            }
            if let Some(dictionary) = collections::dictionary(object) {
                let entries = dictionary.entries().to_vec();
                const DICTIONARY: &[&str] = &["NSDictionary", "NSObject"];
                const MUTABLE: &[&str] = &["NSMutableDictionary", "NSDictionary", "NSObject"];
                let chain = if dictionary.mutable {
                    MUTABLE
                } else {
                    DICTIONARY
                };
                let keys: Vec<CFTypeRef> = entries.iter().map(|(key, _)| *key).collect();
                let values: Vec<CFTypeRef> = entries.iter().map(|(_, value)| *value).collect();
                return self.record(object, chain, |e| {
                    Ok(vec![
                        ("NS.keys", e.references(&keys, depth)?),
                        ("NS.objects", e.references(&values, depth)?),
                    ])
                });
            }
            // FIXME (ACCURACY): an `NSMutableSet` is written as `NSSet`: this
            // runtime's sets do not record which they are.
            if collections::set(object).is_some() {
                let all = send_id(object as Id, "allObjects");
                let values = collections::array(all as CFTypeRef)
                    .map(|array| array.values.clone())
                    .unwrap_or_default();
                const SET: &[&str] = &["NSSet", "NSObject"];
                return self.record(object, SET, |e| {
                    Ok(vec![("NS.objects", e.references(&values, depth)?)])
                });
            }
        }
        if is_a(object, c"NSDate") {
            // SAFETY: `-timeIntervalSinceReferenceDate` is `double (id, SEL)`.
            let time = unsafe {
                let f: unsafe extern "C" fn(Id, Sel) -> f64 =
                    std::mem::transmute(objc::msg::entry());
                f(
                    object as Id,
                    objc::sel::get("timeIntervalSinceReferenceDate"),
                )
            };
            const DATE: &[&str] = &["NSDate", "NSObject"];
            return self.record(object, DATE, |_| Ok(vec![("NS.time", Value::Real(time))]));
        }
        if is_a(object, c"NSNull") {
            const NULL: &[&str] = &["NSNull", "NSObject"];
            return self.record(object, NULL, |_| Ok(Vec::new()));
        }
        Err(format!(
            "{} archives itself through NSCoding, which this runtime does not implement",
            class_name_of(object)
        ))
    }
}

/// The keyed archive of `root`.
pub fn archive(root: Id) -> Result<Vec<u8>, String> {
    let mut encoder = Encoder::new();
    let uid = encoder.encode(root as CFTypeRef, 0)?;
    let mut top = BTreeMap::new();
    top.insert("root".to_owned(), Value::Uid(uid));
    let mut document = BTreeMap::new();
    document.insert(
        "$archiver".to_owned(),
        Value::String("NSKeyedArchiver".to_owned()),
    );
    document.insert("$version".to_owned(), Value::Integer(ARCHIVE_VERSION));
    document.insert("$top".to_owned(), Value::Dictionary(top));
    document.insert("$objects".to_owned(), Value::Array(encoder.objects));
    Ok(corefoundation::plist::write_binary(&Value::Dictionary(
        document,
    )))
}

/// Objects being rebuilt from one archive, each at +1 until handed out.
struct Decoder<'a> {
    archive: &'a Archive,
    /// Classes the caller allowed, beside the safe property-list ones.
    allowed: &'a [String],
    decoded: HashMap<usize, CFTypeRef>,
}

impl Drop for Decoder<'_> {
    fn drop(&mut self) {
        for object in self.decoded.values() {
            objc::arc::release(*object as Id);
        }
    }
}

impl Decoder<'_> {
    fn allows(&self, name: &str) -> bool {
        self.allowed.iter().any(|allowed| allowed == name) || SAFE_PLIST_CLASSES.contains(&name)
    }

    /// The object `uid` names, retained by the decoder; nil for `$null`.
    fn decode(&mut self, uid: Uid, depth: usize) -> Result<CFTypeRef, String> {
        if uid.is_null() {
            return Ok(std::ptr::null());
        }
        if depth > MAX_DEPTH {
            return Err(format!("the archive nests deeper than {MAX_DEPTH} levels"));
        }
        if let Some(&object) = self.decoded.get(&uid.0) {
            return Ok(object);
        }
        let object = self.build(uid, depth)?;
        self.decoded.insert(uid.0, object);
        Ok(object)
    }

    fn build(&mut self, uid: Uid, depth: usize) -> Result<CFTypeRef, String> {
        let archive = self.archive;
        let value = archive
            .value(uid)
            .ok_or_else(|| format!("the archive names object {} but has no such object", uid.0))?;
        if !matches!(value, Value::Dictionary(_)) {
            return corefoundation::propertylist::object_from_value(value)
                .ok_or_else(|| format!("object {} is not a value an archive holds", uid.0));
        }
        let name = archive
            .class_name(uid)
            .ok_or_else(|| format!("object {} names no class", uid.0))?
            .to_owned();
        if !self.allows(&name) {
            return Err(format!(
                "the archive holds an {name}, which was not an allowed class"
            ));
        }
        let elements = |decoder: &mut Self, uids: Vec<Uid>| {
            uids.into_iter()
                .map(|uid| decoder.decode(uid, depth + 1))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(match name.as_str() {
            "NSArray" | "NSMutableArray" => {
                let values = elements(self, archive.array(uid))?;
                collections::new_array(
                    &values,
                    Policy::from_type_callbacks(),
                    name == "NSMutableArray",
                )
            }
            "NSDictionary" | "NSMutableDictionary" => {
                let pairs = archive.dictionary(uid);
                let keys = elements(self, pairs.iter().map(|(key, _)| *key).collect())?;
                let values = elements(self, pairs.iter().map(|(_, value)| *value).collect())?;
                let pairs: Vec<_> = keys.into_iter().zip(values).collect();
                collections::new_dictionary(
                    &pairs,
                    Policy::from_key_callbacks(),
                    Policy::from_type_callbacks(),
                    name == "NSMutableDictionary",
                )
            }
            "NSSet" | "NSMutableSet" => {
                let values = elements(self, archive.array(uid))?;
                let array = collections::new_array(&values, Policy::from_type_callbacks(), false);
                let class =
                    class_named(&std::ffi::CString::new(name.as_str()).expect("a class name"))
                        .ok_or_else(|| format!("no {name} class is registered"))?;
                let set = send_id_id(objc::class::ptr(class) as Id, "setWithArray:", array as Id);
                objc::arc::release(array as Id);
                objc::arc::retain(set) as CFTypeRef
            }
            "NSString" | "NSMutableString" => {
                let text = archive
                    .string(uid)
                    .ok_or_else(|| format!("the {name} at {} has no NS.string", uid.0))?;
                let string = corefoundation::string::from_bytes(text.as_bytes(), false);
                if name == "NSMutableString" {
                    let copy = send_id(string as Id, "mutableCopy");
                    objc::arc::release(string as Id);
                    copy as CFTypeRef
                } else {
                    string
                }
            }
            "NSData" | "NSMutableData" => match archive.field(uid, "NS.data") {
                Some(Value::Data(bytes)) => collections::new_data(bytes.clone()),
                _ => return Err(format!("the {name} at {} has no NS.data", uid.0)),
            },
            "NSDate" => match archive.field(uid, "NS.time") {
                Some(Value::Real(time)) => {
                    corefoundation::propertylist::object_from_value(&Value::Date(*time))
                        .ok_or("no date class is registered")?
                }
                _ => return Err(format!("the NSDate at {} has no NS.time", uid.0)),
            },
            "NSNull" => {
                let class = class_named(c"NSNull").ok_or("no NSNull class is registered")?;
                objc::arc::retain(send_id(objc::class::ptr(class) as Id, "null")) as CFTypeRef
            }
            other => {
                return Err(format!(
                    "the archive holds an {other}, which unarchives itself through NSCoding, \
                     which this runtime does not implement"
                ));
            }
        })
    }

    /// Whether the root object is of one of the classes the caller allowed.
    fn root_allowed(&self, uid: Uid) -> bool {
        let archive = self.archive;
        let classes: Vec<&str> = match archive.value(uid) {
            Some(Value::String(_)) => vec!["NSString"],
            Some(Value::Integer(_) | Value::Real(_) | Value::Bool(_)) => vec!["NSNumber"],
            Some(Value::Data(_)) => vec!["NSData"],
            _ => archive
                .classes(uid)
                .iter()
                .filter_map(Value::as_str)
                .collect(),
        };
        classes
            .iter()
            .any(|name| self.allowed.iter().any(|allowed| allowed == name))
    }
}

/// The root object of the keyed archive `bytes`, autoreleased, if it and every
/// object it holds is of a class in `allowed` or a safe property-list class.
pub fn unarchive(bytes: &[u8], allowed: &[String]) -> Result<Id, String> {
    let archive = Archive::parse(bytes).map_err(|why| why.0)?;
    let root = archive.root().ok_or("the archive has no root object")?;
    let mut decoder = Decoder {
        archive: &archive,
        allowed,
        decoded: HashMap::new(),
    };
    if !root.is_null() && !decoder.root_allowed(root) {
        let name = archive.class_name(root).unwrap_or("value");
        return Err(format!(
            "the root object is an {name}, which was not an allowed class"
        ));
    }
    let object = decoder.decode(root, 0)?;
    Ok(objc::arc::autorelease(objc::arc::retain(object as Id)))
}

/// Report `why` through `error`, as the `...error:` methods do, and answer nil.
///
/// # Safety
///
/// `error` is null or a writable `NSError **`.
unsafe fn fail(error: *mut Id, code: i64, why: &str) -> Id {
    if !error.is_null() {
        // SAFETY: the caller's guarantee.
        unsafe { *error = crate::error::make(COCOA_ERROR_DOMAIN, code, why) };
    }
    std::ptr::null_mut()
}

/// `+[NSKeyedArchiver archivedDataWithRootObject:requiringSecureCoding:error:]`.
///
/// Every class this archives conforms to `NSSecureCoding`, so requiring it
/// changes nothing.
unsafe extern "C" fn archived_data(
    _class: Id,
    _sel: Sel,
    root: Id,
    _requiring_secure_coding: bool,
    error: *mut Id,
) -> Id {
    match archive(root) {
        Ok(bytes) => objc::arc::autorelease(collections::new_data(bytes) as Id),
        // SAFETY: the guest's `NSError **`.
        Err(why) => unsafe { fail(error, CODER_INVALID_VALUE_ERROR, &why) },
    }
}

fn names_of_classes(classes: &[Id]) -> Vec<String> {
    classes
        .iter()
        .filter_map(|&class| {
            // SAFETY: the guest passed class objects, or nil.
            unsafe { objc::class::from_ptr(class as *const objc::class::Class) }
                .map(|class| class.name_str().to_owned())
        })
        .collect()
}

/// # Safety
///
/// `data` is nil or an `NSData`; `error` is null or a writable `NSError **`.
unsafe fn unarchived(data: Id, allowed: &[Id], error: *mut Id) -> Id {
    // SAFETY: nil or an `NSData`, by the caller.
    let Some(bytes) = (unsafe { collections::data(data as CFTypeRef) }).map(|bytes| bytes.clone())
    else {
        // SAFETY: the caller's `error`.
        return unsafe { fail(error, CODER_READ_CORRUPT_ERROR, "the data is not an NSData") };
    };
    match unarchive(&bytes, &names_of_classes(allowed)) {
        Ok(object) => object,
        // SAFETY: the caller's `error`.
        Err(why) => unsafe { fail(error, CODER_READ_CORRUPT_ERROR, &why) },
    }
}

/// `+[NSKeyedUnarchiver unarchivedObjectOfClass:fromData:error:]`.
unsafe extern "C" fn unarchived_object_of_class(
    _class: Id,
    _sel: Sel,
    allowed: Id,
    data: Id,
    error: *mut Id,
) -> Id {
    // SAFETY: the guest's data and `NSError **`.
    unsafe { unarchived(data, &[allowed], error) }
}

/// `+[NSKeyedUnarchiver unarchivedObjectOfClasses:fromData:error:]`, whose
/// classes come as an `NSSet`.
unsafe extern "C" fn unarchived_object_of_classes(
    _class: Id,
    _sel: Sel,
    classes: Id,
    data: Id,
    error: *mut Id,
) -> Id {
    let all = send_id(classes, "allObjects");
    // SAFETY: `-allObjects` answers an array.
    let allowed: Vec<Id> = unsafe { collections::array(all as CFTypeRef) }
        .map(|array| array.values.iter().map(|value| *value as Id).collect())
        .unwrap_or_default();
    // SAFETY: the guest's data and `NSError **`.
    unsafe { unarchived(data, &allowed, error) }
}

pub(crate) fn install() {
    let archiver =
        corefoundation::base::register(c"NSKeyedArchiver", None, size_of::<usize>(), false);
    class_methods!(archiver, {
        "archivedDataWithRootObject:requiringSecureCoding:error:" => archived_data, c"@36@0:8@16c24^@28";
    });
    let unarchiver =
        corefoundation::base::register(c"NSKeyedUnarchiver", None, size_of::<usize>(), false);
    class_methods!(unarchiver, {
        "unarchivedObjectOfClass:fromData:error:" => unarchived_object_of_class, c"@40@0:8#16@24^@32";
        "unarchivedObjectOfClasses:fromData:error:" => unarchived_object_of_classes, c"@40@0:8@16@24^@32";
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(text: &str) -> CFTypeRef {
        crate::string::from_str(text) as CFTypeRef
    }

    fn dictionary(pairs: &[(CFTypeRef, CFTypeRef)], mutable: bool) -> Id {
        collections::new_dictionary(
            pairs,
            Policy::from_key_callbacks(),
            Policy::from_type_callbacks(),
            mutable,
        ) as Id
    }

    fn allowed(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn value_of(object: Id) -> Value {
        // SAFETY: a live object of this runtime's.
        unsafe { corefoundation::propertylist::value_of(object as CFTypeRef) }.expect("a plist")
    }

    #[test]
    fn a_dictionary_of_property_list_values_survives_a_round_trip() {
        crate::bootstrap();
        let nested = collections::new_array(
            &[string("a"), collections::new_number(Number::Float(1.5))],
            Policy::from_type_callbacks(),
            false,
        );
        let root = dictionary(
            &[
                (string("name"), string("value")),
                (string("count"), collections::new_number(Number::Integer(7))),
                (string("flag"), collections::boolean(true)),
                (string("bytes"), collections::new_data(vec![1, 2, 3])),
                (string("list"), nested),
            ],
            false,
        );
        let bytes = archive(root).expect("an archive");
        let back = unarchive(&bytes, &allowed(&["NSDictionary"])).expect("the root");
        assert_eq!(value_of(back), value_of(root));
    }

    #[test]
    fn a_mutable_dictionary_comes_back_mutable() {
        crate::bootstrap();
        let root = dictionary(&[(string("k"), string("v"))], true);
        let bytes = archive(root).expect("an archive");
        let back = unarchive(&bytes, &allowed(&["NSDictionary"])).expect("the root");
        // SAFETY: the dictionary just unarchived.
        assert!(
            unsafe { collections::dictionary(back as CFTypeRef) }
                .expect("a dictionary")
                .mutable
        );
    }

    /// The layout Foundation writes: `$null` first, strings inline, and a
    /// dictionary as `NS.keys`/`NS.objects` beside its `$class` record.
    #[test]
    fn decodes_an_archive_in_foundations_layout() {
        crate::bootstrap();
        let uid = Value::Uid;
        let class = |name: &str| {
            Value::Dictionary(BTreeMap::from([
                ("$classname".to_owned(), Value::String(name.to_owned())),
                (
                    "$classes".to_owned(),
                    Value::Array(vec![
                        Value::String(name.to_owned()),
                        Value::String("NSObject".to_owned()),
                    ]),
                ),
            ]))
        };
        let objects = vec![
            Value::String(NULL_MARKER.to_owned()),
            Value::Dictionary(BTreeMap::from([
                ("NS.keys".to_owned(), Value::Array(vec![uid(2)])),
                ("NS.objects".to_owned(), Value::Array(vec![uid(3)])),
                ("$class".to_owned(), uid(4)),
            ])),
            Value::String("token".to_owned()),
            Value::String("abc".to_owned()),
            class("NSDictionary"),
        ];
        let document = Value::Dictionary(BTreeMap::from([
            (
                "$archiver".to_owned(),
                Value::String("NSKeyedArchiver".to_owned()),
            ),
            ("$version".to_owned(), Value::Integer(ARCHIVE_VERSION)),
            (
                "$top".to_owned(),
                Value::Dictionary(BTreeMap::from([("root".to_owned(), uid(1))])),
            ),
            ("$objects".to_owned(), Value::Array(objects)),
        ]));
        let bytes = corefoundation::plist::write_binary(&document);
        let back = unarchive(&bytes, &allowed(&["NSDictionary"])).expect("the root");
        assert_eq!(
            value_of(back),
            Value::Dictionary(BTreeMap::from([(
                "token".to_owned(),
                Value::String("abc".to_owned())
            )]))
        );
    }

    #[test]
    fn refuses_a_root_of_a_class_not_allowed() {
        crate::bootstrap();
        let root = dictionary(&[(string("k"), string("v"))], false);
        let bytes = archive(root).expect("an archive");
        let refused = unarchive(&bytes, &allowed(&["NSArray"])).expect_err("not allowed");
        assert!(refused.contains("NSDictionary"), "{refused}");
    }

    #[test]
    fn refuses_to_archive_an_object_that_would_need_nscoding() {
        crate::bootstrap();
        let class = objc::class::lookup(c"NSUUID").expect("NSUUID");
        let object = send_id(objc::class::ptr(class) as Id, "UUID");
        let refused = archive(object).expect_err("no NSCoding");
        assert!(refused.contains("NSCoding"), "{refused}");
    }
}
