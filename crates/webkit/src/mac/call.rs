//! Messages and blocks whose signature is known only at run time.
//!
//! Integer and floating-point arguments are numbered apart in both of the
//! host's calling conventions, so one prototype with every register of each
//! kind calls, and is called as, any function of [`Signature`]'s types.

use super::encoding::{DOUBLES, Signature, Type, WORDS};
use super::host::{self, HostId};
use super::{block, value};
use objc::object::Id;

#[derive(Clone, Copy, Default)]
pub struct Registers {
    pub words: [usize; WORDS],
    pub doubles: [f64; DOUBLES],
}

/// A result, in the register its type is returned in.
#[derive(Clone, Copy, Default)]
pub struct Reply {
    pub word: usize,
    pub double: f64,
}

/// Define an entry point's body: the arguments after the fixed ones, gathered.
macro_rules! entry_point {
    ($name:ident($($fixed:ident: $ty:ty),*) -> $ret:ty, |$registers:ident| $body:expr) => {
        unsafe extern "C" fn $name(
            $($fixed: $ty,)*
            w0: usize, w1: usize, w2: usize, w3: usize, w4: usize, w5: usize,
            d0: f64, d1: f64, d2: f64, d3: f64, d4: f64, d5: f64, d6: f64, d7: f64,
        ) -> $ret {
            let $registers = $crate::mac::call::Registers {
                words: [w0, w1, w2, w3, w4, w5],
                doubles: [d0, d1, d2, d3, d4, d5, d6, d7],
            };
            $body
        }
    };
}
pub(super) use entry_point;

macro_rules! call {
    ($function:expr, $registers:expr, $returns:expr, $($fixed:expr),+) => {{
        let Registers { words: w, doubles: d } = $registers;
        macro_rules! typed {
            ($ret:ty) => {{
                let f: unsafe extern "C" fn(
                    $(call!(@word $fixed),)+
                    usize, usize, usize, usize, usize, usize,
                    f64, f64, f64, f64, f64, f64, f64, f64,
                ) -> $ret = std::mem::transmute($function);
                f(
                    $($fixed,)+
                    w[0], w[1], w[2], w[3], w[4], w[5],
                    d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7],
                )
            }};
        }
        match $returns {
            Type::Double => Reply { double: typed!(f64), ..Reply::default() },
            returns => Reply { word: narrow(typed!(usize), returns), ..Reply::default() },
        }
    }};
    (@word $fixed:expr) => { usize };
}

/// Call a method's implementation, or a message entry point.
///
/// # Safety
///
/// `function` must take the arguments in `registers` and return `returns`.
pub unsafe fn method(
    function: *const std::ffi::c_void,
    receiver: usize,
    selector: usize,
    registers: &Registers,
    returns: &Type,
) -> Reply {
    unsafe { call!(function, *registers, returns, receiver, selector) }
}

/// Call a block's `invoke`.
///
/// # Safety
///
/// As [`method`], of the block `block`.
pub unsafe fn block(
    function: *const std::ffi::c_void,
    block: usize,
    registers: &Registers,
    returns: &Type,
) -> Reply {
    unsafe { call!(function, *registers, returns, block) }
}

/// A value of type `ty`, without what its register held above it.
fn narrow(word: usize, ty: &Type) -> usize {
    match ty {
        Type::Void => 0,
        Type::Bool => usize::from(word as u8 != 0),
        Type::Integer { bytes, signed } => match (bytes, signed) {
            (1, true) => word as i8 as isize as usize,
            (1, false) => word as u8 as usize,
            (2, true) => word as i16 as isize as usize,
            (2, false) => word as u16 as usize,
            (4, true) => word as i32 as isize as usize,
            (4, false) => word as u32 as usize,
            _ => word,
        },
        _ => word,
    }
}

/// Convert each argument with `word`, which is given the argument's index.
fn convert(
    signature: &Signature,
    from: &Registers,
    mut word: impl FnMut(usize, &Type, usize) -> Result<usize, String>,
) -> Result<Registers, String> {
    let mut to = Registers::default();
    let (mut words, mut doubles) = (0, 0);
    for (index, ty) in signature.arguments.iter().enumerate() {
        let count = match ty {
            Type::Double => 1,
            Type::Pair => 2,
            _ => {
                to.words[words] = word(index, ty, narrow(from.words[words], ty))?;
                words += 1;
                continue;
            }
        };
        to.doubles[doubles..doubles + count]
            .copy_from_slice(&from.doubles[doubles..doubles + count]);
        doubles += count;
    }
    Ok(to)
}

/// The arguments of a guest's call as the host takes them, living as long as
/// the current host pool. `object` converts the objects.
pub fn to_host(
    signature: &Signature,
    from: &Registers,
    mut object: impl FnMut(usize, Id) -> Result<HostId, String>,
) -> Result<Registers, String> {
    convert(signature, from, |index, ty, word| {
        Ok(match ty {
            Type::Object(_) => object(index, word as Id)? as usize,
            Type::Block(_) => block::to_host(word as Id)? as usize,
            Type::Selector => value::selector_to_host(word as objc::sel::Sel) as usize,
            _ => word,
        })
    })
}

/// The arguments of a host's call as the guest takes them, autoreleased.
/// A block is pushed on `blocks`, which has to outlive the call.
pub fn to_guest(
    signature: &Signature,
    from: &Registers,
    blocks: &mut Vec<block::Guest>,
) -> Result<Registers, String> {
    convert(signature, from, |_, ty, word| {
        Ok(match ty {
            Type::Object(_) => value::to_guest(word as HostId)? as usize,
            Type::Block(signature) => {
                if word == 0 {
                    return Ok(0);
                }
                let signature = signature
                    .as_ref()
                    .ok_or("a block whose signature is not known")?;
                let block = block::to_guest(word as HostId, signature);
                blocks.push(block);
                blocks.last().map_or(0, |block| block.get() as usize)
            }
            Type::Selector => value::selector_to_guest(word as host::HostSel) as usize,
            _ => word,
        })
    })
}

/// A guest method's or block's result, as the host takes it.
pub fn result_to_host(reply: Reply, ty: &Type) -> Result<Reply, String> {
    let word = match ty {
        Type::Object(_) => value::to_host(reply.word as Id)? as usize,
        Type::Block(_) => block::to_host(reply.word as Id)? as usize,
        Type::Selector => value::selector_to_host(reply.word as objc::sel::Sel) as usize,
        _ => reply.word,
    };
    Ok(Reply { word, ..reply })
}

/// A host method's or block's result, as the guest takes it, autoreleased.
pub fn result_to_guest(reply: Reply, ty: &Type) -> Result<Reply, String> {
    let word = match ty {
        Type::Object(_) => value::to_guest(reply.word as HostId)? as usize,
        Type::Block(_) if reply.word != 0 => return Err("a block result".to_string()),
        Type::Selector => value::selector_to_guest(reply.word as host::HostSel) as usize,
        _ => reply.word,
    };
    Ok(Reply { word, ..reply })
}

/// Run `body`, which calls guest code, from a callback of the host's.
pub fn in_guest<T>(body: impl FnOnce() -> T) -> T {
    /// Popped however `body` is left.
    struct Pool(*mut std::ffi::c_void);
    impl Drop for Pool {
        fn drop(&mut self) {
            objc::arc::pool_pop(self.0);
        }
    }
    // WebKit's sources turn inside SDL's event pump, which holds a lock that
    // the guest may be about to wait for another thread to take.
    sdl3::compositor::outside_pump(|| {
        darwin::call_as_darwin!({
            let _pool = Pool(objc::arc::pool_push());
            body()
        })
    })
}
