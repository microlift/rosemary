//! Atomic semantics: fences, `PAUSE`, the `CMPXCHG` family and LOCK-prefixed arithmetic/bit ops.
//!
//! Up to 64 bits maps onto `atomic_cas`/`atomic_rmw`, shared with the unlocked form.
//! `CMPXCHG16B` is an [`Atomic128Mode`] choice: only the x64 backend can express a 128-bit CAS.

use crate::MicroliftError;
use crate::arch::x86_64::semantics::helpers::size_to_type;
use crate::core::specialize::Spec;
use crate::lifter::{Atomic128Mode, Lifter, X86Flag};
use cranelift::prelude::*;
use cranelift_codegen::ir::AtomicRmwOp;
use iced_x86::{Instruction, Mnemonic, OpKind, Register};

enum BitOp {
    Set,
    Reset,
    Complement,
}

impl<'a> Lifter<'a> {
    /// MFENCE / SFENCE / LFENCE - emit a full sequential-consistency fence.
    pub(super) fn handle_mfence(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        self.builder.ins().fence();
        Ok(())
    }

    /// PAUSE - spin-wait hint; no architectural effect, discarded by default.
    pub(super) fn handle_pause(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        if self.specialized(Spec::SpinLoopHint) {
            self.builder.ins().spin_hint();
        }
        Ok(())
    }

    /// Preserve the entire register on the untaken side, including a dword's upper half.
    fn cmpxchg_write_if(
        &mut self,
        reg: Register,
        condition: Value,
        value: Value,
    ) -> crate::Result<()> {
        let (reg, value) = if reg.size() == 4 {
            (
                reg.full_register(),
                self.builder.ins().uextend(types::I64, value),
            )
        } else {
            (reg, value)
        };
        let old = self.get_reg_val(reg)?;
        let result = self.builder.ins().select(condition, value, old);
        self.set_reg_val(reg, result)
    }

    /// CMPXCHG dst, src
    ///
    /// Compares AL/AX/EAX/RAX with `dst`. Equal: ZF=1, dst <- src. Otherwise: ZF=0, accumulator <- dst.
    /// Flags as `CMP acc, dst`. A memory `dst` uses `atomic_cas`, so LOCK needs no separate path.
    pub(super) fn handle_cmpxchg(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);

        let acc_reg = match size {
            1 => Register::AL,
            2 => Register::AX,
            4 => Register::EAX,
            8 => Register::RAX,
            _ => unreachable!(),
        };
        let acc_val = self.get_reg_val(acc_reg)?;
        // Narrow `acc_val` when its type differs from `ty`.
        let acc_narrow = if self.builder.func.dfg.value_type(acc_val) != ty {
            self.builder.ins().ireduce(ty, acc_val)
        } else {
            acc_val
        };

        let src_val = self.read_operand(instruction, 1, size)?;

        match instruction.op0_kind() {
            OpKind::Memory => {
                let ptr = self.get_mem_ptr(instruction, 0)?;
                let old = self
                    .builder
                    .ins()
                    .atomic_cas(self.guest_flags, ptr, acc_narrow, src_val);

                self.sub_with_flags(acc_narrow, old, size)?;

                let failed = self.builder.ins().icmp(IntCC::NotEqual, old, acc_narrow);
                self.cmpxchg_write_if(acc_reg, failed, old)?;
            }
            OpKind::Register => {
                let dst_val = self.read_operand(instruction, 0, size)?;

                self.sub_with_flags(acc_narrow, dst_val, size)?;

                let equal = self.builder.ins().icmp(IntCC::Equal, acc_narrow, dst_val);

                let failed = self.builder.ins().icmp_imm_s(IntCC::Equal, equal, 0);
                self.cmpxchg_write_if(instruction.op0_register(), equal, src_val)?;
                self.cmpxchg_write_if(acc_reg, failed, dst_val)?;
            }
            other => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("cmpxchg-dst-{:?}", other),
                });
            }
        }
        Ok(())
    }

    /// CMPXCHG8B [mem]
    ///
    /// Atomically compares EDX:EAX with the 64-bit value at [mem].
    /// If equal: ZF=1, [mem] <- ECX:EBX.
    /// Otherwise: ZF=0, EDX:EAX <- [mem].
    pub(super) fn handle_cmpxchg8b(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let ptr = self.get_mem_ptr(instruction, 0)?;

        let eax = self.get_reg_val(Register::EAX)?; // I32
        let edx = self.get_reg_val(Register::EDX)?; // I32
        let eax64 = self.builder.ins().uextend(types::I64, eax);
        let edx64 = self.builder.ins().uextend(types::I64, edx);
        let edx_hi = self.builder.ins().ishl_imm_u(edx64, 32);
        let expected = self.builder.ins().bor(edx_hi, eax64);

        let ebx = self.get_reg_val(Register::EBX)?; // I32
        let ecx = self.get_reg_val(Register::ECX)?; // I32
        let ebx64 = self.builder.ins().uextend(types::I64, ebx);
        let ecx64 = self.builder.ins().uextend(types::I64, ecx);
        let ecx_hi = self.builder.ins().ishl_imm_u(ecx64, 32);
        let replacement = self.builder.ins().bor(ecx_hi, ebx64);

        let old = self
            .builder
            .ins()
            .atomic_cas(self.guest_flags, ptr, expected, replacement);

        let succeeded = self.builder.ins().icmp(IntCC::Equal, old, expected);
        self.set_flag(X86Flag::Zero, succeeded)?;

        let old_eax32 = self.builder.ins().ireduce(types::I32, old);
        let old_edx_shifted = self.builder.ins().ushr_imm_u(old, 32);
        let old_edx32 = self.builder.ins().ireduce(types::I32, old_edx_shifted);
        let failed = self.builder.ins().icmp_imm_s(IntCC::Equal, succeeded, 0);
        self.cmpxchg_write_if(Register::EAX, failed, old_eax32)?;
        self.cmpxchg_write_if(Register::EDX, failed, old_edx32)?;

        Ok(())
    }

    /// CMPXCHG16B [mem]
    ///
    /// Compares RDX:RAX with the 128-bit value at [mem]. Equal: ZF=1, [mem] <- RCX:RBX. Otherwise: ZF=0, RDX:RAX <- [mem].
    /// Only ZF is affected; misaligned operands do not fault.
    /// Realization is an [`Atomic128Mode`] choice; the default is portable and non-atomic.
    pub(super) fn handle_cmpxchg16b(&mut self, instruction: &Instruction) -> crate::Result<()> {
        if instruction.op0_kind() != OpKind::Memory {
            return Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("cmpxchg16b-dst-{:?}", instruction.op0_kind()),
            });
        }

        let ptr = self.get_mem_ptr(instruction, 0)?;
        let rax = self.get_reg_val(Register::RAX)?;
        let rdx = self.get_reg_val(Register::RDX)?;
        let rbx = self.get_reg_val(Register::RBX)?;
        let rcx = self.get_reg_val(Register::RCX)?;

        let (old_lo, old_hi, succeeded) = match self.config.atomic128 {
            Atomic128Mode::Native => {
                // `iconcat` takes (low, high); x64 lowers I128 `atomic_cas` to `lock cmpxchg16b`.
                let expected = self.builder.ins().iconcat(rax, rdx);
                let replacement = self.builder.ins().iconcat(rbx, rcx);
                let old =
                    self.builder
                        .ins()
                        .atomic_cas(self.guest_flags, ptr, expected, replacement);
                let succeeded = self.builder.ins().icmp(IntCC::Equal, old, expected);
                let (lo, hi) = self.builder.ins().isplit(old);
                (lo, hi, succeeded)
            }
            Atomic128Mode::Interpret => unreachable!("`lowering` hands it to the interpreter"),
            // Emulated: two 64-bit halves; the store is unconditional since `CMPXCHG16B` writes the destination back on failure.
            Atomic128Mode::Emulated => {
                let flags = self.guest_flags;
                let lo = self.builder.ins().load(types::I64, flags, ptr, 0);
                let hi = self.builder.ins().load(types::I64, flags, ptr, 8);
                let lo_eq = self.builder.ins().icmp(IntCC::Equal, lo, rax);
                let hi_eq = self.builder.ins().icmp(IntCC::Equal, hi, rdx);
                let succeeded = self.builder.ins().band(lo_eq, hi_eq);
                let new_lo = self.builder.ins().select(succeeded, rbx, lo);
                let new_hi = self.builder.ins().select(succeeded, rcx, hi);
                self.builder.ins().store(flags, new_lo, ptr, 0);
                self.builder.ins().store(flags, new_hi, ptr, 8);
                (lo, hi, succeeded)
            }
        };

        self.set_flag(X86Flag::Zero, succeeded)?;
        // On failure RDX:RAX takes the observed value.
        let new_rax = self.builder.ins().select(succeeded, rax, old_lo);
        let new_rdx = self.builder.ins().select(succeeded, rdx, old_hi);
        self.set_reg_val(Register::RAX, new_rax)?;
        self.set_reg_val(Register::RDX, new_rdx)?;

        Ok(())
    }

    /// Dispatcher for LOCK-prefixed instructions; LOCK is only valid with a memory destination, so handlers assume op0 is Memory.
    pub(super) fn handle_locked_instruction(
        &mut self,
        instruction: &Instruction,
    ) -> crate::Result<()> {
        match instruction.mnemonic() {
            Mnemonic::Add => self.handle_lock_add(instruction),
            Mnemonic::Sub => self.handle_lock_sub(instruction),
            Mnemonic::Adc => self.handle_lock_adc_sbb(instruction, true),
            Mnemonic::Sbb => self.handle_lock_adc_sbb(instruction, false),
            Mnemonic::And => self.handle_lock_and(instruction),
            Mnemonic::Or => self.handle_lock_or(instruction),
            Mnemonic::Xor => self.handle_lock_xor(instruction),
            Mnemonic::Inc => self.handle_lock_inc(instruction),
            Mnemonic::Dec => self.handle_lock_dec(instruction),
            Mnemonic::Xadd => self.handle_lock_xadd(instruction),
            Mnemonic::Xchg => self.handle_lock_xchg(instruction),
            Mnemonic::Cmpxchg => self.handle_cmpxchg(instruction),
            Mnemonic::Cmpxchg8b => self.handle_cmpxchg8b(instruction),
            Mnemonic::Cmpxchg16b => self.handle_cmpxchg16b(instruction),
            Mnemonic::Neg => self.handle_lock_neg(instruction),
            Mnemonic::Not => self.handle_lock_not(instruction),
            Mnemonic::Bts => self.handle_lock_bts(instruction),
            Mnemonic::Btr => self.handle_lock_btr(instruction),
            Mnemonic::Btc => self.handle_lock_btc(instruction),
            _ => Err(MicroliftError::UnsupportedInstruction {
                mnemonic: format!("lock-{:?}", instruction.mnemonic()),
            }),
        }
    }

    fn handle_lock_add(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let src = self.read_operand(instruction, 1, size)?;
        let old = self
            .builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Add, ptr, src);
        self.add_with_flags(old, src, size)?;
        Ok(())
    }

    fn handle_lock_sub(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let src = self.read_operand(instruction, 1, size)?;
        let old = self
            .builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Sub, ptr, src);
        self.sub_with_flags(old, src, size)?;
        Ok(())
    }

    /// LOCK ADC / LOCK SBB [mem], src
    ///
    /// No atomic-RMW opcode (the result depends on CF), so a compare-and-swap retry loop like `LOCK NEG`.
    /// CF is read once in the entry block, so retries reuse it.
    fn handle_lock_adc_sbb(
        &mut self,
        instruction: &Instruction,
        is_adc: bool,
    ) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let src = self.read_operand(instruction, 1, size)?;

        let cf_i8 = self.builder.use_var(self.state.flags[&X86Flag::Carry]);
        let cf = if ty == types::I8 {
            cf_i8
        } else {
            self.builder.ins().uextend(ty, cf_i8)
        };

        // Loop state is carried in block params, as in `handle_lock_neg`.
        let loop_b = self.builder.create_block();
        self.builder.append_block_param(loop_b, ty); // observed current value
        let done_b = self.builder.create_block();
        self.builder.append_block_param(done_b, ty); // value that was swapped out

        let init = self.builder.ins().atomic_load(ty, self.guest_flags, ptr);
        self.builder.ins().jump(loop_b, &[init.into()]);

        self.builder.switch_to_block(loop_b);
        let cur = self.builder.block_params(loop_b)[0];
        // Speculative iterations want the value only; flags are computed once for the winning `atomic_cas`.
        let result = self.adc_sbb_value(cur, src, cf, is_adc);
        let observed = self
            .builder
            .ins()
            .atomic_cas(self.guest_flags, ptr, cur, result);
        let swapped = self.builder.ins().icmp(IntCC::Equal, observed, cur);
        self.builder
            .ins()
            .brif(swapped, done_b, &[cur.into()], loop_b, &[observed.into()]);
        self.builder.seal_block(loop_b);

        self.builder.switch_to_block(done_b);
        self.builder.seal_block(done_b);
        let old = self.builder.block_params(done_b)[0];
        self.adc_sbb_with_flags(old, src, cf, is_adc, size)?;
        Ok(())
    }

    fn handle_lock_and(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let src = self.read_operand(instruction, 1, size)?;
        let old = self
            .builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::And, ptr, src);
        let result = self.builder.ins().band(old, src);
        self.update_flags_logical(result, size)?;
        Ok(())
    }

    fn handle_lock_or(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let src = self.read_operand(instruction, 1, size)?;
        let old = self
            .builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Or, ptr, src);
        let result = self.builder.ins().bor(old, src);
        self.update_flags_logical(result, size)?;
        Ok(())
    }

    fn handle_lock_xor(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let src = self.read_operand(instruction, 1, size)?;
        let old = self
            .builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Xor, ptr, src);
        let result = self.builder.ins().bxor(old, src);
        self.update_flags_logical(result, size)?;
        Ok(())
    }

    fn handle_lock_inc(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let one = self.builder.ins().iconst(ty, 1);
        let old = self
            .builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Add, ptr, one);
        self.inc_dec_with_flags(old, one, true, size)?;
        Ok(())
    }

    fn handle_lock_dec(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let one = self.builder.ins().iconst(ty, 1);
        let old = self
            .builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Sub, ptr, one);
        self.inc_dec_with_flags(old, one, false, size)?;
        Ok(())
    }

    fn handle_lock_xadd(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let src_reg = instruction.op1_register();
        let src_val = self.get_reg_val(src_reg)?;
        let src = if self.builder.func.dfg.value_type(src_val) != ty {
            self.builder.ins().ireduce(ty, src_val)
        } else {
            src_val
        };
        let old = self
            .builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Add, ptr, src);
        self.set_reg_val(src_reg, old)?;
        self.add_with_flags(old, src, size)?;
        Ok(())
    }

    pub(super) fn handle_lock_xchg(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);

        // Determine which operand is memory (LOCK XCHG can encode either way).
        let (mem_op, reg_op) = if instruction.op0_kind() == OpKind::Memory {
            (0u32, 1u32)
        } else {
            (1u32, 0u32)
        };

        let ptr = self.get_mem_ptr(instruction, mem_op)?;
        let reg = self.operand_register(instruction, reg_op);
        let reg_val = self.get_reg_val(reg)?;
        let reg_narrow = if self.builder.func.dfg.value_type(reg_val) != ty {
            self.builder.ins().ireduce(ty, reg_val)
        } else {
            reg_val
        };
        let old =
            self.builder
                .ins()
                .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Xchg, ptr, reg_narrow);
        self.set_reg_val(reg, old)?;
        // XCHG does not modify flags.
        Ok(())
    }

    /// LOCK NEG [mem]: atomically negate memory.
    ///
    /// `atomic_cas` retry loop (no atomic-RMW opcode); flags come from the swapped value, as `0 - dst`.
    fn handle_lock_neg(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;

        let loop_b = self.builder.create_block();
        self.builder.append_block_param(loop_b, ty); // observed current value
        let done_b = self.builder.create_block();
        self.builder.append_block_param(done_b, ty); // value that was swapped out

        let init = self.builder.ins().atomic_load(ty, self.guest_flags, ptr);
        self.builder.ins().jump(loop_b, &[init.into()]);

        self.builder.switch_to_block(loop_b);
        let cur = self.builder.block_params(loop_b)[0];
        let zero = self.builder.ins().iconst(ty, 0);
        let result = self.builder.ins().isub(zero, cur);
        let observed = self
            .builder
            .ins()
            .atomic_cas(self.guest_flags, ptr, cur, result);
        let swapped = self.builder.ins().icmp(IntCC::Equal, observed, cur);
        self.builder
            .ins()
            .brif(swapped, done_b, &[cur.into()], loop_b, &[observed.into()]);
        self.builder.seal_block(loop_b);

        self.builder.switch_to_block(done_b);
        self.builder.seal_block(done_b);
        let old = self.builder.block_params(done_b)[0];
        let zero = self.builder.ins().iconst(ty, 0);
        self.sub_with_flags(zero, old, size)?;
        Ok(())
    }

    /// LOCK NOT [mem]: atomic XOR with all ones; no flags.
    fn handle_lock_not(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let ptr = self.get_mem_ptr(instruction, 0)?;
        let all_ones = self.builder.ins().iconst(ty, -1);
        self.builder
            .ins()
            .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Xor, ptr, all_ones);
        Ok(())
    }

    /// LOCK BTS [mem], bit - atomically set a bit, CF = original bit.
    fn handle_lock_bts(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.emit_lock_bit_op(instruction, BitOp::Set)
    }

    /// LOCK BTR [mem], bit - atomically clear a bit, CF = original bit.
    fn handle_lock_btr(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.emit_lock_bit_op(instruction, BitOp::Reset)
    }

    /// LOCK BTC [mem], bit - atomically complement a bit, CF = original bit.
    fn handle_lock_btc(&mut self, instruction: &Instruction) -> crate::Result<()> {
        self.emit_lock_bit_op(instruction, BitOp::Complement)
    }

    fn emit_lock_bit_op(&mut self, instruction: &Instruction, op: BitOp) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let bits = (size * 8) as i64;
        let index = self.read_operand(instruction, 1, size)?;
        let ptr = self.bt_word_ptr(instruction, index, size)?;
        let shift = self.builder.ins().band_imm_u(index, bits - 1);

        let one = self.builder.ins().iconst(ty, 1);
        let mask = self.builder.ins().ishl(one, shift);

        let old = match op {
            BitOp::Set => {
                self.builder
                    .ins()
                    .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Or, ptr, mask)
            }
            BitOp::Reset => {
                let all_ones = self.builder.ins().iconst(ty, -1);
                let inv_mask = self.builder.ins().bxor(mask, all_ones);
                self.builder
                    .ins()
                    .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::And, ptr, inv_mask)
            }
            BitOp::Complement => {
                self.builder
                    .ins()
                    .atomic_rmw(ty, self.guest_flags, AtomicRmwOp::Xor, ptr, mask)
            }
        };

        let bit_val = self.builder.ins().band(old, mask);
        let cf_wide = self.builder.ins().ushr(bit_val, shift);
        let cf = self.builder.ins().ireduce(types::I8, cf_wide);
        self.set_flag(X86Flag::Carry, cf)?;
        Ok(())
    }
}
