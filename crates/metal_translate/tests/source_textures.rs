use metal_translate::{TargetProfile, translate_msl};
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
