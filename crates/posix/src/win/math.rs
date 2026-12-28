//! `math.h` by name, for a program that looks it up. The functions are the C runtime's,
//! apart from those it only has inline, lacks, or returns a 32-bit `long` from.

use super::*;

mod runtime {
    use super::{c_double, c_float, c_int};

    unsafe extern "C" {
        pub fn _hypotf(x: c_float, y: c_float) -> c_float;
        pub fn exp2(x: c_double) -> c_double;
        pub fn exp2f(x: c_float) -> c_float;
        pub fn frexp(x: c_double, exponent: *mut c_int) -> c_double;
        pub fn ldexp(x: c_double, exponent: c_int) -> c_double;
        pub fn llrint(x: c_double) -> i64;
        pub fn llrintf(x: c_float) -> i64;
        pub fn llround(x: c_double) -> i64;
        pub fn llroundf(x: c_float) -> i64;
        pub fn log10(x: c_double) -> c_double;
        pub fn pow(x: c_double, y: c_double) -> c_double;
        pub fn powf(x: c_float, y: c_float) -> c_float;
    }
}

unsafe extern "C" fn fabs(x: c_double) -> c_double {
    x.abs()
}

unsafe extern "C" fn fabsf(x: c_float) -> c_float {
    x.abs()
}

/// Exact where the answer is, as a power of ten that `pow` rounds correctly is.
unsafe extern "C" fn exp10(x: c_double) -> c_double {
    // SAFETY: plain numbers.
    unsafe { runtime::pow(10.0, x) }
}

unsafe extern "C" fn exp10f(x: c_float) -> c_float {
    // SAFETY: plain numbers.
    unsafe { runtime::powf(10.0, x) }
}

unsafe extern "C" fn frexpf(x: c_float, exponent: *mut c_int) -> c_float {
    // SAFETY: the caller's object. A `float`'s fraction is no longer as a `double`'s.
    unsafe { runtime::frexp(c_double::from(x), exponent) as c_float }
}

unsafe extern "C" fn ldexpf(x: c_float, exponent: c_int) -> c_float {
    // SAFETY: plain numbers. The product is exact as a `double` unless it is out of a
    // `float`'s range by far, so it is only rounded here.
    unsafe { runtime::ldexp(c_double::from(x), exponent) as c_float }
}

pub(crate) fn known(name: &[u8]) -> *const c_void {
    macro_rules! table {
        ({ $($own:ident)* } { $($alias:literal => $target:ident)* } { $($name:ident)* }) => {{
            // Only their addresses are taken here.
            unsafe extern "C" {
                $(fn $name();)*
            }
            match name {
                $(_ if name == stringify!($own).as_bytes() => $own as *const c_void,)*
                $(_ if name == $alias.as_bytes() => runtime::$target as *const c_void,)*
                $(_ if name == stringify!($name).as_bytes() => $name as *const c_void,)*
                _ => std::ptr::null(),
            }
        }};
    }
    table! {
        { fabs fabsf exp10 exp10f frexpf ldexpf }
        {
            "hypotf" => _hypotf
            "lrint" => llrint
            "lrintf" => llrintf
            "llrint" => llrint
            "llrintf" => llrintf
            "lround" => llround
            "lroundf" => llroundf
            "llround" => llround
            "llroundf" => llroundf
            "exp2" => exp2
            "exp2f" => exp2f
            "frexp" => frexp
            "ldexp" => ldexp
            "log10" => log10
            "pow" => pow
            "powf" => powf
        }
        {
            acos acosf acosh acoshf asin asinf asinh asinhf atan atan2 atan2f atanf atanh
            atanhf cbrt cbrtf ceil ceilf copysign copysignf cos cosf cosh coshf erf erfc
            erfcf erff exp expf expm1 expm1f fdim fdimf floor floorf fma fmaf fmax fmaxf
            fmin fminf fmod fmodf hypot ilogb ilogbf lgamma lgammaf log log10f log1p
            log1pf log2 log2f logb logbf logf modf modff nan nanf nearbyint nearbyintf
            nextafter nextafterf remainder remainderf remquo remquof rint rintf round
            roundf scalbn scalbnf sin sinf sinh sinhf sqrt sqrtf tan tanf tanh tanhf
            tgamma tgammaf trunc truncf
        }
    }
}
