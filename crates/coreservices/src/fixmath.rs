//! `FixMath.h`: 16.16 fixed-point numbers.

/// One, as a `Fixed`.
const FIXED_ONE: f64 = 65536.0;

/// `double Fix2X(Fixed)`
pub extern "C" fn Fix2X(x: i32) -> f64 {
    f64::from(x) / FIXED_ONE
}

/// `Fixed X2Fix(double)`, rounded half up and pinned to what a `Fixed` holds.
pub extern "C" fn X2Fix(x: f64) -> i32 {
    (x * FIXED_ONE + 0.5).floor() as i32
}

exports::exports! {
    functions {
        "Fix2X" => Fix2X,
        "X2Fix" => X2Fix,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_point_converts_to_and_from_a_double() {
        assert_eq!(Fix2X(0x18000), 1.5);
        assert_eq!(Fix2X(-0x18000), -1.5);
        assert_eq!(X2Fix(1.5), 0x18000);
        assert_eq!(X2Fix(0.5 / FIXED_ONE), 1);
        assert_eq!(X2Fix(-0.5 / FIXED_ONE), 0);
        assert_eq!(X2Fix(1e9), i32::MAX);
        assert_eq!(X2Fix(-1e9), i32::MIN);
    }
}
