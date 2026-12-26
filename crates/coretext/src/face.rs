//! What a font's face says about itself: its tables, characters and names.

use corefoundation::base::CFTypeRef;
use corefoundation::callbacks::Policy;
use corefoundation::collections;

use corefoundation::collections::Number;

use crate::{get, key, loaded, string};

/// The name keys, as `kCTFont...NameKey` spell them, and the `name` table
/// record each reads.
pub(crate) const NAME_KEYS: &[(&str, &str, u16)] = &[
    ("_kCTFontCopyrightNameKey", "CTFontCopyrightNameKey", 0),
    ("_kCTFontFamilyNameKey", "CTFontFamilyNameKey", 1),
    ("_kCTFontSubFamilyNameKey", "CTFontSubFamilyNameKey", 2),
    ("_kCTFontStyleNameKey", "CTFontStyleNameKey", 2),
    ("_kCTFontUniqueNameKey", "CTFontUniqueNameKey", 3),
    ("_kCTFontFullNameKey", "CTFontFullNameKey", 4),
    ("_kCTFontVersionNameKey", "CTFontVersionNameKey", 5),
    ("_kCTFontPostScriptNameKey", "CTFontPostScriptNameKey", 6),
    ("_kCTFontTrademarkNameKey", "CTFontTrademarkNameKey", 7),
    (
        "_kCTFontManufacturerNameKey",
        "CTFontManufacturerNameKey",
        8,
    ),
    ("_kCTFontDesignerNameKey", "CTFontDesignerNameKey", 9),
    ("_kCTFontDescriptionNameKey", "CTFontDescriptionNameKey", 10),
    ("_kCTFontVendorURLNameKey", "CTFontVendorURLNameKey", 11),
    ("_kCTFontDesignerURLNameKey", "CTFontDesignerURLNameKey", 12),
    ("_kCTFontLicenseNameKey", "CTFontLicenseNameKey", 13),
    ("_kCTFontLicenseURLNameKey", "CTFontLicenseURLNameKey", 14),
    ("_kCTFontSampleTextNameKey", "CTFontSampleTextNameKey", 19),
    (
        "_kCTFontPostScriptCIDNameKey",
        "CTFontPostScriptCIDNameKey",
        20,
    ),
];

/// The language `CTFontCopyLocalizedName` reports.
///
/// FIXME (ACCURACY): a name read from a record in another language, used when
/// the face has none in English, is still reported as English.
const ENGLISH: &str = "en";

/// The `name` record `key` reads, or `None` for a key that is not a name key.
fn name_id(name_key: CFTypeRef) -> Option<u16> {
    if name_key.is_null() {
        return None;
    }
    NAME_KEYS
        .iter()
        // SAFETY: both are strings.
        .find(|(_, value, _)| unsafe { corefoundation::api::CFEqual(name_key, key(value)) } != 0)
        .map(|(_, _, id)| *id)
}

/// Record `id` of `font`'s `name` table, US English first.
pub(crate) fn name_record(font: CFTypeRef, id: u16) -> Option<String> {
    let face = loaded(font)?;
    let names = face.face().names();
    let readable = || {
        names
            .into_iter()
            .filter(|name| name.name_id == id && name.is_unicode())
    };
    readable()
        .find(|name| name.language() == owned_ttf_parser::Language::English_UnitedStates)
        .or_else(|| readable().next())
        .and_then(|name| name.to_string())
}

/// A name of `font`, from its `name` table where it has the record.
pub(crate) fn copy_name(font: CFTypeRef, name_key: CFTypeRef) -> Option<CFTypeRef> {
    let id = name_id(name_key)?;
    name_record(font, id).map(|name| string(&name))
}

/// `CFStringRef CTFontCopyFullName(CTFontRef)`.
pub unsafe extern "C" fn CTFontCopyFullName(font: CFTypeRef) -> CFTypeRef {
    // SAFETY: the caller's font, and a name key.
    unsafe { crate::CTFontCopyName(font, key("CTFontFullNameKey")) }
}

/// `CFStringRef CTFontCopyLocalizedName(CTFontRef, CFStringRef nameKey,
/// CFStringRef *actualLanguage)`.
pub unsafe extern "C" fn CTFontCopyLocalizedName(
    font: CFTypeRef,
    name_key: CFTypeRef,
    actual_language: *mut CFTypeRef,
) -> CFTypeRef {
    // SAFETY: the caller's arguments, unchanged.
    let name = unsafe { crate::CTFontCopyName(font, name_key) };
    if !actual_language.is_null() {
        let language = match name.is_null() {
            true => std::ptr::null(),
            false => string(ENGLISH),
        };
        // SAFETY: the caller's optional out-parameter.
        unsafe { *actual_language = language };
    }
    name
}

/// `CFArrayRef CTFontCopyAvailableTables(CTFontRef, CTFontTableOptions)`:
/// each table tag as the value itself, which is how CoreText's array holds
/// them.
pub unsafe extern "C" fn CTFontCopyAvailableTables(font: CFTypeRef, _options: u32) -> CFTypeRef {
    let Some(face) = loaded(font) else {
        return std::ptr::null();
    };
    let tags: Vec<CFTypeRef> = face
        .face()
        .raw_face()
        .table_records
        .into_iter()
        .map(|record| record.tag.0 as usize as CFTypeRef)
        .collect();
    collections::new_array(&tags, Policy::NONE, false)
}

/// `CFCharacterSetRef CTFontCopyCharacterSet(CTFontRef)`: every character the
/// face's Unicode character maps give a glyph.
pub unsafe extern "C" fn CTFontCopyCharacterSet(font: CFTypeRef) -> CFTypeRef {
    let Some(face) = loaded(font) else {
        return std::ptr::null();
    };
    let mut characters = Vec::new();
    if let Some(cmap) = face.face().tables().cmap {
        for subtable in cmap.subtables {
            if !subtable.is_unicode() {
                continue;
            }
            subtable.codepoints(|c| {
                if subtable.glyph_index(c).is_some_and(|glyph| glyph.0 != 0) {
                    characters.push(c);
                }
            });
        }
    }
    characters.sort_unstable();
    characters.dedup();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for c in characters {
        match ranges.last_mut() {
            Some((_, last)) if *last + 1 == c => *last = c,
            _ => ranges.push((c, c)),
        }
    }
    foundation::characterset::create_with_ranges(ranges) as CFTypeRef
}

/// `CFDictionaryRef CTFontCopyVariation(CTFontRef)`: the axis values the font
/// was made with, an empty dictionary for a variable font at its defaults,
/// and null for a face with no axes.
pub unsafe extern "C" fn CTFontCopyVariation(font: CFTypeRef) -> CFTypeRef {
    let variation = get(font, "NSCTFontVariationAttribute");
    if !variation.is_null() {
        // SAFETY: a live attribute value.
        return unsafe { corefoundation::api::CFRetain(variation) };
    }
    match loaded(font) {
        Some(face) if face.face().is_variable() => crate::new_dictionary(&[]),
        _ => std::ptr::null(),
    }
}

/// A variation axis of a face's `fvar` table, as CGFont names it.
struct Axis {
    tag: u32,
    name: String,
    minimum: f64,
    maximum: f64,
    default: f64,
}

/// The face's variation axes, or `None` for a font that has none.
fn axes(font: CFTypeRef) -> Option<Vec<Axis>> {
    let face = loaded(font)?;
    let face = face.face();
    let axes: Vec<Axis> = face
        .variation_axes()
        .into_iter()
        .map(|axis| Axis {
            tag: axis.tag.0,
            name: face
                .names()
                .into_iter()
                .filter(|name| name.name_id == axis.name_id && name.is_unicode())
                .find_map(|name| name.to_string())
                .unwrap_or_default(),
            minimum: f64::from(axis.min_value),
            maximum: f64::from(axis.max_value),
            default: f64::from(axis.def_value),
        })
        .collect();
    (!axes.is_empty()).then_some(axes)
}

fn float(value: f64) -> CFTypeRef {
    collections::new_number(Number::Float(value))
}

fn number_of(object: CFTypeRef) -> Option<f64> {
    // SAFETY: null or an object this runtime allocated.
    match unsafe { collections::number(object) }? {
        Number::Integer(value) => Some(value as f64),
        Number::Float(value) => Some(value),
    }
}

/// A dictionary that takes ownership of `pairs`' keys and values.
fn owned_dictionary(pairs: Vec<(CFTypeRef, CFTypeRef)>) -> CFTypeRef {
    let dictionary = crate::new_dictionary(&pairs);
    for (key, value) in pairs {
        crate::release(key);
        crate::release(value);
    }
    dictionary
}

/// The values a font's variation attribute sets, by axis tag.
pub(crate) fn variation_by_tag(font: CFTypeRef) -> Vec<(u32, f64)> {
    // SAFETY: null or an object this runtime allocated.
    let Some(variation) =
        (unsafe { collections::dictionary(get(font, "NSCTFontVariationAttribute")) })
    else {
        return Vec::new();
    };
    variation
        .entries()
        .iter()
        .filter_map(|&(tag, value)| Some((number_of(tag)? as u32, number_of(value)?)))
        .collect()
}

/// `CFArrayRef CGFontCopyVariationAxes(CGFontRef)`: an axis dictionary of name
/// and range for each, or null for a font with none.
pub fn graphics_variation_axes(font: CFTypeRef) -> CFTypeRef {
    let Some(axes) = axes(font) else {
        return std::ptr::null();
    };
    let axes: Vec<CFTypeRef> = axes
        .iter()
        .map(|axis| {
            owned_dictionary(vec![
                (string("kCGFontVariationAxisName"), string(&axis.name)),
                (string("kCGFontVariationAxisMinValue"), float(axis.minimum)),
                (string("kCGFontVariationAxisMaxValue"), float(axis.maximum)),
                (
                    string("kCGFontVariationAxisDefaultValue"),
                    float(axis.default),
                ),
            ])
        })
        .collect();
    let array = collections::new_array(&axes, crate::type_policy(), false);
    axes.into_iter().for_each(crate::release);
    array
}

/// `CFDictionaryRef CGFontCopyVariations(CGFontRef)`: each axis's value by its
/// name, or null for a font with no axes.
pub fn graphics_variations(font: CFTypeRef) -> CFTypeRef {
    let Some(axes) = axes(font) else {
        return std::ptr::null();
    };
    let set = variation_by_tag(font);
    owned_dictionary(
        axes.iter()
            .map(|axis| {
                let value = set
                    .iter()
                    .find(|(tag, _)| *tag == axis.tag)
                    .map_or(axis.default, |(_, value)| *value);
                (string(&axis.name), float(value))
            })
            .collect(),
    )
}

/// `CGFontRef CGFontCreateCopyWithVariations(CGFontRef, CFDictionaryRef)`: the
/// same face with the named axes set, recorded as a CTFont's variation is.
/// Null for a font with no axes; names it lacks are ignored.
pub fn graphics_font_with_variations(font: CFTypeRef, variations: CFTypeRef) -> CFTypeRef {
    let Some(axes) = axes(font) else {
        return std::ptr::null();
    };
    // SAFETY: null or an object this runtime allocated.
    let wanted = unsafe { collections::dictionary(variations) };
    let mut set: Vec<(u32, f64)> = variation_by_tag(font);
    for &(name, value) in wanted.iter().flat_map(|wanted| wanted.entries()) {
        // SAFETY: null or an object this runtime allocated.
        let Some(name) = (unsafe { corefoundation::string::as_string(name) }) else {
            continue;
        };
        let name = String::from_utf8_lossy(&name.utf8()).into_owned();
        let (Some(axis), Some(value)) =
            (axes.iter().find(|axis| axis.name == name), number_of(value))
        else {
            continue;
        };
        let value = value.clamp(axis.minimum, axis.maximum);
        set.retain(|(tag, _)| *tag != axis.tag);
        set.push((axis.tag, value));
    }
    let variation = owned_dictionary(
        set.into_iter()
            .map(|(tag, value)| {
                (
                    collections::new_number(Number::Integer(i64::from(tag))),
                    float(value),
                )
            })
            .collect(),
    );
    let attributes = crate::new_dictionary(&[(key("NSCTFontVariationAttribute"), variation)]);
    crate::release(variation);
    // SAFETY: a font this runtime made and an attributes dictionary.
    let copy =
        unsafe { crate::CTFontCreateCopyWithAttributes(font, 0.0, std::ptr::null(), attributes) };
    crate::release(attributes);
    copy
}
