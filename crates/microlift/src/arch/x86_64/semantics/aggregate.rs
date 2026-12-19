use crate::arch::x86_64::abi::x86_reg;
use crate::core::abi::{ArgLocation, CallAbi};
use crate::core::aggregate::{
    AggregateSignature, EIGHTBYTE, Eightbyte, GuestClass, Passing, Place, Where, width_of,
};
use crate::core::fat_to_cl_type;
use crate::function_traits::FunctionArgumentType as T;
use crate::lifter::Lifter;
use cranelift::prelude::*;
use cranelift_codegen::ir::FuncRef;
use iced_x86::Register;

fn location(abi: &CallAbi, loc: Where) -> ArgLocation {
    match loc {
        Where::Int(i) => ArgLocation::IntReg(abi.int_arg_regs[i]),
        Where::Sse(i) => ArgLocation::FpReg(abi.fp_arg_regs[i]),
        Where::Stack(off) => ArgLocation::Stack(off as u32),
    }
}

impl Lifter<'_> {
    pub(super) fn emit_aggregate_call(
        &mut self,
        target: FuncRef,
        abi: &CallAbi,
        plan: &AggregateSignature,
    ) -> crate::Result<()> {
        let mut args = Vec::with_capacity(plan.signature.params.len());
        let buffer = if matches!(plan.guest_result, Some(GuestClass::Memory)) {
            let ptr = self.get_reg_val(Register::RDI)?;
            if plan.result == Passing::Indirect {
                args.push(ptr);
            }
            Some(ptr)
        } else {
            None
        };
        for (place, passing) in &plan.args {
            match (place, passing) {
                (Place::Scalar(loc), Passing::Scalar(ty)) => {
                    args.push(self.load_fast_call_arg(*ty, location(abi, *loc))?)
                }
                (_, Passing::Registers(regs)) => {
                    for (i, &ty) in regs.iter().enumerate() {
                        args.push(self.aggregate_arg(abi, place, i * width_of(ty), ty)?);
                    }
                }
                (Place::Memory { offset, size }, Passing::Indirect) => {
                    args.push(self.copy_aggregate(*offset as i32, *size as u32)?);
                }
                (Place::Memory { offset, .. }, Passing::Stack) => {
                    let rsp = self.get_reg_val(Register::RSP)?;
                    args.push(self.builder.ins().iadd_imm_s(rsp, *offset as i64));
                }
                _ => unreachable!(),
            }
        }
        self.publish_fast_call_stack()?;
        let call = self.builder.ins().call(target, &args);
        let results = self.builder.inst_results(call).to_vec();
        match (&plan.result, &plan.guest_result) {
            (Passing::Scalar(ty), None) => {
                if let Some(loc) = abi.return_location(*ty) {
                    self.store_fast_call_result(*ty, loc, results[0])?;
                }
            }
            (_, Some(GuestClass::Memory)) => {
                let ptr = buffer.unwrap();
                for (i, &value) in results.iter().enumerate() {
                    self.builder
                        .ins()
                        .store(self.guest_flags, value, ptr, (i * EIGHTBYTE) as i32);
                }
                self.set_reg_val(Register::RAX, ptr)?;
            }
            (Passing::Registers(regs), Some(GuestClass::Registers(classes))) => {
                let packed = regs[0] == T::SinglePrecisionFp;
                let (mut int, mut fp) = (0, 0);
                for (i, class) in classes.iter().enumerate() {
                    let word = if packed {
                        self.pack_floats(&results[i * 2..])
                    } else if regs[i] == T::DoublePrecisionFp {
                        self.builder
                            .ins()
                            .bitcast(types::I64, MemFlagsData::new(), results[i])
                    } else {
                        results[i]
                    };
                    match class {
                        Eightbyte::Integer => {
                            self.set_reg_val([Register::RAX, Register::RDX][int], word)?;
                            int += 1;
                        }
                        Eightbyte::Sse => {
                            let zero = self.builder.ins().iconst(types::I64, 0);
                            self.set_xmm_lo(fp, word);
                            self.set_xmm_hi(fp, zero);
                            fp += 1;
                        }
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn aggregate_arg(
        &mut self,
        abi: &CallAbi,
        place: &Place,
        at: usize,
        ty: T,
    ) -> crate::Result<Value> {
        let cl = fat_to_cl_type(ty).unwrap();
        let mut bits = match place {
            Place::Memory { offset, .. } => {
                let rsp = self.get_reg_val(Register::RSP)?;
                return Ok(self.builder.ins().load(
                    cl,
                    self.guest_flags,
                    rsp,
                    (*offset as usize + at) as i32,
                ));
            }
            Place::Parts(parts) => match parts[at / EIGHTBYTE] {
                Where::Int(i) => self.get_reg_val(x86_reg(abi.int_arg_regs[i])?)?,
                Where::Sse(i) => self.get_xmm_lo(i as u8),
                Where::Stack(_) => unreachable!(),
            },
            Place::Scalar(_) => unreachable!(),
        };
        if cl == types::I64 {
            return Ok(bits);
        }
        if cl == types::F32 {
            if !at.is_multiple_of(EIGHTBYTE) {
                bits = self.builder.ins().ushr_imm_u(bits, 32);
            }
            bits = self.builder.ins().ireduce(types::I32, bits);
        }
        Ok(self.builder.ins().bitcast(cl, MemFlagsData::new(), bits))
    }

    fn pack_floats(&mut self, values: &[Value]) -> Value {
        let mut widen = |val| {
            let bits = self
                .builder
                .ins()
                .bitcast(types::I32, MemFlagsData::new(), val);
            self.builder.ins().uextend(types::I64, bits)
        };
        let lo = widen(values[0]);
        if let Some(&hi) = values.get(1) {
            let hi = widen(hi);
            let shifted = self.builder.ins().ishl_imm_u(hi, 32);
            self.builder.ins().bor(lo, shifted)
        } else {
            lo
        }
    }

    // AAPCS64 permits the callee to modify its by-value argument.
    fn copy_aggregate(&mut self, offset: i32, size: u32) -> crate::Result<Value> {
        let rsp = self.get_reg_val(Register::RSP)?;
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            size.next_multiple_of(EIGHTBYTE as u32),
            EIGHTBYTE.trailing_zeros() as u8,
        ));
        for at in (0..size as i32).step_by(EIGHTBYTE) {
            let word = self
                .builder
                .ins()
                .load(types::I64, self.guest_flags, rsp, offset + at);
            self.builder.ins().stack_store(types::I64, word, slot, at);
        }
        Ok(self.builder.ins().stack_addr(types::I64, slot, 0))
    }
}
