use crate::MicroliftError;
use crate::arch::x86_64::semantics::helpers::size_to_type;
use crate::lifter::Lifter;
use cranelift::prelude::*;
use iced_x86::{Instruction, Register};

impl<'a> Lifter<'a> {
    pub(super) fn handle_add(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let (place, dst, src) = self.read_binary_rmw(instruction, size)?;
        let result = self.add_with_flags(dst, src, size)?;
        self.write_place(place, result)
    }

    pub(super) fn handle_sub(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        if Self::names_one_register_twice(instruction) {
            return self.zero_idiom(instruction, size);
        }
        let (place, dst, src) = self.read_binary_rmw(instruction, size)?;
        let result = self.sub_with_flags(dst, src, size)?;
        self.write_place(place, result)
    }

    pub(super) fn handle_adc(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        // CF is read before the operands so a memory load is not reordered ahead of a flag this instruction redefines.
        let cf = self.carry_in(size);
        let (place, dst, src) = self.read_binary_rmw(instruction, size)?;
        let result = self.adc_sbb_with_flags(dst, src, cf, true, size)?;
        self.write_place(place, result)
    }

    pub(super) fn handle_sbb(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let cf = self.carry_in(size);
        let (place, dst, src) = self.read_binary_rmw(instruction, size)?;
        let result = self.adc_sbb_with_flags(dst, src, cf, false, size)?;
        self.write_place(place, result)
    }

    pub(super) fn handle_xadd(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (size, place, dst_val) = self.read_unary_rmw(instruction)?;
        let src_reg = instruction.op1_register();
        let src_val = self.get_reg_val(src_reg)?;

        // Flags first: they depend only on the two values just read.
        let result = self.add_with_flags(dst_val, src_val, size)?;
        // Hardware order: TEMP <- SRC + DEST; SRC <- DEST; DEST <- TEMP; the destination write is last so `xadd r, r` holds the sum.
        self.set_reg_val(src_reg, dst_val)?;
        self.write_place(place, result)
    }

    pub(super) fn handle_cmp(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let (dst, src) = self.read_binary_operands(instruction, size)?;
        // CMP is a SUB that keeps only the flags.
        self.sub_with_flags(dst, src, size)?;
        Ok(())
    }

    pub(super) fn handle_inc(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (size, place, dst_val) = self.read_unary_rmw(instruction)?;
        let ty = size_to_type(size);
        let one = self.builder.ins().iconst(ty, 1);
        let result = self.inc_dec_with_flags(dst_val, one, true, size)?;
        self.write_place(place, result)
    }

    pub(super) fn handle_dec(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (size, place, dst_val) = self.read_unary_rmw(instruction)?;
        let ty = size_to_type(size);
        let one = self.builder.ins().iconst(ty, 1);
        let result = self.inc_dec_with_flags(dst_val, one, false, size)?;
        self.write_place(place, result)
    }

    pub(super) fn handle_neg(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let (size, place, val) = self.read_unary_rmw(instruction)?;
        let ty = size_to_type(size);
        let zero = self.builder.ins().iconst(ty, 0);
        // NEG is `0 - val`: CF is the borrow, OF the signed overflow.
        let result = self.sub_with_flags(zero, val, size)?;
        self.write_place(place, result)
    }

    /// IMUL - handles 1, 2, and 3-operand forms.
    ///
    /// - 1-operand: `imul r/m` -> RAX * src -> RDX:RAX (signed 128-bit)
    /// - 2-operand: `imul dst, src` -> dst = dst * src (truncated, flags set)
    /// - 3-operand: `imul dst, src, imm` -> dst = src * imm (truncated, flags set)
    pub(super) fn handle_imul(&mut self, instruction: &Instruction) -> crate::Result<()> {
        match instruction.op_count() {
            1 => {
                let size = self.operand_size(instruction, 0)?;
                let ty = size_to_type(size);
                let rax = self.get_reg_val(Register::RAX)?;
                let src = self.read_operand(instruction, 0, size)?;

                // `rax` is the whole register and needs narrowing; `src` is already operand width.
                let rax_narrow = self.narrow_to(ty, rax);
                let src_narrow = self.narrow_to(ty, src);

                let lo = self.builder.ins().imul(rax_narrow, src_narrow);
                let hi = self.builder.ins().smulhi(rax_narrow, src_narrow);

                // 8-bit -> AX, 16-bit -> DX:AX, 32-bit -> EDX:EAX, 64-bit -> RDX:RAX
                let (lo_reg, hi_reg) = match size {
                    1 => {
                        let lo_64 = self.builder.ins().uextend(types::I64, lo);
                        let hi_64 = self.builder.ins().uextend(types::I64, hi);
                        let hi_shifted = self.builder.ins().ishl_imm_u(hi_64, 8);
                        let ax_val = self.builder.ins().bor(lo_64, hi_shifted);
                        let ax16 = self.builder.ins().ireduce(types::I16, ax_val);
                        self.set_reg_val(Register::AX, ax16)?;
                        // CF/OF set if AH != sign extension of AL
                        let sign_ext = self.builder.ins().sshr_imm_u(lo, 7);
                        let of_cf = self.builder.ins().icmp(IntCC::NotEqual, sign_ext, hi);
                        self.set_flag(crate::lifter::X86Flag::Carry, of_cf)?;
                        self.set_flag(crate::lifter::X86Flag::Overflow, of_cf)?;
                        return Ok(());
                    }
                    2 => (Register::AX, Register::DX),
                    4 => (Register::EAX, Register::EDX),
                    8 => (Register::RAX, Register::RDX),
                    _ => unreachable!(),
                };
                self.set_reg_val(lo_reg, lo)?;
                self.set_reg_val(hi_reg, hi)?;

                // CF/OF: set if hi != sign extension of lo
                let sign_ext = self.builder.ins().sshr_imm_u(lo, (size * 8 - 1) as i64);
                let of_cf = self.builder.ins().icmp(IntCC::NotEqual, sign_ext, hi);
                self.set_flag(crate::lifter::X86Flag::Carry, of_cf)?;
                self.set_flag(crate::lifter::X86Flag::Overflow, of_cf)?;
            }
            2 => {
                let size = self.operand_size(instruction, 0)?;
                let dst = self.read_operand(instruction, 0, size)?;
                let src = self.read_operand(instruction, 1, size)?;
                let result = self.imul_with_flags(dst, src, size)?;
                self.write_operand(instruction, 0, result)?;
            }
            3 => {
                let size = self.operand_size(instruction, 0)?;
                let src = self.read_operand(instruction, 1, size)?;
                let imm = self.read_operand(instruction, 2, size)?;
                let result = self.imul_with_flags(src, imm, size)?;
                self.write_operand(instruction, 0, result)?;
            }
            _ => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: "imul (unexpected op count)".into(),
                });
            }
        }
        Ok(())
    }

    /// MUL - unsigned multiply, 1-operand form.
    /// 8-bit: AX = AL * r/m8
    /// 16-bit: DX:AX = AX * r/m16
    /// 32-bit: EDX:EAX = EAX * r/m32
    /// 64-bit: RDX:RAX = RAX * r/m64
    pub(super) fn handle_mul(&mut self, instruction: &Instruction) -> crate::Result<()> {
        let size = self.operand_size(instruction, 0)?;
        let ty = size_to_type(size);
        let src = self.read_operand(instruction, 0, size)?;

        match size {
            1 => {
                let rax_val = self.get_reg_val(Register::RAX)?;
                let al = self.builder.ins().ireduce(types::I8, rax_val);
                let lo = self.builder.ins().imul(al, src);
                let hi = self.builder.ins().umulhi(al, src);
                let lo_64 = self.builder.ins().uextend(types::I64, lo);
                let hi_64 = self.builder.ins().uextend(types::I64, hi);
                let hi_shifted = self.builder.ins().ishl_imm_u(hi_64, 8);
                let ax_val = self.builder.ins().bor(lo_64, hi_shifted);
                let ax16 = self.builder.ins().ireduce(types::I16, ax_val);
                self.set_reg_val(Register::AX, ax16)?;
                // CF/OF set if AH != 0
                let of_cf = self.builder.ins().icmp_imm_s(IntCC::NotEqual, hi, 0);
                self.set_flag(crate::lifter::X86Flag::Carry, of_cf)?;
                self.set_flag(crate::lifter::X86Flag::Overflow, of_cf)?;
            }
            2 | 4 | 8 => {
                let (acc_reg, lo_reg, hi_reg) = match size {
                    2 => (Register::AX, Register::AX, Register::DX),
                    4 => (Register::EAX, Register::EAX, Register::EDX),
                    8 => (Register::RAX, Register::RAX, Register::RDX),
                    _ => unreachable!(),
                };
                let acc = self.get_reg_val(acc_reg)?;
                let acc_narrow = self.narrow_to(ty, acc);
                let lo = self.builder.ins().imul(acc_narrow, src);
                let hi = self.builder.ins().umulhi(acc_narrow, src);
                self.set_reg_val(lo_reg, lo)?;
                self.set_reg_val(hi_reg, hi)?;
                // CF/OF set if hi != 0
                let zero = self.builder.ins().iconst(ty, 0);
                let of_cf = self.builder.ins().icmp(IntCC::NotEqual, hi, zero);
                self.set_flag(crate::lifter::X86Flag::Carry, of_cf)?;
                self.set_flag(crate::lifter::X86Flag::Overflow, of_cf)?;
            }
            _ => {
                return Err(MicroliftError::UnsupportedInstruction {
                    mnemonic: format!("mul-size-{}", size),
                });
            }
        }
        Ok(())
    }

    /// CBW - AX = sign_extend(AL)
    pub(super) fn handle_cbw(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let al = self.get_reg_val(Register::AL)?;
        let ax = self.builder.ins().sextend(types::I16, al);
        self.set_reg_val(Register::AX, ax)
    }

    /// CWDE - EAX = sign_extend(AX)  (upper 32 bits of RAX zeroed per x86-64)
    pub(super) fn handle_cwde(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let ax = self.get_reg_val(Register::AX)?;
        let eax = self.builder.ins().sextend(types::I32, ax);
        self.set_reg_val(Register::EAX, eax)
    }

    /// CDQE - RAX = sign_extend(EAX)
    pub(super) fn handle_cdqe(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let eax = self.get_reg_val(Register::EAX)?;
        let rax = self.builder.ins().sextend(types::I64, eax);
        self.set_reg_val(Register::RAX, rax)
    }

    /// CWD - DX:AX = sign_extend(AX)  (DX = 0 or 0xFFFF)
    pub(super) fn handle_cwd(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let ax = self.get_reg_val(Register::AX)?;
        let dx = self.builder.ins().sshr_imm_u(ax, 15);
        self.set_reg_val(Register::DX, dx)
    }

    /// CDQ - EDX:EAX = sign_extend(EAX)  (EDX = 0 or 0xFFFFFFFF)
    pub(super) fn handle_cdq(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let eax = self.get_reg_val(Register::EAX)?;
        let edx = self.builder.ins().sshr_imm_u(eax, 31);
        self.set_reg_val(Register::EDX, edx)
    }

    /// CQO - RDX:RAX = sign_extend(RAX)  (RDX = 0 or -1)
    pub(super) fn handle_cqo(&mut self, _instruction: &Instruction) -> crate::Result<()> {
        let rax = self.get_reg_val(Register::RAX)?;
        let rdx = self.builder.ins().sshr_imm_u(rax, 63);
        self.set_reg_val(Register::RDX, rdx)
    }
}
