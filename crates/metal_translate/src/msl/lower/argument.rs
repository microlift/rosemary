//! A fixed argument buffer has one ordinary storage binding for its inline
//! data and a separate Vulkan descriptor for each resource. Argument IDs
//! order the fields, but gaps between IDs do not take up storage.
use super::*;

impl Lowerer<'_, '_> {
    pub(super) fn argument_buffer(
        &mut self,
        param: &Param,
        slot: u32,
        parameters: &mut Vec<Parameter>,
        entry: &mut EntryPoint,
    ) -> Result<()> {
        let Ty::Struct(index) = param.ty else {
            return Err(syntax_error(param.line, handle::IN_MEMORY));
        };
        let space = address_space(param.space.expect("validated buffer parameter"));
        let fields = self.context.program.structs[index].fields.clone();
        let mut offsets = Vec::new();
        let mut data = StructType {
            fields: vec![],
            size: 0,
            alignment: 1,
            packed: false,
        };
        let mut next = 0;
        let mut members = Vec::new();
        for field in &fields {
            let line = field.line;
            let id = match field.attributes.as_slice() {
                [] => next,
                [a] if a.name == "id" => self.context.const_index(single(a)?)?,
                _ => {
                    return Err(syntax_error(
                        line,
                        "unsupported argument buffer member attribute",
                    ));
                }
            };
            let (element, count) = match &field.ty {
                Ty::Array(ty, n) => (ty.as_ref(), *n),
                ty => (ty, 1),
            };
            let overflow = || syntax_error(line, "argument buffer layout overflow");
            if id < next || count == 0 {
                return Err(syntax_error(
                    line,
                    "overlapping or empty argument buffer members",
                ));
            }
            next = id.checked_add(count).ok_or_else(overflow)?;
            let (size, alignment) = match element {
                Ty::Pointer(..) => (ir::ARGUMENT_POINTER_SIZE, ir::ARGUMENT_HANDLE_SIZE),
                Ty::Texture(_) | Ty::Sampler => {
                    (ir::ARGUMENT_HANDLE_SIZE, ir::ARGUMENT_HANDLE_SIZE)
                }
                _ if self.context.has_handles(element) => {
                    return Err(syntax_error(line, handle::IN_MEMORY));
                }
                _ => self.context.size_align(element, line)?,
            };
            let offset = data
                .size
                .checked_next_multiple_of(alignment)
                .ok_or_else(overflow)?;
            data.alignment = data.alignment.max(alignment);
            data.size = offset
                .checked_add(size.checked_mul(count).ok_or_else(overflow)?)
                .ok_or_else(overflow)?;
            offsets.push((offset, size));
            members.push(ir::ArgumentMember {
                id,
                count,
                resource: match element {
                    Ty::Pointer(..) => Some(ResourceKind::Buffer),
                    Ty::Texture(_) => Some(ResourceKind::Texture),
                    Ty::Sampler => Some(ResourceKind::Sampler),
                    _ => None,
                },
                offset,
                stride: size,
            });
            if !self.context.has_handles(element) {
                data.fields.push(StructField {
                    name: Some(field.name.clone()),
                    ty: self.context.ir(&field.ty),
                    offset,
                });
            }
        }
        data.size = data
            .size
            .checked_next_multiple_of(data.alignment)
            .ok_or_else(|| syntax_error(param.line, "argument buffer stride overflow"))?;
        entry.argument_buffers.push(ir::ArgumentBuffer {
            index: slot,
            size: data.size,
            alignment: data.alignment,
            members,
        });
        let mut data_index = 0;
        let root = if data.fields.is_empty() {
            None
        } else {
            let ty = Type::Pointer {
                space,
                pointee: Box::new(Type::Struct(data)),
            };
            let (argument, root) = self.add_parameter(parameters, &param.name, ty.clone());
            entry.resources.push(Resource {
                gate: None,
                argument,
                kind: ResourceKind::Buffer,
                index: slot,
                count: 1,
                access: if space == AddressSpace::Device {
                    Access::ReadWrite
                } else {
                    Access::Read
                },
                ty,
                name: Some(param.name.clone()),
                inline_sampler: None,
                argument_offset: None,
            });
            Some(root)
        };
        let mut places = Vec::new();
        for (field, (offset, stride)) in fields.iter().zip(offsets) {
            if !self.context.has_handles(&field.ty) {
                places.push(LValue::Memory(Place {
                    root: root.clone().expect("inline field"),
                    space,
                    indices: vec![Operand::u32(0), Operand::u32(data_index)],
                    ty: field.ty.clone(),
                }));
                data_index += 1;
                continue;
            }
            let (element, count) = match &field.ty {
                Ty::Array(ty, n) => (ty.as_ref(), *n),
                ty => (ty, 1),
            };
            if count > ir::BINDINGS_PER_STAGE {
                return Err(syntax_error(
                    field.line,
                    "too many argument buffer resource array elements",
                ));
            }
            let mut items = Vec::new();
            for i in 0..count {
                let (kind, access) = match element {
                    Ty::Texture(t) => (ResourceKind::Texture, t.access),
                    Ty::Sampler => (ResourceKind::Sampler, Access::Read),
                    Ty::Pointer(space @ (Space::Constant | Space::Device), ty)
                        if !self.context.has_handles(ty) && **ty != Ty::Void =>
                    {
                        (
                            ResourceKind::Buffer,
                            if *space == Space::Constant {
                                Access::Read
                            } else {
                                Access::ReadWrite
                            },
                        )
                    }
                    _ => {
                        return Err(syntax_error(
                            field.line,
                            "unsupported pointer in argument buffer",
                        ));
                    }
                };
                let ty = self.context.ir(element);
                let name = format!("{}.{}[{i}]", param.name, field.name);
                let (argument, op) = self.add_parameter(parameters, &name, ty.clone());
                entry.resources.push(Resource {
                    gate: None,
                    argument,
                    kind,
                    index: slot,
                    count: 1,
                    access,
                    ty,
                    name: Some(name),
                    inline_sampler: None,
                    argument_offset: Some(offset + i * stride),
                });
                let binding = match element {
                    Ty::Pointer(space, ty) => Binding::Pointer(pointer::Pointer::Elements(Place {
                        root: op,
                        space: address_space(*space),
                        indices: Vec::new(),
                        ty: (**ty).clone(),
                    })),
                    _ => Binding::Value(Value {
                        op,
                        ty: element.clone(),
                    }),
                };
                items.push(LValue::Handle(Box::new(binding), element.clone()));
            }
            places.push(if matches!(field.ty, Ty::Array(..)) {
                LValue::Handles(items, field.ty.clone())
            } else {
                items.remove(0)
            });
        }
        let fields = LValue::Fields(index, places);
        let binding = if param.indirection == Indirection::Pointer {
            Binding::ArgumentPointer(fields)
        } else {
            Binding::LValue(fields)
        };
        self.bind(&param.name, binding);
        Ok(())
    }
}
