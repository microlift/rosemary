use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};

/// The locale name this process runs under, as `language_REGION`.
fn posix() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty() && v != "C" && v != "POSIX")
        .unwrap_or_default()
}

/// A locale name split into an ISO 639 language and an ISO 3166 country.
///
/// The encoding suffix and the `@modifier` are dropped: `en_US.UTF-8` and
/// `en_US` name the same language and the same country, and nothing here asks
/// anything else. A name with no country - or none at all, which is what the
/// `C` locale and an unset environment amount to - is `en_US`, because a
/// program uses this to pick a localisation and there has to be one.
fn split(name: &str) -> (String, String) {
    let base = name.split(['.', '@']).next().unwrap_or_default();
    let mut parts = base.split(['_', '-']);
    let language = parts.next().filter(|p| !p.is_empty()).unwrap_or("en");
    let country = parts.next().filter(|p| !p.is_empty()).unwrap_or("US");
    (language.to_ascii_lowercase(), country.to_ascii_uppercase())
}

pub(crate) fn language() -> String {
    split(&posix()).0
}

fn country() -> String {
    split(&posix()).1
}

/// The ISO 3166 country this locale names, for a caller deriving a fact about
/// the place rather than reading a preference.
pub(crate) fn country_code() -> String {
    country()
}

/// Whether this locale's language is English.
///
/// The question `crate::formatter` asks before publishing an English month name:
/// a caller told "September" for a French locale has been given a wrong answer it
/// cannot detect, where one told nothing falls back to its own CLDR tables. See
/// that module's note.
pub(crate) fn is_english() -> bool {
    language() == "en"
}

/// `language-REGION`, which is how a BCP 47 tag spells what `posix` returns.
fn tag() -> String {
    format!("{}-{}", language(), country())
}

/// The identifiers this runtime can answer for.
///
/// FIXME (ACCURACY): Apple lists every locale ICU has data for. There is no
/// locale database here, so this is the current locale and the system one.
fn available_identifiers() -> Vec<String> {
    let mut names = vec![identifier()];
    if names[0] != "en_US" {
        names.push("en_US".to_string());
    }
    names
}

/// The language tags a bundle should be localized for, most preferred first.
pub(crate) fn preferred_tags() -> Vec<String> {
    vec![tag()]
}

/// `language_REGION`, the identifier `-localeIdentifier` answers with.
fn identifier() -> String {
    format!("{}_{}", language(), country())
}

/// What one locale object names.
struct Locale {
    /// As it was given, which is what `-localeIdentifier` answers.
    identifier: String,
    language: String,
    country: Option<String>,
}

impl Locale {
    /// The environment's, which is the current locale.
    fn current() -> Self {
        Self {
            identifier: identifier(),
            language: language(),
            country: Some(country()),
        }
    }

    /// The locale an identifier such as `en_US_POSIX`, `zh-Hant-TW` or `fr`
    /// names: a language, then an optional four-letter script, then an
    /// optional region. Keywords after `@` and variants are not components
    /// this answers.
    fn named(identifier: &str) -> Self {
        let base = identifier.split('@').next().unwrap_or_default();
        let mut parts = base.split(['_', '-']).filter(|p| !p.is_empty()).peekable();
        let language = parts.next().unwrap_or_default().to_ascii_lowercase();
        if parts
            .peek()
            .is_some_and(|p| p.len() == 4 && p.bytes().all(|b| b.is_ascii_alphabetic()))
        {
            parts.next();
        }
        let country = parts
            .next()
            .filter(|p| {
                (p.len() == 2 && p.bytes().all(|b| b.is_ascii_alphabetic()))
                    || (p.len() == 3 && p.bytes().all(|b| b.is_ascii_digit()))
            })
            .map(str::to_ascii_uppercase);
        Self {
            identifier: identifier.to_string(),
            language,
            country,
        }
    }

    /// Every country but three uses the metric system.
    // FIXME (ACCURACY): a locale with no region is taken as metric, where
    // Apple first infers the likely region from the language.
    fn uses_metric(&self) -> bool {
        !matches!(self.country.as_deref(), Some("US" | "LR" | "MM"))
    }

    /// The value of one component, or `None` for a key there is no value for.
    ///
    /// The separators, the currency and the calendar are deliberately absent:
    /// they are locale *data*, which lives in CLDR, and this tree carries none
    /// of it. A decimal separator invented as `.` would be wrong for every
    /// locale that uses `,` and a caller could not tell - where a nil is the
    /// documented answer for a component a locale has no value for.
    fn component(&self, key: &[u8]) -> Option<String> {
        Some(match key {
            b"kCFLocaleIdentifier" => self.identifier.clone(),
            b"kCFLocaleLanguageCode" => self.language.clone(),
            b"kCFLocaleCountryCode" => self.country.clone()?,
            b"kCFLocaleMeasurementSystem" => match self.uses_metric() {
                true => "Metric".to_string(),
                false => "U.S.".to_string(),
            },
            _ => return None,
        })
    }
}

fn locale_class() -> &'static objc::class::Class {
    objc::class::lookup(c"NSLocale").expect("NSLocale is registered")
}

/// The locale `receiver` names, or the current one for something that is not
/// a locale this crate made.
///
/// # Safety
///
/// `receiver` must be null or an object this runtime allocated.
unsafe fn locale_of<'a>(receiver: Id) -> &'a Locale {
    // SAFETY: the caller's guarantee; the shared locale is always one.
    unsafe { crate::boxed::contents::<Locale>(receiver, locale_class()) }
        .map(|l| &*l)
        .unwrap_or_else(|| unsafe {
            crate::boxed::contents::<Locale>(shared(), locale_class()).expect("a locale")
        })
}

/// A new locale for `identifier`, owned by the caller.
fn new_named(identifier: Id) -> Id {
    // SAFETY: a string, which the callers have checked is not nil.
    let text = String::from_utf8_lossy(&unsafe { crate::string::bytes(identifier) }).into_owned();
    crate::boxed::make(locale_class(), Locale::named(&text))
}

/// The current locale, which every spelling of "the locale" returns.
///
/// The current locale, the system locale and the autoupdating one are the same
/// object here: Apple's differ by whether the user's preferences are applied on
/// top of the raw ones, and this host has no preferences database - the
/// environment is the only answer it has, so there is nothing for them to
/// disagree about.
static CURRENT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

fn shared() -> Id {
    *CURRENT.get_or_init(|| {
        crate::bootstrap();
        let locale = crate::boxed::make(locale_class(), Locale::current());
        // Retained forever: a singleton a guest can release is one it can make
        // dangle by releasing what it never owned.
        objc::arc::make_immortal(locale);
        locale as usize
    }) as Id
}

unsafe extern "C" fn current_locale(_class: Id, _sel: Sel) -> Id {
    shared()
}

/// `+preferredLanguages`, which is the one language this process has.
///
/// One element rather than a guessed-at fallback chain: a program walks the
/// list looking for a localisation it has, and an invented second entry would
/// send it to a language the user never asked for.
unsafe extern "C" fn preferred_languages(_class: Id, _sel: Sel) -> Id {
    // SAFETY: a fresh object this call owns.
    unsafe { corefoundation::api::CFAutorelease(preferred_languages_array()) as Id }
}

/// The array [`preferred_languages`] answers, with one reference the caller owns.
fn preferred_languages_array() -> corefoundation::base::CFTypeRef {
    let tag = crate::string::from_str(&tag());
    let array = corefoundation::collections::new_array(
        &[tag as corefoundation::base::CFTypeRef],
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    // SAFETY: a fresh object this call owns, now held by the array.
    unsafe { corefoundation::api::CFRelease(tag as corefoundation::base::CFTypeRef) };
    array
}

/// The language codes of ISO 639, as macOS lists them.
const LANGUAGE_CODES: &str = include_str!("iso639.txt");

/// `+ISOLanguageCodes`.
unsafe extern "C" fn iso_language_codes(_class: Id, _sel: Sel) -> Id {
    use corefoundation::base::CFTypeRef;
    let codes: Vec<CFTypeRef> = LANGUAGE_CODES
        .split_whitespace()
        .map(|code| crate::string::from_str(code) as CFTypeRef)
        .collect();
    let policy = corefoundation::callbacks::Policy::from_type_callbacks();
    let array = corefoundation::collections::new_array(&codes, policy, false);
    // SAFETY: fresh objects this call owns, the strings now held by the array.
    unsafe {
        for code in codes {
            corefoundation::api::CFRelease(code);
        }
        corefoundation::api::CFAutorelease(array) as Id
    }
}

/// `+localeWithLocaleIdentifier:`.
unsafe extern "C" fn locale_with_identifier(_class: Id, _sel: Sel, identifier: Id) -> Id {
    if identifier.is_null() {
        return std::ptr::null_mut();
    }
    objc::arc::autorelease(new_named(identifier))
}

/// `+localeIdentifierFromComponents:`: `language-Script_REGION_VARIANT`, then
/// any keywords after an `@`.
unsafe extern "C" fn identifier_from_components(_class: Id, _sel: Sel, components: Id) -> Id {
    let component = |key: &str| {
        let key = crate::string::from_str(key);
        // SAFETY: an `NSDictionary`, or nil; its strings, or nil.
        let text = unsafe {
            let value = objc::msg_send!(components, objc::sel::get("objectForKey:"), key => Id; Id);
            crate::string::bytes(value)
        };
        objc::arc::release(key);
        String::from_utf8_lossy(&text).into_owned()
    };
    let mut identifier = component("kCFLocaleLanguageCode");
    let script = component("kCFLocaleScriptCode");
    if !script.is_empty() {
        identifier.push('-');
        identifier.push_str(&script);
    }
    for key in ["kCFLocaleCountryCode", "kCFLocaleVariantCode"] {
        let part = component(key);
        if !part.is_empty() {
            identifier.push('_');
            identifier.push_str(&part);
        }
    }
    objc::arc::autorelease(crate::string::from_str(&identifier))
}

/// `text` with its parts in the case each is written in, joined by
/// `separator` before a region and `-` before a script.
///
/// FIXME (ACCURACY): the old names Apple maps to codes, such as `English`, are
/// not known and come back as they are.
fn canonical(text: &str, separator: char) -> String {
    let mut canonical = String::new();
    for (index, part) in text.split(['_', '-']).filter(|p| !p.is_empty()).enumerate() {
        let alphabetic = part.bytes().all(|b| b.is_ascii_alphabetic());
        match (index, part.len(), alphabetic) {
            (0, 2..=3, true) => canonical.push_str(&part.to_ascii_lowercase()),
            (0, ..) => canonical.push_str(part),
            (_, 4, true) => {
                canonical.push('-');
                canonical.push_str(&part[..1].to_ascii_uppercase());
                canonical.push_str(&part[1..].to_ascii_lowercase());
            }
            _ => {
                canonical.push(separator);
                canonical.push_str(&part.to_ascii_uppercase());
            }
        }
    }
    canonical
}

unsafe extern "C" fn canonical_language_identifier(_class: Id, _sel: Sel, text: Id) -> Id {
    // SAFETY: an `NSString`, or nil.
    let text = unsafe { crate::string::bytes(text) };
    let canonical = canonical(&String::from_utf8_lossy(&text), '-');
    objc::arc::autorelease(crate::string::from_str(&canonical))
}

unsafe extern "C" fn canonical_locale_identifier(_class: Id, _sel: Sel, text: Id) -> Id {
    // SAFETY: an `NSString`, or nil.
    let text = unsafe { crate::string::bytes(text) };
    let canonical = canonical(&String::from_utf8_lossy(&text), '_');
    objc::arc::autorelease(crate::string::from_str(&canonical))
}

/// `-initWithLocaleIdentifier:`.
unsafe extern "C" fn init_with_identifier(receiver: Id, _sel: Sel, identifier: Id) -> Id {
    if identifier.is_null() {
        objc::arc::release(receiver);
        return std::ptr::null_mut();
    }
    // SAFETY: a string.
    let text = String::from_utf8_lossy(&unsafe { crate::string::bytes(identifier) }).into_owned();
    // SAFETY: an `NSLocale` from `+alloc`.
    unsafe { crate::boxed::fill(receiver, Locale::named(&text)) };
    receiver
}

/// Two locales are equal when they name the same identifier.
unsafe extern "C" fn locale_is_equal(receiver: Id, _sel: Sel, other: Id) -> bool {
    if receiver == other {
        return true;
    }
    // SAFETY: both are live objects, or `other` is nil.
    if other.is_null() || !unsafe { corefoundation::base::is_kind_of(other as _, locale_class()) } {
        return false;
    }
    // SAFETY: both are locales.
    unsafe { locale_of(receiver).identifier == locale_of(other).identifier }
}

unsafe extern "C" fn locale_hash(receiver: Id, _sel: Sel) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // SAFETY: a locale.
    unsafe { locale_of(receiver) }.identifier.hash(&mut hasher);
    hasher.finish() as usize
}

/// Immutable, so a copy is the same object.
unsafe extern "C" fn locale_copy_with_zone(receiver: Id, _sel: Sel, _zone: *const ()) -> Id {
    objc::arc::retain(receiver)
}

/// The locale components, by the key the constants below name.
///
/// A key this does not know answers nil, which is what Apple's locale does for
/// a component it has no value for.
unsafe extern "C" fn object_for_key(receiver: Id, _sel: Sel, key: Id) -> Id {
    // SAFETY: a locale.
    let locale = unsafe { locale_of(receiver) };
    // SAFETY: an `NSString`, or nil.
    let key = unsafe { crate::string::bytes(key) };
    // `kCFLocaleUsesMetricSystem` is a `CFBoolean`, not a string, so it is
    // answered before the ones that are.
    if key.as_slice() == b"kCFLocaleUsesMetricSystem" {
        return corefoundation::collections::boolean(locale.uses_metric()) as Id;
    }
    match locale.component(key.as_slice()) {
        Some(value) => autoreleased(&value),
        None => std::ptr::null_mut(),
    }
}

/// `-displayNameForKey:value:`.
// FIXME (ACCURACY): nil for every key, where macOS names identifiers,
// languages and regions; display names are CLDR data this tree does not carry.
unsafe extern "C" fn display_name_for_key(_receiver: Id, _sel: Sel, _key: Id, _value: Id) -> Id {
    std::ptr::null_mut()
}

unsafe extern "C" fn locale_identifier(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a locale.
    autoreleased(&unsafe { locale_of(receiver) }.identifier)
}

unsafe extern "C" fn language_code(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a locale.
    autoreleased(&unsafe { locale_of(receiver) }.language)
}

/// `-countryCode`, and `-regionCode`, its newer spelling.
unsafe extern "C" fn country_code_property(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a locale.
    match &unsafe { locale_of(receiver) }.country {
        Some(country) => autoreleased(country),
        None => std::ptr::null_mut(),
    }
}

/// `-scriptCode` and `-variantCode`: the environment's locale name carries
/// neither, and nil is a locale's answer for a component it has no value for.
unsafe extern "C" fn absent_component(_receiver: Id, _sel: Sel) -> Id {
    std::ptr::null_mut()
}

unsafe extern "C" fn uses_metric_system(receiver: Id, _sel: Sel) -> bool {
    // SAFETY: a locale.
    unsafe { locale_of(receiver) }.uses_metric()
}

fn autoreleased(text: &str) -> Id {
    let string = crate::string::from_str(text);
    // SAFETY: a fresh object.
    unsafe { corefoundation::api::CFAutorelease(string as corefoundation::base::CFTypeRef) as Id }
}

/// The `NSString *` globals naming a locale component, and their documented
/// values - which are the CoreFoundation spellings, because Foundation's
/// constants *are* CoreFoundation's.
///
/// Published whether or not [`component`] answers for them, and that is the
/// point: an unresolved *data* import binds to zero, so a guest asking for the
/// currency code with a key nothing defines passes address zero rather than
/// getting the nil this answers.
pub const KEYS: &[(&str, &str)] = &[
    ("_NSLocaleIdentifier", "kCFLocaleIdentifier"),
    ("_NSLocaleLanguageCode", "kCFLocaleLanguageCode"),
    ("_NSLocaleCountryCode", "kCFLocaleCountryCode"),
    ("_NSLocaleScriptCode", "kCFLocaleScriptCode"),
    ("_NSLocaleVariantCode", "kCFLocaleVariantCode"),
    ("_NSLocaleUsesMetricSystem", "kCFLocaleUsesMetricSystem"),
    ("_NSLocaleMeasurementSystem", "kCFLocaleMeasurementSystem"),
    ("_NSLocaleDecimalSeparator", "kCFLocaleDecimalSeparator"),
    ("_NSLocaleGroupingSeparator", "kCFLocaleGroupingSeparator"),
    ("_NSLocaleCurrencySymbol", "kCFLocaleCurrencySymbol"),
    ("_NSLocaleCurrencyCode", "kCFLocaleCurrencyCode"),
    ("_NSLocaleCalendarIdentifier", "kCFLocaleCalendarIdentifier"),
    (
        "_NSLocaleCollationIdentifier",
        "kCFLocaleCollationIdentifier",
    ),
    // The quotation delimiters, published so the symbol resolves. `component`
    // answers nil for them, which is the point: which quotation marks a language
    // uses is CLDR data this tree does not carry, and a caller told nothing falls
    // back to its own - see `crate::formatter`.
    (
        "_kCFLocaleQuotationBeginDelimiterKey",
        "kCFLocaleQuotationBeginDelimiterKey",
    ),
    (
        "_kCFLocaleQuotationEndDelimiterKey",
        "kCFLocaleQuotationEndDelimiterKey",
    ),
    (
        "_kCFLocaleAlternateQuotationBeginDelimiterKey",
        "kCFLocaleAlternateQuotationBeginDelimiterKey",
    ),
    (
        "_kCFLocaleAlternateQuotationEndDelimiterKey",
        "kCFLocaleAlternateQuotationEndDelimiterKey",
    ),
    ("_kCFLocaleIdentifier", "kCFLocaleIdentifier"),
    ("_kCFLocaleLanguageCode", "kCFLocaleLanguageCode"),
    ("_kCFLocaleCountryCode", "kCFLocaleCountryCode"),
    ("_kCFLocaleScriptCode", "kCFLocaleScriptCode"),
    ("_kCFLocaleVariantCode", "kCFLocaleVariantCode"),
    ("_kCFLocaleUsesMetricSystem", "kCFLocaleUsesMetricSystem"),
    ("_kCFLocaleMeasurementSystem", "kCFLocaleMeasurementSystem"),
    ("_kCFLocaleDecimalSeparator", "kCFLocaleDecimalSeparator"),
    ("_kCFLocaleGroupingSeparator", "kCFLocaleGroupingSeparator"),
    ("_kCFLocaleCurrencySymbol", "kCFLocaleCurrencySymbol"),
    ("_kCFLocaleCurrencyCode", "kCFLocaleCurrencyCode"),
    (
        "_kCFLocaleCalendarIdentifier",
        "kCFLocaleCalendarIdentifier",
    ),
    (
        "_kCFLocaleCollationIdentifier",
        "kCFLocaleCollationIdentifier",
    ),
];

/// The CoreFoundation spellings, which name the same locale as the class above.
pub mod cf {
    // The C spellings are the interface; renaming them would only hide it.
    #![allow(non_snake_case)]

    use objc::object::Id;

    /// `CFLocaleRef CFLocaleCopyCurrent(void)`.
    ///
    /// A `Copy`, so the caller owns a reference and will release it - which is
    /// the only difference between this and [`CFLocaleGetSystem`] here.
    unsafe extern "C" fn CFLocaleCopyCurrent() -> Id {
        let locale = super::shared();
        objc::arc::retain(locale);
        locale
    }

    /// `CFStringRef CFLocaleGetIdentifier(CFLocaleRef)`.
    ///
    /// A `Get`, so the string has to outlive the call without the caller holding
    /// a reference: it is interned rather than made fresh.
    unsafe extern "C" fn CFLocaleGetIdentifier(locale: Id) -> Id {
        // SAFETY: a locale.
        interned(&unsafe { super::locale_of(locale) }.identifier)
    }

    /// `CFTypeRef CFLocaleGetValue(CFLocaleRef, CFLocaleKey key)`.
    ///
    /// The same components `-objectForKey:` answers, by the same key text - a
    /// guest that reads `kCFLocaleLanguageCode` and one that reads
    /// `NSLocaleLanguageCode` are naming one string, so they cannot disagree.
    /// A `Get` again, so the value is interned.
    unsafe extern "C" fn CFLocaleGetValue(locale: Id, key: Id) -> Id {
        // SAFETY: a locale.
        let locale = unsafe { super::locale_of(locale) };
        // SAFETY: an `NSString`, or nil.
        let key = unsafe { crate::string::bytes(key) };
        if key.as_slice() == b"kCFLocaleUsesMetricSystem" {
            return corefoundation::collections::boolean(locale.uses_metric()) as Id;
        }
        match locale.component(key.as_slice()) {
            Some(value) => interned(&value),
            None => std::ptr::null_mut(),
        }
    }

    /// A string that outlives the call, one object per distinct text.
    ///
    /// Retained forever, which is what a `Get` requires and what makes handing
    /// the same object out twice safe: a guest that released one would make
    /// every later read of it dangle.
    fn interned(text: &str) -> Id {
        static POOL: std::sync::Mutex<Vec<(String, usize)>> = std::sync::Mutex::new(Vec::new());
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, object)) = pool.iter().find(|(t, _)| t == text) {
            return *object as Id;
        }
        let object = crate::string::from_str(text);
        objc::arc::make_immortal(object);
        pool.push((text.to_string(), object as usize));
        object
    }

    /// `CFLocaleRef CFLocaleGetSystem(void)`.
    ///
    /// A `Get`, so the caller does not own it and will not release it - which
    /// the singleton already is: retained forever, and handed out without a
    /// reference. It is the same object `+[NSLocale systemLocale]` answers, for
    /// the reason [`super::CURRENT`] records.
    unsafe extern "C" fn CFLocaleGetSystem() -> Id {
        super::shared()
    }

    /// `CFLocaleRef CFLocaleCreate(CFAllocatorRef, CFStringRef identifier)`.
    unsafe extern "C" fn CFLocaleCreate(_allocator: Id, identifier: Id) -> Id {
        if identifier.is_null() {
            return std::ptr::null_mut();
        }
        super::new_named(identifier)
    }

    /// `CFArrayRef CFLocaleCopyPreferredLanguages(void)`.
    unsafe extern "C" fn CFLocaleCopyPreferredLanguages() -> Id {
        super::preferred_languages_array() as Id
    }

    /// `CFArrayRef CFLocaleCopyAvailableLocaleIdentifiers(void)`.
    unsafe extern "C" fn CFLocaleCopyAvailableLocaleIdentifiers() -> Id {
        let strings = super::available_identifiers()
            .iter()
            .map(|name| crate::string::from_str(name) as corefoundation::base::CFTypeRef)
            .collect::<Vec<_>>();
        let array = corefoundation::collections::new_array(
            &strings,
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        );
        for string in strings {
            // The array retained each string and now owns it.
            // SAFETY: each is the live object made above.
            unsafe { corefoundation::api::CFRelease(string) };
        }
        array as Id
    }

    exports::exports! {
        functions {
            "CFLocaleCopyAvailableLocaleIdentifiers" => CFLocaleCopyAvailableLocaleIdentifiers,
            "CFLocaleCreate" => CFLocaleCreate,
            "CFLocaleCopyPreferredLanguages" => CFLocaleCopyPreferredLanguages,
            "CFLocaleGetSystem" => CFLocaleGetSystem,
            "CFLocaleCopyCurrent" => CFLocaleCopyCurrent,
            "CFLocaleGetIdentifier" => CFLocaleGetIdentifier,
            "CFLocaleGetValue" => CFLocaleGetValue,
        }
    }
}

/// The languages written right to left, by ISO 639 code.
const RIGHT_TO_LEFT: &[&str] = &[
    "ar", "arc", "ckb", "dv", "fa", "he", "iw", "ks", "nqo", "ps", "sd", "syr", "ug", "ur", "yi",
];

/// `+characterDirectionForLanguage:`, an `NSLocaleLanguageDirection`.
///
/// FIXME (ACCURACY): by language alone, so a script subtag (`az-Arab`) that
/// changes the direction is not seen.
unsafe extern "C" fn character_direction(_class: Id, _sel: Sel, language: Id) -> usize {
    const UNKNOWN: usize = 0;
    const LEFT_TO_RIGHT: usize = 1;
    const RIGHT_TO_LEFT_DIRECTION: usize = 2;
    // SAFETY: an NSString or nil.
    let text = String::from_utf8_lossy(&unsafe { crate::string::bytes(language) }).into_owned();
    let code = text.split(['-', '_']).next().unwrap_or_default();
    match code {
        "" => UNKNOWN,
        code if RIGHT_TO_LEFT.contains(&code) => RIGHT_TO_LEFT_DIRECTION,
        _ => LEFT_TO_RIGHT,
    }
}

pub(crate) fn install() {
    let class = crate::boxed::register::<Locale>(c"NSLocale", None);
    class_methods!(class, {
        "localeIdentifierFromComponents:" => identifier_from_components, c"@24@0:8@16";
        "canonicalLanguageIdentifierFromString:" => canonical_language_identifier, c"@24@0:8@16";
        "canonicalLocaleIdentifierFromString:" => canonical_locale_identifier, c"@24@0:8@16";
        "localeWithLocaleIdentifier:" => locale_with_identifier, c"@24@0:8@16";
        "characterDirectionForLanguage:" => character_direction, c"Q24@0:8@16";
        "currentLocale" => current_locale, c"@16@0:8";
        "autoupdatingCurrentLocale" => current_locale, c"@16@0:8";
        "systemLocale" => current_locale, c"@16@0:8";
        "preferredLanguages" => preferred_languages, c"@16@0:8";
        "ISOLanguageCodes" => iso_language_codes, c"@16@0:8";
    });
    methods!(class, {
        "initWithLocaleIdentifier:" => init_with_identifier, c"@24@0:8@16";
        "isEqual:" => locale_is_equal, c"B24@0:8@16";
        "hash" => locale_hash, c"Q16@0:8";
        "copyWithZone:" => locale_copy_with_zone, c"@24@0:8^v16";
        "objectForKey:" => object_for_key, c"@24@0:8@16";
        "localeIdentifier" => locale_identifier, c"@16@0:8";
        "languageCode" => language_code, c"@16@0:8";
        "countryCode" => country_code_property, c"@16@0:8";
        "regionCode" => country_code_property, c"@16@0:8";
        "scriptCode" => absent_component, c"@16@0:8";
        "variantCode" => absent_component, c"@16@0:8";
        "usesMetricSystem" => uses_metric_system, c"B16@0:8";
        "displayNameForKey:value:" => display_name_for_key, c"@32@0:8@16@24";
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Get` hands back the same object every time and does not hand over a
    /// reference with it - so the one thing that must be true is that it is the
    /// singleton, and not a fresh locale the caller would be expected to free.
    #[test]
    fn the_system_locale_is_the_one_locale() {
        crate::bootstrap();
        let address = cf::symbol("CFLocaleGetSystem").expect("the name has to resolve");
        // SAFETY: the address of `CFLocaleGetSystem`, which takes no argument
        // and returns an object.
        let system: unsafe extern "C" fn() -> Id = unsafe { std::mem::transmute(address as usize) };
        let (first, second) = unsafe { (system(), system()) };
        assert!(!first.is_null());
        assert_eq!(first, second, "a Get answers with one object");
        assert_eq!(
            first,
            shared(),
            "and it is the locale every other call gets"
        );
    }

    /// The components a caller reads through the CoreFoundation spelling are
    /// the ones the class answers, and a component this host has no data for is
    /// nil rather than an invented one.
    #[test]
    fn the_locale_answers_the_components_it_can_derive() {
        crate::bootstrap();
        let address = cf::symbol("CFLocaleGetValue").expect("the name has to resolve");
        // SAFETY: the address of `CFLocaleGetValue`, which takes a locale and a
        // key and returns an object.
        let value: unsafe extern "C" fn(Id, Id) -> Id =
            unsafe { std::mem::transmute(address as usize) };
        let ask = |key: &str| {
            let key = crate::string::from_str(key);
            // SAFETY: a live locale and a string this test made.
            unsafe { value(shared(), key) }
        };
        let text = |object: Id| {
            // SAFETY: an `NSString` this runtime made, or nil.
            String::from_utf8(unsafe { crate::string::bytes(object) }).expect("utf-8")
        };
        assert_eq!(text(ask("kCFLocaleIdentifier")), identifier());
        assert_eq!(text(ask("kCFLocaleLanguageCode")), language());
        assert_eq!(text(ask("kCFLocaleCountryCode")), country());
        assert!(
            ask("kCFLocaleCurrencyCode").is_null(),
            "a currency is locale data this tree does not carry"
        );
        // A `Get`, so the same object each time rather than one per call.
        assert_eq!(ask("kCFLocaleIdentifier"), ask("kCFLocaleIdentifier"));
    }

    /// Whether the country measures in metres is a fact about the country, and
    /// the answer is a boolean object rather than a string.
    /// Whether the country measures in metres is a fact about the country, and
    /// the two answers derived from it cannot disagree.
    #[test]
    fn the_measurement_system_follows_the_country() {
        let locale = Locale::current();
        let system = locale
            .component(b"kCFLocaleMeasurementSystem")
            .expect("every country has one");
        assert_eq!(system == "Metric", locale.uses_metric());
        assert_eq!(system == "U.S.", country() == "US");
        assert!(
            locale.component(b"kCFLocaleDecimalSeparator").is_none(),
            "a separator is locale data this tree does not carry"
        );
    }

    /// A search folds case by the locale's collator: Turkish pairs `I` with a
    /// dotless i (U+0131), and nothing else does.
    #[test]
    fn a_turkish_locale_folds_a_search_the_turkish_way() {
        use corefoundation::api::CFStringFindWithOptionsAndLocale as find;
        crate::bootstrap();
        const CASE_INSENSITIVE: u64 = 1;
        let haystack = crate::string::from_str("I") as corefoundation::base::CFTypeRef;
        let dotless = crate::string::from_str("\u{131}") as corefoundation::base::CFTypeRef;
        let turkish = new_named(crate::string::from_str("tr_TR"));
        let turkish_upper = new_named(crate::string::from_str("TR_TR"));
        let english = new_named(crate::string::from_str("en_US"));
        // SAFETY: live strings and locales; no result is asked for.
        unsafe {
            let none = std::ptr::null_mut();
            let in_locale =
                |locale: Id| find(haystack, dotless, 0, 1, CASE_INSENSITIVE, locale as _, none);
            assert_eq!(in_locale(turkish), 1);
            assert_eq!(in_locale(turkish_upper), 1);
            assert_eq!(in_locale(english), 0);
        }
    }

    #[test]
    fn a_named_locale_answers_its_own_components() {
        let posix = Locale::named("en_US_POSIX");
        assert_eq!(posix.identifier, "en_US_POSIX");
        assert_eq!(posix.language, "en");
        assert_eq!(posix.country.as_deref(), Some("US"));
        assert!(!posix.uses_metric());
        let scripted = Locale::named("zh-Hant-TW");
        assert_eq!(scripted.language, "zh");
        assert_eq!(scripted.country.as_deref(), Some("TW"));
        assert_eq!(Locale::named("fr").country, None);
    }

    #[test]
    fn a_posix_name_splits_into_a_language_and_a_country() {
        assert_eq!(split("fr_CA.UTF-8"), ("fr".into(), "CA".into()));
        assert_eq!(split("en_GB@euro"), ("en".into(), "GB".into()));
        assert_eq!(split("de"), ("de".into(), "US".into()));
        assert_eq!(split(""), ("en".into(), "US".into()));
    }
}
