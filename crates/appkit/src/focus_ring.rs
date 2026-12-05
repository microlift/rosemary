//! The focus ring Quartz draws in place of, or around, what is drawn while
//! `NSSetFocusRingStyle` is in effect: a band around the shape's coverage, in
//! the keyboard focus colour.

use tiny_skia as sk;

/// `NSFocusRingPlacement`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    /// The ring and not the drawing.
    Only,
    Below,
    Above,
}

impl Placement {
    pub(crate) fn from_raw(raw: usize) -> Option<Placement> {
        match raw {
            0 => Some(Placement::Only),
            1 => Some(Placement::Below),
            2 => Some(Placement::Above),
            _ => None,
        }
    }
}

/// How far the band reaches outside the shape and into it, in points, as
/// AppKit draws it.
const OUTSIDE: f64 = 3.0;
const INSIDE: f64 = 1.0;

/// Coverage of the ring around `alpha`, `width` by `height`: the shape grown
/// by `outside` pixels, less the shape shrunk by `inside`. Beyond the edges
/// is outside the shape.
///
/// FIXME (ACCURACY): grown and shrunk through squares, so the ring's outer
/// corners are square where AppKit's are round.
pub(crate) fn coverage(
    alpha: &[u8],
    width: usize,
    height: usize,
    outside: usize,
    inside: usize,
) -> Vec<u8> {
    let grown = extreme(alpha, width, height, outside, u8::max);
    let shrunk = extreme(alpha, width, height, inside, u8::min);
    grown
        .iter()
        .zip(&shrunk)
        .map(|(g, s)| g.saturating_sub(*s))
        .collect()
}

/// `pick` over the square of `radius` around each pixel, beyond the edges
/// counting as zero.
fn extreme(
    values: &[u8],
    width: usize,
    height: usize,
    radius: usize,
    pick: fn(u8, u8) -> u8,
) -> Vec<u8> {
    let pass = |source: &[u8], along: usize, across: usize, at: &dyn Fn(usize, usize) -> usize| {
        let mut out = vec![0u8; source.len()];
        for line in 0..across {
            for i in 0..along {
                let mut value = match i < radius || i + radius >= along {
                    true => pick(0, source[at(line, i)]),
                    false => source[at(line, i)],
                };
                let window = i.saturating_sub(radius)..=(i + radius).min(along - 1);
                for j in window {
                    value = pick(value, source[at(line, j)]);
                }
                out[at(line, i)] = value;
            }
        }
        out
    };
    let rows = pass(values, width, height, &|y, x| y * width + x);
    pass(&rows, height, width, &|x, y| y * width + x)
}

/// `source` drawn over `target`, both premultiplied.
fn over(target: &mut [u8], source: [u8; 4]) {
    let keep = 255 - u16::from(source[3]);
    for (t, s) in target.iter_mut().zip(source) {
        *t = (u16::from(s) + (u16::from(*t) * keep + 127) / 255).min(255) as u8;
    }
}

/// Composite `drawn`, which covers `touched`, onto `target` with a focus ring
/// around it, answering what changed.
///
/// `color` is premultiplied and in the target's channel order; `scale` is
/// device pixels per point; `clip` bounds the ring as it bounded the drawing.
pub(crate) fn composite(
    target: &mut sk::PixmapMut,
    drawn: &sk::Pixmap,
    touched: sk::IntRect,
    placement: Placement,
    color: [u8; 4],
    scale: f64,
    clip: Option<&sk::Mask>,
) -> Option<sk::IntRect> {
    let outside = (OUTSIDE * scale).round().max(1.0) as i32;
    let inside = (INSIDE * scale).round().max(1.0) as usize;
    let (width, height) = (target.width() as i32, target.height() as i32);
    let left = (touched.left() - outside).max(0);
    let top = (touched.top() - outside).max(0);
    let right = (touched.right() + outside).min(width);
    let bottom = (touched.bottom() + outside).min(height);
    let region = sk::IntRect::from_ltrb(left, top, right, bottom)?;
    let (w, h) = (region.width() as usize, region.height() as usize);
    let stride = width as usize;
    let at = |x: usize, y: usize| ((top as usize + y) * stride + left as usize + x) * 4;

    let alpha: Vec<u8> = (0..w * h)
        .map(|i| drawn.data()[at(i % w, i / w) + 3])
        .collect();
    let ring = coverage(&alpha, w, h, outside as usize, inside);
    let target = target.data_mut();
    for (i, cover) in ring.iter().enumerate() {
        let (x, y) = (i % w, i / w);
        let clipped = clip.map_or(255, |mask| {
            u16::from(mask.data()[(top as usize + y) * stride + left as usize + x])
        });
        let cover = u16::from(*cover) * clipped / 255;
        let ring = color.map(|c| ((u16::from(c) * cover + 127) / 255) as u8);
        let pixel = at(x, y);
        let content: [u8; 4] = drawn.data()[pixel..pixel + 4]
            .try_into()
            .expect("four bytes");
        let target = &mut target[pixel..pixel + 4];
        match placement {
            Placement::Only => over(target, ring),
            Placement::Below => {
                over(target, ring);
                over(target, content);
            }
            Placement::Above => {
                over(target, content);
                over(target, ring);
            }
        }
    }
    Some(region)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_reaches_three_pixels_out_and_one_in() {
        // A 4-pixel-wide shape in the middle of a 16-pixel row.
        let (width, height) = (16, 9);
        let mut alpha = vec![0u8; width * height];
        for y in 2..7 {
            for x in 6..10 {
                alpha[y * width + x] = 255;
            }
        }
        let ring = coverage(&alpha, width, height, 3, 1);
        let row: Vec<u8> = ring[4 * width..5 * width].to_vec();
        let mut expected = vec![0u8; width];
        for x in [3, 4, 5, 6, 9, 10, 11, 12] {
            expected[x] = 255;
        }
        assert_eq!(row, expected);
    }

    #[test]
    fn only_draws_the_ring_and_below_draws_the_shape_over_it() {
        // Three rows, so the middle one is inside the shape vertically.
        let mut drawn = sk::Pixmap::new(12, 3).unwrap();
        for y in 0..3 {
            for x in 4..8 {
                let at = (y * 12 + x) * 4;
                drawn.data_mut()[at..at + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        let touched = sk::IntRect::from_xywh(4, 0, 4, 3).unwrap();
        let color = [0, 0, 128, 128];
        let alpha = |placement| {
            let mut target = sk::Pixmap::new(12, 3).unwrap();
            composite(
                &mut target.as_mut(),
                &drawn,
                touched,
                placement,
                color,
                1.0,
                None,
            );
            (0..12)
                .map(|x| target.data()[(12 + x) * 4 + 3])
                .collect::<Vec<_>>()
        };
        assert_eq!(
            alpha(Placement::Only),
            [0, 128, 128, 128, 128, 0, 0, 128, 128, 128, 128, 0]
        );
        assert_eq!(
            alpha(Placement::Below),
            [0, 128, 128, 128, 255, 255, 255, 255, 128, 128, 128, 0]
        );
    }
}
