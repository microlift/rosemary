//! A recursive-descent parser for the C++ subset Metal source is written in.

use super::ast::*;
use super::lex::{EMPTY_STRING, Kind, Token};
use super::syntax_error;
use crate::TranslateError;
use crate::ir::{Access, Stage, TextureDimension, TextureType, Type};

pub(super) fn parse(tokens: &[Token]) -> Result<Program> {
    let mut parser = Parser {
        tokens,
        at: 0,
        program: Program::default(),
        file_samplers: Vec::new(),
        local_samplers: Vec::new(),
        aliases: std::collections::HashMap::new(),
        array_templates: std::collections::HashSet::new(),
        class_templates: std::collections::HashMap::new(),
        type_params: Vec::new(),
        value_params: Vec::new(),
        local_aliases: Vec::new(),
        bound_values: Vec::new(),
        half_shift: false,
    };
    parser.program()?;
    Ok(parser.program)
}

struct Parser<'a> {
    tokens: &'a [Token],
    at: usize,
    program: Program,
    /// File-scope `constexpr sampler`s declared so far, by name, each an index
    /// into [`Program::inline_samplers`].
    file_samplers: Vec<(String, usize)>,
    /// Those declared in the function being parsed.
    local_samplers: Vec<(String, usize, usize)>,
    /// `typedef` names of types other than structures.
    aliases: std::collections::HashMap<String, Ty>,
    /// Class templates which are an array of `N` `T`s and nothing more, as
    /// SPIRV-Cross's `spvUnsafeArray` is: an array with value semantics.
    array_templates: std::collections::HashSet<String>,
    class_templates: std::collections::HashMap<String, ClassTemplate>,
    /// The type parameters of the template being parsed.
    type_params: Vec<String>,
    value_params: Vec<(String, Scalar)>,
    /// Types named by a `using` in an enclosing block, or by the arguments of
    /// the class template being instantiated; the last of a name is meant.
    local_aliases: Vec<(String, Ty)>,
    /// Values the arguments of that class template give its parameters.
    bound_values: Vec<(String, u32)>,
    /// Whether the first `>` of the `>>` at the cursor closed a template.
    half_shift: bool,
}

/// What the parser keeps of a class template.
struct ClassTemplate {
    params: Vec<TemplateParam>,
    /// Where the `{` of a plain aggregate is, which every use with concrete
    /// arguments parses again as a structure of its own. `None` for a class
    /// with a constructor: see [`ClassDef`].
    body: Option<usize>,
}

type Result<T> = std::result::Result<T, TranslateError>;

impl Parser<'_> {
    fn line(&self) -> usize {
        self.tokens
            .get(self.at)
            .or(self.tokens.last())
            .map_or(1, |token| token.line)
    }

    fn peek(&self) -> Option<&Kind> {
        self.tokens.get(self.at).map(|token| &token.kind)
    }

    fn peek_at(&self, offset: usize) -> Option<&Kind> {
        self.tokens.get(self.at + offset).map(|token| &token.kind)
    }

    fn is_punct(&self, punct: &str) -> bool {
        matches!(self.peek(), Some(Kind::Punct(p)) if *p == punct)
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Kind::Ident(w)) if w == word)
    }

    fn eat(&mut self, punct: &str) -> bool {
        if self.is_punct(punct) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if self.is_word(word) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, punct: &str) -> Result<()> {
        if self.eat(punct) {
            Ok(())
        } else {
            Err(self.error(format!("expected `{punct}`")))
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.peek() {
            Some(Kind::Ident(name)) => {
                let name = name.clone();
                self.at += 1;
                Ok(name)
            }
            _ => Err(self.error("expected an identifier")),
        }
    }

    fn error(&self, message: impl Into<String>) -> TranslateError {
        let found = match self.peek() {
            Some(Kind::Ident(name)) => format!(" at `{name}`"),
            Some(Kind::Punct(punct)) => format!(" at `{punct}`"),
            Some(Kind::Int { value, .. }) => format!(" at `{value}`"),
            Some(Kind::Float { value, .. }) => format!(" at `{value}`"),
            None => " at the end of the source".to_string(),
        };
        syntax_error(self.line(), format!("{}{found}", message.into()))
    }

    fn program(&mut self) -> Result<()> {
        while self.peek().is_some() {
            if self.eat(";") {
                continue;
            }
            if self.eat_word("using") {
                // `using namespace metal;` is the only form Metal source uses.
                while !self.eat(";") {
                    if self.peek().is_none() {
                        return Err(self.error("unterminated using declaration"));
                    }
                    self.at += 1;
                }
                continue;
            }
            let start = self.at;
            let parsed =
                if self.is_word("struct") && matches!(self.peek_at(2), Some(Kind::Punct("{"))) {
                    self.structure()
                } else if self.eat_word("typedef") {
                    self.typedef()
                } else if self.eat_word("template") {
                    self.template()
                } else {
                    self.top_level()
                };
            if let Err(error) = parsed {
                // The declaration is skipped whole; what uses it fails when
                // it is lowered, and the rest of the library stands.
                self.at = start;
                let (name, entry) = self.declared_name();
                self.skip_declaration();
                self.program.failed.push(FailedItem { name, entry, error });
            }
        }
        Ok(())
    }

    /// The name the declaration at the cursor declares - the identifier
    /// before its first `(`, `=`, `[`, `;` or `{` - and whether it is an entry
    /// point.
    fn declared_name(&self) -> (Option<String>, bool) {
        let mut entry = false;
        let mut at = self.at;
        let mut last = None;
        while let Some(token) = self.tokens.get(at) {
            match &token.kind {
                Kind::Ident(word) if matches!(word.as_str(), "vertex" | "fragment" | "kernel") => {
                    entry = true;
                }
                Kind::Ident(word) if word == "__attribute__" => {
                    // `__attribute__((...))`: past both parentheses.
                    at += 3;
                    continue;
                }
                Kind::Ident(word) => last = Some(word.clone()),
                Kind::Punct("(" | "=" | "[" | ";" | "{") => return (last, entry),
                // A template's parameters name nothing it declares.
                Kind::Punct(">") => last = None,
                _ => {}
            }
            at += 1;
        }
        (None, entry)
    }

    /// Move past the declaration at the cursor: to its `;`, or past the
    /// body its first `{` opens and the `;` which may follow it.
    fn skip_declaration(&mut self) {
        let mut depth = 0usize;
        while let Some(token) = self.tokens.get(self.at) {
            self.at += 1;
            match &token.kind {
                Kind::Punct("{") => depth += 1,
                Kind::Punct("}") if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        self.eat(";");
                        return;
                    }
                }
                Kind::Punct(";") if depth == 0 => return,
                _ => {}
            }
        }
    }

    fn structure(&mut self) -> Result<()> {
        self.at += 1;
        let name = self.ident()?;
        let fields = self.struct_body()?;
        self.expect(";")?;
        self.push_struct(name, fields);
        Ok(())
    }

    fn push_struct(&mut self, name: String, fields: Vec<Field>) {
        self.program.structs.push(StructDef {
            name,
            fields,
            instance: None,
        });
    }

    /// `template <typename T, size_t N> struct Name { T member[...]; ... };`
    /// whose other members are only subscript operators returning
    /// `member[index]`: an array of `N` `T`s, at least one. Any other
    /// template is refused.
    /// `template <...>` and what it declares: a function template, an array
    /// wrapper or another class template.
    fn template(&mut self) -> Result<()> {
        self.expect("<")?;
        let mut params = Vec::new();
        self.type_params.clear();
        self.value_params.clear();
        loop {
            let kind = if self.eat_word("typename") || self.eat_word("class") {
                TemplateParamKind::Type(None)
            } else if self.eat_word("size_t") {
                TemplateParamKind::Value(SIZE)
            } else if self.eat_word("uint") {
                TemplateParamKind::Value(Scalar::UINT)
            } else if self.eat_word("int") {
                TemplateParamKind::Value(Scalar::INT)
            } else {
                return Err(self.error("unsupported template parameter"));
            };
            let name = match self.peek() {
                Some(Kind::Ident(_)) => self.ident()?,
                _ => String::new(),
            };
            let kind = match kind {
                TemplateParamKind::Type(_) => {
                    let default = match self.eat("=") {
                        true => Some(self.ty()?),
                        false => None,
                    };
                    self.type_params.push(name.clone());
                    TemplateParamKind::Type(default)
                }
                TemplateParamKind::Value(scalar) => {
                    self.value_params.push((name.clone(), scalar));
                    kind
                }
            };
            params.push(TemplateParam { name, kind });
            if !self.eat(",") {
                break;
            }
        }
        self.close_angle()?;
        let parsed = if self.eat_word("struct") {
            self.class_template(params)
        } else {
            self.function(params)
        };
        self.type_params.clear();
        self.value_params.clear();
        parsed
    }

    /// The `>` closing a template's arguments, which may be half a `>>`.
    fn close_angle(&mut self) -> Result<()> {
        if !self.is_punct(">>") {
            return self.expect(">");
        }
        if self.half_shift {
            self.at += 1;
        }
        self.half_shift = !self.half_shift;
        Ok(())
    }

    /// `<args>` after a template's name.
    fn template_args(&mut self) -> Result<Vec<TemplateArg>> {
        self.expect("<")?;
        let mut args = Vec::new();
        loop {
            self.skip_qualifiers();
            args.push(match self.dim()? {
                Some(dim) => TemplateArg::Value(dim),
                None => TemplateArg::Type(self.ty()?),
            });
            if !self.eat(",") {
                break;
            }
        }
        self.close_angle()?;
        Ok(args)
    }

    /// The number at the cursor: a literal, or a template's value parameter.
    /// `None`, having moved past nothing, for anything else.
    fn dim(&mut self) -> Result<Option<Dim>> {
        let dim = match self.peek() {
            Some(Kind::Int { value, .. }) => Dim::Fixed(
                u32::try_from(*value).map_err(|_| self.error("a dimension out of range"))?,
            ),
            Some(Kind::Ident(name)) => {
                if let Some((_, value)) = self.bound_values.iter().find(|(bound, _)| bound == name)
                {
                    Dim::Fixed(*value)
                } else if self.value_params.iter().any(|(param, _)| param == name) {
                    Dim::Param(name.clone())
                } else {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        };
        self.at += 1;
        Ok(Some(dim))
    }

    fn class_template(&mut self, params: Vec<TemplateParam>) -> Result<()> {
        let start = self.at;
        if let ([element], [_]) = (self.type_params.as_slice(), self.value_params.as_slice()) {
            let element = element.clone();
            if self.array_template(element).is_ok() {
                return Ok(());
            }
            self.at = start;
        }
        let name = self.ident()?;
        if self.is_punct("<") {
            return self.specialization(name, params);
        }
        let body = self.at;
        self.expect("{")?;
        let mut class = ClassDef {
            name: name.clone(),
            params: params.clone(),
            members: Vec::new(),
            constructor: None,
            destructor: Vec::new(),
            conversion: None,
        };
        let mut aggregate = true;
        while !self.eat("}") {
            let line = self.line();
            if self.eat("~") {
                aggregate = false;
                self.ident()?;
                self.expect("(")?;
                self.expect(")")?;
                class.destructor = self.block()?;
            } else if self.is_word(&name) && matches!(self.peek_at(1), Some(Kind::Punct("("))) {
                if class.constructor.is_some() {
                    return Err(syntax_error(line, "a class with several constructors"));
                }
                aggregate = false;
                self.at += 1;
                class.constructor = Some(self.constructor()?);
            } else if self.eat_word("operator") {
                aggregate = false;
                class.conversion = Some(self.conversion()?);
            } else {
                self.skip_qualifiers();
                let ty = self.ty()?;
                self.skip_qualifiers();
                let reference = self.eat("&");
                let pointer = self.eat("*");
                let name = self.ident()?;
                if self.is_punct("(") || (pointer && reference) {
                    return Err(syntax_error(line, "a member function of a class template"));
                }
                let ty = self.array_suffix(ty)?;
                class.members.push(ClassMember {
                    name,
                    ty,
                    reference,
                    line,
                });
                self.expect(";")?;
            }
        }
        self.expect(";")?;
        if !aggregate {
            self.program.classes.push(class);
        }
        let body = aggregate.then_some(body);
        self.class_templates
            .insert(name, ClassTemplate { params, body });
        Ok(())
    }

    /// `struct name<pattern> { static T member(...) {...} ... };`: each
    /// member is a function `name::member` that only such arguments fit.
    fn specialization(&mut self, name: String, params: Vec<TemplateParam>) -> Result<()> {
        let owner = self.template_args()?;
        self.expect("{")?;
        while !self.eat("}") {
            let line = self.line();
            if !self.eat_word("static") {
                return Err(syntax_error(
                    line,
                    "a specialization with members that are not static functions",
                ));
            }
            let before = self.program.functions.len();
            self.function(params.clone())?;
            let Some(function) = self.program.functions.get_mut(before) else {
                return Err(syntax_error(line, "a static member that is not a function"));
            };
            function.name = format!("{name}::{}", function.name);
            function.owner = owner.clone();
        }
        self.expect(";")
    }

    /// `(params) : member(value), ... { body }`.
    fn constructor(&mut self) -> Result<Constructor> {
        let params = self.parameters()?;
        let mut initializers = Vec::new();
        if self.eat(":") {
            loop {
                let line = self.line();
                let member = self.ident()?;
                let mut args = self.arguments()?;
                let (Some(value), true) = (args.pop(), args.is_empty()) else {
                    return Err(syntax_error(
                        line,
                        "a member initialized with not one value",
                    ));
                };
                initializers.push((member, value));
                if !self.eat(",") {
                    break;
                }
            }
        }
        Ok(Constructor {
            params,
            initializers,
            body: self.block()?,
        })
    }

    /// `operator SPACE T&() SPACE { return place; }`, after `operator`.
    fn conversion(&mut self) -> Result<Expr> {
        let line = self.line();
        self.skip_qualifiers();
        self.ty()?;
        self.expect("&")?;
        self.expect("(")?;
        self.expect(")")?;
        self.skip_qualifiers();
        match self.block()?.as_slice() {
            [Stmt::Return(Some(place), _)] => Ok(place.clone()),
            _ => Err(syntax_error(
                line,
                "a conversion operator that does more than name a place",
            )),
        }
    }

    /// The type `name<args>` of a class template.
    fn class_instance(&mut self, name: String, args: Vec<TemplateArg>, line: usize) -> Result<Ty> {
        if let Some(index) = self.program.instance(&name, &args) {
            return Ok(Ty::Struct(index));
        }
        let template = &self.class_templates[&name];
        let class = Ty::Class(name.clone(), args.clone());
        let Some(body) = template.body.filter(|_| !class.is_dependent()) else {
            return Ok(class);
        };
        if template.params.len() != args.len() {
            return Err(syntax_error(line, "a class template's default arguments"));
        }
        let mut types = Vec::new();
        let mut values = Vec::new();
        for (param, arg) in template.params.iter().zip(&args) {
            match arg {
                TemplateArg::Type(ty) => types.push((param.name.clone(), ty.clone())),
                TemplateArg::Value(Dim::Fixed(value)) => values.push((param.name.clone(), *value)),
                TemplateArg::Value(Dim::Param(_)) => unreachable!("no argument is dependent"),
            }
        }
        let at = std::mem::replace(&mut self.at, body);
        let half_shift = std::mem::take(&mut self.half_shift);
        let aliases = std::mem::replace(&mut self.local_aliases, types);
        let bound = std::mem::replace(&mut self.bound_values, values);
        let type_params = std::mem::take(&mut self.type_params);
        let value_params = std::mem::take(&mut self.value_params);
        let fields = self.struct_body();
        self.at = at;
        self.half_shift = half_shift;
        self.local_aliases = aliases;
        self.bound_values = bound;
        self.type_params = type_params;
        self.value_params = value_params;
        let fields = fields?;
        self.program.structs.push(StructDef {
            name: name.clone(),
            fields,
            instance: Some((name, args)),
        });
        Ok(Ty::Struct(self.program.structs.len() - 1))
    }

    fn array_template(&mut self, element: String) -> Result<()> {
        let line = self.line();
        let unsupported = || {
            syntax_error(
                line,
                "a class template other than an array wrapper is not supported",
            )
        };
        let name = self.ident()?;
        self.expect("{")?;
        if !self.eat_word(&element) {
            return Err(unsupported());
        }
        let member = self.ident()?;
        self.expect("[")?;
        self.skip_balanced("[", "]");
        self.expect(";")?;
        while !self.eat("}") {
            // A member function: qualifiers, `operator []`, its parameter
            // and qualifiers, then `{ return member[parameter]; }`.
            let mut subscript = false;
            while !self.is_punct("{") {
                if self.is_word("operator") && matches!(self.peek_at(1), Some(Kind::Punct("["))) {
                    subscript = true;
                }
                if self.peek().is_none() {
                    return Err(self.error("unterminated template"));
                }
                self.at += 1;
            }
            if !subscript {
                return Err(unsupported());
            }
            self.expect("{")?;
            if !self.eat_word("return") || !self.eat_word(&member) {
                return Err(unsupported());
            }
            self.expect("[")?;
            self.ident()?;
            self.expect("]")?;
            self.expect(";")?;
            self.expect("}")?;
        }
        self.expect(";")?;
        self.array_templates.insert(name);
        Ok(())
    }

    /// Move past the tokens up to and including the `close` which balances
    /// an `open` already consumed.
    fn skip_balanced(&mut self, open: &str, close: &str) {
        let mut depth = 1usize;
        while let Some(token) = self.tokens.get(self.at) {
            self.at += 1;
            match &token.kind {
                Kind::Punct(p) if *p == open => depth += 1,
                Kind::Punct(p) if *p == close => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
    }

    /// `typedef struct [tag] { ... } Name;`, `typedef enum [tag] [: T] { ... }
    /// Name;` or `typedef T Name;`.
    fn typedef(&mut self) -> Result<()> {
        if self.eat_word("enum") {
            if matches!(self.peek(), Some(Kind::Ident(_))) {
                self.ident()?;
            }
            let scalar = self.enumeration()?;
            let name = self.ident()?;
            self.expect(";")?;
            self.aliases.insert(name, Ty::Scalar(scalar));
            return Ok(());
        }
        if self.eat_word("struct") {
            let tag = match self.peek() {
                Some(Kind::Ident(_)) => Some(self.ident()?),
                _ => None,
            };
            let fields = self.struct_body()?;
            let name = self.ident()?;
            self.expect(";")?;
            if let Some(tag) = tag.filter(|tag| *tag != name) {
                let index = self.program.structs.len();
                self.aliases.insert(name, Ty::Struct(index));
                self.push_struct(tag, fields);
            } else {
                self.push_struct(name, fields);
            }
            return Ok(());
        }
        let ty = self.ty()?;
        let name = self.ident()?;
        self.expect(";")?;
        self.aliases.insert(name, ty);
        Ok(())
    }

    /// An enumeration's `[: T] { A = 1, B, ... }`, its enumerators recorded,
    /// answering its underlying type.
    fn enumeration(&mut self) -> Result<Scalar> {
        let line = self.line();
        // Without a fixed type, every value here fits the `int` C++ picks.
        let scalar = if self.eat(":") {
            match self.ty()? {
                Ty::Scalar(scalar @ Scalar::Int { .. }) => scalar,
                _ => {
                    return Err(syntax_error(
                        line,
                        "an enumeration's type must be an integer",
                    ));
                }
            }
        } else {
            Scalar::INT
        };
        self.expect("{")?;
        let mut next = 0u64;
        while !self.eat("}") {
            let name = self.ident()?;
            if self.eat("=") {
                let negative = self.eat("-");
                let value = match self.peek() {
                    Some(Kind::Int { value, .. }) => *value,
                    _ => return Err(self.error("an enumerator's value must be an integer literal")),
                };
                self.at += 1;
                next = if negative {
                    value.wrapping_neg()
                } else {
                    value
                };
            }
            self.program.enumerators.insert(name, (next, scalar));
            next = next.wrapping_add(1);
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        Ok(scalar)
    }

    /// A structure's `{ fields }`.
    fn struct_body(&mut self) -> Result<Vec<Field>> {
        self.expect("{")?;
        let mut fields = Vec::new();
        while !self.eat("}") {
            let line = self.line();
            let leading = self.skip_qualifiers();
            let base = self.ty()?;
            // `float device* p` spells the address space after the type.
            let space = self.skip_qualifiers().or(leading);
            loop {
                let pointer = self.eat("*");
                self.skip_qualifiers();
                let name = self.ident()?;
                let ty = base.in_memory();
                let ty = match (pointer, space) {
                    (false, _) => ty,
                    (true, Some(space)) => Ty::Pointer(space, Box::new(ty)),
                    (true, None) => {
                        return Err(syntax_error(line, "a pointer member with no address space"));
                    }
                };
                let ty = self.array_suffix(ty)?;
                let attributes = self.attributes()?;
                fields.push(Field {
                    name,
                    ty,
                    attributes,
                    line,
                });
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(";")?;
        }
        Ok(fields)
    }

    /// A global variable or a function definition.
    fn top_level(&mut self) -> Result<()> {
        self.function(Vec::new())
    }

    fn function(&mut self, template: Vec<TemplateParam>) -> Result<()> {
        let line = self.line();
        let leading = self.attributes()?;
        let mut early_fragment_tests = false;
        let mut max_total_threads = None;
        for attribute in &leading {
            match (attribute.name.as_str(), attribute.args.as_slice()) {
                ("early_fragment_tests", []) => early_fragment_tests = true,
                ("max_total_threads_per_threadgroup", [limit]) if max_total_threads.is_none() => {
                    max_total_threads = Some(limit.clone());
                }
                (name, _) => {
                    return Err(syntax_error(
                        attribute.line,
                        format!("unsupported function attribute [[{name}]]"),
                    ));
                }
            }
        }
        let stage = if self.eat_word("vertex") {
            Some(Stage::Vertex)
        } else if self.eat_word("fragment") {
            Some(Stage::Fragment)
        } else if self.eat_word("kernel") {
            Some(Stage::Kernel)
        } else {
            None
        };
        if early_fragment_tests && stage != Some(Stage::Fragment) {
            return Err(syntax_error(
                line,
                "early_fragment_tests requires a fragment function",
            ));
        }
        if max_total_threads.is_some() && stage != Some(Stage::Kernel) {
            return Err(syntax_error(
                line,
                "max_total_threads_per_threadgroup requires a kernel function",
            ));
        }
        let space = self.skip_qualifiers();
        self.inlining_attributes()?;
        let space = self.skip_qualifiers().or(space);
        let ty = match self.eat_word("auto") {
            true => Ty::Auto,
            false => self.ty()?,
        };
        let qualified = self.skip_qualifiers().or(space);
        let indirect = self.is_punct("*") || self.is_punct("&");
        let mut ty = if self.eat("*") {
            let space = qualified
                .ok_or_else(|| syntax_error(line, "a pointer result with no address space"))?;
            Ty::Pointer(space, Box::new(ty))
        } else {
            // An operator returns the reference it was given, which nothing
            // here uses as more than the value it names.
            self.eat("&");
            ty
        };
        let mut name = self.ident()?;
        if name == "operator"
            && let Some(Kind::Punct(op)) = self.peek()
        {
            name.push_str(op);
            self.at += 1;
        } else if self.is_punct("(") && indirect && !matches!(ty, Ty::Pointer(..)) {
            return Err(syntax_error(line, "a function returning a reference"));
        }
        if ty == Ty::Sampler && self.is_punct("(") {
            if stage.is_some() {
                return Err(syntax_error(line, "a stage function returning a sampler"));
            }
            let sampler = self.inline_sampler()?;
            self.expect(";")?;
            self.file_samplers.push((name, sampler));
            return Ok(());
        }
        if self.is_punct("(") {
            let mut params = self.parameters()?;
            if ty == Ty::Auto && self.eat("->") {
                ty = self.ty()?;
            }
            if self.eat(";") {
                // A prototype; the definition follows.
                return Ok(());
            }
            self.local_samplers.clear();
            let body = self.block()?;
            let locals = std::mem::take(&mut self.local_samplers);
            match stage {
                // The stage takes each sampler it can see as a resource the
                // runtime binds, named as the source names the sampler.
                Some(_) => {
                    let visible = self.file_samplers.iter().map(|(n, i)| (n, *i, line));
                    let locals = locals.iter().map(|(n, i, line)| (n, *i, *line));
                    for (name, index, line) in visible.chain(locals) {
                        params.push(Param {
                            ty: Ty::Sampler,
                            name: name.clone(),
                            default: None,
                            space: None,
                            indirection: Indirection::Value,
                            constant: true,
                            attributes: vec![Attribute {
                                name: INLINE_SAMPLER.to_string(),
                                args: vec![Expr {
                                    kind: ExprKind::Int {
                                        value: index as u64,
                                        unsigned: true,
                                    },
                                    line,
                                }],
                                line,
                            }],
                            line,
                        });
                    }
                }
                // A helper would need the sampler passed in, which nothing
                // here does yet.
                None => {
                    if let Some((_, _, line)) = locals.first() {
                        return Err(syntax_error(
                            *line,
                            "a constexpr sampler outside a stage function",
                        ));
                    }
                }
            }
            self.program.functions.push(FunctionDef {
                stage,
                early_fragment_tests,
                max_total_threads,
                template,
                owner: Vec::new(),
                ret: ty,
                name,
                params,
                body,
                line,
            });
            return Ok(());
        }
        if stage.is_some() || indirect || !template.is_empty() || ty == Ty::Auto {
            return Err(syntax_error(line, "an unsupported file-scope variable"));
        }
        if space != Some(Space::Constant) {
            return Err(syntax_error(
                line,
                "a file-scope variable outside the constant address space",
            ));
        }
        let ty = self.array_suffix(ty)?;
        let mut function_constant = None;
        for attribute in self.attributes()? {
            match (attribute.name.as_str(), attribute.args.as_slice()) {
                ("function_constant", [index]) if function_constant.is_none() => {
                    function_constant = Some(index.clone());
                }
                ("maybe_unused", []) => {}
                _ => {
                    return Err(syntax_error(
                        attribute.line,
                        format!("unsupported global attribute [[{}]]", attribute.name),
                    ));
                }
            }
        }
        let init = if function_constant.is_some() && !self.is_punct("=") {
            None
        } else {
            self.expect("=")?;
            Some(self.initializer()?)
        };
        self.expect(";")?;
        // `T name[] = {...}` takes its length from the initializer.
        let ty = match (ty, &init) {
            (
                Ty::Array(element, 0),
                Some(Expr {
                    kind: ExprKind::InitList(items),
                    ..
                }),
            ) => Ty::Array(element, items.len() as u32),
            (ty, _) => ty,
        };
        self.program.globals.push(Global {
            name,
            ty,
            init,
            function_constant,
            line,
        });
        Ok(())
    }

    fn initializer(&mut self) -> Result<Expr> {
        if self.is_punct("{") {
            let line = self.line();
            self.at += 1;
            let mut items = Vec::new();
            while !self.eat("}") {
                items.push(self.initializer()?);
                if !self.eat(",") {
                    self.expect("}")?;
                    break;
                }
            }
            return Ok(Expr {
                kind: ExprKind::InitList(items),
                line,
            });
        }
        self.assignment()
    }

    /// `__attribute__((always_inline))`, an inlining hint, which changes
    /// nothing the function computes; any other GNU attribute is refused.
    fn inlining_attributes(&mut self) -> Result<()> {
        while self.eat_word("__attribute__") {
            self.expect("(")?;
            self.expect("(")?;
            loop {
                let line = self.line();
                let name = self.ident()?;
                if name != "always_inline" {
                    return Err(syntax_error(
                        line,
                        format!("unsupported __attribute__(({name}))"),
                    ));
                }
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
            self.expect(")")?;
        }
        Ok(())
    }

    /// Skip declaration qualifiers, answering the address space among them.
    fn skip_qualifiers(&mut self) -> Option<Space> {
        let mut space = None;
        loop {
            match self.peek() {
                Some(Kind::Ident(word)) => match word.as_str() {
                    "const" | "constexpr" | "static" | "inline" | "volatile" | "metal" => {}
                    "constant" => space = Some(Space::Constant),
                    "device" => space = Some(Space::Device),
                    "thread" => space = Some(Space::Thread),
                    "threadgroup" => space = Some(Space::Threadgroup),
                    _ => return space,
                },
                Some(Kind::Punct("::")) => {}
                _ => return space,
            }
            self.at += 1;
        }
    }

    fn array_suffix(&mut self, ty: Ty) -> Result<Ty> {
        let mut dimensions = Vec::new();
        while self.is_punct("[") && !matches!(self.peek_at(1), Some(Kind::Punct("["))) {
            self.at += 1;
            if self.eat("]") {
                dimensions.push(Dim::Fixed(0));
                continue;
            }
            let count = self
                .dim()?
                .ok_or_else(|| self.error("an array length must be an integer literal"))?;
            self.expect("]")?;
            dimensions.push(count);
        }
        Ok(dimensions
            .into_iter()
            .rev()
            .fold(ty, |ty, count| match count {
                Dim::Fixed(count) => Ty::Array(Box::new(ty), count),
                Dim::Param(name) => Ty::ArrayParam(Box::new(ty), name),
            }))
    }

    /// Zero or more `[[ ... ]]` groups.
    fn attributes(&mut self) -> Result<Vec<Attribute>> {
        let mut attributes = Vec::new();
        while self.is_punct("[") && matches!(self.peek_at(1), Some(Kind::Punct("["))) {
            self.at += 2;
            loop {
                let line = self.line();
                let name = self.ident()?;
                let mut args = Vec::new();
                if self.eat("(") {
                    while !self.eat(")") {
                        args.push(self.assignment()?);
                        if !self.eat(",") {
                            self.expect(")")?;
                            break;
                        }
                    }
                }
                attributes.push(Attribute { name, args, line });
                if !self.eat(",") {
                    break;
                }
            }
            self.expect("]")?;
            self.expect("]")?;
        }
        Ok(attributes)
    }

    fn parameters(&mut self) -> Result<Vec<Param>> {
        self.expect("(")?;
        let mut params = Vec::new();
        if self.eat(")") {
            return Ok(params);
        }
        loop {
            let line = self.line();
            let start = self.at;
            let space = self.skip_qualifiers();
            let ty = self.ty()?;
            // `const` may follow the type, before the indirection.
            self.skip_qualifiers();
            let grouped = self.eat("(");
            let indirection = if self.eat("&") {
                Indirection::Reference
            } else if self.eat("*") {
                Indirection::Pointer
            } else {
                if grouped {
                    return Err(self.error("a grouped parameter needs a pointer or reference"));
                }
                Indirection::Value
            };
            let constant = self.tokens[start..self.at]
                .iter()
                .any(|token| matches!(&token.kind, Kind::Ident(word) if word == "const"));
            self.skip_qualifiers();
            let name = match self.peek() {
                Some(Kind::Punct("," | ")")) => String::new(),
                _ => self.ident()?,
            };
            if grouped {
                self.expect(")")?;
            }
            let ty = self.array_suffix(ty)?;
            let attributes = self.attributes()?;
            let default = match self.eat("=") {
                true => Some(self.assignment()?),
                false => None,
            };
            params.push(Param {
                ty,
                name,
                default,
                space,
                indirection,
                constant,
                attributes,
                line,
            });
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        Ok(params)
    }

    /// Whether the tokens at the cursor begin a type.
    fn at_type(&self) -> bool {
        match self.peek() {
            Some(Kind::Ident(word)) => {
                scalar_named(word).is_some()
                    || vector_named(word).is_some()
                    || word
                        .strip_prefix("packed_")
                        .and_then(vector_named)
                        .is_some()
                    || matrix_named(word).is_some()
                    || texture_dimension(word).is_some()
                    || matches!(
                        word.as_str(),
                        "sampler" | "void" | "unsigned" | "vec" | "matrix"
                    )
                    || self.local_aliases.iter().any(|(name, _)| name == word)
                    || self.struct_named(word).is_some()
                    || self.aliases.contains_key(word)
                    || self.class_templates.contains_key(word)
                    || matches!(word.as_str(), "make_unsigned_t" | "conditional_t")
                    || self.array_templates.contains(word)
                    || (word == "array" && matches!(self.peek_at(1), Some(Kind::Punct("<"))))
                    || self.type_params.contains(word)
                    || standard_struct_fields(word, 0).is_some()
            }
            _ => false,
        }
    }

    fn struct_named(&self, name: &str) -> Option<usize> {
        self.program
            .structs
            .iter()
            .position(|structure| structure.name == name && structure.instance.is_none())
    }

    fn ty(&mut self) -> Result<Ty> {
        let line = self.line();
        let mut word = self.ident()?;
        if word == "metal" && self.eat("::") {
            word = self.ident()?;
        }
        if word == "void" {
            return Ok(Ty::Void);
        }
        if let Some((_, ty)) = self
            .local_aliases
            .iter()
            .rev()
            .find(|(name, _)| *name == word)
        {
            return Ok(ty.clone());
        }
        if self.class_templates.contains_key(&word) {
            let args = self.template_args()?;
            return self.class_instance(word, args, line);
        }
        if word == "make_unsigned_t" {
            self.expect("<")?;
            let inner = self.ty()?;
            self.close_angle()?;
            return Ok(Ty::MakeUnsigned(Box::new(inner)));
        }
        if word == "conditional_t" {
            self.expect("<")?;
            let condition = self.unary()?;
            self.expect(",")?;
            let yes = self.ty()?;
            self.expect(",")?;
            let no = self.ty()?;
            self.close_angle()?;
            return Ok(Ty::Conditional(
                Box::new(condition),
                Box::new(yes),
                Box::new(no),
            ));
        }
        if word == "unsigned" {
            // `unsigned int`, `unsigned short`, `unsigned char`, or `unsigned`.
            let bits = if self.eat_word("int") {
                32
            } else if self.eat_word("short") {
                16
            } else if self.eat_word("char") {
                8
            } else {
                32
            };
            return Ok(Ty::Scalar(Scalar::Int {
                signed: false,
                bits,
            }));
        }
        if let Some(scalar) = scalar_named(&word) {
            return Ok(Ty::Scalar(scalar));
        }
        if let Some((scalar, lanes)) = vector_named(&word) {
            return Ok(Ty::Vector(scalar, lanes));
        }
        if let Some(matrix) = matrix_named(&word) {
            return Ok(matrix);
        }
        if word == "matrix" {
            // `matrix<T, C, R>`.
            self.expect("<")?;
            let element = self.ty()?;
            self.expect(",")?;
            let columns = self.shape("a matrix<T, C, R> dimension must be 2, 3 or 4")?;
            self.expect(",")?;
            let rows = self.shape("a matrix<T, C, R> dimension must be 2, 3 or 4")?;
            self.close_angle()?;
            let (Dim::Fixed(c), Dim::Fixed(r), false) = (&columns, &rows, element.is_dependent())
            else {
                return Ok(Ty::MatrixOf(Box::new(element), columns, rows));
            };
            let (columns, rows) = (*c as u8, *r as u8);
            let Ty::Scalar(scalar @ Scalar::Float { .. }) = element else {
                return Err(syntax_error(
                    line,
                    "a matrix<T, C, R> element must be float or half",
                ));
            };
            return Ok(Ty::Matrix {
                scalar,
                columns,
                rows,
            });
        }
        if word == "sampler" {
            return Ok(Ty::Sampler);
        }
        if word == "vec" {
            self.expect("<")?;
            let element = self.ty()?;
            self.expect(",")?;
            let lanes = self.shape("a vec<T, N> lane count must be 2, 3 or 4")?;
            self.close_angle()?;
            let lanes = match lanes {
                Dim::Fixed(lanes) if !element.is_dependent() => lanes as u8,
                lanes => return Ok(Ty::VectorOf(Box::new(element), lanes)),
            };
            let Ty::Scalar(scalar) = element else {
                return Err(syntax_error(line, "a vec<T, N> element must be a scalar"));
            };
            return Ok(Ty::Vector(scalar, lanes));
        }
        if let Some((dimension, array, multisampled, depth)) = texture_dimension(&word) {
            return self.texture(line, dimension, array, multisampled, depth);
        }
        if let Some(index) = self.struct_named(&word) {
            return Ok(Ty::Struct(index));
        }
        if let Some(ty) = self.aliases.get(&word) {
            return Ok(ty.clone());
        }
        if self.type_params.contains(&word) {
            return Ok(Ty::Param(word));
        }
        // `metal::array<T, N>` is laid out and indexed as `T[N]`, as an
        // array wrapper template is.
        if self.array_templates.contains(&word) || (word == "array" && self.is_punct("<")) {
            self.expect("<")?;
            let space = self.skip_qualifiers();
            let mut element = self.ty()?;
            let space = self.skip_qualifiers().or(space);
            if self.eat("*") {
                let space = space
                    .ok_or_else(|| syntax_error(line, "a pointer element with no address space"))?;
                element = Ty::Pointer(space, Box::new(element.in_memory()));
                self.skip_qualifiers();
            }
            self.expect(",")?;
            let count = self
                .dim()?
                .ok_or_else(|| self.error("an array template's length must be a literal"))?;
            self.close_angle()?;
            return Ok(match count {
                Dim::Fixed(count) => Ty::Array(Box::new(element), count.max(1)),
                Dim::Param(name) => Ty::ArrayParam(Box::new(element), name),
            });
        }
        if let Some((scalar, lanes)) = word.strip_prefix("packed_").and_then(vector_named) {
            return Ok(Ty::Packed(scalar, lanes));
        }
        if let Some(fields) = standard_struct_fields(&word, line) {
            let index = self.program.structs.len();
            self.push_struct(word, fields);
            return Ok(Ty::Struct(index));
        }
        Err(syntax_error(line, format!("unknown type {word}")))
    }

    /// A vector's or matrix's dimension.
    fn shape(&mut self, message: &str) -> Result<Dim> {
        let error = self.error(message);
        match self.dim()? {
            Some(Dim::Fixed(value)) if !(2..=4).contains(&value) => Err(error),
            Some(dim) => Ok(dim),
            None => Err(error),
        }
    }

    fn texture(
        &mut self,
        line: usize,
        dimension: TextureDimension,
        array: bool,
        multisampled: bool,
        depth: bool,
    ) -> Result<Ty> {
        self.expect("<")?;
        let element = self.ty()?;
        // A texture buffer is only ever read or written, and reads by default.
        let mut access = match dimension {
            TextureDimension::Buffer => Access::Read,
            _ => Access::Sample,
        };
        if self.eat(",") {
            self.eat_word("access");
            self.expect("::")?;
            access = match self.ident()?.as_str() {
                "sample" => Access::Sample,
                "read" => Access::Read,
                "write" => Access::Write,
                "read_write" => Access::ReadWrite,
                other => {
                    return Err(syntax_error(
                        line,
                        format!("unknown texture access {other}"),
                    ));
                }
            };
        }
        self.close_angle()?;
        if element.is_dependent() {
            let shape = TextureType {
                dimension,
                array,
                multisampled,
                depth,
                texel: Box::new(Type::Void),
                signed: false,
                access,
            };
            return Ok(Ty::TextureOf(Box::new(shape), Box::new(element)));
        }
        let unsupported = || syntax_error(line, "unsupported texture element type");
        let Ty::Scalar(scalar) = element else {
            return Err(unsupported());
        };
        let (texel, signed) = texture_element(scalar).ok_or_else(unsupported)?;
        if depth && element != Ty::Scalar(Scalar::FLOAT) {
            return Err(syntax_error(
                line,
                "a depth texture's element must be float",
            ));
        }
        Ok(Ty::Texture(TextureType {
            dimension,
            array,
            multisampled,
            depth,
            texel: Box::new(texel),
            signed,
            access,
        }))
    }

    fn block(&mut self) -> Result<Vec<Stmt>> {
        self.expect("{")?;
        let aliases = self.local_aliases.len();
        let mut statements = Vec::new();
        while !self.eat("}") {
            if self.peek().is_none() {
                return Err(self.error("unterminated block"));
            }
            self.statement(&mut statements)?;
        }
        self.local_aliases.truncate(aliases);
        Ok(statements)
    }

    /// One statement, or a body: a block or a single statement.
    fn body(&mut self) -> Result<Vec<Stmt>> {
        if self.is_punct("{") {
            return self.block();
        }
        let mut statements = Vec::new();
        self.statement(&mut statements)?;
        Ok(statements)
    }

    fn statement(&mut self, out: &mut Vec<Stmt>) -> Result<()> {
        let line = self.line();
        if self.eat(";") {
            return Ok(());
        }
        if self.is_punct("{") {
            out.push(Stmt::Block(self.block()?));
            return Ok(());
        }
        // An empty instruction, which ANGLE puts in a loop so that the compiler
        // may not assume the loop ends. Nothing here assumes so.
        if self.eat_word("__asm__") {
            self.expect("(")?;
            self.expect(EMPTY_STRING)?;
            self.expect(")")?;
            return self.expect(";");
        }
        if self.eat_word("using") {
            let name = self.ident()?;
            self.expect("=")?;
            self.skip_qualifiers();
            let ty = self.ty()?;
            self.expect(";")?;
            self.local_aliases.push((name, ty));
            return Ok(());
        }
        if self.eat_word("if") {
            self.expect("(")?;
            let condition = self.expression()?;
            self.expect(")")?;
            let then = self.body()?;
            let otherwise = if self.eat_word("else") {
                Some(self.body()?)
            } else {
                None
            };
            out.push(Stmt::If {
                condition,
                then,
                otherwise,
            });
            return Ok(());
        }
        if self.eat_word("while") {
            self.expect("(")?;
            let condition = self.expression()?;
            self.expect(")")?;
            let body = self.body()?;
            out.push(Stmt::While { condition, body });
            return Ok(());
        }
        if self.eat_word("do") {
            let body = self.body()?;
            if !self.eat_word("while") {
                return Err(self.error("expected `while`"));
            }
            self.expect("(")?;
            let condition = self.expression()?;
            self.expect(")")?;
            self.expect(";")?;
            out.push(Stmt::DoWhile { body, condition });
            return Ok(());
        }
        if self.eat_word("for") {
            self.expect("(")?;
            let mut init = Vec::new();
            if !self.eat(";") {
                self.simple_statement(&mut init)?;
                self.expect(";")?;
            }
            let condition = if self.is_punct(";") {
                None
            } else {
                Some(self.expression()?)
            };
            self.expect(";")?;
            let step = if self.is_punct(")") {
                None
            } else {
                Some(self.expression()?)
            };
            self.expect(")")?;
            let body = self.body()?;
            out.push(Stmt::For {
                init,
                condition,
                step,
                body,
            });
            return Ok(());
        }
        if self.eat_word("break") {
            self.expect(";")?;
            out.push(Stmt::Break(line));
            return Ok(());
        }
        if self.eat_word("continue") {
            self.expect(";")?;
            out.push(Stmt::Continue(line));
            return Ok(());
        }
        if self.eat_word("return") {
            let value = if self.is_punct(";") {
                None
            } else {
                Some(self.expression()?)
            };
            self.expect(";")?;
            out.push(Stmt::Return(value, line));
            return Ok(());
        }
        if self.eat_word("switch") {
            self.expect("(")?;
            let selector = self.expression()?;
            self.expect(")")?;
            let cases = self.cases()?;
            out.push(Stmt::Switch {
                selector,
                cases,
                line,
            });
            return Ok(());
        }
        if self.is_word("goto") {
            return Err(self.error("unsupported statement"));
        }
        self.simple_statement(out)?;
        self.expect(";")
    }

    /// A `switch` body: `{`, then statements, each case begun by its label.
    fn cases(&mut self) -> Result<Vec<Case>> {
        self.expect("{")?;
        let mut cases: Vec<Case> = Vec::new();
        while !self.eat("}") {
            if self.eat_word("case") {
                let label = self.ternary()?;
                self.expect(":")?;
                cases.push(Case {
                    label: Some(label),
                    body: Vec::new(),
                });
            } else if self.eat_word("default") {
                self.expect(":")?;
                cases.push(Case {
                    label: None,
                    body: Vec::new(),
                });
            } else {
                if self.peek().is_none() {
                    return Err(self.error("unterminated switch"));
                }
                let Some(case) = cases.last_mut() else {
                    return Err(self.error("a statement before a switch's first label"));
                };
                self.statement(&mut case.body)?;
            }
        }
        Ok(cases)
    }

    /// A declaration or an expression, without its `;`.
    fn simple_statement(&mut self, out: &mut Vec<Stmt>) -> Result<()> {
        let line = self.line();
        let start = self.at;
        let space = self.skip_qualifiers();
        if self.is_word("auto") && matches!(self.peek_at(1), Some(Kind::Punct("&"))) {
            self.at += 2;
            return self.reference(space, None, out);
        }
        // `auto x = e`: a local of the initializer's type.
        if self.is_word("auto") && matches!(self.peek_at(1), Some(Kind::Ident(_))) {
            self.at += 1;
            if space.is_some_and(|space| space != Space::Thread) {
                return Err(syntax_error(line, "a local in a non-thread address space"));
            }
            let name = self.ident()?;
            self.expect("=")?;
            let init = self.assignment()?;
            out.push(Stmt::Auto { name, init, line });
            return Ok(());
        }
        if self.at_type() {
            let mark = self.at;
            let ty = self.ty()?;
            if ty == Ty::Sampler
                && matches!(self.peek(), Some(Kind::Ident(_)))
                && matches!(self.peek_at(1), Some(Kind::Punct("(")))
            {
                let name = self.ident()?;
                let sampler = self.inline_sampler()?;
                self.local_samplers.push((name, sampler, line));
                return Ok(());
            }
            self.skip_qualifiers();
            if self.eat("&") {
                return self.reference(space, Some(ty), out);
            }
            if self.is_punct("*")
                && matches!(self.peek_at(1), Some(Kind::Ident(word)) if word == "const")
            {
                self.at += 2;
                let name = self.ident()?;
                self.expect("=")?;
                let space = space
                    .ok_or_else(|| syntax_error(line, "a pointer local with no address space"))?;
                out.push(Stmt::Pointer {
                    ty: Ty::Pointer(space, Box::new(ty)),
                    name,
                    init: self.assignment()?,
                });
                return Ok(());
            }
            if matches!(self.peek(), Some(Kind::Ident(_))) {
                if space == Some(Space::Threadgroup) {
                    loop {
                        let line = self.line();
                        let name = self.ident()?;
                        let ty = self.array_suffix(ty.clone())?;
                        if self.is_punct("=") || self.is_punct("(") {
                            return Err(syntax_error(line, "an initialized threadgroup variable"));
                        }
                        out.push(Stmt::Threadgroup { ty, name, line });
                        if !self.eat(",") {
                            return Ok(());
                        }
                    }
                }
                if space == Some(Space::Device) {
                    return Err(syntax_error(line, "a local in a non-thread address space"));
                }
                loop {
                    let line = self.line();
                    let name = self.ident()?;
                    let ty = self.array_suffix(ty.clone())?;
                    let init = if self.eat("=") {
                        Some(self.initializer()?)
                    } else if self.is_punct("(") {
                        // `float4 x(a, b)`: direct initialization.
                        let args = self.arguments()?;
                        Some(Expr {
                            kind: ExprKind::Construct(ty.clone(), args),
                            line,
                        })
                    } else if self.is_punct("{") {
                        // `T x{a, b}`: list initialization, which for an
                        // aggregate is `T x = {a, b}` and for a vector or
                        // scalar is construction.
                        let init = self.initializer()?;
                        match (&ty, init.kind) {
                            (Ty::Struct(_) | Ty::Array(..), kind) => Some(Expr { kind, line }),
                            (_, ExprKind::InitList(items)) => Some(Expr {
                                kind: ExprKind::Construct(ty.clone(), items),
                                line,
                            }),
                            (_, kind) => Some(Expr { kind, line }),
                        }
                    } else {
                        None
                    };
                    // `T name[] = {...}` takes its length from the initializer.
                    let ty = match (ty, &init) {
                        (
                            Ty::Array(element, 0),
                            Some(Expr {
                                kind: ExprKind::InitList(items),
                                ..
                            }),
                        ) => Ty::Array(element, items.len() as u32),
                        (ty, _) => ty,
                    };
                    out.push(Stmt::Decl {
                        ty,
                        name,
                        init,
                        line,
                    });
                    if !self.eat(",") {
                        return Ok(());
                    }
                }
            }
            self.at = mark;
        }
        self.at = start;
        out.push(Stmt::Expr(self.expression()?));
        Ok(())
    }

    /// The rest of `SPACE T& name = init`, after the `&`.
    fn reference(
        &mut self,
        space: Option<Space>,
        ty: Option<Ty>,
        out: &mut Vec<Stmt>,
    ) -> Result<()> {
        let line = self.line();
        let name = self.ident()?;
        self.expect("=")?;
        let init = self.assignment()?;
        out.push(Stmt::Reference {
            space,
            ty,
            name,
            init,
            line,
        });
        Ok(())
    }

    /// The `(...)` of a `constexpr sampler`, recorded in the program; answers
    /// its index there.
    fn inline_sampler(&mut self) -> Result<usize> {
        let mut sampler = crate::ir::InlineSampler::default();
        self.expect("(")?;
        while !self.eat(")") {
            let line = self.line();
            let key = self.ident()?;
            if self.eat("::") {
                let value = self.ident()?;
                inline_sampler_value(&mut sampler, &key, &value).ok_or_else(|| {
                    syntax_error(
                        line,
                        format!("unsupported constexpr sampler argument {key}::{value}"),
                    )
                })?;
            } else {
                let mut numbers = Vec::new();
                self.expect("(")?;
                while !self.eat(")") {
                    numbers.push(match self.peek() {
                        Some(Kind::Int { value, .. }) => *value as f64,
                        Some(Kind::Float { value, .. }) => *value,
                        _ => return Err(self.error("a constexpr sampler argument must be a literal")),
                    });
                    self.at += 1;
                    if !self.eat(",") {
                        self.expect(")")?;
                        break;
                    }
                }
                match (key.as_str(), numbers.as_slice()) {
                    ("max_anisotropy", [n]) if (1.0..=16.0).contains(n) => {
                        sampler.max_anisotropy = *n as u8;
                    }
                    ("lod_clamp", [min, max]) => {
                        sampler.lod_min_clamp = (*min as f32).to_bits();
                        sampler.lod_max_clamp = (*max as f32).to_bits();
                    }
                    _ => {
                        return Err(syntax_error(
                            line,
                            format!("unsupported constexpr sampler argument {key}(...)"),
                        ));
                    }
                }
            }
            if !self.eat(",") {
                self.expect(")")?;
                break;
            }
        }
        let line = self.line();
        if !sampler.normalized_coordinates {
            // What Vulkan allows unnormalized coordinates with, which is also
            // what Metal documents for `coord::pixel`.
            let clamped = sampler.address.iter().all(|&a| a == 0 || a == 5);
            if !clamped
                || sampler.mip_filter != 0
                || sampler.min_filter != sampler.mag_filter
                || sampler.max_anisotropy != 1
                || sampler.compare_function != 0
            {
                return Err(syntax_error(
                    line,
                    "a coord::pixel sampler with a mode Vulkan's unnormalized coordinates lack",
                ));
            }
        }
        self.program.inline_samplers.push(sampler);
        Ok(self.program.inline_samplers.len() - 1)
    }

    fn arguments(&mut self) -> Result<Vec<Expr>> {
        self.expect("(")?;
        let mut args = Vec::new();
        if self.eat(")") {
            return Ok(args);
        }
        loop {
            args.push(self.assignment()?);
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        Ok(args)
    }

    fn expression(&mut self) -> Result<Expr> {
        let mut expression = self.assignment()?;
        while self.eat(",") {
            let line = expression.line;
            expression = Expr {
                kind: ExprKind::Binary(",", Box::new(expression), Box::new(self.assignment()?)),
                line,
            };
        }
        Ok(expression)
    }

    fn assignment(&mut self) -> Result<Expr> {
        let line = self.line();
        let lhs = self.ternary()?;
        let op = match self.peek() {
            Some(Kind::Punct("=")) => None,
            Some(Kind::Punct(op))
                if op.len() >= 2
                    && op.ends_with('=')
                    && !matches!(*op, "==" | "!=" | "<=" | ">=") =>
            {
                Some(&op[..op.len() - 1])
            }
            _ => return Ok(lhs),
        };
        self.at += 1;
        let op = op.map(static_op);
        let rhs = self.assignment()?;
        Ok(Expr {
            kind: ExprKind::Assign(op, Box::new(lhs), Box::new(rhs)),
            line,
        })
    }

    fn ternary(&mut self) -> Result<Expr> {
        let line = self.line();
        let condition = self.binary(0)?;
        if !self.eat("?") {
            return Ok(condition);
        }
        let yes = self.assignment()?;
        self.expect(":")?;
        let no = self.assignment()?;
        Ok(Expr {
            kind: ExprKind::Ternary(Box::new(condition), Box::new(yes), Box::new(no)),
            line,
        })
    }

    fn binary(&mut self, minimum: u8) -> Result<Expr> {
        let mut lhs = self.unary()?;
        loop {
            let Some(Kind::Punct(op)) = self.peek() else {
                return Ok(lhs);
            };
            let op = *op;
            let precedence = match op {
                "||" => 1,
                "&&" => 2,
                "|" => 3,
                "^" => 4,
                "&" => 5,
                "==" | "!=" => 6,
                "<" | ">" | "<=" | ">=" => 7,
                "<<" | ">>" => 8,
                "+" | "-" => 9,
                "*" | "/" | "%" => 10,
                _ => return Ok(lhs),
            };
            if precedence < minimum {
                return Ok(lhs);
            }
            let line = self.line();
            self.at += 1;
            let rhs = self.binary(precedence + 1)?;
            lhs = Expr {
                kind: ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)),
                line,
            };
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        let line = self.line();
        for op in ["-", "+", "!", "~", "++", "--", "&", "*"] {
            if self.eat(op) {
                let operand = self.unary()?;
                return Ok(Expr {
                    kind: ExprKind::Unary(static_op(op), Box::new(operand)),
                    line,
                });
            }
        }
        if self.is_punct("(") {
            // A cast or a compound literal: `(` type `)`.
            let start = self.at;
            self.at += 1;
            let space = self.skip_qualifiers();
            if self.at_type() {
                let ty = self.ty()?;
                self.skip_qualifiers();
                if self.eat("*") {
                    self.expect(")")?;
                    let operand = self.unary()?;
                    return Ok(Expr {
                        kind: ExprKind::PointerCast(space, ty, Box::new(operand)),
                        line,
                    });
                }
                if self.eat(")") {
                    if self.is_punct("{") {
                        return self.compound_literal(ty, line);
                    }
                    let operand = self.unary()?;
                    return Ok(Expr {
                        kind: ExprKind::Cast(ty, Box::new(operand)),
                        line,
                    });
                }
            }
            self.at = start;
        }
        self.postfix()
    }

    fn compound_literal(&mut self, ty: Ty, line: usize) -> Result<Expr> {
        self.expect("{")?;
        let mut items = Vec::new();
        while !self.eat("}") {
            let name = if self.eat(".") {
                let name = self.ident()?;
                self.expect("=")?;
                Some(name)
            } else {
                None
            };
            items.push((name, self.initializer()?));
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        Ok(Expr {
            kind: ExprKind::CompoundLiteral(ty, items),
            line,
        })
    }

    fn postfix(&mut self) -> Result<Expr> {
        let mut expr = self.primary()?;
        loop {
            let line = self.line();
            if self.eat(".") {
                let name = self.ident()?;
                if self.is_punct("(") {
                    let args = self.arguments()?;
                    expr = Expr {
                        kind: ExprKind::Method {
                            object: Box::new(expr),
                            name,
                            args,
                        },
                        line,
                    };
                } else {
                    expr = Expr {
                        kind: ExprKind::Member(Box::new(expr), name),
                        line,
                    };
                }
            } else if self.eat("->") {
                // `p->m` is `(*p).m`.
                let name = self.ident()?;
                let object = Box::new(Expr {
                    kind: ExprKind::Unary("*", Box::new(expr)),
                    line,
                });
                let kind = match self.is_punct("(") {
                    true => ExprKind::Method {
                        object,
                        name,
                        args: self.arguments()?,
                    },
                    false => ExprKind::Member(object, name),
                };
                expr = Expr { kind, line };
            } else if self.is_punct("[") && !matches!(self.peek_at(1), Some(Kind::Punct("["))) {
                self.at += 1;
                let index = self.expression()?;
                self.expect("]")?;
                expr = Expr {
                    kind: ExprKind::Index(Box::new(expr), Box::new(index)),
                    line,
                };
            } else if self.is_punct("++") || self.is_punct("--") {
                let op = if self.eat("++") {
                    "++"
                } else {
                    self.at += 1;
                    "--"
                };
                expr = Expr {
                    kind: ExprKind::Postfix(op, Box::new(expr)),
                    line,
                };
            } else {
                return Ok(expr);
            }
        }
    }

    /// `Class<args>::member(values)`.
    fn static_call(&mut self, line: usize) -> Result<Expr> {
        let class = self.ident()?;
        let template = self.template_args()?;
        self.expect("::")?;
        Ok(Expr {
            kind: ExprKind::Call {
                name: format!("{class}::{}", self.ident()?),
                template,
                args: self.arguments()?,
            },
            line,
        })
    }

    fn is_function_template(&self, name: &str) -> bool {
        self.program
            .functions
            .iter()
            .any(|function| function.name == name && !function.template.is_empty())
    }

    fn primary(&mut self) -> Result<Expr> {
        let line = self.line();
        match self.peek().cloned() {
            Some(Kind::Int { value, unsigned }) => {
                self.at += 1;
                Ok(Expr {
                    kind: ExprKind::Int { value, unsigned },
                    line,
                })
            }
            Some(Kind::Float { value, half }) => {
                self.at += 1;
                Ok(Expr {
                    kind: ExprKind::Float { value, half },
                    line,
                })
            }
            Some(Kind::Punct("(")) => {
                self.at += 1;
                let inner = self.expression()?;
                self.expect(")")?;
                Ok(inner)
            }
            Some(Kind::Ident(word)) => {
                if word == "true" || word == "false" {
                    self.at += 1;
                    return Ok(Expr {
                        kind: ExprKind::Bool(word == "true"),
                        line,
                    });
                }

                if self.at_type() && matches!(self.peek_at(1), Some(Kind::Punct("(" | "<" | "{"))) {
                    let start = self.at;
                    let ty = self.ty()?;
                    // `Class<args>::member(...)`.
                    if self.is_punct("::") {
                        self.at = start;
                        return self.static_call(line);
                    }
                    // `T{ .a = x }` is `(T){ .a = x }`.
                    if self.is_punct("{") {
                        let literal = self.compound_literal(ty, line)?;
                        return Ok(match literal.kind {
                            // `float4{ a, b, c, d }` is a constructor.
                            ExprKind::CompoundLiteral(ty, items)
                                if !matches!(ty, Ty::Struct(_) | Ty::Array(..))
                                    && !items.is_empty() =>
                            {
                                Expr {
                                    kind: ExprKind::Construct(
                                        ty,
                                        items.into_iter().map(|(_, item)| item).collect(),
                                    ),
                                    line,
                                }
                            }
                            kind => Expr { kind, line },
                        });
                    }
                    // `Array({ a, b })`: an array built from an initializer list.
                    if matches!(ty, Ty::Array(..))
                        && self.is_punct("(")
                        && matches!(self.peek_at(1), Some(Kind::Punct("{")))
                    {
                        self.expect("(")?;
                        let items = self.initializer()?;
                        self.expect(")")?;
                        return Ok(items);
                    }
                    let args = self.arguments()?;
                    return Ok(Expr {
                        kind: ExprKind::Construct(ty, args),
                        line,
                    });
                }
                self.at += 1;
                // `metal::` and `access::` qualify names this frontend knows
                // unqualified.
                if self.eat("::") {
                    if word == "component" {
                        return Ok(Expr {
                            kind: ExprKind::Ident(format!("component::{}", self.ident()?)),
                            line,
                        });
                    }
                    return self.primary();
                }
                if word == "reinterpret_cast" && self.is_punct("<") {
                    let mark = self.at;
                    self.at += 1;
                    self.skip_qualifiers();
                    let scalar = match self.peek() {
                        Some(Kind::Ident(name)) if name == "atomic_uint" => Some(Scalar::UINT),
                        Some(Kind::Ident(name)) if name == "atomic_int" => Some(Scalar::INT),
                        _ => None,
                    };
                    if let Some(scalar) = scalar {
                        self.at += 1;
                        self.expect("*")?;
                        self.expect(">")?;
                        self.expect("(")?;
                        let pointer = self.expression()?;
                        self.expect(")")?;
                        return Ok(Expr {
                            kind: ExprKind::AtomicCast(scalar, Box::new(pointer)),
                            line,
                        });
                    }
                    let space = self.skip_qualifiers();
                    if self.at_type() {
                        let ty = self.ty()?;
                        self.skip_qualifiers();
                        if self.eat("*") {
                            self.expect(">")?;
                            self.expect("(")?;
                            let pointer = self.expression()?;
                            self.expect(")")?;
                            return Ok(Expr {
                                kind: ExprKind::PointerCast(space, ty, Box::new(pointer)),
                                line,
                            });
                        }
                    }
                    self.at = mark;
                }
                if self.is_punct("<")
                    && matches!(
                        word.as_str(),
                        "as_type" | "static_cast" | "reinterpret_cast"
                    )
                {
                    self.at += 1;
                    let template = self.ty()?;
                    self.close_angle()?;
                    let args = self.arguments()?;
                    return Ok(Expr {
                        kind: ExprKind::Call {
                            name: word,
                            template: vec![TemplateArg::Type(template)],
                            args,
                        },
                        line,
                    });
                }
                if self.is_punct("<") && word == "numeric_limits" {
                    self.at += 1;
                    let ty = self.ty()?;
                    self.close_angle()?;
                    self.expect("::")?;
                    let limit = match self.ident()?.as_str() {
                        "min" => Limit::Min,
                        "max" => Limit::Max,
                        "lowest" => Limit::Lowest,
                        other => {
                            return Err(syntax_error(
                                line,
                                format!("unsupported numeric_limits member {other}"),
                            ));
                        }
                    };
                    self.expect("(")?;
                    self.expect(")")?;
                    return Ok(Expr {
                        kind: ExprKind::Limit(limit, ty),
                        line,
                    });
                }
                if self.is_punct("<") && matches!(word.as_str(), "is_scalar_v" | "is_vector_v") {
                    self.at += 1;
                    let ty = self.ty()?;
                    self.close_angle()?;
                    return Ok(Expr {
                        kind: ExprKind::Trait(word, Box::new(ty)),
                        line,
                    });
                }
                if self.is_punct("<") && self.is_function_template(&word) {
                    let template = self.template_args()?;
                    let args = self.arguments()?;
                    return Ok(Expr {
                        kind: ExprKind::Call {
                            name: word,
                            template,
                            args,
                        },
                        line,
                    });
                }
                if self.is_punct("(") {
                    let args = self.arguments()?;
                    return Ok(Expr {
                        kind: ExprKind::Call {
                            name: word,
                            template: Vec::new(),
                            args,
                        },
                        line,
                    });
                }
                Ok(Expr {
                    kind: ExprKind::Ident(word),
                    line,
                })
            }
            _ => Err(self.error("expected an expression")),
        }
    }
}

/// `size_t`.
const SIZE: Scalar = Scalar::Int {
    signed: false,
    bits: 64,
};

fn static_op(op: &str) -> &'static str {
    const OPS: &[&str] = &[
        "+", "-", "*", "/", "%", "&", "|", "^", "<<", ">>", "!", "~", "++", "--",
    ];
    OPS.iter()
        .copied()
        .find(|known| *known == op)
        .expect("an operator the lexer produced")
}

fn scalar_named(word: &str) -> Option<Scalar> {
    Some(match word {
        "bool" => Scalar::Bool,
        "char" | "int8_t" => Scalar::Int {
            signed: true,
            bits: 8,
        },
        "uchar" | "uint8_t" => Scalar::Int {
            signed: false,
            bits: 8,
        },
        "short" | "int16_t" => Scalar::Int {
            signed: true,
            bits: 16,
        },
        "ushort" | "uint16_t" => Scalar::Int {
            signed: false,
            bits: 16,
        },
        "int" | "int32_t" => Scalar::INT,
        "uint" | "uint32_t" => Scalar::UINT,
        "size_t" => SIZE,
        "half" => Scalar::Float { bits: 16 },
        "float" => Scalar::FLOAT,
        _ => return None,
    })
}

fn vector_named(word: &str) -> Option<(Scalar, u8)> {
    let lanes = match word.as_bytes().last()? {
        b'2' => 2,
        b'3' => 3,
        b'4' => 4,
        _ => return None,
    };
    Some((scalar_named(&word[..word.len() - 1])?, lanes))
}

/// `floatCxR` and `halfCxR`: C columns of R rows, each two to four.
fn matrix_named(word: &str) -> Option<Ty> {
    let (base, shape) = word.split_at(word.len().checked_sub(3)?);
    let scalar = match base {
        "float" => Scalar::FLOAT,
        "half" => Scalar::Float { bits: 16 },
        _ => return None,
    };
    let dimension = |byte: u8| (b'2'..=b'4').contains(&byte).then(|| byte - b'0');
    let [columns, b'x', rows] = shape.as_bytes() else {
        return None;
    };
    Some(Ty::Matrix {
        scalar,
        columns: dimension(*columns)?,
        rows: dimension(*rows)?,
    })
}

/// The shape a texture type name spells: dimension, array, multisampled,
/// depth.
fn texture_dimension(word: &str) -> Option<(TextureDimension, bool, bool, bool)> {
    let (depth, body) = if let Some(body) = word.strip_prefix("texture") {
        (false, body)
    } else {
        let body = word.strip_prefix("depth")?;
        (true, body)
    };
    let (body, array) = match body.strip_suffix("_array") {
        Some(body) => (body, true),
        None => (body, false),
    };
    let (body, multisampled) = match body.strip_suffix("_ms") {
        Some(body) => (body, true),
        None => (body, false),
    };
    let dimension = match body {
        "1d" => TextureDimension::D1,
        "2d" => TextureDimension::D2,
        "3d" => TextureDimension::D3,
        "cube" => TextureDimension::Cube,
        "_buffer" if !depth && !array && !multisampled => TextureDimension::Buffer,
        _ => return None,
    };
    Some((dimension, array, multisampled, depth))
}

/// Apply one `key::value` argument of a `constexpr sampler`, in the values of
/// the `MTLSampler*` enumerations. `None` for anything not understood.
fn inline_sampler_value(
    sampler: &mut crate::ir::InlineSampler,
    key: &str,
    value: &str,
) -> Option<()> {
    let filter = || match value {
        "nearest" => Some(0),
        "linear" => Some(1),
        _ => None,
    };
    let address = || match value {
        "clamp_to_edge" => Some(0),
        "repeat" => Some(2),
        "mirrored_repeat" => Some(3),
        "clamp_to_zero" => Some(4),
        "clamp_to_border" => Some(5),
        _ => None,
    };
    match key {
        "coord" => {
            sampler.normalized_coordinates = match value {
                "normalized" => true,
                "pixel" => false,
                _ => return None,
            }
        }
        "filter" => {
            sampler.min_filter = filter()?;
            sampler.mag_filter = sampler.min_filter;
        }
        "min_filter" => sampler.min_filter = filter()?,
        "mag_filter" => sampler.mag_filter = filter()?,
        "mip_filter" => {
            sampler.mip_filter = match value {
                "none" => 0,
                "nearest" => 1,
                "linear" => 2,
                _ => return None,
            }
        }
        "address" => sampler.address = [address()?; 3],
        "s_address" => sampler.address[0] = address()?,
        "t_address" => sampler.address[1] = address()?,
        "r_address" => sampler.address[2] = address()?,
        "border_color" => {
            sampler.border_color = match value {
                "transparent_black" => 0,
                "opaque_black" => 1,
                "opaque_white" => 2,
                _ => return None,
            }
        }
        // `never` is left out: the runtime reads 0 as no comparison, and a
        // comparison that always fails is not that.
        "compare_func" => {
            sampler.compare_function = match value {
                "none" => 0,
                "less" => 1,
                "equal" => 2,
                "less_equal" => 3,
                "greater" => 4,
                "not_equal" => 5,
                "greater_equal" => 6,
                "always" => 7,
                _ => return None,
            }
        }
        _ => return None,
    }
    Some(())
}

/// The indirect argument layouts `<metal_stdlib>` declares, which a library
/// uses without declaring them. Each is defined where it is first named, so a
/// library which declares its own keeps it.
fn standard_struct_fields(name: &str, line: usize) -> Option<Vec<Field>> {
    let uint = || {
        Ty::Scalar(Scalar::Int {
            signed: false,
            bits: 32,
        })
    };
    let int = Ty::Scalar(Scalar::Int {
        signed: true,
        bits: 32,
    });
    let members: Vec<(&str, Ty)> = match name {
        "MTLDrawPrimitivesIndirectArguments" => vec![
            ("vertexCount", uint()),
            ("instanceCount", uint()),
            ("vertexStart", uint()),
            ("baseInstance", uint()),
        ],
        "MTLDrawIndexedPrimitivesIndirectArguments" => vec![
            ("indexCount", uint()),
            ("instanceCount", uint()),
            ("indexStart", uint()),
            ("baseVertex", int),
            ("baseInstance", uint()),
        ],
        "MTLDrawPatchIndirectArguments" => vec![
            ("patchCount", uint()),
            ("instanceCount", uint()),
            ("patchStart", uint()),
            ("baseInstance", uint()),
        ],
        "MTLDispatchThreadgroupsIndirectArguments" => {
            vec![("threadgroupsPerGrid", Ty::Array(Box::new(uint()), 3))]
        }
        _ => return None,
    };
    Some(
        members
            .into_iter()
            .map(|(name, ty)| Field {
                name: name.to_string(),
                ty,
                attributes: Vec::new(),
                line,
            })
            .collect(),
    )
}
