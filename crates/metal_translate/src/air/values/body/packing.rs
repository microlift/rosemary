//! `air.pack.<format>[.srgb].<type>` and its inverse: a float vector as
//! normalized integers in one word.
use super::*;

impl BodyLowering<'_> {
    /// The value of a packing intrinsic, or `None` for any other name.
    pub(super) fn packing(
        &mut self,
        name: &str,
        arguments: &[Operand],
        result: &Type,
    ) -> Result<Option<InstructionKind>, TranslateError> {
        let parts: Vec<_> = name.split('.').collect();
        let (direction, format, srgb) = match parts.as_slice() {
            ["air", direction @ ("pack" | "unpack"), format, _] => (*direction, *format, false),
            ["air", direction @ ("pack" | "unpack"), format, "srgb", _] => {
                (*direction, *format, true)
            }
            _ => return Ok(None),
        };
        let (signed, lanes) = match format {
            "unorm4x8" => (false, 4),
            "snorm4x8" => (true, 4),
            "unorm2x16" => (false, 2),
            "snorm2x16" => (true, 2),
            _ => return Ok(None),
        };
        let [value] = arguments else {
            return Err(semantic(format!("LLVM intrinsic {name} takes one operand")));
        };
        let floats = Type::Vector {
            element: Box::new(Type::Float { bits: 32 }),
            lanes,
        };
        Ok(Some(if direction == "pack" {
            let value = if srgb {
                self.srgb_encode(value.clone(), &floats)?
            } else {
                value.clone()
            };
            InstructionKind::Convert {
                op: ConvertOp::PackNormalized { signed, lanes },
                value,
            }
        } else {
            let unpack = InstructionKind::Convert {
                op: ConvertOp::UnpackNormalized { signed, lanes },
                value: value.clone(),
            };
            if !srgb {
                return Ok(Some(unpack));
            }
            let encoded = self.value(result.clone(), unpack);
            self.srgb_decode(encoded, &floats)?
        }))
    }

    fn value(&mut self, ty: Type, kind: InstructionKind) -> Operand {
        emit(&mut self.function, &mut self.instructions, ty, kind)
    }

    fn arithmetic(&mut self, op: FloatBinaryOp, ty: &Type, lhs: Operand, rhs: Operand) -> Operand {
        self.value(ty.clone(), InstructionKind::FloatBinary { op, lhs, rhs })
    }

    /// The sRGB transfer function over the color lanes, leaving alpha linear.
    fn srgb_encode(&mut self, value: Operand, ty: &Type) -> Result<Operand, TranslateError> {
        let splat = |value| float_splat(ty, value);
        // Packing clamps first, and a negative base has no power.
        let value = self.value(
            ty.clone(),
            InstructionKind::FloatClamp {
                value,
                min: splat(0.0)?,
                max: splat(1.0)?,
            },
        );
        let low = self.arithmetic(FloatBinaryOp::Multiply, ty, value.clone(), splat(12.92)?);
        let power = self.arithmetic(FloatBinaryOp::Power, ty, value.clone(), splat(1.0 / 2.4)?);
        let scaled = self.arithmetic(FloatBinaryOp::Multiply, ty, power, splat(1.055)?);
        let high = self.arithmetic(FloatBinaryOp::Subtract, ty, scaled, splat(0.055)?);
        let color = self.select_low(ty, value.clone(), splat(0.0031308)?, low, high);
        let kind = with_alpha(color, value);
        Ok(self.value(ty.clone(), kind))
    }

    fn srgb_decode(
        &mut self,
        value: Operand,
        ty: &Type,
    ) -> Result<InstructionKind, TranslateError> {
        let splat = |value| float_splat(ty, value);
        let low = self.arithmetic(FloatBinaryOp::Divide, ty, value.clone(), splat(12.92)?);
        let raised = self.arithmetic(FloatBinaryOp::Add, ty, value.clone(), splat(0.055)?);
        let base = self.arithmetic(FloatBinaryOp::Divide, ty, raised, splat(1.055)?);
        let high = self.arithmetic(FloatBinaryOp::Power, ty, base, splat(2.4)?);
        let color = self.select_low(ty, value.clone(), splat(0.04045)?, low, high);
        Ok(with_alpha(color, value))
    }

    /// `low` in the lanes where `value` is at most `threshold`.
    fn select_low(
        &mut self,
        ty: &Type,
        value: Operand,
        threshold: Operand,
        low: Operand,
        high: Operand,
    ) -> Operand {
        let Type::Vector { lanes, .. } = ty else {
            unreachable!("a packed color is a vector");
        };
        let mask = Type::Vector {
            element: Box::new(Type::Bool),
            lanes: *lanes,
        };
        let condition = self.value(
            mask,
            InstructionKind::FloatCompare {
                predicate: FloatPredicate::OrderedLessEqual,
                lhs: value,
                rhs: threshold,
            },
        );
        self.value(
            ty.clone(),
            InstructionKind::Select {
                condition,
                on_true: low,
                on_false: high,
            },
        )
    }
}

/// `color`'s first three lanes and `value`'s fourth.
fn with_alpha(color: Operand, value: Operand) -> InstructionKind {
    const VALUE_ALPHA: u32 = 4 + 3;
    InstructionKind::VectorShuffle {
        first: color,
        second: value,
        components: vec![0, 1, 2, VALUE_ALPHA],
    }
}
