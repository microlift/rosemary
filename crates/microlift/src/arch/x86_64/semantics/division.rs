use crate::MicroliftError;
use crate::arch::x86_64::semantics::helpers::size_to_type;
use crate::context::ExitReason;
use crate::lifter::Lifter;
use cranelift::prelude::*;
use iced_x86::{Instruction, Register};

const DIGIT_BITS: i64 = 32;
const DIGIT_MASK: i64 = 0xffff_ffff;

impl<'a> Lifter<'a> {
    /// IDIV - signed divide, full `high:low` dividend.
    /// 8-bit:  AL = AX / r/m8, AH = AX % r/m8
    /// 16-bit: AX = DX:AX / r/m16, DX = DX:AX % r/m16
    /// 32/64:  EDX:EAX / r/m32 and RDX:RAX / r/m64 respectively.
    pub(super) fn handle_idiv(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.emit_division(instruction, true)
    }

    /// DIV - unsigned divide (same `high:low` dividend layout as IDIV).
    pub(super) fn handle_div(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.emit_division(instruction, false)
    }

    /// The `(low_acc, high_acc)` for DIV/IDIV of `size`: dividend `high:low` (e.g. `DX:AX`).
    fn div_regs(size: usize) -> Option<(Register, Register)> {
        match size {
            1 => Some((Register::AL, Register::AH)),
            2 => Some((Register::AX, Register::DX)),
            4 => Some((Register::EAX, Register::EDX)),
            8 => Some((Register::RAX, Register::RDX)),
            _ => None,
        }
    }

    /// Shared DIV/IDIV lowering with #DE checks.
    ///
    /// A dividend that fits the operand width (`CQO`/`CDQ` or a zeroed high half) divides natively at that width;
    /// anything else takes the double-width path. A zero divisor or a quotient that does not fit branches to a
    /// [`ExitReason::DivideError`] VM exit at the faulting instruction, before any result is committed.
    /// [`Optimization::UnsafeImpreciseDivisionExceptions`] drops the guards; see [`Lifter::divide_error_checks`].
    ///
    /// [`Optimization::UnsafeImpreciseDivisionExceptions`]:
    ///     crate::core::optimize::Optimization::UnsafeImpreciseDivisionExceptions
    fn emit_division(&mut self, instruction: &Instruction, signed: bool) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let (low, high) =
            Self::div_regs(size).ok_or_else(|| MicroliftError::UnsupportedInstruction {
                mnemonic: format!("div-size-{}", size),
            })?;
        let ty = size_to_type(size);
        let bits = (size * 8) as i64;

        let divisor = self.read_operand(instruction, 0, size)?;
        let lo = self.get_reg_val(low)?;
        let hi = self.get_reg_val(high)?;

        let fault = self
            .divide_error_checks()
            .then(|| self.builder.create_block());
        if let Some(fault) = fault {
            let by_zero = self.builder.ins().icmp_imm_s(IntCC::Equal, divisor, 0);
            self.fault_if(by_zero, fault);
        }

        let narrow = self.builder.create_block();
        let wide = self.builder.create_block();
        let merge = self.builder.create_block();
        self.builder.append_block_param(merge, ty);
        self.builder.append_block_param(merge, ty);

        let high_of_narrow = if signed {
            self.builder.ins().sshr_imm_u(lo, bits - 1)
        } else {
            self.builder.ins().iconst(ty, 0)
        };
        let fits = self.builder.ins().icmp(IntCC::Equal, hi, high_of_narrow);
        self.builder.ins().brif(fits, narrow, &[], wide, &[]);

        self.builder.switch_to_block(narrow);
        self.builder.seal_block(narrow);
        let (q, r) = self.emit_narrow_divmod(lo, divisor, signed, fault);
        self.builder.ins().jump(merge, &[q.into(), r.into()]);

        self.builder.switch_to_block(wide);
        self.builder.seal_block(wide);
        let (q, r) = if size == 8 {
            self.emit_wide_divmod64(hi, lo, divisor, signed, fault)
        } else {
            self.emit_wide_divmod(hi, lo, divisor, signed, fault)
        };
        self.builder.ins().jump(merge, &[q.into(), r.into()]);

        if let Some(fault) = fault {
            self.builder.switch_to_block(fault);
            self.builder.seal_block(fault);
            self.emit_divide_error(instruction)?;
        }

        self.builder.switch_to_block(merge);
        self.builder.seal_block(merge);
        let quot = self.builder.block_params(merge)[0];
        let rem = self.builder.block_params(merge)[1];
        self.set_reg_val(low, quot)?;
        self.set_reg_val(high, rem)?;
        // DIV/IDIV leave the arithmetic flags undefined per the x86 manual.
        self.block_terminated = false;
        Ok(())
    }

    /// Branch to `fault` when `cond` holds; the builder continues on the other edge.
    fn fault_if(&mut self, cond: Value, fault: Block) {
        let ok = self.builder.create_block();
        self.builder.ins().brif(cond, fault, &[], ok, &[]);
        self.builder.switch_to_block(ok);
        self.builder.seal_block(ok);
    }

    /// `n - q * d`, the remainder of a division that produced `q` (one multiply-subtract instead of a second divide).
    fn remainder_of(&mut self, n: Value, q: Value, d: Value) -> Value {
        let product = self.builder.ins().imul(q, d);
        self.builder.ins().isub(n, product)
    }

    /// `MIN / -1` is the one native signed division that overflows. With guards it faults; without, dividing by 1
    /// instead gives the truncated quotient (`MIN`) and remainder (0) x86 would have produced.
    fn guard_signed_overflow(&mut self, n: Value, d: Value, fault: Option<Block>) -> Value {
        let ty = self.builder.func.dfg.value_type(n);
        let min = i64::MIN >> (64 - ty.bits());
        // `(n ^ MIN) | (d + 1)` is zero only for `MIN / -1`: one test instead of two compares and an `and`.
        let n_from_min = self.builder.ins().bxor_imm_s(n, min);
        let d_from_neg_one = self.builder.ins().iadd_imm_s(d, 1);
        let either = self.builder.ins().bor(n_from_min, d_from_neg_one);
        let overflow = self.builder.ins().icmp_imm_s(IntCC::Equal, either, 0);
        match fault {
            Some(fault) => {
                self.fault_if(overflow, fault);
                d
            }
            None => {
                let one = self.builder.ins().iconst(ty, 1);
                self.builder.ins().select(overflow, one, d)
            }
        }
    }

    /// The dividend fits the operand width, so the quotient fits too unless it is `MIN / -1`.
    fn emit_narrow_divmod(
        &mut self,
        n: Value,
        d: Value,
        signed: bool,
        fault: Option<Block>,
    ) -> (Value, Value) {
        let (q, d) = if signed {
            let d = self.guard_signed_overflow(n, d, fault);
            (self.builder.ins().sdiv(n, d), d)
        } else {
            (self.builder.ins().udiv(n, d), d)
        };
        (q, self.remainder_of(n, q, d))
    }

    /// `high:low / d` for 8/16/32-bit operands, divided natively at twice the width.
    fn emit_wide_divmod(
        &mut self,
        hi: Value,
        lo: Value,
        d: Value,
        signed: bool,
        fault: Option<Block>,
    ) -> (Value, Value) {
        let ty = self.builder.func.dfg.value_type(lo);
        let wide_ty = ty.double_width().expect("operand below 64 bits");
        let lo_w = self.builder.ins().uextend(wide_ty, lo);
        let hi_w = self.builder.ins().uextend(wide_ty, hi);
        let hi_shifted = self.builder.ins().ishl_imm_u(hi_w, ty.bits() as i64);
        let n = self.builder.ins().bor(hi_shifted, lo_w);

        let (q, d_w) = if signed {
            let d_w = self.builder.ins().sextend(wide_ty, d);
            let d_w = self.guard_signed_overflow(n, d_w, fault);
            let q = self.builder.ins().sdiv(n, d_w);
            if let Some(fault) = fault {
                let q_narrow = self.builder.ins().ireduce(ty, q);
                let q_back = self.builder.ins().sextend(wide_ty, q_narrow);
                let overflow = self.builder.ins().icmp(IntCC::NotEqual, q_back, q);
                self.fault_if(overflow, fault);
            }
            (q, d_w)
        } else {
            if let Some(fault) = fault {
                let overflow = self
                    .builder
                    .ins()
                    .icmp(IntCC::UnsignedGreaterThanOrEqual, hi, d);
                self.fault_if(overflow, fault);
            }
            let d_w = self.builder.ins().uextend(wide_ty, d);
            (self.builder.ins().udiv(n, d_w), d_w)
        };
        let r = self.remainder_of(n, q, d_w);
        let q = self.builder.ins().ireduce(ty, q);
        let r = self.builder.ins().ireduce(ty, r);
        (q, r)
    }

    /// `high:low / d` for 64-bit operands. The quotient fits 64 bits exactly when `|high:low| / 2^64 < |d|`, which
    /// is both the #DE test and [`Lifter::emit_udiv128by64`]'s precondition. Without guards the high half is reduced
    /// modulo `|d|` first, so an overflowing quotient is truncated like the narrower widths.
    fn emit_wide_divmod64(
        &mut self,
        hi: Value,
        lo: Value,
        d: Value,
        signed: bool,
        fault: Option<Block>,
    ) -> (Value, Value) {
        if !signed {
            let hi = self.reduce_high_digit(hi, d, fault);
            return self.emit_udiv128by64(hi, lo, d);
        }

        let n_neg = self.builder.ins().icmp_imm_s(IntCC::SignedLessThan, hi, 0);
        let n = self.builder.ins().iconcat(lo, hi);
        let neg_n = self.builder.ins().ineg(n);
        let abs_n = self.builder.ins().select(n_neg, neg_n, n);
        let (abs_lo, abs_hi) = self.builder.ins().isplit(abs_n);
        let d_neg = self.builder.ins().icmp_imm_s(IntCC::SignedLessThan, d, 0);
        let neg_d = self.builder.ins().ineg(d);
        let abs_d = self.builder.ins().select(d_neg, neg_d, d);

        let abs_hi = self.reduce_high_digit(abs_hi, abs_d, fault);
        let (uq, ur) = self.emit_udiv128by64(abs_hi, abs_lo, abs_d);

        let q_neg = self.builder.ins().bxor(n_neg, d_neg);
        if let Some(fault) = fault {
            // A negative quotient may reach 2^63, a positive one only 2^63 - 1.
            let q_neg_wide = self.builder.ins().uextend(types::I64, q_neg);
            let limit = self.builder.ins().iadd_imm_s(q_neg_wide, i64::MAX);
            let overflow = self
                .builder
                .ins()
                .icmp(IntCC::UnsignedGreaterThan, uq, limit);
            self.fault_if(overflow, fault);
        }
        let neg_uq = self.builder.ins().ineg(uq);
        let q = self.builder.ins().select(q_neg, neg_uq, uq);
        let neg_ur = self.builder.ins().ineg(ur);
        let r = self.builder.ins().select(n_neg, neg_ur, ur);
        (q, r)
    }

    /// Establish `hi < d` for [`Lifter::emit_udiv128by64`]: fault otherwise, or without guards drop the quotient
    /// bits above 64 by reducing `hi` modulo `d`.
    fn reduce_high_digit(&mut self, hi: Value, d: Value, fault: Option<Block>) -> Value {
        match fault {
            Some(fault) => {
                let overflow = self
                    .builder
                    .ins()
                    .icmp(IntCC::UnsignedGreaterThanOrEqual, hi, d);
                self.fault_if(overflow, fault);
                hi
            }
            None => self.builder.ins().urem(hi, d),
        }
    }

    /// Unsigned `u1:u0 / v` as `(quotient, remainder)`, requiring `u1 < v` so the quotient fits 64 bits.
    ///
    /// Knuth's algorithm D on 32-bit digits (Hacker's Delight `divlu`): normalize `v`, then estimate each quotient
    /// digit with one 64-bit divide. Each estimate is at most two too large, so both corrections are unrolled.
    fn emit_udiv128by64(&mut self, u1: Value, u0: Value, v: Value) -> (Value, Value) {
        let s = self.builder.ins().clz(v);
        let vn = self.builder.ins().ishl(v, s);
        let vn1 = self.builder.ins().ushr_imm_u(vn, DIGIT_BITS);
        let vn0 = self.builder.ins().band_imm_u(vn, DIGIT_MASK);

        // `u0 >> (64 - s)`, split so that `s == 0` shifts everything out; shift amounts wrap, so `!s` is `63 - s`.
        let u0_half = self.builder.ins().ushr_imm_u(u0, 1);
        let not_s = self.builder.ins().bnot(s);
        let carry = self.builder.ins().ushr(u0_half, not_s);
        let u1_shifted = self.builder.ins().ishl(u1, s);
        let un32 = self.builder.ins().bor(u1_shifted, carry);
        let un10 = self.builder.ins().ishl(u0, s);
        let un1 = self.builder.ins().ushr_imm_u(un10, DIGIT_BITS);
        let un0 = self.builder.ins().band_imm_u(un10, DIGIT_MASK);

        let q1 = self.estimate_quotient_digit(un32, vn1, vn0, un1);
        let un21 = self.next_partial_remainder(un32, un1, q1, vn);
        let q0 = self.estimate_quotient_digit(un21, vn1, vn0, un0);
        let r_normalized = self.next_partial_remainder(un21, un0, q0, vn);

        let q1_shifted = self.builder.ins().ishl_imm_u(q1, DIGIT_BITS);
        let q = self.builder.ins().bor(q1_shifted, q0);
        let r = self.builder.ins().ushr(r_normalized, s);
        (q, r)
    }

    /// `(rem:digit) - q * vn`, the partial remainder after quotient digit `q`; it is below `vn`, so wrapping is exact.
    fn next_partial_remainder(&mut self, rem: Value, digit: Value, q: Value, vn: Value) -> Value {
        let shifted = self.builder.ins().ishl_imm_u(rem, DIGIT_BITS);
        let n = self.builder.ins().bor(shifted, digit);
        self.remainder_of(n, q, vn)
    }

    /// One quotient digit of `(num:digit) / (vn1:vn0)`, estimated from `num / vn1` and corrected at most twice.
    fn estimate_quotient_digit(
        &mut self,
        num: Value,
        vn1: Value,
        vn0: Value,
        digit: Value,
    ) -> Value {
        let mut q = self.builder.ins().udiv(num, vn1);
        let mut rhat = self.remainder_of(num, q, vn1);
        let mut active = self.builder.ins().iconst(types::I8, 1);
        for _ in 0..2 {
            // `rhat < 2^32` whenever `active`, so `rhat:digit` does not overflow where it matters.
            let q_too_wide = self.builder.ins().icmp_imm_u(
                IntCC::UnsignedGreaterThanOrEqual,
                q,
                1 << DIGIT_BITS,
            );
            let product = self.builder.ins().imul(q, vn0);
            let rhat_shifted = self.builder.ins().ishl_imm_u(rhat, DIGIT_BITS);
            let bound = self.builder.ins().bor(rhat_shifted, digit);
            let q_too_big = self
                .builder
                .ins()
                .icmp(IntCC::UnsignedGreaterThan, product, bound);
            let too_big = self.builder.ins().bor(q_too_wide, q_too_big);
            let step = self.builder.ins().band(active, too_big);

            let step_wide = self.builder.ins().uextend(types::I64, step);
            q = self.builder.ins().isub(q, step_wide);
            let zero = self.builder.ins().iconst(types::I64, 0);
            let rhat_step = self.builder.ins().select(step, vn1, zero);
            rhat = self.builder.ins().iadd(rhat, rhat_step);
            let rhat_fits =
                self.builder
                    .ins()
                    .icmp_imm_u(IntCC::UnsignedLessThan, rhat, 1 << DIGIT_BITS);
            active = self.builder.ins().band(step, rhat_fits);
        }
        q
    }

    /// Whether `DIV`/`IDIV` still emit their #DE guards.
    ///
    /// [`Optimization::UnsafeImpreciseDivisionExceptions`] turns them off, giving up the fault protocol: an overflowing
    /// quotient is truncated and a zero divisor traps on the host. Only safe for a guest that never divides by zero.
    ///
    /// [`Optimization::UnsafeImpreciseDivisionExceptions`]:
    ///     crate::core::optimize::Optimization::UnsafeImpreciseDivisionExceptions
    fn divide_error_checks(&self) -> bool {
        !self
            .config
            .optimizations
            .allows(crate::core::optimize::Optimization::UnsafeImpreciseDivisionExceptions)
    }

    /// Emit a divide-error VM exit with the PC at the faulting `DIV`/`IDIV` (faults re-execute).
    fn emit_divide_error(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let rip_at = self.runtime_addr(instruction.ip());
        self.sync_to_context(Some(rip_at), ExitReason::DivideError)?;
        self.emit_host_return();
        self.block_terminated = true;
        Ok(())
    }
}
