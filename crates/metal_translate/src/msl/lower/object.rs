//! Temporaries of classes with a constructor, a destructor and a conversion.
//!
//! Shader generators pass a swizzle or an `out` argument through one: it
//! copies the caller's value in, converts to a reference to its copy, and its
//! destructor copies that back once the call's full expression ends. Such an
//! object is never memory here. Its reference members are the caller's own
//! places, its other members are locals, and it is used as the place its
//! conversion names.

use super::template::Bindings;
use super::*;

/// An object whose destructor is still to run.
pub(super) struct Temporary<'p> {
    class: &'p ClassDef,
    bindings: Bindings,
    members: HashMap<String, Binding>,
}

impl<'p> Lowerer<'_, 'p> {
    /// Evaluate a full expression, then destroy the temporaries it made in
    /// the reverse of the order it made them.
    pub(super) fn full<R>(&mut self, evaluate: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        let outer = std::mem::take(&mut self.temporaries);
        let result = evaluate(self);
        let mut made = std::mem::replace(&mut self.temporaries, outer);
        let result = result?;
        while let Some(temporary) = made.pop() {
            self.run_in_class(
                temporary.class,
                temporary.bindings,
                vec![temporary.members],
                &temporary.class.destructor,
            )?;
        }
        Ok(result)
    }

    /// Lower what runs only on some path through the enclosing expression or
    /// statement. A temporary made there would have to be destroyed on that
    /// path alone, after the paths meet again.
    pub(super) fn conditional<R>(
        &mut self,
        line: usize,
        lower: impl FnOnce(&mut Self) -> Result<R>,
    ) -> Result<R> {
        let temporaries = self.temporaries.len();
        self.depth += 1;
        let result = lower(self);
        self.depth -= 1;
        let result = result?;
        if self.temporaries.len() != temporaries {
            return Err(syntax_error(
                line,
                "a temporary with a destructor in a conditionally evaluated operand",
            ));
        }
        Ok(result)
    }

    /// `name<args>(values)`: the place the object converts to, and the object.
    pub(super) fn construct_object(
        &mut self,
        name: &str,
        args: &[TemplateArg],
        values: &[Expr],
        line: usize,
    ) -> Result<(LValue, Temporary<'p>)> {
        let class = self
            .context
            .program
            .classes
            .iter()
            .find(|class| class.name == name)
            .ok_or_else(|| syntax_error(line, format!("{name} cannot be constructed")))?;
        let (Some(constructor), Some(conversion)) = (&class.constructor, &class.conversion) else {
            return Err(syntax_error(
                line,
                format!("{name} has no constructor or no conversion to a reference"),
            ));
        };
        if constructor.params.len() != values.len() {
            return Err(syntax_error(line, format!("{name} is not constructed so")));
        }
        let mut bindings = Bindings::explicit(&class.params, args, line)?;
        let mut params = HashMap::new();
        for (param, value) in constructor.params.iter().zip(values) {
            let binding = self.argument(param, value, &mut bindings)?;
            params.insert(param.name.clone(), binding);
        }
        let mut constants = HashMap::new();
        self.bind_values(&class.params, &bindings, &mut constants, line)?;
        let mut members = constants.clone();
        for member in &class.members {
            let init = constructor
                .initializers
                .iter()
                .find(|(name, _)| *name == member.name)
                .map(|(_, init)| init);
            let ty = self.context.substitute(&member.ty, &bindings, line)?;
            let scopes = vec![constants.clone(), params.clone()];
            let lvalue = self.in_class(bindings.clone(), scopes, |this| {
                if !member.reference {
                    return this.initialized_local(&ty, init, member.line);
                }
                let place = match init {
                    Some(init) => this.lvalue(init)?,
                    None => None,
                };
                place
                    .filter(|place| place.ty() == ty.unpacked())
                    .ok_or_else(|| {
                        syntax_error(member.line, format!("{} names no place", member.name))
                    })
            })?;
            members.insert(member.name.clone(), Binding::LValue(lvalue));
        }
        self.run_in_class(
            class,
            bindings.clone(),
            vec![members.clone(), params],
            &constructor.body,
        )?;
        let place = self
            .in_class(bindings.clone(), vec![members.clone()], |this| {
                this.lvalue(conversion)
            })?
            .ok_or_else(|| syntax_error(line, format!("{name} converts to no place")))?;
        Ok((
            place,
            Temporary {
                class,
                bindings,
                members,
            },
        ))
    }

    /// Run a constructor's or a destructor's body.
    fn run_in_class(
        &mut self,
        class: &'p ClassDef,
        bindings: Bindings,
        scopes: Vec<HashMap<String, Binding>>,
        body: &[Stmt],
    ) -> Result<()> {
        if self.frames.iter().any(|frame| {
            std::ptr::eq(frame.source, std::ptr::from_ref(class).cast())
                && frame.bindings == bindings
        }) {
            return Err(syntax_error(0, format!("{} constructs itself", class.name)));
        }
        let exit = self.new_block("return");
        self.in_frame(
            inline::Frame {
                source: std::ptr::from_ref(class).cast(),
                result: inline::FrameResult::Void,
                exit,
                bindings,
            },
            scopes,
            |this| this.statements(body),
        )?;
        self.terminate(Terminator::Branch(exit));
        self.switch_to(exit);
        Ok(())
    }

    /// Evaluate an expression of a class template's own.
    fn in_class<R>(
        &mut self,
        bindings: Bindings,
        scopes: Vec<HashMap<String, Binding>>,
        evaluate: impl FnOnce(&mut Self) -> Result<R>,
    ) -> Result<R> {
        let frame = inline::Frame {
            source: std::ptr::null(),
            result: inline::FrameResult::Void,
            exit: BlockId(0),
            bindings,
        };
        Ok(self.in_frame(frame, scopes, evaluate)?.0)
    }
}
