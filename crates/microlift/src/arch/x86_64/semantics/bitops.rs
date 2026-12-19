use crate::MicroliftError;
use crate::arch::x86_64::semantics::helpers::{get_base_reg_64, size_to_type};
use crate::lifter::{Lifter, X86Flag};
use cranelift::prelude::*;
use iced_x86::{Instruction, OpKind, Register};

/// Which bitwise operation `logical_op` should emit.
enum LogicalOp {
    And,
    Or,
    Xor,
}

/// Which flavour of single-count shift `emit_shift` should emit.
enum ShiftKind {
    Left,
    RightLogical,
    RightArithmetic,
}

/// x86 masks a count to 5 bits, 6 for 64-bit operands.
fn shift_count_mask(ty: Type) -> u64 {
    if ty == types::I64 { 0x3F } else { 0x1F }
}

/// A masked shift or rotate count. A static one lets the flag update be settled while lifting.
#[derive(Clone, Copy)]
pub enum ShiftCount {
    Static { value: Value, count: u64 },
    Dynamic(Value),
}

impl ShiftCount {
    pub fn value(self) -> Value {
        match self {
            ShiftCount::Static { value, .. } | ShiftCount::Dynamic(value) => value,
        }
    }
}

impl<'a> Lifter<'a> {
    pub(super) fn handle_xor(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.logical_op(instruction, LogicalOp::Xor)
    }

    pub(super) fn handle_and(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.logical_op(instruction, LogicalOp::And)
    }

    pub(super) fn handle_or(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.logical_op(instruction, LogicalOp::Or)
    }

    /// Shared `AND`/`OR`/`XOR`: write the destination, then set the logical flags.
    fn logical_op(&mut self, instruction: &Instruction, op: LogicalOp) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        if matches!(op, LogicalOp::Xor) && Self::names_one_register_twice(instruction) {
            return self.zero_idiom(instruction, size);
        }
        let (place, dst, src) = self.read_binary_rmw(instruction, size)?;
        let result = match op {
            LogicalOp::And => self.builder.ins().band(dst, src),
            LogicalOp::Or => self.builder.ins().bor(dst, src),
            LogicalOp::Xor => self.builder.ins().bxor(dst, src),
        };
        self.write_place(place, result)?;
        self.update_flags_logical(result, size)
    }

    /// Whether operands 0 and 1 are the same register, as in `xor eax, eax`.
    pub(super) fn names_one_register_twice(instruction: &Instruction) -> bool {
        instruction.op0_kind() == OpKind::Register
            && instruction.op1_kind() == OpKind::Register
            && instruction.op0_register() == instruction.op1_register()
    }

    /// `xor r, r` / `sub r, r`: zero and the flags of a zero result, without reading `r`.
    /// Both leave CF = OF = SF = AF = 0, ZF = 1 and even parity, the logical flags of zero.
    pub(super) fn zero_idiom(&mut self, instruction: &Instruction, size: usize) -> crate::Result<()> {
        let zero = self.builder.ins().iconst(size_to_type(size), 0);
        self.write_operand(instruction, 0, zero)?;
        self.update_flags_logical(zero, size)
    }

    pub(super) fn handle_not(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (size, place, dst_val) = self.read_unary_rmw(instruction)?;
        let ty = size_to_type(size);
        let all_ones = self.builder.ins().iconst(ty, -1);
        let result = self.builder.ins().bxor(dst_val, all_ones);
        self.write_place(place, result)
    }

    pub(super) fn handle_test(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let (dst, src) = self.read_binary_operands(instruction, size)?;
        // TEST is an AND that keeps only the flags.
        let result = self.builder.ins().band(dst, src);
        self.update_flags_logical(result, size)
    }


    /// The masked shift/rotate count of operand `op_index`, as a value of `ty`.
    fn shift_count(
        &mut self,
        instruction: &Instruction,
        op_index: u32,
        ty: Type,
    ) -> crate::Result<ShiftCount> {
        let mask = shift_count_mask(ty);
        match self.operand_kind(instruction, op_index) {
            OpKind::Register => {
                let cl = self.get_reg_val(Register::CL)?;
                let cl = if ty == types::I8 {
                    cl
                } else {
                    self.builder.ins().uextend(ty, cl)
                };
                let masked = self.builder.ins().band_imm_u(cl, mask as i64);
                Ok(ShiftCount::Dynamic(masked))
            }
            OpKind::Immediate8
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64 => {
                let masked = u64::from(instruction.immediate8()) & mask;
                let value = self.builder.ins().iconst(ty, masked as i64);
                Ok(ShiftCount::Static { value, count: masked })
            }
            other => Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("shift-count-{op_index}-{other:?}"),
            }),
        }
    }

    pub(super) fn handle_shl(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.emit_shift(instruction, ShiftKind::Left)
    }

    pub(super) fn handle_shr(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.emit_shift(instruction, ShiftKind::RightLogical)
    }

    pub(super) fn handle_sar(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.emit_shift(instruction, ShiftKind::RightArithmetic)
    }

    /// Shared SHL/SHR/SAR lowering.
    /// x86 masks the count (5 bits, 6 for 64-bit) and a masked count `>=` the width is legal (0 or sign fill);
    /// Cranelift re-masks modulo the width, so the shift runs in a working type of at least 32 bits.
    fn emit_shift(&mut self, instruction: &Instruction, kind: ShiftKind) -> crate::Result<()> {
        let (size, place, val) = self.read_unary_rmw(instruction)?;
        let ty = size_to_type(size);
        let bit_width = (size * 8) as i64;
        let count = self.shift_count(instruction, 1, ty)?;

        let work_ty = if size < 4 { types::I32 } else { ty };
        let widen = work_ty != ty;

        // SAR needs sign extension so the shift and the CF (sign) bit are right.
        let val_w = if !widen {
            val
        } else if matches!(kind, ShiftKind::RightArithmetic) {
            self.builder.ins().sextend(work_ty, val)
        } else {
            self.builder.ins().uextend(work_ty, val)
        };
        let count_w = if !widen {
            count.value()
        } else {
            self.builder.ins().uextend(work_ty, count.value())
        };
        let one_w = self.builder.ins().iconst(work_ty, 1);

        let (shifted_w, cf_bit) = match kind {
            ShiftKind::Left => {
                let shifted = self.builder.ins().ishl(val_w, count_w);
                // CF = bit (width - count) of the original; for an over-wide count the wrap lands on a zero bit, which is correct.
                let bw = self.builder.ins().iconst(work_ty, bit_width);
                let cf_shift = self.builder.ins().isub(bw, count_w);
                let cf_raw = self.builder.ins().ushr(val_w, cf_shift);
                let cf = self.builder.ins().band(cf_raw, one_w);
                (shifted, cf)
            }
            ShiftKind::RightLogical => {
                let shifted = self.builder.ins().ushr(val_w, count_w);
                // CF = bit (count-1) of the original value.
                let cf_shift = self.builder.ins().isub(count_w, one_w);
                let cf_raw = self.builder.ins().ushr(val_w, cf_shift);
                let cf = self.builder.ins().band(cf_raw, one_w);
                (shifted, cf)
            }
            ShiftKind::RightArithmetic => {
                let shifted = self.builder.ins().sshr(val_w, count_w);
                // CF = bit (count-1) of the sign-extended value; counts past the width read the sign bit.
                let cf_shift = self.builder.ins().isub(count_w, one_w);
                let cf_raw = self.builder.ins().ushr(val_w, cf_shift);
                let cf = self.builder.ins().band(cf_raw, one_w);
                (shifted, cf)
            }
        };

        let result = if widen {
            self.builder.ins().ireduce(ty, shifted_w)
        } else {
            shifted_w
        };
        self.write_place(place, result)?;
        self.update_flags_shift(val, result, cf_bit, count, size)?;
        Ok(())
    }

    pub(super) fn handle_rol(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (size, place, val) = self.read_unary_rmw(instruction)?;
        let ty = size_to_type(size);
        let count = self.shift_count(instruction, 1, ty)?;
        let bits = self.builder.ins().iconst(ty, (size * 8) as i64);
        let right_count = self.builder.ins().isub(bits, count.value());
        let left = self.builder.ins().ishl(val, count.value());
        let right = self.builder.ins().ushr(val, right_count);
        let result = self.builder.ins().bor(left, right);
        self.write_place(place, result)?;
        // CF = low bit of result (the bit that rotated out of MSB).
        let one = self.builder.ins().iconst(ty, 1);
        let cf_bit = self.builder.ins().band(result, one);
        self.set_rotate_cf(cf_bit, count)?;
        // OF (defined only for count == 1): MSB(result) ^ CF.
        let msb = self.builder.ins().ushr_imm_u(result, (size * 8 - 1) as i64);
        let of1 = self.builder.ins().bxor(msb, cf_bit);
        self.set_rotate_of(of1, count)?;
        Ok(())
    }

    pub(super) fn handle_ror(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (size, place, val) = self.read_unary_rmw(instruction)?;
        let ty = size_to_type(size);
        let count = self.shift_count(instruction, 1, ty)?;
        let bits = self.builder.ins().iconst(ty, (size * 8) as i64);
        let left_count = self.builder.ins().isub(bits, count.value());
        let right = self.builder.ins().ushr(val, count.value());
        let left = self.builder.ins().ishl(val, left_count);
        let result = self.builder.ins().bor(right, left);
        self.write_place(place, result)?;
        // CF = MSB of result (the bit that rotated out of bit 0).
        let cf_bit = self.builder.ins().ushr_imm_u(result, (size * 8 - 1) as i64);
        self.set_rotate_cf(cf_bit, count)?;
        // OF (defined only for count == 1): XOR of the two top bits of result.
        let next = self.builder.ins().ushr_imm_u(result, (size * 8 - 2) as i64);
        let one = self.builder.ins().iconst(ty, 1);
        let next = self.builder.ins().band(next, one);
        let of1 = self.builder.ins().bxor(cf_bit, next);
        self.set_rotate_of(of1, count)?;
        Ok(())
    }

    /// Set CF from a rotate's carried-out bit, unless the masked `count` is 0 (no flags affected).
    fn set_rotate_cf(&mut self, cf_bit: Value, count: ShiftCount) -> crate::Result<()> {
        let new_cf = self.narrow_to(types::I8, cf_bit);
        let final_cf = match count {
            ShiftCount::Static { count: 0, .. } => return Ok(()),
            ShiftCount::Static { .. } => new_cf,
            ShiftCount::Dynamic(count) => {
                let old_cf = self.builder.use_var(self.state.flags[&X86Flag::Carry]);
                let is_zero = self.builder.ins().icmp_imm_s(IntCC::Equal, count, 0);
                self.builder.ins().select(is_zero, old_cf, new_cf)
            }
        };
        self.set_flag(X86Flag::Carry, final_cf)
    }

    /// Set OF from a single-bit rotate when the masked `count` is 1; otherwise untouched (undefined for counts > 1).
    fn set_rotate_of(&mut self, of_bit: Value, count: ShiftCount) -> crate::Result<()> {
        let new_of = self.narrow_to(types::I8, of_bit);
        let final_of = match count {
            ShiftCount::Static { count: 1, .. } => new_of,
            ShiftCount::Static { .. } => return Ok(()),
            ShiftCount::Dynamic(count) => {
                let old_of = self.builder.use_var(self.state.flags[&X86Flag::Overflow]);
                let is_one = self.builder.ins().icmp_imm_s(IntCC::Equal, count, 1);
                self.builder.ins().select(is_one, new_of, old_of)
            }
        };
        self.set_flag(X86Flag::Overflow, final_of)
    }

    /// A constant of width `ty` (value <= 64 bits); `I128` is a zero-extended `I64`.
    fn wide_const(&mut self, ty: Type, value: i64) -> Value {
        if ty == types::I128 {
            let lo = self.builder.ins().iconst(types::I64, value);
            self.builder.ins().uextend(types::I128, lo)
        } else {
            self.builder.ins().iconst(ty, value)
        }
    }

    /// RCR - Rotate through Carry Right.
    ///
    /// Rotates the `(N+1)`-bit value `CF:dst` right by the masked count, in a working type at least two bits wider than the operand:
    /// ```text
    ///   x          = (cf << N) | dst                (the N+1-bit value)
    ///   rotated     = (x >> c) | (cf << (N-c)) | (x << (N+1-c))
    ///   dst'        = rotated[N-1:0]
    ///   CF'         = rotated[N]
    /// ```
    ///
    /// The count is reduced modulo `N+1`. OF is defined only for single-bit rotates (XOR of the result's top two bits), else unchanged.
    pub(super) fn handle_rcr(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let n = (size * 8) as i64;

        // Working type, at least N+2 bits wide so no shift reaches its width.
        let work_ty = match size {
            1 => types::I16,
            2 => types::I32,
            4 => types::I64,
            8 => types::I128,
            _ => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("rcr-size-{}", size),
                });
            }
        };

        let place = self.resolve_place(instruction, 0)?;
        let val = self.read_place(place, size)?;
        let cf = self.builder.use_var(self.state.flags[&X86Flag::Carry]);
        let count = self.shift_count(instruction, 1, ty)?;

        let xval = self.builder.ins().uextend(work_ty, val);
        let cfw = self.builder.ins().uextend(work_ty, cf);
        let count_w = self.builder.ins().uextend(work_ty, count.value());

        // c = count mod N+1; a no-op for 32/64-bit (the mask suffices), which matters as there is no `urem.i128`.
        let np1 = self.wide_const(work_ty, n + 1);
        let c = if size <= 2 {
            self.builder.ins().urem(count_w, np1)
        } else {
            count_w
        };

        let n_w = self.wide_const(work_ty, n);
        let n_minus_c = self.builder.ins().isub(n_w, c);
        let np1_minus_c = self.builder.ins().isub(np1, c);

        let t_right = self.builder.ins().ushr(xval, c);
        let t_cf = self.builder.ins().ishl(cfw, n_minus_c);
        let t_left = self.builder.ins().ishl(xval, np1_minus_c);
        let rotated = {
            let lo = self.builder.ins().bor(t_right, t_cf);
            self.builder.ins().bor(lo, t_left)
        };

        let result = self.builder.ins().ireduce(ty, rotated);
        self.write_place(place, result)?;

        // CF' = bit N of the rotated value; also right for c == 0.
        let cf_shifted = self.builder.ins().ushr(rotated, n_w);
        let one_w = self.wide_const(work_ty, 1);
        let cf_bit = self.builder.ins().band(cf_shifted, one_w);
        self.set_flag(X86Flag::Carry, cf_bit)?;

        // OF for count == 1; `set_rotate_of` leaves it unchanged otherwise.
        let msb = self.builder.ins().ushr_imm_u(result, n - 1);
        let next = self.builder.ins().ushr_imm_u(result, n - 2);
        let one = self.builder.ins().iconst(ty, 1);
        let next = self.builder.ins().band(next, one);
        let of1 = self.builder.ins().bxor(msb, next);
        self.set_rotate_of(of1, count)?;
        Ok(())
    }

    pub(super) fn handle_rcl(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let n = (size * 8) as i64;

        let work_ty = match size {
            1 => types::I16,
            2 => types::I32,
            4 => types::I64,
            8 => types::I128,
            _ => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("rcl-size-{}", size),
                });
            }
        };

        let place = self.resolve_place(instruction, 0)?;
        let val = self.read_place(place, size)?;
        let cf = self.builder.use_var(self.state.flags[&X86Flag::Carry]);
        let count = self.shift_count(instruction, 1, ty)?;

        let xval = {
            let v = self.builder.ins().uextend(work_ty, val);
            let cfw = self.builder.ins().uextend(work_ty, cf);
            let cf_hi = self.builder.ins().ishl_imm_u(cfw, n);
            self.builder.ins().bor(v, cf_hi)
        };
        let count_w = self.builder.ins().uextend(work_ty, count.value());

        // c = count mod N+1; a no-op for 32/64-bit (the mask suffices), which matters as there is no `urem.i128`.
        let np1 = self.wide_const(work_ty, n + 1);
        let c = if size <= 2 {
            self.builder.ins().urem(count_w, np1)
        } else {
            count_w
        };

        // rotated = (x << c) | (x >> (N + 1 - c))
        let np1_minus_c = self.builder.ins().isub(np1, c);
        let t_left = self.builder.ins().ishl(xval, c);
        let t_right = self.builder.ins().ushr(xval, np1_minus_c);
        let rotated = self.builder.ins().bor(t_left, t_right);

        let result = self.builder.ins().ireduce(ty, rotated);
        self.write_place(place, result)?;

        // CF' = bit N of the rotated value; also right for c == 0.
        let n_w = self.wide_const(work_ty, n);
        let cf_shifted = self.builder.ins().ushr(rotated, n_w);
        let one_w = self.wide_const(work_ty, 1);
        let cf_bit = self.builder.ins().band(cf_shifted, one_w);
        self.set_flag(X86Flag::Carry, cf_bit)?;

        // OF for count == 1: MSB(result) ^ CF; `set_rotate_of` leaves it unchanged otherwise.
        let msb = self.builder.ins().ushr_imm_u(result, n - 1);
        let cf_ty = self.builder.ins().ireduce(ty, cf_bit);
        let of1 = self.builder.ins().bxor(msb, cf_ty);
        self.set_rotate_of(of1, count)?;
        Ok(())
    }

    /// SHLD - Shift Left Double.
    ///
    /// `SHLD dst, src, count`: result = (dst << count) | (src >> (N - count)); CF = last bit shifted out of dst's MSB.
    pub(super) fn handle_shld(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let bits = self.builder.ins().iconst(ty, (size * 8) as i64);

        let place = self.resolve_place(instruction, 0)?;
        let dst = self.read_place(place, size)?;
        let src = self.get_reg_val(instruction.op1_register())?;
        let count = self.shift_count(instruction, 2, ty)?;

        let right_count = self.builder.ins().isub(bits, count.value());
        let shifted_dst = self.builder.ins().ishl(dst, count.value());
        let shifted_src = self.builder.ins().ushr(src, right_count);
        let combined = self.builder.ins().bor(shifted_dst, shifted_src);

        let result = self.double_shift_result(dst, src, combined, count.value());

        self.write_place(place, result)?;

        let cf_raw = self.builder.ins().ushr(dst, right_count);
        let one = self.builder.ins().iconst(ty, 1);
        let cf_bit = self.builder.ins().band(cf_raw, one);
        self.update_flags_shift(dst, result, cf_bit, count, size)?;
        Ok(())
    }

    /// SHRD - Shift Right Double.
    ///
    /// `SHRD dst, src, count`: result = (src << (N - count)) | (dst >> count); CF = last bit shifted out of dst's LSB.
    pub(super) fn handle_shrd(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let bits = self.builder.ins().iconst(ty, (size * 8) as i64);

        let place = self.resolve_place(instruction, 0)?;
        let dst = self.read_place(place, size)?;
        let src = self.get_reg_val(instruction.op1_register())?;
        let count = self.shift_count(instruction, 2, ty)?;

        let left_count = self.builder.ins().isub(bits, count.value());
        let shifted_src = self.builder.ins().ishl(src, left_count);
        let shifted_dst = self.builder.ins().ushr(dst, count.value());
        let combined = self.builder.ins().bor(shifted_src, shifted_dst);

        let result = self.double_shift_result(dst, src, combined, count.value());

        self.write_place(place, result)?;

        let one = self.builder.ins().iconst(ty, 1);
        let cf_shift = self.builder.ins().isub(count.value(), one);
        let cf_raw = self.builder.ins().ushr(dst, cf_shift);
        let cf_bit = self.builder.ins().band(cf_raw, one);
        self.update_flags_shift(dst, result, cf_bit, count, size)?;
        Ok(())
    }


    /// Cranelift masks shifts modulo the operand width. At either end of a double
    /// shift, the combined value is `dst | src` instead of the one surviving operand.
    fn double_shift_result(
        &mut self,
        dst: Value,
        src: Value,
        combined: Value,
        count: Value,
    ) -> Value {
        let is_zero = self.builder.ins().icmp_imm_s(IntCC::Equal, count, 0);
        let result = self.builder.ins().select(is_zero, dst, combined);
        if self.builder.func.dfg.value_type(dst) == types::I16 {
            let is_full = self.builder.ins().icmp_imm_s(IntCC::Equal, count, 16);
            self.builder.ins().select(is_full, src, result)
        } else {
            result
        }
    }

    /// The `(loaded value, in-word bit index, effective pointer)` triple for a BT-family instruction.
    /// A register destination masks the index to the width; a memory destination with a register index is a bit string:
    /// word at `EA + (signed_index div width) * size`, bit `index mod width`. An immediate is masked.
    /// The pointer is `Some` for memory destinations, already adjusted for the write-back.
    fn bt_operand(
        &mut self,
        instruction: &Instruction,
    ) -> crate::Result<(Value, Value, usize, Option<Value>)> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let bits = (size * 8) as i64;

        let index = self.read_operand(instruction, 1, size)?;
        let masked = self.builder.ins().band_imm_u(index, bits - 1);
        match instruction.op0_kind() {
            OpKind::Register => {
                let base = self.get_reg_val(instruction.op0_register())?;
                Ok((base, masked, size, None))
            }
            OpKind::Memory => {
                let ptr = self.bt_word_ptr(instruction, index, size)?;
                let base = self.builder.ins().load(ty, self.guest_flags, ptr, 0);
                Ok((base, masked, size, Some(ptr)))
            }
            other => Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("bt-dst-{:?}", other),
            }),
        }
    }

    /// A register bit index selects a word before address-size wrapping and segment translation.
    pub(super) fn bt_word_ptr(
        &mut self,
        instruction: &Instruction,
        index: Value,
        size: usize,
    ) -> crate::Result<Value> {
        if instruction.op1_kind() != OpKind::Register {
            return self.get_mem_ptr(instruction, 0);
        }
        let signed_index = if size == 8 {
            index
        } else {
            self.builder.ins().sextend(types::I64, index)
        };
        let shift = (size * 8).trailing_zeros();
        let word = self.builder.ins().sshr_imm_u(signed_index, i64::from(shift));
        let bytes = self.builder.ins().imul_imm_s(word, size as i64);
        let offset = self.effective_address_with_offset(instruction, Some(bytes))?;
        Ok(self.add_segment_base(offset, instruction.memory_segment()))
    }

    /// Shared front half of BT/BTS/BTR/BTC: resolve the operand and set CF from the addressed bit.
    fn bt_common(
        &mut self,
        instruction: &Instruction,
    ) -> crate::Result<(Value, Value, usize, Option<Value>)> {
        let (base, masked, size, ptr) = self.bt_operand(instruction)?;
        let ty = size_to_type(size);
        let shifted = self.builder.ins().ushr(base, masked);
        let one = self.builder.ins().iconst(ty, 1);
        let cf_bit = self.builder.ins().band(shifted, one);
        self.set_flag(X86Flag::Carry, cf_bit)?;
        Ok((base, masked, size, ptr))
    }

    /// Write a BT-family result to the adjusted memory word or the register.
    fn bt_write_result(
        &mut self,
        instruction: &Instruction,
        result: Value,
        ptr: Option<Value>,
    ) -> crate::Result<()> {
        match ptr {
            Some(ptr) => {
                self.builder.ins().store(self.guest_flags, result, ptr, 0);
                Ok(())
            }
            None => self.set_reg_val(instruction.op0_register(), result),
        }
    }

    pub(super) fn handle_bt(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.bt_common(instruction)?;
        Ok(())
    }

    pub(super) fn handle_bts(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (base, bit_idx, size, ptr) = self.bt_common(instruction)?;
        let ty = size_to_type(size);
        let one = self.builder.ins().iconst(ty, 1);
        let bit_mask = self.builder.ins().ishl(one, bit_idx);
        let result = self.builder.ins().bor(base, bit_mask);
        self.bt_write_result(instruction, result, ptr)
    }

    pub(super) fn handle_btr(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (base, bit_idx, size, ptr) = self.bt_common(instruction)?;
        let ty = size_to_type(size);
        let one = self.builder.ins().iconst(ty, 1);
        let bit_mask = self.builder.ins().ishl(one, bit_idx);
        let inv_mask = self.builder.ins().iconst(ty, -1i64);
        let cleared_mask = self.builder.ins().bxor(bit_mask, inv_mask);
        let result = self.builder.ins().band(base, cleared_mask);
        self.bt_write_result(instruction, result, ptr)
    }

    pub(super) fn handle_btc(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (base, bit_idx, size, ptr) = self.bt_common(instruction)?;
        let ty = size_to_type(size);
        let one = self.builder.ins().iconst(ty, 1);
        let bit_mask = self.builder.ins().ishl(one, bit_idx);
        let result = self.builder.ins().bxor(base, bit_mask);
        self.bt_write_result(instruction, result, ptr)
    }

    pub(super) fn handle_bsf(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 1)?;
        let src = self.read_operand(instruction, 1, size)?;
        let zf = self.builder.ins().icmp_imm_s(IntCC::Equal, src, 0);
        self.set_flag(X86Flag::Zero, zf)?;
        // `src == 0`: destination undefined on Intel but unchanged on AMD (and in practice on Intel); code relies on unchanged.
        let ctz = self.builder.ins().ctz(src);
        self.write_bit_scan_result(instruction, ctz, zf)
    }

    /// TZCNT - count trailing zeros; a zero source yields the bit width (BMI1; decodes as `REP BSF` without it).
    /// `CF = (src == 0)`, `ZF = (result == 0)`, unlike `BSF`'s ZF from the source; other flags are left alone.
    pub(super) fn handle_tzcnt(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 1)?;
        let src = self.read_operand(instruction, 1, size)?;
        let result = self.builder.ins().ctz(src);
        self.write_count_zeros_result(instruction, src, result)
    }

    /// LZCNT - count leading zeros (`width - 1 - index`, unlike `BSR`'s index); mirror of [`Self::handle_tzcnt`].
    pub(super) fn handle_lzcnt(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 1)?;
        let src = self.read_operand(instruction, 1, size)?;
        let result = self.builder.ins().clz(src);
        self.write_count_zeros_result(instruction, src, result)
    }

    /// POPCNT - population count.
    pub(super) fn handle_popcnt(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 1)?;
        let src = self.read_operand(instruction, 1, size)?;
        let result = self.builder.ins().popcnt(src);

        let zf = self.builder.ins().icmp_imm_s(IntCC::Equal, src, 0);
        self.set_flag(X86Flag::Zero, zf)?;
        let zero = self.builder.ins().iconst(types::I8, 0);
        for flag in [
            X86Flag::Carry,
            X86Flag::Overflow,
            X86Flag::Sign,
            X86Flag::Auxiliary,
            X86Flag::Parity,
        ] {
            self.set_flag(flag, zero)?;
        }

        self.write_operand(instruction, 0, result)
    }

    /// The shared tail of `TZCNT`/`LZCNT`: write the result and set CF/ZF.
    fn write_count_zeros_result(
        &mut self,
        instruction: &Instruction,
        src: Value,
        result: Value,
    ) -> crate::Result<()> {
        let cf = self.builder.ins().icmp_imm_s(IntCC::Equal, src, 0);
        self.set_flag(X86Flag::Carry, cf)?;
        let zf = self.builder.ins().icmp_imm_s(IntCC::Equal, result, 0);
        self.set_flag(X86Flag::Zero, zf)?;
        // Ordinary write: no keep-old case, so a 32-bit write zeroes the upper half.
        self.write_operand(instruction, 0, result)
    }

    /// Write a BSF/BSR result, leaving the whole 64-bit register unchanged when `keep_old` (source zero).
    /// Selecting at full register width avoids the 32-bit write rule zeroing the upper half.
    fn write_bit_scan_result(
        &mut self,
        instruction: &Instruction,
        result: Value,
        keep_old: Value,
    ) -> crate::Result<()> {
        let dst_reg = instruction.op0_register();
        let base_reg = get_base_reg_64(dst_reg);
        let old_full = self.get_reg_val(base_reg)?;
        self.write_operand(instruction, 0, result)?;
        let new_full = self.get_reg_val(base_reg)?;
        let selected = self.builder.ins().select(keep_old, old_full, new_full);
        self.set_reg_val(base_reg, selected)
    }

    /// BSWAP - reverse byte order of a 32- or 64-bit register; 16-bit is undefined and zeroes the destination here.
    pub(super) fn handle_bswap(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let reg = instruction.op0_register();
        let size = reg.size();
        match size {
            4 | 8 => {
                let val = self.get_reg_val(reg)?;
                let result = self.builder.ins().bswap(val);
                self.set_reg_val(reg, result)?;
            }
            2 => {
                let zero = self.builder.ins().iconst(size_to_type(size), 0);
                self.set_reg_val(reg, zero)?;
            }
            _ => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("bswap-size-{}", size),
                });
            }
        }
        Ok(())
    }

    pub(super) fn handle_bsr(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 1)?;
        let src = self.read_operand(instruction, 1, size)?;
        let zf = self.builder.ins().icmp_imm_s(IntCC::Equal, src, 0);
        self.set_flag(X86Flag::Zero, zf)?;
        // BSR: index = (size*8-1) - clz(src); destination unchanged for a zero source.
        let clz = self.builder.ins().clz(src);
        let bit_width = self
            .builder
            .ins()
            .iconst(size_to_type(size), (size * 8 - 1) as i64);
        let idx = self.builder.ins().isub(bit_width, clz);
        self.write_bit_scan_result(instruction, idx, zf)
    }
}
