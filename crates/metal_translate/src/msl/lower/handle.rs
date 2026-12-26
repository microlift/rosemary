//! Structures holding textures, samplers or buffer pointers.
//!
//! Metal lets a structure carry these by value, which shader generators such
//! as Skia's use to bundle a texture with its sampler and to keep pointers to
//! the stage's buffers. SPIR-V can store none of them in a variable, so such
//! a structure is never memory here: it is its fields, the ordinary ones each
//! a local and every texture, sampler or pointer one the resource it was
//! initialized with. That binding is fixed where the structure is declared,
//! which is what lets it be resolved while lowering. One declared with no
//! initializer may be assigned afterwards, by code that runs whenever its
//! declaration does; assigning one on only some paths is refused. Entry-point argument buffers use this same field representation
//! with their handles resolved through reflected descriptors.

use super::*;

impl Context<'_> {
    /// Whether a value of `ty` holds a texture, sampler or pointer.
    pub(super) fn has_handles(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Texture(_) | Ty::Sampler | Ty::Pointer(..) => true,
            Ty::Array(element, _) | Ty::ArrayParam(element, _) => self.has_handles(element),
            Ty::Struct(index) => self.program.structs[*index]
                .fields
                .iter()
                .any(|field| self.has_handles(&field.ty)),
            _ => false,
        }
    }
}

/// A handle declared before it was given a resource.
pub(super) struct Slot {
    binding: Option<Binding>,
    /// The conditions and calls enclosing the declaration, which must be all
    /// that enclose an assignment.
    enclosing: (usize, usize),
}

/// Why a structure holding a texture, sampler or pointer cannot be in memory.
pub(super) const IN_MEMORY: &str =
    "nested or dynamically addressed argument buffer structures are not supported";

impl Lowerer<'_, '_> {
    /// A local of the handle-holding structure `index`, initialized from
    /// `init`: a list of its fields, or another such structure to copy.
    pub(super) fn handle_struct(&mut self, index: usize, init: &Expr) -> Result<LValue> {
        let line = init.line;
        let fields = self.context.program.structs[index].fields.clone();
        let items: Vec<&Expr> = match &init.kind {
            ExprKind::InitList(items) => items.iter().collect(),
            ExprKind::CompoundLiteral(ty, items) if *ty == Ty::Struct(index) => {
                // Designators name the fields in declaration order, as C++
                // requires.
                for ((name, _), field) in items.iter().zip(&fields) {
                    if name.as_ref().is_some_and(|name| *name != field.name) {
                        return Err(syntax_error(line, "a designated initializer out of order"));
                    }
                }
                items.iter().map(|(_, item)| item).collect()
            }
            _ => {
                let source = self.handle_fields(init).ok_or_else(|| {
                syntax_error(
                    line,
                    "a structure with a texture, sampler or pointer member must be initialized from a list or another one",
                )
            })?;
                if source.ty() != Ty::Struct(index) {
                    return Err(syntax_error(
                        line,
                        format!(
                            "a structure initialized from {}",
                            expr::describe(&source.ty())
                        ),
                    ));
                }
                return self.copy_handles(&source, line);
            }
        };
        if items.len() != fields.len() {
            return Err(syntax_error(
                line,
                "a structure with a texture, sampler or pointer member must initialize every member",
            ));
        }
        let mut lvalues = Vec::new();
        for (field, item) in fields.iter().zip(items) {
            lvalues.push(self.handle_field(&field.ty, item)?);
        }
        Ok(LValue::Fields(index, lvalues))
    }

    /// A handle-holding type declared with no initializer.
    pub(super) fn unset_handles(&mut self, ty: &Ty) -> LValue {
        match ty {
            Ty::Struct(index) if self.context.has_handles(ty) => {
                let fields = &self.context.program.structs[*index].fields;
                let fields = fields
                    .iter()
                    .map(|field| self.unset_handles(&field.ty))
                    .collect();
                LValue::Fields(*index, fields)
            }
            Ty::Array(element, count) if self.context.has_handles(ty) => LValue::Handles(
                (0..*count).map(|_| self.unset_handles(element)).collect(),
                ty.clone(),
            ),
            Ty::Texture(_) | Ty::Sampler | Ty::Pointer(..) => {
                self.slots.push(Slot {
                    binding: None,
                    enclosing: (self.depth, self.frames.len()),
                });
                LValue::Slot(self.slots.len() - 1, ty.clone())
            }
            ty => self.local_lvalue(ty),
        }
    }

    /// `slot = init`.
    pub(super) fn assign_slot(
        &mut self,
        slot: usize,
        ty: &Ty,
        init: &Expr,
        line: usize,
    ) -> Result<()> {
        if self.slots[slot].enclosing != (self.depth, self.frames.len()) {
            return Err(syntax_error(
                line,
                "a texture, sampler or pointer member assigned on only some paths",
            ));
        }
        let LValue::Handle(binding, _) = self.handle_field(ty, init)? else {
            unreachable!("a slot's type is a handle's");
        };
        self.slots[slot].binding = Some(*binding);
        Ok(())
    }

    /// What a slot was last assigned.
    pub(super) fn slot(&self, slot: usize, line: usize) -> Result<Binding> {
        self.slots[slot].binding.clone().ok_or_else(|| {
            syntax_error(
                line,
                "a texture, sampler or pointer member used before it is assigned",
            )
        })
    }

    /// One member of a handle-holding structure, initialized from `item`.
    fn handle_field(&mut self, ty: &Ty, item: &Expr) -> Result<LValue> {
        let line = item.line;
        match ty {
            Ty::Struct(index) if self.context.has_handles(ty) => self.handle_struct(*index, item),
            Ty::Texture(_) | Ty::Sampler => {
                let value = self.rvalue(item)?;
                if value.ty != *ty {
                    return Err(syntax_error(
                        line,
                        format!(
                            "a {} member initialized with {}",
                            expr::describe(ty),
                            expr::describe(&value.ty)
                        ),
                    ));
                }
                Ok(LValue::Handle(Box::new(Binding::Value(value)), ty.clone()))
            }
            Ty::Pointer(..) => {
                let pointer = self.typed_pointer(item, ty)?;
                Ok(LValue::Handle(
                    Box::new(Binding::Pointer(pointer)),
                    ty.clone(),
                ))
            }
            _ if self.context.has_handles(ty) => Err(syntax_error(
                line,
                "an array of textures, samplers or pointers in a structure is not supported",
            )),
            _ => self.initialized_local(ty, Some(item), line),
        }
    }

    /// A copy of a handle-holding structure: its ordinary members copied
    /// into new locals, its texture, sampler and pointer members shared.
    pub(super) fn copy_handles(&mut self, source: &LValue, line: usize) -> Result<LValue> {
        match source {
            LValue::Handle(..) => Ok(source.clone()),
            LValue::Slot(slot, ty) => Ok(LValue::Handle(
                Box::new(self.slot(*slot, line)?),
                ty.clone(),
            )),
            LValue::Handles(items, ty) => Ok(LValue::Handles(
                items
                    .iter()
                    .map(|item| self.copy_handles(item, line))
                    .collect::<Result<_>>()?,
                ty.clone(),
            )),
            LValue::Fields(index, fields) if self.context.has_handles(&Ty::Struct(*index)) => {
                let mut copied = Vec::new();
                for field in fields {
                    copied.push(self.copy_handles(field, line)?);
                }
                Ok(LValue::Fields(*index, copied))
            }
            field => {
                let value = self.load(field, line)?;
                let local = self.local_lvalue(&value.ty);
                self.store(&local, value, line)?;
                Ok(local)
            }
        }
    }

    /// The handle-holding structure `expr` names, found without emitting
    /// anything: a local or parameter, or a member of one.
    pub(super) fn handle_fields(&self, expr: &Expr) -> Option<LValue> {
        let lvalue = self.handle_path(expr)?;
        match &lvalue {
            LValue::Fields(index, _) if self.context.has_handles(&Ty::Struct(*index)) => {
                Some(lvalue)
            }
            LValue::Handles(..) => Some(lvalue),
            _ => None,
        }
    }

    /// The texture, sampler or pointer member `expr` names, found as
    /// [`Self::handle_fields`] finds a structure.
    pub(super) fn handle_member(&self, expr: &Expr) -> Option<Binding> {
        match self.handle_path(expr)? {
            LValue::Handle(binding, _) => Some(*binding),
            LValue::Slot(slot, _) => self.slot(slot, expr.line).ok(),
            _ => None,
        }
    }

    pub(super) fn argument_deref(&self, expr: &Expr) -> Result<Option<LValue>> {
        let (base, index) = match &expr.kind {
            ExprKind::Index(base, index) => (base, Some(index)),
            ExprKind::Unary("*", base) => (base, None),
            _ => return Ok(None),
        };
        let ExprKind::Ident(name) = &base.kind else {
            return Ok(None);
        };
        let Some(Binding::ArgumentPointer(fields)) = self.lookup(name) else {
            return Ok(None);
        };
        if let Some(index) = index
            && self.context.const_index(index).ok() != Some(0)
        {
            return Err(syntax_error(
                expr.line,
                "indexing an array of argument buffer records is unsupported",
            ));
        }
        Ok(Some(fields))
    }

    fn handle_path(&self, expr: &Expr) -> Option<LValue> {
        if let Some(fields) = self.argument_deref(expr).ok()? {
            return Some(fields);
        }
        match &expr.kind {
            ExprKind::Ident(name) => match self.lookup(name)? {
                Binding::LValue(lvalue @ (LValue::Fields(..) | LValue::Handles(..))) => {
                    Some(lvalue)
                }
                _ => None,
            },
            ExprKind::Index(object, index) => match self.handle_path(object)? {
                LValue::Handles(items, _) => items
                    .into_iter()
                    .nth(self.context.const_index(index).ok()? as usize),
                _ => None,
            },
            ExprKind::Member(object, member) => match self.handle_path(object)? {
                LValue::Fields(index, fields) => {
                    let position = self.field_position(index, member, expr.line).ok()?;
                    fields.into_iter().nth(position)
                }
                _ => None,
            },
            _ => None,
        }
    }
}
