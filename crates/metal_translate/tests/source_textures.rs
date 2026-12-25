use metal_translate::ir::{Builtin, StageBinding};
use metal_translate::{TargetProfile, emit_spirv, parse_msl, translate_msl};
use rspirv::spirv::Op;

fn instructions(words: &[u32]) -> Vec<rspirv::dr::Instruction> {
    let module = rspirv::dr::load_words(words).unwrap();
    module.all_inst_iter().cloned().collect()
}

fn count(instructions: &[rspirv::dr::Instruction], op: Op) -> usize {
    instructions
        .iter()
        .filter(|instruction| instruction.class.opcode == op)
        .count()
}

#[test]
fn an_implicit_level_outside_a_fragment_function_is_the_base_level() {
    let source = "#include <metal_stdlib>\n\
        using namespace metal;\n\
        kernel void lookup(texture2d<float> source [[texture(0)]],\n\
                           sampler linear [[sampler(0)]],\n\
                           device float4 *out [[buffer(0)]],\n\
                           uint id [[thread_position_in_grid]]) {\n\
            out[id] = source.sample(linear, float2(0.5));\n\
        }\n";
    let library = translate_msl(source, &TargetProfile::vulkan_1_3()).unwrap();
    let instructions = instructions(&library.entries[0].words);
    assert_eq!(count(&instructions, Op::ImageSampleImplicitLod), 0);
    assert_eq!(count(&instructions, Op::ImageSampleExplicitLod), 1);
}

/// Vulkan declares `SampleMask` as an array, where Metal's is one word.
#[test]
fn a_sample_mask_output_is_an_array_of_words() {
    let mut module = parse_msl("fragment uint mask() { return 5u; }").unwrap();
    module.entries[0].outputs[0].binding = StageBinding::Builtin(Builtin::SampleMask);
    let library = emit_spirv(&module, &TargetProfile::vulkan_1_3()).unwrap();
    let instructions = instructions(&library.entries[0].words);
    let find = |id| {
        instructions
            .iter()
            .find(|instruction| instruction.result_id == Some(id))
            .unwrap()
    };
    let variable = instructions
        .iter()
        .find(|instruction| instruction.class.opcode == Op::Variable)
        .unwrap();
    let pointer = find(variable.result_type.unwrap());
    let pointee = find(pointer.operands[1].unwrap_id_ref());
    assert_eq!(pointee.class.opcode, Op::TypeArray);
}
