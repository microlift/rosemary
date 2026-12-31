use crate::guest::{self, Arch, GuestContext, MAX_INT_ARGS};
use microlift::core::abi::StackArgs;
pub use microlift::core::aggregate::Layout;
use microlift::core::aggregate::{ELLIPSIS, Place, Where};

use super::aggregate::Shape;
use super::{AbiError, ArgType, FunctionAbi, GuestMemory, Result};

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
    let ret = abi.types.first().copied().unwrap_or(ArgType::None);
    host::places(abi.types.iter().skip(1).copied(), ret)
}

/// Where the guest's convention puts the arguments and result of a call, for a return
/// shape followed by the parameters'. `None` for a shape it has no rule for here.
pub fn guest_layout(shapes: &[Shape]) -> Option<Layout> {
    match guest::arch() {
        Arch::X86_64 => Some(Layout::sysv_amd64(shapes)),
        // Apple's variant, which packs the arguments it leaves on the stack.
        Arch::Arm64 => Layout::aapcs64(shapes, StackArgs::NATURAL),
    }
}

fn layout_of(symbol: &str, shapes: &[Shape]) -> Result<Layout> {
    guest_layout(shapes).ok_or_else(|| AbiError::Unmarshallable {
        symbol: symbol.to_string(),
        reason: "the guest ABI cannot place its arguments",
    })
}

/// Call `host` with the arguments `ctx` holds, and write the result back.
pub fn call(
    symbol: &str,
    abi: &FunctionAbi,
    host: u64,
    ctx: &mut dyn GuestContext,
    mem: &dyn GuestMemory,
) -> Result<()> {
    call_with(symbol, abi, host, ctx, mem, &super::NoCallbacks)
}

/// [`call`], with a bridge for the arguments [`FunctionAbi::callbacks`] names.
pub fn call_with(
    symbol: &str,
    abi: &FunctionAbi,
    host: u64,
    ctx: &mut dyn GuestContext,
    mem: &dyn GuestMemory,
    callbacks: &dyn super::Callbacks,
) -> Result<()> {
    let convert = ForCallbacks { abi, callbacks };
    if !has_anonymous_arguments(abi) {
        return call_types(symbol, abi.types, host, ctx, mem, &convert);
    }
    let shapes = scalars(abi.types);
    let mut described = shapes.clone();
    described.insert(1 + usize::from(abi.named.unwrap_or_default()), ELLIPSIS);
    let layout = layout_of(symbol, &described)?;
    call_scalars(symbol, &shapes, &layout, host, ctx, mem, &convert)
}

/// Whether the guest passes some arguments of `abi` as only anonymous ones are, so
/// that its types alone do not say where they are.
pub fn has_anonymous_arguments(abi: &FunctionAbi) -> bool {
    abi.named.is_some() && guest::arch() == Arch::Arm64
}

fn scalars(types: &[ArgType]) -> Vec<Shape> {
    types.iter().copied().map(Shape::Scalar).collect()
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
    ctx: &mut dyn GuestContext,
    mem: &dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<()> {
    if let Some(result) = register_call(
        symbol,
        types.iter().copied().map(Some),
        host,
        ctx,
        convert,
        is_interruptible(symbol),
    ) {
        return result;
    }
    let shapes = scalars(types);
    let layout = layout_of(symbol, &shapes)?;
    call_scalars(symbol, &shapes, &layout, host, ctx, mem, convert)
}

fn is_interruptible(symbol: &str) -> bool {
    super::INTERRUPTIBLE.contains(&symbol.trim_start_matches('_'))
}

/// Call `host` with arguments placed by `layout`, none of which are aggregates.
fn call_scalars(
    symbol: &str,
    shapes: &[Shape],
    layout: &Layout,
    host: u64,
    ctx: &mut dyn GuestContext,
    mem: &dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<()> {
    let interruptible = is_interruptible(symbol);
    let returned = perform(
        symbol,
        shapes,
        layout,
        host,
        ctx,
        mem,
        convert,
        interruptible,
    )?;
    write_scalar(ctx, shapes[0].scalar(), returned.scalar, convert);
    Ok(())
}

fn is_fp(ty: ArgType) -> bool {
    matches!(ty, ArgType::SinglePrecisionFp | ArgType::DoublePrecisionFp)
}

/// Narrow the guest's 64-bit register down to the declared argument type, then widen it
/// back the way the host expects to receive it.
///
/// Apple's arm64 ABI makes the *caller* extend arguments narrower than 32 bits, so this
/// is not cosmetic.
pub(crate) fn int_arg(ty: ArgType, raw: u64) -> u64 {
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

/// What the guest should find in its integer result register.
///
/// Either host leaves only the declared width defined there, and Apple's arm64 ABI has
/// the *callee* extend a result narrower than 32 bits.
fn int_ret(ty: ArgType, raw: u64) -> u64 {
    int_arg(ty, raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use microlift::arch::x86_64::context::RegisterContext;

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

/// The bytes the guest left for one aggregate argument.
fn read_aggregate(
    symbol: &str,
    ctx: &dyn GuestContext,
    mem: &dyn GuestMemory,
    place: &Place,
    size: usize,
) -> Result<Vec<u8>> {
    let at = match place {
        Place::Memory { offset, .. } => ctx.stack_args().wrapping_add(*offset),
        Place::Pointer(w) => read_where(symbol, ctx, mem, *w)?,
        Place::Parts { at, width } => {
            let mut buf = Vec::with_capacity(at.len() * width);
            for w in at {
                let word = read_where(symbol, ctx, mem, *w)?;
                buf.extend_from_slice(&word.to_le_bytes()[..*width]);
            }
            buf.truncate(size);
            return Ok(buf);
        }
        Place::Scalar(_) => {
            return Err(AbiError::Unmarshallable {
                symbol: symbol.to_string(),
                reason: "an aggregate placed as a scalar",
            });
        }
    };
    mem.read_bytes(at, size, symbol)
}

fn read_where(
    symbol: &str,
    ctx: &dyn GuestContext,
    mem: &dyn GuestMemory,
    w: Where,
) -> Result<u64> {
    Ok(match w {
        Where::Int(i) => ctx.arg(i),
        Where::Fp(i) => ctx.fp_arg(i),
        Where::IndirectResult => ctx.indirect_result(),
        // A narrower argument leaves the rest of the word to whoever reads it.
        Where::Stack(off) => mem.read_u64(ctx.stack_args().wrapping_add(off), symbol)?,
    })
}

/// The arguments of a call being serviced, for a shim whose signature the guest's
/// convention does not simply put in registers.
pub struct Arguments<'a> {
    symbol: &'a str,
    shapes: Vec<Shape>,
    layout: Layout,
    ctx: &'a dyn GuestContext,
    mem: &'a dyn GuestMemory,
}

impl<'a> Arguments<'a> {
    /// Those of a call to `symbol`, which takes `params`.
    pub fn of(
        symbol: &'a str,
        params: Vec<Shape>,
        ctx: &'a dyn GuestContext,
        mem: &'a dyn GuestMemory,
    ) -> Result<Self> {
        let mut shapes = params;
        shapes.insert(0, Shape::Scalar(ArgType::None));
        let layout = layout_of(symbol, &shapes)?;
        shapes.remove(0);
        Ok(Arguments {
            symbol,
            shapes,
            layout,
            ctx,
            mem,
        })
    }

    /// Argument `n`, a scalar.
    pub fn word(&self, n: usize) -> Result<u64> {
        let Place::Scalar(at) = self.layout.places[n] else {
            panic!("argument {n} of {} is an aggregate", self.symbol);
        };
        read_where(self.symbol, self.ctx, self.mem, at)
    }

    /// The bytes of argument `n`, an aggregate.
    pub fn bytes(&self, n: usize) -> Result<Vec<u8>> {
        let Shape::Struct(agg) = &self.shapes[n] else {
            panic!("argument {n} of {} is a scalar", self.symbol);
        };
        read_aggregate(
            self.symbol,
            self.ctx,
            self.mem,
            &self.layout.places[n],
            agg.size,
        )
    }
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
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<()> {
    let layout = layout_of(symbol, shapes)?;
    call_laid_out(symbol, shapes, &layout, host, ctx, mem, convert, false)
}

// Both ABIs pass these arguments entirely in integer registers.
fn register_call(
    symbol: &str,
    types: impl ExactSizeIterator<Item = Option<ArgType>> + Clone,
    host: u64,
    ctx: &mut dyn GuestContext,
    convert: &dyn Convert,
    interruptible: bool,
) -> Option<Result<()>> {
    let mut types = types;
    let ret = types.next()??;
    let integer = |ty| !is_fp(ty) && !matches!(ty, ArgType::None | ArgType::VariadicList);
    // Conversion can install callbacks. Validate the full signature first.
    if (ret != ArgType::None && !integer(ret))
        || types.len() > ctx.int_arg_count()
        || !types.clone().all(|ty| ty.is_some_and(integer))
    {
        return None;
    }
    let mut args = ctx.int_args();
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

/// Call `host` with every integer argument register, more than most callees read, which
/// either convention lets them ignore.
///
/// # Safety
///
/// `host` takes at most these, and returns a word or nothing.
#[inline]
unsafe fn call_words(host: u64, args: [u64; MAX_INT_ARGS]) -> u64 {
    type RegisterFn = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
    // SAFETY: the caller's.
    unsafe {
        let f: RegisterFn = core::mem::transmute(host as usize as *const ());
        f(
            args[0], args[1], args[2], args[3], args[4], args[5], args[6], args[7],
        )
    }
}

#[inline]
fn invoke_registers(
    host: u64,
    ctx: &mut dyn GuestContext,
    args: [u64; MAX_INT_ARGS],
    ret: ArgType,
    convert: &(impl Convert + ?Sized),
    interruptible: bool,
) {
    // SAFETY: as for call_int, with no overflow or floating-point arguments, and the
    // signature was checked before converting them.
    let call = || unsafe { call_words(host, args) };
    let raw = if interruptible {
        crate::siginfo::during_host_call(call)
    } else {
        call()
    };
    if ret != ArgType::None {
        ctx.set_ret(int_ret(ret, convert.result(raw)));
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
        ctx: &mut dyn GuestContext,
        convert: &impl Convert,
    ) -> Result<()> {
        let receiver = convert.argument(symbol, 0, ctx.arg(0))?;
        let state = crate::thread::current();
        self.call_resolved(state, host, receiver, ctx, |raw| convert.result(raw));
        Ok(())
    }

    /// Call `host` with a `receiver` already converted, and what `result` makes of its
    /// answer.
    #[inline]
    pub(crate) fn call_resolved<G: GuestContext + ?Sized>(
        self,
        state: Option<&crate::thread::ThreadState>,
        host: u64,
        receiver: u64,
        ctx: &mut G,
        result: impl FnOnce(u64) -> u64,
    ) {
        // Every word method has its arguments in registers on both sides.
        let mut args = ctx.int_args();
        args[0] = receiver;
        // One at a time: `fill` calls `memset`.
        for (n, arg) in args.iter_mut().enumerate() {
            *arg = if n < self.arity { *arg } else { 0 };
        }
        // SAFETY: the method's encoding was checked to take and return words.
        let call = || unsafe { call_words(host, args) };
        let raw = crate::siginfo::during_host_call_on(state, call);
        if self.ret != ArgType::None {
            ctx.set_ret(int_ret(self.ret, result(raw)));
        }
    }
}

/// [`call_shapes`], with `layout` already worked out - by [`Layout::of`], from
/// these same `shapes`.
#[expect(clippy::too_many_arguments)]
pub fn call_laid_out(
    symbol: &str,
    shapes: &[Shape],
    layout: &Layout,
    host: u64,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    convert: &dyn Convert,
    interruptible: bool,
) -> Result<()> {
    if let Some(result) = register_call(
        symbol,
        shapes.iter().map(Shape::scalar),
        host,
        ctx,
        convert,
        interruptible,
    ) {
        return result;
    }
    let returned = perform(
        symbol,
        shapes,
        layout,
        host,
        ctx,
        &*mem,
        convert,
        interruptible,
    )?;
    match shapes.first() {
        Some(Shape::Struct(agg)) => {
            // The buffer a host returns into is larger than most aggregates.
            let bytes = &returned.bytes[..agg.size.min(returned.bytes.len())];
            write_aggregate(ctx, mem, symbol, &layout.result, bytes)
        }
        ret => {
            write_scalar(ctx, ret.and_then(Shape::scalar), returned.scalar, convert);
            Ok(())
        }
    }
}

/// What a host function returned: the bytes of an aggregate, or the bits of a scalar.
struct Returned {
    bytes: Vec<u8>,
    scalar: u64,
}

/// Move the arguments across and make the call. Nothing in the guest has changed if this
/// fails.
#[expect(clippy::too_many_arguments)]
fn perform(
    symbol: &str,
    shapes: &[Shape],
    layout: &Layout,
    host: u64,
    ctx: &dyn GuestContext,
    mem: &dyn GuestMemory,
    convert: &dyn Convert,
    interruptible: bool,
) -> Result<Returned> {
    let unmarshallable = |reason: &'static str| AbiError::Unmarshallable {
        symbol: symbol.to_string(),
        reason,
    };
    // Classified before anything is read, so an unsupported return costs a
    // diagnostic rather than a half-made call.
    let (scalar, class) = match shapes.first() {
        Some(Shape::Struct(agg)) if agg.size > MAX_INDIRECT => {
            return Err(unmarshallable(
                "an aggregate return larger than this runtime buffers",
            ));
        }
        Some(Shape::Struct(agg)) => (None, Some(agg.host_class().map_err(unmarshallable)?)),
        Some(Shape::Scalar(ty)) => (Some(*ty), None),
        None => (Some(ArgType::None), None),
    };
    let arguments = host::gather_args(symbol, shapes, &layout.places, ctx, mem, convert)?;
    let ready = arguments.ready(symbol, scalar.is_some_and(|ty| !is_fp(ty)))?;

    // SAFETY: `host` is a native C function - a `dlsym` result or an Objective-C `IMP`
    // the host runtime owns - of the shapes its declaration or type encoding gives.
    let call = || unsafe {
        match class {
            Some(class) => Returned {
                bytes: ready.aggregate(host, class),
                scalar: 0,
            },
            None => Returned {
                bytes: Vec::new(),
                scalar: ready.scalar(host, scalar.unwrap_or(ArgType::None)),
            },
        }
    };
    Ok(match interruptible {
        true => crate::siginfo::during_host_call(call),
        false => call(),
    })
}

/// Put a scalar result where the guest looks for it.
fn write_scalar(ctx: &mut dyn GuestContext, ty: Option<ArgType>, raw: u64, convert: &dyn Convert) {
    match ty {
        None | Some(ArgType::None) => {}
        // Only the low 32 bits of the register are defined for a float return;
        // zeroing the rest is the tidier of two legal answers.
        Some(ArgType::SinglePrecisionFp) => ctx.set_fp_ret(raw & u64::from(u32::MAX)),
        Some(ArgType::DoublePrecisionFp) => ctx.set_fp_ret(raw),
        Some(ty) => ctx.set_ret(int_ret(ty, convert.result(raw))),
    }
}

/// Put an aggregate result where the *guest's* convention says it goes.
fn write_aggregate(
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    symbol: &str,
    place: &Place,
    bytes: &[u8],
) -> Result<()> {
    match place {
        Place::Parts { at, width } => {
            for (i, w) in at.iter().enumerate() {
                let word = leaf_bits(bytes, i * width, *width);
                match w {
                    Where::Int(n) => ctx.set_result(*n, word),
                    Where::Fp(n) => ctx.set_vector(*n, [word, 0]),
                    Where::Stack(_) | Where::IndirectResult => unreachable!("a result register"),
                }
            }
            Ok(())
        }
        // The hidden buffer the guest allocated.
        Place::Pointer(w) => {
            let dest = read_where(symbol, ctx, mem, *w)?;
            mem.write_bytes(dest, bytes, symbol)?;
            // SysV has the address returned; AAPCS64 leaves the register undefined.
            ctx.set_ret(dest);
            Ok(())
        }
        Place::Scalar(_) | Place::Memory { .. } => unreachable!("an aggregate's result"),
    }
}
