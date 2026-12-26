//! Typed message sends from Rust.
//!
//! A send through `objc_msgSend` has to be called as the method's own
//! prototype. [`send`] builds that prototype from the argument and return
//! types, and picks the `_stret` entry from the return type, so neither is
//! written out by hand at each call site. Use it through [`msg_send!`].

use std::mem::size_of;

use crate::object::Id;
use crate::sel::Sel;

/// The largest value the System V x86-64 ABI returns in registers: two
/// eightbytes. Anything larger is classified MEMORY and goes through
/// `objc_msgSend_stret`.
#[cfg(not(windows))]
const LARGEST_REGISTER_RETURN: usize = 2 * size_of::<u64>();

/// Whether a method returning `R` is sent through [`crate::msg::entry_stret`].
///
/// Size alone decides it for the `#[repr(C)]` structs of integers and floats
/// sent from Rust; a struct with `long double` or unaligned fields would be
/// MEMORY at any size, and none is sent from here.
#[cfg(not(windows))]
pub const fn returns_through_memory<R>() -> bool {
    size_of::<R>() > LARGEST_REGISTER_RETURN
}

/// Whether a method returning `R` is sent through [`crate::msg::entry_stret`].
///
/// Windows returns only what fits a register exactly in one.
#[cfg(windows)]
pub const fn returns_through_memory<R>() -> bool {
    !matches!(size_of::<R>(), 0 | 1 | 2 | 4 | 8)
}

/// The argument list of a message, as a tuple.
///
/// # Safety
///
/// Implemented only for tuples; each element is passed as one C argument.
pub unsafe trait Arguments: Copy {
    /// Send `sel` to `receiver` with these arguments, as a method returning `R`.
    ///
    /// # Safety
    ///
    /// As [`send`].
    unsafe fn send<R: Copy>(self, receiver: Id, sel: Sel) -> R;
}

macro_rules! arguments {
    ($($name:ident: $ty:ident),*) => {
        // SAFETY: one C argument per element, in order.
        unsafe impl<$($ty: Copy),*> Arguments for ($($ty,)*) {
            #[inline(always)]
            unsafe fn send<R: Copy>(self, receiver: Id, sel: Sel) -> R {
                let ($($name,)*) = self;
                // SAFETY: the caller's obligations make this the method's
                // prototype, and `entry_returning` the entry its return needs.
                unsafe {
                    let f: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> R =
                        std::mem::transmute(crate::msg::entry_returning::<R>());
                    f(receiver, sel $(, $name)*)
                }
            }
        }
    };
}

arguments!();
arguments!(a: A);
arguments!(a: A, b: B);
arguments!(a: A, b: B, c: C);
arguments!(a: A, b: B, c: C, d: D);
arguments!(a: A, b: B, c: C, d: D, e: E);
arguments!(a: A, b: B, c: C, d: D, e: E, f: F);
arguments!(a: A, b: B, c: C, d: D, e: E, f: F, g: G);
arguments!(a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H);

/// Send `sel` to `receiver` with `arguments`, as a method returning `R`.
///
/// # Safety
///
/// `receiver` must be nil or a live object, and the method `sel` names must
/// take exactly the C types of `arguments` and return the C type `R`.
#[inline(always)]
pub unsafe fn send<A: Arguments, R: Copy>(receiver: Id, sel: Sel, arguments: A) -> R {
    // SAFETY: the caller's obligations.
    unsafe { arguments.send(receiver, sel) }
}

/// Send a message as the method's declared prototype.
///
/// `msg_send!(receiver, sel, a => A, b => B; R)` calls the method as
/// `R (id, SEL, A, B)`, through `objc_msgSend_stret` where `R` needs it; `; ()`
/// for `void`. Every type is written because an inferred one is whatever the
/// value happens to be, such as `i32` for a literal the method takes as
/// `NSInteger`.
///
/// Must be used inside `unsafe`, with the obligations of [`send`].
#[macro_export]
macro_rules! msg_send {
    ($receiver:expr, $sel:expr $(, $argument:expr => $ty:ty)* ; $ret:ty) => {
        $crate::send::send::<($($ty,)*), $ret>($receiver, $sel, ($($argument,)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Rect {
        origin: [f64; 2],
        size: [f64; 2],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Point {
        x: f64,
        y: f64,
    }

    unsafe extern "C" fn rect(_: Id, _: Sel, x: f64, width: f64) -> Rect {
        Rect {
            origin: [x, 2.0],
            size: [width, 4.0],
        }
    }

    unsafe extern "C" fn point(_: Id, _: Sel, x: f64, y: isize) -> Point {
        Point { x, y: y as f64 }
    }

    unsafe extern "C" fn sum(_: Id, _: Sel, a: u8, b: i32, c: f64) -> f64 {
        f64::from(a) + f64::from(b) + c
    }

    fn fixture() -> Id {
        static CLASS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        crate::bootstrap();
        let class = *CLASS.get_or_init(|| {
            let nsobject = crate::class::lookup(c"NSObject").expect("NSObject");
            let class = crate::class::allocate_pair(Some(nsobject), c"SendFixture", 0)
                .expect("a fresh name");
            class.add_method(
                crate::sel::get("rect:width:"),
                rect as _,
                c"{?=[2d][2d]}@:dd",
            );
            class.add_method(crate::sel::get("point:y:"), point as _, c"{?=dd}@:dq");
            class.add_method(crate::sel::get("sum:b:c:"), sum as _, c"d@:Cid");
            crate::class::register_pair(class);
            crate::class::ptr(class) as usize
        });
        // SAFETY: registered above and never disposed.
        crate::object::create_instance(unsafe { &*(class as *const crate::class::Class) }, 0)
    }

    #[test]
    fn a_large_struct_returns_through_the_stret_entry() {
        assert!(returns_through_memory::<Rect>());
        let object = fixture();
        // SAFETY: `Rect (id, SEL, double, double)`.
        let got = unsafe {
            msg_send!(object, crate::sel::get("rect:width:"), 1.0 => f64, 3.0 => f64; Rect)
        };
        assert_eq!(
            got,
            Rect {
                origin: [1.0, 2.0],
                size: [3.0, 4.0]
            }
        );
    }

    #[test]
    fn a_two_word_struct_returns_as_the_host_has_it() {
        assert_eq!(returns_through_memory::<Point>(), cfg!(windows));
        let object = fixture();
        // SAFETY: `Point (id, SEL, double, NSInteger)`.
        let got = unsafe {
            msg_send!(object, crate::sel::get("point:y:"), 5.0 => f64, 7 => isize; Point)
        };
        assert_eq!(got, Point { x: 5.0, y: 7.0 });
    }

    #[test]
    fn mixed_scalar_arguments_reach_the_method_in_order() {
        let object = fixture();
        // SAFETY: `double (id, SEL, unsigned char, int, double)`.
        let got = unsafe {
            msg_send!(object, crate::sel::get("sum:b:c:"), 1 => u8, 20 => i32, 0.5 => f64; f64)
        };
        assert_eq!(got, 21.5);
    }

    #[test]
    fn an_object_send_returns_the_receiver_for_self() {
        let object = fixture();
        // SAFETY: `id (id, SEL)`.
        let got = unsafe { msg_send!(object, crate::sel::get("self"); Id) };
        assert_eq!(got, object);
    }
}
