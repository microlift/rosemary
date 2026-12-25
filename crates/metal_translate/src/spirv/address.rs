//! Index memory with 32-bit integers on targets without `shaderInt64`.
//!
//! LLVM writes the indices of a pointer as `i64`, so nearly every shader holds
//! one, though SPIR-V takes an index of any width. A 64-bit integer used for
//! anything else is kept, and still needs the capability.
//!
//! FIXME (ACCURACY): SPIR-V reads an index as signed, so a zero-extended index
//! of 2^31 or more changes.

use super::*;
use crate::ir::Instruction;
use crate::passes::{Pass, PassPipeline};

/// The module with its 64-bit indices narrowed, or `None` if `target` needs no
/// change or there is none to make.
pub(super) fn narrow(
    module: &Module,
    target: &TargetProfile,
) -> Result<Option<Module>, TranslateError> {
    if target.shader_int64 {
        return Ok(None);
    }
    let mut module = module.clone();
    let mut changed = false;
    for function in &mut module.functions {
        changed |= narrow_function(function);
    }
    if !changed {
        return Ok(None);
    }
    // The 64-bit values nothing uses any more would still need `Int64`.
    PassPipeline::new([Pass::EliminateDeadCode]).run(&mut module)?;
    Ok(Some(module))
}

fn narrow_function(function: &mut Function) -> bool {
    let narrowed = narrowed_values(function);
    let mut changed = false;
    for instruction in function.blocks.iter_mut().flat_map(|b| &mut b.instructions) {
        let indices = match &mut instruction.kind {
            InstructionKind::BufferAddress { indices, .. } => indices.as_mut_slice(),
            InstructionKind::ElementAddress { index, .. } => std::slice::from_mut(index),
            _ => continue,
        };
        for index in indices {
            if let Some(operand) = narrow_operand(index, &narrowed) {
                *index = operand;
                changed = true;
            }
        }
    }
    changed
}

/// The 32-bit operand equal to each 64-bit value which has one. A choice
/// between two such values is made again in 32 bits.
fn narrowed_values(function: &mut Function) -> HashMap<ValueId, Operand> {
    let mut narrowed = HashMap::new();
    for block in 0..function.blocks.len() {
        let mut instructions = Vec::new();
        for instruction in std::mem::take(&mut function.blocks[block].instructions) {
            let mut select = None;
            match (instruction.result, &instruction.kind) {
                (
                    Some(result),
                    InstructionKind::Convert {
                        op: ConvertOp::ZeroExtend | ConvertOp::SignExtend,
                        value,
                    },
                ) if operand_type(function, value) == Some(Type::u32()) => {
                    narrowed.insert(result, value.clone());
                }
                (
                    Some(result),
                    InstructionKind::Select {
                        condition,
                        on_true,
                        on_false,
                    },
                ) => {
                    if let Some(on_true) = narrow_operand(on_true, &narrowed)
                        && let Some(on_false) = narrow_operand(on_false, &narrowed)
                    {
                        let value = ValueId(function.values.len() as u32);
                        function.values.push(Type::u32());
                        narrowed.insert(result, Operand::Value(value));
                        select = Some(Instruction {
                            result: Some(value),
                            kind: InstructionKind::Select {
                                condition: condition.clone(),
                                on_true,
                                on_false,
                            },
                        });
                    }
                }
                _ => {}
            }
            instructions.push(instruction);
            instructions.extend(select);
        }
        function.blocks[block].instructions = instructions;
    }
    narrowed
}

fn narrow_operand(operand: &Operand, narrowed: &HashMap<ValueId, Operand>) -> Option<Operand> {
    match operand {
        Operand::Value(value) => narrowed.get(value).cloned(),
        Operand::Integer {
            ty: Type::Int { bits: 64, .. },
            value,
        } => i32::try_from(*value as i64)
            .ok()
            .map(|value| Operand::Integer {
                ty: Type::u32(),
                value: u64::from(value as u32),
            }),
        _ => None,
    }
}
