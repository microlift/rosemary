use cranelift_codegen::ir::{Endianness, Function};
use microlift::arch::aarch64::Aarch64;
use microlift::core::{LifterConfig, alias::GUEST_MEMORY_ID, lift_to_function};

fn access_endianness(function: &Function, region_id: u32) -> Vec<Endianness> {
    function.layout.blocks().flat_map(|block| function.layout.block_insts(block))
        .filter_map(|inst| {
            let flags = function.dfg.insts[inst].memflags_data(&function.dfg)?;
            let region = &function.dfg.alias_regions[flags.alias_region()?];
            (region.user_id == region_id).then(|| flags.endianness(Endianness::Big))
        })
        .collect()
}

#[test]
fn guest_loads_and_stores_keep_guest_byte_order_on_a_big_endian_target() {
    let bytes: Vec<_> = [0xf940_0020u32, 0xf900_0420, 0xd65f_03c0]
        .into_iter().flat_map(u32::to_le_bytes).collect();
    let func = lift_to_function::<Aarch64>(&bytes, 0x1000, LifterConfig::default()).unwrap();
    assert_eq!(access_endianness(&func, GUEST_MEMORY_ID), [Endianness::Little; 2]);
}

#[test]
fn crc32c_reads_its_serialized_table_in_little_endian_order() {
    use microlift::arch::x86_64::X86_64;
    use microlift::core::{alias::CONST_DATA_ID, lift_to_code};

    let bytes = [0xf2, 0x0f, 0x38, 0xf0, 0xc1, 0xc3]; // crc32 eax, cl
    for outline_helpers in [false, true] {
        let config = LifterConfig { outline_helpers, ..Default::default() };
        let code = lift_to_code::<X86_64>(&bytes, 0x1000, config).unwrap();
        let func = if outline_helpers { &code.helpers[0].func } else { &code.func };
        assert_eq!(access_endianness(func, CONST_DATA_ID), [Endianness::Little]);
    }
}
