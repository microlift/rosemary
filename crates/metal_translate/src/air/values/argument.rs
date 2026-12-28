//! AIR spells an indirect resource as a load through a constant GEP.
//! Replace that load with a descriptor parameter, retaining the original
//! field numbers for ordinary data addressed through the same structure.
use super::*;
use crate::air::metadata::MetadataResource;
use crate::ir::{
    ARGUMENT_HANDLE_SIZE, ARGUMENT_POINTER_SIZE, ArgumentBuffer, ArgumentMember, StructField,
    StructType,
};

#[derive(Default)]
pub(in crate::air) struct Arguments {
    pub(super) parents: HashMap<u32, Type>,
    pub(in crate::air) resources: Vec<Resource>,
    pub(in crate::air) buffers: Vec<ArgumentBuffer>,
    fields: HashMap<(u32, u32), (u32, u32)>,
}

impl Arguments {
    pub(in crate::air) fn new(
        interface: &[MetadataResource],
        params: &[usize],
        types: &[DecodedType],
        first: usize,
    ) -> Result<Self, TranslateError> {
        let mut result = Self::default();
        for parent in interface
            .iter()
            .filter(|r| r.kind == ResourceKind::ArgumentBuffer)
        {
            let Some(DecodedType::Pointer {
                pointee,
                address_space,
            }) = params
                .get(parent.argument as usize)
                .and_then(|&i| types.get(i))
            else {
                return Err(semantic("AIR argument buffer requires a pointer"));
            };
            let DecodedType::Struct { fields, .. } = &types[*pointee] else {
                return Err(semantic("AIR argument buffer requires a structure"));
            };
            if fields.len() != parent.fields.len() || fields.is_empty() || parent.count != 1 {
                return Err(semantic(
                    "AIR argument buffer fields do not match its metadata",
                ));
            }
            let mut data = StructType {
                fields: Vec::new(),
                size: 0,
                alignment: 1,
                packed: false,
            };
            let mut members = Vec::new();
            for (i, (&field, info)) in fields.iter().zip(&parent.fields).enumerate() {
                let (ty, size, alignment) = if let Some(member) = &info.resource {
                    let count = info.count;
                    if count == 0 || count > crate::ir::BINDINGS_PER_STAGE {
                        return Err(semantic("unsupported AIR argument buffer array length"));
                    }
                    let mut element = field;
                    // Metal wraps textures and samplers in single-field structs.
                    let mut array = None;
                    for _ in 0..types.len() {
                        match &types[element] {
                            DecodedType::Struct { fields, .. } if fields.len() == 1 => {
                                element = fields[0]
                            }
                            DecodedType::Array {
                                element: inner,
                                count,
                            } => {
                                if array.replace(*count).is_some() {
                                    return Err(semantic("nested AIR resource arrays"));
                                }
                                element = *inner
                            }
                            _ => break,
                        }
                    }
                    if count != array.unwrap_or(1)
                        || !matches!(types[element], DecodedType::Pointer { .. })
                    {
                        return Err(semantic("unsupported AIR argument resource representation"));
                    }
                    let ty = match &member.ty {
                        Some(ty) => ty.clone(),
                        None => ir_type(element, types)?,
                    };
                    let stride = if member.kind == ResourceKind::Buffer {
                        ARGUMENT_POINTER_SIZE
                    } else {
                        ARGUMENT_HANDLE_SIZE
                    };
                    let base = types::align(data.size, ARGUMENT_HANDLE_SIZE)?;
                    result.fields.insert(
                        (parent.argument, i as u32),
                        ((first + result.resources.len()) as u32, count),
                    );
                    for n in 0..count {
                        result.resources.push(Resource {
                            gate: parent.gate,
                            argument: (first + result.resources.len()) as u32,
                            kind: member.kind,
                            index: parent.index,
                            count: 1,
                            access: member.access,
                            ty: ty.clone(),
                            name: member.name.clone(),
                            inline_sampler: None,
                            argument_offset: Some(
                                base.checked_add(n * stride)
                                    .ok_or_else(|| semantic("AIR argument offset overflow"))?,
                            ),
                        });
                    }
                    // A gap in the storage structure; handles are never read
                    // from this binding by the shader.
                    (Type::u32(), stride * count, ARGUMENT_HANDLE_SIZE)
                } else {
                    let ty = ir_type(field, types)?;
                    let (size, align) = layout(&ty)?;
                    (ty, size, align)
                };
                let offset = types::align(data.size, alignment)?;
                data.alignment = data.alignment.max(alignment);
                data.size = offset
                    .checked_add(size)
                    .ok_or_else(|| semantic("AIR argument layout overflow"))?;
                if info.count == 0 {
                    return Err(semantic("empty AIR argument buffer member"));
                }
                members.push(ArgumentMember {
                    id: info.id,
                    count: info.count,
                    resource: info.resource.as_ref().map(|resource| resource.kind),
                    offset,
                    stride: size / info.count,
                });
                data.fields.push(StructField {
                    name: None,
                    ty,
                    offset,
                });
            }
            data.size = types::align(data.size, data.alignment)?;
            result.buffers.push(ArgumentBuffer {
                index: parent.index,
                size: data.size,
                alignment: data.alignment,
                members,
            });
            result.parents.insert(
                parent.argument,
                Type::Pointer {
                    space: address_space_of(*address_space)?,
                    pointee: Box::new(Type::Struct(data)),
                },
            );
        }
        Ok(result)
    }

    pub(super) fn member(
        &self,
        root: u32,
        indices: &[Operand],
    ) -> Result<Option<u32>, TranslateError> {
        if !self.parents.contains_key(&root) {
            return Ok(None);
        }
        let [
            Operand::Integer { value: 0, .. },
            Operand::Integer { value: field, .. },
            rest @ ..,
        ] = indices
        else {
            return Err(semantic("dynamic AIR argument buffer addressing"));
        };
        let Some(&(base, count)) = self.fields.get(&(root, *field as u32)) else {
            return Ok(None);
        };
        let mut index = 0;
        for operand in rest {
            let Operand::Integer { value, .. } = operand else {
                return Err(semantic("dynamic AIR resource array index"));
            };
            if *value != 0 {
                if index != 0 || *value >= u64::from(count) {
                    return Err(semantic("invalid AIR argument array index"));
                }
                index = *value as u32;
            }
        }
        Ok(Some(base + index))
    }
}
