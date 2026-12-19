use microlift::arch::aarch64::decode::{decode_one, decode_region, instr_next_ip};
use microlift::arch::aarch64::{Aarch64, context::Aarch64RegisterContext};
use microlift::backend::CraneliftBackend;
use microlift::core::{LifterConfig, lift_to_function};

fn valid(word: u32) -> bool {
    decode_one(&word.to_le_bytes(), 0x1000).unwrap().valid
}

#[test]
fn logical_immediate_rejects_reserved_element_masks() {
    for (bad, good) in [
        (0x9240_fc20, 0x9240_f820), // 64-bit element of all ones
        (0x3200_f820, 0x3200_f020), // zero-length element
        (0x3240_0020, 0x3200_0020), // 64-bit element in W form
        (0x1200_bc20, 0x1200_b820), // 16-bit element of all ones
    ] {
        assert!(valid(good), "{good:#x}");
        assert!(!valid(bad), "{bad:#x}");
    }
}

#[test]
fn reserved_register_processing_selector_does_not_alias_scalar_ops() {
    for good in [0x9a80_0020, 0x9ac2_0820, 0x5ac0_1020, 0x9a02_0020] {
        assert!(valid(good));
        assert!(!valid(good | 1 << 21));
    }
}

#[test]
fn structure_loads_and_stores_validate_their_fixed_opcode_bits() {
    for good in [0x0c40_7020, 0x4cdf_7020, 0x0d40_4020, 0x0d60_4020] {
        assert!(valid(good));
        assert!(!valid(good | 1 << 31));
    }
    assert!(!valid(0x0c60_7020)); // reserved bit in an LD1 multiple structure
}

#[test]
fn interleaved_multiple_structures_require_more_than_one_doubleword_lane() {
    for op in [0x0c40_8c20, 0x0c00_4c20, 0x0cdf_0c20] {
        assert!(!valid(op));
        assert!(valid(op | 1 << 30)); // 2D
    }
    assert!(valid(0x0c40_7c20)); // LD1 permits 1D
    assert!(valid(0x0d60_c020)); // LD2R uses another arrangement
}

#[test]
fn pac_lr_immediates_measure_backwards_from_the_instruction() {
    use yaxpeax_arm::armv8::a64::Operand;
    for base in [0xf380_001f, 0xf3a0_001f, 0x5500_001f, 0x5520_001f] {
        for imm in [0u32, 1, 0xffff] {
            let word = base | (imm << 5);
            let inst = decode_one(&word.to_le_bytes(), 0x1000).unwrap();
            assert!(inst.valid);
            assert_eq!(
                inst.inst.operands[0],
                Operand::PCOffset(-4 * i64::from(imm))
            );
        }
        assert!(!valid(base - 1));
    }
}

#[test]
fn indexed_fp16_widening_multiplies_decode_the_source_half() {
    use yaxpeax_arm::armv8::a64::{Opcode, Operand, SIMDSizeCode::*};
    assert!(!valid(0x2fd7_80cc)); // reserved size in the indexed high-half encoding
    for (word, op, width) in [
        (0x4fa1_03edu32, Opcode::FMLAL, D),
        (0x0fa4_43b5, Opcode::FMLSL, S),
        (0x2f97_80cc, Opcode::FMLAL2, S),
        (0x6f83_c948, Opcode::FMLSL2, D),
    ] {
        let inst = decode_one(&word.to_le_bytes(), 0x1000).unwrap().inst;
        assert_eq!(inst.opcode, op);
        assert!(matches!(inst.operands[1], Operand::SIMDRegisterElements(w, _, H) if w == width));
        assert!(matches!(
            inst.operands[2],
            Operand::SIMDRegisterElementsLane(Q, _, H, _)
        ));
    }
}

#[test]
fn fixed_point_gpr_conversions_validate_scale_and_rounding() {
    for (bad, good) in [
        (0x1e18_7c20, 0x1e18_8020), // FCVTZS W: 33 versus 32 fractional bits
        (0x1e02_7c20, 0x1e02_8020), // SCVTF W: 33 versus 32 fractional bits
        (0x9e10_8020, 0x9e18_8020), // FCVTZS X: invalid rounding mode
        (0x9e0a_8020, 0x9e02_8020), // SCVTF X: invalid rounding mode
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn scalar_float_compares_reject_reserved_opcode_bits() {
    for (bad, good) in [
        (0x1e21_2021, 0x1e21_2020), // FCMP S1, S1
        (0x1e60_202c, 0x1e60_2028), // FCMP D1, #0.0
        (0x1e60_2032, 0x1e60_2030), // FCMPE D1, D0
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn simd_copy_requires_its_fixed_selector_and_a_vector_destination_for_dup() {
    for (bad, good) in [
        (0x0e9f_0468, 0x0e1f_0468), // DUP from byte lane 15
        (0x6e8d_0d23, 0x6e0d_0d23), // INS a byte lane
        (0x0e18_0420, 0x4e18_0420), // DUP has a 2D encoding, but no 1D encoding
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn high_simd_source_lanes_fit_the_decoded_register() {
    use yaxpeax_arm::armv8::a64::{Operand, SIMDSizeCode::*};
    for (word, slot, element, lane) in [
        (0x0e1f_0468u32, 1, B, 15), // dup v8.8b, v3.b[15]
        (0x0f72_8820, 2, H, 7),     // mul v0.4h, v1.4h, v2.h[7]
    ] {
        let inst = decode_one(&word.to_le_bytes(), 0).unwrap();
        assert!(inst.valid);
        assert!(matches!(inst.inst.operands[slot],
            Operand::SIMDRegisterElementsLane(Q, _, e, l) if e == element && l == lane));
    }
}

#[test]
fn simd_modified_immediates_only_use_o2_for_half_precision_fmov() {
    for (bad, good) in [
        (0x4f00_1c20, 0x4f00_1420), // ORR
        (0x0f00_ec20, 0x0f00_e420), // MOVI
        (0x6f00_fc20, 0x4f00_fc20), // only FMOV (half) accepts o2
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn vector_dot_products_require_byte_inputs_and_word_accumulators() {
    for (bad, good) in [
        (0x0e05_96f1, 0x0e85_96f1), // SDOT
        (0x2e43_969e, 0x2e83_969e), // UDOT
        (0x4ec5_96f1, 0x4e85_96f1), // SDOT, four accumulators
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn long_shifts_require_a_source_that_can_be_widened() {
    for (bad, good) in [
        (0x4f40_a420, 0x4f20_a420), // SSHLL2
        (0x6f61_a5df, 0x6f21_a5df), // USHLL2
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn nonsaturating_scalar_simd_integer_ops_require_doublewords() {
    for (bad, good) in [
        (0x5e62_8c20, 0x5ee2_8c20), // CMTST
        (0x7e36_8d38, 0x7ef6_8d38), // CMEQ
        (0x5e32_4446, 0x5ef2_4446), // SSHL
        (0x5e60_b9bb, 0x5ee0_b9bb), // ABS
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn vector_double_arithmetic_needs_two_lanes() {
    for (bad, good) in [
        (0x0e7e_d55d, 0x4e7e_d55d), // FADD
        (0x2e76_ffd0, 0x6e76_ffd0), // FDIV
        (0x0ee1_bd81, 0x4ee1_bd81), // ADDP
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn four_register_crypto_ops_reject_an_unallocated_opcode_bit() {
    for (bad, good) in [
        (0xce16_8bbc, 0xce16_0bbc), // EOR3
        (0xce3b_a896, 0xce3b_2896), // BCAX
        (0xce51_f606, 0xce51_7606), // SM3SS1
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn doubling_multiply_high_requires_halfword_or_word_elements() {
    for (bad, good) in [
        (0x2e3a_b7ed, 0x2e7a_b7ed), // SQRDMULH, byte
        (0x6efa_b7ed, 0x6eba_b7ed), // SQRDMULH, doubleword
        (0x5fd8_c053, 0x5f98_c053), // indexed scalar SQDMULH
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn complex_vector_arithmetic_rejects_the_reserved_size() {
    for (bad, good) in [
        (0x6e15_e526, 0x6e55_e526), // FCADD, half precision
        (0x6e15_cc20, 0x6ed5_cc20), // FCMLA, double precision
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn vector_fp16_widening_ops_deliver_the_correct_opcode_and_registers() {
    use yaxpeax_arm::armv8::a64::{Opcode, Operand, SIMDSizeCode::*};
    for (word, op) in [
        (0x0e33_ec41u32, Opcode::FMLAL),
        (0x2e33_cc41, Opcode::FMLAL2),
        (0x0eb3_ec41, Opcode::FMLSL),
        (0x2eb3_cc41, Opcode::FMLSL2),
    ] {
        for (q, dst, src) in [(0, D, S), (1 << 30, Q, D)] {
            let i = decode_one(&(word | q).to_le_bytes(), 0).unwrap();
            assert!(i.valid);
            assert_eq!(i.inst.opcode, op);
            assert_eq!(
                i.inst.operands,
                [
                    Operand::SIMDRegisterElements(dst, 1, S),
                    Operand::SIMDRegisterElements(src, 2, H),
                    Operand::SIMDRegisterElements(src, 19, H),
                    Operand::Nothing,
                ]
            );
        }
    }
}

#[test]
fn register_offsets_require_word_or_doubleword_extensions() {
    for (bad, good) in [
        (0xfc66_ab8b, 0xfc66_eb8b), // ldr d11, [x28, x6, sxtx]
        (0x3cb0_2935, 0x3cb0_6935), // str q21, [x9, x16]
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn sha512_and_sm_hash_ops_match_their_fixed_encoding_fields() {
    for (bad, good) in [
        (0xce69_02b3, 0xce69_82b3), // sha512h q19, q21, v9.2d
        (0xce60_d802, 0xce60_c802), // sm4ekey v2.4s, v0.4s, v0.4s
        (0xceb5_a020, 0xcec0_8020), // sha512su0 v0.2d, v1.2d
        (0xcec1_8420, 0xcec0_8420), // sm4e v0.4s, v1.4s
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn pmul_accepts_only_byte_elements() {
    for (bad, good) in [
        (0x2e62_9c20, 0x2e22_9c20), // pmul v0.8b, v1.8b, v2.8b
        (0x6ea2_9c20, 0x6e22_9c20), // pmul v0.16b, v1.16b, v2.16b
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn round_to_odd_narrows_doubles_to_singles() {
    for (bad, good) in [
        (0x2e21_69af, 0x2e61_69af), // fcvtxn v15.2s, v13.2d
        (0x6e21_6ba9, 0x6e61_6ba9), // fcvtxn2 v9.4s, v29.2d
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn fixed_width_scalar_rounding_requires_single_or_double_precision() {
    for (bad, good) in [
        (0x1ee8_41b7, 0x1e68_41b7), // frint32z d23, d13
        (0x1ee9_c120, 0x1e69_c120), // frint64x d0, d9
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn doubling_long_multiplies_accept_halfword_or_word_inputs() {
    for (bad, good) in [
        (0x0e31_9260, 0x0e71_9260), // sqdmlal v0.4s, v19.4h, v17.4h
        (0x4e23_d2f9, 0x4ea3_d2f9), // sqdmull2 v25.2d, v23.4s, v3.4s
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn floating_reductions_check_the_precision_selector() {
    for (bad, good) in [
        (0x0ef0_c873, 0x0eb0_c873), // fminnmv h19, v3.4h
        (0x4ef0_f820, 0x4eb0_f820), // fminv h0, v1.8h
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn integer_reciprocal_estimates_are_word_vectors() {
    for (bad, good) in [
        (0x4ee1_c828, 0x4ea1_c828), // urecpe v8.4s, v1.4s
        (0x6ee1_c828, 0x6ea1_c828), // ursqrte v8.4s, v1.4s
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn indexed_complex_multiply_selects_a_complete_pair() {
    let (bad, good) = (0x2f6f_1b95, 0x2f6f_1395); // fcmla v21.4h, v28.4h, v15.h[1], #0
    assert!(valid(good), "{good:#010x}");
    assert!(!valid(bad), "{bad:#010x}");
}

#[test]
fn integer_vector_arithmetic_enforces_per_opcode_element_widths() {
    for (bad, good) in [
        (0x6eec_6677, 0x6eac_6677), // umax v23.4s, v19.4s, v12.4s
        (0x0ee9_7e3b, 0x0ea9_7e3b), // saba v27.2s, v17.2s, v9.2s
        (0x0ef9_0f83, 0x4ef9_0f83), // sqadd v3.2d, v28.2d, v25.2d
        (0x0ee0_9d81, 0x0ea0_9d81), // mul v1.2s, v12.2s, v0.2s
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn reverse_vector_elements_are_smaller_than_the_reversal_group() {
    let (bad, good) = (0x6ea0_0bab, 0x6e60_0bab); // rev32 v11.8h, v29.8h
    assert!(valid(good), "{good:#010x}");
    assert!(!valid(bad), "{bad:#010x}");
}

#[test]
fn lane_inserts_require_a_full_destination_register() {
    for (bad, good) in [
        (0x0e02_1c30, 0x4e02_1c30), // mov v16.h[0], w1
        (0x0e05_1d25, 0x4e05_1d25), // mov v5.b[2], w9
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn indexed_scalar_sqrdmlsh_requires_the_unsigned_encoding_selector() {
    let (bad, good) = (0x5f40_f205, 0x7f40_f205); // sqrdmlsh h5, h16, v0.h[0]
    assert!(valid(good), "{good:#010x}");
    assert!(!valid(bad), "{bad:#010x}");
}

#[test]
fn scalar_pairwise_half_reductions_reject_reserved_size() {
    for (bad, good) in [
        (0x5e70_f9b2, 0x5e30_f9b2), // fmaxp h18, v13.2h
        (0x5e70_d820, 0x5e30_d820), // faddp h0, v1.2h
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn scalar_bfcvt_converts_single_to_bfloat16() {
    use yaxpeax_arm::armv8::a64::{
        Opcode,
        Operand::SIMDRegister,
        SIMDSizeCode::{H, S},
    };
    let inst = decode_one(&0x1e63_4056u32.to_le_bytes(), 0).unwrap();
    assert!(inst.valid);
    assert_eq!(inst.inst.opcode, Opcode::BFCVT);
    assert_eq!(
        inst.inst.operands[..2],
        [SIMDRegister(H, 22), SIMDRegister(S, 2)]
    );
    assert!(!valid(0x1ee3_4056));
}

#[test]
fn vector_exact_integer_rounding_keeps_arrangement_and_precision() {
    use yaxpeax_arm::armv8::a64::{
        Opcode,
        Operand::SIMDRegisterElements,
        SIMDSizeCode::{D, Q, S},
    };
    for (bits, width, element) in [(0, D, S), (1 << 30, Q, S), (0x4040_0000, Q, D)] {
        for (op, opcode) in [(0, Opcode::FRINT32X), (1 << 12, Opcode::FRINT64X)] {
            let word = 0x2e21_e981u32 | bits | op;
            let inst = decode_one(&word.to_le_bytes(), 0).unwrap();
            assert!(inst.valid);
            assert_eq!(inst.inst.opcode, opcode);
            assert_eq!(
                inst.inst.operands[..2],
                [
                    SIMDRegisterElements(width, 1, element),
                    SIMDRegisterElements(width, 12, element),
                ]
            );
        }
    }
    assert!(!valid(0x2e61_e981)); // .1d is unavailable
}

#[test]
fn floating_unary_and_zero_comparisons_check_the_opcode_selector() {
    for (bad, good) in [
        (0x4e20_f82a, 0x4ea0_f82a), // fabs v10.4s, v1.4s
        (0x4e60_c841, 0x4ee0_c841), // fcmgt v1.2d, v2.2d, #0.0
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn speculation_barrier_uses_the_zero_crm_selector() {
    for (bad, good) in [
        (0xd503_31ff, 0xd503_30ff), // sb
        (0xd503_3fff, 0xd503_30ff), // sb
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn system_register_writes_preserve_high_gprs_and_xzr() {
    use yaxpeax_arm::armv8::a64::{Operand, SizeCode};
    for rt in 0..32 {
        let word = 0xd51b_d040u32 | rt; // msr tpidr_el0, Xt
        let inst = decode_one(&word.to_le_bytes(), 0).unwrap();
        assert!(inst.valid);
        assert_eq!(
            inst.inst.operands[1],
            Operand::Register(SizeCode::X, rt as u16)
        );
    }
}

#[test]
fn ordered_scalar_transfers_require_the_fixed_register_fields() {
    for (bad, good) in [
        (0xc89e_fc20, 0xc89f_fc20), // stlr x0, [x1]
        (0x08df_f820, 0x08df_fc20), // ldarb w0, [x1]
        (0xc89e_7c20, 0xc89f_7c20), // stllr x0, [x1]
        (0x48df_7820, 0x48df_7c20), // ldlarh w0, [x1]
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn single_exclusive_loads_require_fixed_status_and_pair_registers() {
    for (bad, good) in [
        (0xc85e_7c20, 0xc85f_7c20), // ldxr x0, [x1]
        (0x085f_f820, 0x085f_fc20), // ldaxrb w0, [x1]
        (0x485f_7820, 0x485f_7c20), // ldxrh w0, [x1]
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn rcpc_loads_require_the_fixed_source_field() {
    for (bad, good) in [
        (0xf8be_c020, 0xf8bf_c020), // ldapr x0, [x1]
        (0x38be_c020, 0x38bf_c020), // ldaprb w0, [x1]
        (0x78be_c020, 0x78bf_c020), // ldaprh w0, [x1]
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn indexed_single_precision_fcmla_reserves_the_low_selector() {
    for (bad, good) in [
        (0x6fa0_182a, 0x6f80_182a), // fcmla v10.4s, v1.4s, v0.s[1], #0
        (0x6fa0_71d9, 0x6f80_71d9), // fcmla v25.4s, v14.4s, v0.s[0], #270
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn flag_conversion_aliases_have_no_immediate_operand() {
    for (bad, good) in [
        (0xd500_413f, 0xd500_403f), // xaflag
        (0xd500_415f, 0xd500_405f), // axflag
    ] {
        assert!(valid(good), "{good:#010x}");
        assert!(!valid(bad), "{bad:#010x}");
    }
}

#[test]
fn decode_across_the_last_aligned_address() {
    let bytes = [0x1f, 0x20, 0x03, 0xd5].repeat(2); // two NOPs
    let instructions = decode_region(&bytes, u64::MAX - 3);
    assert_eq!(instructions[0].ip, u64::MAX - 3);
    assert_eq!(instr_next_ip(&instructions[0]), 0);
    assert_eq!(instructions[1].ip, 0);
}

#[test]
fn exception_and_debug_returns_have_no_fallthrough() {
    use microlift::arch::ControlFlowKind;
    use microlift::arch::aarch64::decode::control_flow;
    for word in [0xd69f_03e0u32, 0xd69f_0bff, 0xd69f_0fff, 0xd6bf_03e0] {
        let inst = decode_one(&word.to_le_bytes(), 0x1000).unwrap();
        assert!(inst.valid);
        assert_eq!(control_flow(&inst).kind, ControlFlowKind::IndirectBranch);
    }
}

fn run(words: &[u32], mut ctx: Aarch64RegisterContext) -> Aarch64RegisterContext {
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    ctx.image_base = 0x1000;
    ctx.pc = 0x1000;
    let func = lift_to_function::<Aarch64>(&code, ctx.pc, LifterConfig::default()).unwrap();
    let mut backend = CraneliftBackend::new().unwrap();
    let ptr = backend.compile(func).unwrap();
    let execute: unsafe extern "C" fn(*mut Aarch64RegisterContext) =
        unsafe { std::mem::transmute(ptr) };
    unsafe { execute(&mut ctx) };
    ctx
}

#[test]
fn zero_register_branches_do_not_lift_unreachable_instructions() {
    let ret = 0xd65f_03c0;
    let unsupported = 0x4e20_8420; // add v0.16b, v1.16b, v0.16b
    for branch in [0xb400_005f, 0x3600_005f] {
        // cbz xzr, +8 / tbz wzr, #0, +8
        assert_eq!(run(&[branch, unsupported, ret], Default::default()).pc, 0);
    }
    for branch in [0x3500_005f, 0xb700_005f] {
        // cbnz wzr, +8 / tbnz xzr, #32, +8
        assert_eq!(run(&[branch, ret, unsupported], Default::default()).pc, 0);
    }
}

#[test]
fn register_branch_delivers_the_target_without_modifying_lr() {
    use microlift::context::ExitReason;
    use microlift::core::exit::TransferKind;
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 0x9870;
    ctx.x[30] = 42;
    let out = run(&[0xd61f_0000], ctx); // br x0
    assert_eq!((out.pc, out.x[30]), (0x9870, 42));
    assert_eq!(out.exit_reason, ExitReason::UnknownJump as u32);
    assert_eq!(out.exit_code, TransferKind::IndirectJump as u32);
}

#[test]
fn breakpoint_reports_the_instruction_and_comment() {
    let ctx = run(&[0xd280_0020, 0xd422_4680, 0xd280_0040], Default::default());
    assert_eq!(ctx.x[0], 1);
    assert_eq!(ctx.pc, 0x1004);
    assert_eq!(
        ctx.exit_reason,
        microlift::context::ExitReason::Breakpoint as u32
    );
    assert_eq!(ctx.exit_code, 0x1234);
}

#[test]
fn syscall_callback_receives_the_encoded_immediate() {
    unsafe extern "C" fn syscall(ctx: *mut Aarch64RegisterContext) {
        let ctx = unsafe { &mut *ctx };
        ctx.x[0] = u64::from(ctx.exit_code);
        ctx.x[1] = ctx.pc;
    }
    let mut ctx = Aarch64RegisterContext::default();
    ctx.callbacks.handle_syscall = syscall;
    let out = run(&[0xd403_5b61, 0xd65f_03c0], ctx); // svc #0x1adb
    assert_eq!((out.x[0], out.x[1]), (0x1adb, 0x1004));
}

#[test]
fn synchronous_debug_traps_terminate_static_control_flow() {
    use microlift::arch::{ControlFlowKind, aarch64::decode::control_flow};
    for word in [0xd420_0020u32, 0xd440_0040] {
        // brk #1, hlt #2
        let inst = decode_one(&word.to_le_bytes(), 0x1000).unwrap();
        assert!(inst.valid);
        assert_eq!(control_flow(&inst).kind, ControlFlowKind::Invalid);
    }
}

#[test]
fn bics_updates_destination_and_all_four_flags() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 0x8000_0007;
    ctx.x[1] = 3;
    ctx.c = 1;
    ctx.vf = 1;
    let out = run(&[0x6a21_0402, 0xd65f_03c0], ctx); // bics w2,w0,w1,lsl #1
    assert_eq!(out.x[2], 0x8000_0001);
    assert_eq!((out.n, out.z, out.c, out.vf), (1, 0, 0, 0));
}

#[test]
fn user_thread_pointer_is_readable_and_writable() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.tpidr_el0 = 0x1234;
    ctx.x[1] = 0x1234_5678_9abc_def0;
    let out = run(&[0xd53b_d040, 0xd51b_d041, 0xd53b_d042, 0xd65f_03c0], ctx);
    assert_eq!(
        (out.x[0], out.x[2], out.tpidr_el0),
        (0x1234, ctx.x[1], ctx.x[1])
    );
}

#[test]
fn direct_branch_with_link_calls_locally_and_exits_to_an_external_callee() {
    use microlift::core::exit::{ExitReason, TransferKind};
    // bl +8; brk #0; add x0,x0,#1; ret
    let out = run(
        &[0x9400_0002, 0xd420_0000, 0x9100_0400, 0xd65f_03c0],
        Default::default(),
    );
    assert_eq!((out.x[0], out.x[30], out.pc), (1, 0x1004, 0x1004));
    assert_eq!(out.exit_reason, ExitReason::Breakpoint as u32);
    let out = run(&[0x9400_0400], Default::default()); // bl +0x1000
    assert_eq!(
        (out.x[30], out.pc, out.imported_function_va),
        (0x1004, 0x2000, 0x2000)
    );
    assert_eq!(
        (out.exit_reason, out.exit_code),
        (
            ExitReason::UnknownJump as u32,
            TransferKind::DirectCall as u32
        )
    );
}

#[test]
fn nzcv_system_register_only_transfers_the_four_architectural_flag_bits() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.n = 1;
    ctx.c = 1;
    ctx.x[1] = 0xffff_ffff_5fff_ffff;
    let out = run(&[0xd53b_4200, 0xd51b_4201, 0xd53b_4202, 0xd65f_03c0], ctx);
    assert_eq!((out.x[0], out.x[2]), (0xa000_0000, 0x5000_0000));
    assert_eq!((out.n, out.z, out.c, out.vf), (0, 1, 0, 1));
}

#[test]
fn cfinv_inverts_only_carry() {
    for c in [0, 1] {
        let mut ctx = Aarch64RegisterContext::default();
        (ctx.n, ctx.z, ctx.c, ctx.vf) = (1, 0, c, 1);
        let out = run(&[0xd500_401f, 0xd65f_03c0], ctx);
        assert_eq!((out.n, out.z, out.c, out.vf), (1, 0, c ^ 1, 1));
    }
}

#[test]
fn unscaled_integer_memory_operands_use_signed_byte_offsets() {
    let mut bytes = [0u8; 12];
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 0x1122_3344_5566_7788;
    ctx.x[1] = bytes.as_mut_ptr() as u64 + 2;
    let out = run(&[0xf81f_f020, 0xf85f_f022, 0xd65f_03c0], ctx);
    assert_eq!(out.x[2], ctx.x[0]);
    assert_eq!(&bytes[1..9], &ctx.x[0].to_le_bytes());
    assert_eq!(out.x[1], ctx.x[1]);
}

#[test]
fn non_temporal_pairs_keep_the_scaled_displacement_and_order() {
    let mut words = [0u64; 4];
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 17;
    ctx.x[3] = 29;
    ctx.x[2] = words.as_mut_ptr() as u64;
    let out = run(&[0xa801_0c41, 0xa841_1444, 0xd65f_03c0], ctx);
    assert_eq!(words, [0, 0, 17, 29]);
    assert_eq!((out.x[4], out.x[5], out.x[2]), (17, 29, ctx.x[2]));
}

#[test]
fn narrow_unsigned_loads_use_memory_width_and_zero_extend() {
    let bytes = [0x01u8, 0xfe, 0, 0];
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = u64::MAX;
    ctx.x[1] = bytes.as_ptr() as u64;
    let out = run(&[0x3940_0420, 0x7840_2422, 0xd65f_03c0], ctx);
    assert_eq!((out.x[0], out.x[2], out.x[1]), (254, 0xfe01, ctx.x[1] + 2));
}

#[test]
fn narrow_stores_leave_adjacent_bytes_intact() {
    let mut bytes = [0x81u8; 5];
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 0x1234_56ab;
    ctx.x[2] = 0xaabb_ccdd;
    ctx.x[1] = bytes.as_mut_ptr() as u64 + 1;
    let out = run(&[0x7800_2422, 0x3900_0020, 0xd65f_03c0], ctx);
    assert_eq!(bytes, [0x81, 0xdd, 0xcc, 0xab, 0x81]);
    assert_eq!(out.x[1], ctx.x[1] + 2);
}

#[test]
fn signed_byte_halfword_and_word_loads_respect_x_and_w_destinations() {
    let bytes = [0x01u8, 0xfe, 0xff, 0x80];
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = bytes.as_ptr() as u64;
    let out = run(&[0x3980_0420, 0x78c0_0422, 0xb980_0023, 0xd65f_03c0], ctx);
    assert_eq!(out.x[0], (-2i64) as u64);
    assert_eq!(out.x[2], 0xffff_fe01);
    assert_eq!(out.x[3], 0xffff_ffff_80ff_fe01);
}

#[test]
fn signed_word_pairs_use_adjacent_words_and_sign_extend_both() {
    let words = [-9i32, i32::MIN, 19, 23];
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = words.as_ptr() as u64;
    let out = run(&[0x6940_0820, 0xd65f_03c0], ctx);
    assert_eq!(
        (out.x[0], out.x[2]),
        ((-9i64) as u64, i32::MIN as i64 as u64)
    );
}

#[test]
fn prefetch_hints_have_no_guest_register_or_flag_effect() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 0;
    ctx.c = 1;
    let out = run(&[0xf980_0020, 0xf890_0020, 0xd65f_03c0], ctx);
    assert_eq!((out.x[1], out.c), (0, 1));
}

#[test]
fn privileged_calls_and_debug_state_changes_terminate_guest_blocks() {
    use microlift::arch::{ControlFlowKind, aarch64::decode::control_flow};
    for word in [
        0xd400_0022u32,
        0xd400_0023,
        0xd4a0_0021,
        0xd4a0_0022,
        0xd4a0_0023,
    ] {
        let inst = decode_one(&word.to_le_bytes(), 0x1000).unwrap();
        assert!(inst.valid);
        assert_eq!(control_flow(&inst).kind, ControlFlowKind::Invalid);
    }
}

#[test]
fn cls_excludes_the_sign_bit_and_uses_the_requested_width() {
    for (input, w, x) in [(0, 31, 63), (u64::MAX, 31, 63), (0x8000_0000, 0, 31)] {
        let mut ctx = Aarch64RegisterContext::default();
        ctx.x[1] = input;
        let out = run(&[0x5ac0_1420, 0xdac0_1422, 0xd65f_03c0], ctx);
        assert_eq!((out.x[0], out.x[2]), (w, x));
    }
}

#[test]
fn rev16_and_rev32_preserve_the_order_of_reversal_groups() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 0x0123_4567_89ab_cdef;
    let out = run(&[0xdac0_0420, 0xdac0_0822, 0x5ac0_0423, 0xd65f_03c0], ctx);
    assert_eq!(out.x[0], 0x2301_6745_ab89_efcd);
    assert_eq!(out.x[2], 0x6745_2301_efcd_ab89);
    assert_eq!(out.x[3], 0xab89_efcd);
}

#[test]
fn extr_uses_both_inputs_at_the_encoded_register_width() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 3;
    ctx.x[2] = 0xabcd_0000_8000_0018;
    let out = run(&[0x93c2_0c20, 0x1382_7c23, 0x93c2_0024, 0xd65f_03c0], ctx);
    assert_eq!(out.x[0], (3u64 << 61) | (ctx.x[2] >> 3));
    assert_eq!(out.x[3], 7);
    assert_eq!(out.x[4], ctx.x[2]);
}

#[test]
fn high_multiplication_distinguishes_signed_from_unsigned_products() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = u64::MAX - 1;
    ctx.x[2] = 3;
    let out = run(&[0x9b42_7c20, 0x9bc2_7c23, 0xd65f_03c0], ctx);
    assert_eq!((out.x[0], out.x[3]), (u64::MAX, 2));
}

#[test]
fn long_multiply_uses_w_sources_and_x_accumulator_for_every_sign() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 0x1234_5678_ffff_fffe;
    ctx.x[2] = 3;
    ctx.x[3] = 10;
    let out = run(
        &[
            0x9b22_0c20,
            0x9ba2_0c24,
            0x9b22_8c25,
            0x9ba2_8c26,
            0xd65f_03c0,
        ],
        ctx,
    );
    assert_eq!((out.x[0], out.x[5]), (4, 16));
    let product = u64::from(u32::MAX - 1) * 3;
    assert_eq!(
        (out.x[4], out.x[6]),
        (10 + product, 10u64.wrapping_sub(product))
    );
}

#[test]
fn carry_arithmetic_handles_wrapped_equal_results_and_overflow() {
    for (word, a, b, carry, result, flags) in [
        (0xba02_0020, 0, u64::MAX, 1, 0, (0, 1, 1, 0)),
        (0xba02_0020, i64::MAX as u64, 0, 1, 1 << 63, (1, 0, 0, 1)),
        (0xfa02_0020, 4, 5, 0, u64::MAX - 1, (1, 0, 0, 0)),
        (0x7a02_0020, 0x8000_0000, 1, 1, 0x7fff_ffff, (0, 0, 1, 1)),
        (0x9a02_0020, 9, 3, 1, 13, (1, 1, 1, 1)),
        (0xda02_0020, 9, 3, 0, 5, (1, 1, 0, 1)),
    ] {
        let mut ctx = Aarch64RegisterContext::default();
        ctx.x[1] = a;
        ctx.x[2] = b;
        (ctx.n, ctx.z, ctx.c, ctx.vf) = (1, 1, carry, 1);
        let out = run(&[word, 0xd65f_03c0], ctx);
        assert_eq!(out.x[0], result);
        assert_eq!((out.n, out.z, out.c, out.vf), flags);
    }
}

#[test]
fn conditional_compares_use_the_original_condition_and_fallback_nibble() {
    for (word, z, a, b, flags) in [
        (0xfa42_0025, 0, 1, 0, (0, 1, 0, 1)), // literal #5
        (0xfa42_0025, 1, 1, 1, (0, 1, 1, 0)),
        (0xba42_0825, 1, i64::MAX as u64, 0, (1, 0, 0, 1)), // x1 + immediate 2
    ] {
        let mut ctx = Aarch64RegisterContext::default();
        (ctx.z, ctx.x[1], ctx.x[2]) = (z, a, b);
        let out = run(&[word, 0xd65f_03c0], ctx);
        assert_eq!((out.n, out.z, out.c, out.vf), flags);
    }
}

#[test]
fn bitfield_moves_extract_sign_extend_and_preserve_unselected_destination_bits() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 0x8000_00da;
    ctx.x[0] = 0x1234;
    let out = run(
        &[
            0xb37c_0c20,
            0xd344_1c22,
            0x1304_1c23,
            0x9340_7c24,
            0x937c_0c25,
            0xd65f_03c0,
        ],
        ctx,
    );
    assert_eq!(out.x[0], 0x12a4); // insert low four source bits at bit 4
    assert_eq!(out.x[2], 13);
    assert_eq!(out.x[3], 0xffff_fffd); // W write zeroes the high half
    assert_eq!(out.x[4], 0xffff_ffff_8000_00da);
    assert_eq!(out.x[5], (-96i64) as u64); // sign-extended low nibble shifted left 4
}

#[test]
fn rmif_rotates_across_bit_zero_and_preserves_unmasked_flags() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 1u64 << 63;
    (ctx.n, ctx.z, ctx.c, ctx.vf) = (1, 1, 0, 1);
    // Rotate right 62: input bit 63 supplies C; mask 0b1010 also clears N.
    let out = run(&[0xba1f_042a, 0xd65f_03c0], ctx);
    assert_eq!((out.n, out.z, out.c, out.vf), (0, 1, 1, 1));
}

#[test]
fn setf_uses_the_bit_above_the_narrow_result_for_overflow() {
    for (word, value, n, z, v) in [
        (0x3a00_082d, 0x100, 0, 1, 1),
        (0x3a00_082d, 0x180, 1, 0, 0),
        (0x3a00_482d, 0x8000, 1, 0, 1),
        (0x3a00_482d, 0x20_0000, 0, 1, 0),
    ] {
        let mut ctx = Aarch64RegisterContext::default();
        ctx.x[1] = value;
        ctx.c = 1;
        let out = run(&[word, 0xd65f_03c0], ctx);
        assert_eq!((out.n, out.z, out.c, out.vf), (n, z, 1, v));
    }
}
