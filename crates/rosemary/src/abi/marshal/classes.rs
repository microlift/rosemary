//! Calls in a convention that gives integers and floating-point values registers of
//! their own: AAPCS64 and SysV.

use microlift::arch::x86_64::context::RegisterContext;
#[cfg(target_arch = "x86_64")]
use microlift::core::aggregate::Where;
use microlift::core::aggregate::{Eightbyte, HostClass, Place};

use super::super::aggregate::{self, Shape};
use super::super::{AbiError, ArgType, GuestMemory, Result};
use super::{Convert, MAX_INDIRECT, fp_arg, int_arg, is_fp, leaf_bits, read_aggregate, read_where};

/// Host argument registers of each class, per AAPCS64. The count the prototypes below
/// are shaped around.
const MAX_INT_ARGS: usize = 8;

/// Integer argument registers SysV has, past which an argument is on the stack.
///
/// The prototypes below declare twenty-four `u64`, and the compiler places the first six
/// of them in registers and the rest on the stack - so an index into `ints` at or
/// above this is a stack slot, which is what lets an aggregate SysV sends to memory be
/// written there.
#[cfg(target_arch = "x86_64")]
const HOST_INT_REGS: usize = 6;
const MAX_FP_ARGS: usize = 8;

/// Integer arguments the over-wide prototype declares, registers and stack together.
const MAX_INT_ARGS_TOTAL: usize = 24;

/// Whether `ty` occupies a full eight bytes.
#[cfg(target_arch = "aarch64")]
fn is_doubleword(ty: ArgType) -> bool {
    matches!(
        ty,
        ArgType::Pointer | ArgType::SignedDoubleword | ArgType::UnsignedDoubleword
    )
}

/// How many bytes `ty` occupies in a stack slot, which is also its alignment.
#[cfg(target_arch = "aarch64")]
fn stack_width(ty: ArgType) -> u64 {
    match ty {
        ArgType::SignedByte | ArgType::UnsignedByte => 1,
        ArgType::SignedHalfword | ArgType::UnsignedHalfword => 2,
        ArgType::SignedWord | ArgType::UnsignedWord | ArgType::SinglePrecisionFp => 4,
        _ => 8,
    }
}

/// Whether declaring every overflowing argument `u64` puts each of them where Apple's
/// rule puts it.
///
/// Apple packs each stack argument at its own size *and its own alignment*, so a
/// four-byte argument followed by a pointer still leaves the pointer at the next
/// eight-byte boundary - exactly where a `u64` declaration would put it.
#[cfg(target_arch = "aarch64")]
fn widening_preserves_offsets(overflow: &[ArgType]) -> bool {
    let mut packed = 0u64;
    for (slot, ty) in overflow.iter().enumerate() {
        let width = stack_width(*ty);
        packed = packed.next_multiple_of(width);
        if packed != slot as u64 * 8 {
            return false;
        }
        packed += width;
    }
    true
}

/// The prototype that places a run of overflowing arguments at their own widths.
///
/// SysV gives every stack argument a whole eightbyte, so on that host only the first
/// variant is ever chosen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(target_arch = "x86_64", allow(dead_code))]
enum NarrowTail {
    /// Every overflowing argument is a full doubleword: the original prototype.
    None,
    W4,
    W44,
    W48,
    W84,
    W444,
    W448,
    W484,
    W488,
    W844,
    W848,
    W884,
}

impl NarrowTail {
    /// Every stack argument on this host occupies a whole eightbyte, so the
    /// doubleword prototype already places them; the narrow tails spell AAPCS64's
    /// packing rule, which SysV does not have.
    #[cfg(target_arch = "x86_64")]
    fn of(_overflow: &[ArgType], _fp_return: bool) -> Option<Self> {
        Some(NarrowTail::None)
    }

    /// Which prototype places `overflow`, or `None` if nothing here can.
    ///
    /// `fp_return` refuses the whole question rather than answering it wrong.
    #[cfg(target_arch = "aarch64")]
    fn of(overflow: &[ArgType], fp_return: bool) -> Option<Self> {
        if widening_preserves_offsets(overflow) {
            return Some(NarrowTail::None);
        }
        if fp_return {
            return None;
        }
        match overflow
            .iter()
            .map(|ty| if is_doubleword(*ty) { 8u8 } else { 4 })
            .collect::<Vec<_>>()
            .as_slice()
        {
            [4] => Some(NarrowTail::W4),
            [4, 4] => Some(NarrowTail::W44),
            [4, 8] => Some(NarrowTail::W48),
            [8, 4] => Some(NarrowTail::W84),
            [4, 4, 4] => Some(NarrowTail::W444),
            [4, 4, 8] => Some(NarrowTail::W448),
            [4, 8, 4] => Some(NarrowTail::W484),
            [4, 8, 8] => Some(NarrowTail::W488),
            [8, 4, 4] => Some(NarrowTail::W844),
            [8, 4, 8] => Some(NarrowTail::W848),
            [8, 8, 4] => Some(NarrowTail::W884),
            _ => None,
        }
    }
}

type IntFn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> u64;

type F64Fn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> f64;

type F32Fn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> f32;

macro_rules! call_through {
    ($f:expr, $i:expr, $v:expr) => {
        $f(
            $i[0], $i[1], $i[2], $i[3], $i[4], $i[5], $i[6], $i[7], $i[8], $i[9], $i[10], $i[11],
            $i[12], $i[13], $i[14], $i[15], $i[16], $i[17], $i[18], $i[19], $i[20], $i[21], $i[22],
            $i[23], $v[0], $v[1], $v[2], $v[3], $v[4], $v[5], $v[6], $v[7],
        )
    };
}

/// One prototype per overflow-width pattern.
///
/// Eight `u64` fill `x0`–`x7`; the tail types are what AAPCS64 then places on the
/// stack, each at its own width and alignment; the eight `f64` occupy `v0`–`v7` and
/// never reach the stack, which is why declaring them after the tail does not move it.
macro_rules! narrow_tail_call {
    ($name:ident, $(($t:ty, $at:expr)),+) => {
        /// # Safety `host` must be a native C function whose overflowing arguments have
        /// exactly the widths this variant names, returning an integer, a pointer or
        /// nothing.
        unsafe fn $name(
            host: u64,
            ints: &[u64; MAX_INT_ARGS_TOTAL],
            fps: &[f64; MAX_FP_ARGS],
        ) -> u64 {
            type F = unsafe extern "C" fn(
                u64, u64, u64, u64, u64, u64, u64, u64,
                $($t),+,
                f64, f64, f64, f64, f64, f64, f64, f64,
            ) -> u64;
            let f: F = unsafe { core::mem::transmute(host as usize as *const ()) };
            unsafe {
                f(
                    ints[0], ints[1], ints[2], ints[3],
                    ints[4], ints[5], ints[6], ints[7],
                    $(ints[$at] as $t),+,
                    fps[0], fps[1], fps[2], fps[3],
                    fps[4], fps[5], fps[6], fps[7],
                )
            }
        }
    };
}

narrow_tail_call!(call_w4, (u32, 8));
narrow_tail_call!(call_w44, (u32, 8), (u32, 9));
narrow_tail_call!(call_w48, (u32, 8), (u64, 9));
narrow_tail_call!(call_w84, (u64, 8), (u32, 9));
narrow_tail_call!(call_w444, (u32, 8), (u32, 9), (u32, 10));
narrow_tail_call!(call_w448, (u32, 8), (u32, 9), (u64, 10));
narrow_tail_call!(call_w484, (u32, 8), (u64, 9), (u32, 10));
narrow_tail_call!(call_w488, (u32, 8), (u64, 9), (u64, 10));
narrow_tail_call!(call_w844, (u64, 8), (u32, 9), (u32, 10));
narrow_tail_call!(call_w848, (u64, 8), (u32, 9), (u64, 10));
narrow_tail_call!(call_w884, (u64, 8), (u64, 9), (u32, 10));

/// Call `host` through whichever prototype places its overflowing arguments.
///
/// # Safety
/// As [`call_int`], plus: `tail` must describe `host`'s real overflow widths.
unsafe fn call_int_tail(
    host: u64,
    ints: &[u64; MAX_INT_ARGS_TOTAL],
    fps: &[f64; MAX_FP_ARGS],
    tail: NarrowTail,
) -> u64 {
    unsafe {
        match tail {
            NarrowTail::None => call_int(host, ints, fps),
            NarrowTail::W4 => call_w4(host, ints, fps),
            NarrowTail::W44 => call_w44(host, ints, fps),
            NarrowTail::W48 => call_w48(host, ints, fps),
            NarrowTail::W84 => call_w84(host, ints, fps),
            NarrowTail::W444 => call_w444(host, ints, fps),
            NarrowTail::W448 => call_w448(host, ints, fps),
            NarrowTail::W484 => call_w484(host, ints, fps),
            NarrowTail::W488 => call_w488(host, ints, fps),
            NarrowTail::W844 => call_w844(host, ints, fps),
            NarrowTail::W848 => call_w848(host, ints, fps),
            NarrowTail::W884 => call_w884(host, ints, fps),
        }
    }
}

/// # Safety `host` must be a native C function of at most twenty-four integer and eight
/// floating-point scalar arguments returning an integer or pointer, with every integer
/// argument past the eighth a full doubleword.
unsafe fn call_int(host: u64, ints: &[u64; MAX_INT_ARGS_TOTAL], fps: &[f64; MAX_FP_ARGS]) -> u64 {
    let f: IntFn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

/// # Safety
/// As [`call_int`], for a callee returning `double`.
unsafe fn call_f64(host: u64, ints: &[u64; MAX_INT_ARGS_TOTAL], fps: &[f64; MAX_FP_ARGS]) -> f64 {
    let f: F64Fn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

/// # Safety
/// As [`call_int`], for a callee returning `float`.
unsafe fn call_f32(host: u64, ints: &[u64; MAX_INT_ARGS_TOTAL], fps: &[f64; MAX_FP_ARGS]) -> f32 {
    let f: F32Fn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

/// Whether a prototype here places a function's scalar arguments, returning `ret`.
pub(super) fn places(arguments: impl Iterator<Item = ArgType>, ret: ArgType) -> bool {
    // Counted by argument *class*, not by where the guest put it.
    let (fps, integers): (Vec<ArgType>, Vec<ArgType>) = arguments.partition(|ty| is_fp(*ty));
    if integers.len() > MAX_INT_ARGS_TOTAL || fps.len() > MAX_FP_ARGS {
        return false;
    }
    // Everything the host will pass on its own stack is placed at its own
    // width, by a prototype chosen for the pattern those widths make.
    NarrowTail::of(&integers[MAX_INT_ARGS.min(integers.len())..], is_fp(ret)).is_some()
}

/// The prototype's arguments, ready to be handed to whichever variant is called.
pub(super) struct Arguments {
    ints: [u64; MAX_INT_ARGS_TOTAL],
    fps: [f64; MAX_FP_ARGS],
    n_int: usize,
    n_fp: usize,
    /// The integer arguments the prototype places on its stack, in order.
    overflow: Vec<ArgType>,
    /// The copies AAPCS64 B.4 says the *caller* makes for an aggregate too
    /// large for registers. `ints` holds their addresses, so they must outlive
    /// the call and not merely the gather.
    copies: Vec<Vec<u64>>,
}

impl Arguments {
    pub(super) fn new() -> Self {
        Arguments {
            ints: [0; MAX_INT_ARGS_TOTAL],
            fps: [0.0; MAX_FP_ARGS],
            n_int: 0,
            n_fp: 0,
            overflow: Vec::new(),
            copies: Vec::new(),
        }
    }

    /// Adds the next argument.
    pub(super) fn push(&mut self, symbol: &str, ty: ArgType, raw: u64) -> Result<()> {
        if is_fp(ty) {
            if self.n_fp == MAX_FP_ARGS {
                return Err(AbiError::Unmarshallable {
                    symbol: symbol.to_string(),
                    reason: "more than eight floating-point arguments",
                });
            }
            self.fps[self.n_fp] = fp_arg(ty, raw);
            self.n_fp += 1;
            return Ok(());
        }
        if self.n_int == MAX_INT_ARGS_TOTAL {
            return Err(AbiError::Unmarshallable {
                symbol: symbol.to_string(),
                reason: "more than twenty-four integer arguments",
            });
        }
        if self.n_int >= MAX_INT_ARGS {
            self.overflow.push(ty);
        }
        self.ints[self.n_int] = int_arg(ty, raw);
        self.n_int += 1;
        Ok(())
    }

    /// The call, once a prototype is found that places every argument.
    ///
    /// Only the integer-returning prototypes were given tails, so a narrow overflow
    /// is refused for anything else - an aggregate return included, since those go
    /// through their own prototypes and would silently take the doubleword one.
    pub(super) fn ready(self, symbol: &str, integer_return: bool) -> Result<Call> {
        let tail = NarrowTail::of(&self.overflow, !integer_return).ok_or_else(|| {
            AbiError::Unmarshallable {
                symbol: symbol.to_string(),
                reason: "no prototype places this signature's overflowing arguments",
            }
        })?;
        Ok(Call {
            arguments: self,
            tail,
        })
    }
}

/// A call that can be made: its arguments, and the prototype that places them.
pub(super) struct Call {
    arguments: Arguments,
    tail: NarrowTail,
}

/// Read each argument out of the guest and place it the way AAPCS64 would.
///
/// The classes are the host's, so an aggregate is re-decided here rather than taken
/// from where the guest left it: an eightbyte pair on one side can be a float
/// quadruple or a pointer to a copy on the other.
#[cfg(target_arch = "aarch64")]
pub(super) fn gather_args(
    symbol: &str,
    shapes: &[Shape],
    places: &[Place],
    _sret: bool,
    ctx: &RegisterContext,
    mem: &dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<Arguments> {
    let unmarshallable = |reason: &'static str| AbiError::Unmarshallable {
        symbol: symbol.to_string(),
        reason,
    };
    let mut arguments = Arguments::new();

    for (index, (shape, place)) in shapes.iter().skip(1).zip(places.iter()).enumerate() {
        match shape {
            Shape::Scalar(ty) => {
                let Place::Scalar(w) = place else {
                    return Err(unmarshallable("a scalar placed as an aggregate"));
                };
                let raw = convert.argument(symbol, index, read_where(symbol, ctx, mem, *w)?)?;
                arguments.push(symbol, *ty, raw)?;
            }
            Shape::Struct(agg) => {
                let bytes = read_aggregate(symbol, ctx, mem, place, agg.size)?;
                match agg.host_class().map_err(unmarshallable)? {
                    HostClass::Hfa { ty, count } => {
                        let width = aggregate::width_of(ty);
                        for i in 0..count {
                            arguments.push(symbol, ty, leaf_bits(&bytes, i * width, width))?;
                        }
                    }
                    HostClass::Integer { words } => {
                        for i in 0..words {
                            let word = leaf_bits(&bytes, i * 8, 8);
                            arguments.push(symbol, ArgType::UnsignedDoubleword, word)?;
                        }
                    }
                    // AAPCS64 B.4 passes a pointer to a copy the caller makes.
                    HostClass::Indirect => {
                        let copy: Vec<u64> = (0..agg.size.div_ceil(8))
                            .map(|i| leaf_bits(&bytes, i * 8, 8))
                            .collect();
                        let addr = copy.as_ptr() as usize as u64;
                        arguments.copies.push(copy);
                        arguments.push(symbol, ArgType::Pointer, addr)?;
                    }
                    HostClass::Eightbytes { .. } => {
                        return Err(unmarshallable("an aggregate classified for the wrong host"));
                    }
                }
            }
        }
    }

    Ok(arguments)
}

/// Read each argument out of the guest and place it where SysV puts it.
///
/// The host's convention is the guest's, so every argument's destination is the place
/// [`Layout::of`] already computed for it. Re-deciding it from the argument's class
/// would get SysV's all-or-nothing rule wrong once the registers run out, and would
/// leave an argument *after* an aggregate SysV sent to memory with nowhere to go - it
/// still takes the register that aggregate skipped.
///
/// A memory-class return shifts the registers down one on both sides: the prototype's
/// hidden buffer pointer takes the first, as the guest's does.
#[cfg(target_arch = "x86_64")]
pub(super) fn gather_args(
    symbol: &str,
    shapes: &[Shape],
    places: &[Place],
    sret: bool,
    ctx: &RegisterContext,
    mem: &dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<Arguments> {
    /// The prototype's stack slots, indexed by eightbyte of the outgoing area.
    fn put(stack: &mut Vec<u64>, slot: usize, word: u64) {
        if stack.len() <= slot {
            stack.resize(slot + 1, 0);
        }
        stack[slot] = word;
    }

    let unmarshallable = |reason: &'static str| AbiError::Unmarshallable {
        symbol: symbol.to_string(),
        reason,
    };
    let mut ints = [0u64; MAX_INT_ARGS_TOTAL];
    let mut fps = [0f64; MAX_FP_ARGS];
    let mut stack: Vec<u64> = Vec::new();
    let shift = usize::from(sret);

    for (index, (shape, place)) in shapes.iter().skip(1).zip(places.iter()).enumerate() {
        match shape {
            Shape::Scalar(ty) => {
                let Place::Scalar(w) = place else {
                    return Err(unmarshallable("a scalar placed as an aggregate"));
                };
                let raw = convert.argument(symbol, index, read_where(symbol, ctx, mem, *w)?)?;
                match w {
                    Where::Int(i) => ints[i - shift] = int_arg(*ty, raw),
                    Where::Sse(i) => fps[*i] = fp_arg(*ty, raw),
                    // The guest wrote a whole slot and the callee reads only the
                    // declared width back out of it, so the bits cross as they are.
                    Where::Stack(off) => put(&mut stack, (off / 8) as usize, raw),
                }
            }
            Shape::Struct(agg) => {
                let bytes = read_aggregate(symbol, ctx, mem, place, agg.size)?;
                match place {
                    Place::Parts(parts) => {
                        for (i, w) in parts.iter().enumerate() {
                            let word = leaf_bits(&bytes, i * 8, 8);
                            match w {
                                Where::Int(r) => ints[r - shift] = word,
                                Where::Sse(v) => fps[*v] = f64::from_bits(word),
                                Where::Stack(off) => put(&mut stack, (off / 8) as usize, word),
                            }
                        }
                    }
                    Place::Memory { offset, size } => {
                        let base = (offset / 8) as usize;
                        for i in 0..size.div_ceil(8) {
                            put(&mut stack, base + i, leaf_bits(&bytes, i * 8, 8));
                        }
                    }
                    Place::Scalar(_) => {
                        return Err(unmarshallable("an aggregate placed as a scalar"));
                    }
                }
            }
        }
    }

    // The prototype declares twenty-four `u64`; the compiler puts the first of them
    // in the registers the hidden pointer left free, and the rest on the stack
    // in order - which is the area the offsets above index.
    let regs = HOST_INT_REGS - shift;
    if regs + stack.len() > MAX_INT_ARGS_TOTAL {
        return Err(unmarshallable("more than twenty-four integer arguments"));
    }
    ints[regs..regs + stack.len()].copy_from_slice(&stack);

    Ok(Arguments {
        ints,
        fps,
        ..Arguments::new()
    })
}

impl Call {
    /// Make the call for a scalar result, and answer the bits of it.
    ///
    /// # Safety
    ///
    /// `host` is a native C function of the arguments pushed that returns `ret`.
    pub(super) unsafe fn scalar(&self, host: u64, ret: ArgType) -> u64 {
        let Arguments { ints, fps, .. } = &self.arguments;
        // SAFETY: the caller's obligation. The prototypes are wider than the callee's
        // own in the argument registers only, which AAPCS64 permits, and the return
        // variant matches the class declared for it.
        unsafe {
            match ret {
                ArgType::SinglePrecisionFp => u64::from(call_f32(host, ints, fps).to_bits()),
                ArgType::DoublePrecisionFp => call_f64(host, ints, fps).to_bits(),
                _ => call_int_tail(host, ints, fps, self.tail),
            }
        }
    }

    /// Make the call for an aggregate, choosing the prototype the *host's* return class
    /// needs, and answer its bytes.
    ///
    /// # Safety
    ///
    /// As [`Self::scalar`], for a function that returns an aggregate of `class`.
    pub(super) unsafe fn aggregate(&self, host: u64, class: HostClass) -> Vec<u8> {
        let Arguments { ints, fps, .. } = &self.arguments;
        // SAFETY: `host` is a native arm64 C function - a `dlsym` result or an
        // Objective-C `IMP` the host runtime owns. The prototypes are wider than
        // its own in the argument registers only, which AAPCS64 permits (see the
        // module note), and the return variant matches the class computed from the
        // callee's own type encoding. An HFA prototype wider than the callee's own
        // return reads `v` registers the callee did not write, which is why only
        // the first `count` members are taken.
        unsafe {
            match class {
                HostClass::Hfa { ty, count } => {
                    let width = aggregate::width_of(ty);
                    let mut out = Vec::with_capacity(count * width);
                    if ty == ArgType::SinglePrecisionFp {
                        let v = call_f32x4(host, ints, fps);
                        for m in v.0.iter().take(count) {
                            out.extend_from_slice(&m.to_le_bytes());
                        }
                    } else {
                        let v = call_f64x4(host, ints, fps);
                        for m in v.0.iter().take(count) {
                            out.extend_from_slice(&m.to_le_bytes());
                        }
                    }
                    out
                }
                HostClass::Integer { words } => {
                    let v = call_u64x2(host, ints, fps);
                    let mut out = Vec::with_capacity(words * 8);
                    for w in v.0.iter().take(words) {
                        out.extend_from_slice(&w.to_le_bytes());
                    }
                    out
                }
                // Each eightbyte comes back in one register, and the prototype is
                // whichever pair of registers the classes name. A one-eightbyte
                // aggregate borrows the two-eightbyte prototype and reads only the
                // first: the callee wrote one register, and the second is simply
                // not looked at.
                HostClass::Eightbytes { first, second } => {
                    let mut out = Vec::with_capacity(16);
                    let mut take = |bytes: [u8; 8], keep: bool| {
                        if keep {
                            out.extend_from_slice(&bytes);
                        }
                    };
                    let want_second = second.is_some();
                    match (first, second.unwrap_or(first)) {
                        (Eightbyte::Integer, Eightbyte::Integer) => {
                            let v = call_u64x2(host, ints, fps);
                            take(v.0[0].to_le_bytes(), true);
                            take(v.0[1].to_le_bytes(), want_second);
                        }
                        (Eightbyte::Sse, Eightbyte::Sse) => {
                            let v = call_f64x2(host, ints, fps);
                            take(v.0[0].to_le_bytes(), true);
                            take(v.0[1].to_le_bytes(), want_second);
                        }
                        (Eightbyte::Integer, Eightbyte::Sse) => {
                            let v = call_int_sse(host, ints, fps);
                            take(v.0.to_le_bytes(), true);
                            take(v.1.to_le_bytes(), want_second);
                        }
                        (Eightbyte::Sse, Eightbyte::Integer) => {
                            let v = call_sse_int(host, ints, fps);
                            take(v.0.to_le_bytes(), true);
                            take(v.1.to_le_bytes(), want_second);
                        }
                    }
                    out
                }
                HostClass::Indirect => {
                    let v = call_indirect(host, ints, fps);
                    v.0.to_vec()
                }
            }
        }
    }
}

/// Four doubles in `v0`–`v3`: what AAPCS64 returns a homogeneous float aggregate of up
/// to four `double`s in.
#[repr(C)]
#[derive(Clone, Copy)]
struct F64x4([f64; 4]);

/// As [`F64x4`], for `float` members, which occupy `s0`–`s3`.
#[repr(C)]
#[derive(Clone, Copy)]
struct F32x4([f32; 4]);

/// Two doublewords in `x0`/`x1`: a composite of at most sixteen bytes that is
/// not a homogeneous float aggregate.
#[repr(C)]
#[derive(Clone, Copy)]
struct U64x2([u64; 2]);

/// A buffer the callee fills through `x8`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Indirect([u8; MAX_INDIRECT]);

type F64x4Fn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> F64x4;

/// # Safety
/// As [`call_int`], for a callee whose return AAPCS64 places in `v0`–`v3`.
unsafe fn call_f64x4(
    host: u64,
    ints: &[u64; MAX_INT_ARGS_TOTAL],
    fps: &[f64; MAX_FP_ARGS],
) -> F64x4 {
    let f: F64x4Fn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

type F32x4Fn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> F32x4;

/// # Safety
/// As [`call_int`], for a callee whose return AAPCS64 places in `s0`–`s3`.
unsafe fn call_f32x4(
    host: u64,
    ints: &[u64; MAX_INT_ARGS_TOTAL],
    fps: &[f64; MAX_FP_ARGS],
) -> F32x4 {
    let f: F32x4Fn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

type U64x2Fn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> U64x2;

/// # Safety
/// As [`call_int`], for a callee whose return AAPCS64 places in `x0` and `x1`.
unsafe fn call_u64x2(
    host: u64,
    ints: &[u64; MAX_INT_ARGS_TOTAL],
    fps: &[f64; MAX_FP_ARGS],
) -> U64x2 {
    let f: U64x2Fn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

/// Two SSE eightbytes, in `xmm0` and `xmm1`.
///
/// Sixteen bytes, so SysV returns it in registers - which is the whole reason this
/// exists next to [`F64x4`]: that one is thirty-two and would come back through a
/// hidden pointer the callee was never given.
#[repr(C)]
#[derive(Clone, Copy)]
struct F64x2([f64; 2]);

/// An integer eightbyte then an SSE one: `rax` and `xmm0`.
#[repr(C)]
#[derive(Clone, Copy)]
struct IntSse(u64, f64);

/// An SSE eightbyte then an integer one: `xmm0` and `rax`.
#[repr(C)]
#[derive(Clone, Copy)]
struct SseInt(f64, u64);

type F64x2Fn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> F64x2;

/// # Safety
/// As [`call_int`], for a callee returning two SSE eightbytes.
unsafe fn call_f64x2(
    host: u64,
    ints: &[u64; MAX_INT_ARGS_TOTAL],
    fps: &[f64; MAX_FP_ARGS],
) -> F64x2 {
    let f: F64x2Fn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

type IntSseFn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> IntSse;

/// # Safety
/// As [`call_int`], for a callee returning an integer eightbyte then an SSE one.
unsafe fn call_int_sse(
    host: u64,
    ints: &[u64; MAX_INT_ARGS_TOTAL],
    fps: &[f64; MAX_FP_ARGS],
) -> IntSse {
    let f: IntSseFn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

type SseIntFn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> SseInt;

/// # Safety
/// As [`call_int`], for a callee returning an SSE eightbyte then an integer one.
unsafe fn call_sse_int(
    host: u64,
    ints: &[u64; MAX_INT_ARGS_TOTAL],
    fps: &[f64; MAX_FP_ARGS],
) -> SseInt {
    let f: SseIntFn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}

type IndirectFn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    u64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> Indirect;

/// # Safety
/// As [`call_int`], for a callee whose return AAPCS64 places in memory addressed by `x8`.
unsafe fn call_indirect(
    host: u64,
    ints: &[u64; MAX_INT_ARGS_TOTAL],
    fps: &[f64; MAX_FP_ARGS],
) -> Indirect {
    let f: IndirectFn = unsafe { core::mem::transmute(host as usize as *const ()) };
    unsafe { call_through!(f, ints, fps) }
}
