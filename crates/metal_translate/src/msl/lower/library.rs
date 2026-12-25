//! Metal's standard library: math functions and texture methods.

use super::*;
use crate::ir::{
    self as ir, ConvertOp, FloatBinaryOp, FloatPredicate, FloatUnaryOp, IntegerBinaryOp,
    IntegerUnaryOp, TextureDimension, TextureType,
};

impl Lowerer<'_, '_> {
    /// `threadgroup_barrier(mem_flags)` and `simdgroup_barrier(mem_flags)`.
    pub fn barrier(&mut self, name: &str, args: &[Expr], line: usize) -> Result<()> {
        let [flags] = args else {
            return Err(syntax_error(line, format!("{name} takes one argument")));
        };
        let mut memory = ir::BarrierMemory::default();
        mem_flags(flags, &mut memory)?;
        let scope = if name == "threadgroup_barrier" {
            ir::BarrierScope::Threadgroup
        } else {
            ir::BarrierScope::Simdgroup
        };
        self.emit_void(InstructionKind::Barrier { scope, memory });
        Ok(())
    }

    /// `atomic_fetch_OP_explicit(reinterpret_cast<SPACE atomic_T *>(&place),
    /// value, order)`, answering the value the place held before.
    fn atomic(
        &mut self,
        name: &str,
        op: ir::AtomicOp,
        args: &[Expr],
        line: usize,
    ) -> Result<Value> {
        let [pointer, value, order] = args else {
            return Err(syntax_error(line, format!("{name} takes three arguments")));
        };
        let ExprKind::AtomicCast(scalar, target) = &pointer.kind else {
            return Err(syntax_error(
                line,
                format!("{name} of a pointer that is not an atomic cast"),
            ));
        };
        let ExprKind::Unary("&", place) = &target.kind else {
            return Err(syntax_error(
                line,
                "an atomic cast of something other than an address",
            ));
        };
        let Some(LValue::Memory(place)) = self.lvalue(place)? else {
            return Err(syntax_error(
                line,
                "an atomic on something that is not memory",
            ));
        };
        if place.ty.scalar().map(Scalar::bits) != Some(32) || place.ty.lanes() != Some(1) {
            return Err(syntax_error(
                line,
                "an atomic on something other than a 32-bit scalar",
            ));
        }
        if !matches!(
            place.space,
            AddressSpace::Device | AddressSpace::Threadgroup
        ) {
            return Err(syntax_error(
                line,
                "an atomic outside device or threadgroup memory",
            ));
        }
        let order = match &order.kind {
            ExprKind::Ident(order) if order == "memory_order_relaxed" => ir::MemoryOrder::Relaxed,
            ExprKind::Ident(order) if order == "memory_order_acquire" => ir::MemoryOrder::Acquire,
            ExprKind::Ident(order) if order == "memory_order_release" => ir::MemoryOrder::Release,
            ExprKind::Ident(order) if order == "memory_order_acq_rel" => {
                ir::MemoryOrder::AcquireRelease
            }
            ExprKind::Ident(order) if order == "memory_order_seq_cst" => {
                ir::MemoryOrder::SequentiallyConsistent
            }
            _ => {
                return Err(syntax_error(
                    line,
                    "an atomic with an unsupported memory order",
                ));
            }
        };
        // The signedness is the atomic type's, whatever the place declared.
        let op = match (op, scalar.is_signed()) {
            (ir::AtomicOp::MinimumUnsigned, true) => ir::AtomicOp::MinimumSigned,
            (ir::AtomicOp::MaximumUnsigned, true) => ir::AtomicOp::MaximumSigned,
            (op, _) => op,
        };
        let ty = Ty::Scalar(*scalar);
        let value = self.rvalue(value)?;
        let value = self.convert(value, &ty, line)?;
        let scope = match place.space {
            AddressSpace::Threadgroup => ir::BarrierScope::Threadgroup,
            _ => ir::BarrierScope::Device,
        };
        let pointer = self.address(&place);
        let op = self.emit(
            self.context.ir(&ty),
            InstructionKind::Atomic {
                op,
                pointer,
                value: value.op,
                order,
                scope,
            },
        );
        Ok(Value { op, ty })
    }

    pub fn call(
        &mut self,
        name: &str,
        template: &[TemplateArg],
        args: &[Expr],
        line: usize,
    ) -> Result<Value> {
        if let Some(result) = self.call_helper(name, template, args, line)? {
            return self.bound_value(result, line);
        }
        let template = match template {
            [TemplateArg::Type(ty)] => Some(ty),
            _ => None,
        };
        if name == "is_function_constant_defined" {
            return self.function_constant_defined(args, line);
        }
        if let Some(op) = atomic_op(name) {
            return self.atomic(name, op, args, line);
        }
        if name == "as_type" {
            let [arg] = args else {
                return Err(syntax_error(line, "as_type takes one argument"));
            };
            let target = template.ok_or_else(|| syntax_error(line, "as_type needs a type"))?;
            let value = self.rvalue(arg)?;
            return self.bitcast(value, target, line);
        }
        if matches!(name, "static_cast") {
            let [arg] = args else {
                return Err(syntax_error(line, "static_cast takes one argument"));
            };
            let target = template.ok_or_else(|| syntax_error(line, "static_cast needs a type"))?;
            let value = self.rvalue(arg)?;
            return self.convert(value, target, line);
        }
        if let ("modf", [x, whole]) = (name, args) {
            return self.modf(x, whole, line);
        }
        let values = args
            .iter()
            .map(|arg| self.rvalue(arg))
            .collect::<Result<Vec<_>>>()?;
        let unary_float = |name: &str| -> Option<FloatUnaryOp> {
            Some(match name {
                "sqrt" => FloatUnaryOp::Sqrt,
                "rsqrt" => FloatUnaryOp::InverseSqrt,
                "exp" => FloatUnaryOp::Exp,
                "exp2" => FloatUnaryOp::Exp2,
                "log" => FloatUnaryOp::Log,
                "log2" => FloatUnaryOp::Log2,
                "sin" => FloatUnaryOp::Sin,
                "cos" => FloatUnaryOp::Cos,
                "tan" => FloatUnaryOp::Tan,
                "asin" => FloatUnaryOp::Asin,
                "acos" => FloatUnaryOp::Acos,
                "atan" => FloatUnaryOp::Atan,
                "sinh" => FloatUnaryOp::Sinh,
                "cosh" => FloatUnaryOp::Cosh,
                "tanh" => FloatUnaryOp::Tanh,
                "asinh" => FloatUnaryOp::Asinh,
                "acosh" => FloatUnaryOp::Acosh,
                "atanh" => FloatUnaryOp::Atanh,
                "floor" => FloatUnaryOp::Floor,
                "ceil" => FloatUnaryOp::Ceil,
                "round" => FloatUnaryOp::Round,
                "rint" => FloatUnaryOp::RoundEven,
                "trunc" => FloatUnaryOp::Truncate,
                "fract" => FloatUnaryOp::Fract,
                "dfdx" => FloatUnaryOp::DerivativeX,
                "dfdy" => FloatUnaryOp::DerivativeY,
                "fwidth" => FloatUnaryOp::DerivativeWidth,
                _ => return None,
            })
        };
        if let Some(op) = unary_float(name) {
            let [value] = values.as_slice() else {
                return Err(syntax_error(line, format!("{name} takes one argument")));
            };
            if matches!(
                op,
                FloatUnaryOp::DerivativeX
                    | FloatUnaryOp::DerivativeY
                    | FloatUnaryOp::DerivativeWidth
            ) && self.stage != Stage::Fragment
            {
                return Err(syntax_error(
                    line,
                    format!("{name} outside a fragment function"),
                ));
            }
            let value = self.floating(value.clone(), line)?;
            return Ok(self.float_unary(op, value));
        }
        match (name, values.as_slice()) {
            ("get_num_samples", []) => {
                if self.stage != Stage::Fragment {
                    return Err(syntax_error(
                        line,
                        "get_num_samples outside a fragment function",
                    ));
                }
                Ok(Value {
                    op: self.emit(Type::u32(), InstructionKind::SampleCount),
                    ty: Ty::Scalar(Scalar::UINT),
                })
            }
            ("abs", [value]) => {
                let value = value.clone();
                match value.ty.scalar() {
                    Some(Scalar::Float { .. }) => {
                        Ok(self.float_unary(FloatUnaryOp::Absolute, value))
                    }
                    Some(Scalar::Int { signed: true, .. }) => {
                        Ok(self.int_unary(IntegerUnaryOp::AbsoluteSigned, value))
                    }
                    Some(Scalar::Int { .. }) => Ok(value),
                    _ => Err(syntax_error(line, "abs of a non-numeric value")),
                }
            }
            ("sign", [value]) => {
                let value = value.clone();
                match value.ty.scalar() {
                    Some(Scalar::Float { .. }) => Ok(self.float_unary(FloatUnaryOp::Sign, value)),
                    Some(Scalar::Int { signed: true, .. }) => {
                        Ok(self.int_unary(IntegerUnaryOp::SignSigned, value))
                    }
                    _ => Err(syntax_error(line, "sign of an unsupported type")),
                }
            }
            ("popcount", [value]) => {
                let value = self.integer(value.clone(), line)?;
                Ok(self.int_unary(IntegerUnaryOp::PopulationCount, value))
            }
            ("clz", [value]) => {
                let value = self.integer(value.clone(), line)?;
                Ok(self.int_unary(IntegerUnaryOp::CountLeadingZeros, value))
            }
            ("ctz", [value]) => {
                let value = self.integer(value.clone(), line)?;
                Ok(self.int_unary(IntegerUnaryOp::CountTrailingZeros, value))
            }
            ("saturate", [value]) => {
                let value = self.floating(value.clone(), line)?;
                let (scalar, lanes) = (value.ty.scalar().unwrap(), value.ty.lanes().unwrap());
                let zero = self.constant_of(scalar, lanes, Number::Float(0.0));
                let one = self.constant_of(scalar, lanes, Number::Float(1.0));
                let op = self.emit(
                    self.context.ir(&value.ty),
                    InstructionKind::FloatClamp {
                        value: value.op,
                        min: zero,
                        max: one,
                    },
                );
                Ok(Value { op, ty: value.ty })
            }
            ("min" | "max", [a, b]) => {
                let ty = self.common(&a.ty, &b.ty, line)?;
                let a = self.convert(a.clone(), &ty, line)?;
                let b = self.convert(b.clone(), &ty, line)?;
                let ir = self.context.ir(&ty);
                let max = name == "max";
                let op = match ty.scalar() {
                    Some(Scalar::Float { .. }) => self.emit(
                        ir,
                        InstructionKind::FloatBinary {
                            op: if max {
                                FloatBinaryOp::Maximum
                            } else {
                                FloatBinaryOp::Minimum
                            },
                            lhs: a.op,
                            rhs: b.op,
                        },
                    ),
                    Some(Scalar::Int { signed, .. }) => self.emit(
                        ir,
                        InstructionKind::IntegerBinary {
                            op: match (max, signed) {
                                (true, true) => IntegerBinaryOp::MaximumSigned,
                                (true, false) => IntegerBinaryOp::MaximumUnsigned,
                                (false, true) => IntegerBinaryOp::MinimumSigned,
                                (false, false) => IntegerBinaryOp::MinimumUnsigned,
                            },
                            lhs: a.op,
                            rhs: b.op,
                        },
                    ),
                    _ => return Err(syntax_error(line, format!("{name} of bools"))),
                };
                Ok(Value { op, ty })
            }
            ("clamp", [x, lo, hi]) => {
                let ty = self.common(&x.ty, &lo.ty, line)?;
                let ty = self.common(&ty, &hi.ty, line)?;
                let x = self.convert(x.clone(), &ty, line)?;
                let lo = self.convert(lo.clone(), &ty, line)?;
                let hi = self.convert(hi.clone(), &ty, line)?;
                let ir = self.context.ir(&ty);
                let op = match ty.scalar() {
                    Some(Scalar::Float { .. }) => self.emit(
                        ir,
                        InstructionKind::FloatClamp {
                            value: x.op,
                            min: lo.op,
                            max: hi.op,
                        },
                    ),
                    Some(Scalar::Int { signed, .. }) => self.emit(
                        ir,
                        InstructionKind::IntegerClamp {
                            signed,
                            value: x.op,
                            min: lo.op,
                            max: hi.op,
                        },
                    ),
                    _ => return Err(syntax_error(line, "clamp of bools")),
                };
                Ok(Value { op, ty })
            }
            ("fma" | "mix", [a, b, c]) => {
                let ty = self.float_common(&[a, b, c], line)?;
                let a = self.convert(a.clone(), &ty, line)?;
                let b = self.convert(b.clone(), &ty, line)?;
                let c = self.convert(c.clone(), &ty, line)?;
                let kind = if name == "fma" {
                    InstructionKind::FloatFma {
                        first: a.op,
                        second: b.op,
                        addend: c.op,
                    }
                } else {
                    InstructionKind::FloatMix {
                        first: a.op,
                        second: b.op,
                        weight: c.op,
                    }
                };
                let op = self.emit(self.context.ir(&ty), kind);
                Ok(Value { op, ty })
            }
            ("pow" | "powr" | "atan2" | "step" | "fmod", [a, b]) => {
                let ty = self.float_common(&[a, b], line)?;
                let a = self.convert(a.clone(), &ty, line)?;
                let b = self.convert(b.clone(), &ty, line)?;
                let op = match name {
                    "pow" | "powr" => FloatBinaryOp::Power,
                    "atan2" => FloatBinaryOp::Atan2,
                    "step" => FloatBinaryOp::Step,
                    _ => FloatBinaryOp::Remainder,
                };
                let op = self.emit(
                    self.context.ir(&ty),
                    InstructionKind::FloatBinary {
                        op,
                        lhs: a.op,
                        rhs: b.op,
                    },
                );
                Ok(Value { op, ty })
            }
            ("ldexp", [x, exponent]) => self.scale_by_power(x, exponent, line),
            ("smoothstep", [e0, e1, x]) => {
                let ty = self.float_common(&[e0, e1, x], line)?;
                let e0 = self.convert(e0.clone(), &ty, line)?;
                let e1 = self.convert(e1.clone(), &ty, line)?;
                let x = self.convert(x.clone(), &ty, line)?;
                let span = self.arithmetic("-", e1, e0.clone(), line)?;
                let offset = self.arithmetic("-", x, e0, line)?;
                let ratio = self.arithmetic("/", offset, span, line)?;
                let (scalar, lanes) = (ty.scalar().unwrap(), ty.lanes().unwrap());
                let zero = self.constant_of(scalar, lanes, Number::Float(0.0));
                let one = self.constant_of(scalar, lanes, Number::Float(1.0));
                let t = Value {
                    op: self.emit(
                        self.context.ir(&ty),
                        InstructionKind::FloatClamp {
                            value: ratio.op,
                            min: zero,
                            max: one,
                        },
                    ),
                    ty: ty.clone(),
                };
                let two_t =
                    self.arithmetic("*", t.clone(), self.float_constant(scalar, 2.0), line)?;
                let three = self.float_constant(scalar, 3.0);
                let tail = self.arithmetic("-", three, two_t, line)?;
                let square = self.arithmetic("*", t.clone(), t, line)?;
                self.arithmetic("*", square, tail, line)
            }
            ("transpose", [m]) => self.transpose(m.clone(), line),
            ("determinant", [m]) => self.determinant(m, line),
            (name, [value]) if let Some((direction, packing)) = packing(name) => match direction {
                Direction::Unpack => self.unpack_normalized(packing, value.clone(), line),
                Direction::Pack => self.pack_normalized(packing, value.clone(), line),
            },
            ("dot", [a, b]) => {
                let ty = self.float_common(&[a, b], line)?;
                let Ty::Vector(scalar, lanes) = ty else {
                    // dot of scalars is their product.
                    let a = self.convert(a.clone(), &ty, line)?;
                    let b = self.convert(b.clone(), &ty, line)?;
                    return self.arithmetic("*", a, b, line);
                };
                // The IR's dot is single precision.
                let wide = Ty::Vector(Scalar::FLOAT, lanes);
                let a = self.convert(a.clone(), &wide, line)?;
                let b = self.convert(b.clone(), &wide, line)?;
                let op = self.emit(
                    Type::Float { bits: 32 },
                    InstructionKind::FloatDot {
                        lhs: a.op,
                        rhs: b.op,
                    },
                );
                self.convert(
                    Value {
                        op,
                        ty: Ty::Scalar(Scalar::FLOAT),
                    },
                    &Ty::Scalar(scalar),
                    line,
                )
            }
            ("length_squared", [v]) => self.call_values("dot", &[v.clone(), v.clone()], line),
            ("distance_squared", [a, b]) => {
                let difference = self.arithmetic("-", a.clone(), b.clone(), line)?;
                self.call_values("length_squared", &[difference], line)
            }
            // `n` turned to face against `i`, as `reference` tells.
            ("faceforward", [n, i, reference]) => {
                let n = self.floating(n.clone(), line)?;
                let facing = self.call_values("dot", &[i.clone(), reference.clone()], line)?;
                let zero = self.float_constant(Scalar::FLOAT, 0.0);
                let faces = self.arithmetic("<", facing, zero.clone(), line)?;
                let negated = self.float_unary(FloatUnaryOp::Negate, n.clone());
                self.call_values("select", &[negated, n, faces], line)
            }
            ("length", [v]) => {
                let v = self.floating(v.clone(), line)?;
                if v.ty.lanes() == Some(1) {
                    return Ok(self.float_unary(FloatUnaryOp::Absolute, v));
                }
                let squared = self.call_values("dot", &[v.clone(), v], line)?;
                Ok(self.float_unary(FloatUnaryOp::Sqrt, squared))
            }
            ("distance", [a, b]) => {
                let ty = self.float_common(&[a, b], line)?;
                let a = self.convert(a.clone(), &ty, line)?;
                let b = self.convert(b.clone(), &ty, line)?;
                let difference = self.arithmetic("-", a, b, line)?;
                self.call_values("length", &[difference], line)
            }
            ("normalize", [v]) => {
                let v = self.floating(v.clone(), line)?;
                let squared = self.call_values("dot", &[v.clone(), v.clone()], line)?;
                let inverse = self.float_unary(FloatUnaryOp::InverseSqrt, squared);
                self.arithmetic("*", v, inverse, line)
            }
            ("cross", [a, b]) => {
                let ty = self.float_common(&[a, b], line)?;
                if ty.lanes() != Some(3) {
                    return Err(syntax_error(line, "cross of vectors not of three lanes"));
                }
                let a = self.convert(a.clone(), &ty, line)?;
                let b = self.convert(b.clone(), &ty, line)?;
                let a1 = self.swizzle(a.clone(), &[1, 2, 0], line)?;
                let b1 = self.swizzle(b.clone(), &[2, 0, 1], line)?;
                let a2 = self.swizzle(a, &[2, 0, 1], line)?;
                let b2 = self.swizzle(b, &[1, 2, 0], line)?;
                let first = self.arithmetic("*", a1, b1, line)?;
                let second = self.arithmetic("*", a2, b2, line)?;
                self.arithmetic("-", first, second, line)
            }
            ("reflect", [i, n]) => {
                let ty = self.float_common(&[i, n], line)?;
                let i = self.convert(i.clone(), &ty, line)?;
                let n = self.convert(n.clone(), &ty, line)?;
                let d = self.call_values("dot", &[n.clone(), i.clone()], line)?;
                let scalar = ty.scalar().unwrap();
                let twice = self.arithmetic("*", d, self.float_constant(scalar, 2.0), line)?;
                let scaled = self.arithmetic("*", n, twice, line)?;
                self.arithmetic("-", i, scaled, line)
            }
            ("refract", [incident, normal, ratio]) => {
                if !matches!(incident.ty, Ty::Vector(Scalar::Float { .. }, 2..=4))
                    || !matches!(normal.ty, Ty::Vector(Scalar::Float { .. }, 2..=4))
                    || incident.ty.lanes() != normal.ty.lanes()
                    || ratio.ty.lanes() != Some(1)
                {
                    return Err(syntax_error(
                        line,
                        "refract needs matching floating vectors and a scalar ratio",
                    ));
                }
                let ty = self.float_common(&[incident, normal], line)?;
                let incident = self.convert(incident.clone(), &ty, line)?;
                let normal = self.convert(normal.clone(), &ty, line)?;
                let ratio = self.convert(ratio.clone(), &Ty::Scalar(ty.scalar().unwrap()), line)?;
                let op = self.emit(
                    self.context.ir(&ty),
                    InstructionKind::FloatRefract {
                        incident: incident.op,
                        normal: normal.op,
                        ratio: ratio.op,
                    },
                );
                Ok(Value { op, ty })
            }
            ("select", [a, b, c]) => {
                let ty = if a.ty == b.ty {
                    a.ty.clone()
                } else {
                    self.common(&a.ty, &b.ty, line)?
                };
                let a = self.convert(a.clone(), &ty, line)?;
                let b = self.convert(b.clone(), &ty, line)?;
                let lanes =
                    c.ty.lanes()
                        .ok_or_else(|| syntax_error(line, "select's condition"))?;
                if lanes != 1 && Some(lanes) != ty.lanes() {
                    return Err(syntax_error(line, "select's condition of the wrong shape"));
                }
                let c = self.convert(c.clone(), &Ty::of(Scalar::Bool, lanes), line)?;
                let op = self.emit(
                    self.context.ir(&ty),
                    InstructionKind::Select {
                        condition: c.op,
                        on_true: b.op,
                        on_false: a.op,
                    },
                );
                Ok(Value { op, ty })
            }
            ("all" | "any", [v]) => {
                let lanes =
                    v.ty.lanes()
                        .ok_or_else(|| syntax_error(line, format!("{name} of a non-vector")))?;
                let v = self.convert(v.clone(), &Ty::of(Scalar::Bool, lanes), line)?;
                if lanes == 1 {
                    return Ok(v);
                }
                let kind = if name == "all" {
                    InstructionKind::All { vector: v.op }
                } else {
                    InstructionKind::Any { vector: v.op }
                };
                let op = self.emit(Type::Bool, kind);
                Ok(Value {
                    op,
                    ty: Ty::Scalar(Scalar::Bool),
                })
            }
            ("isnan" | "isinf" | "isfinite", [v]) => {
                let v = self.floating(v.clone(), line)?;
                let lanes = v.ty.lanes().unwrap();
                let bool_ty = Ty::of(Scalar::Bool, lanes);
                let (lhs, rhs, predicate) = match name {
                    "isnan" => (v.op.clone(), v.op, FloatPredicate::Unordered),
                    _ => {
                        let magnitude = self.float_unary(FloatUnaryOp::Absolute, v.clone());
                        let infinity = self.constant_of(
                            v.ty.scalar().unwrap(),
                            lanes,
                            Number::Float(f64::INFINITY),
                        );
                        let predicate = if name == "isinf" {
                            FloatPredicate::OrderedEqual
                        } else {
                            FloatPredicate::OrderedLessThan
                        };
                        (magnitude.op, infinity, predicate)
                    }
                };
                let op = self.emit(
                    self.context.ir(&bool_ty),
                    InstructionKind::FloatCompare {
                        predicate,
                        lhs,
                        rhs,
                    },
                );
                Ok(Value { op, ty: bool_ty })
            }
            _ => Err(syntax_error(
                line,
                format!(
                    "unsupported function {name} with {} argument(s)",
                    args.len()
                ),
            )),
        }
    }

    /// `modf(x, whole)`: the fraction, with the whole part stored.
    fn modf(&mut self, x: &Expr, whole: &Expr, line: usize) -> Result<Value> {
        let x = self.rvalue(x)?;
        let x = self.floating(x, line)?;
        let place = self
            .lvalue(whole)?
            .filter(|place| place.ty() == x.ty)
            .ok_or_else(|| syntax_error(line, "modf stores to a place of its argument's type"))?;
        let truncated = self.float_unary(FloatUnaryOp::Truncate, x.clone());
        self.store(&place, truncated.clone(), line)?;
        self.arithmetic("-", x, truncated, line)
    }

    /// `ldexp(x, k)`: `x * 2^k`.
    fn scale_by_power(&mut self, x: &Value, exponent: &Value, line: usize) -> Result<Value> {
        /// Past these every result is zero or infinite, and half of each is an
        /// exponent a normal `float` has.
        const EXPONENTS: [i64; 2] = [-252, 254];
        const BIAS: i64 = 127;
        const MANTISSA_BITS: i64 = 23;
        let Some(lanes) =
            x.ty.lanes()
                .filter(|_| x.ty.scalar() == Some(Scalar::FLOAT))
        else {
            return Err(syntax_error(line, "ldexp of something not a float"));
        };
        let ints = Ty::of(Scalar::INT, lanes);
        if exponent.ty != ints {
            return Err(syntax_error(line, "ldexp needs an int for each component"));
        }
        let int = |lowerer: &mut Self, value| Value {
            op: lowerer.constant_of(Scalar::INT, lanes, Number::Int(value)),
            ty: ints.clone(),
        };
        let [lowest, highest] = EXPONENTS.map(|bound| int(self, bound));
        let exponent = self.call_values("clamp", &[exponent.clone(), lowest, highest], line)?;
        // One power of two cannot reach every exponent, so two halves do.
        let one = int(self, 1);
        let half = self.arithmetic(">>", exponent.clone(), one, line)?;
        let rest = self.arithmetic("-", exponent, half.clone(), line)?;
        let mut result = x.clone();
        for power in [half, rest] {
            let bias = int(self, BIAS);
            let shift = int(self, MANTISSA_BITS);
            let biased = self.arithmetic("+", power, bias, line)?;
            let bits = self.arithmetic("<<", biased, shift, line)?;
            let power = self.bitcast(bits, &x.ty, line)?;
            result = self.arithmetic("*", result, power, line)?;
        }
        Ok(result)
    }

    /// `unpack_[us]normNxB_to_float(x)`, whose first component is the lowest
    /// bits.
    fn unpack_normalized(&mut self, packing: Packing, value: Value, line: usize) -> Result<Value> {
        if value.ty.lanes() != Some(1) {
            return Err(syntax_error(line, "an unpacked value must be a scalar"));
        }
        let Packing { signed, lanes, .. } = packing;
        let bits = packing.bits();
        let words = Ty::Vector(Scalar::Int { signed, bits: 32 }, lanes);
        let word = self.convert(value, &Ty::Scalar(Scalar::UINT), line)?;
        let word = self.convert(word, &words, line)?;
        // Each component is moved to the top, so that the shift back down
        // extends it as its signedness asks.
        let up = self.lane_shifts(lanes, |lane| 32 - bits * (lane + 1));
        let top = self.arithmetic("<<", word, up, line)?;
        let down = self.lane_shifts(lanes, |_| 32 - bits);
        let component = self.arithmetic(">>", top, down, line)?;
        let floats = Ty::Vector(Scalar::FLOAT, lanes);
        let component = self.convert(component, &floats, line)?;
        let scale = self.float_constant(Scalar::FLOAT, packing.scale());
        let result = self.arithmetic("/", component, scale, line)?;
        if !signed {
            return Ok(result);
        }
        let lowest = self.float_constant(Scalar::FLOAT, -1.0);
        self.call_values("max", &[result, lowest], line)
    }

    /// `pack_float_to_[us]normNxB(x)`.
    fn pack_normalized(&mut self, packing: Packing, value: Value, line: usize) -> Result<Value> {
        let Packing { signed, lanes, .. } = packing;
        let bits = packing.bits();
        if value.ty != Ty::Vector(Scalar::FLOAT, lanes) {
            return Err(syntax_error(
                line,
                format!("a packed value must be a float{lanes}"),
            ));
        }
        let lowest = self.float_constant(Scalar::FLOAT, if signed { -1.0 } else { 0.0 });
        let highest = self.float_constant(Scalar::FLOAT, 1.0);
        let value = self.call_values("clamp", &[value, lowest, highest], line)?;
        let scale = self.float_constant(Scalar::FLOAT, packing.scale());
        let value = self.arithmetic("*", value, scale, line)?;
        let value = self.float_unary(FloatUnaryOp::RoundEven, value);
        let value = self.convert(
            value,
            &Ty::Vector(Scalar::Int { signed, bits: 32 }, lanes),
            line,
        )?;
        let words = self.convert(value, &Ty::Vector(Scalar::UINT, lanes), line)?;
        let up = self.lane_shifts(lanes, |_| 32 - bits);
        let top = self.arithmetic("<<", words, up, line)?;
        let down = self.lane_shifts(lanes, |lane| 32 - bits * (lane + 1));
        let placed = self.arithmetic(">>", top, down, line)?;
        let mut word = self.swizzle(placed.clone(), &[0], line)?;
        for lane in 1..u32::from(lanes) {
            let component = self.swizzle(placed.clone(), &[lane], line)?;
            word = self.arithmetic("|", word, component, line)?;
        }
        Ok(word)
    }

    /// A shift count for each lane.
    fn lane_shifts(&self, lanes: u8, count: impl Fn(u32) -> u32) -> Value {
        let ty = Ty::Vector(Scalar::UINT, lanes);
        Value {
            op: Operand::Composite {
                ty: self.context.ir(&ty),
                elements: (0..u32::from(lanes))
                    .map(|lane| Operand::u32(count(lane)))
                    .collect(),
            },
            ty,
        }
    }

    pub(super) fn call_values(
        &mut self,
        name: &str,
        values: &[Value],
        line: usize,
    ) -> Result<Value> {
        // Re-enter `call` with values already evaluated, by binding them to
        // names nothing in the source can spell.
        self.scopes.push(HashMap::new());
        let args = values
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let name = format!(" arg{index}");
                self.bind(&name, Binding::Value(value.clone()));
                Expr {
                    kind: ExprKind::Ident(name),
                    line,
                }
            })
            .collect::<Vec<_>>();
        let result = self.call(name, &[], &args, line);
        self.scopes.pop();
        result
    }

    fn float_constant(&self, scalar: Scalar, value: f64) -> Value {
        Value {
            op: number_operand(scalar, Number::Float(value)),
            ty: Ty::Scalar(scalar),
        }
    }

    /// A value as floating point: an integer argument to a float function is
    /// converted, as C++ overload resolution would.
    fn floating(&mut self, value: Value, line: usize) -> Result<Value> {
        match value.ty {
            Ty::Scalar(Scalar::Float { .. }) | Ty::Vector(Scalar::Float { .. }, _) => Ok(value),
            Ty::Scalar(_) => self.convert(value, &Ty::Scalar(Scalar::FLOAT), line),
            Ty::Vector(_, lanes) => self.convert(value, &Ty::Vector(Scalar::FLOAT, lanes), line),
            _ => Err(syntax_error(line, "a math function of a non-numeric value")),
        }
    }

    fn integer(&mut self, value: Value, line: usize) -> Result<Value> {
        if value.ty.scalar().is_some_and(Scalar::is_integer) {
            Ok(value)
        } else {
            Err(syntax_error(line, "an integer function of a non-integer"))
        }
    }

    /// The floating type several arguments meet at.
    fn float_common(&self, values: &[&Value], line: usize) -> Result<Ty> {
        let mut ty = values[0].ty.clone();
        for value in &values[1..] {
            ty = self.common(&ty, &value.ty, line)?;
        }
        Ok(match ty {
            Ty::Scalar(Scalar::Float { .. }) | Ty::Vector(Scalar::Float { .. }, _) => ty,
            Ty::Scalar(_) => Ty::Scalar(Scalar::FLOAT),
            Ty::Vector(_, lanes) => Ty::Vector(Scalar::FLOAT, lanes),
            _ => return Err(syntax_error(line, "a math function of a non-numeric value")),
        })
    }

    fn float_unary(&mut self, op: FloatUnaryOp, value: Value) -> Value {
        let result = self.emit(
            self.context.ir(&value.ty),
            InstructionKind::FloatUnary {
                op,
                value: value.op,
            },
        );
        Value {
            op: result,
            ty: value.ty,
        }
    }

    fn int_unary(&mut self, op: IntegerUnaryOp, value: Value) -> Value {
        let result = self.emit(
            self.context.ir(&value.ty),
            InstructionKind::IntegerUnary {
                op,
                value: value.op,
            },
        );
        Value {
            op: result,
            ty: value.ty,
        }
    }

    /// `as_type<T>(x)`: the same bits as another type of the same size.
    fn bitcast(&mut self, value: Value, target: &Ty, line: usize) -> Result<Value> {
        let bits = |ty: &Ty| Some(u32::from(ty.scalar()?.bits()) * u32::from(ty.lanes()?));
        if bits(&value.ty).is_none() || bits(&value.ty) != bits(target) {
            return Err(syntax_error(
                line,
                "as_type between types of different sizes",
            ));
        }
        let (from, to) = (self.context.ir(&value.ty), self.context.ir(target));
        if from == to {
            return Ok(Value {
                op: value.op,
                ty: target.clone(),
            });
        }
        let op = self.emit(
            to,
            InstructionKind::Convert {
                op: ConvertOp::Bitcast,
                value: value.op,
            },
        );
        Ok(Value {
            op,
            ty: target.clone(),
        })
    }

    /// `texture.method(...)`.
    pub fn texture_method(&mut self, expr: &Expr) -> Result<Value> {
        let line = expr.line;
        let ExprKind::Method { object, name, args } = &expr.kind else {
            unreachable!("a method call");
        };
        let texture = self.rvalue(object)?;
        let Ty::Texture(texture_type) = texture.ty.clone() else {
            return Err(syntax_error(
                line,
                format!("method {name} of something not a texture"),
            ));
        };
        match name.as_str() {
            "sample" | "sample_compare" | "gather" => self.sample(
                texture.op,
                &texture_type,
                name == "sample_compare",
                name == "gather",
                args,
                line,
            ),
            "read" => self.read(texture.op, &texture_type, args, line),
            "write" => {
                self.write(texture.op, &texture_type, args, line)?;
                Ok(Value {
                    op: Operand::Bool(false),
                    ty: Ty::Void,
                })
            }
            "get_num_samples" if args.is_empty() => {
                let op = self.emit(
                    Type::u32(),
                    InstructionKind::TextureQuerySamples {
                        texture: texture.op,
                    },
                );
                Ok(Value {
                    op,
                    ty: Ty::Scalar(Scalar::UINT),
                })
            }
            "get_width" | "get_height" | "get_depth" => {
                let component = match name.as_str() {
                    "get_width" => 0,
                    "get_height" => 1,
                    _ => 2,
                };
                let lod = match args.as_slice() {
                    [] => None,
                    [lod] => {
                        let value = self.rvalue(lod)?;
                        Some(self.convert(value, &Ty::Scalar(Scalar::UINT), line)?.op)
                    }
                    _ => return Err(syntax_error(line, format!("{name} takes at most a level"))),
                };
                let op = self.emit(
                    Type::u32(),
                    InstructionKind::TextureQuerySize {
                        texture: texture.op,
                        lod,
                        component,
                    },
                );
                Ok(Value {
                    op,
                    ty: Ty::Scalar(Scalar::UINT),
                })
            }
            _ => Err(syntax_error(
                line,
                format!("unsupported texture method {name}"),
            )),
        }
    }

    fn coordinate(
        &mut self,
        texture: &TextureType,
        arg: &Expr,
        scalar: Scalar,
        line: usize,
    ) -> Result<Operand> {
        let lanes = ir::coordinate_lanes(texture);
        let value = self.rvalue(arg)?;
        if value.ty.lanes() != Some(lanes) {
            return Err(syntax_error(
                line,
                "a texture coordinate of the wrong length",
            ));
        }
        Ok(self.convert(value, &Ty::of(scalar, lanes), line)?.op)
    }

    fn sample(
        &mut self,
        texture: Operand,
        texture_type: &TextureType,
        compare: bool,
        gather: bool,
        args: &[Expr],
        line: usize,
    ) -> Result<Value> {
        if texture_type.access != Access::Sample {
            return Err(syntax_error(
                line,
                "sampling a texture without access::sample",
            ));
        }
        let mut args = args.iter();
        let sampler = self.rvalue(
            args.next()
                .ok_or_else(|| syntax_error(line, "sample needs a sampler"))?,
        )?;
        if sampler.ty != Ty::Sampler {
            return Err(syntax_error(
                line,
                "sample's first argument must be a sampler",
            ));
        }
        let coordinate = self.coordinate(
            texture_type,
            args.next()
                .ok_or_else(|| syntax_error(line, "sample needs a coordinate"))?,
            Scalar::FLOAT,
            line,
        )?;
        let array_index = if texture_type.array {
            let index = self.rvalue(
                args.next()
                    .ok_or_else(|| syntax_error(line, "an array sample needs a slice"))?,
            )?;
            Some(self.convert(index, &Ty::Scalar(Scalar::UINT), line)?.op)
        } else {
            None
        };
        let reference = if compare {
            let value = self.rvalue(
                args.next()
                    .ok_or_else(|| syntax_error(line, "sample_compare needs a reference"))?,
            )?;
            Some(self.convert(value, &Ty::Scalar(Scalar::FLOAT), line)?.op)
        } else {
            None
        };
        let (mut lod, mut bias, mut gradient, mut offset, mut component) =
            (None, None, None, None, None);
        for arg in args {
            match &arg.kind {
                ExprKind::Call {
                    name, args: inner, ..
                } if name == "level" || name == "bias" => {
                    let [value] = inner.as_slice() else {
                        return Err(syntax_error(line, format!("{name}() takes one value")));
                    };
                    let value = self.rvalue(value)?;
                    let value = self.convert(value, &Ty::Scalar(Scalar::FLOAT), line)?.op;
                    if name == "level" {
                        lod = Some(value);
                    } else {
                        bias = Some(value);
                    }
                }
                ExprKind::Call {
                    name, args: inner, ..
                } if name.starts_with("gradient") => {
                    let [dx, dy] = inner.as_slice() else {
                        return Err(syntax_error(line, format!("{name}() takes two values")));
                    };
                    let lanes = match texture_type.dimension {
                        TextureDimension::D1 => 1,
                        TextureDimension::D2 => 2,
                        _ => 3,
                    };
                    let ty = Ty::of(Scalar::FLOAT, lanes);
                    let dx = self.rvalue(dx)?;
                    let dx = self.convert(dx, &ty, line)?.op;
                    let dy = self.rvalue(dy)?;
                    let dy = self.convert(dy, &ty, line)?.op;
                    gradient = Some(Box::new((dx, dy)));
                }
                ExprKind::Call { name, .. } if name == "min_lod_clamp" => {
                    return Err(syntax_error(line, "min_lod_clamp is not supported"));
                }
                ExprKind::Ident(name) if gather && name.starts_with("component::") => {
                    if texture_type.depth {
                        return Err(syntax_error(
                            line,
                            "a depth texture gather has no component",
                        ));
                    }
                    if component.is_some() {
                        return Err(syntax_error(line, "a gather takes one component"));
                    }
                    // The offset parameter precedes the component and has no
                    // conversion from it.
                    if offset.is_none() {
                        return Err(syntax_error(
                            line,
                            "a gather component must follow an offset",
                        ));
                    }
                    component = Some(match name.as_str() {
                        "component::x" => 0,
                        "component::y" => 1,
                        "component::z" => 2,
                        "component::w" => 3,
                        _ => return Err(syntax_error(line, "an unknown gather component")),
                    });
                }
                _ if gather && component.is_none() && offset.is_some() => {
                    if texture_type.depth {
                        return Err(syntax_error(
                            line,
                            "a depth texture gather has no component",
                        ));
                    }
                    let index = self.context.const_index(arg)?;
                    if index > 3 {
                        return Err(syntax_error(line, "a gather component is out of range"));
                    }
                    component = Some(index);
                }
                _ => {
                    if offset.is_some() {
                        return Err(syntax_error(line, "a sampling call takes one offset"));
                    }
                    let value = self.rvalue(arg)?;
                    let lanes = value.ty.lanes().unwrap_or(0);
                    let value = self.convert(value, &Ty::of(Scalar::INT, lanes), line)?;
                    if !is_constant_operand(&value.op) {
                        return Err(syntax_error(line, "a sampling offset must be constant"));
                    }
                    offset = Some(value.op);
                }
            }
        }
        if lod.is_none() && gradient.is_none() && self.stage != Stage::Fragment && !gather {
            return Err(syntax_error(
                line,
                "an implicit level of detail outside a fragment function",
            ));
        }
        let texel = Ty::of(
            match *texture_type.texel {
                Type::Float { bits } => Scalar::Float { bits },
                Type::Int { bits, .. } => Scalar::Int {
                    signed: texture_type.signed,
                    bits,
                },
                _ => return Err(syntax_error(line, "an unsupported texel type")),
            },
            4,
        );
        let result_ty = if compare {
            Ty::Scalar(Scalar::FLOAT)
        } else {
            texel.clone()
        };
        let op = self.emit(
            self.context.ir(&result_ty),
            InstructionKind::TextureSample {
                texture,
                sampler: sampler.op,
                coordinate,
                array_index,
                offset,
                lod,
                gradient,
                bias,
                gather: if gather {
                    Some(component.unwrap_or(0))
                } else {
                    None
                },
                compare: reference,
            },
        );
        let value = Value { op, ty: result_ty };
        // A depth texture samples as one value.
        if texture_type.depth && !compare && !gather {
            return self.swizzle(value, &[0], line);
        }
        Ok(value)
    }

    fn read(
        &mut self,
        texture: Operand,
        texture_type: &TextureType,
        args: &[Expr],
        line: usize,
    ) -> Result<Value> {
        let mut args = args.iter();
        let coordinate = self.coordinate(
            texture_type,
            args.next()
                .ok_or_else(|| syntax_error(line, "read needs a coordinate"))?,
            Scalar::UINT,
            line,
        )?;
        let mut next_uint = |lowerer: &mut Self, what: &str| -> Result<Option<Operand>> {
            match args.next() {
                Some(arg) => {
                    let value = lowerer.rvalue(arg)?;
                    let _ = what;
                    Ok(Some(
                        lowerer.convert(value, &Ty::Scalar(Scalar::UINT), line)?.op,
                    ))
                }
                None => Ok(None),
            }
        };
        let array_index = if texture_type.array {
            next_uint(self, "slice")?
        } else {
            None
        };
        let (sample, lod) = if texture_type.multisampled {
            (next_uint(self, "sample")?, None)
        } else {
            (None, next_uint(self, "level")?)
        };
        if lod.is_some() && texture_type.dimension == TextureDimension::Buffer {
            return Err(syntax_error(
                line,
                "a texture_buffer has no mipmap level to read",
            ));
        }
        let texel = Ty::of(
            match *texture_type.texel {
                Type::Float { bits } => Scalar::Float { bits },
                Type::Int { bits, .. } => Scalar::Int {
                    signed: texture_type.signed,
                    bits,
                },
                _ => return Err(syntax_error(line, "an unsupported texel type")),
            },
            4,
        );
        let op = self.emit(
            self.context.ir(&texel),
            InstructionKind::TextureRead {
                texture,
                coordinate,
                array_index,
                lod,
                sample,
            },
        );
        let value = Value { op, ty: texel };
        if texture_type.depth {
            return self.swizzle(value, &[0], line);
        }
        Ok(value)
    }

    fn write(
        &mut self,
        texture: Operand,
        texture_type: &TextureType,
        args: &[Expr],
        line: usize,
    ) -> Result<()> {
        if texture_type.access == Access::Sample || texture_type.access == Access::Read {
            return Err(syntax_error(line, "writing a texture without write access"));
        }
        let [value, coordinate, rest @ ..] = args else {
            return Err(syntax_error(line, "write needs a value and a coordinate"));
        };
        let texel = Ty::of(
            match *texture_type.texel {
                Type::Float { bits } => Scalar::Float { bits },
                Type::Int { bits, .. } => Scalar::Int {
                    signed: texture_type.signed,
                    bits,
                },
                _ => return Err(syntax_error(line, "an unsupported texel type")),
            },
            4,
        );
        let value = self.rvalue(value)?;
        let value = self.convert(value, &texel, line)?.op;
        let coordinate = self.coordinate(texture_type, coordinate, Scalar::UINT, line)?;
        let array_index = match (texture_type.array, rest) {
            (true, [slice, ..]) => {
                let slice = self.rvalue(slice)?;
                Some(self.convert(slice, &Ty::Scalar(Scalar::UINT), line)?.op)
            }
            (true, []) => return Err(syntax_error(line, "an array write needs a slice")),
            (false, []) => None,
            (false, [level])
                if matches!(self.context.const_number(level), Some(Number::Int(0))) =>
            {
                None
            }
            _ => return Err(syntax_error(line, "a write to a level other than zero")),
        };
        self.emit_void(InstructionKind::TextureWrite {
            texture,
            coordinate,
            array_index,
            value,
        });
        Ok(())
    }
}

enum Direction {
    Pack,
    Unpack,
}

/// Normalized integers sharing 32 bits.
#[derive(Clone, Copy)]
struct Packing {
    signed: bool,
    lanes: u8,
}

impl Packing {
    fn bits(self) -> u32 {
        32 / u32::from(self.lanes)
    }

    /// What 1.0 is stored as.
    fn scale(self) -> f64 {
        let magnitude = self.bits() - u32::from(self.signed);
        f64::from((1u32 << magnitude) - 1)
    }
}

/// The packing `pack_float_to_unorm4x8` and its relatives name.
fn packing(name: &str) -> Option<(Direction, Packing)> {
    let (direction, format) = match name.strip_prefix("pack_float_to_") {
        Some(format) => (Direction::Pack, format),
        None => (
            Direction::Unpack,
            name.strip_prefix("unpack_")?.strip_suffix("_to_float")?,
        ),
    };
    let (signed, lanes) = match format {
        "unorm4x8" => (false, 4),
        "snorm4x8" => (true, 4),
        "unorm2x16" => (false, 2),
        "snorm2x16" => (true, 2),
        _ => return None,
    };
    Some((direction, Packing { signed, lanes }))
}

fn is_constant_operand(op: &Operand) -> bool {
    super::expr::is_constant(op)
}

/// The read-modify-write an `atomic_*_explicit` function names; min and max
/// are unsigned until the atomic type says otherwise.
fn atomic_op(name: &str) -> Option<ir::AtomicOp> {
    Some(match name {
        "atomic_fetch_add_explicit" => ir::AtomicOp::Add,
        "atomic_fetch_sub_explicit" => ir::AtomicOp::Subtract,
        "atomic_fetch_min_explicit" => ir::AtomicOp::MinimumUnsigned,
        "atomic_fetch_max_explicit" => ir::AtomicOp::MaximumUnsigned,
        "atomic_fetch_and_explicit" => ir::AtomicOp::And,
        "atomic_fetch_or_explicit" => ir::AtomicOp::Or,
        "atomic_fetch_xor_explicit" => ir::AtomicOp::Xor,
        "atomic_exchange_explicit" => ir::AtomicOp::Exchange,
        _ => return None,
    })
}

/// `mem_flags::mem_none`, `mem_device`, `mem_threadgroup`, `mem_texture`, and
/// their `|`.
fn mem_flags(flags: &Expr, memory: &mut ir::BarrierMemory) -> Result<()> {
    match &flags.kind {
        ExprKind::Binary("|", a, b) => {
            mem_flags(a, memory)?;
            mem_flags(b, memory)
        }
        ExprKind::Ident(flag) => {
            match flag.as_str() {
                "mem_none" => {}
                "mem_device" => memory.device = true,
                "mem_threadgroup" => memory.threadgroup = true,
                "mem_texture" => memory.texture = true,
                _ => {
                    return Err(syntax_error(
                        flags.line,
                        format!("unknown memory flag {flag}"),
                    ));
                }
            }
            Ok(())
        }
        _ => Err(syntax_error(
            flags.line,
            "a barrier's memory flags are not constant",
        )),
    }
}
