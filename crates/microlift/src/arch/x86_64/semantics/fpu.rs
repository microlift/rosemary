//! x87 FPU instruction semantics.
//!
//! The stack lives in the [`RegisterContext`] (computed pointers off a runtime `TOP`), not SSA, so no entry/exit sync is needed.
//! Registers are raw 80-bit `(mant: i64, se: i32)` pairs; arithmetic goes through the bit-exact
//! [`crate::arch::x86_64::semantics::softfloat`] kernels, `f64` only for `m32`/`m64` narrowing.

use crate::MicroliftError;
use crate::arch::x86_64::context::{RegisterContext, X87_CW_RESET};
use crate::arch::x86_64::semantics::softfloat::{self, F80Kernel};
use crate::lifter::{Lifter, X86Flag};
use cranelift::prelude::*;
use iced_x86::{Instruction, MemorySize, OpKind};

/// Binary x87 arithmetic ops, so one handler covers `FADD`/`FSUB`/`FSUBR`/`FMUL`/`FDIV`/`FDIVR` and their popping forms.
#[derive(Clone, Copy)]
pub(super) enum FpuOp {
    Add,
    Sub,
    /// Reverse subtract: `dst = src - dst`.
    Subr,
    Mul,
    Div,
    /// Reverse divide: `dst = src / dst`.
    Divr,
}

/// A raw 80-bit x87 value in IR: `(mantissa: i64, sign_exp: i32)`.
type F80 = (Value, Value);

// Status-word condition-code bit positions.
const SW_C0: i64 = 1 << 8;
const SW_C1: i64 = 1 << 9;
const SW_C2: i64 = 1 << 10;
const SW_C3: i64 = 1 << 14;
const SW_CC_MASK: i64 = SW_C0 | SW_C1 | SW_C2 | SW_C3;

/// Significand with only the explicit integer bit set: the mantissa of `1.0` (biased exponent `0x3FFF`).
const F80_INT_BIT: i64 = 0x8000_0000_0000_0000u64 as i64;

impl<'a> Lifter<'a> {
    fn fpu_ctx_ptr(&mut self) -> Value {
        self.builder.use_var(self.state.context_ptr)
    }

    fn fpu_load_top(&mut self) -> Value {
        let ctx = self.fpu_ctx_ptr();
        let off = std::mem::offset_of!(RegisterContext, fpu_top) as i32;
        let t = self.ctx_load(types::I16, ctx, off);
        self.builder.ins().uextend(types::I32, t)
    }

    /// Store a new top-of-stack pointer (only the low 3 bits matter).
    fn fpu_store_top(&mut self, top: Value) {
        let ctx = self.fpu_ctx_ptr();
        let off = std::mem::offset_of!(RegisterContext, fpu_top) as i32;
        let t16 = self.builder.ins().ireduce(types::I16, top);
        self.ctx_store(t16, ctx, off);
    }

    fn fpu_st_ptr(&mut self, i: u32) -> Value {
        let top = self.fpu_load_top();
        let raw = self.builder.ins().iadd_imm_s(top, i as i64);
        let phys = self.builder.ins().band_imm_u(raw, 7);
        self.fpu_phys_ptr(phys)
    }

    /// Pointer to physical slot `phys` (`I32`, 0-7), for computed slots.
    fn fpu_phys_ptr(&mut self, phys: Value) -> Value {
        let byte_off = self.builder.ins().imul_imm_s(phys, 16);
        let byte_off = self.builder.ins().uextend(types::I64, byte_off);
        let ctx = self.fpu_ctx_ptr();
        let fpr_off = std::mem::offset_of!(RegisterContext, fpr) as i64;
        let base = self.builder.ins().iadd_imm_s(ctx, fpr_off);
        self.builder.ins().iadd(base, byte_off)
    }

    fn fpu_read_st_raw(&mut self, i: u32) -> (Value, Value) {
        let p = self.fpu_st_ptr(i);
        let x87 = self.x87_flags();
        let mant = self.builder.ins().load(types::I64, x87, p, 0);
        let se16 = self.builder.ins().load(types::I16, x87, p, 8);
        let se = self.builder.ins().uextend(types::I32, se16);
        (mant, se)
    }

    fn fpu_write_st_raw(&mut self, i: u32, mant: Value, se: Value) {
        let p = self.fpu_st_ptr(i);
        self.fpu_write_ptr_raw(p, mant, se);
    }

    fn fpu_write_phys_raw(&mut self, phys: Value, mant: Value, se: Value) {
        let p = self.fpu_phys_ptr(phys);
        self.fpu_write_ptr_raw(p, mant, se);
    }

    fn fpu_write_ptr_raw(&mut self, p: Value, mant: Value, se: Value) {
        let x87 = self.x87_flags();
        let se16 = self.builder.ins().ireduce(types::I16, se);
        self.builder.ins().store(x87, mant, p, 0);
        self.builder.ins().store(x87, se16, p, 8);
    }

    /// Push: decrement `TOP`, store into the new `ST(0)`, mark it valid in the tag word.
    fn fpu_push_raw(&mut self, mant: Value, se: Value) {
        let top = self.fpu_load_top();
        let dec = self.builder.ins().iadd_imm_s(top, -1);
        let new_top = self.builder.ins().band_imm_u(dec, 7);
        self.fpu_store_top(new_top);
        self.fpu_write_st_raw(0, mant, se);
        self.fpu_set_tag_phys(new_top, true);
    }

    /// Pop: mark `ST(0)` empty in the tag word and increment `TOP`.
    fn fpu_pop(&mut self) {
        let top = self.fpu_load_top();
        self.fpu_set_tag_phys(top, false);
        let inc = self.builder.ins().iadd_imm_s(top, 1);
        let new_top = self.builder.ins().band_imm_u(inc, 7);
        self.fpu_store_top(new_top);
    }

    /// Load the abridged tag word as an `I32` (FXSAVE `ftw` encoding: bit `i` set = register `i` valid).
    fn fpu_load_tag(&mut self) -> Value {
        let ctx = self.fpu_ctx_ptr();
        let off = std::mem::offset_of!(RegisterContext, fpu_tag) as i32;
        let t = self.ctx_load(types::I16, ctx, off);
        self.builder.ins().uextend(types::I32, t)
    }

    fn fpu_store_tag(&mut self, tag: Value) {
        let ctx = self.fpu_ctx_ptr();
        let off = std::mem::offset_of!(RegisterContext, fpu_tag) as i32;
        let t16 = self.builder.ins().ireduce(types::I16, tag);
        self.ctx_store(t16, ctx, off);
    }

    fn fpu_set_tag_phys(&mut self, phys: Value, valid: bool) {
        let one = self.builder.ins().iconst(types::I32, 1);
        let bit = self.builder.ins().ishl(one, phys);
        let tag = self.fpu_load_tag();
        let new = if valid {
            self.builder.ins().bor(tag, bit)
        } else {
            self.builder.ins().band_not(tag, bit)
        };
        self.fpu_store_tag(new);
    }

    /// Resolve operand `op_index` to a stack index (`ST(n)` -> `n`).
    fn fpu_st_index(&self, instruction: &Instruction, op_index: u32) -> crate::Result<u32> {
        let reg = self.operand_register(instruction, op_index);
        if reg.is_st() {
            Ok(reg.number() as u32)
        } else {
            Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("fpu-op{}-not-st-{:?}", op_index, reg),
            })
        }
    }

    /// Convert a raw 80-bit value to `f64`, rounding to nearest-even (the control word's rounding mode is not modelled).
    /// Inf/NaN keep the top 52 payload bits; overflow gives infinity; underflow gives correctly rounded denormals or zero.
    fn f80_to_f64(&mut self, mant: Value, se: Value) -> Value {
        let sign_i32 = self.builder.ins().ushr_imm_u(se, 15);
        let sign_i32 = self.builder.ins().band_imm_u(sign_i32, 1);
        let sign = self.builder.ins().uextend(types::I64, sign_i32);
        let sign_bit = self.builder.ins().ishl_imm_u(sign, 63);

        let exp80 = self.builder.ins().band_imm_u(se, 0x7FFF);
        let exp80_64 = self.builder.ins().uextend(types::I64, exp80);
        // Biased f64 exponent of the integer bit: exp80 - 16383 + 1023.
        let e = self.builder.ins().iadd_imm_s(exp80_64, -15360);

        let is_special = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::Equal, exp80_64, 0x7FFF);
        let is_zero_mant = self.builder.ins().icmp_imm_s(IntCC::Equal, mant, 0);
        let overflow = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, e, 0x7FF);
        let subnormal = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThanOrEqual, e, 0);

        // 53 significand bits survive: normals drop 11, a subnormal result drops 11 + (1 - e) against the fixed 2^-1022 scale.
        let c11 = self.builder.ins().iconst(types::I64, 11);
        let shift_sub = {
            let twelve = self.builder.ins().iconst(types::I64, 12);
            self.builder.ins().isub(twelve, e)
        };
        let shift = self.builder.ins().select(subnormal, shift_sub, c11);
        // Shifts of 64+ round to zero.
        let too_small = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThan, shift, 63);
        let c63 = self.builder.ins().iconst(types::I64, 63);
        let sh = self.builder.ins().select(too_small, c63, shift);

        let keep = self.builder.ins().ushr(mant, sh);
        let one = self.builder.ins().iconst(types::I64, 1);
        let mask = {
            let m = self.builder.ins().ishl(one, sh);
            self.builder.ins().iadd_imm_s(m, -1)
        };
        let rem = self.builder.ins().band(mant, mask);
        let half = {
            let shm1 = self.builder.ins().iadd_imm_s(sh, -1);
            self.builder.ins().ishl(one, shm1)
        };
        let gt = self
            .builder
            .ins()
            .icmp(IntCC::UnsignedGreaterThan, rem, half);
        let eq = self.builder.ins().icmp(IntCC::Equal, rem, half);
        let odd = self.builder.ins().band(keep, one);
        let odd = self.builder.ins().icmp_imm_s(IntCC::NotEqual, odd, 0);
        let tie_up = self.builder.ins().band(eq, odd);
        let round_up = self.builder.ins().bor(gt, tie_up);
        let inc = self.builder.ins().uextend(types::I64, round_up);
        let keep_r = self.builder.ins().iadd(keep, inc);
        let zero64 = self.builder.ins().iconst(types::I64, 0);
        let keep_final = self.builder.ins().select(too_small, zero64, keep_r);

        // combined = (base_exp << 52) + significand; a rounding carry bumps the exponent, as IEEE requires (0x7FE rounds to infinity).
        let e_minus_1 = self.builder.ins().iadd_imm_s(e, -1);
        let base_exp = self.builder.ins().select(subnormal, zero64, e_minus_1);
        let exp_field = self.builder.ins().ishl_imm_u(base_exp, 52);
        let combined = self.builder.ins().iadd(exp_field, keep_final);

        // Specials: exponent 0x7FF, top 52 significand bits as the payload.
        let inf_bits = self.builder.ins().iconst(types::I64, 0x7FFi64 << 52);
        let frac = self.builder.ins().ushr_imm_u(mant, 11);
        let frac = self.builder.ins().band_imm_u(frac, 0x000F_FFFF_FFFF_FFFF);
        let special_bits = self.builder.ins().bor(inf_bits, frac);

        let magnitude = self.builder.ins().select(overflow, inf_bits, combined);
        let magnitude = self
            .builder
            .ins()
            .select(is_special, special_bits, magnitude);
        let magnitude = self.builder.ins().select(is_zero_mant, zero64, magnitude);

        let bits = self.builder.ins().bor(sign_bit, magnitude);
        self.builder
            .ins()
            .bitcast(types::F64, MemFlagsData::new(), bits)
    }

    /// Convert an `f64` to a raw 80-bit value; exact.
    fn f64_to_f80(&mut self, val: Value) -> (Value, Value) {
        let bits = self
            .builder
            .ins()
            .bitcast(types::I64, MemFlagsData::new(), val);

        let sign = self.builder.ins().ushr_imm_u(bits, 63);
        let sign = self.builder.ins().band_imm_u(sign, 1);
        let exp64 = self.builder.ins().ushr_imm_u(bits, 52);
        let exp64 = self.builder.ins().band_imm_u(exp64, 0x7FF);
        let frac = self.builder.ins().band_imm_u(bits, 0x000F_FFFF_FFFF_FFFF);

        let frac_sh = self.builder.ins().ishl_imm_u(frac, 11);
        let int_bit = self.builder.ins().iconst(types::I64, (1u64 << 63) as i64);
        let mant_normal = self.builder.ins().bor(int_bit, frac_sh);

        let is_exp_zero = self.builder.ins().icmp_imm_s(IntCC::Equal, exp64, 0);
        let is_frac_zero = self.builder.ins().icmp_imm_s(IntCC::Equal, frac, 0);
        let is_zero = self.builder.ins().band(is_exp_zero, is_frac_zero);
        let is_subnormal = self.builder.ins().band_not(is_exp_zero, is_frac_zero);
        let is_special = self.builder.ins().icmp_imm_s(IntCC::Equal, exp64, 0x7FF);

        // Subnormal f64: normalise the fraction's top bit to bit 63; the integer-bit biased exponent is 15372 - clz.
        let clz = self.builder.ins().clz(frac);
        let mant_sub = self.builder.ins().ishl(frac, clz);
        let exp80_sub = {
            let base = self.builder.ins().iconst(types::I64, 15372);
            self.builder.ins().isub(base, clz)
        };

        let exp80_normal = self.builder.ins().iadd_imm_s(exp64, 15360);
        let special_exp = self.builder.ins().iconst(types::I64, 0x7FFF);
        let zero_val = self.builder.ins().iconst(types::I64, 0);
        let exp80 = self
            .builder
            .ins()
            .select(is_special, special_exp, exp80_normal);
        let exp80 = self.builder.ins().select(is_subnormal, exp80_sub, exp80);
        let exp80 = self.builder.ins().select(is_zero, zero_val, exp80);
        let mant = self
            .builder
            .ins()
            .select(is_subnormal, mant_sub, mant_normal);
        let mant = self.builder.ins().select(is_zero, zero_val, mant);

        let sign15 = self.builder.ins().ishl_imm_u(sign, 15);
        let se = self.builder.ins().bor(sign15, exp80);
        let se = self.builder.ins().ireduce(types::I32, se);
        (mant, se)
    }

    /// Convert a signed 64-bit integer to a raw 80-bit value; exact.
    fn i64_to_f80(&mut self, v: Value) -> (Value, Value) {
        let is_zero = self.builder.ins().icmp_imm_s(IntCC::Equal, v, 0);
        let neg = self.builder.ins().icmp_imm_s(IntCC::SignedLessThan, v, 0);
        // `i64::MIN` wraps to 2^63, the correct magnitude.
        let negated = self.builder.ins().ineg(v);
        let mag = self.builder.ins().select(neg, negated, v);

        let lz = self.builder.ins().clz(mag);
        let mant_norm = self.builder.ins().ishl(mag, lz);
        // Unbiased exponent of the integer bit = 63 - lz; biased += 16383.
        let bias = self.builder.ins().iconst(types::I64, 16383 + 63);
        let exp = self.builder.ins().isub(bias, lz);

        let sign_i64 = self.builder.ins().uextend(types::I64, neg);
        let sign15 = self.builder.ins().ishl_imm_u(sign_i64, 15);
        let se = self.builder.ins().bor(sign15, exp);
        let se = self.builder.ins().ireduce(types::I32, se);

        let zero = self.builder.ins().iconst(types::I64, 0);
        let mant = self.builder.ins().select(is_zero, zero, mant_norm);
        let se = {
            let se_zero = self.builder.ins().iconst(types::I32, 0);
            self.builder.ins().select(is_zero, se_zero, se)
        };
        (mant, se)
    }

    /// Convert a raw 80-bit value to `i64`: `truncate` rounds toward zero (`FISTTP`), else nearest-even (`FIST`/`FISTP`).
    /// Out-of-range saturates to the integer indefinite (`0x8000_0000_0000_0000`).
    fn f80_to_i64(&mut self, mant: Value, se: Value, truncate: bool) -> Value {
        let sign_sh = self.builder.ins().ushr_imm_u(se, 15);
        let sign = self.builder.ins().band_imm_u(sign_sh, 1);
        let exp80 = self.builder.ins().band_imm_u(se, 0x7FFF);
        let e = self.builder.ins().iadd_imm_s(exp80, -16383);
        let e = self.builder.ins().sextend(types::I64, e);

        // shift = 63 - e : right-shift applied to `mant` to drop the fraction.
        let c63 = self.builder.ins().iconst(types::I64, 63);
        let shift = self.builder.ins().isub(c63, e);

        let shift_clamped = {
            // Cap at 63 so the shift is defined; shift >= 64 is selected away below.
            let sixty3 = self.builder.ins().iconst(types::I64, 63);
            let too_small = self
                .builder
                .ins()
                .icmp(IntCC::SignedGreaterThan, shift, sixty3);
            self.builder.ins().select(too_small, sixty3, shift)
        };
        let trunc_mag = self.builder.ins().ushr(mant, shift_clamped);

        let mag = if truncate {
            trunc_mag
        } else {
            // Nearest-even from the shifted-out bits.
            let one = self.builder.ins().iconst(types::I64, 1);
            let mask = {
                let m = self.builder.ins().ishl(one, shift_clamped);
                self.builder.ins().iadd_imm_s(m, -1)
            };
            let rem = self.builder.ins().band(mant, mask);
            let half = {
                let sh = self.builder.ins().iadd_imm_s(shift_clamped, -1);
                self.builder.ins().ishl(one, sh)
            };
            let gt = self
                .builder
                .ins()
                .icmp(IntCC::UnsignedGreaterThan, rem, half);
            let eq = self.builder.ins().icmp(IntCC::Equal, rem, half);
            let odd = self.builder.ins().band_imm_u(trunc_mag, 1);
            let odd = self.builder.ins().icmp_imm_s(IntCC::NotEqual, odd, 0);
            let tie_up = self.builder.ins().band(eq, odd);
            let round_up = self.builder.ins().bor(gt, tie_up);
            let inc = self.builder.ins().uextend(types::I64, round_up);
            // No shift (shift==0) -> already integral, don't round.
            let no_frac = self
                .builder
                .ins()
                .icmp_imm_s(IntCC::Equal, shift_clamped, 0);
            let inc = {
                let zero = self.builder.ins().iconst(types::I64, 0);
                self.builder.ins().select(no_frac, zero, inc)
            };
            self.builder.ins().iadd(trunc_mag, inc)
        };

        let neg_mag = self.builder.ins().ineg(mag);
        let is_neg = self.builder.ins().icmp_imm_s(IntCC::NotEqual, sign, 0);
        let signed = self.builder.ins().select(is_neg, neg_mag, mag);

        // Out-of-range: value < 1 (shift >= 64) -> 0; magnitude too large
        // (shift < 0, i.e. exponent >= 63) -> integer indefinite.
        let value_lt_one =
            self.builder
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, shift, 64);
        let too_large = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::SignedLessThan, shift, 0);
        let zero = self.builder.ins().iconst(types::I64, 0);
        let indef = self.builder.ins().iconst(types::I64, i64::MIN);
        let r = self.builder.ins().select(value_lt_one, zero, signed);
        self.builder.ins().select(too_large, indef, r)
    }

    /// Load a floating-point memory operand (`m32`/`m64`/`m80`) as a raw 80-bit pair; exact.
    fn fpu_load_mem_f80(
        &mut self,
        instruction: &Instruction,
        op_index: u32,
    ) -> crate::Result<(Value, Value)> {
        let ptr = self.get_mem_ptr(instruction, op_index)?;
        match instruction.memory_size() {
            MemorySize::Float32 => {
                let f32v = self
                    .builder
                    .ins()
                    .load(types::F32, self.guest_flags, ptr, 0);
                let f64v = self.builder.ins().fpromote(types::F64, f32v);
                Ok(self.f64_to_f80(f64v))
            }
            MemorySize::Float64 => {
                let f64v = self
                    .builder
                    .ins()
                    .load(types::F64, self.guest_flags, ptr, 0);
                Ok(self.f64_to_f80(f64v))
            }
            MemorySize::Float80 => {
                let mant = self
                    .builder
                    .ins()
                    .load(types::I64, self.guest_flags, ptr, 0);
                let se16 = self
                    .builder
                    .ins()
                    .load(types::I16, self.guest_flags, ptr, 8);
                let se = self.builder.ins().uextend(types::I32, se16);
                Ok((mant, se))
            }
            other => Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("fpu-load-mem-{:?}", other),
            }),
        }
    }

    /// Load an integer memory operand (`m16`/`m32`/`m64`) as a raw 80-bit value.
    fn fpu_load_mem_int_f80(
        &mut self,
        instruction: &Instruction,
        op_index: u32,
    ) -> crate::Result<(Value, Value)> {
        let ptr = self.get_mem_ptr(instruction, op_index)?;
        let int64 = match instruction.memory_size() {
            MemorySize::Int16 => {
                let v = self
                    .builder
                    .ins()
                    .load(types::I16, self.guest_flags, ptr, 0);
                self.builder.ins().sextend(types::I64, v)
            }
            MemorySize::Int32 => {
                let v = self
                    .builder
                    .ins()
                    .load(types::I32, self.guest_flags, ptr, 0);
                self.builder.ins().sextend(types::I64, v)
            }
            MemorySize::Int64 => self
                .builder
                .ins()
                .load(types::I64, self.guest_flags, ptr, 0),
            other => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("fpu-load-int-{:?}", other),
                });
            }
        };
        Ok(self.i64_to_f80(int64))
    }

    /// FLD - push a floating-point value: `FLD m32/m64/m80` (`flds`/`fldl`/`fldt`) and `FLD ST(i)`; exact.
    pub(super) fn handle_fld(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (mant, se) = match self.operand_kind(instruction, 0) {
            OpKind::Memory => self.fpu_load_mem_f80(instruction, 0)?,
            OpKind::Register => {
                let i = self.fpu_st_index(instruction, 0)?;
                self.fpu_read_st_raw(i)
            }
            other => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("fld-{:?}", other),
                });
            }
        };
        self.fpu_push_raw(mant, se);
        Ok(())
    }

    /// FILD - convert an integer in memory to 80-bit and push it (exact).
    pub(super) fn handle_fild(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (mant, se) = self.fpu_load_mem_int_f80(instruction, 0)?;
        self.fpu_push_raw(mant, se);
        Ok(())
    }

    /// Push an implicit constant (`FLDZ`, `FLD1`, `FLDPI`, ...), converted at lift time.
    pub(super) fn handle_fld_const(&mut self, value: f64) -> crate::Result<()> {
        let (mant_bits, se_bits) = crate::arch::x86_64::context::f64_bits_to_f80(value.to_bits());
        let mant = self.builder.ins().iconst(types::I64, mant_bits as i64);
        let se = self.builder.ins().iconst(types::I32, se_bits as i64);
        self.fpu_push_raw(mant, se);
        Ok(())
    }

    /// FST / FSTP - store `ST(0)`: `FST(P) m32/m64`, `FSTP m80` (`fstpt`), `FST(P) ST(i)`; `pop` selects the popping form.
    pub(super) fn handle_fst(&mut self, instruction: &Instruction, pop: bool) -> crate::Result<()> {
        let (mant, se) = self.fpu_read_st_raw(0);
        match self.operand_kind(instruction, 0) {
            OpKind::Memory => {
                let ptr = self.get_mem_ptr(instruction, 0)?;
                match instruction.memory_size() {
                    MemorySize::Float32 => {
                        // Narrow via f64 (double rounding is possible for >53 significant bits).
                        let f64v = self.f80_to_f64(mant, se);
                        let f32v = self.builder.ins().fdemote(types::F32, f64v);
                        self.builder.ins().store(self.guest_flags, f32v, ptr, 0);
                    }
                    MemorySize::Float64 => {
                        let f64v = self.f80_to_f64(mant, se);
                        self.builder.ins().store(self.guest_flags, f64v, ptr, 0);
                    }
                    MemorySize::Float80 => {
                        let se16 = self.builder.ins().ireduce(types::I16, se);
                        self.builder.ins().store(self.guest_flags, mant, ptr, 0);
                        self.builder.ins().store(self.guest_flags, se16, ptr, 8);
                    }
                    other => {
                        return Err(MicroliftError::UnsupportedInstruction {
                            mnemonic: format!("fst-mem-{:?}", other),
                        });
                    }
                }
            }
            OpKind::Register => {
                let i = self.fpu_st_index(instruction, 0)?;
                self.fpu_write_st_raw(i, mant, se);
            }
            other => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("fst-{:?}", other),
                });
            }
        }
        if pop {
            self.fpu_pop();
        }
        Ok(())
    }

    /// FIST / FISTP / FISTTP - store `ST(0)` as an integer; `pop` selects the popping form, `truncate` selects `FISTTP`.
    pub(super) fn handle_fist(
        &mut self,
        instruction: &Instruction,
        pop: bool,
        truncate: bool,
    ) -> crate::Result<()> {
        let (mant, se) = self.fpu_read_st_raw(0);
        let int64 = self.f80_to_i64(mant, se, truncate);

        let ptr = self.get_mem_ptr(instruction, 0)?;
        match instruction.memory_size() {
            MemorySize::Int16 => {
                let v = self.builder.ins().ireduce(types::I16, int64);
                self.builder.ins().store(self.guest_flags, v, ptr, 0);
            }
            MemorySize::Int32 => {
                let v = self.builder.ins().ireduce(types::I32, int64);
                self.builder.ins().store(self.guest_flags, v, ptr, 0);
            }
            MemorySize::Int64 => {
                self.builder.ins().store(self.guest_flags, int64, ptr, 0);
            }
            other => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("fist-mem-{:?}", other),
                });
            }
        }
        if pop {
            self.fpu_pop();
        }
        Ok(())
    }

    /// FXCH - exchange `ST(0)` with `ST(i)` (default `ST(1)`); iced decodes two operands, so the partner is the *last* one.
    pub(super) fn handle_fxch(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let i = match instruction.op_count() {
            0 => 1,
            n => self.fpu_st_index(instruction, n - 1)?,
        };
        let (a_mant, a_se) = self.fpu_read_st_raw(0);
        let (b_mant, b_se) = self.fpu_read_st_raw(i);
        self.fpu_write_st_raw(0, b_mant, b_se);
        self.fpu_write_st_raw(i, a_mant, a_se);
        Ok(())
    }

    /// Resolve `(dst_index, dst, src)` for a binary x87 arithmetic instruction across its register, memory and implicit (`FADDP`-style) forms.
    fn fpu_binop_operands_raw(
        &mut self,
        instruction: &Instruction,
    ) -> crate::Result<(u32, F80, F80)> {
        match instruction.op_count() {
            0 => {
                // Implicit popping form, e.g. `faddp` == `faddp st(1), st(0)`.
                let dst = self.fpu_read_st_raw(1);
                let src = self.fpu_read_st_raw(0);
                Ok((1, dst, src))
            }
            1 => {
                // Single operand: `fadd m32/m64` (dst = ST0) or `fadd st(i)`
                // (== `fadd st(0), st(i)`).
                match self.operand_kind(instruction, 0) {
                    OpKind::Memory => {
                        let dst = self.fpu_read_st_raw(0);
                        let src = self.fpu_load_mem_f80(instruction, 0)?;
                        Ok((0, dst, src))
                    }
                    OpKind::Register => {
                        let i = self.fpu_st_index(instruction, 0)?;
                        let dst = self.fpu_read_st_raw(0);
                        let src = self.fpu_read_st_raw(i);
                        Ok((0, dst, src))
                    }
                    other => Err(MicroliftError::UnsupportedInstruction {
                        mnemonic: format!("fpu-binop-{:?}", other),
                    }),
                }
            }
            _ => {
                let dst_idx = self.fpu_st_index(instruction, 0)?;
                let src_idx = self.fpu_st_index(instruction, 1)?;
                let dst = self.fpu_read_st_raw(dst_idx);
                let src = self.fpu_read_st_raw(src_idx);
                Ok((dst_idx, dst, src))
            }
        }
    }

    /// Emit one softfloat kernel over raw 80-bit operands as a call to the shared helper, or inline when outlining is off (see [`F80Kernel`]).
    fn f80_kernel(&mut self, kernel: F80Kernel, args: &[Value]) -> Vec<Value> {
        if !self.outline_helpers() {
            let b = &mut self.builder;
            let (m, se) = match kernel {
                F80Kernel::Add => softfloat::emit_f80_add(b, args[0], args[1], args[2], args[3]),
                F80Kernel::Sub => softfloat::emit_f80_sub(b, args[0], args[1], args[2], args[3]),
                F80Kernel::Mul => softfloat::emit_f80_mul(b, args[0], args[1], args[2], args[3]),
                F80Kernel::Div => softfloat::emit_f80_div(b, args[0], args[1], args[2], args[3]),
                F80Kernel::Sqrt => softfloat::emit_f80_sqrt(b, args[0], args[1]),
                F80Kernel::Trig => softfloat::emit_f80_trig(b, args[0], args[1], args[2]),
                F80Kernel::Yl2x => softfloat::emit_f80_yl2x(b, args[0], args[1], args[2], args[3]),
                F80Kernel::Exp2m1 => softfloat::emit_f80_2xm1(b, args[0], args[1]),
                F80Kernel::Cmp => {
                    let (unord, eq, lt) =
                        softfloat::emit_f80_cmp(b, args[0], args[1], args[2], args[3]);
                    return vec![unord, eq, lt];
                }
            };
            return vec![m, se];
        }

        // The helper shares the lifted function's calling convention.
        let call_conv = self.builder.func.signature.call_conv;
        let func_ref = self.outlined_helper(kernel.symbol(), kernel.signature(call_conv), |b| {
            kernel.build_body(b)
        });
        let call = self.builder.ins().call(func_ref, args);
        self.builder.inst_results(call).to_vec()
    }

    /// [`f80_kernel`](Self::f80_kernel) for kernels returning one 80-bit value.
    fn f80_value_kernel(&mut self, kernel: F80Kernel, args: &[Value]) -> F80 {
        let r = self.f80_kernel(kernel, args);
        (r[0], r[1])
    }

    /// FADD/FSUB/FSUBR/FMUL/FDIV/FDIVR and their `...P` popping variants, via the 80-bit kernels.
    pub(super) fn handle_farith(
        &mut self,
        instruction: &Instruction,
        op: FpuOp,
        pop: bool,
    ) -> crate::Result<()> {
        let (dst_idx, (dm, dse), (sm, sse)) = self.fpu_binop_operands_raw(instruction)?;
        // Reverse forms swap operands and share one helper.
        let (kernel, args) = match op {
            FpuOp::Add => (F80Kernel::Add, [dm, dse, sm, sse]),
            FpuOp::Sub => (F80Kernel::Sub, [dm, dse, sm, sse]),
            FpuOp::Subr => (F80Kernel::Sub, [sm, sse, dm, dse]),
            FpuOp::Mul => (F80Kernel::Mul, [dm, dse, sm, sse]),
            FpuOp::Div => (F80Kernel::Div, [dm, dse, sm, sse]),
            FpuOp::Divr => (F80Kernel::Div, [sm, sse, dm, dse]),
        };
        let (rm, rse) = self.f80_value_kernel(kernel, &args);
        self.fpu_write_st_raw(dst_idx, rm, rse);
        if pop {
            self.fpu_pop();
        }
        Ok(())
    }

    /// FABS - clear the sign bit of `ST(0)` (exact).
    pub(super) fn handle_fabs(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (mant, se) = self.fpu_read_st_raw(0);
        let se = self.builder.ins().band_imm_u(se, 0x7FFF);
        self.fpu_write_st_raw(0, mant, se);
        Ok(())
    }

    /// FCHS - flip the sign bit of `ST(0)` (exact).
    pub(super) fn handle_fchs(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (mant, se) = self.fpu_read_st_raw(0);
        let se = self.builder.ins().bxor_imm_u(se, 0x8000);
        self.fpu_write_st_raw(0, mant, se);
        Ok(())
    }

    /// FSQRT - square root of `ST(0)` (bit-exact 80-bit).
    pub(super) fn handle_fsqrt(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (m, se) = self.fpu_read_st_raw(0);
        let (rm, rse) = self.f80_value_kernel(F80Kernel::Sqrt, &[m, se]);
        self.fpu_write_st_raw(0, rm, rse);
        Ok(())
    }
    /// FYL2X - `ST(1) = ST(1) * log2(ST(0))`, then pop.
    pub(super) fn handle_fyl2x(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (xm, xse) = self.fpu_read_st_raw(0);
        let (ym, yse) = self.fpu_read_st_raw(1);
        let (rm, rse) = self.f80_value_kernel(F80Kernel::Yl2x, &[xm, xse, ym, yse]);
        self.fpu_write_st_raw(1, rm, rse);
        self.fpu_pop();
        Ok(())
    }

    /// F2XM1 - `ST(0) = 2^ST(0) - 1`.
    pub(super) fn handle_f2xm1(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (m, se) = self.fpu_read_st_raw(0);
        let (rm, rse) = self.f80_value_kernel(F80Kernel::Exp2m1, &[m, se]);
        self.fpu_write_st_raw(0, rm, rse);
        Ok(())
    }

    // `FSIN`/`FCOS`/`FSINCOS`/`FPTAN` share one out-of-range protocol and kernel.

    /// The x87 trig range check: only `|ST(0)| < 2^63` is reduced. Outside that (finite arguments only; NaN/inf is invalid)
    /// the instruction does nothing and reports `C2`.
    fn fpu_trig_out_of_range(&mut self, se: Value) -> Value {
        let exp = self.builder.ins().band_imm_u(se, 0x7FFF);
        let finite = self.builder.ins().icmp_imm_s(IntCC::NotEqual, exp, 0x7FFF);
        // 2^63 has biased exponent 16383 + 63.
        let too_big =
            self.builder
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, exp, 16383 + 63);
        self.builder.ins().band(finite, too_big)
    }

    /// Report the trig range check: `C2` is the result; `C1`, `C0` and `C3` are cleared.
    fn fpu_trig_store_c2(&mut self, out_of_range: Value) {
        let c2 = self.builder.ins().uextend(types::I32, out_of_range);
        let cc = self.builder.ins().ishl_imm_u(c2, 10);
        self.fpu_store_cc(cc);
    }

    /// One call into the shared sin/cos kernel; `phase` is [`softfloat::TRIG_PHASE_SIN`] or [`softfloat::TRIG_PHASE_COS`].
    fn f80_trig(&mut self, m: Value, se: Value, phase: i64) -> F80 {
        let phase = self.builder.ins().iconst(types::I32, phase);
        self.f80_value_kernel(F80Kernel::Trig, &[m, se, phase])
    }

    /// FCOS - `ST(0) = cos(ST(0))`.
    pub(super) fn handle_fcos(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (m, se) = self.fpu_read_st_raw(0);
        let out_of_range = self.fpu_trig_out_of_range(se);
        let (rm, rse) = self.f80_trig(m, se, softfloat::TRIG_PHASE_COS);
        let nm = self.builder.ins().select(out_of_range, m, rm);
        let nse = self.builder.ins().select(out_of_range, se, rse);
        self.fpu_write_st_raw(0, nm, nse);
        self.fpu_trig_store_c2(out_of_range);
        Ok(())
    }

    /// FSIN - `ST(0) = sin(ST(0))`.
    pub(super) fn handle_fsin(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (m, se) = self.fpu_read_st_raw(0);
        let out_of_range = self.fpu_trig_out_of_range(se);
        let (rm, rse) = self.f80_trig(m, se, softfloat::TRIG_PHASE_SIN);
        let nm = self.builder.ins().select(out_of_range, m, rm);
        let nse = self.builder.ins().select(out_of_range, se, rse);
        self.fpu_write_st_raw(0, nm, nse);
        self.fpu_trig_store_c2(out_of_range);
        Ok(())
    }

    /// FSINCOS - `ST(0) = sin(x)`, then push `cos(x)`, so the cosine ends up in
    /// `ST(0)` and the sine in `ST(1)`.
    pub(super) fn handle_fsincos(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (m, se) = self.fpu_read_st_raw(0);
        let out_of_range = self.fpu_trig_out_of_range(se);
        let (sm, sse) = self.f80_trig(m, se, softfloat::TRIG_PHASE_SIN);
        let (cm, cse) = self.f80_trig(m, se, softfloat::TRIG_PHASE_COS);
        self.fpu_trig_push_pair(out_of_range, (m, se), (sm, sse), (cm, cse));
        self.fpu_trig_store_c2(out_of_range);
        Ok(())
    }

    /// FPTAN - `ST(0) = tan(x)`, then push `1.0` (the divisor of the implied
    /// ratio, which is what makes `FPTAN`/`FPATAN` compose).
    pub(super) fn handle_fptan(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let (m, se) = self.fpu_read_st_raw(0);
        let out_of_range = self.fpu_trig_out_of_range(se);
        let (sm, sse) = self.f80_trig(m, se, softfloat::TRIG_PHASE_SIN);
        let (cm, cse) = self.f80_trig(m, se, softfloat::TRIG_PHASE_COS);
        // tan = sin/cos via the exact divide kernel, so a tiny cosine near pi/2 blows up correctly.
        let (tm, tse) = self.f80_value_kernel(F80Kernel::Div, &[sm, sse, cm, cse]);
        let one_m = self.builder.ins().iconst(types::I64, F80_INT_BIT);
        let one_se = self.builder.ins().iconst(types::I32, 0x3FFF);
        self.fpu_trig_push_pair(out_of_range, (m, se), (tm, tse), (one_m, one_se));
        self.fpu_trig_store_c2(out_of_range);
        Ok(())
    }

    /// The stack half of `FSINCOS`/`FPTAN`: replace `ST(0)` with `lower` and push `upper`; out of range, `ST(0)` keeps `orig` and nothing is pushed.
    /// Branchless: out of range `TOP` stays put and both stores hit the original slot with the same value.
    fn fpu_trig_push_pair(&mut self, out_of_range: Value, orig: F80, lower: F80, upper: F80) {
        let top = self.fpu_load_top();
        let dec = self.builder.ins().iadd_imm_s(top, -1);
        let dec = self.builder.ins().band_imm_u(dec, 7);
        let new_top = self.builder.ins().select(out_of_range, top, dec);

        let lo_m = self.builder.ins().select(out_of_range, orig.0, lower.0);
        let lo_se = self.builder.ins().select(out_of_range, orig.1, lower.1);
        let up_m = self.builder.ins().select(out_of_range, orig.0, upper.0);
        let up_se = self.builder.ins().select(out_of_range, orig.1, upper.1);

        // `top` is the argument's slot - ST(1) once the push lands.
        self.fpu_write_phys_raw(top, lo_m, lo_se);
        self.fpu_write_phys_raw(new_top, up_m, up_se);
        self.fpu_store_top(new_top);
        self.fpu_set_tag_phys(new_top, true);
    }

    /// The ordered/equal/unordered predicates for `a <=> b` over raw 80-bit pairs; exact.
    fn fpu_cmp_predicates(
        &mut self,
        a: (Value, Value),
        b: (Value, Value),
    ) -> (Value, Value, Value) {
        let r = self.f80_kernel(F80Kernel::Cmp, &[a.0, a.1, b.0, b.1]);
        (r[0], r[1], r[2])
    }

    /// Resolve a compare's raw 80-bit source (and stack index): `FCOM`/`FUCOM` take `ST(i)` or memory; the `...I` forms two `ST` operands.
    fn fpu_cmp_src(&mut self, instruction: &Instruction) -> crate::Result<(Value, Value)> {
        if instruction.op_count() == 0 {
            // `fcom`/`fucom` with no operand compare against ST(1).
            return Ok(self.fpu_read_st_raw(1));
        }
        // The source is the last operand.
        let op_index = instruction.op_count() - 1;
        match self.operand_kind(instruction, op_index) {
            OpKind::Memory => self.fpu_load_mem_f80(instruction, op_index),
            OpKind::Register => {
                let i = self.fpu_st_index(instruction, op_index)?;
                Ok(self.fpu_read_st_raw(i))
            }
            other => Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("fpu-cmp-src-{:?}", other),
            }),
        }
    }

    /// FCOM/FCOMP/FUCOM/FUCOMP/FTST - compare `ST(0)` and set C0/C2/C3; `pop` selects the popping variant.
    /// Ordered and unordered forms lift identically; their exception differences are not modelled.
    pub(super) fn handle_fcom(
        &mut self,
        instruction: &Instruction,
        pop: bool,
    ) -> crate::Result<()> {
        let a = self.fpu_read_st_raw(0);
        let b = self.fpu_cmp_src(instruction)?;
        let (unord, eq, lt) = self.fpu_cmp_predicates(a, b);

        // C3 = ZF-like (equal or unordered), C2 = unordered, C0 = CF-like
        // (less-than or unordered); C1 is cleared.
        let c3 = self.builder.ins().bor(eq, unord);
        let c0 = self.builder.ins().bor(lt, unord);
        let c3 = self.builder.ins().uextend(types::I32, c3);
        let c2 = self.builder.ins().uextend(types::I32, unord);
        let c0 = self.builder.ins().uextend(types::I32, c0);
        let c3 = self.builder.ins().ishl_imm_u(c3, 14);
        let c2 = self.builder.ins().ishl_imm_u(c2, 10);
        let c0 = self.builder.ins().ishl_imm_u(c0, 8);
        let cc = self.builder.ins().bor(c3, c2);
        let cc = self.builder.ins().bor(cc, c0);

        self.fpu_store_cc(cc);
        if pop {
            self.fpu_pop();
        }
        Ok(())
    }

    /// FCOMI/FCOMIP/FUCOMI/FUCOMIP - compare `ST(0)` with `ST(i)` and set ZF/PF/CF (OF/SF/AF cleared); `pop` selects the popping variant.
    pub(super) fn handle_fcomi(
        &mut self,
        instruction: &Instruction,
        pop: bool,
    ) -> crate::Result<()> {
        let a = self.fpu_read_st_raw(0);
        let b = self.fpu_cmp_src(instruction)?;
        let (unord, eq, lt) = self.fpu_cmp_predicates(a, b);

        let zf = self.builder.ins().bor(eq, unord);
        let cf = self.builder.ins().bor(lt, unord);
        self.set_flag(X86Flag::Zero, zf)?;
        self.set_flag(X86Flag::Parity, unord)?;
        self.set_flag(X86Flag::Carry, cf)?;
        let zero = self.builder.ins().iconst(types::I8, 0);
        self.set_flag(X86Flag::Overflow, zero)?;
        self.set_flag(X86Flag::Sign, zero)?;
        self.set_flag(X86Flag::Auxiliary, zero)?;

        if pop {
            self.fpu_pop();
        }
        Ok(())
    }

    /// FTST - compare `ST(0)` with `+0.0`, setting the status-word codes.
    pub(super) fn handle_ftst(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let a = self.fpu_read_st_raw(0);
        let zero_mant = self.builder.ins().iconst(types::I64, 0);
        let zero_se = self.builder.ins().iconst(types::I32, 0);
        let (unord, eq, lt) = self.fpu_cmp_predicates(a, (zero_mant, zero_se));
        let c3 = self.builder.ins().bor(eq, unord);
        let c0 = self.builder.ins().bor(lt, unord);
        let c3 = self.builder.ins().uextend(types::I32, c3);
        let c2 = self.builder.ins().uextend(types::I32, unord);
        let c0 = self.builder.ins().uextend(types::I32, c0);
        let c3 = self.builder.ins().ishl_imm_u(c3, 14);
        let c2 = self.builder.ins().ishl_imm_u(c2, 10);
        let c0 = self.builder.ins().ishl_imm_u(c0, 8);
        let cc = self.builder.ins().bor(c3, c2);
        let cc = self.builder.ins().bor(cc, c0);
        self.fpu_store_cc(cc);
        Ok(())
    }

    /// Merge condition-code bits `cc` (`I32`, in status-word positions) into the stored status word.
    fn fpu_store_cc(&mut self, cc: Value) {
        let ctx = self.fpu_ctx_ptr();
        let off = std::mem::offset_of!(RegisterContext, fpu_sw) as i32;
        let sw = self.ctx_load(types::I16, ctx, off);
        let sw = self.builder.ins().uextend(types::I32, sw);
        let cleared = self.builder.ins().band_imm_u(sw, !SW_CC_MASK);
        let merged = self.builder.ins().bor(cleared, cc);
        let merged16 = self.builder.ins().ireduce(types::I16, merged);
        self.ctx_store(merged16, ctx, off);
    }

    /// FCMOVcc - copy `ST(i)` into `ST(0)` when `cond` (`I8`) is nonzero.
    fn handle_fcmov_cond(&mut self, instruction: &Instruction, cond: Value) -> crate::Result<()> {
        let op_index = instruction.op_count().saturating_sub(1);
        let i = self.fpu_st_index(instruction, op_index)?;
        let (cur_mant, cur_se) = self.fpu_read_st_raw(0);
        let (new_mant, new_se) = self.fpu_read_st_raw(i);
        let sel_mant = self.builder.ins().select(cond, new_mant, cur_mant);
        let sel_se = self.builder.ins().select(cond, new_se, cur_se);
        self.fpu_write_st_raw(0, sel_mant, sel_se);
        Ok(())
    }

    fn fpu_flag(&mut self, flag: X86Flag) -> Value {
        self.get_flag(flag)
    }

    /// FCMOVB - move if CF=1 (below).
    pub(super) fn handle_fcmovb(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let cf = self.fpu_flag(X86Flag::Carry);
        self.handle_fcmov_cond(instruction, cf)
    }

    /// FCMOVNB - move if CF=0 (not below).
    pub(super) fn handle_fcmovnb(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let cf = self.fpu_flag(X86Flag::Carry);
        let cond = self.builder.ins().icmp_imm_s(IntCC::Equal, cf, 0);
        self.handle_fcmov_cond(instruction, cond)
    }

    /// FCMOVE - move if ZF=1 (equal).
    pub(super) fn handle_fcmove(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let zf = self.fpu_flag(X86Flag::Zero);
        self.handle_fcmov_cond(instruction, zf)
    }

    /// FCMOVNE - move if ZF=0 (not equal).
    pub(super) fn handle_fcmovne(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let zf = self.fpu_flag(X86Flag::Zero);
        let cond = self.builder.ins().icmp_imm_s(IntCC::Equal, zf, 0);
        self.handle_fcmov_cond(instruction, cond)
    }

    /// FCMOVBE - move if CF=1 or ZF=1 (below or equal).
    pub(super) fn handle_fcmovbe(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let cf = self.fpu_flag(X86Flag::Carry);
        let zf = self.fpu_flag(X86Flag::Zero);
        let cond = self.builder.ins().bor(cf, zf);
        self.handle_fcmov_cond(instruction, cond)
    }

    /// FCMOVNBE - move if CF=0 and ZF=0 (above).
    pub(super) fn handle_fcmovnbe(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let cf = self.fpu_flag(X86Flag::Carry);
        let zf = self.fpu_flag(X86Flag::Zero);
        let cf_or_zf = self.builder.ins().bor(cf, zf);
        let cond = self.builder.ins().icmp_imm_s(IntCC::Equal, cf_or_zf, 0);
        self.handle_fcmov_cond(instruction, cond)
    }

    /// FCMOVU - move if PF=1 (unordered).
    pub(super) fn handle_fcmovu(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let pf = self.fpu_flag(X86Flag::Parity);
        self.handle_fcmov_cond(instruction, pf)
    }

    /// FCMOVNU - move if PF=0 (not unordered).
    pub(super) fn handle_fcmovnu(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let pf = self.fpu_flag(X86Flag::Parity);
        let cond = self.builder.ins().icmp_imm_s(IntCC::Equal, pf, 0);
        self.handle_fcmov_cond(instruction, cond)
    }

    /// FNSTSW - store the status word (with the live `TOP` field) to `AX` or a
    /// 16-bit memory operand.
    pub(super) fn handle_fnstsw(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let sw16 = self.fpu_status_word();

        match self.operand_kind(instruction, 0) {
            OpKind::Register => {
                let reg = self.operand_register(instruction, 0);
                self.set_reg_val(reg, sw16)?;
            }
            OpKind::Memory => {
                let ptr = self.get_mem_ptr(instruction, 0)?;
                self.builder.ins().store(self.guest_flags, sw16, ptr, 0);
            }
            other => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("fnstsw-{:?}", other),
                });
            }
        }
        Ok(())
    }

    /// FNSTCW - store the control word to a 16-bit memory operand.
    pub(super) fn handle_fnstcw(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let ctx = self.fpu_ctx_ptr();
        let cw_off = std::mem::offset_of!(RegisterContext, fpu_cw) as i32;
        let cw = self.ctx_load(types::I16, ctx, cw_off);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        self.builder.ins().store(self.guest_flags, cw, ptr, 0);
        Ok(())
    }

    /// FLDCW - load the control word from a 16-bit memory operand.
    pub(super) fn handle_fldcw(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let cw = self
            .builder
            .ins()
            .load(types::I16, self.guest_flags, ptr, 0);
        let ctx = self.fpu_ctx_ptr();
        let cw_off = std::mem::offset_of!(RegisterContext, fpu_cw) as i32;
        self.ctx_store(cw, ctx, cw_off);
        Ok(())
    }

    /// FINCSTP - increment `TOP` without touching the data registers.
    pub(super) fn handle_fincstp(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let top = self.fpu_load_top();
        let inc = self.builder.ins().iadd_imm_s(top, 1);
        let new_top = self.builder.ins().band_imm_u(inc, 7);
        self.fpu_store_top(new_top);
        Ok(())
    }

    /// FDECSTP - decrement `TOP` without touching the data registers.
    pub(super) fn handle_fdecstp(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let top = self.fpu_load_top();
        let dec = self.builder.ins().iadd_imm_s(top, -1);
        let new_top = self.builder.ins().band_imm_u(dec, 7);
        self.fpu_store_top(new_top);
        Ok(())
    }

    /// FFREE - mark `ST(i)` empty in the tag word without changing `TOP` or the data.
    pub(super) fn handle_ffree(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let i = self.fpu_st_index(instruction, 0)?;
        let top = self.fpu_load_top();
        let raw = self.builder.ins().iadd_imm_s(top, i as i64);
        let phys = self.builder.ins().band_imm_u(raw, 7);
        self.fpu_set_tag_phys(phys, false);
        Ok(())
    }

    /// EMMS - mark every register empty in the tag word (MMX aliases the x87 stack); `TOP`, status and contents are unchanged.
    pub(super) fn handle_emms(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let empty = self.builder.ins().iconst(types::I32, 0);
        self.fpu_store_tag(empty);
        Ok(())
    }

    /// FNOP / FWAIT - no effect: no unmasked exception is ever raised, which is also why the `9B`-prefixed
    /// `FSTENV`/`FCLEX`/`FINIT` spellings work (iced decodes them as `WAIT` + the `FN` form).
    pub(super) fn handle_fpu_nop(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        Ok(())
    }

    /// The 16-bit status word as software sees it: the stored condition-code
    /// bits with the live `TOP` (bits 13-11) merged in.
    fn fpu_status_word(&mut self) -> Value {
        let ctx = self.fpu_ctx_ptr();
        let sw_off = std::mem::offset_of!(RegisterContext, fpu_sw) as i32;
        let sw = self.ctx_load(types::I16, ctx, sw_off);
        let sw = self.builder.ins().uextend(types::I32, sw);
        let sw = self.builder.ins().band_imm_u(sw, !0x3800);
        let top = self.fpu_load_top();
        let top = self.builder.ins().band_imm_u(top, 7);
        let top_field = self.builder.ins().ishl_imm_u(top, 11);
        let sw = self.builder.ins().bor(sw, top_field);
        self.builder.ins().ireduce(types::I16, sw)
    }

    /// Expand the abridged tag word ([`RegisterContext::fpu_tag`]) into the architectural 16-bit form `FNSTENV`/`FNSAVE` write:
    /// two bits per register, `00` valid, `01` zero, `10` special, `11` empty.
    /// Non-empty classes are recomputed from the contents: exponent 0 with zero significand is zero; exponent `0x7FFF`,
    /// exponent 0 with nonzero significand, or a clear integer bit is special; anything else is valid.
    fn fpu_expand_tag_word(&mut self) -> Value {
        let abridged = self.fpu_load_tag();
        let ctx = self.fpu_ctx_ptr();
        let x87 = self.x87_flags();
        let fpr_off = std::mem::offset_of!(RegisterContext, fpr) as i32;

        let mut word = self.builder.ins().iconst(types::I32, 0);
        for i in 0..8i32 {
            let slot = fpr_off + i * 16;
            let mant = self.builder.ins().load(types::I64, x87, ctx, slot);
            let se = self.builder.ins().load(types::I16, x87, ctx, slot + 8);
            let se = self.builder.ins().uextend(types::I32, se);
            let exp = self.builder.ins().band_imm_u(se, 0x7FFF);

            let exp_zero = self.builder.ins().icmp_imm_s(IntCC::Equal, exp, 0);
            let exp_nonzero = self.builder.ins().icmp_imm_s(IntCC::NotEqual, exp, 0);
            let exp_finite = self.builder.ins().icmp_imm_s(IntCC::NotEqual, exp, 0x7FFF);
            let mant_zero = self.builder.ins().icmp_imm_s(IntCC::Equal, mant, 0);
            let integer_bit = self.builder.ins().ushr_imm_u(mant, 63);
            let integer_bit_set = self.builder.ins().icmp_imm_s(IntCC::Equal, integer_bit, 1);

            // zero: exponent 0 and significand 0.
            let is_zero = self.builder.ins().band(exp_zero, mant_zero);
            // valid: a finite normal with the integer bit set.
            let exp_normal = self.builder.ins().band(exp_finite, exp_nonzero);
            let is_valid = self.builder.ins().band(exp_normal, integer_bit_set);

            // 11 empty, else 01 zero, else 00 valid, else 10 special.
            let special = self.builder.ins().iconst(types::I32, 0b10);
            let valid = self.builder.ins().iconst(types::I32, 0b00);
            let zero = self.builder.ins().iconst(types::I32, 0b01);
            let empty = self.builder.ins().iconst(types::I32, 0b11);
            let tag = self.builder.ins().select(is_valid, valid, special);
            let tag = self.builder.ins().select(is_zero, zero, tag);

            let live = self.builder.ins().ushr_imm_u(abridged, i as i64);
            let live = self.builder.ins().band_imm_u(live, 1);
            let live = self.builder.ins().icmp_imm_s(IntCC::Equal, live, 1);
            let tag = self.builder.ins().select(live, tag, empty);

            let placed = self.builder.ins().ishl_imm_u(tag, (i * 2) as i64);
            word = self.builder.ins().bor(word, placed);
        }
        word
    }

    /// Collapse an architectural 16-bit tag word to the abridged form: live iff the two-bit field is not `11`.
    /// Lossy as `FXSAVE` is; the other classes are recoverable from the contents.
    fn fpu_collapse_tag_word(&mut self, full: Value) -> Value {
        let mut abridged = self.builder.ins().iconst(types::I32, 0);
        for i in 0..8i64 {
            let field = self.builder.ins().ushr_imm_u(full, i * 2);
            let field = self.builder.ins().band_imm_u(field, 3);
            let live = self.builder.ins().icmp_imm_s(IntCC::NotEqual, field, 0b11);
            let live = self.builder.ins().uextend(types::I32, live);
            let placed = self.builder.ins().ishl_imm_u(live, i);
            abridged = self.builder.ins().bor(abridged, placed);
        }
        abridged
    }

    /// The x87 environment operand width: `m14byte` (16-bit operand size) or `m28byte` (the 64-bit-mode default).
    fn fpu_env_is_32bit(instruction: &Instruction, who: &str) -> crate::Result<bool> {
        match instruction.memory_size() {
            MemorySize::FpuEnv28 => Ok(true),
            MemorySize::FpuEnv14 => Ok(false),
            other => Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("{}-{:?}", who, other),
            }),
        }
    }

    /// FNSTENV m14/m28byte - store the x87 environment (control, status and tag words, pointers), then mask every FP exception.
    /// The stored control word is the pre-masking copy (`feholdexcept` relies on this).
    /// `FIP`, `FCS`, the opcode, `FDP` and `FDS` are stored as zero: the last instruction's address is not tracked.
    pub(super) fn handle_fnstenv(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let wide = Self::fpu_env_is_32bit(instruction, "fnstenv")?;
        let ptr = self.get_mem_ptr(instruction, 0)?;

        let ctx = self.fpu_ctx_ptr();
        let cw_off = std::mem::offset_of!(RegisterContext, fpu_cw) as i32;
        let cw = self.ctx_load(types::I16, ctx, cw_off);
        let sw = self.fpu_status_word();
        let tw = self.fpu_expand_tag_word();
        let tw = self.builder.ins().ireduce(types::I16, tw);

        let stride = if wide { 4 } else { 2 };
        // Zero the area first so reserved halves and unmodelled pointer fields are defined.
        let zero64 = self.builder.ins().iconst(types::I64, 0);
        let zero32 = self.builder.ins().iconst(types::I32, 0);
        let zero16 = self.builder.ins().iconst(types::I16, 0);
        if wide {
            for off in [0, 8, 16] {
                self.builder.ins().store(self.guest_flags, zero64, ptr, off);
            }
            self.builder.ins().store(self.guest_flags, zero32, ptr, 24);
        } else {
            self.builder.ins().store(self.guest_flags, zero64, ptr, 0);
            self.builder.ins().store(self.guest_flags, zero32, ptr, 8);
            self.builder.ins().store(self.guest_flags, zero16, ptr, 12);
        }
        self.builder.ins().store(self.guest_flags, cw, ptr, 0);
        self.builder.ins().store(self.guest_flags, sw, ptr, stride);
        self.builder
            .ins()
            .store(self.guest_flags, tw, ptr, stride * 2);

        // FNSTENV masks all six floating-point exceptions.
        let masked = self.builder.ins().bor_imm_u(cw, 0x3F);
        self.ctx_store(masked, ctx, cw_off);
        Ok(())
    }

    /// FXSAVE m512byte - save the legacy x87 and SSE state image.
    /// Instruction and data pointers are not tracked by the register context, so those fields are zeroed.
    pub(super) fn handle_fxsave(&mut self, instruction: &Instruction) -> crate::Result<()> {
        match instruction.memory_size() {
            MemorySize::Fxsave_512Byte | MemorySize::Fxsave64_512Byte => {}
            other => return Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("fxsave-{:?}", other),
            }),
        }
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let ctx = self.fpu_ctx_ptr();
        let cw = self.ctx_load(types::I16, ctx, std::mem::offset_of!(RegisterContext, fpu_cw) as i32);
        let sw = self.fpu_status_word();
        let tag = self.fpu_load_tag();
        self.builder.ins().store(self.guest_flags, cw, ptr, 0);
        self.builder.ins().store(self.guest_flags, sw, ptr, 2);
        self.builder.ins().store(self.guest_flags, tag, ptr, 4);
        // FOP and the instruction/data pointers/selectors are not represented in RegisterContext.
        let zero16 = self.builder.ins().iconst(types::I16, 0);
        let zero32 = self.builder.ins().iconst(types::I32, 0);
        let zero64 = self.builder.ins().iconst(types::I64, 0);
        self.builder.ins().store(self.guest_flags, zero16, ptr, 6);
        self.builder.ins().store(self.guest_flags, zero64, ptr, 8);
        self.builder.ins().store(self.guest_flags, zero64, ptr, 16);
        let mxcsr = self.ctx_load(types::I32, ctx, std::mem::offset_of!(RegisterContext, mxcsr) as i32);
        self.builder.ins().store(self.guest_flags, mxcsr, ptr, 24);
        self.builder.ins().store(self.guest_flags, zero32, ptr, 28);

        for i in 0..8 {
            let (mant, se) = self.fpu_read_st_raw(i);
            let off = 32 + i as i32 * 16;
            self.builder.ins().store(self.guest_flags, mant, ptr, off);
            let se = self.builder.ins().ireduce(types::I16, se);
            self.builder.ins().store(self.guest_flags, se, ptr, off + 8);
            self.builder.ins().store(self.guest_flags, zero32, ptr, off + 10);
            self.builder.ins().store(self.guest_flags, zero16, ptr, off + 14);
        }
        for i in 0u8..16 {
            let lo = self.get_xmm_lo(i);
            let hi = self.get_xmm_hi(i);
            let off = 160 + i as i32 * 16;
            self.builder.ins().store(self.guest_flags, lo, ptr, off);
            self.builder.ins().store(self.guest_flags, hi, ptr, off + 8);
        }
        // Bytes [416, 464) are reserved and zeroed. Bytes [464, 512) are software-owned
        // (Intel SDM: FXSAVE/FXSAVE64 do not modify them) and are preserved.
        for off in (416..464).step_by(8) {
            self.builder.ins().store(self.guest_flags, zero64, ptr, off);
        }
        Ok(())
    }

    /// FLDENV m14/m28byte - reload the environment saved by `FNSTENV`.
    /// The control word is verbatim, the tag word collapsed, `TOP` restored from status bits 13-11; pointer/opcode fields are ignored.
    /// Data registers are untouched (`FRSTOR` restores those).
    pub(super) fn handle_fldenv(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let wide = Self::fpu_env_is_32bit(instruction, "fldenv")?;
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let stride = if wide { 4 } else { 2 };

        let cw = self
            .builder
            .ins()
            .load(types::I16, self.guest_flags, ptr, 0);
        let sw = self
            .builder
            .ins()
            .load(types::I16, self.guest_flags, ptr, stride);
        let tw = self
            .builder
            .ins()
            .load(types::I16, self.guest_flags, ptr, stride * 2);

        let ctx = self.fpu_ctx_ptr();
        let cw_off = std::mem::offset_of!(RegisterContext, fpu_cw) as i32;
        let sw_off = std::mem::offset_of!(RegisterContext, fpu_sw) as i32;
        self.ctx_store(cw, ctx, cw_off);
        self.ctx_store(sw, ctx, sw_off);

        let sw32 = self.builder.ins().uextend(types::I32, sw);
        let top = self.builder.ins().ushr_imm_u(sw32, 11);
        let top = self.builder.ins().band_imm_u(top, 7);
        self.fpu_store_top(top);

        let tw32 = self.builder.ins().uextend(types::I32, tw);
        let abridged = self.fpu_collapse_tag_word(tw32);
        self.fpu_store_tag(abridged);
        Ok(())
    }

    /// FNCLEX - clear the exception flags (bits 7-0) and busy bit (15) of the status word; condition codes and `TOP` survive.
    pub(super) fn handle_fnclex(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let ctx = self.fpu_ctx_ptr();
        let sw_off = std::mem::offset_of!(RegisterContext, fpu_sw) as i32;
        let sw = self.ctx_load(types::I16, ctx, sw_off);
        let cleared = self.builder.ins().band_imm_u(sw, !0x80FF);
        self.ctx_store(cleared, ctx, sw_off);
        Ok(())
    }

    /// FNINIT - reset the FPU: control word to [`X87_CW_RESET`], status word (and `TOP`) to zero, every register tagged empty; data is kept.
    pub(super) fn handle_fninit(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let ctx = self.fpu_ctx_ptr();
        let cw = self.builder.ins().iconst(types::I16, X87_CW_RESET as i64);
        let zero = self.builder.ins().iconst(types::I16, 0);
        let cw_off = std::mem::offset_of!(RegisterContext, fpu_cw) as i32;
        let sw_off = std::mem::offset_of!(RegisterContext, fpu_sw) as i32;
        let top_off = std::mem::offset_of!(RegisterContext, fpu_top) as i32;
        let tag_off = std::mem::offset_of!(RegisterContext, fpu_tag) as i32;
        self.ctx_store(cw, ctx, cw_off);
        self.ctx_store(zero, ctx, sw_off);
        self.ctx_store(zero, ctx, top_off);
        self.ctx_store(zero, ctx, tag_off);
        Ok(())
    }
}
