//! Calls to the library's own functions, which are inlined: the IR has no
//! call. Metal forbids recursion, so every call graph inlines to an end.

use super::expr::describe;
use super::object::Temporary;
use super::template::{Bindings, specificity};
use super::*;

/// The deepest calls nest. Metal forbids recursion, but a template may name
/// itself with ever larger arguments.
const MAX_DEPTH: usize = 200;

/// Where a `return` inside an inlined function goes.
pub(super) struct Frame<'p> {
    /// The function or class running, by address: overloads share a name.
    pub source: *const (),
    pub result: FrameResult<'p>,
    pub exit: BlockId,
    /// Its template parameters, as this call binds them.
    pub bindings: Bindings,
}

/// What a `return` does with its value.
#[derive(Default)]
pub(super) enum FrameResult<'p> {
    #[default]
    Void,
    /// Stores it to the result's local.
    Value(LValue, Ty),
    /// Makes that local, of the value's own type.
    Auto,
    /// Names a pointer, which no variable can hold: only one `return` may.
    Pointer(Ty, Option<pointer::Pointer>),
    /// Makes an object, which is the caller's to destroy.
    Object(Option<(LValue, Temporary<'p>)>),
}

/// How closely a function fits a call's arguments.
struct Fit<'p> {
    function: &'p FunctionDef,
    /// What converting each argument costs: none, a promotion, another
    /// conversion of a scalar, or widening one to a vector.
    costs: Vec<u32>,
    specificity: u32,
}

impl Fit<'_> {
    /// Whether overload resolution prefers this function to `other`.
    fn is_better(&self, other: &Fit<'_>) -> bool {
        let pairs = || self.costs.iter().zip(&other.costs);
        if pairs().any(|(a, b)| a > b) {
            return false;
        }
        if pairs().any(|(a, b)| a < b) {
            return true;
        }
        match (self.is_template(), other.is_template()) {
            (false, true) => true,
            (true, true) => self.specificity > other.specificity,
            _ => false,
        }
    }

    fn is_template(&self) -> bool {
        !self.function.template.is_empty()
    }
}

fn conversion_cost(from: &Ty, to: &Ty) -> Option<u32> {
    match (from, to) {
        _ if from == to => Some(0),
        (Ty::Scalar(Scalar::Float { bits: 16 }), Ty::Scalar(Scalar::FLOAT)) => Some(1),
        (Ty::Scalar(Scalar::Bool), Ty::Scalar(Scalar::INT)) => Some(1),
        (Ty::Scalar(Scalar::Int { bits, .. }), Ty::Scalar(Scalar::INT)) if *bits < 32 => Some(1),
        (Ty::Scalar(_), Ty::Scalar(_)) => Some(2),
        (Ty::Scalar(_), Ty::Vector(..)) => Some(3),
        _ => None,
    }
}

impl<'p> Lowerer<'_, 'p> {
    /// The library's functions of that name.
    pub(super) fn helpers(&self, name: &str) -> impl Iterator<Item = &'p FunctionDef> + use<'p> {
        let program = self.context.program;
        let name = name.to_string();
        program
            .functions
            .iter()
            .filter(move |function| function.stage.is_none() && function.name == name)
    }

    /// Inline the library helper a call names; `None` where there is none.
    pub(super) fn call_helper(
        &mut self,
        name: &str,
        template: &[TemplateArg],
        args: &[Expr],
        line: usize,
    ) -> Result<Option<Binding>> {
        if self.helpers(name).next().is_none() {
            // A helper the parser skipped fails whatever calls it.
            if let Some(failed) = self
                .context
                .program
                .failed
                .iter()
                .find(|failed| failed.name.as_deref() == Some(name))
            {
                return Err(syntax_error(
                    line,
                    format!("{name} could not be compiled: {}", failed.error),
                ));
            }
            return Ok(None);
        }
        let fitting: Vec<_> = self
            .helpers(name)
            .filter(|function| takes(function, args.len()))
            .collect();
        match fitting.as_slice() {
            [] => Err(syntax_error(
                line,
                format!("no {name} takes {} arguments", args.len()),
            )),
            [function] => self.inline_call(function, template, args, line).map(Some),
            _ => {
                let bindings = args
                    .iter()
                    .enumerate()
                    .map(|(index, arg)| {
                        let takes = |wanted| {
                            fitting
                                .iter()
                                .any(|function| function.params[index].indirection == wanted)
                        };
                        self.overload_argument(
                            arg,
                            takes(Indirection::Reference),
                            takes(Indirection::Pointer),
                        )
                    })
                    .collect::<Result<Vec<_>>>()?;
                let function = self
                    .select(name, template, &bindings, line)?
                    .ok_or_else(|| {
                        syntax_error(line, format!("no overload of {name} fits its arguments"))
                    })?;
                self.call_bound(function, template, bindings, line)
                    .map(Some)
            }
        }
    }

    /// An operator the library defines for these operands, if one fits.
    pub(super) fn call_operator(
        &mut self,
        op: &str,
        operands: Vec<Binding>,
        line: usize,
    ) -> Result<Option<Value>> {
        let name = format!("operator{op}");
        let Some(function) = self.select(&name, &[], &operands, line)? else {
            return Ok(None);
        };
        let result = self.call_bound(function, &[], operands, line)?;
        self.bound_value(result, line).map(Some)
    }

    /// The value a call's result is.
    pub(super) fn bound_value(&mut self, binding: Binding, line: usize) -> Result<Value> {
        match binding {
            Binding::Value(value) => Ok(value),
            Binding::LValue(lvalue) => self.load(&lvalue, line),
            Binding::Pointer(_) | Binding::ArgumentPointer(_) => {
                Err(syntax_error(line, "a buffer pointer used as a value"))
            }
        }
    }

    /// An argument evaluated before its parameter is known: the place it
    /// names where a reference could take it, and otherwise its value.
    fn overload_argument(&mut self, arg: &Expr, reference: bool, pointer: bool) -> Result<Binding> {
        if pointer && let Some(pointer) = self.decayed_pointer(arg)? {
            return Ok(Binding::Pointer(pointer));
        }
        if let Some(fields) = self.handle_fields(arg) {
            return Ok(Binding::LValue(fields));
        }
        if reference && let Some(lvalue) = self.lvalue(arg)? {
            return Ok(Binding::LValue(lvalue));
        }
        Ok(Binding::Value(self.rvalue(arg)?))
    }

    /// The function of that name overload resolution picks.
    fn select(
        &self,
        name: &str,
        template: &[TemplateArg],
        args: &[Binding],
        line: usize,
    ) -> Result<Option<&'p FunctionDef>> {
        let fits: Vec<Fit<'p>> = self
            .helpers(name)
            .filter(|function| takes(function, args.len()))
            .filter_map(|function| self.fit(function, template, args, line))
            .collect();
        if fits.is_empty() {
            return Ok(None);
        }
        let best = fits.iter().enumerate().find(|(index, fit)| {
            fits.iter()
                .enumerate()
                .all(|(other, against)| *index == other || fit.is_better(against))
        });
        match best {
            Some((_, fit)) => Ok(Some(fit.function)),
            None => Err(syntax_error(
                line,
                format!("{name} has ambiguous overloads"),
            )),
        }
    }

    fn fit(
        &self,
        function: &'p FunctionDef,
        template: &[TemplateArg],
        args: &[Binding],
        line: usize,
    ) -> Option<Fit<'p>> {
        let mut bindings = self.explicit_bindings(function, template, line).ok()?;
        let actual = |arg: &Binding| match arg {
            Binding::Value(value) => Some(value.ty.clone()),
            Binding::LValue(place) => Some(place.ty()),
            Binding::Pointer(pointer) => Some(pointer.element().unpacked()),
            Binding::ArgumentPointer(_) => None,
        };
        for (param, arg) in function.params.iter().zip(args) {
            bindings
                .deduce(self.context, &param.ty, &actual(arg)?, line)
                .ok()?;
        }
        self.default_types(function, &mut bindings, line).ok()?;
        let mut costs = Vec::new();
        for (param, arg) in function.params.iter().zip(args) {
            let ty = self
                .context
                .substitute(&param.ty, &bindings, line)
                .ok()?
                .unpacked();
            let from = actual(arg)?;
            let in_space = |space: Option<AddressSpace>| {
                param
                    .space
                    .is_none_or(|expected| Some(address_space(expected)) == space)
            };
            costs.push(match (param.indirection, arg) {
                (Indirection::Value, Binding::Value(_) | Binding::LValue(_)) => {
                    conversion_cost(&from, &ty)?
                }
                (Indirection::Reference, Binding::LValue(place))
                    if from == ty && in_space(place.space()) =>
                {
                    0
                }
                (Indirection::Reference, Binding::Value(_) | Binding::LValue(_))
                    if param.constant && in_space(Some(AddressSpace::Thread)) =>
                {
                    // A reference to `const` binds a copy of anything else.
                    conversion_cost(&from, &ty)?
                }
                (Indirection::Pointer, Binding::Pointer(pointer))
                    if from == ty && in_space(Some(pointer.space())) =>
                {
                    0
                }
                _ => return None,
            });
        }
        let specificity = function
            .params
            .iter()
            .map(|param| specificity(&param.ty))
            .chain(
                function
                    .owner
                    .iter()
                    .map(|arg| specificity(&Ty::Class(String::new(), vec![arg.clone()]))),
            )
            .sum();
        Some(Fit {
            function,
            costs,
            specificity,
        })
    }

    /// Inline `function` with arguments already evaluated.
    fn call_bound(
        &mut self,
        function: &'p FunctionDef,
        template: &[TemplateArg],
        args: Vec<Binding>,
        line: usize,
    ) -> Result<Binding> {
        self.scopes.push(HashMap::new());
        let prepared = args
            .into_iter()
            .enumerate()
            .map(|(index, binding)| {
                let name = format!(" overload_arg{index}");
                self.bind(&name, binding);
                Expr {
                    kind: ExprKind::Ident(name),
                    line,
                }
            })
            .collect::<Vec<_>>();
        let result = self.inline_call(function, template, &prepared, line);
        self.scopes.pop();
        result
    }

    /// The template parameters a call spells out: its own, or for a static
    /// member those of its class.
    fn explicit_bindings(
        &self,
        function: &FunctionDef,
        template: &[TemplateArg],
        line: usize,
    ) -> Result<Bindings> {
        if function.owner.is_empty() {
            return Bindings::explicit(&function.template, template, line);
        }
        let mut bindings = Bindings::default();
        bindings.deduce_args(self.context, &function.owner, template, line)?;
        Ok(bindings)
    }

    /// Give each type parameter no argument bound its default.
    fn default_types(
        &self,
        function: &FunctionDef,
        bindings: &mut Bindings,
        line: usize,
    ) -> Result<()> {
        for param in &function.template {
            if let TemplateParamKind::Type(Some(default)) = &param.kind
                && !bindings.types.contains_key(&param.name)
            {
                let ty = self.context.substitute(default, bindings, line)?;
                bindings.types.insert(param.name.clone(), ty);
            }
        }
        Ok(())
    }

    /// Bind a template's value parameters as the constants they are.
    pub(super) fn bind_values(
        &self,
        params: &[TemplateParam],
        bindings: &Bindings,
        scope: &mut HashMap<String, Binding>,
        line: usize,
    ) -> Result<()> {
        for param in params {
            let TemplateParamKind::Value(scalar) = param.kind else {
                continue;
            };
            let name = &param.name;
            let value = *bindings.values.get(name).ok_or_else(|| {
                syntax_error(
                    line,
                    format!("template value {name} is not deduced from the call"),
                )
            })?;
            if scalar == Scalar::INT && value > i32::MAX as u32 {
                return Err(syntax_error(
                    line,
                    format!("array bound {name} does not fit in int"),
                ));
            }
            scope.insert(
                name.clone(),
                Binding::Value(Value {
                    op: number_operand(scalar, Number::Int(i64::from(value))),
                    ty: Ty::Scalar(scalar),
                }),
            );
        }
        Ok(())
    }

    /// Lower something in a scope and frame of its own.
    pub(super) fn in_frame<R>(
        &mut self,
        frame: Frame<'p>,
        scopes: Vec<HashMap<String, Binding>>,
        lower: impl FnOnce(&mut Self) -> Result<R>,
    ) -> Result<(R, FrameResult<'p>)> {
        if self.frames.len() >= MAX_DEPTH {
            return Err(syntax_error(0, "calls nested too deeply"));
        }
        self.frames.push(frame);
        let scopes = std::mem::replace(&mut self.scopes, scopes);
        let loops = std::mem::take(&mut self.loops);
        let lowered = lower(self);
        self.scopes = scopes;
        self.loops = loops;
        let frame = self.frames.pop().expect("the frame pushed above");
        Ok((lowered?, frame.result))
    }

    /// Inline one call of `function`.
    fn inline_call(
        &mut self,
        function: &'p FunctionDef,
        template: &[TemplateArg],
        args: &[Expr],
        line: usize,
    ) -> Result<Binding> {
        // Arguments are evaluated in the caller's scope, before the callee's
        // replaces it.
        let mut scope = HashMap::new();
        let mut bindings = self.explicit_bindings(function, template, line)?;
        for (at, param) in function.params.iter().enumerate() {
            // A parameter the call leaves out takes its default.
            let arg = args.get(at).or(param.default.as_ref()).ok_or_else(|| {
                syntax_error(
                    line,
                    format!("{} is not passed {}", function.name, param.name),
                )
            })?;
            let binding = self.argument(param, arg, &mut bindings)?;
            if !param.name.is_empty() {
                scope.insert(param.name.clone(), binding);
            }
        }
        self.default_types(function, &mut bindings, line)?;
        self.bind_values(&function.template, &bindings, &mut scope, line)?;
        let source = std::ptr::from_ref(function).cast();
        // The same template with other arguments is another function.
        if self
            .frames
            .iter()
            .any(|frame| std::ptr::eq(frame.source, source) && frame.bindings == bindings)
        {
            return Err(syntax_error(
                line,
                format!("{} calls itself, which Metal forbids", function.name),
            ));
        }
        let exit = self.new_block("return");
        let result = match self.context.substitute(&function.ret, &bindings, line)? {
            Ty::Void => FrameResult::Void,
            Ty::Auto => FrameResult::Auto,
            Ty::Class(..) => FrameResult::Object(None),
            ty @ Ty::Pointer(..) => FrameResult::Pointer(ty, None),
            ty if self.context.has_handles(&ty) => {
                return Err(syntax_error(
                    line,
                    format!(
                        "{} returns a structure with a texture, sampler or pointer member, which is not supported",
                        function.name
                    ),
                ));
            }
            ty => FrameResult::Value(self.local_lvalue(&ty), ty),
        };
        let frame = Frame {
            source,
            result,
            exit,
            bindings,
        };
        let ((), result) =
            self.in_frame(frame, vec![scope], |this| this.statements(&function.body))?;
        // Falling off the end is a `return;`.
        self.terminate(Terminator::Branch(exit));
        self.switch_to(exit);
        let missing = || syntax_error(line, format!("{} returns nothing", function.name));
        Ok(match result {
            FrameResult::Value(lvalue, _) => Binding::Value(self.load(&lvalue, line)?),
            FrameResult::Void | FrameResult::Auto => Binding::Value(Value {
                op: Operand::Undef(Type::Void),
                ty: Ty::Void,
            }),
            FrameResult::Pointer(_, pointer) => Binding::Pointer(pointer.ok_or_else(missing)?),
            FrameResult::Object(object) => {
                let (place, temporary) = object.ok_or_else(missing)?;
                self.temporaries.push(temporary);
                Binding::LValue(place)
            }
        })
    }

    /// What a parameter names inside the callee.
    pub(super) fn argument(
        &mut self,
        param: &Param,
        arg: &Expr,
        bindings: &mut Bindings,
    ) -> Result<Binding> {
        let line = arg.line;
        let declared = &param.ty;
        match param.indirection {
            Indirection::Value if matches!(declared, Ty::Texture(_) | Ty::Sampler) => {
                Ok(Binding::Value(self.rvalue(arg)?))
            }
            Indirection::Value => {
                if let (Ty::Struct(index), ExprKind::CompoundLiteral(..)) = (declared, &arg.kind)
                    && self.context.has_handles(declared)
                {
                    return Ok(Binding::LValue(self.handle_struct(*index, arg)?));
                }
                // A copy, which shares the caller's resources: see `handle`.
                if let Some(fields) = self.handle_fields(arg) {
                    bindings.deduce(self.context, declared, &fields.ty(), line)?;
                    let ty = self.context.substitute(declared, bindings, line)?;
                    if fields.ty() != ty {
                        return Err(syntax_error(
                            line,
                            format!(
                                "{} takes {}, not {}",
                                param.name,
                                describe(&ty),
                                describe(&fields.ty())
                            ),
                        ));
                    }
                    return Ok(Binding::LValue(self.copy_handles(&fields, line)?));
                }
                if self.context.has_handles(declared) {
                    return Err(syntax_error(
                        line,
                        format!("{} is passed something not such a structure", param.name),
                    ));
                }
                let value = self.rvalue(arg)?;
                bindings.deduce(self.context, declared, &value.ty, line)?;
                let ty = &self.context.substitute(declared, bindings, line)?;
                if self.context.has_handles(ty) {
                    return Ok(Binding::Value(value));
                }
                let value = self.convert(value, ty, line)?;
                // One a `const` parameter keeps is still a constant to
                // whatever the callee gives it to, as a sample offset must be.
                if param.constant && expr::is_constant(&value.op) {
                    return Ok(Binding::Value(value));
                }
                self.spill(value, line)
            }
            // A reference names the caller's own place.
            Indirection::Reference => {
                let place = self.lvalue(arg)?;
                // One to `const` also takes a value, or a place of a type
                // which converts, by naming a copy.
                let copies = param.constant && matches!(param.space, None | Some(Space::Thread));
                let Some(lvalue) = place else {
                    if !copies {
                        return Err(syntax_error(
                            line,
                            format!("{} is passed something not in memory", param.name),
                        ));
                    }
                    let value = self.rvalue(arg)?;
                    bindings.deduce(self.context, declared, &value.ty, line)?;
                    let ty = self.context.substitute(declared, bindings, line)?;
                    let value = self.convert(value, &ty, line)?;
                    return self.spill(value, line);
                };
                bindings.deduce(self.context, declared, &lvalue.ty(), line)?;
                let ty = &self.context.substitute(declared, bindings, line)?;
                if lvalue.ty().in_memory() != ty.in_memory() {
                    if copies && conversion_cost(&lvalue.ty(), ty).is_some() {
                        let value = self.load(&lvalue, line)?;
                        let value = self.convert(value, ty, line)?;
                        return self.spill(value, line);
                    }
                    return Err(syntax_error(
                        line,
                        format!(
                            "{} takes a reference to {}, not {}",
                            param.name,
                            describe(ty),
                            describe(&lvalue.ty())
                        ),
                    ));
                }
                Ok(Binding::LValue(lvalue))
            }
            Indirection::Pointer => {
                let pointer = self.decayed_pointer(arg)?.ok_or_else(|| {
                    syntax_error(
                        line,
                        format!("{} is passed something not a buffer pointer", param.name),
                    )
                })?;
                if let Some(space) = param.space
                    && address_space(space) != pointer.space()
                {
                    return Err(syntax_error(
                        line,
                        format!(
                            "{} is passed a pointer into another address space",
                            param.name
                        ),
                    ));
                }
                let element = pointer.element().unpacked();
                bindings.deduce(self.context, declared, &element, line)?;
                let ty = self.context.substitute(declared, bindings, line)?;
                if ty.in_memory() != pointer.element() {
                    return Err(syntax_error(
                        line,
                        format!(
                            "{} takes a pointer to {}, not {}",
                            param.name,
                            describe(&ty),
                            describe(&element)
                        ),
                    ));
                }
                Ok(Binding::Pointer(pointer))
            }
        }
    }

    /// A local holding `value`.
    fn spill(&mut self, value: Value, line: usize) -> Result<Binding> {
        let lvalue = self.local_lvalue(&value.ty);
        self.store(&lvalue, value, line)?;
        Ok(Binding::LValue(lvalue))
    }

    /// `return` inside an inlined function: store the result and leave.
    /// `None` outside one, where the entry point's own return applies.
    pub(super) fn inline_return(
        &mut self,
        value: Option<&Expr>,
        line: usize,
    ) -> Result<Option<()>> {
        let Some(frame) = self.frames.last_mut() else {
            return Ok(None);
        };
        let exit = frame.exit;
        let twice = || {
            syntax_error(
                line,
                "a function returning a pointer or an object from more than one place",
            )
        };
        let result = match (std::mem::take(&mut frame.result), value) {
            (FrameResult::Void | FrameResult::Auto, None) => FrameResult::Void,
            (FrameResult::Value(lvalue, ty), Some(value)) => {
                self.full(|this| {
                    let value = this.rvalue(value)?;
                    let value = this.convert(value, &ty, line)?;
                    this.store(&lvalue, value, line)
                })?;
                FrameResult::Value(lvalue, ty)
            }
            (FrameResult::Auto, Some(value)) => self.full(|this| {
                let value = this.rvalue(value)?;
                let ty = value.ty.clone();
                if ty == Ty::Void || this.context.has_handles(&ty) {
                    return Err(syntax_error(
                        line,
                        format!("an auto result of {}", describe(&ty)),
                    ));
                }
                let lvalue = this.local_lvalue(&ty);
                this.store(&lvalue, value, line)?;
                Ok(FrameResult::Value(lvalue, ty))
            })?,
            (FrameResult::Pointer(ty, None), Some(value)) => {
                let pointer = self.full(|this| this.typed_pointer(value, &ty))?;
                FrameResult::Pointer(ty, Some(pointer))
            }
            (FrameResult::Object(None), Some(value)) => {
                let ExprKind::Construct(ty, args) = &value.kind else {
                    return Err(syntax_error(line, "an object returned other than by name"));
                };
                let Ty::Class(name, class_args) = self.resolve(ty, line)? else {
                    return Err(syntax_error(line, "a class returned from another type"));
                };
                let object =
                    self.full(|this| this.construct_object(&name, &class_args, args, line))?;
                FrameResult::Object(Some(object))
            }
            (FrameResult::Pointer(_, Some(_)) | FrameResult::Object(Some(_)), _) => {
                return Err(twice());
            }
            (FrameResult::Void, Some(_)) => {
                return Err(syntax_error(line, "a value returned from a void function"));
            }
            (_, None) => {
                return Err(syntax_error(
                    line,
                    "no value returned from a non-void function",
                ));
            }
        };
        self.frames.last_mut().expect("the frame above").result = result;
        self.terminate(Terminator::Branch(exit));
        self.after_jump();
        Ok(Some(()))
    }

    /// A type the source names, with the template parameters of the function
    /// being inlined bound.
    pub(super) fn resolve(&self, ty: &Ty, line: usize) -> Result<Ty> {
        match self.frames.last() {
            Some(frame) => self.context.substitute(ty, &frame.bindings, line),
            None => self.context.substitute(ty, &Bindings::default(), line),
        }
    }

    /// The value of a condition on types, with the same parameters bound.
    pub(super) fn trait_value(&self, condition: &Expr, line: usize) -> Result<bool> {
        let unbound = Bindings::default();
        let bindings = self.frames.last().map_or(&unbound, |frame| &frame.bindings);
        self.context.truth(condition, bindings, line)
    }

    /// Template arguments, resolved as [`Self::resolve`] does a type.
    pub(super) fn resolve_args(
        &self,
        args: &[TemplateArg],
        line: usize,
    ) -> Result<Vec<TemplateArg>> {
        let unbound = Bindings::default();
        let bindings = self.frames.last().map_or(&unbound, |frame| &frame.bindings);
        self.context.substitute_args(args, bindings, line)
    }
}

/// Whether a call with `count` arguments can be one of `function`.
fn takes(function: &FunctionDef, count: usize) -> bool {
    function.params.len() >= count
        && function.params[count..]
            .iter()
            .all(|param| param.default.is_some())
}
