//! Eager condition-flag updates; the finished SSA pass removes unused computations.
//!
//! PF and AF are stored as source bytes and folded into booleans at their readers.

use crate::arch::x86_64::lazy_flags::Op;
use crate::arch::x86_64::semantics::bitops::ShiftCount;
use crate::lifter::{Lifter, X86Flag};
use cranelift::prelude::*;
use iced_x86::Instruction;

/// The operands the last instruction to write every condition flag computed them from.
/// Lets a condition compare them directly instead of recombining the stored flag bytes.
#[derive(Debug, Clone, Copy)]
pub enum FlagOrigin {
    /// `lhs - rhs`: CF, ZF, SF and OF.
    Sub { lhs: Value, rhs: Value, res: Value },
    /// CF = OF = 0; ZF and SF from `res`.
    Logical { res: Value },
    /// ZF and SF from `res`; CF and OF are not a function of it alone.
    Result { res: Value },
}

impl FlagOrigin {
    pub fn result(self) -> Value {
        match self {
            FlagOrigin::Sub { res, .. }
            | FlagOrigin::Logical { res }
            | FlagOrigin::Result { res } => res,
        }
    }
}

impl<'a> Lifter<'a> {
    /// The origin of the current flags, if recorded in the block being emitted.
    pub(super) fn flag_origin(&self) -> Option<FlagOrigin> {
        let (block, origin) = self.state.flag_origin?;
        (self.builder.current_block() == Some(block)).then_some(origin)
    }

    /// Record `origin` for the flags just written; any later flag write forgets it.
    fn note_flag_origin(&mut self, origin: FlagOrigin) {
        self.state.flag_origin = self.builder.current_block().map(|block| (block, origin));
    }

    /// The byte PF is the parity of: the low byte of `res`, unchanged; the fold happens at the reader ([`Lifter::get_flag`]).
    fn parity_source(&mut self, res: Value) -> Value {
        if self.builder.func.dfg.value_type(res) == types::I8 {
            res
        } else {
            self.builder.ins().ireduce(types::I8, res)
        }
    }

    /// The byte AF is bit 4 of `lhs ^ rhs ^ res`; the shift and mask are the reader's.
    fn auxiliary_source(&mut self, lhs: Value, rhs: Value, res: Value) -> Value {
        let lhs_xor_rhs = self.builder.ins().bxor(lhs, rhs);
        let af_xor = self.builder.ins().bxor(lhs_xor_rhs, res);
        if self.builder.func.dfg.value_type(af_xor) == types::I8 {
            af_xor
        } else {
            self.builder.ins().ireduce(types::I8, af_xor)
        }
    }

    /// ZF, SF, AF and PF: derived from operands and result alone, unlike CF/OF which [`Spec::IntegerOverflowFlags`] takes from the machine.
    ///
    /// [`Spec::IntegerOverflowFlags`]: crate::core::specialize::Spec::IntegerOverflowFlags
    fn update_flags_zsap(
        &mut self,
        lhs: Value,
        rhs: Value,
        res: Value,
        size: usize,
    ) -> crate::Result<()> {
        let bit_width = (size * 8) as i64;

        if self.flag_needed(X86Flag::Zero) {
            let zf = self.builder.ins().icmp_imm_s(IntCC::Equal, res, 0);
            self.set_flag(X86Flag::Zero, zf)?;
        }

        if self.flag_needed(X86Flag::Sign) {
            let sf = self.builder.ins().ushr_imm_u(res, bit_width - 1);
            self.set_flag(X86Flag::Sign, sf)?;
        }

        // AF is the carry out of bit 3; right for ADC/SBB since the carry-in only reaches bit 0.
        if self.flag_needed(X86Flag::Auxiliary) {
            let af = self.auxiliary_source(lhs, rhs, res);
            self.set_flag_source(X86Flag::Auxiliary, af)?;
        }

        if self.flag_needed(X86Flag::Parity) {
            let pf = self.parity_source(res);
            self.set_flag_source(X86Flag::Parity, pf)?;
        }

        Ok(())
    }

    /// OF for an add-shaped operation: `((lhs ^ res) & (rhs ^ res)) >> (w-1)`,
    /// i.e. both operands' signs differ from the result's.
    fn update_overflow_add(
        &mut self,
        lhs: Value,
        rhs: Value,
        res: Value,
        size: usize,
    ) -> crate::Result<()> {
        if !self.flag_needed(X86Flag::Overflow) {
            return Ok(());
        }
        let xor1 = self.builder.ins().bxor(lhs, res);
        let xor2 = self.builder.ins().bxor(rhs, res);
        let and = self.builder.ins().band(xor1, xor2);
        let of = self.builder.ins().ushr_imm_u(and, (size * 8 - 1) as i64);
        self.set_flag(X86Flag::Overflow, of)
    }

    /// OF for a subtract-shaped operation: `((lhs ^ rhs) & (lhs ^ res)) >> (w-1)`,
    /// i.e. the operands' signs differ and the result took the subtrahend's.
    fn update_overflow_sub(
        &mut self,
        lhs: Value,
        rhs: Value,
        res: Value,
        size: usize,
    ) -> crate::Result<()> {
        if !self.flag_needed(X86Flag::Overflow) {
            return Ok(());
        }
        let xor1 = self.builder.ins().bxor(lhs, rhs);
        let xor2 = self.builder.ins().bxor(lhs, res);
        let and = self.builder.ins().band(xor1, xor2);
        let of = self.builder.ins().ushr_imm_u(and, (size * 8 - 1) as i64);
        self.set_flag(X86Flag::Overflow, of)
    }

    /// STC - set carry flag.
    pub(super) fn handle_stc(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let one = self.builder.ins().iconst(types::I8, 1);
        self.set_flag(X86Flag::Carry, one)
    }

    /// CLC - clear carry flag.
    pub(super) fn handle_clc(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let zero = self.builder.ins().iconst(types::I8, 0);
        self.set_flag(X86Flag::Carry, zero)
    }

    /// CMC - complement (toggle) carry flag.
    pub(super) fn handle_cmc(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let cf = self.builder.use_var(self.state.flags[&X86Flag::Carry]);
        let one = self.builder.ins().iconst(types::I8, 1);
        let toggled = self.builder.ins().bxor(cf, one);
        self.set_flag(X86Flag::Carry, toggled)
    }

    /// STD - set direction flag (string ops decrement RSI/RDI).
    pub(super) fn handle_std(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let one = self.builder.ins().iconst(types::I8, 1);
        self.set_flag(X86Flag::Direction, one)
    }

    /// CLD - clear direction flag (string ops increment RSI/RDI).
    pub(super) fn handle_cld(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let zero = self.builder.ins().iconst(types::I8, 0);
        self.set_flag(X86Flag::Direction, zero)
    }

    /// The flags an `ADD` writes given a computed sum; the portable definition behind [`Lifter::add_with_flags`].
    pub fn update_flags_add(
        &mut self,
        lhs: Value,
        rhs: Value,
        res: Value,
        size: usize,
    ) -> crate::Result<()> {
        if self.flag_needed(X86Flag::Carry) {
            let cf = self.builder.ins().icmp(IntCC::UnsignedLessThan, res, lhs);
            self.set_flag(X86Flag::Carry, cf)?;
        }
        self.update_overflow_add(lhs, rhs, res, size)?;
        self.update_flags_zsap(lhs, rhs, res, size)
    }

    /// The flags a `SUB` writes given a computed difference; see [`Lifter::sub_with_flags`].
    pub fn update_flags_sub(
        &mut self,
        lhs: Value,
        rhs: Value,
        res: Value,
        size: usize,
    ) -> crate::Result<()> {
        if self.flag_needed(X86Flag::Carry) {
            let cf = self.builder.ins().icmp(IntCC::UnsignedLessThan, lhs, rhs);
            self.set_flag(X86Flag::Carry, cf)?;
        }
        self.update_overflow_sub(lhs, rhs, res, size)?;
        self.update_flags_zsap(lhs, rhs, res, size)
    }

    /// `lhs + rhs` and every flag an `ADD` writes (`ADD`, `XADD` and their locked forms).
    pub fn add_with_flags(&mut self, lhs: Value, rhs: Value, size: usize) -> crate::Result<Value> {
        let res = match self.try_native_add_flags(lhs, rhs)? {
            Some(res) => {
                self.update_flags_zsap(lhs, rhs, res, size)?;
                res
            }
            None => {
                let res = self.builder.ins().iadd(lhs, rhs);
                self.update_flags_add(lhs, rhs, res, size)?;
                res
            }
        };
        self.note_flag_origin(FlagOrigin::Result { res });
        self.note_lazy_op(Op::Add, lhs, rhs, size);
        Ok(res)
    }

    /// `lhs - rhs` and every flag a `SUB` writes (`SUB`, `CMP`, `NEG`, `CMPXCHG`'s compare, locked forms).
    pub fn sub_with_flags(&mut self, lhs: Value, rhs: Value, size: usize) -> crate::Result<Value> {
        let res = match self.try_native_sub_flags(lhs, rhs)? {
            Some(res) => {
                self.update_flags_zsap(lhs, rhs, res, size)?;
                res
            }
            None => {
                let res = self.builder.ins().isub(lhs, rhs);
                self.update_flags_sub(lhs, rhs, res, size)?;
                res
            }
        };
        self.note_flag_origin(FlagOrigin::Sub { lhs, rhs, res });
        self.note_lazy_op(Op::Sub, lhs, rhs, size);
        Ok(res)
    }

    /// `lhs ± 1` and every flag an `INC`/`DEC` writes (all but CF); `rhs` is the constant one in the operand's type.
    pub fn inc_dec_with_flags(
        &mut self,
        lhs: Value,
        rhs: Value,
        is_add: bool,
        size: usize,
    ) -> crate::Result<Value> {
        let res = match self.try_native_inc_dec_flags(lhs, rhs, is_add)? {
            Some(res) => {
                self.update_flags_zsap(lhs, rhs, res, size)?;
                res
            }
            None => {
                let res = if is_add {
                    self.builder.ins().iadd(lhs, rhs)
                } else {
                    self.builder.ins().isub(lhs, rhs)
                };
                self.update_flags_inc_dec(lhs, rhs, res, is_add, size)?;
                res
            }
        };
        self.note_flag_origin(FlagOrigin::Result { res });
        let op = if is_add { Op::Add } else { Op::Sub };
        self.note_lazy_op(op, lhs, rhs, size);
        Ok(res)
    }

    /// `lhs + rhs + cf_in` (`is_adc`) or `lhs - rhs - cf_in`, and every flag an `ADC`/`SBB` writes.
    /// `cf_in` is pre-widened; the carry out is built only when CF is read.
    /// No backend lowers `uadd_overflow_cin`/`usub_overflow_bin`, so the chain is two ordinary overflow ops.
    pub fn adc_sbb_with_flags(
        &mut self,
        lhs: Value,
        rhs: Value,
        cf_in: Value,
        is_adc: bool,
        size: usize,
    ) -> crate::Result<Value> {
        let want_carry = self.flag_needed(X86Flag::Carry);
        let (res, cf_out) = match self.try_native_adc_sbb_flags(lhs, rhs, cf_in, is_adc)? {
            Some((res, cf_out)) => (res, Some(cf_out)),
            None => self.adc_sbb_portable(lhs, rhs, cf_in, is_adc, want_carry),
        };
        if let Some(cf_out) = cf_out {
            self.set_flag(X86Flag::Carry, cf_out)?;
        }
        if is_adc {
            self.update_overflow_add(lhs, rhs, res, size)?;
        } else {
            self.update_overflow_sub(lhs, rhs, res, size)?;
        }
        self.update_flags_zsap(lhs, rhs, res, size)?;
        Ok(res)
    }

    /// `lhs * rhs` truncated, with the flags of the two- and three-operand `IMUL`.
    /// CF and OF both mean "the full signed product did not fit"; ZF/SF/AF/PF are left as they were.
    pub fn imul_with_flags(&mut self, lhs: Value, rhs: Value, size: usize) -> crate::Result<Value> {
        if let Some(res) = self.try_native_imul_flags(lhs, rhs)? {
            return Ok(res);
        }
        let res = self.builder.ins().imul(lhs, rhs);
        if self.flag_needed(X86Flag::Carry) || self.flag_needed(X86Flag::Overflow) {
            // Overflowed when the high half is not the sign extension of the low half.
            let hi = self.builder.ins().smulhi(lhs, rhs);
            let sign_ext = self.builder.ins().sshr_imm_u(res, (size * 8 - 1) as i64);
            let of_cf = self.builder.ins().icmp(IntCC::NotEqual, sign_ext, hi);
            self.set_flag(X86Flag::Carry, of_cf)?;
            self.set_flag(X86Flag::Overflow, of_cf)?;
        }
        Ok(res)
    }

    /// `lhs + rhs + cf_in` / `lhs - rhs - cf_in` with no flags read or written.
    /// The locked retry loop needs flags only for the winning iteration.
    pub(super) fn adc_sbb_value(
        &mut self,
        lhs: Value,
        rhs: Value,
        cf_in: Value,
        is_adc: bool,
    ) -> Value {
        if is_adc {
            let tmp = self.builder.ins().iadd(lhs, rhs);
            self.builder.ins().iadd(tmp, cf_in)
        } else {
            let tmp = self.builder.ins().isub(lhs, rhs);
            self.builder.ins().isub(tmp, cf_in)
        }
    }

    /// The portable two-step `ADC`/`SBB`; fallback for [`Lifter::adc_sbb_with_flags`].
    fn adc_sbb_portable(
        &mut self,
        lhs: Value,
        rhs: Value,
        cf_in: Value,
        is_adc: bool,
        want_carry: bool,
    ) -> (Value, Option<Value>) {
        if is_adc {
            let tmp = self.builder.ins().iadd(lhs, rhs);
            let res = self.builder.ins().iadd(tmp, cf_in);
            if !want_carry {
                return (res, None);
            }
            let c1 = self.builder.ins().icmp(IntCC::UnsignedLessThan, tmp, lhs);
            let c2 = self.builder.ins().icmp(IntCC::UnsignedLessThan, res, tmp);
            (res, Some(self.builder.ins().bor(c1, c2)))
        } else {
            let tmp = self.builder.ins().isub(lhs, rhs);
            let res = self.builder.ins().isub(tmp, cf_in);
            if !want_carry {
                return (res, None);
            }
            let b1 = self.builder.ins().icmp(IntCC::UnsignedLessThan, lhs, rhs);
            let b2 = self.builder.ins().icmp(IntCC::UnsignedLessThan, tmp, cf_in);
            (res, Some(self.builder.ins().bor(b1, b2)))
        }
    }

    /// The flags of `AND`/`OR`/`XOR`/`TEST`: CF = OF = AF = 0, ZF/SF/PF from `res`.
    pub fn update_flags_logical(&mut self, res: Value, size: usize) -> crate::Result<()> {
        let bit_width = (size * 8) as i64;

        if self.flag_needed(X86Flag::Zero) {
            let zf = self.builder.ins().icmp_imm_s(IntCC::Equal, res, 0);
            self.set_flag(X86Flag::Zero, zf)?;
        }

        if self.flag_needed(X86Flag::Sign) {
            let sf = self.builder.ins().ushr_imm_u(res, bit_width - 1);
            self.set_flag(X86Flag::Sign, sf)?;
        }

        // Carry and Overflow are always cleared for logical ops
        if self.flag_needed(X86Flag::Carry) || self.flag_needed(X86Flag::Overflow) {
            let zero = self.builder.ins().iconst(types::I8, 0);
            self.set_flag(X86Flag::Carry, zero)?;
            self.set_flag(X86Flag::Overflow, zero)?;
        }

        if self.flag_needed(X86Flag::Parity) {
            let pf = self.parity_source(res);
            self.set_flag_source(X86Flag::Parity, pf)?;
        }

        // Undefined by Intel; cleared, as QEMU does, so the previous AF is not kept alive.
        if self.flag_needed(X86Flag::Auxiliary) {
            let zero = self.builder.ins().iconst(types::I8, 0);
            self.set_flag_source(X86Flag::Auxiliary, zero)?;
        }

        self.note_flag_origin(FlagOrigin::Logical { res });
        // `res + 0` has CF, OF and AF clear and ZF, SF and PF from `res`, as a logical operation.
        let res_type = self.builder.func.dfg.value_type(res);
        let zero = self.builder.ins().iconst(res_type, 0);
        self.note_lazy_op(Op::Add, res, zero, size);
        Ok(())
    }

    /// The flags an `ADC` writes given a result and carry-out; portable, see [`Lifter::adc_sbb_with_flags`].
    pub fn update_flags_adc(
        &mut self,
        lhs: Value,
        rhs: Value,
        res: Value,
        cf_out: Value,
        size: usize,
    ) -> crate::Result<()> {
        self.set_flag(X86Flag::Carry, cf_out)?;
        self.update_overflow_add(lhs, rhs, res, size)?;
        self.update_flags_zsap(lhs, rhs, res, size)
    }

    /// The flags an `SBB` writes given a result and borrow-out; portable, see [`Lifter::adc_sbb_with_flags`].
    pub fn update_flags_sbb(
        &mut self,
        lhs: Value,
        rhs: Value,
        res: Value,
        cf_out: Value,
        size: usize,
    ) -> crate::Result<()> {
        self.set_flag(X86Flag::Carry, cf_out)?;
        self.update_overflow_sub(lhs, rhs, res, size)?;
        self.update_flags_zsap(lhs, rhs, res, size)
    }

    /// The flags an `INC`/`DEC` writes (all but CF); see [`Lifter::inc_dec_with_flags`].
    pub fn update_flags_inc_dec(
        &mut self,
        lhs: Value,
        rhs: Value,
        res: Value,
        is_add: bool,
        size: usize,
    ) -> crate::Result<()> {
        if is_add {
            self.update_overflow_add(lhs, rhs, res, size)?;
        } else {
            self.update_overflow_sub(lhs, rhs, res, size)?;
        }
        self.update_flags_zsap(lhs, rhs, res, size)
    }

    /// Flags for SHL/SHR/SAR/SHLD/SHRD: `orig` pre-shift destination, `res` result, `cf_bit` last bit shifted out, `size` bytes.
    /// A zero masked count affects no flags; only a count known only at run time needs the old ones.
    /// OF is defined only for count == 1 (the sign changed: `MSB(orig) ^ MSB(res)`); cleared for larger counts.
    /// AF is undefined and cleared, as QEMU does.
    pub fn update_flags_shift(
        &mut self,
        orig: Value,
        res: Value,
        cf_bit: Value,
        count: ShiftCount,
        size: usize,
    ) -> crate::Result<()> {
        let count_is_zero = match count {
            ShiftCount::Static { count: 0, .. } => return Ok(()),
            ShiftCount::Static { .. } => None,
            ShiftCount::Dynamic(count) => {
                Some(self.builder.ins().icmp_imm_s(IntCC::Equal, count, 0))
            }
        };
        let bit_width = (size * 8) as i64;

        let zf = self.builder.ins().icmp_imm_s(IntCC::Equal, res, 0);
        let sign = self.builder.ins().ushr_imm_u(res, bit_width - 1);
        let sf = self.narrow_to(types::I8, sign);
        let cf = self.narrow_to(types::I8, cf_bit);
        let of = self.shift_overflow(orig, res, count, bit_width);
        for (flag, new) in [
            (X86Flag::Zero, zf),
            (X86Flag::Sign, sf),
            (X86Flag::Carry, cf),
            (X86Flag::Overflow, of),
        ] {
            if self.flag_needed(flag) {
                let value = self.unless_count_zero(count_is_zero, flag, new);
                self.set_flag(flag, value)?;
            }
        }

        let pf = self.parity_source(res);
        let af = self.builder.ins().iconst(types::I8, 0);
        for (flag, new) in [(X86Flag::Parity, pf), (X86Flag::Auxiliary, af)] {
            if self.flag_needed(flag) {
                let value = self.unless_count_zero(count_is_zero, flag, new);
                self.set_flag_source(flag, value)?;
            }
        }
        if count_is_zero.is_none() {
            self.note_flag_origin(FlagOrigin::Result { res });
        }
        Ok(())
    }

    /// A shift's OF: the sign change for a count of one, else zero.
    fn shift_overflow(
        &mut self,
        orig: Value,
        res: Value,
        count: ShiftCount,
        bit_width: i64,
    ) -> Value {
        let zero = self.builder.ins().iconst(types::I8, 0);
        if let ShiftCount::Static { count, .. } = count
            && count != 1
        {
            return zero;
        }
        let sign_xor = self.builder.ins().bxor(orig, res);
        let sign_change_w = self.builder.ins().ushr_imm_u(sign_xor, bit_width - 1);
        let sign_change = self.narrow_to(types::I8, sign_change_w);
        match count {
            ShiftCount::Static { .. } => sign_change,
            ShiftCount::Dynamic(count) => {
                let is_one = self.builder.ins().icmp_imm_s(IntCC::Equal, count, 1);
                self.builder.ins().select(is_one, sign_change, zero)
            }
        }
    }

    /// `new`, or the stored value of `flag` (its raw source, for PF/AF) when the count is zero.
    fn unless_count_zero(
        &mut self,
        count_is_zero: Option<Value>,
        flag: X86Flag,
        new: Value,
    ) -> Value {
        match count_is_zero {
            None => new,
            Some(is_zero) => {
                let old = self.builder.use_var(self.state.flags[&flag]);
                self.builder.ins().select(is_zero, old, new)
            }
        }
    }
}
