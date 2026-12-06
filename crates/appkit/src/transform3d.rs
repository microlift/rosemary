//! `CATransform3D` and the Core Animation functions that build it.
//!
//! Core Animation multiplies row vectors: a point `p` lands at `p * M`, so
//! `CATransform3DConcat(a, b)` applies `a` first and the translation sits in
//! the fourth row.

#![expect(non_snake_case, reason = "the C spelling is the interface")]

use foundation::geometry::NSPoint;

use crate::cgcontext::CGAffineTransform;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CATransform3D {
    /// Rows `m11..m14` to `m41..m44`.
    pub m: [[f64; 4]; 4],
}

pub const IDENTITY: CATransform3D = CATransform3D {
    m: [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ],
};

/// The exported `CATransform3DIdentity` structure, which a guest copies.
pub static IDENTITY_DATA: CATransform3D = IDENTITY;

impl CATransform3D {
    /// `self` then `then`.
    pub fn then(self, then: CATransform3D) -> CATransform3D {
        let mut m = [[0.0; 4]; 4];
        for (row, out) in m.iter_mut().enumerate() {
            for (column, value) in out.iter_mut().enumerate() {
                *value = (0..4).map(|k| self.m[row][k] * then.m[k][column]).sum();
            }
        }
        CATransform3D { m }
    }

    fn is_affine(&self) -> bool {
        let m = &self.m;
        m[0][2] == 0.0
            && m[0][3] == 0.0
            && m[1][2] == 0.0
            && m[1][3] == 0.0
            && m[2][0] == 0.0
            && m[2][1] == 0.0
            && m[2][2] == 1.0
            && m[2][3] == 0.0
            && m[3][2] == 0.0
            && m[3][3] == 1.0
    }

    /// The transform as a scale and offset per axis, as it applies to a
    /// layer's plane (z = 0) after Core Animation flattens the result, or
    /// `None` if it rotates, shears or projects.
    pub fn axis_aligned(&self) -> Option<Axis> {
        let m = &self.m;
        let w = m[3][3];
        let flat = m[0][1] == 0.0 && m[1][0] == 0.0 && m[0][3] == 0.0 && m[1][3] == 0.0 && w != 0.0;
        flat.then(|| Axis {
            scale: (m[0][0] / w, m[1][1] / w),
            offset: (m[3][0] / w, m[3][1] / w),
        })
    }
}

/// `p -> scale * p + offset`, each axis on its own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Axis {
    pub scale: (f64, f64),
    pub offset: (f64, f64),
}

impl Axis {
    pub const IDENTITY: Axis = Axis {
        scale: (1.0, 1.0),
        offset: (0.0, 0.0),
    };

    pub fn translation(x: f64, y: f64) -> Axis {
        Axis {
            offset: (x, y),
            ..Axis::IDENTITY
        }
    }

    pub fn apply(&self, p: NSPoint) -> NSPoint {
        NSPoint {
            x: self.scale.0 * p.x + self.offset.0,
            y: self.scale.1 * p.y + self.offset.1,
        }
    }

    /// `self` then `then`.
    pub fn then(self, then: Axis) -> Axis {
        Axis {
            scale: (self.scale.0 * then.scale.0, self.scale.1 * then.scale.1),
            offset: (
                then.scale.0 * self.offset.0 + then.offset.0,
                then.scale.1 * self.offset.1 + then.offset.1,
            ),
        }
    }

    /// Whether the map mirrors the x and the y axis.
    pub fn mirrors(&self) -> (bool, bool) {
        (self.scale.0 < 0.0, self.scale.1 < 0.0)
    }
}

pub unsafe extern "C" fn CATransform3DIsIdentity(t: CATransform3D) -> u8 {
    u8::from(t == IDENTITY)
}

pub unsafe extern "C" fn CATransform3DEqualToTransform(a: CATransform3D, b: CATransform3D) -> u8 {
    u8::from(a == b)
}

pub unsafe extern "C" fn CATransform3DMakeTranslation(x: f64, y: f64, z: f64) -> CATransform3D {
    let mut t = IDENTITY;
    t.m[3] = [x, y, z, 1.0];
    t
}

pub unsafe extern "C" fn CATransform3DMakeScale(x: f64, y: f64, z: f64) -> CATransform3D {
    let mut t = IDENTITY;
    t.m[0][0] = x;
    t.m[1][1] = y;
    t.m[2][2] = z;
    t
}

pub unsafe extern "C" fn CATransform3DTranslate(
    t: CATransform3D,
    x: f64,
    y: f64,
    z: f64,
) -> CATransform3D {
    unsafe { CATransform3DMakeTranslation(x, y, z) }.then(t)
}

pub unsafe extern "C" fn CATransform3DScale(
    t: CATransform3D,
    x: f64,
    y: f64,
    z: f64,
) -> CATransform3D {
    unsafe { CATransform3DMakeScale(x, y, z) }.then(t)
}

pub unsafe extern "C" fn CATransform3DConcat(a: CATransform3D, b: CATransform3D) -> CATransform3D {
    a.then(b)
}

pub unsafe extern "C" fn CATransform3DMakeAffineTransform(t: CGAffineTransform) -> CATransform3D {
    let mut out = IDENTITY;
    out.m[0][0] = t.a;
    out.m[0][1] = t.b;
    out.m[1][0] = t.c;
    out.m[1][1] = t.d;
    out.m[3][0] = t.tx;
    out.m[3][1] = t.ty;
    out
}

pub unsafe extern "C" fn CATransform3DIsAffine(t: CATransform3D) -> u8 {
    u8::from(t.is_affine())
}

/// The affine part of `t`; Core Animation answers it whether or not `t` is
/// affine, dropping the rest.
pub unsafe extern "C" fn CATransform3DGetAffineTransform(t: CATransform3D) -> CGAffineTransform {
    CGAffineTransform {
        a: t.m[0][0],
        b: t.m[0][1],
        c: t.m[1][0],
        d: t.m[1][1],
        tx: t.m[3][0],
        ty: t.m[3][1],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_applies_the_first_transform_first() {
        let scale = unsafe { CATransform3DMakeScale(2.0, 3.0, 1.0) };
        let shift = unsafe { CATransform3DMakeTranslation(10.0, 20.0, 0.0) };
        let axis = unsafe { CATransform3DConcat(scale, shift) }
            .axis_aligned()
            .unwrap();
        let p = axis.apply(NSPoint { x: 1.0, y: 1.0 });
        assert_eq!((p.x, p.y), (12.0, 23.0));
    }

    #[test]
    fn translate_prepends_the_translation() {
        let scale = unsafe { CATransform3DMakeScale(1.0, -1.0, 1.0) };
        let axis = unsafe { CATransform3DTranslate(scale, 0.0, 5.0, 0.0) }
            .axis_aligned()
            .unwrap();
        let p = axis.apply(NSPoint { x: 0.0, y: 0.0 });
        assert_eq!((p.x, p.y), (0.0, -5.0));
        assert_eq!(axis.mirrors(), (false, true));
    }

    #[test]
    fn a_rotation_is_not_axis_aligned() {
        let rotation = unsafe {
            CATransform3DMakeAffineTransform(CGAffineTransform {
                a: 0.0,
                b: 1.0,
                c: -1.0,
                d: 0.0,
                tx: 0.0,
                ty: 0.0,
            })
        };
        assert!(rotation.axis_aligned().is_none());
        assert_eq!(unsafe { CATransform3DIsAffine(rotation) }, 1);
    }

    #[test]
    fn perspective_is_not_axis_aligned() {
        let mut t = IDENTITY;
        t.m[2][3] = -1.0 / 500.0;
        assert_eq!(unsafe { CATransform3DIsAffine(t) }, 0);
        // A point on the layer's plane is not moved by m34 alone.
        assert!(t.axis_aligned().is_some());
        t.m[0][3] = 0.1;
        assert!(t.axis_aligned().is_none());
    }

    #[test]
    fn axis_composition_matches_application_order() {
        let a = Axis {
            scale: (2.0, -1.0),
            offset: (1.0, 4.0),
        };
        let b = Axis::translation(3.0, 3.0);
        let p = NSPoint { x: 5.0, y: 6.0 };
        let both = a.then(b).apply(p);
        let step = b.apply(a.apply(p));
        assert_eq!((both.x, both.y), (step.x, step.y));
    }
}
