use super::*;

impl Emitter {
    /// Emit one such instruction.
    pub(super) fn emit_composite(
        &mut self,
        function: &Function,
        instruction: &crate::ir::Instruction,
        blocks: &HashMap<BlockId, u32>,
        values: &HashMap<ValueId, u32>,
        result_id: Option<u32>,
    ) -> Result<(), TranslateError> {
        match &instruction.kind {
            InstructionKind::Phi { incomings } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("phi has no result"))?;
                let ty = self.value_type_id(
                    function,
                    result,
                    incomings.iter().map(|(_, operand)| operand),
                    "phi",
                )?;
                let incoming = incomings
                    .iter()
                    .map(|(block, operand)| Ok((self.operand(operand, values)?, blocks[block])))
                    .collect::<Result<Vec<_>, TranslateError>>()?;
                self.builder
                    .phi(ty, result_id, incoming)
                    .map_err(build_error)?;
            }
            InstructionKind::CompositeExtract { composite, index } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("composite extract has no result"))?;
                let member = &function.values[result.0 as usize];
                let composite = self.operand(composite, values)?;
                self.extract(member, result_id, composite, &mut vec![*index])?;
            }
            InstructionKind::CompositeInsert {
                composite,
                object,
                index,
            } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("composite insert has no result"))?;
                let aggregate = &function.values[result.0 as usize];
                let ty = self.type_id(aggregate)?;
                let composite = self.operand(composite, values)?;
                let object = self.operand(object, values)?;
                if let Some(members) = members_around_an_array(aggregate, *index) {
                    return self.rebuild(ty, result_id, composite, object, *index, &members);
                }
                self.builder
                    .composite_insert(ty, result_id, object, composite, [*index])
                    .map_err(build_error)?;
            }
            InstructionKind::VectorExtractDynamic { vector, index } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("dynamic vector extract has no result"))?;
                let ty = self.type_id(&function.values[result.0 as usize])?;
                let vector = self.operand(vector, values)?;
                let index = self.operand(index, values)?;
                self.builder
                    .vector_extract_dynamic(ty, result_id, vector, index)
                    .map_err(build_error)?;
            }
            InstructionKind::VectorInsertDynamic {
                vector,
                object,
                index,
            } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("dynamic vector insert has no result"))?;
                let ty = self.type_id(&function.values[result.0 as usize])?;
                let vector = self.operand(vector, values)?;
                let object = self.operand(object, values)?;
                let index = self.operand(index, values)?;
                self.builder
                    .vector_insert_dynamic(ty, result_id, vector, object, index)
                    .map_err(build_error)?;
            }
            InstructionKind::VectorShuffle {
                first,
                second,
                components,
            } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("vector shuffle has no result"))?;
                let ty = self.type_id(&function.values[result.0 as usize])?;
                let first = self.operand(first, values)?;
                let second = self.operand(second, values)?;
                self.builder
                    .vector_shuffle(ty, result_id, first, second, components.iter().copied())
                    .map_err(build_error)?;
            }
            InstructionKind::VectorSplat { value, lanes } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("vector splat has no result"))?;
                let ty = self.type_id(&function.values[result.0 as usize])?;
                let value = self.operand(value, values)?;
                self.builder
                    .composite_construct(
                        ty,
                        result_id,
                        std::iter::repeat_n(value, usize::from(*lanes)),
                    )
                    .map_err(build_error)?;
            }
            InstructionKind::All { vector } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("all has no result"))?;
                let ty = self.type_id(&function.values[result.0 as usize])?;
                let vector = self.operand(vector, values)?;
                self.builder
                    .all(ty, result_id, vector)
                    .map_err(build_error)?;
            }
            InstructionKind::Any { vector } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("any has no result"))?;
                let ty = self.type_id(&function.values[result.0 as usize])?;
                let vector = self.operand(vector, values)?;
                self.builder
                    .any(ty, result_id, vector)
                    .map_err(build_error)?;
            }
            InstructionKind::Select {
                condition,
                on_true,
                on_false,
            } => {
                let result = instruction
                    .result
                    .ok_or_else(|| emission("select has no result"))?;
                let ty = self.value_type_id(
                    function,
                    result,
                    [on_true, on_false].into_iter(),
                    "select",
                )?;
                let condition = self.operand(condition, values)?;
                let on_true = self.operand(on_true, values)?;
                let on_false = self.operand(on_false, values)?;
                self.builder
                    .select(ty, result_id, condition, on_true, on_false)
                    .map_err(build_error)?;
            }
            _ => unreachable!("not a composite instruction"),
        }
        Ok(())
    }

    /// The member of `composite` at `path`, of type `member`.
    ///
    /// An array is taken out by element: a structure that a buffer also holds
    /// has C arrays in SPIRV-Cross's Metal, which do not convert to the array
    /// type it gives values.
    fn extract(
        &mut self,
        member: &Type,
        result_id: Option<u32>,
        composite: u32,
        path: &mut Vec<u32>,
    ) -> Result<u32, TranslateError> {
        let ty = self.type_id(member)?;
        let Type::Array { element, count } = member else {
            return self
                .builder
                .composite_extract(ty, result_id, composite, path.iter().copied())
                .map_err(build_error);
        };
        let mut elements = Vec::with_capacity(*count as usize);
        for position in 0..*count {
            path.push(position);
            elements.push(self.extract(element, None, composite, path)?);
            path.pop();
        }
        self.builder
            .composite_construct(ty, result_id, elements)
            .map_err(build_error)
    }

    /// A copy of `composite` with `object` for its member `index`, as one
    /// construction of all of them.
    fn rebuild(
        &mut self,
        ty: u32,
        result_id: Option<u32>,
        composite: u32,
        object: u32,
        index: u32,
        members: &[Type],
    ) -> Result<(), TranslateError> {
        let members = (0..)
            .zip(members)
            .map(|(position, member)| {
                if position == index {
                    return Ok(object);
                }
                self.extract(member, None, composite, &mut vec![position])
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.builder
            .composite_construct(ty, result_id, members)
            .map_err(build_error)?;
        Ok(())
    }
}

/// The member types of `aggregate`, if its member `index` is an array.
///
/// SPIRV-Cross, which MoltenVK compiles shaders with, writes the insertion of
/// one as a C array assignment, which is no Metal. It constructs around an
/// array element by element.
fn members_around_an_array(aggregate: &Type, index: u32) -> Option<Vec<Type>> {
    let members: Vec<Type> = match aggregate {
        Type::Struct(structure) => structure.fields.iter().map(|f| f.ty.clone()).collect(),
        Type::Array { element, count } if matches!(**element, Type::Array { .. }) => {
            vec![(**element).clone(); *count as usize]
        }
        _ => return None,
    };
    matches!(members.get(index as usize)?, Type::Array { .. }).then_some(members)
}
