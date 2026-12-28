use super::*;

impl Emitter {
    /// Emit one such instruction.
    pub(super) fn emit_convert(
        &mut self,
        function: &Function,
        instruction: &crate::ir::Instruction,
        values: &HashMap<ValueId, u32>,
        result_id: Option<u32>,
    ) -> Result<(), TranslateError> {
        let result = instruction
            .result
            .ok_or_else(|| emission("conversion has no result"))?;
        let result_type = &function.values[result.0 as usize];
        let (op, value) = match &instruction.kind {
            InstructionKind::Convert { op, value } => (op, value),
            _ => unreachable!("not a convert instruction"),
        };
        let source_type = operand_type(function, value)
            .ok_or_else(|| emission("conversion operand has no type"))?;
        let storage_width_change =
            match (op, numeric_width(&source_type), numeric_width(result_type)) {
                (
                    ConvertOp::ZeroExtend | ConvertOp::SignExtend | ConvertOp::IntegerTruncate,
                    Some((false, source)),
                    Some((false, result)),
                )
                | (ConvertOp::FloatResize, Some((true, source)), Some((true, result))) => {
                    source == 32 && matches!(result, 8 | 16)
                        || result == 32 && matches!(source, 8 | 16)
                }
                _ => false,
            };
        if !storage_width_change {
            self.arithmetic_type(&source_type)?;
            self.arithmetic_type(result_type)?;
        }
        match &instruction.kind {
            // SPIR-V keeps booleans out of the numeric type system, so a
            // conversion between `i1` and an integer becomes a selection or a
            // comparison rather than a width change.
            InstructionKind::Convert {
                op:
                    op @ (ConvertOp::ZeroExtend
                    | ConvertOp::SignExtend
                    | ConvertOp::UnsignedToFloat
                    | ConvertOp::SignedToFloat),
                value,
            } if is_boolean(&source_type) => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("conversion has no result"))?;
                let result_type = function.values[result.0 as usize].clone();
                let ty = self.type_id(&result_type)?;
                // A sign extension of a set bit is all ones, that is -1;
                // a widening or a conversion to floating point yields one.
                let (element, lanes) = match &result_type {
                    Type::Vector { element, lanes } => (element.as_ref(), Some(*lanes)),
                    scalar => (scalar, None),
                };
                let set = match (op, element) {
                    (ConvertOp::SignExtend, Type::Int { .. }) => u64::MAX,
                    (_, Type::Float { bits: 32 }) => u64::from(1.0f32.to_bits()),
                    (_, Type::Float { bits: 16 }) => HALF_ONE,
                    _ => 1,
                };
                let mut one = self.constant(element, set)?;
                let mut zero = self.constant(element, 0)?;
                if let Some(lanes) = lanes {
                    let splat = |id| vec![id; usize::from(lanes)];
                    one = self.builder.constant_composite(ty, splat(one));
                    zero = self.builder.constant_composite(ty, splat(zero));
                }
                let value = self.operand(value, values)?;
                self.builder
                    .select(ty, result_id, value, one, zero)
                    .map_err(build_error)?;
            }
            InstructionKind::Convert {
                op: ConvertOp::IntegerTruncate,
                value,
            } if function
                .values
                .get(
                    instruction
                        .result
                        .ok_or_else(|| emission("conversion has no result"))?
                        .0 as usize,
                )
                .is_some_and(|ty| *ty == Type::Bool) =>
            {
                let ty = self.type_id(&Type::Bool)?;
                let source = operand_type(function, value)
                    .ok_or_else(|| emission("conversion operand has no type"))?;
                // Narrowing to `i1` keeps the low bit.
                let one = self.constant(&source, 1)?;
                let zero = self.constant(&source, 0)?;
                let value = self.operand(value, values)?;
                let source_id = self.type_id(&source)?;
                let masked = self
                    .builder
                    .bitwise_and(source_id, None, value, one)
                    .map_err(build_error)?;
                self.builder
                    .i_not_equal(ty, result_id, masked, zero)
                    .map_err(build_error)?;
            }
            InstructionKind::Convert { op, value } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("conversion has no result"))?;
                let ty = self.type_id(&function.values[result.0 as usize])?;
                let value = self.operand(value, values)?;
                let glsl = self.glsl_std_450;
                let b = &mut self.builder;
                match op {
                    ConvertOp::UnpackHalf2x16 => b.ext_inst(
                        ty,
                        result_id,
                        glsl,
                        GlslStd450Op::UnpackHalf2x16 as u32,
                        [SpirvOperand::IdRef(value)],
                    ),
                    ConvertOp::UnpackNormalized { signed, lanes }
                    | ConvertOp::PackNormalized { signed, lanes } => {
                        let unpack = matches!(op, ConvertOp::UnpackNormalized { .. });
                        let operation = match (unpack, signed, lanes) {
                            (true, true, 4) => GlslStd450Op::UnpackSnorm4x8,
                            (true, true, _) => GlslStd450Op::UnpackSnorm2x16,
                            (true, false, 4) => GlslStd450Op::UnpackUnorm4x8,
                            (true, false, _) => GlslStd450Op::UnpackUnorm2x16,
                            (false, true, 4) => GlslStd450Op::PackSnorm4x8,
                            (false, true, _) => GlslStd450Op::PackSnorm2x16,
                            (false, false, 4) => GlslStd450Op::PackUnorm4x8,
                            (false, false, _) => GlslStd450Op::PackUnorm2x16,
                        };
                        b.ext_inst(
                            ty,
                            result_id,
                            glsl,
                            operation as u32,
                            [SpirvOperand::IdRef(value)],
                        )
                    }
                    ConvertOp::PackHalf2x16 => b.ext_inst(
                        ty,
                        result_id,
                        glsl,
                        GlslStd450Op::PackHalf2x16 as u32,
                        [SpirvOperand::IdRef(value)],
                    ),
                    ConvertOp::UnsignedToFloat => b.convert_u_to_f(ty, result_id, value),
                    ConvertOp::SignedToFloat => b.convert_s_to_f(ty, result_id, value),
                    ConvertOp::FloatToUnsigned => b.convert_f_to_u(ty, result_id, value),
                    ConvertOp::FloatToSigned => b.convert_f_to_s(ty, result_id, value),
                    ConvertOp::ZeroExtend => b.u_convert(ty, result_id, value),
                    ConvertOp::SignExtend => b.s_convert(ty, result_id, value),
                    // SPIR-V narrows integers with the same width-changing
                    // conversion; the result width discards the high bits.
                    ConvertOp::IntegerTruncate => b.u_convert(ty, result_id, value),
                    ConvertOp::FloatResize => b.f_convert(ty, result_id, value),
                    ConvertOp::Bitcast => b.bitcast(ty, result_id, value),
                }
                .map_err(build_error)?;
            }
            _ => unreachable!("not a convert instruction"),
        }
        Ok(())
    }
}

fn numeric_width(ty: &Type) -> Option<(bool, u8)> {
    match ty {
        Type::Int { bits, .. } => Some((false, *bits)),
        Type::Float { bits } => Some((true, *bits)),
        Type::Vector { element, .. } => numeric_width(element),
        _ => None,
    }
}

/// 1.0 in IEEE half precision.
const HALF_ONE: u64 = 0x3c00;

fn is_boolean(ty: &Type) -> bool {
    match ty {
        Type::Vector { element, .. } => **element == Type::Bool,
        ty => *ty == Type::Bool,
    }
}
