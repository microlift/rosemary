//! Flags carried across links as the operation that produced them, not as values.
//!
//! Computing six flags at every exit cost more than the rest of a link. Under a pinned
//! ABI holding [`pin::LAZY_FLAGS`](crate::arch::x86_64::pin::LAZY_FLAGS), the last flag
//! writer instead leaves three values in SSA variables that become pinned slots:
//!
//! - `kc`: CF in bits 0-7, the operation in bits 8-15, and in bits 16-23 the shift that
//!   puts an operand's sign bit at bit 63 (`64 - width`).
//! - `a`, `b`: an `ADD`/`SUB`'s operands, zero-extended; or, for [`Op::Explicit`], the
//!   PF source, AF source, ZF, SF and OF bytes of `a`, lowest first.
//!
//! In-region readers keep using the ordinary flag variables; the entry defines them by
//! [`decode`], which Cranelift deletes when nothing reads them first. The context only
//! ever holds decoded flags: the thunk and [`publish_unplaced_pinned`] write them.
//!
//! [`publish_unplaced_pinned`]: crate::core::GuestArch::publish_unplaced_pinned

use crate::arch::x86_64::Lifter;
use crate::arch::x86_64::regs::{RegisterState, X86Flag};
use cranelift::prelude::*;
use cranelift_codegen::ir::MemFlagsData;

/// The operation in `kc` bits 8-15.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    Explicit = 0,
    Add = 1,
    Sub = 2,
}

const OP_SHIFT: i64 = 8;
const SIGN_SHIFT_SHIFT: i64 = 16;
const BYTE: i64 = 0xFF;

/// The flags `kc`/`a` encode besides DF, in [`decode`]'s output order.
pub const ENCODED: [X86Flag; 6] = [
    X86Flag::Carry,
    X86Flag::Parity,
    X86Flag::Auxiliary,
    X86Flag::Zero,
    X86Flag::Sign,
    X86Flag::Overflow,
];

/// The SSA variables behind the three pinned slots.
#[derive(Debug, Clone, Copy)]
pub struct LazyFlagVars {
    pub kc: Variable,
    pub a: Variable,
    pub b: Variable,
}

impl LazyFlagVars {
    pub fn declare(builder: &mut FunctionBuilder) -> Self {
        Self {
            kc: builder.declare_var(types::I64),
            a: builder.declare_var(types::I64),
            b: builder.declare_var(types::I64),
        }
    }
}

fn widen(builder: &mut FunctionBuilder, value: Value) -> Value {
    match builder.func.dfg.value_type(value) {
        types::I64 => value,
        _ => builder.ins().uextend(types::I64, value),
    }
}

fn byte(builder: &mut FunctionBuilder, value: Value, index: i64) -> Value {
    let shifted = builder.ins().ushr_imm_u(value, 8 * index);
    builder.ins().ireduce(types::I8, shifted)
}

/// `kc` for `op` at `size` bytes, with `cf` (an `I8`) in its low byte.
fn kc(builder: &mut FunctionBuilder, cf: Value, op: Op, size: usize) -> Value {
    let sign_shift = 64 - 8 * size as i64;
    let cf = widen(builder, cf);
    let tag = ((op as i64) << OP_SHIFT) | (sign_shift << SIGN_SHIFT_SHIFT);
    builder.ins().bor_imm_u(cf, tag)
}

/// `(kc, a, b)` holding `flags` (in [`ENCODED`] order) as they are.
pub fn explicit(builder: &mut FunctionBuilder, flags: [Value; 6]) -> (Value, Value, Value) {
    let [cf, rest @ ..] = flags;
    let mut a = builder.ins().iconst(types::I64, 0);
    for (i, flag) in rest.into_iter().enumerate() {
        let wide = widen(builder, flag);
        let placed = builder.ins().ishl_imm_u(wide, 8 * i as i64);
        a = builder.ins().bor(a, placed);
    }
    let kc = kc(builder, cf, Op::Explicit, 8);
    let b = builder.ins().iconst(types::I64, 0);
    (kc, a, b)
}

/// The flags `(kc, a, b)` encode, in [`ENCODED`] order, each an `I8` in the form the flag
/// variables hold (PF and AF as sources).
pub fn decode(builder: &mut FunctionBuilder, kc: Value, a: Value, b: Value) -> [Value; 6] {
    let cf = builder.ins().ireduce(types::I8, kc);
    let op = builder.ins().ushr_imm_u(kc, OP_SHIFT);
    let op = builder.ins().band_imm_u(op, BYTE);
    let sign_shift = builder.ins().ushr_imm_u(kc, SIGN_SHIFT_SHIFT);
    let sign_shift = builder.ins().band_imm_u(sign_shift, BYTE);
    let is_explicit = builder.ins().icmp_imm_u(IntCC::Equal, op, Op::Explicit as i64);
    let is_sub = builder.ins().icmp_imm_u(IntCC::Equal, op, Op::Sub as i64);

    // Operands and result with the sign bit at bit 63, so one formula fits every width.
    let a_top = builder.ins().ishl(a, sign_shift);
    let b_top = builder.ins().ishl(b, sign_shift);
    let sum = builder.ins().iadd(a_top, b_top);
    let difference = builder.ins().isub(a_top, b_top);
    let res_top = builder.ins().select(is_sub, difference, sum);
    let res = builder.ins().ushr(res_top, sign_shift);

    let pf = builder.ins().ireduce(types::I8, res);
    let a_xor_b = builder.ins().bxor(a, b);
    let af = builder.ins().bxor(a_xor_b, res);
    let af = builder.ins().ireduce(types::I8, af);
    let zf = builder.ins().icmp_imm_s(IntCC::Equal, res_top, 0);
    let sf = builder.ins().icmp_imm_s(IntCC::SignedLessThan, res_top, 0);
    let a_res = builder.ins().bxor(a_top, res_top);
    let b_res = builder.ins().bxor(b_top, res_top);
    let a_b = builder.ins().bxor(a_top, b_top);
    let add_overflow = builder.ins().band(a_res, b_res);
    let sub_overflow = builder.ins().band(a_b, a_res);
    let overflow = builder.ins().select(is_sub, sub_overflow, add_overflow);
    let of = builder.ins().icmp_imm_s(IntCC::SignedLessThan, overflow, 0);

    let mut out = [cf, pf, af, zf, sf, of];
    for (i, computed) in out.iter_mut().enumerate().skip(1) {
        let stored = byte(builder, a, i as i64 - 1);
        *computed = builder.ins().select(is_explicit, stored, *computed);
    }
    out
}

/// Context field of each [`ENCODED`] flag.
fn offsets() -> [i32; 6] {
    ENCODED.map(|flag| RegisterState::get_flag_offset(flag).expect("every encoded flag has a field"))
}

/// The thunk's half on entry: one slot built from the context's decoded flags.
pub fn load_slot(
    builder: &mut FunctionBuilder,
    ctx_ptr: Value,
    flags: MemFlagsData,
    slot: usize,
) -> Value {
    let loaded = offsets().map(|offset| builder.ins().load(types::I8, flags, ctx_ptr, offset));
    let (kc, a, b) = explicit(builder, loaded);
    [kc, a, b][slot]
}

/// The thunk's half on exit: decode `(kc, a, b)` into the context.
pub fn store(builder: &mut FunctionBuilder, ctx_ptr: Value, flags: MemFlagsData, slots: [Value; 3]) {
    let [kc, a, b] = slots;
    let decoded = decode(builder, kc, a, b);
    for (value, offset) in decoded.into_iter().zip(offsets()) {
        builder.ins().store(flags, value, ctx_ptr, offset);
    }
}

/// What a flag writer leaves for [`Lifter::settle_lazy_flags`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Unsettled {
    #[default]
    None,
    /// Only CF changed since the encoding was last right.
    Carry,
    /// A flag other than CF changed outside an encodable operation.
    All,
}

impl<'a> Lifter<'a> {
    pub(crate) fn lazy_flags(&self) -> Option<LazyFlagVars> {
        self.state.lazy_flags
    }

    /// A flag variable was written; the encoding is stale until a writer records its
    /// operation or [`Self::settle_lazy_flags`] runs.
    pub(crate) fn note_flag_write(&mut self, flag: X86Flag) {
        if self.state.lazy_flags.is_none() {
            return;
        }
        self.state.unsettled = match flag {
            X86Flag::Direction => return,
            X86Flag::Carry if self.state.unsettled == Unsettled::None => Unsettled::Carry,
            X86Flag::Carry => self.state.unsettled,
            _ => Unsettled::All,
        };
    }

    /// The flags were just written by `op` on `lhs` and `rhs` at `size` bytes, CF included.
    pub(crate) fn note_lazy_op(&mut self, op: Op, lhs: Value, rhs: Value, size: usize) {
        let Some(vars) = self.state.lazy_flags else {
            return;
        };
        let cf = self.builder.use_var(self.state.flags[&X86Flag::Carry]);
        let kc = kc(&mut self.builder, cf, op, size);
        let a = widen(&mut self.builder, lhs);
        let b = widen(&mut self.builder, rhs);
        self.builder.def_var(vars.kc, kc);
        self.builder.def_var(vars.a, a);
        self.builder.def_var(vars.b, b);
        self.state.unsettled = Unsettled::None;
    }

    /// Make the encoding describe the flag variables again.
    pub(crate) fn settle_lazy_flags(&mut self) {
        let Some(vars) = self.state.lazy_flags else {
            return;
        };
        match std::mem::take(&mut self.state.unsettled) {
            Unsettled::None => {}
            Unsettled::Carry => {
                let cf = self.builder.use_var(self.state.flags[&X86Flag::Carry]);
                let cf = widen(&mut self.builder, cf);
                let old = self.builder.use_var(vars.kc);
                let tag = self.builder.ins().band_imm_u(old, !BYTE);
                let kc = self.builder.ins().bor(tag, cf);
                self.builder.def_var(vars.kc, kc);
            }
            Unsettled::All => self.encode_flags_explicitly(vars),
        }
    }

    fn encode_flags_explicitly(&mut self, vars: LazyFlagVars) {
        let values = ENCODED.map(|flag| self.builder.use_var(self.state.flags[&flag]));
        let (kc, a, b) = explicit(&mut self.builder, values);
        self.builder.def_var(vars.kc, kc);
        self.builder.def_var(vars.a, a);
        self.builder.def_var(vars.b, b);
    }

    /// Define the flag variables from the encoding, as a region entry or a returning
    /// host frame finds it. Not a write: nothing becomes unsettled.
    pub(crate) fn decode_lazy_flags(&mut self, vars: LazyFlagVars) {
        let kc = self.builder.use_var(vars.kc);
        let a = self.builder.use_var(vars.a);
        let b = self.builder.use_var(vars.b);
        let decoded = decode(&mut self.builder, kc, a, b);
        for (flag, value) in ENCODED.into_iter().zip(decoded) {
            self.builder.def_var(self.state.flags[&flag], value);
        }
        self.state.unsettled = Unsettled::None;
    }

    /// The flag variables were reloaded from the context; encode them as they are.
    pub(crate) fn reencode_lazy_flags(&mut self) {
        if let Some(vars) = self.state.lazy_flags {
            self.encode_flags_explicitly(vars);
            self.state.unsettled = Unsettled::None;
        }
    }
}
