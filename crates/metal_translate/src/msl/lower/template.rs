//! Template parameters: what a call binds them to, and the types that name
//! them.

use super::expr::describe;
use super::*;

/// What the template parameters in scope are bound to.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Bindings {
    pub types: HashMap<String, Ty>,
    pub values: HashMap<String, u32>,
    /// Those the program spelled out, which no argument deduces again.
    fixed: Vec<String>,
}

impl Bindings {
    /// `params` bound to the arguments `<...>` lists, which may stop short.
    pub fn explicit(params: &[TemplateParam], args: &[TemplateArg], line: usize) -> Result<Self> {
        let mut bindings = Bindings::default();
        if args.len() > params.len() {
            return Err(syntax_error(line, "too many template arguments"));
        }
        for (param, arg) in params.iter().zip(args) {
            match (&param.kind, arg) {
                (TemplateParamKind::Type(_), TemplateArg::Type(ty)) => {
                    bindings.types.insert(param.name.clone(), ty.clone());
                }
                (TemplateParamKind::Value(_), TemplateArg::Value(Dim::Fixed(value))) => {
                    bindings.values.insert(param.name.clone(), *value);
                }
                _ => {
                    return Err(syntax_error(
                        line,
                        format!("a template argument of the wrong kind for {}", param.name),
                    ));
                }
            }
            bindings.fixed.push(param.name.clone());
        }
        Ok(bindings)
    }

    fn dim(&self, dim: &Dim, line: usize) -> Result<u32> {
        match dim {
            Dim::Fixed(value) => Ok(*value),
            Dim::Param(name) => self.values.get(name).copied().ok_or_else(|| {
                syntax_error(
                    line,
                    format!("template value {name} is not deduced from the call"),
                )
            }),
        }
    }

    fn bind_dim(&mut self, dim: &Dim, actual: u32, line: usize) -> Result<()> {
        match dim {
            Dim::Fixed(value) if *value == actual => Ok(()),
            Dim::Fixed(value) => Err(syntax_error(
                line,
                format!("a dimension of {actual} where {value} is needed"),
            )),
            Dim::Param(name) if self.fixed.contains(name) => Ok(()),
            Dim::Param(name) => match self.values.insert(name.clone(), actual) {
                Some(bound) if bound != actual => Err(syntax_error(
                    line,
                    format!("template value {name} is deduced as both {bound} and {actual}"),
                )),
                _ => Ok(()),
            },
        }
    }

    /// Bind the parameters `declared` names from the type an argument has, as
    /// C++ deduces them.
    pub fn deduce(
        &mut self,
        context: &Context<'_>,
        declared: &Ty,
        actual: &Ty,
        line: usize,
    ) -> Result<()> {
        let mismatch = || {
            syntax_error(
                line,
                format!("{} does not match {}", describe(actual), describe(declared)),
            )
        };
        match (declared, actual) {
            (Ty::Param(name), _) if self.fixed.contains(name) => Ok(()),
            (Ty::Param(name), _) => {
                let actual = actual.unpacked();
                match self.types.get(name) {
                    Some(bound) if *bound != actual => Err(syntax_error(
                        line,
                        format!(
                            "template parameter {name} is deduced as both {} and {}",
                            describe(bound),
                            describe(&actual)
                        ),
                    )),
                    Some(_) => Ok(()),
                    None => {
                        self.types.insert(name.clone(), actual);
                        Ok(())
                    }
                }
            }
            (Ty::Array(declared, _), Ty::Array(actual, _)) => {
                self.deduce(context, declared, actual, line)
            }
            (Ty::ArrayParam(declared, name), Ty::Array(actual, count)) => {
                self.bind_dim(&Dim::Param(name.clone()), *count, line)?;
                self.deduce(context, declared, actual, line)
            }
            (Ty::VectorOf(element, lanes), Ty::Vector(scalar, count)) => {
                self.bind_dim(lanes, u32::from(*count), line)?;
                self.deduce(context, element, &Ty::Scalar(*scalar), line)
            }
            (
                Ty::MatrixOf(element, columns, rows),
                Ty::Matrix {
                    scalar,
                    columns: c,
                    rows: r,
                },
            ) => {
                self.bind_dim(columns, u32::from(*c), line)?;
                self.bind_dim(rows, u32::from(*r), line)?;
                self.deduce(context, element, &Ty::Scalar(*scalar), line)
            }
            (Ty::TextureOf(shape, element), Ty::Texture(texture)) => {
                let same = shape.dimension == texture.dimension
                    && shape.array == texture.array
                    && shape.multisampled == texture.multisampled
                    && shape.depth == texture.depth
                    && shape.access == texture.access;
                if !same {
                    return Err(mismatch());
                }
                self.deduce(context, element, &texel(texture), line)
            }
            (Ty::Class(name, declared), Ty::Struct(index)) => {
                let Some((_, actual)) = context.program.structs[*index]
                    .instance
                    .as_ref()
                    .filter(|(template, _)| template == name)
                else {
                    return Err(mismatch());
                };
                self.deduce_args(context, declared, actual, line)
            }
            (declared, _) if declared.is_dependent() => Err(mismatch()),
            _ => Ok(()),
        }
    }

    /// Match a class template's arguments against the pattern of one of its
    /// specializations.
    pub fn deduce_args(
        &mut self,
        context: &Context<'_>,
        declared: &[TemplateArg],
        actual: &[TemplateArg],
        line: usize,
    ) -> Result<()> {
        let mismatch = || syntax_error(line, "template arguments which do not match");
        if declared.len() != actual.len() {
            return Err(mismatch());
        }
        for (declared, actual) in declared.iter().zip(actual) {
            match (declared, actual) {
                (TemplateArg::Type(declared), TemplateArg::Type(actual)) => {
                    if !declared.is_dependent() && declared != actual {
                        return Err(mismatch());
                    }
                    self.deduce(context, declared, actual, line)?;
                }
                (TemplateArg::Value(dim), TemplateArg::Value(Dim::Fixed(actual))) => {
                    self.bind_dim(dim, *actual, line)?;
                }
                _ => return Err(mismatch()),
            }
        }
        Ok(())
    }
}

/// A texture's element type, as `read` and `sample` return lanes of.
fn texel(texture: &crate::ir::TextureType) -> Ty {
    Ty::Scalar(match *texture.texel {
        Type::Int { bits, .. } => Scalar::Int {
            signed: texture.signed,
            bits,
        },
        Type::Float { bits } => Scalar::Float { bits },
        _ => unreachable!("the parser admits only numeric elements"),
    })
}

/// How closely a parameter type constrains its argument, which orders the
/// templates a call fits: more for each level C++ would have to match.
pub(super) fn specificity(ty: &Ty) -> u32 {
    const CONCRETE: u32 = 16;
    let arg = |arg: &TemplateArg| match arg {
        TemplateArg::Type(ty) => specificity(ty),
        TemplateArg::Value(dim) => dim_specificity(dim),
    };
    match ty {
        Ty::Param(_) => 0,
        Ty::Array(element, _) => 2 + specificity(element),
        Ty::ArrayParam(element, _) | Ty::TextureOf(_, element) => 1 + specificity(element),
        Ty::VectorOf(element, lanes) => 1 + specificity(element) + dim_specificity(lanes),
        Ty::MatrixOf(element, columns, rows) => {
            1 + specificity(element) + dim_specificity(columns) + dim_specificity(rows)
        }
        Ty::Class(_, args) => 1 + args.iter().map(arg).sum::<u32>(),
        _ => CONCRETE,
    }
}

fn dim_specificity(dim: &Dim) -> u32 {
    u32::from(matches!(dim, Dim::Fixed(_)))
}

impl Context<'_> {
    /// `ty` with each template parameter it names replaced by its binding.
    pub(super) fn substitute(&self, ty: &Ty, bindings: &Bindings, line: usize) -> Result<Ty> {
        let scalar = |element: &Ty| match self.substitute(element, bindings, line)? {
            Ty::Scalar(scalar) => Ok(scalar),
            other => Err(syntax_error(
                line,
                format!("{} is not a scalar element", describe(&other)),
            )),
        };
        let shape = |dim: &Dim| match bindings.dim(dim, line)? {
            lanes @ 2..=4 => Ok(lanes as u8),
            _ => Err(syntax_error(
                line,
                "a vector or matrix dimension not 2 to 4",
            )),
        };
        Ok(match ty {
            Ty::Param(name) => bindings.types.get(name).cloned().ok_or_else(|| {
                syntax_error(
                    line,
                    format!("template parameter {name} is not deduced from the call"),
                )
            })?,
            Ty::Array(element, count) => {
                Ty::Array(Box::new(self.substitute(element, bindings, line)?), *count)
            }
            Ty::ArrayParam(element, name) => Ty::Array(
                Box::new(self.substitute(element, bindings, line)?),
                bindings.dim(&Dim::Param(name.clone()), line)?,
            ),
            Ty::VectorOf(element, lanes) => Ty::Vector(scalar(element)?, shape(lanes)?),
            Ty::MatrixOf(element, columns, rows) => Ty::Matrix {
                scalar: scalar(element)?,
                columns: shape(columns)?,
                rows: shape(rows)?,
            },
            Ty::TextureOf(shape, element) => {
                let (texel, signed) = texture_element(scalar(element)?)
                    .ok_or_else(|| syntax_error(line, "unsupported texture element type"))?;
                Ty::Texture(crate::ir::TextureType {
                    texel: Box::new(texel),
                    signed,
                    ..(**shape).clone()
                })
            }
            Ty::Class(name, args) => {
                let args = self.substitute_args(args, bindings, line)?;
                match self.program.instance(name, &args) {
                    Some(index) => Ty::Struct(index),
                    None => Ty::Class(name.clone(), args),
                }
            }
            Ty::MakeUnsigned(inner) => match self.substitute(inner, bindings, line)? {
                Ty::Scalar(Scalar::Int { bits, .. }) => Ty::Scalar(Scalar::Int {
                    signed: false,
                    bits,
                }),
                Ty::Vector(Scalar::Int { bits, .. }, lanes) => Ty::Vector(
                    Scalar::Int {
                        signed: false,
                        bits,
                    },
                    lanes,
                ),
                other => {
                    return Err(syntax_error(
                        line,
                        format!("make_unsigned_t of {}", describe(&other)),
                    ));
                }
            },
            Ty::Conditional(condition, yes, no) => {
                let chosen = match self.truth(condition, bindings, line)? {
                    true => yes,
                    false => no,
                };
                self.substitute(chosen, bindings, line)?
            }
            Ty::Pointer(space, pointee) => {
                Ty::Pointer(*space, Box::new(self.substitute(pointee, bindings, line)?))
            }
            ty => ty.clone(),
        })
    }

    pub(super) fn substitute_args(
        &self,
        args: &[TemplateArg],
        bindings: &Bindings,
        line: usize,
    ) -> Result<Vec<TemplateArg>> {
        args.iter()
            .map(|arg| {
                Ok(match arg {
                    TemplateArg::Type(ty) => {
                        TemplateArg::Type(self.substitute(ty, bindings, line)?)
                    }
                    TemplateArg::Value(dim) => {
                        TemplateArg::Value(Dim::Fixed(bindings.dim(dim, line)?))
                    }
                })
            })
            .collect()
    }

    /// The value of a condition over template parameters.
    pub(super) fn truth(&self, condition: &Expr, bindings: &Bindings, line: usize) -> Result<bool> {
        match &condition.kind {
            ExprKind::Bool(value) => Ok(*value),
            ExprKind::Trait(name, ty) => {
                let ty = self.substitute(ty, bindings, line)?;
                match name.as_str() {
                    "is_scalar_v" => Ok(matches!(ty, Ty::Scalar(_))),
                    "is_vector_v" => Ok(matches!(ty, Ty::Vector(..))),
                    _ => Err(syntax_error(line, format!("unsupported type trait {name}"))),
                }
            }
            ExprKind::Unary("!", inner) => Ok(!self.truth(inner, bindings, line)?),
            ExprKind::Binary("&&", a, b) => {
                Ok(self.truth(a, bindings, line)? && self.truth(b, bindings, line)?)
            }
            ExprKind::Binary("||", a, b) => {
                Ok(self.truth(a, bindings, line)? || self.truth(b, bindings, line)?)
            }
            _ => Err(syntax_error(line, "unsupported template condition")),
        }
    }
}
