//! The two Core Text calls that draw or outline glyphs through Core Graphics,
//! which is why they are here rather than in the `coretext` crate.

#![allow(non_snake_case)]

use corefoundation::base::CFTypeRef;
use foundation::geometry::NSPoint;

/// Rasterize glyphs into a bitmap context with its fill color.
///
/// A glyph's outline is scaled to the font's size, placed at its position,
/// and mapped through the context's text matrix and CTM, which is the whole
/// of CoreGraphics' text rendering model for a fill.
pub unsafe extern "C" fn CTFontDrawGlyphs(
    font: CFTypeRef,
    glyphs: *const u16,
    positions: *const NSPoint,
    count: usize,
    context: CFTypeRef,
) {
    let Some(face) = coretext::loaded(font) else {
        return;
    };
    if glyphs.is_null() || positions.is_null() || count == 0 {
        return;
    }
    // SAFETY: the caller supplies `count` glyphs and positions.
    let (glyphs, positions) = unsafe {
        (
            std::slice::from_raw_parts(glyphs, count),
            std::slice::from_raw_parts(positions, count),
        )
    };
    let (size, lowered) = coretext::drawn(coretext::font_size(font), &face);
    let positions: Vec<(f64, f64)> = positions.iter().map(|p| (p.x, p.y + lowered)).collect();
    crate::quartz::draw_glyphs(context, &face, size, glyphs, &positions);
}

pub unsafe extern "C" fn CTFontCreatePathForGlyph(
    font: CFTypeRef,
    glyph: u16,
    transform: *const crate::cgcontext::CGAffineTransform,
) -> CFTypeRef {
    let Some(face) = coretext::loaded(font) else {
        return std::ptr::null();
    };
    let s = coretext::scale(font, &face);
    let to_font = crate::cgcontext::CGAffineTransform {
        a: s,
        d: s,
        ..crate::cgcontext::IDENTITY
    };
    let m = match transform.is_null() {
        true => to_font,
        // SAFETY: the caller's transform.
        false => to_font.then(unsafe { *transform }),
    };
    let mut outline = crate::cgpath::Elements::default();
    // A picture's outline is only a placeholder for its box.
    if !face.has_color_glyphs() || crate::fonts::glyph_image(face.face(), glyph, u16::MAX).is_none()
    {
        crate::cgpath::glyph_outline(face.face(), glyph, m, &mut outline);
    }
    crate::cgpath::path_from(outline)
}

exports::exports! {
    functions {
        "CTFontDrawGlyphs" => CTFontDrawGlyphs,
        "CTFontCreatePathForGlyph" => CTFontCreatePathForGlyph,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundation::geometry::NSSize;

    /// The host's default sans-serif font, or `None` on a host with no
    /// fontconfig, where this test has nothing to read.
    fn default_font(size: f64) -> Option<CFTypeRef> {
        crate::bootstrap();
        chrome::fonts::default_family(false)?;
        // SAFETY: a null language is documented.
        let font = unsafe { coretext::CTFontCreateUIFontForLanguage(0, size, std::ptr::null()) };
        coretext::loaded(font).is_some().then_some(font)
    }

    #[test]
    fn glyphs_for_characters_come_from_the_cmap_and_draw_into_a_context() {
        let Some(font) = default_font(24.0) else {
            return;
        };
        let characters = [b'H' as u16];
        let mut glyph = [0u16];
        let mut pixels = vec![0u8; 32 * 32];
        // SAFETY: the arrays hold the counts passed; the context wraps `pixels`.
        unsafe {
            assert_eq!(
                coretext::CTFontGetGlyphsForCharacters(
                    font,
                    characters.as_ptr(),
                    glyph.as_mut_ptr(),
                    1
                ),
                1
            );
            assert_ne!(glyph[0], u16::from(b'H'));
            let mut advance = NSSize::default();
            coretext::CTFontGetAdvancesForGlyphs(font, 0, glyph.as_ptr(), &mut advance, 1);
            assert!(advance.width > 5.0);
            let context = crate::cgcontext::CGBitmapContextCreate(
                pixels.as_mut_ptr().cast(),
                32,
                32,
                8,
                32,
                std::ptr::null(),
                7,
            );
            crate::cgcontext::CGContextSetGrayFillColor(context, 1.0, 1.0);
            let origin = NSPoint { x: 4.0, y: 6.0 };
            super::CTFontDrawGlyphs(font, glyph.as_ptr(), &origin, 1, context);
            corefoundation::api::CFRelease(context);
            corefoundation::api::CFRelease(font);
        }
        let covered = pixels.iter().filter(|&&value| value > 128).count();
        assert!(covered > 20, "only {covered} pixels covered");
    }

    /// Expected values are real Core Text's for this font.
    #[test]
    #[cfg(target_os = "macos")]
    fn an_emoji_draws_its_picture_enlarged_at_text_sizes() {
        const SIDE: usize = 64;
        const COLOR_GLYPHS: u32 = 1 << 13;
        crate::bootstrap();
        let name = corefoundation::string::from_bytes(b"Apple Color Emoji", false);
        // SAFETY: a null matrix is documented.
        let font = unsafe { coretext::CTFontCreateWithName(name, 16.0, std::ptr::null()) };
        let characters: Vec<u16> = "\u{1f600}".encode_utf16().collect();
        let mut glyphs = [0u16; 2];
        let mut pixels = vec![0u8; SIDE * SIDE * 4];
        // SAFETY: the arrays hold the counts passed; the context wraps `pixels`.
        let bounds = unsafe {
            assert_ne!(coretext::CTFontGetSymbolicTraits(font) & COLOR_GLYPHS, 0);
            coretext::CTFontGetGlyphsForCharacters(
                font,
                characters.as_ptr(),
                glyphs.as_mut_ptr(),
                2,
            );
            let space = crate::graphics::CGColorSpaceCreateDeviceRGB();
            let context = crate::cgcontext::CGBitmapContextCreate(
                pixels.as_mut_ptr().cast(),
                SIDE,
                SIDE,
                8,
                SIDE * 4,
                space,
                1,
            );
            let origin = NSPoint { x: 10.0, y: 20.0 };
            super::CTFontDrawGlyphs(font, glyphs.as_ptr(), &origin, 1, context);
            corefoundation::api::CFRelease(context);
            coretext::CTFontGetBoundingRectsForGlyphs(
                font,
                0,
                glyphs.as_ptr(),
                std::ptr::null_mut(),
                1,
            )
        };
        let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
        assert!(near(bounds.size.width, 20.0) && near(bounds.size.height, 20.0));
        assert!(near(bounds.origin.y, -4.0));
        let inked = |row: usize| pixels[row * SIDE * 4..][..SIDE * 4].iter().any(|&c| c != 0);
        let rows: Vec<usize> = (0..SIDE).filter(|&row| inked(row)).collect();
        // Rows run down: the picture spans y 16 to 36 of a 64 row bitmap.
        assert!(
            rows.first() >= Some(&28) && rows.last() <= Some(&47),
            "{rows:?}"
        );
        let centre = &pixels[(38 * SIDE + 20) * 4..][..4];
        assert!(centre[0] > centre[2] && centre[3] == 255, "{centre:?}");
    }
}
