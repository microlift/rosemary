use iced_x86::Register;

use microlift::arch::x86_64::abi::x86_reg;
use microlift::arch::x86_64::context::RegisterContext;
use microlift::core::abi::{ArgLocation, GuestReg};

use super::aggregate::{Eightbyte, GuestClass, Shape};
use super::{AbiError, ArgType, FunctionAbi, GuestMemory, Result, guest_call_abi_ref};

#[cfg(not(windows))]
#[path = "marshal/classes.rs"]
mod host;
#[cfg(windows)]
#[path = "marshal/positions.rs"]
mod host;

/// Whether [`call`] can express this signature at all.
pub fn is_marshallable(abi: &FunctionAbi) -> bool {
    if abi.variadic {
        return false;
    }
    let Some(placed) = guest_call_abi_ref().place_args(abi.types) else {
        return false;
    };
    let ret = abi.types.first().copied().unwrap_or(ArgType::None);
    host::places(placed.iter().map(|(ty, _)| *ty), ret)
}

/// Call `host` with the arguments `ctx` holds, and write the result back.
pub fn call(
    symbol: &str,
    abi: &FunctionAbi,
    host: u64,
    ctx: &mut RegisterContext,
    mem: &dyn GuestMemory,
) -> Result<()> {
    call_with(symbol, abi, host, ctx, mem, &super::NoCallbacks)
}

/// [`call`], with a bridge for the arguments [`FunctionAbi::callbacks`] names.
pub fn call_with(
    symbol: &str,
    abi: &FunctionAbi,
    host: u64,
    ctx: &mut RegisterContext,
    mem: &dyn GuestMemory,
    callbacks: &dyn super::Callbacks,
) -> Result<()> {
    call_types(
        symbol,
        abi.types,
        host,
        ctx,
        mem,
        &ForCallbacks { abi, callbacks },
    )
}

/// What a value means on the other side of the seam.
///
/// By index rather than by value, because *which* arguments are special is stated by a
/// signature and cannot be recovered from the bits.
pub trait Convert {
    /// The value the host should receive for parameter `index`.
    fn argument(&self, symbol: &str, index: usize, raw: u64) -> Result<u64>;

    /// The value the guest should receive back from an integer or pointer return.
    fn result(&self, raw: u64) -> u64 {
        raw
    }
}

/// Every argument crosses unchanged. The common case, and the marshaller's own
/// tests.
pub struct Verbatim;

impl Convert for Verbatim {
    fn argument(&self, _symbol: &str, _index: usize, raw: u64) -> Result<u64> {
        Ok(raw)
    }
}

/// [`Convert`] for the parameters [`FunctionAbi::callbacks`] names.
struct ForCallbacks<'a> {
    abi: &'a FunctionAbi,
    callbacks: &'a dyn super::Callbacks,
}

impl Convert for ForCallbacks<'_> {
    fn argument(&self, symbol: &str, index: usize, raw: u64) -> Result<u64> {
        if self.abi.callbacks.contains(&(index as u8)) {
            self.callbacks.substitute(symbol, raw)
        } else {
            Ok(raw)
        }
    }
}

/// [`call_with`], for a signature that is not in the table.
pub fn call_types(
    symbol: &str,
    types: &[ArgType],
    host: u64,
    ctx: &mut RegisterContext,
    mem: &dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<()> {
    let interruptible = super::INTERRUPTIBLE.contains(&symbol.strip_prefix('_').unwrap_or(symbol));
    if let Some(result) = register_call(
        symbol,
        types.iter().copied().map(Some),
        host,
        ctx,
        convert,
        interruptible,
    ) {
        return result;
    }
    let guest = guest_call_abi_ref();
    let placed = guest
        .place_args(types)
        .ok_or_else(|| AbiError::Unmarshallable {
            symbol: symbol.to_string(),
            reason: "the guest ABI cannot place its arguments",
        })?;

    // Collected first, so a memory failure on the last stack argument still
    // leaves the guest context untouched.
    let mut arguments = host::Arguments::new();
    for (index, (ty, loc)) in placed.iter().enumerate() {
        // A pointer that means something different on the far side - a guest
        // function address the host would call as arm64, or a guest class the
        // host runtime has never realized.
        let raw = convert.argument(symbol, index, read_location(symbol, ctx, mem, *loc)?)?;
        arguments.push(symbol, *ty, raw)?;
    }

    let ret = types.first().copied().unwrap_or(ArgType::None);
    // Chosen after every argument is read and before anything is called, so a
    // signature whose tail no prototype places costs a named refusal with the
    // guest context untouched.
    let ready = arguments.ready(symbol, !is_fp(ret))?;
    // SAFETY: `host` is a host function address a `SymbolProvider` resolved via
    // `dlsym`, i.e. a real native C function, of the types the table declares.
    let call = || unsafe { ready.scalar(host, ret) };
    let raw = if interruptible {
        crate::siginfo::during_host_call(call)
    } else {
        call()
    };
    match ret {
        // Only the low 32 bits of xmm0 are architecturally defined for a
        // float return; zeroing the rest is the tidier of two legal answers.
        ArgType::SinglePrecisionFp => ctx.xmm[0] = [raw & u64::from(u32::MAX), 0],
        ArgType::DoublePrecisionFp => ctx.xmm[0] = [raw, 0],
        ArgType::None => {}
        _ => ctx.rax = int_ret(ret, convert.result(raw)),
    }
    Ok(())
}

fn is_fp(ty: ArgType) -> bool {
    matches!(ty, ArgType::SinglePrecisionFp | ArgType::DoublePrecisionFp)
}

/// The raw 64 bits the guest left at `loc`.
fn read_location(
    symbol: &str,
    ctx: &RegisterContext,
    mem: &dyn GuestMemory,
    loc: ArgLocation,
) -> Result<u64> {
    match loc {
        ArgLocation::IntReg(reg) => int_reg(symbol, ctx, reg),
        ArgLocation::FpReg(i) => {
            ctx.xmm
                .get(usize::from(i))
                .map(|x| x[0])
                .ok_or_else(|| AbiError::Unmarshallable {
                    symbol: symbol.to_string(),
                    reason: "vector argument register out of range",
                })
        }
        // See the module note: `rsp` is the pre-`CALL` value at an import exit,
        // which is the base these offsets are measured from.
        ArgLocation::Stack(off) => mem.read_u64(
            ctx.rsp
                .wrapping_add(stack_base())
                .wrapping_add(u64::from(off)),
            symbol,
        ),
    }
}

/// Where the guest's outgoing stack arguments begin, relative to `rsp`.
///
/// Reading the wrong one does not fault.
fn stack_base() -> u64 {
    match crate::thread::current() {
        Some(state) if state.entered_by_jump() => 8,
        _ => 0,
    }
}

/// Resolve a [`GuestReg`] to the field of the context that holds it.
///
/// A `GuestReg` payload *is* an `iced_x86::Register` discriminant, so this goes
/// through microlift's own accessor rather than matching raw numbers - the
/// numbering is iced's to change.
fn int_reg(symbol: &str, ctx: &RegisterContext, reg: GuestReg) -> Result<u64> {
    let unsupported = || AbiError::Unmarshallable {
        symbol: symbol.to_string(),
        reason: "argument in a register the context does not model",
    };
    let reg = x86_reg(reg).map_err(|_| unsupported())?;
    Ok(match reg {
        Register::RAX => ctx.rax,
        Register::RCX => ctx.rcx,
        Register::RDX => ctx.rdx,
        Register::RBX => ctx.rbx,
        Register::RSP => ctx.rsp,
        Register::RBP => ctx.rbp,
        Register::RSI => ctx.rsi,
        Register::RDI => ctx.rdi,
        Register::R8 => ctx.r8,
        Register::R9 => ctx.r9,
        Register::R10 => ctx.r10,
        Register::R11 => ctx.r11,
        Register::R12 => ctx.r12,
        Register::R13 => ctx.r13,
        Register::R14 => ctx.r14,
        Register::R15 => ctx.r15,
        _ => return Err(unsupported()),
    })
}

/// Narrow the guest's 64-bit register down to the declared argument type, then widen it
/// back the way the host expects to receive it.
///
/// Apple's arm64 ABI makes the *caller* extend arguments narrower than 32 bits, so this
/// is not cosmetic.
fn int_arg(ty: ArgType, raw: u64) -> u64 {
    match ty {
        ArgType::SignedByte => raw as u8 as i8 as i64 as u64,
        ArgType::UnsignedByte => u64::from(raw as u8),
        ArgType::SignedHalfword => raw as u16 as i16 as i64 as u64,
        ArgType::UnsignedHalfword => u64::from(raw as u16),
        ArgType::SignedWord => raw as u32 as i32 as i64 as u64,
        ArgType::UnsignedWord => u64::from(raw as u32),
        _ => raw,
    }
}

/// The bits to put in `v_n` for a floating-point argument. See the module note
/// on why `f32` is a bit-pattern move and not a cast.
fn fp_arg(ty: ArgType, raw: u64) -> f64 {
    match ty {
        ArgType::SinglePrecisionFp => f64::from_bits(u64::from(raw as u32)),
        _ => f64::from_bits(raw),
    }
}

/// What the guest should find in `rax`.
///
/// x86-64 leaves only the declared width defined (a function returning `int` defines
/// `eax`), and the host leaves only the declared width defined in `x0`.
fn int_ret(ty: ArgType, raw: u64) -> u64 {
    int_arg(ty, raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_integer_arguments_are_extended_by_signedness() {
        assert_eq!(
            int_arg(ArgType::SignedByte, 0xffff_ffff_ffff_ff80),
            u64::MAX - 127
        );
        assert_eq!(int_arg(ArgType::UnsignedByte, 0xdead_beef_0000_0080), 0x80);
        assert_eq!(
            int_arg(ArgType::SignedWord, 0x1234_5678_ffff_fffe),
            u64::MAX - 1
        );
        assert_eq!(
            int_arg(ArgType::UnsignedWord, 0x1234_5678_ffff_fffe),
            0xffff_fffe
        );
        assert_eq!(
            int_arg(ArgType::Pointer, 0x1234_5678_9abc_def0),
            0x1234_5678_9abc_def0
        );
    }

    #[test]
    fn register_calls_extend_arguments_and_narrow_the_result() {
        extern "C" fn combine(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> u64 {
            if [a, b, c, d, e, f] == [u64::MAX, 2, 3, 4, 5, 6] {
                0x1ff
            } else {
                0
            }
        }
        let mut ctx = RegisterContext::new();
        [ctx.rdi, ctx.rsi, ctx.rdx, ctx.rcx, ctx.r8, ctx.r9] = [255, 258, 3, 4, 5, 6];
        let mut types = [Some(ArgType::UnsignedByte); 7];
        types[1] = Some(ArgType::SignedByte);
        register_call(
            "combine",
            types.into_iter(),
            combine as *const () as u64,
            &mut ctx,
            &Verbatim,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ctx.rax, 255);
    }

    #[test]
    fn word_methods_convert_the_receiver_and_result() {
        struct Remap;
        impl Convert for Remap {
            fn argument(&self, _: &str, index: usize, raw: u64) -> Result<u64> {
                assert_eq!(index, 0);
                Ok(raw + 1)
            }

            fn result(&self, raw: u64) -> u64 {
                raw + 2
            }
        }
        extern "C" fn method(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> u64 {
            u64::from([a, b, c, d, e, f] == [2, 3, 4, 5, 0, 0])
        }
        let mut ctx = RegisterContext::new();
        [ctx.rdi, ctx.rsi, ctx.rdx, ctx.rcx, ctx.r8, ctx.r9] = [1, 3, 4, 5, 6, 7];
        let shapes = [ArgType::Pointer; 5].map(Shape::Scalar);
        WordMethod::new(&shapes)
            .unwrap()
            .call("method", method as *const () as u64, &mut ctx, &Remap)
            .unwrap();
        assert_eq!(ctx.rax, 3);
    }

    #[test]
    fn a_float_argument_moves_bits_rather_than_widening_the_value() {
        // The callee reads `s_n`, the low half of the register.
        let bits = 1.5f32.to_bits();
        let passed = fp_arg(ArgType::SinglePrecisionFp, u64::from(bits));
        assert_eq!(passed.to_bits() as u32, bits);
        assert_ne!(passed.to_bits(), (1.5f64).to_bits());
    }
}

// Aggregates

/// The most bytes an indirectly-returned aggregate may occupy.
const MAX_INDIRECT: usize = 256;

pub use microlift::core::aggregate::Layout;
use microlift::core::aggregate::{Place, Where};

/// The bytes the guest left for one aggregate argument.
fn read_aggregate(
    symbol: &str,
    ctx: &RegisterContext,
    mem: &dyn GuestMemory,
    place: &Place,
    size: usize,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; size.next_multiple_of(8)];
    match place {
        Place::Memory { offset, .. } => {
            let at = ctx.rsp.wrapping_add(stack_base()).wrapping_add(*offset);
            mem.read(at, &mut buf[..size])
                .map_err(|_| AbiError::Memory {
                    symbol: symbol.to_string(),
                    addr: at,
                })?;
        }
        Place::Parts(parts) => {
            for (i, w) in parts.iter().enumerate() {
                let word = read_where(symbol, ctx, mem, *w)?;
                buf[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
            }
        }
        Place::Scalar(_) => {
            return Err(AbiError::Unmarshallable {
                symbol: symbol.to_string(),
                reason: "an aggregate placed as a scalar",
            });
        }
    }
    buf.truncate(size);
    Ok(buf)
}

fn read_where(symbol: &str, ctx: &RegisterContext, mem: &dyn GuestMemory, w: Where) -> Result<u64> {
    Ok(match w {
        Where::Int(i) => [ctx.rdi, ctx.rsi, ctx.rdx, ctx.rcx, ctx.r8, ctx.r9][i],
        Where::Sse(i) => ctx.xmm[i][0],
        Where::Stack(off) => {
            mem.read_u64(ctx.rsp.wrapping_add(stack_base()).wrapping_add(off), symbol)?
        }
    })
}

/// Read `width` bytes at `offset` as the scalar `ty`, zero-padded.
fn leaf_bits(buf: &[u8], offset: usize, width: usize) -> u64 {
    let mut word = [0u8; 8];
    let end = (offset + width).min(buf.len());
    if offset < end {
        word[..end - offset].copy_from_slice(&buf[offset..end]);
    }
    u64::from_le_bytes(word)
}

/// Call `host` with a signature that may contain aggregates.
pub fn call_shapes(
    symbol: &str,
    shapes: &[Shape],
    host: u64,
    ctx: &mut RegisterContext,
    mem: &mut dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<()> {
    call_laid_out(symbol, shapes, &Layout::of(shapes), host, ctx, mem, convert)
}

// Both ABIs pass these arguments entirely in integer registers.
fn register_call(
    symbol: &str,
    types: impl ExactSizeIterator<Item = Option<ArgType>> + Clone,
    host: u64,
    ctx: &mut RegisterContext,
    convert: &dyn Convert,
    interruptible: bool,
) -> Option<Result<()>> {
    let mut types = types;
    let ret = types.next()??;
    let regs = [ctx.rdi, ctx.rsi, ctx.rdx, ctx.rcx, ctx.r8, ctx.r9];
    let integer = |ty| !is_fp(ty) && !matches!(ty, ArgType::None | ArgType::VariadicList);
    // Conversion can install callbacks. Validate the full signature first.
    if (ret != ArgType::None && !integer(ret))
        || types.len() > regs.len()
        || !types.clone().all(|ty| ty.is_some_and(integer))
    {
        return None;
    }
    let mut args = regs;
    args[types.len()..].fill(0);
    for (index, ty) in types.flatten().enumerate() {
        let raw = match convert.argument(symbol, index, args[index]) {
            Ok(raw) => raw,
            Err(err) => return Some(Err(err)),
        };
        args[index] = int_arg(ty, raw);
    }
    invoke_registers(host, ctx, args, ret, convert, interruptible);
    Some(Ok(()))
}

#[inline]
fn invoke_registers(
    host: u64,
    ctx: &mut RegisterContext,
    args: [u64; 6],
    ret: ArgType,
    convert: &(impl Convert + ?Sized),
    interruptible: bool,
) {
    type RegisterFn = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64) -> u64;
    // SAFETY: as for call_int, with no overflow or floating-point arguments.
    let f: RegisterFn = unsafe { core::mem::transmute(host as usize as *const ()) };
    // SAFETY: the signature was checked before converting the arguments.
    let call = || unsafe { f(args[0], args[1], args[2], args[3], args[4], args[5]) };
    let raw = if interruptible {
        crate::siginfo::during_host_call(call)
    } else {
        call()
    };
    if ret != ArgType::None {
        ctx.rax = int_ret(ret, convert.result(raw));
    }
}

/// A fixed method whose explicit parameters are ordinary machine words.
#[derive(Clone, Copy)]
pub(crate) struct WordMethod {
    ret: ArgType,
    arity: usize,
}

impl WordMethod {
    pub(crate) fn new(shapes: &[Shape]) -> Option<Self> {
        use ArgType::{Pointer, SignedDoubleword, UnsignedDoubleword};
        let [
            Shape::Scalar(ret),
            Shape::Scalar(Pointer),
            Shape::Scalar(Pointer),
            tail @ ..,
        ] = shapes
        else {
            return None;
        };
        if is_fp(*ret)
            || *ret == ArgType::VariadicList
            || tail.len() > 4
            || !tail.iter().all(|s| {
                matches!(
                    s,
                    Shape::Scalar(Pointer | SignedDoubleword | UnsignedDoubleword)
                )
            })
        {
            return None;
        }
        Some(Self {
            ret: *ret,
            arity: shapes.len() - 1,
        })
    }

    #[inline]
    pub(crate) fn call(
        self,
        symbol: &str,
        host: u64,
        ctx: &mut RegisterContext,
        convert: &impl Convert,
    ) -> Result<()> {
        let receiver = convert.argument(symbol, 0, ctx.rdi)?;
        let mut args = [receiver, ctx.rsi, 0, 0, 0, 0];
        for (i, value) in [ctx.rdx, ctx.rcx, ctx.r8, ctx.r9].into_iter().enumerate() {
            if i + 2 < self.arity {
                args[i + 2] = value;
            }
        }
        invoke_registers(host, ctx, args, self.ret, convert, false);
        Ok(())
    }
}

/// [`call_shapes`], with `layout` already worked out - by [`Layout::of`], from
/// these same `shapes`.
pub fn call_laid_out(
    symbol: &str,
    shapes: &[Shape],
    layout: &Layout,
    host: u64,
    ctx: &mut RegisterContext,
    mem: &mut dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<()> {
    if let Some(result) = register_call(
        symbol,
        shapes.iter().map(Shape::scalar),
        host,
        ctx,
        convert,
        false,
    ) {
        return result;
    }
    static VOID: Shape = Shape::Scalar(ArgType::None);
    let unmarshallable = |reason: &'static str| AbiError::Unmarshallable {
        symbol: symbol.to_string(),
        reason,
    };
    // Borrowed, not cloned: an aggregate return owns its leaves.
    let ret = shapes.first().unwrap_or(&VOID);
    // Classified before anything is read, so an unsupported return costs a
    // diagnostic rather than a half-made call.
    let ret_host = match ret {
        Shape::Scalar(_) => None,
        Shape::Struct(agg) => {
            if agg.size > MAX_INDIRECT {
                return Err(unmarshallable(
                    "an aggregate return larger than this runtime buffers",
                ));
            }
            Some(agg.host_class().map_err(unmarshallable)?)
        }
    };

    let Layout { places, sret } = layout;
    let sret = *sret;

    let arguments = host::gather_args(symbol, shapes, places, sret.is_some(), ctx, &*mem, convert)?;
    let scalar = ret.scalar();
    let call = arguments.ready(symbol, scalar.is_some_and(|t| !is_fp(t)))?;

    // Everything that can fail has failed by here.
    // SAFETY: `host` is a native C function - a `dlsym` result or an Objective-C `IMP`
    // the host runtime owns - and both classes come of the callee's own type encoding.
    let (out, scalar_ret) = unsafe {
        match ret_host {
            Some(class) => (call.aggregate(host, class), 0),
            None => (
                Vec::new(),
                call.scalar(host, scalar.unwrap_or(ArgType::None)),
            ),
        }
    };
    write_return(ctx, mem, symbol, ret, sret, &out, scalar_ret, convert)
}

/// Put the result where the *guest's* convention says it goes.
#[expect(clippy::too_many_arguments)]
fn write_return(
    ctx: &mut RegisterContext,
    mem: &mut dyn GuestMemory,
    symbol: &str,
    ret: &Shape,
    sret: Option<Where>,
    bytes: &[u8],
    scalar: u64,
    convert: &dyn Convert,
) -> Result<()> {
    let agg = match ret {
        Shape::Scalar(ArgType::SinglePrecisionFp) => {
            ctx.xmm[0] = [scalar & 0xffff_ffff, 0];
            return Ok(());
        }
        Shape::Scalar(ArgType::DoublePrecisionFp) => {
            ctx.xmm[0] = [scalar, 0];
            return Ok(());
        }
        Shape::Scalar(ArgType::None) => return Ok(()),
        Shape::Scalar(ty) => {
            ctx.rax = int_ret(*ty, convert.result(scalar));
            return Ok(());
        }
        Shape::Struct(agg) => agg,
    };

    match agg.guest_class() {
        // The hidden buffer the guest allocated, whose address it passed in the
        // first integer register and expects back in `rax`.
        GuestClass::Memory => {
            let Some(w) = sret else {
                return Err(AbiError::Unmarshallable {
                    symbol: symbol.to_string(),
                    reason: "a memory-class return with no buffer register",
                });
            };
            let dest = read_where(symbol, ctx, mem, w)?;
            let n = bytes.len().min(agg.size);
            mem.write(dest, &bytes[..n]).map_err(|_| AbiError::Memory {
                symbol: symbol.to_string(),
                addr: dest,
            })?;
            ctx.rax = dest;
        }
        GuestClass::Registers(classes) => {
            let (mut n_int, mut n_sse) = (0usize, 0usize);
            for (i, class) in classes.iter().enumerate() {
                let word = leaf_bits(bytes, i * 8, 8);
                match class {
                    Eightbyte::Integer => {
                        match n_int {
                            0 => ctx.rax = word,
                            _ => ctx.rdx = word,
                        }
                        n_int += 1;
                    }
                    Eightbyte::Sse => {
                        ctx.xmm[n_sse] = [word, 0];
                        n_sse += 1;
                    }
                }
            }
        }
    }
    Ok(())
}
