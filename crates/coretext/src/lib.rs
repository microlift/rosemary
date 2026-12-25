#![allow(
    non_snake_case,
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref
)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::hash::BuildHasherDefault;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections::{self, Number};
use foundation::geometry::{NSPoint, NSRect, NSSize};

use chrome::fonts::{self, FaceInfo, LoadedFace};

mod collection;
mod face;

pub use collection::*;
pub use face::*;

const ATTRIBUTE_GLOBALS: &[(&str, &str)] = &[
    // The attributed-string keys are shared with AppKit's where both
    // exist, which is how one attributed string serves both frameworks.
    ("_kCTFontAttributeName", "NSFont"),
    ("_kCTFontCascadeListAttribute", "CTFontCascadeListAttribute"),
    ("_kCTFontFamilyNameAttribute", "CTFontFamilyNameAttribute"),
    ("_kCTFontFormatAttribute", "NSCTFontFormatAttribute"),
    ("_kCTFontWidthTrait", "NSCTFontProportionTrait"),
    (
        "_kCTFontVariationAxesAttribute",
        "NSCTFontVariationAxesAttribute",
    ),
    (
        "_kCTFontManagerRegisteredFontsChangedNotification",
        "CTFontManagerFontChangedNotification",
    ),
    ("_kCTWritingDirectionAttributeName", "NSWritingDirection"),
    (
        "_kCTFontFeatureSelectorIdentifierKey",
        "CTFeatureSelectorIdentifier",
    ),
    (
        "_kCTFontFeatureSettingsAttribute",
        "CTFontFeatureSettingsAttribute",
    ),
    (
        "_kCTFontFeatureTypeIdentifierKey",
        "CTFeatureTypeIdentifier",
    ),
    ("_kCTFontLanguagesAttribute", "CTFontLanguagesAttribute"),
    ("_kCTFontNameAttribute", "CTFontNameAttribute"),
    ("_kCTFontSizeAttribute", "CTFontSizeAttribute"),
    ("_kCTFontSlantTrait", "CTFontSlantTrait"),
    ("_kCTFontStyleNameAttribute", "CTFontStyleNameAttribute"),
    ("_kCTFontSymbolicTrait", "CTFontSymbolicTrait"),
    ("_kCTFontTraitsAttribute", "CTFontTraitsAttribute"),
    ("_kCTFontURLAttribute", "CTFontURLAttribute"),
    ("_kCTFontVariationAttribute", "NSCTFontVariationAttribute"),
    (
        "_kCTFontVariationAxisIdentifierKey",
        VARIATION_AXIS_IDENTIFIER,
    ),
    (
        "_kCTFontVariationAxisMinimumValueKey",
        VARIATION_AXIS_MINIMUM,
    ),
    (
        "_kCTFontVariationAxisMaximumValueKey",
        VARIATION_AXIS_MAXIMUM,
    ),
    (
        "_kCTFontVariationAxisDefaultValueKey",
        VARIATION_AXIS_DEFAULT,
    ),
    ("_kCTFontVariationAxisNameKey", VARIATION_AXIS_NAME),
    ("_kCTFontVariationAxisHiddenKey", VARIATION_AXIS_HIDDEN),
    ("_kCTFontWeightTrait", "CTFontWeightTrait"),
    ("_kCTForegroundColorAttributeName", "CTForegroundColor"),
    (
        "_kCTForegroundColorFromContextAttributeName",
        "CTForegroundColorFromContext",
    ),
    ("_kCTKernAttributeName", "NSKern"),
    ("_kCTLigatureAttributeName", "NSLigature"),
    ("_kCTParagraphStyleAttributeName", "NSParagraphStyle"),
    ("_kCTUnderlineStyleAttributeName", "NSUnderline"),
    ("_kCTUnderlineColorAttributeName", "CTUnderlineColor"),
    ("_kCTStrokeWidthAttributeName", "NSStrokeWidth"),
    ("_kCTStrokeColorAttributeName", "CTStrokeColor"),
    ("_kCTSuperscriptAttributeName", "NSSuperScript"),
    ("_kCTGlyphInfoAttributeName", "NSGlyphInfo"),
    ("_kCTLanguageAttributeName", "NSLanguage"),
    (
        "_kCTTypesetterOptionForcedEmbeddingLevel",
        "CTTypesetterOptionForcedEmbeddingLevel",
    ),
    ("_kCTVerticalFormsAttributeName", "CTVerticalForms"),
    // Font names and collections.
    (
        "_kCTFontCollectionRemoveDuplicatesOption",
        "NSCTFontCollectionRemoveDuplicatesOption",
    ),
    ("_kCTFontDisplayNameAttribute", "NSFontVisibleNameAttribute"),
];

/// Where a resolved font's face lives. Private to this runtime, so a guest
/// copying attributes between descriptors carries them along unexamined.
const PATH_KEY: &str = "RosemaryFontFilePath";
const INDEX_KEY: &str = "RosemaryFontFileIndex";

/// A size CoreText uses for a font created with none.
const DEFAULT_SIZE: f64 = 12.0;

/// `kCTFontItalicTrait`, `kCTFontBoldTrait` and `kCTFontMonoSpaceTrait`.
const VARIATION_AXIS_IDENTIFIER: &str = "NSCTVariationAxisIdentifier";
const VARIATION_AXIS_MINIMUM: &str = "NSCTVariationAxisMinimumValue";
const VARIATION_AXIS_MAXIMUM: &str = "NSCTVariationAxisMaximumValue";
const VARIATION_AXIS_DEFAULT: &str = "NSCTVariationAxisDefaultValue";
const VARIATION_AXIS_NAME: &str = "NSCTVariationAxisName";
const VARIATION_AXIS_HIDDEN: &str = "NSCTVariationAxisHidden";

const ITALIC_TRAIT: u32 = 1 << 0;
const BOLD_TRAIT: u32 = 1 << 1;
const MONOSPACE_TRAIT: u32 = 1 << 10;
const COLOR_GLYPHS_TRAIT: u32 = 1 << 13;
const EXPANDED_TRAIT: u32 = 1 << 5;
const CONDENSED_TRAIT: u32 = 1 << 6;

fn key(text: &'static str) -> CFTypeRef {
    foundation::notification::name_object(text) as CFTypeRef
}

fn type_policy() -> Policy {
    Policy::from_type_callbacks()
}

fn new_dictionary(pairs: &[(CFTypeRef, CFTypeRef)]) -> CFTypeRef {
    collections::new_dictionary(pairs, Policy::from_key_callbacks(), type_policy(), false)
}

fn release(object: CFTypeRef) {
    if !object.is_null() {
        // SAFETY: a reference the caller owns.
        unsafe { corefoundation::api::CFRelease(object) };
    }
}

pub fn get(dictionary: CFTypeRef, name: &'static str) -> CFTypeRef {
    // SAFETY: null, or a dictionary a guest received from this runtime.
    match unsafe { collections::dictionary(dictionary) } {
        Some(_) => unsafe { corefoundation::api::CFDictionaryGetValue(dictionary, key(name)) },
        None => std::ptr::null(),
    }
}

fn get_string(dictionary: CFTypeRef, name: &'static str) -> Option<String> {
    let value = get(dictionary, name);
    if value.is_null() {
        return None;
    }
    // SAFETY: font attributes named as strings hold strings.
    let bytes = unsafe { foundation::string::bytes(value as _) };
    String::from_utf8(bytes).ok()
}

fn get_number(dictionary: CFTypeRef, name: &'static str) -> Option<f64> {
    let value = get(dictionary, name);
    // SAFETY: null or an object this runtime allocated.
    unsafe { collections::number(value) }.map(|number| number.as_f64())
}

fn string(text: &str) -> CFTypeRef {
    foundation::string::from_str(text) as CFTypeRef
}

/// CoreText's weight trait, from -1 to 1, as an OpenType weight class.
fn weight_class(weight: f64) -> u16 {
    const STOPS: [(f64, u16); 9] = [
        (-0.8, 100),
        (-0.6, 200),
        (-0.4, 300),
        (0.0, 400),
        (0.23, 500),
        (0.3, 600),
        (0.4, 700),
        (0.56, 800),
        (0.62, 900),
    ];
    STOPS
        .iter()
        .min_by(|a, b| (a.0 - weight).abs().total_cmp(&(b.0 - weight).abs()))
        .map_or(400, |stop| stop.1)
}

/// The inverse of [`weight_class`].
fn weight_trait(class: u16) -> f64 {
    match class {
        0..=150 => -0.8,
        151..=250 => -0.6,
        251..=350 => -0.4,
        351..=450 => 0.0,
        451..=550 => 0.23,
        551..=650 => 0.3,
        651..=750 => 0.4,
        751..=850 => 0.56,
        _ => 0.62,
    }
}

fn symbolic_traits(info: &FaceInfo) -> u32 {
    let mut traits = 0;
    if info.italic {
        traits |= ITALIC_TRAIT;
    }
    if info.weight >= 600 {
        traits |= BOLD_TRAIT;
    }
    if info.monospace {
        traits |= MONOSPACE_TRAIT;
    }
    match info.width.cmp(&fonts::NORMAL_WIDTH) {
        std::cmp::Ordering::Less => traits |= CONDENSED_TRAIT,
        std::cmp::Ordering::Equal => {}
        std::cmp::Ordering::Greater => traits |= EXPANDED_TRAIT,
    }
    traits
}

/// Language codes for the scripts a face has glyphs for, which is what Qt
/// decides a family's writing systems from.
fn languages(face: &LoadedFace) -> Vec<&'static str> {
    const SAMPLES: [(char, &str); 12] = [
        ('a', "en"),
        ('\u{0431}', "ru"),
        ('\u{03b1}', "el"),
        ('\u{05d0}', "he"),
        ('\u{0639}', "ar"),
        ('\u{0e01}', "th"),
        ('\u{0915}', "hi"),
        ('\u{4e2d}', "zh-Hans"),
        ('\u{7e41}', "zh-Hant"),
        ('\u{3042}', "ja"),
        ('\u{d55c}', "ko"),
        ('\u{1ea1}', "vi"),
    ];
    SAMPLES
        .iter()
        .filter(|(sample, _)| face.face().glyph_index(*sample).is_some())
        .map(|(_, language)| *language)
        .collect()
}

/// The attributes of `info` at `size`, as a font or descriptor.
pub fn face_attributes(info: &FaceInfo, size: f64) -> CFTypeRef {
    let mut owned = Vec::new();
    let mut own = |object: CFTypeRef| {
        owned.push(object);
        object
    };
    let weight = own(collections::new_number(Number::Float(weight_trait(
        info.weight,
    ))));
    let slant = own(collections::new_number(Number::Float(match info.italic {
        true => 0.07,
        false => 0.0,
    })));
    // A width class is a tenth of the trait's -1 to 1 range.
    let width = own(collections::new_number(Number::Float(
        (f64::from(info.width) - f64::from(fonts::NORMAL_WIDTH)) / 10.0,
    )));
    let symbolic = own(collections::new_number(Number::Integer(i64::from(
        symbolic_traits(info),
    ))));
    let traits = own(new_dictionary(&[
        (key("CTFontWeightTrait"), weight),
        (key("CTFontSlantTrait"), slant),
        (key("NSCTFontProportionTrait"), width),
        (key("CTFontSymbolicTrait"), symbolic),
    ]));
    let postscript = match info.postscript.is_empty() {
        true => format!(
            "{}-{}",
            info.family.replace(' ', ""),
            info.style.replace(' ', "")
        ),
        false => info.postscript.clone(),
    };
    let language_list: Vec<CFTypeRef> = fonts::load(&info.path, info.index)
        .map(|face| languages(&face).into_iter().map(string).collect())
        .unwrap_or_default();
    let languages = own(collections::new_array(&language_list, type_policy(), false));
    for language in language_list {
        release(language);
    }
    let pairs = [
        (key("CTFontFamilyNameAttribute"), own(string(&info.family))),
        (key("CTFontStyleNameAttribute"), own(string(&info.style))),
        (key("CTFontNameAttribute"), own(string(&postscript))),
        (
            key("CTFontSizeAttribute"),
            own(collections::new_number(Number::Float(size))),
        ),
        (key("CTFontTraitsAttribute"), traits),
        (key("CTFontLanguagesAttribute"), languages),
        (
            key("CTFontURLAttribute"),
            own(corefoundation::url::new_file_url(&info.path, false)),
        ),
        (key(PATH_KEY), own(string(&info.path))),
        (
            key(INDEX_KEY),
            own(collections::new_number(Number::Integer(i64::from(
                info.index,
            )))),
        ),
    ];
    let font = new_dictionary(&pairs);
    for object in owned {
        release(object);
    }
    font
}

/// The face a descriptor names: its own file where it has been resolved, and
/// otherwise the best match for its family, weight and slant.
fn resolve(descriptor: CFTypeRef) -> Option<FaceInfo> {
    if let Some(path) = get_string(descriptor, PATH_KEY) {
        let index = get_number(descriptor, INDEX_KEY).unwrap_or(0.0) as u32;
        let family = get_string(descriptor, "CTFontFamilyNameAttribute").unwrap_or_default();
        let style = get_string(descriptor, "CTFontStyleNameAttribute").unwrap_or_default();
        if let Some(found) = fonts::all_faces()
            .into_iter()
            .find(|face| face.path == path && face.index == index)
        {
            return Some(found);
        }
        return Some(FaceInfo {
            family,
            style,
            postscript: String::new(),
            path,
            index,
            weight: 400,
            width: fonts::NORMAL_WIDTH,
            italic: false,
            monospace: false,
        });
    }
    let traits = get(descriptor, "CTFontTraitsAttribute");
    let weight = get_number(traits, "CTFontWeightTrait").map_or(400, weight_class);
    let symbolic = get_number(traits, "CTFontSymbolicTrait").unwrap_or(0.0) as u32;
    let slant = get_number(traits, "CTFontSlantTrait").unwrap_or(0.0);
    let weight = match symbolic & BOLD_TRAIT != 0 {
        true => weight.max(700),
        false => weight,
    };
    let italic = symbolic & ITALIC_TRAIT != 0 || slant > 0.0;
    let family = get_string(descriptor, "CTFontFamilyNameAttribute")
        .or_else(|| get_string(descriptor, "CTFontNameAttribute"))
        .unwrap_or_default();
    let style = get_string(descriptor, "CTFontStyleNameAttribute");
    if let Some(style) = style
        && let Some(face) = fonts::all_faces().into_iter().find(|face| {
            face.family.eq_ignore_ascii_case(&family) && face.style.eq_ignore_ascii_case(&style)
        })
    {
        return Some(face);
    }
    fonts::resolve(&family, weight, italic)
}

/// A font for `descriptor` at `size`, keeping every attribute the descriptor
/// had that the face does not replace.
fn make_font(descriptor: CFTypeRef, size: f64) -> CFTypeRef {
    let size = match size > 0.0 {
        true => size,
        false => get_number(descriptor, "CTFontSizeAttribute")
            .filter(|size| *size > 0.0)
            .unwrap_or(DEFAULT_SIZE),
    };
    let Some(info) = resolve(descriptor) else {
        // No face at all: the descriptor with its size, so that the font
        // still answers its names.
        let size = collections::new_number(Number::Float(size));
        let overrides = new_dictionary(&[(key("CTFontSizeAttribute"), size)]);
        let font = merged_attributes(descriptor, overrides);
        release(overrides);
        release(size);
        return font;
    };
    let resolved = face_attributes(&info, size);
    let font = merged_attributes(descriptor, resolved);
    release(resolved);
    font
}

/// Copy `base`'s attributes with `overrides` layered on top.
fn merged_attributes(base: CFTypeRef, overrides: CFTypeRef) -> CFTypeRef {
    let mut pairs = Vec::new();
    for object in [base, overrides] {
        // SAFETY: null, or a dictionary a guest received from this runtime.
        if let Some(contents) = unsafe { collections::dictionary(object) } {
            pairs.extend(contents.entries().iter().copied());
        }
    }
    new_dictionary(&pairs)
}

/// Marker address used as the associated-object key for [`FontCacheGuard`].
static CACHE_GUARD_KEY: u8 = 0;

/// What an immutable font's attributes resolve to. The face is held weakly so
/// `fonts::load`'s byte budget, not how long a font lives, decides how long a
/// face stays loaded; a face that is gone, or never loaded, is loaded again.
#[derive(Clone)]
struct FontEntry {
    source: Option<(Arc<str>, u32)>,
    variations: Arc<[fonts::Variation]>,
    face: Weak<LoadedFace>,
    size: f64,
}

impl FontEntry {
    fn read(font: CFTypeRef) -> Self {
        let source = get_string(font, PATH_KEY).map(|path| {
            let index = get_number(font, INDEX_KEY).unwrap_or(0.0) as u32;
            (Arc::from(path), index)
        });
        let variations = face::variation_by_tag(font)
            .into_iter()
            .map(|(axis, value)| (axis, value as f32))
            .collect();
        Self {
            source,
            variations,
            face: Weak::new(),
            size: get_number(font, "CTFontSizeAttribute").unwrap_or(0.0),
        }
    }

    fn load(&self) -> Option<Arc<LoadedFace>> {
        let (path, index) = self.source.as_ref()?;
        fonts::load_varied(path, *index, &self.variations)
    }
}

/// A font's face, size and points per font unit, for one call.
struct CachedFont {
    face: Option<Arc<LoadedFace>>,
    size: f64,
    scale: f64,
}

impl CachedFont {
    fn new(face: Option<Arc<LoadedFace>>, size: f64) -> Self {
        let scale = face.as_ref().map_or(0.0, |f| compute_scale(size, f));
        Self { face, size, scale }
    }
}

/// Associated with each cached immutable font so deallocation evicts its entry
/// before the font's address can be reused.
struct FontCacheGuard(usize);

impl Drop for FontCacheGuard {
    fn drop(&mut self) {
        FONT_CACHE
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

static FONT_CACHE: RwLock<objc::address::AddressMap<FontEntry>> =
    RwLock::new(HashMap::with_hasher(BuildHasherDefault::new()));
static CACHE_INSTALL_LOCK: Mutex<()> = Mutex::new(());

fn cache_guard_class() -> &'static objc::class::Class {
    static CLASS: OnceLock<&'static objc::class::Class> = OnceLock::new();
    CLASS.get_or_init(|| {
        corefoundation::boxed::register::<FontCacheGuard>(
            c"__RosemaryCTFontCacheGuard",
            None,
            false,
        )
    })
}

fn compute_scale(size: f64, face: &LoadedFace) -> f64 {
    let (size, _) = drawn(size, face);
    size / f64::from(face.face().units_per_em().max(1))
}

/// The size a face's glyphs are drawn at and how far their baseline moves, in
/// points. Core Text sets Apple's emoji an eighth of an em low, and at text
/// sizes enlarges them by a quarter, easing back to the size asked for.
// FIXME (ACCURACY): the font's tracking at those sizes is not applied.
pub fn drawn(size: f64, face: &LoadedFace) -> (f64, f64) {
    const TEXT_SIZE: f64 = 16.0;
    const DISPLAY_SIZE: f64 = 24.0;
    const LOWERED: f64 = -1.0 / 8.0;
    if !face.is_apple_emoji() {
        (size, 0.0)
    } else if size >= DISPLAY_SIZE {
        (size, size * LOWERED)
    } else if size > TEXT_SIZE {
        let eased = (DISPLAY_SIZE - size) / 2.0;
        (size + eased, (DISPLAY_SIZE + eased * 2.0) * LOWERED)
    } else {
        (size * 1.25, size * 2.0 * LOWERED)
    }
}

/// Record `entry` for `font` and tie its eviction to the font's deallocation.
fn install(font: CFTypeRef, entry: FontEntry) {
    let key = font as usize;
    let guard = {
        let _install = CACHE_INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if FONT_CACHE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key)
        {
            return;
        }
        let guard = corefoundation::boxed::make(cache_guard_class(), FontCacheGuard(key));
        if !guard.is_null() {
            FONT_CACHE
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, entry);
            objc::arc::set_associated_with_policy(
                font as objc::object::Id,
                std::ptr::from_ref(&CACHE_GUARD_KEY).cast(),
                guard as objc::object::Id,
                objc::arc::OBJC_ASSOCIATION_RETAIN_NONATOMIC,
            );
        }
        guard
    };
    if !guard.is_null() {
        release(guard);
    }
}

fn cached(font: CFTypeRef) -> Option<CachedFont> {
    if font.is_null() {
        return None;
    }
    let key = font as usize;
    let hit = FONT_CACHE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned();
    let Some(entry) = hit else {
        // SAFETY: null, or a dictionary a guest received from this runtime.
        let mutable = unsafe { collections::dictionary(font) }?.mutable;
        let mut entry = FontEntry::read(font);
        let face = entry.load();
        let size = entry.size;
        if !mutable {
            entry.face = face.as_ref().map_or_else(Weak::new, Arc::downgrade);
            install(font, entry);
        }
        return Some(CachedFont::new(face, size));
    };
    if let Some(face) = entry.face.upgrade() {
        return Some(CachedFont::new(Some(face), entry.size));
    }
    let face = entry.load();
    if let Some(face) = &face
        && let Some(stored) = FONT_CACHE
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&key)
    {
        stored.face = Arc::downgrade(face);
    }
    Some(CachedFont::new(face, entry.size))
}

pub fn loaded(font: CFTypeRef) -> Option<Arc<LoadedFace>> {
    cached(font).and_then(|entry| entry.face)
}

pub fn font_size(font: CFTypeRef) -> f64 {
    cached(font).map_or(0.0, |entry| entry.size)
}

/// The face a font draws with and its size in points, for text AppKit draws
/// itself.
pub fn face_of(font: CFTypeRef) -> Option<(Arc<LoadedFace>, f64)> {
    let entry = cached(font)?;
    Some((entry.face?, entry.size))
}

/// Points per font unit.
pub fn scale(font: CFTypeRef, face: &LoadedFace) -> f64 {
    compute_scale(font_size(font), face)
}

pub unsafe extern "C" fn CTFontCreateUIFontForLanguage(
    kind: u32,
    size: f64,
    _language: CFTypeRef,
) -> CFTypeRef {
    // `kCTFontUIFontUserFixedPitch` is 1; every other kind is proportional.
    let family = fonts::default_family(kind == 1).unwrap_or_else(|| "Sans".to_string());
    let name = string(&family);
    let descriptor = new_dictionary(&[(key("CTFontFamilyNameAttribute"), name)]);
    let font = make_font(descriptor, if size > 0.0 { size } else { 13.0 });
    release(descriptor);
    release(name);
    font
}

pub unsafe extern "C" fn CTFontCreateWithName(
    name: CFTypeRef,
    size: f64,
    _matrix: *const c_void,
) -> CFTypeRef {
    if name.is_null() {
        return std::ptr::null();
    }
    let descriptor = new_dictionary(&[
        (key("CTFontNameAttribute"), name),
        (key("CTFontFamilyNameAttribute"), name),
    ]);
    let font = make_font(descriptor, size);
    release(descriptor);
    font
}

pub unsafe extern "C" fn CTFontCopyFontDescriptor(font: CFTypeRef) -> CFTypeRef {
    if font.is_null() {
        return std::ptr::null();
    }
    unsafe { corefoundation::api::CFRetain(font) }
}

/// A font serves as its own graphics font.
pub unsafe extern "C" fn CTFontCopyGraphicsFont(
    font: CFTypeRef,
    attributes: *mut CFTypeRef,
) -> CFTypeRef {
    if font.is_null() {
        return std::ptr::null();
    }
    if !attributes.is_null() {
        // SAFETY: the caller supplied the documented optional output pointer.
        unsafe { *attributes = corefoundation::api::CFRetain(font) };
    }
    unsafe { corefoundation::api::CFRetain(font) }
}

fn copy_string_attribute(font: CFTypeRef, name: &'static str) -> CFTypeRef {
    let value = get(font, name);
    match value.is_null() {
        true => std::ptr::null(),
        // SAFETY: a live attribute value.
        false => unsafe { corefoundation::api::CFRetain(value) },
    }
}

pub unsafe extern "C" fn CTFontCopyName(font: CFTypeRef, name_key: CFTypeRef) -> CFTypeRef {
    if let Some(name) = face::copy_name(font, name_key) {
        return name;
    }
    // A face without the record, or a font with no face: the names the font
    // was described with.
    let wanted = [
        ("CTFontFamilyNameKey", "CTFontFamilyNameAttribute"),
        ("CTFontSubFamilyNameKey", "CTFontStyleNameAttribute"),
        ("CTFontStyleNameKey", "CTFontStyleNameAttribute"),
        ("CTFontPostScriptNameKey", "CTFontNameAttribute"),
        ("CTFontUniqueNameKey", "CTFontNameAttribute"),
        ("CTFontFullNameKey", "CTFontNameAttribute"),
    ];
    for (name, attribute) in wanted {
        // SAFETY: both are strings, or `name_key` is null.
        if !name_key.is_null() && unsafe { corefoundation::api::CFEqual(name_key, key(name)) } != 0
        {
            return copy_string_attribute(font, attribute);
        }
    }
    std::ptr::null()
}

pub unsafe extern "C" fn CTFontCopyFamilyName(font: CFTypeRef) -> CFTypeRef {
    copy_string_attribute(font, "CTFontFamilyNameAttribute")
}

pub unsafe extern "C" fn CTFontCopyPostScriptName(font: CFTypeRef) -> CFTypeRef {
    copy_string_attribute(font, "CTFontNameAttribute")
}

pub unsafe extern "C" fn CTFontGetSymbolicTraits(font: CFTypeRef) -> u32 {
    let traits = get(font, "CTFontTraitsAttribute");
    let traits = get_number(traits, "CTFontSymbolicTrait").unwrap_or(0.0) as u32;
    match loaded(font).is_some_and(|face| face.has_color_glyphs()) {
        true => traits | COLOR_GLYPHS_TRAIT,
        false => traits,
    }
}

pub unsafe extern "C" fn CTFontGetUnitsPerEm(font: CFTypeRef) -> u32 {
    loaded(font).map_or(1000, |face| u32::from(face.face().units_per_em()))
}

pub unsafe extern "C" fn CTFontGetSize(font: CFTypeRef) -> f64 {
    font_size(font)
}

fn metric(
    font: CFTypeRef,
    read: impl Fn(&owned_ttf_parser::Face<'_>) -> f64,
    fallback: f64,
) -> f64 {
    match cached(font) {
        Some(entry) => match entry.face {
            Some(face) => read(face.face()) * entry.scale,
            None => entry.size * fallback,
        },
        None => 0.0,
    }
}

pub unsafe extern "C" fn CTFontGetAscent(font: CFTypeRef) -> f64 {
    metric(font, |face| f64::from(face.ascender()), 0.8)
}

pub unsafe extern "C" fn CTFontGetDescent(font: CFTypeRef) -> f64 {
    metric(font, |face| -f64::from(face.descender()), 0.2)
}

pub unsafe extern "C" fn CTFontGetLeading(font: CFTypeRef) -> f64 {
    metric(font, |face| f64::from(face.line_gap()), 0.0)
}

pub unsafe extern "C" fn CTFontGetCapHeight(font: CFTypeRef) -> f64 {
    metric(
        font,
        |face| f64::from(face.capital_height().unwrap_or(face.ascender() * 7 / 10)),
        0.7,
    )
}

pub unsafe extern "C" fn CTFontGetXHeight(font: CFTypeRef) -> f64 {
    metric(
        font,
        |face| f64::from(face.x_height().unwrap_or(face.ascender() / 2)),
        0.5,
    )
}

pub unsafe extern "C" fn CTFontGetSlantAngle(font: CFTypeRef) -> f64 {
    loaded(font).map_or(0.0, |face| f64::from(face.face().italic_angle()))
}

pub unsafe extern "C" fn CTFontGetUnderlinePosition(font: CFTypeRef) -> f64 {
    metric(
        font,
        |face| f64::from(face.underline_metrics().map_or(-100, |m| m.position)),
        -0.1,
    )
}

pub unsafe extern "C" fn CTFontGetUnderlineThickness(font: CFTypeRef) -> f64 {
    metric(
        font,
        |face| f64::from(face.underline_metrics().map_or(50, |m| m.thickness)),
        0.05,
    )
}

fn rect(left: f64, bottom: f64, right: f64, top: f64) -> NSRect {
    NSRect {
        origin: NSPoint { x: left, y: bottom },
        size: NSSize {
            width: right - left,
            height: top - bottom,
        },
    }
}

fn bounding_box(entry: Option<&CachedFont>) -> NSRect {
    match entry {
        Some(CachedFont {
            face: Some(face),
            scale: s,
            ..
        }) => {
            let b = face.face().global_bounding_box();
            rect(
                f64::from(b.x_min) * *s,
                f64::from(b.y_min) * *s,
                f64::from(b.x_max) * *s,
                f64::from(b.y_max) * *s,
            )
        }
        other => {
            let size = other.map_or(0.0, |entry| entry.size);
            rect(0.0, size * -0.2, size * 0.6, size * 0.8)
        }
    }
}

pub unsafe extern "C" fn CTFontGetBoundingBox(font: CFTypeRef) -> NSRect {
    bounding_box(cached(font).as_ref())
}

/// The box a glyph's picture fills, if it is one.
fn image_box(face: &LoadedFace, glyph: u16, size: f64, s: f64) -> Option<NSRect> {
    if !face.has_color_glyphs() {
        return None;
    }
    let image = fonts::glyph_image(face.face(), glyph, u16::MAX)?;
    let (_, lowered) = drawn(size, face);
    Some(rect(
        image.x * s,
        image.y * s + lowered,
        (image.x + image.width) * s,
        (image.y + image.height) * s + lowered,
    ))
}

pub unsafe extern "C" fn CTFontGetBoundingRectsForGlyphs(
    font: CFTypeRef,
    _orientation: u32,
    glyphs: *const u16,
    bounds: *mut NSRect,
    count: isize,
) -> NSRect {
    let count = count.max(0) as usize;
    if count == 0 {
        return NSRect::default();
    }
    let entry = cached(font);
    let resolved = entry
        .as_ref()
        .and_then(|entry| Some((entry.face.as_ref()?, entry.scale)));
    let fallback = match (resolved, glyphs.is_null()) {
        (Some(_), false) => NSRect::default(),
        _ => bounding_box(entry.as_ref()),
    };
    let mut union: Option<NSRect> = None;
    for at in 0..count {
        let glyph_rect = match (resolved, glyphs.is_null()) {
            (Some((face, s)), false) => {
                // SAFETY: the caller supplies `count` glyphs.
                let glyph = unsafe { *glyphs.add(at) };
                let size = entry.as_ref().map_or(0.0, |entry| entry.size);
                image_box(face, glyph, size, s).unwrap_or_else(|| {
                    face.face()
                        .glyph_bounding_box(owned_ttf_parser::GlyphId(glyph))
                        .map_or(NSRect::default(), |b| {
                            rect(
                                f64::from(b.x_min) * s,
                                f64::from(b.y_min) * s,
                                f64::from(b.x_max) * s,
                                f64::from(b.y_max) * s,
                            )
                        })
                })
            }
            _ => fallback,
        };
        if !bounds.is_null() {
            // SAFETY: the caller supplies `count` writable rectangles.
            unsafe { bounds.add(at).write(glyph_rect) };
        }
        union = Some(match union {
            None => glyph_rect,
            Some(u) => rect(
                u.origin.x.min(glyph_rect.origin.x),
                u.origin.y.min(glyph_rect.origin.y),
                (u.origin.x + u.size.width).max(glyph_rect.origin.x + glyph_rect.size.width),
                (u.origin.y + u.size.height).max(glyph_rect.origin.y + glyph_rect.size.height),
            ),
        });
    }
    union.unwrap_or_default()
}

pub unsafe extern "C" fn CTFontGetAdvancesForGlyphs(
    font: CFTypeRef,
    _orientation: u32,
    glyphs: *const u16,
    advances: *mut NSSize,
    count: isize,
) -> f64 {
    let count = count.max(0) as usize;
    if count == 0 {
        return 0.0;
    }
    let entry = cached(font);
    let resolved = entry
        .as_ref()
        .and_then(|entry| Some((entry.face.as_ref()?, entry.scale)));
    let fallback_width = entry.as_ref().map_or(0.0, |entry| entry.size) * 0.6;
    let mut total = 0.0;
    for at in 0..count {
        let width = match (resolved, glyphs.is_null()) {
            (Some((face, s)), false) => {
                // SAFETY: the caller supplies `count` glyphs.
                let glyph = unsafe { *glyphs.add(at) };
                let units = face
                    .face()
                    .glyph_hor_advance(owned_ttf_parser::GlyphId(glyph))
                    .unwrap_or(0);
                match face.is_apple_emoji() {
                    // Core Text sets these on whole points.
                    true => (f64::from(units) * s).round(),
                    false => f64::from(units) * s,
                }
            }
            _ => fallback_width,
        };
        if !advances.is_null() {
            // SAFETY: the caller supplies `count` writable advances.
            unsafe { advances.add(at).write(NSSize { width, height: 0.0 }) };
        }
        total += width;
    }
    total
}

/// Glyphs for UTF-16 characters: a surrogate pair's glyph goes at its first
/// unit and zero at its second, and the answer is whether every character
/// had one.
pub unsafe extern "C" fn CTFontGetGlyphsForCharacters(
    font: CFTypeRef,
    characters: *const u16,
    glyphs: *mut u16,
    count: isize,
) -> u8 {
    let Ok(count) = usize::try_from(count) else {
        return 0;
    };
    if count == 0 {
        return 1;
    }
    if characters.is_null() || glyphs.is_null() {
        return 0;
    }
    // SAFETY: the caller supplies `count` readable characters and writable glyphs.
    let (units, out) = unsafe {
        (
            std::slice::from_raw_parts(characters, count),
            std::slice::from_raw_parts_mut(glyphs, count),
        )
    };
    let Some(face) = loaded(font) else {
        out.copy_from_slice(units);
        return 1;
    };
    let mut complete = true;
    let mut at = 0;
    while at < count {
        let unit = units[at];
        let (character, width) = match (unit, units.get(at + 1)) {
            (0xd800..=0xdbff, Some(&low @ 0xdc00..=0xdfff)) => (
                char::from_u32(
                    0x10000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(low) - 0xdc00),
                ),
                2,
            ),
            _ => (char::from_u32(u32::from(unit)), 1),
        };
        let glyph = character
            .and_then(|character| face.face().glyph_index(character))
            .map_or(0, |glyph| glyph.0);
        complete &= glyph != 0;
        out[at] = glyph;
        if width == 2 {
            out[at + 1] = 0;
        }
        at += width;
    }
    u8::from(complete)
}

pub unsafe extern "C" fn CTFontDescriptorCopyAttribute(
    descriptor: CFTypeRef,
    attribute: CFTypeRef,
) -> CFTypeRef {
    if descriptor.is_null() || attribute.is_null() {
        return std::ptr::null();
    }
    // SAFETY: null, or a dictionary a guest received from this runtime.
    if unsafe { collections::dictionary(descriptor) }.is_none() {
        return std::ptr::null();
    }
    let value = unsafe { corefoundation::api::CFDictionaryGetValue(descriptor, attribute) };
    if value.is_null() {
        value
    } else {
        unsafe { corefoundation::api::CFRetain(value) }
    }
}

/// `CFTypeRef CTFontDescriptorCopyLocalizedAttribute(CTFontDescriptorRef,
/// CFStringRef, CFStringRef *language)`: names here have no localizations, so
/// no language is reported.
pub unsafe extern "C" fn CTFontDescriptorCopyLocalizedAttribute(
    descriptor: CFTypeRef,
    attribute: CFTypeRef,
    language: *mut CFTypeRef,
) -> CFTypeRef {
    if !language.is_null() {
        // SAFETY: the caller's out-parameter.
        unsafe { language.write(std::ptr::null()) };
    }
    // SAFETY: the same descriptor and attribute.
    unsafe { CTFontDescriptorCopyAttribute(descriptor, attribute) }
}

/// `CFDictionaryRef CTFontDescriptorCopyAttributes(CTFontDescriptorRef)`: a
/// descriptor is its attributes.
pub unsafe extern "C" fn CTFontDescriptorCopyAttributes(descriptor: CFTypeRef) -> CFTypeRef {
    // SAFETY: null, or a descriptor this runtime made.
    unsafe { CTFontDescriptorCreateWithAttributes(descriptor) }
}

/// `CFTypeID CTFontDescriptorGetTypeID(void)`: a dictionary's, which is what
/// `CFGetTypeID` answers for one.
pub extern "C" fn CTFontDescriptorGetTypeID() -> corefoundation::base::CFTypeID {
    // SAFETY: no arguments.
    unsafe { corefoundation::api::CFDictionaryGetTypeID() }
}

/// `bool CTFontDescriptorIsSystemUIFont(CTFontDescriptorRef)`.
pub unsafe extern "C" fn CTFontDescriptorIsSystemUIFont(descriptor: CFTypeRef) -> bool {
    get_string(descriptor, "CTFontFamilyNameAttribute")
        .is_some_and(|family| fonts::default_family(false) == Some(family))
}

pub unsafe extern "C" fn CTFontCopyAttribute(font: CFTypeRef, attribute: CFTypeRef) -> CFTypeRef {
    unsafe { CTFontDescriptorCopyAttribute(font, attribute) }
}

pub unsafe extern "C" fn CTFontCopyTraits(font: CFTypeRef) -> CFTypeRef {
    let traits = get(font, "CTFontTraitsAttribute");
    match traits.is_null() {
        true => new_dictionary(&[]),
        // SAFETY: a live attribute value.
        false => unsafe { corefoundation::api::CFRetain(traits) },
    }
}

/// An unresolved descriptor is its attributes.
pub unsafe extern "C" fn CTFontDescriptorCreateWithAttributes(attributes: CFTypeRef) -> CFTypeRef {
    if attributes.is_null() {
        return std::ptr::null();
    }
    unsafe { corefoundation::api::CFRetain(attributes) }
}

pub unsafe extern "C" fn CTFontDescriptorCreateMatchingFontDescriptor(
    descriptor: CFTypeRef,
    _mandatory_attributes: CFTypeRef,
) -> CFTypeRef {
    if descriptor.is_null() {
        return std::ptr::null();
    }
    let info = resolve(descriptor);
    match info {
        Some(info) => {
            let size = get_number(descriptor, "CTFontSizeAttribute").unwrap_or(0.0);
            let resolved = face_attributes(&info, size);
            let merged = merged_attributes(descriptor, resolved);
            release(resolved);
            merged
        }
        None => unsafe { corefoundation::api::CFRetain(descriptor) },
    }
}

/// Every face of the descriptor's family, which is how Qt populates a family;
/// null for a family no font has.
pub unsafe extern "C" fn CTFontDescriptorCreateMatchingFontDescriptors(
    descriptor: CFTypeRef,
    _mandatory_attributes: CFTypeRef,
) -> CFTypeRef {
    if descriptor.is_null() {
        return std::ptr::null();
    }
    if get(descriptor, PATH_KEY).is_null()
        && let Some(family) = get_string(descriptor, "CTFontFamilyNameAttribute")
    {
        let style = get_string(descriptor, "CTFontStyleNameAttribute");
        let faces: Vec<CFTypeRef> = fonts::all_faces()
            .iter()
            .filter(|face| face.family.eq_ignore_ascii_case(&family))
            .filter(|face| {
                style
                    .as_ref()
                    .is_none_or(|style| face.style.eq_ignore_ascii_case(style))
            })
            .map(|face| face_attributes(face, 0.0))
            .collect();
        if faces.is_empty() {
            return std::ptr::null();
        }
        let array = collections::new_array(&faces, type_policy(), false);
        faces.into_iter().for_each(release);
        return array;
    }
    let matching =
        unsafe { CTFontDescriptorCreateMatchingFontDescriptor(descriptor, std::ptr::null()) };
    let array = collections::new_array(&[matching], type_policy(), false);
    release(matching);
    array
}

pub unsafe extern "C" fn CTFontDescriptorCreateCopyWithAttributes(
    original: CFTypeRef,
    attributes: CFTypeRef,
) -> CFTypeRef {
    if original.is_null() {
        return std::ptr::null();
    }
    merged_attributes(original, attributes)
}

pub unsafe extern "C" fn CTFontDescriptorCreateWithNameAndSize(
    name: CFTypeRef,
    size: f64,
) -> CFTypeRef {
    if name.is_null() {
        return std::ptr::null();
    }
    let size = collections::new_number(Number::Float(size));
    let descriptor = new_dictionary(&[
        (key("CTFontNameAttribute"), name),
        (key("CTFontSizeAttribute"), size),
    ]);
    release(size);
    descriptor
}

pub unsafe extern "C" fn CTFontCreateWithFontDescriptor(
    descriptor: CFTypeRef,
    size: f64,
    _matrix: *const c_void,
) -> CFTypeRef {
    if descriptor.is_null() {
        return std::ptr::null();
    }
    make_font(descriptor, size)
}

/// `CTFontCreateCopyWithSymbolicTraits(CTFontRef, CGFloat size, const
/// CGAffineTransform *, CTFontSymbolicTraits value, CTFontSymbolicTraits
/// mask)`: the face of the same family with the masked traits changed, or
/// null when the family has none, as CoreText answers.
pub unsafe extern "C" fn CTFontCreateCopyWithSymbolicTraits(
    font: CFTypeRef,
    size: f64,
    _matrix: *const c_void,
    value: u32,
    mask: u32,
) -> CFTypeRef {
    if font.is_null() {
        return std::ptr::null();
    }
    let traits = get(font, "CTFontTraitsAttribute");
    let old = get_number(traits, "CTFontSymbolicTrait").unwrap_or(0.0) as u32;
    let wanted = (old & !mask) | (value & mask);
    let family = get_string(font, "CTFontFamilyNameAttribute").unwrap_or_default();
    let family = string(&family);
    let symbolic = collections::new_number(Number::Integer(i64::from(wanted)));
    let traits = new_dictionary(&[(key("CTFontSymbolicTrait"), symbolic)]);
    let descriptor = new_dictionary(&[
        (key("CTFontFamilyNameAttribute"), family),
        (key("CTFontTraitsAttribute"), traits),
    ]);
    let size = match size > 0.0 {
        true => size,
        false => font_size(font),
    };
    let found = resolve(descriptor).filter(|face| {
        (wanted & BOLD_TRAIT == 0 || face.weight >= 600)
            && (wanted & ITALIC_TRAIT == 0 || face.italic)
    });
    let made = match found {
        Some(_) => make_font(descriptor, size),
        None => std::ptr::null(),
    };
    for object in [descriptor, traits, symbolic, family] {
        release(object);
    }
    made
}

pub unsafe extern "C" fn CTFontCreateCopyWithAttributes(
    font: CFTypeRef,
    size: f64,
    _matrix: *const c_void,
    attributes: CFTypeRef,
) -> CFTypeRef {
    if font.is_null() {
        return std::ptr::null();
    }
    let merged = merged_attributes(font, attributes);
    let size = match size > 0.0 {
        true => size,
        false => font_size(font),
    };
    let result = make_font(merged, size);
    release(merged);
    result
}

/// A graphics font is the same attributes dictionary as its CTFont.
pub unsafe extern "C" fn CTFontCreateWithGraphicsFont(
    graphics_font: CFTypeRef,
    size: f64,
    _matrix: *const c_void,
    attributes: CFTypeRef,
) -> CFTypeRef {
    unsafe { CTFontCreateCopyWithAttributes(graphics_font, size, std::ptr::null(), attributes) }
}

/// kCTVersionNumber10_15.
pub unsafe extern "C" fn CTGetCoreTextVersion() -> u32 {
    0x000C_0000
}

/// The raw bytes of one of the face's tables, which Qt's HarfBuzz shapes with.
pub unsafe extern "C" fn CTFontCopyTable(font: CFTypeRef, table: u32, _options: u32) -> CFTypeRef {
    let Some(face) = loaded(font) else {
        return std::ptr::null();
    };
    let tag = owned_ttf_parser::Tag::from_bytes(&table.to_be_bytes());
    match face.face().raw_face().table(tag) {
        Some(bytes) => collections::new_data(bytes.to_vec()),
        None => std::ptr::null(),
    }
}

/// One dictionary per axis of the face's `fvar` table, or null for a face that
/// is not a variable font.
pub unsafe extern "C" fn CTFontCopyVariationAxes(font: CFTypeRef) -> CFTypeRef {
    let Some(face) = loaded(font) else {
        return std::ptr::null();
    };
    let face = face.face();
    let axes: Vec<CFTypeRef> = face
        .variation_axes()
        .into_iter()
        .map(|axis| {
            let name = face
                .names()
                .into_iter()
                .filter(|name| name.name_id == axis.name_id && name.is_unicode())
                .find_map(|name| name.to_string())
                .unwrap_or_default();
            let values = [
                (
                    VARIATION_AXIS_IDENTIFIER,
                    collections::new_number(Number::Integer(i64::from(axis.tag.0))),
                ),
                (
                    VARIATION_AXIS_MINIMUM,
                    collections::new_number(Number::Float(f64::from(axis.min_value))),
                ),
                (
                    VARIATION_AXIS_MAXIMUM,
                    collections::new_number(Number::Float(f64::from(axis.max_value))),
                ),
                (
                    VARIATION_AXIS_DEFAULT,
                    collections::new_number(Number::Float(f64::from(axis.def_value))),
                ),
                (VARIATION_AXIS_NAME, string(&name)),
                // Retained so the one release below covers every value.
                (VARIATION_AXIS_HIDDEN, unsafe {
                    corefoundation::api::CFRetain(collections::boolean(axis.hidden))
                }),
            ];
            let pairs: Vec<_> = values
                .iter()
                .map(|&(name, value)| (key(name), value))
                .collect();
            let axis = new_dictionary(&pairs);
            values.into_iter().for_each(|(_, value)| release(value));
            axis
        })
        .collect();
    if axes.is_empty() {
        return std::ptr::null();
    }
    let array = collections::new_array(&axes, type_policy(), false);
    axes.into_iter().for_each(release);
    array
}

/// Fallback families after the default one, for characters it lacks.
pub unsafe extern "C" fn CTFontCopyDefaultCascadeListForLanguages(
    _font: CFTypeRef,
    _languages: CFTypeRef,
) -> CFTypeRef {
    let mut families: Vec<String> = fonts::default_family(false).into_iter().collect();
    for wanted in [
        "Noto Sans CJK SC",
        "Noto Sans",
        "DejaVu Sans",
        "Noto Color Emoji",
    ] {
        if fonts::all_faces().iter().any(|face| face.family == wanted)
            && !families.iter().any(|family| family == wanted)
        {
            families.push(wanted.to_string());
        }
    }
    let descriptors: Vec<CFTypeRef> = families
        .iter()
        .map(|family| {
            let name = string(family);
            let descriptor = new_dictionary(&[(key("CTFontFamilyNameAttribute"), name)]);
            release(name);
            descriptor
        })
        .collect();
    let array = collections::new_array(&descriptors, type_policy(), false);
    descriptors.into_iter().for_each(release);
    array
}

pub unsafe extern "C" fn CTFontManagerCopyAvailableFontFamilyNames() -> CFTypeRef {
    let mut families: Vec<String> = fonts::all_faces()
        .into_iter()
        .map(|face| face.family)
        .collect();
    families.sort();
    families.dedup();
    let names: Vec<CFTypeRef> = families.iter().map(|family| string(family)).collect();
    let array = collections::new_array(&names, type_policy(), false);
    names.into_iter().for_each(release);
    array
}

pub(crate) fn descriptors_for(faces: &[FaceInfo]) -> CFTypeRef {
    if faces.is_empty() {
        return std::ptr::null();
    }
    let descriptors: Vec<CFTypeRef> = faces
        .iter()
        .map(|face| face_attributes(face, 0.0))
        .collect();
    let array = collections::new_array(&descriptors, type_policy(), false);
    descriptors.into_iter().for_each(release);
    array
}

/// Register the faces in a font file and describe them.
pub unsafe extern "C" fn CTFontManagerCreateFontDescriptorsFromURL(url: CFTypeRef) -> CFTypeRef {
    let Some(path) = (unsafe { corefoundation::url::as_url(url) }).and_then(|url| url.file_path())
    else {
        return std::ptr::null();
    };
    // Translated once, here: `register_file` keeps the path in each `FaceInfo`
    // and `fonts::load` reads it again later.
    let path = prefix::ns::host_path(&path);
    descriptors_for(&fonts::register_file(&path.to_string_lossy()))
}

/// `CTFontManagerScope`. Every scope makes the fonts visible to this process,
/// which is all the face database can express.
const SCOPE_NONE: u32 = 0;

/// The faces in the file `url` names, now available by family.
fn register_url(url: CFTypeRef) -> Option<Vec<FaceInfo>> {
    // SAFETY: null or an object this runtime allocated.
    let path = unsafe { corefoundation::url::as_url(url) }?.file_path()?;
    let faces = fonts::register_file(&prefix::ns::host_path(&path).to_string_lossy());
    (!faces.is_empty()).then_some(faces)
}

/// `bool CTFontManagerRegisterFontsForURL(CFURLRef, CTFontManagerScope, CFErrorRef *)`
///
/// FIXME (ACCURACY): a failure leaves `*error` null, as there is no `CFError` to
/// report it with.
pub unsafe extern "C" fn CTFontManagerRegisterFontsForURL(
    url: CFTypeRef,
    scope: u32,
    error: *mut CFTypeRef,
) -> bool {
    if !error.is_null() {
        // SAFETY: the caller's optional out-parameter.
        unsafe { *error = std::ptr::null() };
    }
    scope != SCOPE_NONE && register_url(url).is_some()
}

/// `void CTFontManagerRegisterFontURLs(CFArrayRef, CTFontManagerScope, bool enabled,
/// bool (^)(CFArrayRef errors, bool done))`
///
/// Registration finishes before returning, so the handler runs once, with
/// `done` set.
///
/// FIXME (ACCURACY): fonts are matchable whether or not `enabled` is set, and
/// the handler's error array is always empty, as there is no `CFError`.
pub unsafe extern "C" fn CTFontManagerRegisterFontURLs(
    urls: CFTypeRef,
    scope: u32,
    _enabled: bool,
    handler: objc::object::Id,
) {
    // SAFETY: null or an object this runtime allocated.
    if scope != SCOPE_NONE
        && let Some(urls) = unsafe { collections::array(urls) }
    {
        for &url in &urls.values {
            register_url(url);
        }
    }
    // SAFETY: null or a `bool (^)(CFArrayRef, bool)` block literal.
    let Some(invoke) = (unsafe { objc::block::invoke(handler) }) else {
        return;
    };
    let errors = collections::new_array(&[], type_policy(), false);
    // SAFETY: `invoke` is the handler's, which takes the block first.
    unsafe {
        let f: unsafe extern "C" fn(objc::object::Id, CFTypeRef, bool) -> bool =
            std::mem::transmute(invoke);
        darwin::call_as_darwin!(f(handler, errors, true));
    }
    release(errors);
}

/// Write a font held in memory where the face database can read it, named by
/// its contents so the same font is written once. The path, or `None` when it
/// cannot be written.
pub fn spill_font(bytes: &[u8]) -> Option<String> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    let directory = std::env::temp_dir().join("rosemary-fonts");
    let _ = std::fs::create_dir_all(&directory);
    let path = directory.join(format!("{:016x}.ttf", hasher.finish()));
    if !path.exists() && std::fs::write(&path, bytes).is_err() {
        return None;
    }
    Some(path.to_string_lossy().into_owned())
}

/// The file and face index a font draws with.
pub fn face_location(font: CFTypeRef) -> Option<(String, u32)> {
    let path = get_string(font, PATH_KEY)?;
    let index = get_number(font, INDEX_KEY).unwrap_or(0.0) as u32;
    Some((path, index))
}

/// As [`CTFontManagerCreateFontDescriptorsFromURL`], for font bytes in memory,
/// which are written to a file so that they load like every other face.
pub unsafe extern "C" fn CTFontManagerCreateFontDescriptorFromData(data: CFTypeRef) -> CFTypeRef {
    // SAFETY: null or an object this runtime allocated.
    let Some(bytes) = (unsafe { collections::data(data) }) else {
        return std::ptr::null();
    };
    let Some(path) = spill_font(bytes) else {
        return std::ptr::null();
    };
    let faces = fonts::register_file(&path);
    let Some(first) = faces.first() else {
        return std::ptr::null();
    };
    face_attributes(first, 0.0)
}

exports::exports! {
    functions {
        "CTFontCreateUIFontForLanguage" => CTFontCreateUIFontForLanguage,
        "CTFontCreateWithName" => CTFontCreateWithName,
        "CTFontCopyFontDescriptor" => CTFontCopyFontDescriptor,
        "CTFontCopyGraphicsFont" => CTFontCopyGraphicsFont,
        "CTFontCopyName" => CTFontCopyName,
        "CTFontCopyFamilyName" => CTFontCopyFamilyName,
        "CTFontCopyPostScriptName" => CTFontCopyPostScriptName,
        "CTFontGetSymbolicTraits" => CTFontGetSymbolicTraits,
        "CTFontGetUnitsPerEm" => CTFontGetUnitsPerEm,
        "CTFontGetSize" => CTFontGetSize,
        "CTFontGetAscent" => CTFontGetAscent,
        "CTFontGetDescent" => CTFontGetDescent,
        "CTFontGetLeading" => CTFontGetLeading,
        "CTFontGetCapHeight" => CTFontGetCapHeight,
        "CTFontGetXHeight" => CTFontGetXHeight,
        "CTFontGetSlantAngle" => CTFontGetSlantAngle,
        "CTFontGetUnderlinePosition" => CTFontGetUnderlinePosition,
        "CTFontGetUnderlineThickness" => CTFontGetUnderlineThickness,
        "CTFontGetBoundingBox" => CTFontGetBoundingBox,
        "CTFontGetBoundingRectsForGlyphs" => CTFontGetBoundingRectsForGlyphs,
        "CTFontGetAdvancesForGlyphs" => CTFontGetAdvancesForGlyphs,
        "CTFontGetGlyphsForCharacters" => CTFontGetGlyphsForCharacters,
        "CTFontDescriptorCopyAttribute" => CTFontDescriptorCopyAttribute,
        "CTFontCopyAttribute" => CTFontCopyAttribute,
        "CTFontCopyTraits" => CTFontCopyTraits,
        "CTFontDescriptorCreateWithAttributes" => CTFontDescriptorCreateWithAttributes,
        "CTFontDescriptorCreateMatchingFontDescriptor" => CTFontDescriptorCreateMatchingFontDescriptor,
        "CTFontCreateWithFontDescriptor" => CTFontCreateWithFontDescriptor,
        "CTFontCopyTable" => CTFontCopyTable,
        "CTFontCopyVariationAxes" => CTFontCopyVariationAxes,
        "CTFontCopyDefaultCascadeListForLanguages" => CTFontCopyDefaultCascadeListForLanguages,
        "CTFontManagerCopyAvailableFontFamilyNames" => CTFontManagerCopyAvailableFontFamilyNames,
        "CTFontManagerCreateFontDescriptorsFromURL" => CTFontManagerCreateFontDescriptorsFromURL,
        "CTFontManagerCreateFontDescriptorFromData" => CTFontManagerCreateFontDescriptorFromData,
        "CTFontManagerRegisterFontsForURL" => CTFontManagerRegisterFontsForURL,
        "CTFontManagerRegisterFontURLs" => CTFontManagerRegisterFontURLs,
        "CTFontDescriptorCreateCopyWithAttributes" => CTFontDescriptorCreateCopyWithAttributes,
        "CTFontDescriptorCreateWithNameAndSize" => CTFontDescriptorCreateWithNameAndSize,
        "CTFontDescriptorCreateMatchingFontDescriptors" => CTFontDescriptorCreateMatchingFontDescriptors,
        "CTFontCreateCopyWithAttributes" => CTFontCreateCopyWithAttributes,
        "CTFontCreateCopyWithSymbolicTraits" => CTFontCreateCopyWithSymbolicTraits,
        "CTFontCreateWithGraphicsFont" => CTFontCreateWithGraphicsFont,
        "CTGetCoreTextVersion" => CTGetCoreTextVersion,
        "CTFontCopyFullName" => CTFontCopyFullName,
        "CTFontCopyLocalizedName" => CTFontCopyLocalizedName,
        "CTFontCopyAvailableTables" => CTFontCopyAvailableTables,
        "CTFontCopyCharacterSet" => CTFontCopyCharacterSet,
        "CTFontCopyVariation" => CTFontCopyVariation,
        "CTFontCreateForStringWithLanguage" => CTFontCreateForStringWithLanguage,
        "CTFontCollectionCreateMatchingFontDescriptorsForFamily" => CTFontCollectionCreateMatchingFontDescriptorsForFamily,
        "CTFontDescriptorCopyAttributes" => CTFontDescriptorCopyAttributes,
        "CTFontDescriptorCopyLocalizedAttribute" => CTFontDescriptorCopyLocalizedAttribute,
        "CTFontDescriptorGetTypeID" => CTFontDescriptorGetTypeID,
        "CTFontDescriptorIsSystemUIFont" => CTFontDescriptorIsSystemUIFont,
        // CoreText's own unlocalized form of the public call.
        "CTFontCopyVariationAxesInternal" => CTFontCopyVariationAxes,
        "CTFontCreateForString" => CTFontCreateForString,
        "CTFontCollectionCreateFromAvailableFonts" => CTFontCollectionCreateFromAvailableFonts,
        "CTFontCollectionCreateMatchingFontDescriptors" => CTFontCollectionCreateMatchingFontDescriptors,
    }
}

pub fn data_symbols() -> Vec<(String, u64)> {
    let names: Vec<(&str, &str)> = face::NAME_KEYS
        .iter()
        .map(|(symbol, value, _)| (*symbol, *value))
        .collect();
    let mut symbols = corefoundation::base::string_globals(ATTRIBUTE_GLOBALS);
    symbols.extend(corefoundation::base::string_globals(&names));
    symbols
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host's default sans-serif font, or `None` on a host with no
    /// fontconfig, where these tests have nothing to read.
    fn default_font(size: f64) -> Option<CFTypeRef> {
        foundation::bootstrap();
        fonts::default_family(false)?;
        // SAFETY: a null language is documented.
        let font = unsafe { CTFontCreateUIFontForLanguage(0, size, std::ptr::null()) };
        loaded(font).is_some().then_some(font)
    }

    #[test]
    fn weight_traits_round_trip_through_weight_classes() {
        for class in [100, 300, 400, 500, 600, 700, 900] {
            assert_eq!(weight_class(weight_trait(class)), class);
        }
    }

    #[test]
    fn a_font_reads_its_metrics_from_its_face() {
        let Some(font) = default_font(20.0) else {
            return;
        };
        // SAFETY: a live font.
        unsafe {
            assert_eq!(CTFontGetSize(font), 20.0);
            let ascent = CTFontGetAscent(font);
            let descent = CTFontGetDescent(font);
            assert!(ascent > 10.0 && ascent < 30.0, "ascent {ascent}");
            assert!(descent > 0.0 && descent < 10.0, "descent {descent}");
            let head = CTFontCopyTable(font, u32::from_be_bytes(*b"head"), 0);
            assert!(!head.is_null());
            release(head);
            release(font);
        }
    }

    #[test]
    fn descriptor_copy_overrides_original_attributes() {
        foundation::bootstrap();
        let name = string("Fira Mono");
        // SAFETY: all arguments are live Core Foundation objects.
        unsafe {
            let original = CTFontDescriptorCreateWithNameAndSize(name, 12.0);
            let size = collections::new_number(Number::Float(20.0));
            let overrides = new_dictionary(&[(key("CTFontSizeAttribute"), size)]);
            let copy = CTFontDescriptorCreateCopyWithAttributes(original, overrides);
            assert_eq!(CTFontGetSize(copy), 20.0);
            assert_eq!(CTFontGetSize(original), 12.0);
            for object in [copy, overrides, size, original, name] {
                release(object);
            }
        }
    }

    /// Skia's weight axis widens its glyphs as they get heavier.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_variation_changes_the_glyphs_a_font_measures() {
        const WEIGHT_AXIS: i64 = i32::from_be_bytes(*b"wght") as i64;
        foundation::bootstrap();
        let name = string("Skia");
        let advance = |font| {
            let (mut glyph, mut size) = (0, NSSize::default());
            // SAFETY: one character, glyph and advance each.
            unsafe {
                CTFontGetGlyphsForCharacters(font, &u16::from(b'm'), &mut glyph, 1);
                CTFontGetAdvancesForGlyphs(font, 0, &glyph, &mut size, 1);
            }
            size.width
        };
        // SAFETY: live CoreFoundation objects.
        unsafe {
            let font = CTFontCreateWithName(name, 100.0, std::ptr::null());
            let axis = collections::new_number(Number::Integer(WEIGHT_AXIS));
            let heavy = collections::new_number(Number::Float(3.0));
            let variation = new_dictionary(&[(axis, heavy)]);
            let attributes = new_dictionary(&[(key("NSCTFontVariationAttribute"), variation)]);
            let varied = CTFontCreateCopyWithAttributes(font, 0.0, std::ptr::null(), attributes);
            assert!(advance(varied) > advance(font) + 1.0);
            for object in [varied, attributes, variation, heavy, axis, font, name] {
                release(object);
            }
        }
    }

    #[test]
    fn cached_font_evicts_on_release() {
        // A size no other test uses: tests share the cache, and another may
        // cache a font at this address once it is freed.
        const SIZE: f64 = 13.75;
        let cached_size = |address: usize| {
            FONT_CACHE
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&address)
                .map(|entry| entry.size)
        };
        foundation::bootstrap();
        let name = string("Fira Mono");
        // SAFETY: live CoreFoundation objects.
        unsafe {
            let font = CTFontDescriptorCreateWithNameAndSize(name, SIZE);
            let address = font as usize;
            assert_eq!(CTFontGetSize(font), SIZE);
            assert_eq!(cached_size(address), Some(SIZE));
            release(font);
            assert_ne!(cached_size(address), Some(SIZE));
            release(name);
        }
    }

    #[test]
    fn cached_font_reloads_a_face_that_was_unloaded() {
        let Some(font) = default_font(15.0) else {
            return;
        };
        let address = font as usize;
        let face = loaded(font).expect("a default face");
        // As if the face cache had let the face go.
        FONT_CACHE
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&address)
            .expect("an immutable font is cached")
            .face = Weak::new();
        let reloaded = loaded(font).expect("reloaded");
        assert!(Arc::ptr_eq(&face, &reloaded));
        let entry_face = FONT_CACHE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&address)
            .and_then(|entry| entry.face.upgrade());
        assert!(entry_face.is_some_and(|f| Arc::ptr_eq(&f, &face)));
        release(font);
    }

    #[test]
    fn mutable_font_dictionary_is_not_cached() {
        foundation::bootstrap();
        let size_12 = collections::new_number(Number::Float(12.0));
        let size_24 = collections::new_number(Number::Float(24.0));
        let mutable = collections::new_dictionary(
            &[(key("CTFontSizeAttribute"), size_12)],
            Policy::from_key_callbacks(),
            type_policy(),
            true,
        );
        // SAFETY: live CoreFoundation objects.
        unsafe {
            assert_eq!(CTFontGetSize(mutable), 12.0);
            assert!(
                !FONT_CACHE
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains_key(&(mutable as usize))
            );
            corefoundation::api::CFDictionarySetValue(mutable, key("CTFontSizeAttribute"), size_24);
            assert_eq!(CTFontGetSize(mutable), 24.0);
            for object in [mutable, size_24, size_12] {
                release(object);
            }
        }
    }

    #[test]
    fn advances_for_glyphs_matches_face_metrics() {
        let Some(font) = default_font(16.0) else {
            return;
        };
        let chars: [u16; 3] = [b'A' as u16, b'B' as u16, b'C' as u16];
        let mut glyphs = [0u16; 3];
        let mut advances = [NSSize::default(); 3];
        // SAFETY: `font` is live and buffers match `chars.len()`.
        unsafe {
            assert_eq!(
                CTFontGetGlyphsForCharacters(font, chars.as_ptr(), glyphs.as_mut_ptr(), 3),
                1
            );
            let total =
                CTFontGetAdvancesForGlyphs(font, 0, glyphs.as_ptr(), advances.as_mut_ptr(), 3);
            let sum: f64 = advances.iter().map(|a| a.width).sum();
            assert!((total - sum).abs() < 1e-9, "total {total} vs sum {sum}");
            assert!(total > 0.0);
            release(font);
        }
    }
}
