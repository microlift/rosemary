use objc::object::Id;
use objc::sel::Sel;

use crate::define::{class_methods, methods};
use crate::fonts::NORMAL_WIDTH;

/// `NSFontTraitMask`.
mod mask {
    pub const ITALIC: usize = 1;
    pub const BOLD: usize = 2;
    pub const UNBOLD: usize = 4;
    pub const EXPANDED: usize = 0x20;
    pub const CONDENSED: usize = 0x40;
    pub const FIXED_PITCH: usize = 0x400;
    pub const UNITALIC: usize = 0x0100_0000;
}

/// OpenType weight classes.
const REGULAR: u16 = 400;
const SEMIBOLD: u16 = 600;
const BOLD: u16 = 700;

/// OpenType width classes, either side of [`NORMAL_WIDTH`].
const CONDENSED_WIDTH: u16 = 3;
const EXPANDED_WIDTH: u16 = 7;

static SHARED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// `+[NSFontManager sharedFontManager]`.
unsafe extern "C" fn shared_font_manager(class: Id, _sel: Sel) -> Id {
    *SHARED.get_or_init(|| {
        // SAFETY: the receiver is the NSFontManager class declared by AppKit.
        let manager = unsafe {
            objc::object::create_instance(
                objc::class::from_ptr(class as *const objc::class::Class).expect("a class"),
                0,
            )
        };
        // AppKit owns the process-wide singleton.
        objc::arc::retain(manager);
        manager as usize
    }) as Id
}

/// `-[NSFontManager fontMenu:]`'s menu, retained.
static FONT_MENU: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `-[NSFontManager setFontMenu:]`. Kept for `-fontMenu:`; the items in it
/// are the application's, and send their own actions.
unsafe extern "C" fn set_font_menu(_receiver: Id, _sel: Sel, menu: Id) {
    objc::arc::retain(menu);
    let old = FONT_MENU.swap(menu as usize, std::sync::atomic::Ordering::AcqRel);
    objc::arc::release(old as Id);
}

/// `-[NSFontManager fontMenu:]`. The flag asks for one to be made; none is.
unsafe extern "C" fn font_menu(_receiver: Id, _sel: Sel, _create: u8) -> Id {
    FONT_MENU.load(std::sync::atomic::Ordering::Acquire) as Id
}

/// `-[NSFontManager localizedNameForFamily:face:]`.
///
/// The fallback family exposed by CoreText has no separate localized names.
unsafe extern "C" fn localized_name(_receiver: Id, _sel: Sel, family: Id, face: Id) -> Id {
    if family.is_null() { face } else { family }
}

/// The face of `family` closest to `width` and then `weight` that is italic or
/// not, as asked.
fn face_of(family: &str, italic: bool, width: u16, weight: u16) -> Option<crate::fonts::FaceInfo> {
    crate::fonts::all_faces()
        .into_iter()
        .filter(|face| face.italic == italic && face.family.eq_ignore_ascii_case(family))
        .min_by_key(|face| {
            (
                face.width.abs_diff(width),
                face.weight.abs_diff(weight),
                face.style != "Regular",
            )
        })
}

/// The installed face `font` is drawn with.
fn face_behind(font: Id) -> Option<crate::fonts::FaceInfo> {
    // SAFETY: a font this runtime made.
    let name = unsafe { font_name(font, objc::sel::get("fontName")) };
    if name.is_null() {
        return None;
    }
    // SAFETY: an NSString.
    let name = String::from_utf8_lossy(&unsafe { foundation::string::bytes(name) }).into_owned();
    crate::fonts::all_faces()
        .into_iter()
        .find(|face| face.postscript == name)
}

fn traits_of(face: &crate::fonts::FaceInfo) -> usize {
    let mut traits = 0;
    if face.italic {
        traits |= mask::ITALIC;
    }
    if face.weight >= SEMIBOLD {
        traits |= mask::BOLD;
    }
    if face.monospace {
        traits |= mask::FIXED_PITCH;
    }
    match face.width.cmp(&NORMAL_WIDTH) {
        std::cmp::Ordering::Less => traits |= mask::CONDENSED,
        std::cmp::Ordering::Equal => {}
        std::cmp::Ordering::Greater => traits |= mask::EXPANDED,
    }
    traits
}

fn font_of_face(face: &crate::fonts::FaceInfo, size: f64) -> Id {
    let name = objc::arc::autorelease(foundation::string::from_str(&face.postscript));
    // SAFETY: the constructor ignores its receiver and takes a string.
    unsafe { font_with_name(std::ptr::null_mut(), std::ptr::null_mut(), name, size) }
}

/// `-[NSFontManager traitsOfFont:]`, an `NSFontTraitMask`.
unsafe extern "C" fn traits_of_font(_receiver: Id, _sel: Sel, font: Id) -> usize {
    face_behind(font).map_or(0, |face| traits_of(&face))
}

/// `-[NSFontManager weightOfFont:]`, on AppKit's 0-15 scale.
unsafe extern "C" fn weight_of_font(_receiver: Id, _sel: Sel, font: Id) -> isize {
    appkit_weight(face_behind(font).map_or(REGULAR, |face| face.weight)) as isize
}

/// `-[NSFontManager convertFont:toHaveTrait:]`: the face of the same family
/// that has the traits, or the font as it was when there is none.
unsafe extern "C" fn convert_to_have(_receiver: Id, _sel: Sel, font: Id, traits: usize) -> Id {
    let Some(face) = face_behind(font) else {
        return font;
    };
    let italic = (face.italic || traits & mask::ITALIC != 0) && traits & mask::UNITALIC == 0;
    let weight = match traits {
        t if t & mask::UNBOLD != 0 => REGULAR,
        t if t & mask::BOLD != 0 && face.weight < SEMIBOLD => BOLD,
        _ => face.weight,
    };
    let wants_bold = weight >= SEMIBOLD;
    match face_of(&face.family, italic, face.width, weight) {
        Some(found)
            if (found.weight >= SEMIBOLD) == wants_bold && found.postscript != face.postscript =>
        {
            // SAFETY: a font this runtime made.
            font_of_face(&found, unsafe { font_point_size(font, _sel) })
        }
        _ => font,
    }
}

/// `-[NSFontManager convertFont:toNotHaveTrait:]`.
unsafe extern "C" fn convert_to_lack(receiver: Id, sel: Sel, font: Id, traits: usize) -> Id {
    let mut opposite = 0;
    if traits & mask::BOLD != 0 {
        opposite |= mask::UNBOLD;
    }
    if traits & mask::ITALIC != 0 {
        opposite |= mask::UNITALIC;
    }
    // SAFETY: the same receiver and font.
    unsafe { convert_to_have(receiver, sel, font, opposite) }
}

/// `-[NSFontManager convertFont:toSize:]`.
unsafe extern "C" fn convert_to_size(_receiver: Id, sel: Sel, font: Id, size: f64) -> Id {
    if font.is_null() {
        return font;
    }
    // SAFETY: a font this runtime made.
    unsafe { font_with_size(font, sel, size) }
}

/// `-[NSFont fontWithSize:]`.
unsafe extern "C" fn font_with_size(receiver: Id, sel: Sel, size: f64) -> Id {
    // SAFETY: a font is its own descriptor.
    unsafe { font_with_descriptor(std::ptr::null_mut(), sel, receiver, size) }
}

/// `-[NSFontManager availableFonts]`: every face's PostScript name.
unsafe extern "C" fn available_fonts(_receiver: Id, _sel: Sel) -> Id {
    let mut names: Vec<String> = crate::fonts::all_faces()
        .into_iter()
        .map(|face| face.postscript)
        .collect();
    names.sort_unstable();
    names.dedup();
    let strings: Vec<Id> = names
        .iter()
        .map(|name| foundation::string::from_str(name))
        .collect();
    autoreleased_array(&strings)
}

/// `-[NSFontManager fontWithFamily:traits:weight:size:]`: the family's face
/// nearest the weight, which is on AppKit's 0-15 scale.
unsafe extern "C" fn font_with_family(
    _receiver: Id,
    _sel: Sel,
    family: Id,
    traits: usize,
    weight: isize,
    size: f64,
) -> Id {
    if family.is_null() {
        // SAFETY: the system-font constructor's declared arguments.
        return unsafe { system_font_of_size(std::ptr::null_mut(), _sel, size) };
    }
    // SAFETY: an NSString, as the selector requires.
    let wanted =
        String::from_utf8_lossy(&unsafe { foundation::string::bytes(family) }).into_owned();
    let weight = match traits & mask::BOLD != 0 {
        true => BOLD,
        false => opentype_weight(weight),
    };
    let width = match traits {
        t if t & mask::CONDENSED != 0 => CONDENSED_WIDTH,
        t if t & mask::EXPANDED != 0 => EXPANDED_WIDTH,
        _ => NORMAL_WIDTH,
    };
    if let Some(face) = face_of(&wanted, traits & mask::ITALIC != 0, width, weight) {
        return font_of_face(&face, size);
    }
    // SAFETY: `family` is an NSString as required by the selector.
    let font = unsafe { font_with_name(std::ptr::null_mut(), _sel, family, size) };
    if font.is_null() {
        // A Mac-only family such as Helvetica is routinely requested by old
        // games. Use the platform's system face when fontconfig has no exact
        // family rather than making otherwise renderable UI text disappear.
        unsafe { system_font_of_size(std::ptr::null_mut(), _sel, size) }
    } else {
        font
    }
}

/// `+[NSFont fontWithName:size:]`.
///
/// `NSFont` is toll-free bridged to `CTFont`, so the font is the Core Text one.
unsafe extern "C" fn font_with_name(_class: Id, _sel: Sel, name: Id, size: f64) -> Id {
    // SAFETY: null or a string, as the selector requires.
    let font = unsafe { coretext::CTFontCreateWithName(name as *const _, size, std::ptr::null()) };
    // SAFETY: a fresh object, or null.
    unsafe { autorelease(font) }
}

/// `+[NSFont fontWithName:matrix:]`: the size is the matrix's scale, and no
/// matrix is the identity's 1 point.
///
/// FIXME (ACCURACY): a font here has a size and no matrix, so one that is
/// skewed, flipped or stretched is refused.
unsafe extern "C" fn font_with_name_matrix(
    class: Id,
    sel: Sel,
    name: Id,
    matrix: *const [f64; 6],
) -> Id {
    // SAFETY: null or six numbers, as the selector requires.
    let size = match unsafe { matrix.as_ref() } {
        None => 1.0,
        // The translation is dropped, as AppKit drops it.
        Some(&[a, 0.0, 0.0, d, _, _]) if a == d && a > 0.0 => a,
        Some(matrix) => {
            eprintln!("rosemary: appkit: no font can have the matrix {matrix:?}");
            return std::ptr::null_mut();
        }
    };
    // SAFETY: the caller's name.
    unsafe { font_with_name(class, sel, name, size) }
}

/// `+systemFontOfSize:`.
///
/// FIXME (ACCURACY): Bold and title bar fonts use the regular system face.
unsafe extern "C" fn system_font_of_size(_class: Id, _sel: Sel, size: f64) -> Id {
    // SAFETY: `kCTFontUIFontSystem` with no language.
    let font = unsafe { coretext::CTFontCreateUIFontForLanguage(2, size, std::ptr::null()) };
    // SAFETY: a fresh object, or null.
    unsafe { autorelease(font) }
}

/// `+systemFontOfSize:weight:`.
///
/// FIXME (ACCURACY): the weight picks nothing here, as there is one system
/// face; a semibold or bold weight draws regular.
unsafe extern "C" fn system_font_of_size_weight(
    class: Id,
    sel: Sel,
    size: f64,
    _weight: f64,
) -> Id {
    // SAFETY: the same arguments the one-size form takes.
    unsafe { system_font_of_size(class, sel, size) }
}

/// `+userFixedPitchFontOfSize:`, the monospaced `kCTFontUIFontUserFixedPitch`.
unsafe extern "C" fn user_fixed_pitch_font_of_size(_class: Id, _sel: Sel, size: f64) -> Id {
    // SAFETY: `kCTFontUIFontUserFixedPitch` with no language.
    let font = unsafe { coretext::CTFontCreateUIFontForLanguage(1, size, std::ptr::null()) };
    // SAFETY: a fresh object, or null.
    unsafe { autorelease(font) }
}

/// `+monospacedSystemFontOfSize:weight:`; the weight picks nothing here, as
/// there is one face per family.
unsafe extern "C" fn monospaced_system_font_of_size(
    class: Id,
    sel: Sel,
    size: f64,
    _weight: f64,
) -> Id {
    // SAFETY: the same arguments the one-size form takes.
    unsafe { user_fixed_pitch_font_of_size(class, sel, size) }
}

unsafe extern "C" fn system_font_size(_class: Id, _sel: Sel) -> f64 {
    13.0
}

/// `+[NSFont systemFontSizeForControlSize:]`, in points.
///
/// The legacy small and mini controls have their own metrics; regular and
/// unhandled sizes use the standard system font size.
unsafe extern "C" fn system_font_size_for_control_size(
    class: Id,
    sel: Sel,
    control_size: usize,
) -> f64 {
    match control_size {
        1 => 11.0,
        2 => 9.0,
        // SAFETY: the class-method receiver and selector have the same types.
        _ => unsafe { system_font_size(class, sel) },
    }
}

/// `+smallSystemFontSize`, the small control size's.
unsafe extern "C" fn small_system_font_size(_class: Id, _sel: Sel) -> f64 {
    11.0
}

/// `+labelFontSize`.
unsafe extern "C" fn label_font_size(_class: Id, _sel: Sel) -> f64 {
    10.0
}

/// The UI font at `size`, or at `default` when the caller passes zero or less -
/// which is how every `...FontOfSize:` asks for its role's standard size.
fn ui_font(size: f64, default: f64) -> Id {
    let size = if size > 0.0 { size } else { default };
    // SAFETY: `kCTFontUIFontSystem` with no language.
    let font = unsafe { coretext::CTFontCreateUIFontForLanguage(2, size, std::ptr::null()) };
    // SAFETY: a fresh object, or null.
    unsafe { autorelease(font) }
}

unsafe extern "C" fn control_content_font_of_size(_class: Id, _sel: Sel, size: f64) -> Id {
    ui_font(size, 13.0)
}

unsafe extern "C" fn menu_bar_font_of_size(_class: Id, _sel: Sel, size: f64) -> Id {
    ui_font(size, 14.0)
}

unsafe extern "C" fn tool_tips_font_of_size(_class: Id, _sel: Sel, size: f64) -> Id {
    ui_font(size, 11.0)
}

/// `-[NSFont fontDescriptor]`. A font here is its own attribute dictionary,
/// which is what a `CTFontDescriptor` is too.
unsafe extern "C" fn font_descriptor(receiver: Id, _sel: Sel) -> Id {
    receiver
}

/// `-[NSFontDescriptor symbolicTraits]`, `CTFontSymbolicTraits` bits.
unsafe extern "C" fn symbolic_traits(receiver: Id, _sel: Sel) -> u32 {
    // SAFETY: a font or descriptor dictionary this runtime made.
    unsafe { coretext::CTFontGetSymbolicTraits(receiver as *const _) }
}

/// `-[NSFontManager availableFontFamilies]`: every family the face database
/// holds, each once, sorted as AppKit's is.
unsafe extern "C" fn available_font_families(_receiver: Id, _sel: Sel) -> Id {
    let mut families: Vec<String> = crate::fonts::all_faces()
        .into_iter()
        .map(|face| face.family)
        .collect();
    families.sort_unstable_by_key(|f| f.to_lowercase());
    families.dedup();
    let strings: Vec<Id> = families
        .iter()
        .map(|f| foundation::string::from_str(f))
        .collect();
    autoreleased_array(&strings)
}

/// `-[NSFontManager availableMembersOfFontFamily:]`: one
/// `@[postScriptName, faceName, weight, traits]` per face, regular first.
///
/// The weight is AppKit's 0-15 scale (5 regular, 9 bold) and the traits are
/// `NSFontTraitMask` bits.
unsafe extern "C" fn available_members_of_font_family(_receiver: Id, _sel: Sel, family: Id) -> Id {
    if family.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: an NSString, as the selector requires.
    let wanted =
        String::from_utf8_lossy(&unsafe { foundation::string::bytes(family) }).into_owned();
    let mut faces: Vec<_> = crate::fonts::all_faces()
        .into_iter()
        .filter(|face| face.family.eq_ignore_ascii_case(&wanted))
        .collect();
    if faces.is_empty() {
        return std::ptr::null_mut();
    }
    // Clients take the first of equally good members, so AppKit's order counts.
    faces.sort_by_key(|face| {
        (
            face.width.abs_diff(NORMAL_WIDTH),
            face.style != "Regular",
            face.weight,
            face.italic,
        )
    });
    faces.dedup_by(|a, b| a.postscript == b.postscript);
    let members: Vec<Id> = faces
        .iter()
        .map(|face| {
            let row = [
                foundation::string::from_str(&face.postscript),
                foundation::string::from_str(&face.style),
                number(appkit_weight(face.weight)),
                number(traits_of(face) as i64),
            ];
            let array = autoreleased_array(&row);
            objc::arc::retain(array)
        })
        .collect();
    // Each member's retain above is the reference this hands over.
    autoreleased_array(&members)
}

/// An OpenType weight class on AppKit's 0-15 scale, by the table AppKit itself
/// uses to go the other way: 100 is 2, 300 is 3, 400 is 5, 700 is 9, 900 is 11.
fn appkit_weight(weight: u16) -> i64 {
    match weight {
        0..=149 => 2,
        150..=349 => 3,
        350..=449 => 5,
        450..=549 => 6,
        550..=649 => 8,
        650..=749 => 9,
        750..=849 => 10,
        _ => 11,
    }
}

/// The other way: an OpenType weight class for one on AppKit's scale.
fn opentype_weight(weight: isize) -> u16 {
    match weight {
        ..=2 => 100,
        3 => 200,
        4 => 300,
        5 => REGULAR,
        6 | 7 => 500,
        8 => SEMIBOLD,
        9 => BOLD,
        10 => 800,
        _ => 900,
    }
}

fn number(value: i64) -> Id {
    corefoundation::collections::new_number(corefoundation::collections::Number::Integer(value))
        as Id
}

/// An autoreleased `NSArray` of `objects`, taking over the reference each holds.
fn autoreleased_array(objects: &[Id]) -> Id {
    let values: Vec<corefoundation::base::CFTypeRef> = objects.iter().map(|o| *o as _).collect();
    let array = corefoundation::collections::new_array(
        &values,
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    for object in objects {
        objc::arc::release(*object);
    }
    // SAFETY: a fresh array this call owns.
    unsafe { corefoundation::api::CFAutorelease(array) as Id }
}

unsafe fn autorelease(font: *const std::ffi::c_void) -> Id {
    if font.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { corefoundation::api::CFAutorelease(font) as Id }
}

/// The `NSFont` instance accessors.
///
/// A font here is the Core Text one - a `CFDictionary` of attributes, see
/// `coretext` - so the receiver is an `NSDictionary` and these are installed
/// there. There is no `NSFont` class of its own to put them on until fonts stop
/// being dictionaries.
unsafe fn autoreleased(string: *const std::ffi::c_void) -> Id {
    unsafe { autorelease(string) }
}

unsafe extern "C" fn font_family_name(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: a font this runtime made; the copy is +1.
    unsafe { autoreleased(coretext::CTFontCopyFamilyName(receiver as *const _)) }
}

unsafe extern "C" fn font_name(receiver: Id, _sel: Sel) -> Id {
    // SAFETY: as above.
    unsafe { autoreleased(coretext::CTFontCopyPostScriptName(receiver as *const _)) }
}

unsafe extern "C" fn font_point_size(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: as above.
    unsafe { coretext::CTFontGetSize(receiver as *const _) }
}

/// `NSFont`'s metrics, which are CoreText's with AppKit's sign for the
/// descender: below the baseline is negative.
unsafe extern "C" fn ascender(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: a font dictionary this runtime made.
    unsafe { coretext::CTFontGetAscent(receiver as *const _) }
}

unsafe extern "C" fn descender(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: as above.
    -unsafe { coretext::CTFontGetDescent(receiver as *const _) }
}

/// `-maximumAdvancement`: the widest advance the font's `hhea` table names.
unsafe extern "C" fn maximum_advancement(receiver: Id, _sel: Sel) -> foundation::geometry::NSSize {
    const HHEA: u32 = u32::from_be_bytes(*b"hhea");
    const ADVANCE_WIDTH_MAX: usize = 10;
    let font = receiver as *const _;
    // SAFETY: a font this runtime made, and the table it copies out.
    let (units, size, em) = unsafe {
        let table = coretext::CTFontCopyTable(font, HHEA, 0);
        let units = corefoundation::collections::data(table.cast())
            .and_then(|bytes| bytes.get(ADVANCE_WIDTH_MAX..ADVANCE_WIDTH_MAX + 2))
            .map_or(0, |at| u16::from_be_bytes([at[0], at[1]]));
        objc::arc::release(table as Id);
        (
            units,
            coretext::CTFontGetSize(font),
            coretext::CTFontGetUnitsPerEm(font),
        )
    };
    foundation::geometry::NSSize {
        width: f64::from(units) * size / f64::from(em.max(1)),
        height: 0.0,
    }
}

unsafe extern "C" fn leading(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: as above.
    unsafe { coretext::CTFontGetLeading(receiver as *const _) }
}

unsafe extern "C" fn cap_height(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: as above.
    unsafe { coretext::CTFontGetCapHeight(receiver as *const _) }
}

unsafe extern "C" fn x_height(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: as above.
    unsafe { coretext::CTFontGetXHeight(receiver as *const _) }
}

unsafe extern "C" fn underline_position(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: as above.
    unsafe { coretext::CTFontGetUnderlinePosition(receiver as *const _) }
}

unsafe extern "C" fn underline_thickness(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: as above.
    unsafe { coretext::CTFontGetUnderlineThickness(receiver as *const _) }
}

unsafe extern "C" fn italic_angle(receiver: Id, _sel: Sel) -> f64 {
    // SAFETY: as above.
    unsafe { coretext::CTFontGetSlantAngle(receiver as *const _) }
}

/// `-[NSFontDescriptor fontDescriptorByAddingAttributes:]`.
unsafe extern "C" fn descriptor_adding(receiver: Id, _sel: Sel, attributes: Id) -> Id {
    // SAFETY: a descriptor and an attribute dictionary.
    let made = unsafe {
        coretext::CTFontDescriptorCreateCopyWithAttributes(
            receiver as *const _,
            attributes as *const _,
        )
    };
    objc::arc::autorelease(made as Id)
}

/// `+[NSFont fontWithDescriptor:size:]`.
unsafe extern "C" fn font_with_descriptor(_class: Id, _sel: Sel, descriptor: Id, size: f64) -> Id {
    // SAFETY: a descriptor dictionary; no matrix.
    let made = unsafe {
        coretext::CTFontCreateWithFontDescriptor(descriptor as *const _, size, std::ptr::null())
    };
    objc::arc::autorelease(made as Id)
}

/// `+[NSFontDescriptor fontDescriptorWithName:size:]`.
unsafe extern "C" fn descriptor_with_name(_class: Id, _sel: Sel, name: Id, size: f64) -> Id {
    // SAFETY: a string, or nil.
    let made = unsafe { coretext::CTFontDescriptorCreateWithNameAndSize(name as *const _, size) };
    objc::arc::autorelease(made as Id)
}

/// `-[NSFontDescriptor fontDescriptorWithSymbolicTraits:]`: the member of the
/// family with those traits, or nil when it has none.
unsafe extern "C" fn descriptor_with_traits(receiver: Id, _sel: Sel, traits: u32) -> Id {
    const ITALIC: u32 = 1;
    const BOLD: u32 = 2;
    let none = std::ptr::null();
    // SAFETY: a descriptor, and the font made of it; no matrices.
    let made = unsafe {
        let font = coretext::CTFontCreateWithFontDescriptor(receiver as *const _, 0.0, none);
        let made =
            coretext::CTFontCreateCopyWithSymbolicTraits(font, 0.0, none, traits, ITALIC | BOLD);
        objc::arc::release(font as Id);
        made
    };
    objc::arc::autorelease(made as Id)
}

/// `+[NSFontDescriptor fontDescriptorWithFontAttributes:]`.
unsafe extern "C" fn descriptor_with_attributes(_class: Id, _sel: Sel, attributes: Id) -> Id {
    // SAFETY: an attribute dictionary.
    let made = unsafe { coretext::CTFontDescriptorCreateWithAttributes(attributes as *const _) };
    objc::arc::autorelease(made as Id)
}

pub(crate) fn install() {
    let dictionary = objc::class::lookup(c"NSDictionary").expect("declared before its methods");
    methods!(dictionary, {
        "fontWithSize:" => font_with_size, c"@24@0:8d16";
        "familyName" => font_family_name, c"@16@0:8";
        "fontName" => font_name, c"@16@0:8";
        "displayName" => font_family_name, c"@16@0:8";
        "pointSize" => font_point_size, c"d16@0:8";
        "ascender" => ascender, c"d16@0:8";
        "maximumAdvancement" => maximum_advancement, c"{CGSize=dd}16@0:8";
        "descender" => descender, c"d16@0:8";
        "leading" => leading, c"d16@0:8";
        "capHeight" => cap_height, c"d16@0:8";
        "xHeight" => x_height, c"d16@0:8";
        "underlinePosition" => underline_position, c"d16@0:8";
        "underlineThickness" => underline_thickness, c"d16@0:8";
        "italicAngle" => italic_angle, c"d16@0:8";
        "fontDescriptorByAddingAttributes:" => descriptor_adding, c"@24@0:8@16";
        "fontDescriptorWithSymbolicTraits:" => descriptor_with_traits, c"@20@0:8I16";
        "fontDescriptor" => font_descriptor, c"@16@0:8";
        "symbolicTraits" => symbolic_traits, c"I16@0:8";
    });

    let class = objc::class::lookup(c"NSFont").expect("declared before its methods");
    class_methods!(class, {
        "fontWithName:size:" => font_with_name, c"@32@0:8@16d24";
        "fontWithName:matrix:" => font_with_name_matrix, c"@32@0:8@16r^d24";
        "fontWithDescriptor:size:" => font_with_descriptor, c"@32@0:8@16d24";
        "systemFontOfSize:" => system_font_of_size, c"@24@0:8d16";
        "systemFontOfSize:weight:" => system_font_of_size_weight, c"@32@0:8d16d24";
        "boldSystemFontOfSize:" => system_font_of_size, c"@24@0:8d16";
        "titleBarFontOfSize:" => system_font_of_size, c"@24@0:8d16";
        "userFontOfSize:" => system_font_of_size, c"@24@0:8d16";
        "messageFontOfSize:" => system_font_of_size, c"@24@0:8d16";
        "menuFontOfSize:" => system_font_of_size, c"@24@0:8d16";
        "labelFontOfSize:" => system_font_of_size, c"@24@0:8d16";
        "monospacedSystemFontOfSize:weight:" => monospaced_system_font_of_size, c"@32@0:8d16d24";
        "userFixedPitchFontOfSize:" => user_fixed_pitch_font_of_size, c"@24@0:8d16";
        "systemFontSize" => system_font_size, c"d16@0:8";
        "systemFontSizeForControlSize:" => system_font_size_for_control_size, c"d24@0:8Q16";
        "smallSystemFontSize" => small_system_font_size, c"d16@0:8";
        "labelFontSize" => label_font_size, c"d16@0:8";
        "controlContentFontOfSize:" => control_content_font_of_size, c"@24@0:8d16";
        "menuBarFontOfSize:" => menu_bar_font_of_size, c"@24@0:8d16";
        "toolTipsFontOfSize:" => tool_tips_font_of_size, c"@24@0:8d16";
    });

    let descriptor = objc::class::lookup(c"NSFontDescriptor").expect("declared before its methods");
    class_methods!(descriptor, {
        "fontDescriptorWithFontAttributes:" => descriptor_with_attributes, c"@24@0:8@16";
        "fontDescriptorWithName:size:" => descriptor_with_name, c"@32@0:8@16d24";
    });

    let class = objc::class::lookup(c"NSFontManager").expect("declared before its methods");
    class_methods!(class, {
        "sharedFontManager" => shared_font_manager, c"@16@0:8";
    });
    methods!(class, {
        "localizedNameForFamily:face:" => localized_name, c"@32@0:8@16@24";
        "setFontMenu:" => set_font_menu, c"v24@0:8@16";
        "fontMenu:" => font_menu, c"@20@0:8c16";
        "fontWithFamily:traits:weight:size:" => font_with_family, c"@48@0:8@16Q24q32d40";
        "availableFonts" => available_fonts, c"@16@0:8";
        "traitsOfFont:" => traits_of_font, c"Q24@0:8@16";
        "weightOfFont:" => weight_of_font, c"q24@0:8@16";
        "convertFont:toHaveTrait:" => convert_to_have, c"@32@0:8@16Q24";
        "convertFont:toNotHaveTrait:" => convert_to_lack, c"@32@0:8@16Q24";
        "convertFont:toSize:" => convert_to_size, c"@32@0:8@16d24";
        "availableFontFamilies" => available_font_families, c"@16@0:8";
        "availableMembersOfFontFamily:" => available_members_of_font_family, c"@24@0:8@16";
        "setSelectedFont:isMultiple:" => set_selected_font, c"v28@0:8@16c24";
        "selectedFont" => crate::props::get_object, c"@16@0:8";
        "isMultiple" => crate::props::get_bool, c"c16@0:8";
    });
}

/// `-setSelectedFont:isMultiple:`, kept for `-selectedFont` and `-isMultiple`.
/// There is no font panel to show it in.
unsafe extern "C" fn set_selected_font(receiver: Id, _sel: Sel, font: Id, multiple: u8) {
    // SAFETY: the property setters, under the getters' keys.
    unsafe {
        crate::props::set_retained(receiver, objc::sel::get("setSelectedFont:"), font);
        crate::props::set_bool(receiver, objc::sel::get("setMultiple:"), multiple);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected rows are AppKit's own for this family.
    #[test]
    #[cfg(target_os = "macos")]
    fn condensed_members_are_marked_and_follow_the_regular_ones() {
        crate::bootstrap();
        let family = foundation::string::from_str("Papyrus");
        // SAFETY: a string, and an array of the rows the selector documents.
        let rows: Vec<(String, i64)> = unsafe {
            let members = available_members_of_font_family(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                family,
            );
            let at = |array: Id, index| {
                corefoundation::api::CFArrayGetValueAtIndex(array.cast(), index) as Id
            };
            (0..corefoundation::api::CFArrayGetCount(members.cast()))
                .map(|index| {
                    let row = at(members, index);
                    let name = foundation::string::bytes(at(row, 0));
                    let mut traits = 0i64;
                    corefoundation::api::CFNumberGetValue(
                        at(row, 3).cast(),
                        corefoundation::collections::number_type::SINT64,
                        (&raw mut traits).cast(),
                    );
                    (String::from_utf8_lossy(&name).into_owned(), traits)
                })
                .collect()
        };
        assert_eq!(
            rows,
            [
                ("Papyrus".to_string(), 0),
                ("Papyrus-Condensed".to_string(), mask::CONDENSED as i64),
            ]
        );
    }

    #[test]
    fn shared_font_manager_is_stable() {
        crate::bootstrap();
        let class = objc::class::lookup(c"NSFontManager").unwrap();
        let class = objc::class::ptr(class).cast();
        // SAFETY: direct calls with the Objective-C signature installed above.
        let first = unsafe { shared_font_manager(class, objc::sel::get("sharedFontManager")) };
        let second = unsafe { shared_font_manager(class, objc::sel::get("sharedFontManager")) };
        assert!(!first.is_null());
        assert_eq!(first, second);
    }

    #[test]
    fn localized_font_name_uses_the_family() {
        crate::bootstrap();
        let family = foundation::string::from_str("Sans") as Id;
        let face = foundation::string::from_str("Regular") as Id;
        // SAFETY: direct call with the Objective-C signature installed above.
        let result = unsafe {
            localized_name(
                std::ptr::null_mut(),
                objc::sel::get("localizedNameForFamily:face:"),
                family,
                face,
            )
        };
        assert_eq!(result, family);
        unsafe {
            corefoundation::api::CFRelease(family.cast());
            corefoundation::api::CFRelease(face.cast());
        }
    }

    #[test]
    fn title_bar_font_uses_requested_or_default_size() {
        crate::bootstrap();
        let class = objc::class::ptr(objc::class::lookup(c"NSFont").unwrap()).cast();
        let selector = objc::sel::get("titleBarFontOfSize:");
        let pool = objc::arc::pool_push();
        // SAFETY: the registered selector takes a CGFloat and returns an NSFont.
        unsafe {
            let send: unsafe extern "C" fn(Id, Sel, f64) -> Id =
                std::mem::transmute(objc::msg::entry());
            for (requested, expected) in [(17.5, 17.5), (0.0, 13.0), (-1.0, 13.0)] {
                let font = send(class, selector, requested);
                assert_eq!(coretext::font_size(font.cast()), expected);
            }
        }
        objc::arc::pool_pop(pool);
    }

    #[test]
    fn system_font_size_for_control_size_uses_the_class_message_abi() {
        crate::bootstrap();
        let class = objc::class::lookup(c"NSFont").unwrap();
        let selector = objc::sel::get("systemFontSizeForControlSize:");
        let method = class
            .metaclass()
            .method(selector)
            .expect("NSFont must implement +systemFontSizeForControlSize:");
        // SAFETY: the registered method owns its NUL-terminated type encoding.
        assert_eq!(
            unsafe { std::ffi::CStr::from_ptr(method.types()) },
            c"d24@0:8Q16"
        );
        let receiver = objc::class::ptr(class).cast();
        // SAFETY: these are the installed class-method signatures. Dispatching
        // through objc_msgSend also checks the unsigned NSControlSize argument
        // and floating-point return ABI used by a guest application.
        unsafe {
            let size: unsafe extern "C" fn(Id, Sel, usize) -> f64 =
                std::mem::transmute(objc::msg::entry());
            let standard: unsafe extern "C" fn(Id, Sel) -> f64 =
                std::mem::transmute(objc::msg::entry());
            assert_eq!(size(receiver, selector, 0), 13.0);
            assert_eq!(size(receiver, selector, 1), 11.0);
            assert_eq!(size(receiver, selector, 2), 9.0);
            let fallback = standard(receiver, objc::sel::get("systemFontSize"));
            assert_eq!(size(receiver, selector, 99), fallback);
            assert_eq!(size(receiver, selector, usize::MAX), fallback);
        }
    }
}
