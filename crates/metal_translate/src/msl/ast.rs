//! The syntax tree of a Metal source library.

use crate::ir::{Stage, TextureType, Type};

/// A scalar as Metal source spells it. The IR's integers are signless, so
/// signedness lives here and chooses the operation each use lowers to.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Scalar {
    Bool,
    Int { signed: bool, bits: u8 },
    Float { bits: u8 },
}

impl Scalar {
    pub const INT: Scalar = Scalar::Int {
        signed: true,
        bits: 32,
    };
    pub const UINT: Scalar = Scalar::Int {
        signed: false,
        bits: 32,
    };
    pub const FLOAT: Scalar = Scalar::Float { bits: 32 };
    pub const UCHAR: Scalar = Scalar::Int {
        signed: false,
        bits: 8,
    };

    pub fn is_integer(self) -> bool {
        matches!(self, Scalar::Int { .. })
    }

    pub fn is_signed(self) -> bool {
        matches!(self, Scalar::Int { signed: true, .. })
    }

    pub fn bits(self) -> u8 {
        match self {
            Scalar::Bool => 1,
            Scalar::Int { bits, .. } | Scalar::Float { bits } => bits,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Ty {
    Void,
    Scalar(Scalar),
    Vector(Scalar, u8),
    /// `packed_floatN`: a vector laid out as its lanes alone, aligned to one
    /// lane. A value of one is an ordinary vector; only memory is packed.
    Packed(Scalar, u8),
    /// A `bool` in memory: one byte holding zero or one. A value of one is an
    /// ordinary `bool`; only memory holds the byte, as SPIR-V keeps `bool`
    /// out of buffers.
    ByteBool,
    /// A function template's type parameter, bound per call.
    Param(String),
    /// `floatCxR`: `columns` column vectors of `rows` lanes each.
    Matrix {
        scalar: Scalar,
        columns: u8,
        rows: u8,
    },
    Array(Box<Ty>, u32),
    /// An array bound deduced from a function template's argument.
    ArrayParam(Box<Ty>, String),
    /// `vec<T, N>`, `matrix<T, C, R>` and `texture2d<T>` naming a template
    /// parameter. The texture's own element is a placeholder.
    VectorOf(Box<Ty>, Dim),
    MatrixOf(Box<Ty>, Dim, Dim),
    TextureOf(Box<TextureType>, Box<Ty>),
    /// A class template's `Name<args>`. One with neither a constructor nor a
    /// parameter among its arguments is a [`Ty::Struct`] instead.
    Class(String, Vec<TemplateArg>),
    /// `metal::make_unsigned_t<T>`.
    MakeUnsigned(Box<Ty>),
    /// `metal::conditional_t<condition, T, U>`.
    Conditional(Box<Expr>, Box<Ty>, Box<Ty>),
    /// A function's `auto` result: whatever its first `return` gives.
    Auto,
    /// An index into [`Program::structs`].
    Struct(usize),
    Texture(TextureType),
    Sampler,
    /// `SPACE T*` as a structure member, which a structure holds only as a
    /// name for a buffer: see `Context::has_handles`.
    Pointer(Space, Box<Ty>),
}

/// A number a type is spelled with.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Dim {
    Fixed(u32),
    /// A template's value parameter.
    Param(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum TemplateArg {
    Type(Ty),
    Value(Dim),
}

impl TemplateArg {
    fn is_dependent(&self) -> bool {
        match self {
            TemplateArg::Type(ty) => ty.is_dependent(),
            TemplateArg::Value(dim) => matches!(dim, Dim::Param(_)),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct TemplateParam {
    pub name: String,
    pub kind: TemplateParamKind,
}

#[derive(Clone, Debug)]
pub(super) enum TemplateParamKind {
    /// `typename T`, and the type it defaults to.
    Type(Option<Ty>),
    Value(Scalar),
}

/// The texel type and signedness of a texture of `element`s. A `half` or
/// `short` texture keeps its width here; the SPIR-V emitter converts at the
/// image access, since Vulkan's sampled type is always 32-bit.
pub(super) fn texture_element(element: Scalar) -> Option<(Type, bool)> {
    match element {
        Scalar::Float {
            bits: bits @ (16 | 32),
        } => Some((Type::Float { bits }, false)),
        Scalar::Int {
            signed,
            bits: bits @ (16 | 32),
        } => Some((
            Type::Int {
                bits,
                signed: false,
            },
            signed,
        )),
        _ => None,
    }
}

impl Ty {
    /// Whether the type names a template parameter.
    pub fn is_dependent(&self) -> bool {
        match self {
            Ty::Param(_) | Ty::ArrayParam(..) => true,
            Ty::VectorOf(..) | Ty::MatrixOf(..) | Ty::TextureOf(..) => true,
            Ty::MakeUnsigned(_) | Ty::Conditional(..) => true,
            Ty::Class(_, args) => args.iter().any(TemplateArg::is_dependent),
            Ty::Array(element, _) | Ty::Pointer(_, element) => element.is_dependent(),
            _ => false,
        }
    }

    /// The scalar of a scalar or vector type.
    pub fn scalar(&self) -> Option<Scalar> {
        match self {
            Ty::Scalar(scalar) | Ty::Vector(scalar, _) => Some(*scalar),
            _ => None,
        }
    }

    /// One for a scalar, the lane count for a vector.
    pub fn lanes(&self) -> Option<u8> {
        match self {
            Ty::Scalar(_) => Some(1),
            Ty::Vector(_, lanes) => Some(*lanes),
            _ => None,
        }
    }

    /// The type a value of this type has: a packed vector's is the vector.
    pub fn unpacked(&self) -> Ty {
        match self {
            Ty::Packed(scalar, lanes) => Ty::Vector(*scalar, *lanes),
            Ty::ByteBool => Ty::Scalar(Scalar::Bool),
            ty => ty.clone(),
        }
    }

    /// The type memory holds a value of this type as: a `bool` is a byte.
    pub fn in_memory(&self) -> Ty {
        match self {
            Ty::Scalar(Scalar::Bool) => Ty::ByteBool,
            Ty::Array(element, count) => Ty::Array(Box::new(element.in_memory()), *count),
            Ty::ArrayParam(element, name) => {
                Ty::ArrayParam(Box::new(element.in_memory()), name.clone())
            }
            ty => ty.clone(),
        }
    }

    /// A matrix's column type.
    pub fn column(&self) -> Option<Ty> {
        match self {
            Ty::Matrix { scalar, rows, .. } => Some(Ty::Vector(*scalar, *rows)),
            _ => None,
        }
    }

    /// The scalar or vector of `lanes` lanes of `scalar`.
    pub fn of(scalar: Scalar, lanes: u8) -> Ty {
        if lanes == 1 {
            Ty::Scalar(scalar)
        } else {
            Ty::Vector(scalar, lanes)
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Expr {
    pub kind: ExprKind,
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum ExprKind {
    Ident(String),
    Int {
        value: u64,
        unsigned: bool,
    },
    Float {
        value: f64,
        half: bool,
    },
    Bool(bool),
    /// `-`, `+`, `!`, `~`, the prefix `++` and `--`, and `&` and `*` on
    /// pointers.
    Unary(&'static str, Box<Expr>),
    /// The postfix `++` and `--`.
    Postfix(&'static str, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
    /// `=` with `None`, or a compound assignment with its operator.
    Assign(Option<&'static str>, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    /// A free function: Metal's library, or a template such as `as_type<T>`.
    Call {
        name: String,
        template: Vec<TemplateArg>,
        args: Vec<Expr>,
    },
    /// `metal::numeric_limits<T>::max()` and its like.
    Limit(Limit, Ty),
    /// A condition on a type, such as `metal::is_scalar_v<T>`.
    Trait(String, Box<Ty>),
    /// `float4(...)` and the like.
    Construct(Ty, Vec<Expr>),
    /// `(T)x`.
    Cast(Ty, Box<Expr>),
    /// `reinterpret_cast<SPACE atomic_T *>(pointer)`, which reaches memory
    /// through Metal's atomic functions.
    AtomicCast(Scalar, Box<Expr>),
    /// `(SPACE T*)pointer` or `reinterpret_cast<SPACE T*>(pointer)`.
    PointerCast(Option<Space>, Ty, Box<Expr>),
    /// `(T){ .a = x, .b = y }`, or with the designators left out.
    CompoundLiteral(Ty, Vec<(Option<String>, Expr)>),
    /// `{ a, b, c }` initializing an array or a structure.
    InitList(Vec<Expr>),
    Member(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Method {
        object: Box<Expr>,
        name: String,
        args: Vec<Expr>,
    },
}

/// A member of `numeric_limits`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Limit {
    Min,
    Max,
    Lowest,
}

#[derive(Clone, Debug)]
pub(super) enum Stmt {
    Decl {
        ty: Ty,
        name: String,
        init: Option<Expr>,
        line: usize,
    },
    /// `auto name = init`: a local of the initializer's type.
    Auto {
        name: String,
        init: Expr,
        line: usize,
    },
    /// `SPACE T* const name = init`: a pointer that always names what it was
    /// given.
    Pointer {
        ty: Ty,
        name: String,
        init: Expr,
    },
    /// A `threadgroup` variable, shared by the threadgroup and therefore
    /// never initialized where it is declared.
    Threadgroup {
        ty: Ty,
        name: String,
        line: usize,
    },
    /// `SPACE T& name = init` or `SPACE auto& name = init`, with `ty` left
    /// out: another name for the place `init` names.
    Reference {
        space: Option<Space>,
        ty: Option<Ty>,
        name: String,
        init: Expr,
        line: usize,
    },
    Expr(Expr),
    If {
        condition: Expr,
        then: Vec<Stmt>,
        otherwise: Option<Vec<Stmt>>,
    },
    While {
        condition: Expr,
        body: Vec<Stmt>,
    },
    DoWhile {
        body: Vec<Stmt>,
        condition: Expr,
    },
    For {
        init: Vec<Stmt>,
        condition: Option<Expr>,
        step: Option<Expr>,
        body: Vec<Stmt>,
    },
    Switch {
        selector: Expr,
        cases: Vec<Case>,
        line: usize,
    },
    Break(usize),
    Continue(usize),
    Return(Option<Expr>, usize),
    Block(Vec<Stmt>),
}

/// The statements from one `case` or `default` label of a `switch` to the
/// next label. Control falls through from each case to the next.
#[derive(Clone, Debug)]
pub(super) struct Case {
    /// The `case` label's value; `None` for `default`.
    pub label: Option<Expr>,
    pub body: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub(super) struct Attribute {
    pub name: String,
    pub args: Vec<Expr>,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub(super) struct Field {
    pub name: String,
    pub ty: Ty,
    pub attributes: Vec<Attribute>,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub(super) struct StructDef {
    pub name: String,
    pub fields: Vec<Field>,
    /// The class template and arguments this is an instance of.
    pub instance: Option<(String, Vec<TemplateArg>)>,
}

/// A class template. One with a constructor makes the temporaries that copy
/// an argument in and out of a call: see `lower::object`.
#[derive(Clone, Debug)]
pub(super) struct ClassDef {
    pub name: String,
    pub params: Vec<TemplateParam>,
    pub members: Vec<ClassMember>,
    pub constructor: Option<Constructor>,
    pub destructor: Vec<Stmt>,
    /// The place `operator SPACE T&()` names.
    pub conversion: Option<Expr>,
}

#[derive(Clone, Debug)]
pub(super) struct ClassMember {
    pub name: String,
    pub ty: Ty,
    /// `SPACE T& name`: another name for a place the constructor is given.
    pub reference: bool,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub(super) struct Constructor {
    pub params: Vec<Param>,
    pub initializers: Vec<(String, Expr)>,
    pub body: Vec<Stmt>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Space {
    Constant,
    Device,
    Thread,
    Threadgroup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Indirection {
    Value,
    Reference,
    Pointer,
}

#[derive(Clone, Debug)]
pub(super) struct Param {
    pub ty: Ty,
    pub name: String,
    /// `= value`: the argument a call that stops short of this parameter
    /// passes.
    pub default: Option<Expr>,
    pub space: Option<Space>,
    pub indirection: Indirection,
    /// Whether `const` qualifies it: a reference to `const` also takes a value.
    pub constant: bool,
    pub attributes: Vec<Attribute>,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub(super) struct FunctionDef {
    pub stage: Option<Stage>,
    pub early_fragment_tests: bool,
    pub max_total_threads: Option<Expr>,
    pub template: Vec<TemplateParam>,
    /// For a static member of a class template's specialization, the
    /// arguments it specializes the class for.
    pub owner: Vec<TemplateArg>,
    pub ret: Ty,
    pub name: String,
    pub params: Vec<Param>,
    pub body: Vec<Stmt>,
    pub line: usize,
}

/// A `constant` variable at file scope: a lookup table or a remapping array.
#[derive(Clone, Debug)]
pub(super) struct Global {
    pub name: String,
    pub ty: Ty,
    pub init: Option<Expr>,
    pub function_constant: Option<Expr>,
    pub line: usize,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Program {
    pub structs: Vec<StructDef>,
    pub classes: Vec<ClassDef>,
    pub globals: Vec<Global>,
    pub functions: Vec<FunctionDef>,
    /// Every `constexpr sampler`, which an entry point that can see one takes
    /// as a hidden `[[__inline_sampler(n)]]` parameter indexing this list.
    pub inline_samplers: Vec<crate::ir::InlineSampler>,
    /// Each enumerator: its value and its enumeration's underlying type,
    /// which stands in for the enumeration.
    pub enumerators: std::collections::HashMap<String, (u64, Scalar)>,
    /// Declarations which could not be parsed. Only what uses one fails.
    pub failed: Vec<FailedItem>,
}

impl Program {
    /// The structure `name<args>` was made into, where it was.
    pub fn instance(&self, name: &str, args: &[TemplateArg]) -> Option<usize> {
        self.structs.iter().position(|structure| {
            structure
                .instance
                .as_ref()
                .is_some_and(|(template, with)| template == name && with == args)
        })
    }
}

/// A file-scope declaration the parser skipped, and why.
#[derive(Clone, Debug)]
pub(super) struct FailedItem {
    /// The name it declares: a function, a variable or a type.
    pub name: Option<String>,
    /// Whether that function is an entry point.
    pub entry: bool,
    pub error: crate::TranslateError,
}

/// The attribute that marks a hidden parameter as an inline sampler.
pub(super) const INLINE_SAMPLER: &str = "__inline_sampler";
