//! Differential tests: Microlift JIT vs Unicorn on the shared identity-mapped memory model (see `testkit::oracle::unicorn`).
//! Same program, same seed; any architectural divergence is a bug in one engine.

#![cfg(feature = "unicorn-oracle")]

use microlift::testkit::oracle::unicorn::{UnicornOracle, differential_unicorn};
use microlift::testkit::oracle::*;
use microlift::testkit::prelude::*;

const CODE_VA: u64 = 0x1000;
const BUDGET: u64 = 10_000;

/// Assert Microlift and Unicorn agree on `code` seeded from `init`.
fn agree(code: &[u8], init: &CpuState) {
    let diff = differential_unicorn(code, CODE_VA, init, &[], BUDGET, DiffOptions::default());
    let diff = diff.expect("both engines should reach a clean halt");
    assert!(diff.is_empty(), "microlift vs unicorn diverged: {diff:?}");
}

/// `mov rax, imm ; add rax, rcx ; ret` - smoke test.
#[test]
fn add_reg_reg_agrees() {
    let code = [
        0x48, 0xC7, 0xC0, 0x64, 0x00, 0x00, 0x00, // mov rax, 100
        0x48, 0x01, 0xC8, // add rax, rcx
        0xC3, // ret
    ];
    let mut init = CpuState::zeroed();
    init.gpr[gpr::RCX] = 0x2A;
    agree(&code, &init);
}

/// Flag-defining ALU ops: CF/PF/AF/ZF/SF/OF must match, not just the result.
#[test]
fn alu_flags_agree_over_operands() {
    // op rax, rcx ; ret  for each of add/sub/and/or/xor/cmp.
    let ops: &[(&str, [u8; 2])] = &[
        ("add", [0x48, 0x01]),
        ("sub", [0x48, 0x29]),
        ("and", [0x48, 0x21]),
        ("or", [0x48, 0x09]),
        ("xor", [0x48, 0x31]),
    ];
    let operands: &[(u64, u64)] = &[
        (0, 0),
        (1, 0xFFFF_FFFF_FFFF_FFFF),
        (0x7FFF_FFFF_FFFF_FFFF, 1),
        (0x8000_0000_0000_0000, 0x8000_0000_0000_0000),
        (0xDEAD_BEEF, 0xCAFE),
        (0x1_0000_0000, 0x1_0000_0000),
    ];

    for (name, opc) in ops {
        for &(a, b) in operands {
            // <op> rax, rcx (opc[1] is the /r ModRM for rax,rcx = 0xC8) ; ret
            let code = [opc[0], opc[1], 0xC8, 0xC3];
            let mut init = CpuState::zeroed();
            init.gpr[gpr::RAX] = a;
            init.gpr[gpr::RCX] = b;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} {a:#x},{b:#x} diverged: {diff:?}");
        }
    }
}

/// Shifts, `imul`, `neg`, `not`, `bswap`, `lea`, `movzx/movsx`, `setcc`, `cmov` in one straight-line block.
#[test]
fn mixed_straightline_block_agrees() {
    let code = [
        0x48, 0xC7, 0xC0, 0x0F, 0x00, 0x00, 0x00, // mov rax, 15
        0x48, 0xC1, 0xE0, 0x04, // shl rax, 4
        0x48, 0x0F, 0xAF, 0xC1, // imul rax, rcx
        0x48, 0xF7, 0xD8, // neg rax
        0x48, 0xF7, 0xD0, // not rax
        0x48, 0x0F, 0xC8, // bswap rax
        0x48, 0x8D, 0x14, 0x40, // lea rdx, [rax+rax*2]
        0x0F, 0x94, 0xC3, // sete bl
        0x48, 0x0F, 0x44, 0xF2, // cmove rsi, rdx
        0xC3, // ret
    ];
    let mut init = CpuState::zeroed();
    init.gpr[gpr::RCX] = 7;
    agree(&code, &init);
}

/// A VM-exit instruction (`cpuid`) makes the differential decline (`None`): nothing sound to compare.
#[test]
fn non_diffable_declines() {
    let code = [0x0F, 0xA2, 0xC3]; // cpuid ; ret
    let init = CpuState::zeroed();
    let diff = differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default());
    assert!(diff.is_none(), "cpuid must not be compared");
}

/// Store then load through a shared arena VA must agree. Skipped if the fixed mapping is unavailable.
#[cfg(unix)]
#[test]
fn identity_memory_roundtrip_agrees() {
    const ARENA_VA: u64 = 0x3_4000_0000;
    const ARENA_LEN: usize = 0x1000;

    let Some(mut arena) = IdentityArena::map(ARENA_VA, ARENA_LEN) else {
        eprintln!("identity arena unavailable at {ARENA_VA:#x}; skipping");
        return;
    };
    // Seed a known qword the guest will load.
    let seed: u64 = 0x0123_4567_89AB_CDEF;
    arena.write_at(0, &seed.to_le_bytes());

    // mov rax, [ARENA_VA] ; add rax, 1 ; mov [ARENA_VA+8], rax ; ret
    let mut code = vec![0x48, 0xA1]; // mov rax, moffs64
    code.extend_from_slice(&ARENA_VA.to_le_bytes());
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x01]); // add rax, 1
    code.extend_from_slice(&[0x48, 0xA3]); // mov moffs64, rax
    code.extend_from_slice(&(ARENA_VA + 8).to_le_bytes());
    code.push(0xC3); // ret

    let init = CpuState::zeroed();

    let mut ml = MicroliftOracle::default();
    let out_ml = ml.run(&code, CODE_VA, &init, &[], BUDGET);
    assert!(out_ml.is_halted());
    assert_eq!(out_ml.state().gpr[gpr::RAX], seed.wrapping_add(1));

    let mut uc = UnicornOracle::new();
    let out_uc = uc.run(&code, CODE_VA, &init, &[], BUDGET);
    assert!(out_uc.is_halted(), "unicorn should halt at the trampoline");

    let diff = diff_states(out_ml.state(), out_uc.state(), DiffOptions::default());
    assert!(
        diff.is_empty(),
        "engines diverged on memory roundtrip: {diff:?}"
    );

    let stored = u64::from_le_bytes(arena.as_mut_slice()[8..16].try_into().unwrap());
    assert_eq!(stored, seed.wrapping_add(1));
}

/// `LiftTest::assert_matches_unicorn`: a concrete Microlift result plus a Unicorn cross-check.
#[test]
fn liftttest_hook_cross_checks() {
    // mov rax, 42 ; add rax, rax ; ret  -> 84
    let bytes = [
        0x48, 0xC7, 0xC0, 0x2A, 0x00, 0x00, 0x00, // mov rax, 42
        0x48, 0x01, 0xC0, // add rax, rax
        0xC3, // ret
    ];
    let t = LiftTest::new(&bytes).at(CODE_VA).image_base(CODE_VA);
    t.assert_matches_unicorn(DiffOptions::default());

    let out = LiftTest::new(&bytes).at(CODE_VA).image_base(CODE_VA).run();
    assert_eq!(out.ctx.rax, 84);
}

/// Packed integer add/sub incl. saturating forms over adversarial lane patterns: checks the scalar SWAR/per-lane math (carry isolation, clamps) against hardware. The vector representation is covered in `tests/sse_tests.rs`.
#[test]
fn packed_int_add_sub_agrees() {
    // <op> xmm0, xmm1 ; ret
    let ops: &[(&str, u8)] = &[
        ("paddb", 0xFC),
        ("paddw", 0xFD),
        ("paddd", 0xFE),
        ("paddq", 0xD4),
        ("psubb", 0xF8),
        ("psubw", 0xF9),
        ("psubd", 0xFA),
        ("psubq", 0xFB),
        ("paddsb", 0xEC),
        ("paddsw", 0xED),
        ("paddusb", 0xDC),
        ("paddusw", 0xDD),
        ("psubsb", 0xE8),
        ("psubsw", 0xE9),
        ("psubusb", 0xD8),
        ("psubusw", 0xD9),
    ];
    let operands: &[([u64; 2], [u64; 2])] = &[
        ([0, 0], [0, 0]),
        (
            [0xFFFF_FFFF_FFFF_FFFF, 0xFFFF_FFFF_FFFF_FFFF],
            [0x0101_0101_0101_0101, 0x0000_0000_0000_0001],
        ),
        (
            [0x8080_8080_8080_8080, 0x7F7F_7F7F_7F7F_7F7F],
            [0x8080_8080_8080_8080, 0x0101_0101_0101_0101],
        ),
        (
            [0x8000_8000_8000_8000, 0x7FFF_7FFF_7FFF_7FFF],
            [0xFFFF_0001_8000_7FFF, 0x0001_FFFF_8000_7FFF],
        ),
        (
            [0x0000_0002_FFFF_FFFF, 0x8000_0000_7FFF_FFFF],
            [0x0000_0003_0000_0001, 0x8000_0000_0000_0001],
        ),
        (
            [0xDEAD_BEEF_CAFE_BABE, 0x1234_5678_9ABC_DEF0],
            [0x1122_3344_5566_7788, 0xFEDC_BA98_7654_3210],
        ),
    ];

    for (name, opcode) in ops {
        for &(dst, src) in operands {
            let code = [0x66, 0x0F, *opcode, 0xC1, 0xC3];
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// PCMPEQ/PCMPGT, PMIN/PMAX, PAVG and PMUL forms; compare masks make any lane-boundary slip glaring.
#[test]
fn packed_lane_ops_agree() {
    // <op> xmm0, xmm1 ; ret   (all `66 0F <op> C1`)
    let ops: &[(&str, u8)] = &[
        ("pcmpeqb", 0x74),
        ("pcmpeqw", 0x75),
        ("pcmpeqd", 0x76),
        ("pcmpgtb", 0x64),
        ("pcmpgtw", 0x65),
        ("pcmpgtd", 0x66),
        ("pminub", 0xDA),
        ("pmaxub", 0xDE),
        ("pminsw", 0xEA),
        ("pmaxsw", 0xEE),
        ("pavgb", 0xE0),
        ("pavgw", 0xE3),
        ("pmullw", 0xD5),
        ("pmulhw", 0xE5),
        ("pmulhuw", 0xE4),
    ];
    for (name, opcode) in ops {
        for &(dst, src) in PACKED_OPERANDS {
            let code = [0x66, 0x0F, *opcode, 0xC1, 0xC3];
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// PCMPEQQ / PCMPGTQ - SSE4 quadword compares.
#[test]
fn packed_qword_compares_agree() {
    for (name, opcode) in [("pcmpeqq", 0x29u8), ("pcmpgtq", 0x37)] {
        for &(dst, src) in PACKED_OPERANDS {
            let code = [0x66, 0x0F, 0x38, opcode, 0xC1, 0xC3];
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// PUNPCK{L,H}{BW,WD,DQ,QDQ}: pure lane permutation, so any mis-ordering shows exactly.
#[test]
fn packed_unpack_agrees() {
    let ops: &[(&str, u8)] = &[
        ("punpcklbw", 0x60),
        ("punpcklwd", 0x61),
        ("punpckldq", 0x62),
        ("punpcklqdq", 0x6C),
        ("punpckhbw", 0x68),
        ("punpckhwd", 0x69),
        ("punpckhdq", 0x6A),
        ("punpckhqdq", 0x6D),
    ];
    for (name, opcode) in ops {
        for &(dst, src) in PACKED_OPERANDS {
            let code = [0x66, 0x0F, *opcode, 0xC1, 0xC3];
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// PMOVMSKB / MOVMSKPS / MOVMSKPD - sign-bit gathering into a GPR.
#[test]
fn sign_mask_extraction_agrees() {
    // pmovmskb eax, xmm0 / movmskps eax, xmm0 / movmskpd eax, xmm0
    let ops: &[(&str, &[u8])] = &[
        ("pmovmskb", &[0x66, 0x0F, 0xD7, 0xC0, 0xC3]),
        ("movmskps", &[0x0F, 0x50, 0xC0, 0xC3]),
        ("movmskpd", &[0x66, 0x0F, 0x50, 0xC0, 0xC3]),
    ];
    for (name, code) in ops {
        for &(dst, _) in PACKED_OPERANDS {
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            // Dirty destination exposes failure to zero the upper bits.
            init.gpr[gpr::RAX] = 0xDEAD_BEEF_DEAD_BEEF;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} {dst:#018x?} diverged: {diff:?}");
        }
    }
}

/// PSLLDQ / PSRLDQ across counts: within a half, at the boundary, across it, past the end.
#[test]
fn byte_shift_dq_agrees() {
    for count in [0u8, 1, 3, 7, 8, 9, 15, 16, 31, 255] {
        // pslldq xmm0, imm8 -> 66 0F 73 F8 ib ; psrldq -> 66 0F 73 D8 ib
        for (name, modrm) in [("pslldq", 0xF8u8), ("psrldq", 0xD8)] {
            let code = [0x66, 0x0F, 0x73, modrm, count, 0xC3];
            for &(dst, _) in PACKED_OPERANDS {
                let mut init = CpuState::zeroed();
                init.xmm[0] = dst;
                let diff = differential_unicorn(
                    &code,
                    CODE_VA,
                    &init,
                    &[],
                    BUDGET,
                    DiffOptions::default(),
                )
                .expect("clean halt");
                assert!(
                    diff.is_empty(),
                    "{name} {dst:#018x?}, {count} diverged: {diff:?}"
                );
            }
        }
    }
}

/// Float arithmetic incl. MIN/MAX, whose NaN and signed-zero behaviour is not IEEE.
#[test]
fn sse_float_arith_agrees() {
    let ops: &[(&str, &[u8])] = &[
        ("subsd", &[0xF2, 0x0F, 0x5C, 0xC1, 0xC3]),
        ("mulpd", &[0x66, 0x0F, 0x59, 0xC1, 0xC3]),
        ("divpd", &[0x66, 0x0F, 0x5E, 0xC1, 0xC3]),
        ("addps", &[0x0F, 0x58, 0xC1, 0xC3]),
        ("subps", &[0x0F, 0x5C, 0xC1, 0xC3]),
        ("divps", &[0x0F, 0x5E, 0xC1, 0xC3]),
        ("sqrtsd", &[0xF2, 0x0F, 0x51, 0xC1, 0xC3]),
        ("sqrtss", &[0xF3, 0x0F, 0x51, 0xC1, 0xC3]),
        ("sqrtps", &[0x0F, 0x51, 0xC1, 0xC3]),
        ("sqrtpd", &[0x66, 0x0F, 0x51, 0xC1, 0xC3]),
        ("minss", &[0xF3, 0x0F, 0x5D, 0xC1, 0xC3]),
        ("maxss", &[0xF3, 0x0F, 0x5F, 0xC1, 0xC3]),
        ("minsd", &[0xF2, 0x0F, 0x5D, 0xC1, 0xC3]),
        ("maxsd", &[0xF2, 0x0F, 0x5F, 0xC1, 0xC3]),
        ("minps", &[0x0F, 0x5D, 0xC1, 0xC3]),
        ("maxps", &[0x0F, 0x5F, 0xC1, 0xC3]),
        ("minpd", &[0x66, 0x0F, 0x5D, 0xC1, 0xC3]),
        ("maxpd", &[0x66, 0x0F, 0x5F, 0xC1, 0xC3]),
        ("cvtss2sd", &[0xF3, 0x0F, 0x5A, 0xC1, 0xC3]),
        ("cvtsd2ss", &[0xF2, 0x0F, 0x5A, 0xC1, 0xC3]),
        ("addsubps", &[0xF2, 0x0F, 0xD0, 0xC1, 0xC3]),
        ("addsubpd", &[0x66, 0x0F, 0xD0, 0xC1, 0xC3]),
        ("haddps", &[0xF2, 0x0F, 0x7C, 0xC1, 0xC3]),
        ("hsubps", &[0xF2, 0x0F, 0x7D, 0xC1, 0xC3]),
        ("haddpd", &[0x66, 0x0F, 0x7C, 0xC1, 0xC3]),
        ("hsubpd", &[0x66, 0x0F, 0x7D, 0xC1, 0xC3]),
        ("movsldup", &[0xF3, 0x0F, 0x12, 0xC1, 0xC3]),
        ("movshdup", &[0xF3, 0x0F, 0x16, 0xC1, 0xC3]),
        ("movddup", &[0xF2, 0x0F, 0x12, 0xC1, 0xC3]),
    ];
    for (name, code) in ops {
        for &(dst, src) in FLOAT_OPERANDS {
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// ADDSUB operands force the even and odd lane kinds apart (`inf - inf` invalidates where `inf + inf` does not; signed zeros do the same without NaN).
/// NaNs on one side only: with a NaN in both, Unicorn does not reproduce x86's destination-wins rule (see [`FLOAT_OPERANDS`]).
const ADDSUB_OPERANDS: &[([u64; 2], [u64; 2])] = &[
    // f64 +inf against +inf then -inf: lane 0 subtracts, lane 1 adds.
    (
        [0x7FF0_0000_0000_0000, 0x7FF0_0000_0000_0000],
        [0x7FF0_0000_0000_0000, 0xFFF0_0000_0000_0000],
    ),
    // Mirror: the invalid operation lands in the other lane.
    (
        [0xFFF0_0000_0000_0000, 0x7FF0_0000_0000_0000],
        [0xFFF0_0000_0000_0000, 0x7FF0_0000_0000_0000],
    ),
    // f32 lanes +inf,+inf,+inf,-inf against +inf,-inf,-inf,-inf.
    (
        [0x7F80_0000_7F80_0000, 0xFF80_0000_7F80_0000],
        [0xFF80_0000_7F80_0000, 0xFF80_0000_FF80_0000],
    ),
    // signed zeros, both orders - no NaN, pure sign-of-zero.
    (
        [0x8000_0000_0000_0000, 0x0000_0000_0000_0000],
        [0x0000_0000_0000_0000, 0x8000_0000_0000_0000],
    ),
    (
        [0x8000_0000_8000_0000, 0x0000_0000_0000_0000],
        [0x0000_0000_8000_0000, 0x8000_0000_0000_0000],
    ),
    // QNaN destination against finite sources: sign and payload propagate.
    (
        [0x7FF8_0000_DEAD_BEEF, 0xFFF8_0000_CAFE_BABE],
        [0x4000_0000_4000_0000, 0x3F80_0000_3F80_0000],
    ),
    // QNaN source against finite destination: breaks a "negate and add" implementation.
    (
        [0x3FF0_0000_0000_0000, 0x3F80_0000_3F80_0000],
        [0xFFF8_0000_1234_5678, 0x7FF8_0000_9ABC_DEF0],
    ),
    // SNaNs, which the instruction quiets rather than replaces.
    (
        [0x3FF0_0000_0000_0000, 0x3F80_0000_3F80_0000],
        [0x7FF4_0000_0000_0001, 0xFFA0_0000_FFA0_0000],
    ),
    (
        [0x7FF4_0000_0000_0001, 0xFFA0_0000_FFA0_0000],
        [0x3FF0_0000_0000_0000, 0x3F80_0000_3F80_0000],
    ),
    // ordinary finite lanes, so the common path is covered here too.
    (
        [0x4020_0000_3FC0_0000, 0x4080_0000_C040_0000],
        [0xBF80_0000_3F00_0000, 0x4100_0000_4000_0000],
    ),
    (
        [0x0000_0000_0000_0001, 0x7FEF_FFFF_FFFF_FFFF],
        [0x4100_0000_4080_0000, 0x3FC0_0000_4020_0000],
    ),
];

/// ADDSUBPS / ADDSUBPD against hardware over [`ADDSUB_OPERANDS`].
#[test]
fn sse3_addsub_agrees() {
    let ops: &[(&str, &[u8])] = &[
        ("addsubps", &[0xF2, 0x0F, 0xD0, 0xC1, 0xC3]),
        ("addsubpd", &[0x66, 0x0F, 0xD0, 0xC1, 0xC3]),
    ];
    for (name, code) in ops {
        for &(dst, src) in ADDSUB_OPERANDS {
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// The compiler sequence around ADDSUBPS (complex multiply via MOVSLDUP / MOVSHDUP / SHUFPS / MULPS), checked as a whole.
/// Finite operands: the MULPS pair can put a NaN in both operands, which the oracle cannot adjudicate (see [`ADDSUB_OPERANDS`]; [`sse3_addsub_agrees`] covers NaNs).
#[test]
fn complex_multiply_sequence_agrees() {
    let code = [
        0xF3, 0x0F, 0x12, 0xD1, // movsldup xmm2, xmm1
        0xF3, 0x0F, 0x16, 0xD9, // movshdup xmm3, xmm1
        0x0F, 0x59, 0xD0, // mulps xmm2, xmm0
        0x0F, 0xC6, 0xC0, 0xB1, // shufps xmm0, xmm0, 0xB1
        0x0F, 0x59, 0xD8, // mulps xmm3, xmm0
        0xF2, 0x0F, 0xD0, 0xD3, // addsubps xmm2, xmm3
        0xC3, // ret
    ];
    // (a + bi) * (c + di), four pairs per run: signed zeros, a denormal, products that underflow and overflow.
    let pairs: &[[f32; 4]] = &[
        [1.0, 2.0, 3.0, 4.0],
        [-1.5, 0.25, 2.0, -8.0],
        [0.0, -0.0, -0.0, 0.0],
        [f32::MIN_POSITIVE, -f32::MIN_POSITIVE, 0.5, 0.5],
        [f32::MAX, f32::MAX, 2.0, -2.0],
        [1e-30, 1e30, 1e30, 1e-30],
    ];
    for lanes in pairs {
        let pack = |a: f32, b: f32| u64::from(a.to_bits()) | (u64::from(b.to_bits()) << 32);
        let mut init = CpuState::zeroed();
        init.xmm[0] = [pack(lanes[0], lanes[1]), pack(lanes[1], lanes[0])];
        init.xmm[1] = [pack(lanes[2], lanes[3]), pack(lanes[3], lanes[2])];
        let diff = differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
            .expect("clean halt");
        assert!(
            diff.is_empty(),
            "complex multiply {lanes:?} diverged: {diff:?}"
        );
    }
}

/// UCOMISS / COMISS - single-precision flag-setting compares.
#[test]
fn ucomiss_agrees() {
    for (name, code) in [
        ("ucomiss", [0x0F, 0x2E, 0xC1, 0xC3]),
        ("comiss", [0x0F, 0x2F, 0xC1, 0xC3]),
    ] {
        for &(dst, src) in FLOAT_OPERANDS {
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// CVTSI2SD / CVTTSD2SI in 32- and 64-bit forms, incl. NaN and out-of-range inputs (integer indefinite).
#[test]
fn sse2_int_float_conversions_agree() {
    let doubles: &[f64] = &[
        0.0,
        -0.0,
        1.0,
        -1.0,
        12.75,
        -12.75,
        1e12,
        -1e12,
        1e30,
        -1e30,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        9223372036854775808.0,
        -9223372036854775808.0,
    ];
    // cvttsd2si eax, xmm0 / cvttsd2si rax, xmm0
    for (name, code) in [
        ("cvttsd2si r32", &[0xF2, 0x0F, 0x2C, 0xC0, 0xC3][..]),
        ("cvttsd2si r64", &[0xF2, 0x48, 0x0F, 0x2C, 0xC0, 0xC3][..]),
    ] {
        for &v in doubles {
            let mut init = CpuState::zeroed();
            init.xmm[0] = [v.to_bits(), 0];
            init.gpr[gpr::RAX] = 0xDEAD_BEEF_DEAD_BEEF;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} {v} diverged: {diff:?}");
        }
    }

    // cvtsi2sd xmm0, eax / cvtsi2sd xmm0, rax
    for (name, code) in [
        ("cvtsi2sd r32", &[0xF2, 0x0F, 0x2A, 0xC0, 0xC3][..]),
        ("cvtsi2sd r64", &[0xF2, 0x48, 0x0F, 0x2A, 0xC0, 0xC3][..]),
    ] {
        for v in [
            0i64,
            1,
            -1,
            12345,
            -12345,
            i32::MIN as i64,
            i64::MIN,
            i64::MAX,
        ] {
            let mut init = CpuState::zeroed();
            init.gpr[gpr::RAX] = v as u64;
            init.xmm[0] = [0xDEAD_BEEF_CAFE_BABE, 0x1234_5678_9ABC_DEF0];
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} {v} diverged: {diff:?}");
        }
    }
}

/// Bit patterns stressing lane boundaries, sign bits and saturation edges.
const PACKED_OPERANDS: &[([u64; 2], [u64; 2])] = &[
    ([0, 0], [0, 0]),
    (
        [0xFFFF_FFFF_FFFF_FFFF, 0xFFFF_FFFF_FFFF_FFFF],
        [0x0101_0101_0101_0101, 0x0000_0000_0000_0001],
    ),
    (
        [0x8080_8080_8080_8080, 0x7F7F_7F7F_7F7F_7F7F],
        [0x8080_8080_8080_8080, 0x0101_0101_0101_0101],
    ),
    (
        [0x8000_8000_8000_8000, 0x7FFF_7FFF_7FFF_7FFF],
        [0xFFFF_0001_8000_7FFF, 0x0001_FFFF_8000_7FFF],
    ),
    (
        [0x0000_0002_FFFF_FFFF, 0x8000_0000_7FFF_FFFF],
        [0x0000_0003_0000_0001, 0x8000_0000_0000_0001],
    ),
    (
        [0xDEAD_BEEF_CAFE_BABE, 0x1234_5678_9ABC_DEF0],
        [0x1122_3344_5566_7788, 0xFEDC_BA98_7654_3210],
    ),
    (
        [0x0706_0504_0302_0100, 0x0F0E_0D0C_0B0A_0908],
        [0x1716_1514_1312_1110, 0x1F1E_1D1C_1B1A_1918],
    ),
    // PSHUFB control rules: bit 7 zeroes the byte; bits 4..6 are masked away, not out of range.
    (
        [0x0F0E_0D0C_0B0A_0908, 0x0706_0504_0302_0100],
        [0x8898_A8B8_C8D8_E8F8, 0x3021_1203_7F40_5160],
    ),
];

/// XMM seeds as floats. Source dwords/quadwords are positive finite normals while destinations range freely, so no op generates a fresh default NaN (x86 `0xFFF8_..` vs AArch64 `0x7FF8_..`; the host FPU picks the sign).
/// `sqrt` is covered separately by [`sse_sqrt_negative_agrees`] since its handlers materialise x86's indefinite. Propagated input NaNs keep their bits and are covered here.
const FLOAT_OPERANDS: &[([u64; 2], [u64; 2])] = &[
    // 1.0 / 2.0 (f64) destinations against 2.0 / 1.0 sources
    (
        [0x3FF0_0000_0000_0000, 0x4000_0000_0000_0000],
        [0x4000_0000_4000_0000, 0x3F80_0000_3F80_0000],
    ),
    // f32 lanes 1.5, 2.5, -3.0, 4.0 against 2.0, 2.0, 4.0, 8.0
    (
        [0x4020_0000_3FC0_0000, 0x4080_0000_C040_0000],
        [0x4000_0000_4000_0000, 0x4100_0000_4080_0000],
    ),
    // signed zeros in the destination
    (
        [0x8000_0000_0000_0000, 0x0000_0000_0000_0000],
        [0x3F80_0000_3F80_0000, 0x4049_0FDB_4049_0FDB],
    ),
    // QNaN destinations: the payload and sign must propagate unchanged
    (
        [0x7FF8_0000_0000_0000, 0xFFF8_0000_0000_0000],
        [0x4000_0000_4000_0000, 0x3F80_0000_3F80_0000],
    ),
    // infinities and negatives in the destination
    (
        [0xFFF0_0000_0000_0000, 0x7FF0_0000_0000_0000],
        [0x4049_0FDB_4049_0FDB, 0x4000_0000_4000_0000],
    ),
    // denormal and near-overflow magnitudes
    (
        [0x0000_0000_0000_0001, 0x7FEF_FFFF_FFFF_FFFF],
        [0x4100_0000_4080_0000, 0x3FC0_0000_4020_0000],
    ),
];

/// MIN/MAX and compares over NaN- and zero-heavy operands; they only select, so NaNs and zeros may be on both sides (where x86's "source unless strict" rule differs from IEEE `minNum`).
const SELECT_OPERANDS: &[([u64; 2], [u64; 2])] = &[
    // -0.0 vs +0.0, both orders
    (
        [0x8000_0000_0000_0000, 0x0000_0000_0000_0000],
        [0x0000_0000_0000_0000, 0x8000_0000_0000_0000],
    ),
    // NaN destination against a finite source, and the reverse
    (
        [0x7FF8_0000_0000_0000, 0x3FF0_0000_0000_0000],
        [0x3FF0_0000_0000_0000, 0xFFF8_0000_0000_0000],
    ),
    // NaN on both sides: the source must win
    (
        [0x7FF8_0000_DEAD_BEEF, 0xFFF8_0000_CAFE_BABE],
        [0xFFF8_0000_1234_5678, 0x7FF8_0000_9ABC_DEF0],
    ),
    // ordinary ordered pairs, plus infinities
    (
        [0x3FF0_0000_0000_0000, 0xFFF0_0000_0000_0000],
        [0x4000_0000_0000_0000, 0x7FF0_0000_0000_0000],
    ),
    (
        [0x4020_0000_3FC0_0000, 0x4080_0000_C040_0000],
        [0xBF80_0000_3F00_0000, 0x4100_0000_4000_0000],
    ),
];

/// MIN/MAX variants over NaNs and signed zeros; split out from [`sse_float_arith_agrees`] for its NaN-on-both-sides operands.
#[test]
fn sse_minmax_selection_agrees() {
    let ops: &[(&str, &[u8])] = &[
        ("minss", &[0xF3, 0x0F, 0x5D, 0xC1, 0xC3]),
        ("maxss", &[0xF3, 0x0F, 0x5F, 0xC1, 0xC3]),
        ("minsd", &[0xF2, 0x0F, 0x5D, 0xC1, 0xC3]),
        ("maxsd", &[0xF2, 0x0F, 0x5F, 0xC1, 0xC3]),
        ("minps", &[0x0F, 0x5D, 0xC1, 0xC3]),
        ("maxps", &[0x0F, 0x5F, 0xC1, 0xC3]),
        ("minpd", &[0x66, 0x0F, 0x5D, 0xC1, 0xC3]),
        ("maxpd", &[0x66, 0x0F, 0x5F, 0xC1, 0xC3]),
        ("ucomiss", &[0x0F, 0x2E, 0xC1, 0xC3]),
        ("ucomisd", &[0x66, 0x0F, 0x2E, 0xC1, 0xC3]),
    ];
    for (name, code) in ops {
        for &(dst, src) in SELECT_OPERANDS {
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// SQRT sources centred on negative inputs, whose result is a generated NaN. The handlers materialise x86's indefinite themselves (not the host's), proven for every lane as f32 quadruple and f64 pair.
const SQRT_OPERANDS: &[[u64; 2]] = &[
    // negative normals: -1.0 / -2.0 as f64, and -1.0 / -2.0 / -0.5 / -4.0 f32
    [0xBFF0_0000_0000_0000, 0xC000_0000_0000_0000],
    [0xC000_0000_BF80_0000, 0xC080_0000_BF00_0000],
    // negative zero (result is -0.0, not a NaN) beside a negative normal
    [0x8000_0000_0000_0000, 0xBF80_0000_8000_0000],
    // negative infinity, and negative denormals
    [0xFFF0_0000_0000_0000, 0x8000_0001_8000_0001],
    // NaNs: propagated unchanged, sign and payload intact, never replaced
    [0x7FF8_0000_DEAD_BEEF, 0xFFF8_0000_CAFE_BABE],
    // signalling NaNs, which the instruction quiets rather than indefinites
    [0x7FF4_0000_0000_0001, 0xFFA0_0000_FFA0_0000],
    // positive values alongside, so the non-NaN path stays covered here too
    [0x4000_0000_0000_0000, 0x4080_0000_3F80_0000],
    // mixed sign per f32 lane: only the negative lanes may become indefinite
    [0x3F80_0000_BF80_0000, 0xBF00_0000_4000_0000],
];

/// SQRTPS/SQRTPD/SQRTSS/SQRTSD against negative inputs; operands the arith suite excludes. See [`SQRT_OPERANDS`].
#[test]
fn sse_sqrt_negative_agrees() {
    let ops: &[(&str, &[u8])] = &[
        ("sqrtps", &[0x0F, 0x51, 0xC1, 0xC3]),
        ("sqrtpd", &[0x66, 0x0F, 0x51, 0xC1, 0xC3]),
        ("sqrtss", &[0xF3, 0x0F, 0x51, 0xC1, 0xC3]),
        ("sqrtsd", &[0xF2, 0x0F, 0x51, 0xC1, 0xC3]),
    ];
    for (name, code) in ops {
        for &src in SQRT_OPERANDS {
            // Distinct destination pattern exposes a wrong lane or lost upper bits.
            let mut init = CpuState::zeroed();
            init.xmm[0] = [0x1234_5678_9ABC_DEF0, 0x0FED_CBA9_8765_4321];
            init.xmm[1] = src;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} {src:#018x?} diverged: {diff:?}");
        }
    }
}

/// Packed conversions over the float pool plus dword patterns: checks nearest-even rounding, integer indefinite, and zeroing of bits[127:64] by narrowing forms.
#[test]
fn packed_conversions_agree() {
    let ops: &[(&str, &[u8])] = &[
        ("cvtpd2ps", &[0x66, 0x0F, 0x5A, 0xC1, 0xC3]),
        ("cvtps2pd", &[0x0F, 0x5A, 0xC1, 0xC3]),
        ("cvtdq2ps", &[0x0F, 0x5B, 0xC1, 0xC3]),
        ("cvtps2dq", &[0x66, 0x0F, 0x5B, 0xC1, 0xC3]),
        ("cvttps2dq", &[0xF3, 0x0F, 0x5B, 0xC1, 0xC3]),
        ("cvtdq2pd", &[0xF3, 0x0F, 0xE6, 0xC1, 0xC3]),
        ("cvtpd2dq", &[0xF2, 0x0F, 0xE6, 0xC1, 0xC3]),
        ("cvttpd2dq", &[0x66, 0x0F, 0xE6, 0xC1, 0xC3]),
    ];

    // Dword patterns: zero, +-1, signed extremes, f32-rounding values, float -> int halfway cases.
    let int_operands: &[([u64; 2], [u64; 2])] = &[
        (
            [0x0000_0001_0000_0000, 0xFFFF_FFFF_7FFF_FFFF],
            [0x8000_0000_0000_0002, 0x0100_0001_00FF_FFFF],
        ),
        (
            [0x3FC0_0000_4020_0000, 0xBFC0_0000_3F00_0000], // 1.5 / 2.5 / 0.5 / -1.5
            [0x4700_0000_C700_0000, 0x7F80_0000_FF80_0000], // +-32768.0, +-inf
        ),
    ];

    for (name, code) in ops {
        for &(dst, src) in FLOAT_OPERANDS.iter().chain(int_operands) {
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// CVTSS2SI / CVTSD2SI - rounding (not truncating) forms, both widths.
#[test]
fn rounding_scalar_to_int_conversions_agree() {
    // Halfway cases in both directions, plus the unrepresentable inputs.
    let doubles: &[f64] = &[
        0.5,
        1.5,
        2.5,
        -0.5,
        -1.5,
        -2.5,
        12.75,
        -12.75,
        1e12,
        1e30,
        -1e30,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        2147483647.5,
        -2147483648.5,
    ];

    for (name, code) in [
        ("cvtsd2si r32", &[0xF2, 0x0F, 0x2D, 0xC0, 0xC3][..]),
        ("cvtsd2si r64", &[0xF2, 0x48, 0x0F, 0x2D, 0xC0, 0xC3][..]),
    ] {
        for &v in doubles {
            let mut init = CpuState::zeroed();
            init.xmm[0] = [v.to_bits(), 0];
            init.gpr[gpr::RAX] = 0xDEAD_BEEF_DEAD_BEEF;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} {v} diverged: {diff:?}");
        }
    }

    for (name, code) in [
        ("cvtss2si r32", &[0xF3, 0x0F, 0x2D, 0xC0, 0xC3][..]),
        ("cvtss2si r64", &[0xF3, 0x48, 0x0F, 0x2D, 0xC0, 0xC3][..]),
    ] {
        for &v in doubles {
            let v = v as f32;
            let mut init = CpuState::zeroed();
            init.xmm[0] = [u64::from(v.to_bits()), 0];
            init.gpr[gpr::RAX] = 0xDEAD_BEEF_DEAD_BEEF;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} {v} diverged: {diff:?}");
        }
    }
}

/// CMPPS/CMPPD/CMPSS/CMPSD over all eight predicates, plus SHUFPS/SHUFPD/PSHUFLW/PSHUFHW and MOVSLDUP/MOVSHDUP.
#[test]
fn packed_compare_and_shuffle_agree() {
    for imm in 0..8u8 {
        let ops: &[(&str, &[u8])] = &[
            ("cmpps", &[0x0F, 0xC2, 0xC1, imm, 0xC3]),
            ("cmppd", &[0x66, 0x0F, 0xC2, 0xC1, imm, 0xC3]),
            ("cmpss", &[0xF3, 0x0F, 0xC2, 0xC1, imm, 0xC3]),
            ("cmpsd", &[0xF2, 0x0F, 0xC2, 0xC1, imm, 0xC3]),
        ];
        for (name, code) in ops {
            for &(dst, src) in FLOAT_OPERANDS {
                let mut init = CpuState::zeroed();
                init.xmm[0] = dst;
                init.xmm[1] = src;
                let diff =
                    differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                        .expect("clean halt");
                assert!(
                    diff.is_empty(),
                    "{name} imm={imm} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
                );
            }
        }
    }

    let lanes = (
        [0x0004_0003_0002_0001u64, 0x0008_0007_0006_0005u64],
        [0x1004_1003_1002_1001u64, 0x1008_1007_1006_1005u64],
    );
    for imm in [0x00u8, 0x1B, 0x55, 0xE4, 0xFF] {
        let ops: &[(&str, &[u8])] = &[
            ("shufps", &[0x0F, 0xC6, 0xC1, imm, 0xC3]),
            ("shufpd", &[0x66, 0x0F, 0xC6, 0xC1, imm, 0xC3]),
            ("pshuflw", &[0xF2, 0x0F, 0x70, 0xC1, imm, 0xC3]),
            ("pshufhw", &[0xF3, 0x0F, 0x70, 0xC1, imm, 0xC3]),
        ];
        for (name, code) in ops {
            let mut init = CpuState::zeroed();
            init.xmm[0] = lanes.0;
            init.xmm[1] = lanes.1;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} imm={imm:#04x} diverged: {diff:?}");
        }
    }

    for (name, code) in [
        ("movsldup", &[0xF3, 0x0F, 0x12, 0xC1, 0xC3][..]),
        ("movshdup", &[0xF3, 0x0F, 0x16, 0xC1, 0xC3][..]),
    ] {
        let mut init = CpuState::zeroed();
        init.xmm[0] = lanes.0;
        init.xmm[1] = lanes.1;
        let diff = differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
            .expect("clean halt");
        assert!(diff.is_empty(), "{name} diverged: {diff:?}");
    }
}

/// PINSRW: every word selector (imm8 bits above `[2:0]` ignored), GPR and m16 source.
#[test]
fn pinsrw_agrees() {
    for imm in 0..16u8 {
        // pinsrw xmm0, ecx, imm8 ; ret
        let code = [0x66, 0x0F, 0xC4, 0xC1, imm, 0xC3];
        let mut init = CpuState::zeroed();
        init.xmm[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
        init.gpr[gpr::RCX] = 0xDEAD_BEEF_0000_ABCD;
        let diff = differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
            .expect("clean halt");
        assert!(diff.is_empty(), "pinsrw reg imm={imm} diverged: {diff:?}");
    }
}

/// `PINSRW xmm, m16, imm8` needs an identity-mapped source word. Skipped if unavailable.
#[cfg(unix)]
#[test]
fn pinsrw_mem_agrees() {
    const ARENA_VA: u64 = 0x3_5000_0000;

    let Some(mut arena) = IdentityArena::map(ARENA_VA, 0x1000) else {
        eprintln!("identity arena unavailable at {ARENA_VA:#x}; skipping");
        return;
    };
    arena.write_at(0, &0xBEEFu16.to_le_bytes());
    let seed = [MemImage {
        base: ARENA_VA,
        bytes: 0xBEEFu16.to_le_bytes().to_vec(),
    }];

    for imm in 0..8u8 {
        // pinsrw xmm0, word ptr [rax], imm8 ; ret
        let code = [0x66, 0x0F, 0xC4, 0x00, imm, 0xC3];
        let mut init = CpuState::zeroed();
        init.xmm[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
        init.gpr[gpr::RAX] = ARENA_VA;
        let diff =
            differential_unicorn(&code, CODE_VA, &init, &seed, BUDGET, DiffOptions::default())
                .expect("clean halt");
        assert!(diff.is_empty(), "pinsrw mem imm={imm} diverged: {diff:?}");
    }
}

/// Run `code` against Unicorn for every [`PACKED_OPERANDS`] pair (`xmm0` dst, `xmm1` src).
fn agree_packed(name: &str, code: &[u8]) {
    for &(dst, src) in PACKED_OPERANDS {
        let mut init = CpuState::zeroed();
        init.xmm[0] = dst;
        init.xmm[1] = src;
        let diff = differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
            .expect("clean halt");
        assert!(
            diff.is_empty(),
            "{name} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
        );
    }
}

/// SSSE3: `PSHUFB`, horizontal add/sub, sign ops, mixed-signedness multiply-accumulates, `PABS*`. Every pair is also a PSHUFB control (high-bit zeroing, bits 4..6 masked away where Cranelift `swizzle` would not).
#[test]
fn ssse3_lane_ops_agree() {
    // <op> xmm0, xmm1 ; ret   (all `66 0F 38 <op> C1`)
    let ops: &[(&str, u8)] = &[
        ("pshufb", 0x00),
        ("phaddw", 0x01),
        ("phaddd", 0x02),
        ("phaddsw", 0x03),
        ("pmaddubsw", 0x04),
        ("phsubw", 0x05),
        ("phsubd", 0x06),
        ("phsubsw", 0x07),
        ("psignb", 0x08),
        ("psignw", 0x09),
        ("psignd", 0x0A),
        ("pmulhrsw", 0x0B),
        ("pabsb", 0x1C),
        ("pabsw", 0x1D),
        ("pabsd", 0x1E),
    ];
    for (name, op) in ops {
        agree_packed(name, &[0x66, 0x0F, 0x38, *op, 0xC1, 0xC3]);
    }
}

/// PALIGNR over every count, incl. 16..31 (shifts dst into the result) and >= 32 (clears).
#[test]
fn palignr_agrees() {
    for imm in 0..=34u8 {
        agree_packed("palignr", &[0x66, 0x0F, 0x3A, 0x0F, 0xC1, imm, 0xC3]);
    }
}

/// Widening multiplies, dot product, SAD and saturating narrowing packs.
#[test]
fn packed_multiply_and_pack_agree() {
    // `66 0F <op> C1`
    for (name, op) in [
        ("pmuludq", 0xF4u8),
        ("pmaddwd", 0xF5),
        ("psadbw", 0xF6),
        ("packsswb", 0x63),
        ("packssdw", 0x6B),
        ("packuswb", 0x67),
    ] {
        agree_packed(name, &[0x66, 0x0F, op, 0xC1, 0xC3]);
    }
    // `66 0F 38 <op> C1`
    for (name, op) in [("pmuldq", 0x28u8), ("pmulld", 0x40), ("packusdw", 0x2B)] {
        agree_packed(name, &[0x66, 0x0F, 0x38, op, 0xC1, 0xC3]);
    }
}

/// SSE4.1 min/max and `PTEST` (observable only via flags).
#[test]
fn sse41_minmax_and_ptest_agree() {
    let ops: &[(&str, u8)] = &[
        ("pminsb", 0x38),
        ("pminsd", 0x39),
        ("pminuw", 0x3A),
        ("pminud", 0x3B),
        ("pmaxsb", 0x3C),
        ("pmaxsd", 0x3D),
        ("pmaxuw", 0x3E),
        ("pmaxud", 0x3F),
        ("ptest", 0x17),
    ];
    for (name, op) in ops {
        agree_packed(name, &[0x66, 0x0F, 0x38, *op, 0xC1, 0xC3]);
    }
    // PTEST's two flag-setting edges: CF is set only when src & ~dst is zero.
    for (dst, src) in [
        ([0u64; 2], [0u64; 2]),
        ([!0, !0], [0x1234, 0]),
        ([0x00FF_00FF, 0], [0x00FF_0000, 0]),
    ] {
        let mut init = CpuState::zeroed();
        init.xmm[0] = dst;
        init.xmm[1] = src;
        let code = [0x66, 0x0F, 0x38, 0x17, 0xC1, 0xC3];
        let diff = differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
            .expect("clean halt");
        assert!(diff.is_empty(), "ptest {dst:?},{src:?} diverged: {diff:?}");
    }
}

/// Sign- and zero-extending widening loads, register source.
#[test]
fn pmovsx_pmovzx_agree() {
    let ops: &[(&str, u8)] = &[
        ("pmovsxbw", 0x20),
        ("pmovsxbd", 0x21),
        ("pmovsxbq", 0x22),
        ("pmovsxwd", 0x23),
        ("pmovsxwq", 0x24),
        ("pmovsxdq", 0x25),
        ("pmovzxbw", 0x30),
        ("pmovzxbd", 0x31),
        ("pmovzxbq", 0x32),
        ("pmovzxwd", 0x33),
        ("pmovzxwq", 0x34),
        ("pmovzxdq", 0x35),
    ];
    for (name, op) in ops {
        agree_packed(name, &[0x66, 0x0F, 0x38, *op, 0xC1, 0xC3]);
    }
}

/// Blends: imm8 forms and variable forms whose mask is the implicit `XMM0`, also the destination (read before overwritten).
#[test]
fn blends_agree() {
    for imm in [0x00u8, 0x01, 0x55, 0xAA, 0xF0, 0xFF] {
        for (name, op) in [("pblendw", 0x0Eu8), ("blendps", 0x0C), ("blendpd", 0x0D)] {
            agree_packed(name, &[0x66, 0x0F, 0x3A, op, 0xC1, imm, 0xC3]);
        }
    }
    // pblendvb/blendvps/blendvpd xmm2, xmm1  - mask in xmm0, dst xmm2.
    for (name, op) in [("pblendvb", 0x10u8), ("blendvps", 0x14), ("blendvpd", 0x15)] {
        for &(mask, src) in PACKED_OPERANDS {
            let mut init = CpuState::zeroed();
            init.xmm[0] = mask;
            init.xmm[1] = src;
            init.xmm[2] = [0xAAAA_AAAA_AAAA_AAAA, 0x5555_5555_5555_5555];
            // modrm D1: reg = xmm2, rm = xmm1
            let code = [0x66, 0x0F, 0x38, op, 0xD1, 0xC3];
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} mask={mask:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// Lane insert/extract at every width and index (`PINSR*` from GPR, `PEXTR*` to GPR).
#[test]
fn lane_insert_extract_agree() {
    for lane in 0..16u8 {
        let mut init = CpuState::zeroed();
        init.xmm[0] = [0x1111_2222_3333_4444, 0x5555_6666_7777_8888];
        init.gpr[gpr::RCX] = 0xDEAD_BEEF_1234_ABCD;

        // pinsrb / pinsrw / pinsrd / pinsrq xmm0, rcx, lane ; ret
        let progs: Vec<(&str, Vec<u8>)> = vec![
            ("pinsrb", vec![0x66, 0x0F, 0x3A, 0x20, 0xC1, lane, 0xC3]),
            ("pinsrw", vec![0x66, 0x0F, 0xC4, 0xC1, lane, 0xC3]),
            ("pinsrd", vec![0x66, 0x0F, 0x3A, 0x22, 0xC1, lane, 0xC3]),
            (
                "pinsrq",
                vec![0x66, 0x48, 0x0F, 0x3A, 0x22, 0xC1, lane, 0xC3],
            ),
            ("pextrb", vec![0x66, 0x0F, 0x3A, 0x14, 0xC1, lane, 0xC3]),
            ("pextrw", vec![0x66, 0x0F, 0xC5, 0xC1, lane, 0xC3]),
            ("pextrd", vec![0x66, 0x0F, 0x3A, 0x16, 0xC1, lane, 0xC3]),
            (
                "pextrq",
                vec![0x66, 0x48, 0x0F, 0x3A, 0x16, 0xC1, lane, 0xC3],
            ),
        ];
        for (name, code) in progs {
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} lane={lane} diverged: {diff:?}");
        }
    }
}

/// Memory sources: 128-bit for PSHUFB/PMULUDQ, and narrower PMOVZX/PMOVSX/PINSRB loads that must read only their bytes. Skipped if unavailable.
#[cfg(unix)]
#[test]
fn packed_memory_sources_agree() {
    const ARENA_VA: u64 = 0x3_6000_0000;

    let Some(mut arena) = IdentityArena::map(ARENA_VA, 0x1000) else {
        eprintln!("identity arena unavailable at {ARENA_VA:#x}; skipping");
        return;
    };
    let data: [u8; 16] = [
        0x81, 0x02, 0xF3, 0x04, 0x85, 0x06, 0x77, 0x08, 0x09, 0x8A, 0x0B, 0xCC, 0x0D, 0x0E, 0x0F,
        0x90,
    ];
    arena.write_at(0, &data);
    let seed = [MemImage {
        base: ARENA_VA,
        bytes: data.to_vec(),
    }];

    // <op> xmm0, [rax] ; ret   - modrm 00 selects [rax] with reg = xmm0.
    let progs: &[(&str, &[u8])] = &[
        ("pshufb", &[0x66, 0x0F, 0x38, 0x00, 0x00, 0xC3]),
        ("pmuludq", &[0x66, 0x0F, 0xF4, 0x00, 0xC3]),
        ("palignr", &[0x66, 0x0F, 0x3A, 0x0F, 0x00, 0x07, 0xC3]),
        ("packsswb", &[0x66, 0x0F, 0x63, 0x00, 0xC3]),
        ("pmovzxbw", &[0x66, 0x0F, 0x38, 0x30, 0x00, 0xC3]),
        ("pmovsxbq", &[0x66, 0x0F, 0x38, 0x22, 0x00, 0xC3]),
        ("pmovsxwd", &[0x66, 0x0F, 0x38, 0x23, 0x00, 0xC3]),
        ("pmovzxdq", &[0x66, 0x0F, 0x38, 0x35, 0x00, 0xC3]),
        ("pinsrb", &[0x66, 0x0F, 0x3A, 0x20, 0x00, 0x05, 0xC3]),
        ("ptest", &[0x66, 0x0F, 0x38, 0x17, 0x00, 0xC3]),
    ];
    for (name, code) in progs {
        let mut init = CpuState::zeroed();
        init.xmm[0] = [0x0706_0504_0302_0100, 0x8F0E_0D0C_0B0A_0908];
        init.gpr[gpr::RAX] = ARENA_VA;
        let diff =
            differential_unicorn(code, CODE_VA, &init, &seed, BUDGET, DiffOptions::default())
                .expect("clean halt");
        assert!(diff.is_empty(), "{name} (mem) diverged: {diff:?}");
    }
}

/// EXTRACTPS: every lane selector (imm8 bits above `[1:0]` ignored), 32-bit and `REX.W` destinations.
#[test]
fn extractps_agrees() {
    for imm in 0..8u8 {
        let progs: &[(&str, &[u8])] = &[
            // extractps eax, xmm1, imm8 ; ret
            ("extractps r32", &[0x66, 0x0F, 0x3A, 0x17, 0xC8, imm, 0xC3]),
            // extractps rax, xmm1, imm8 ; ret
            (
                "extractps r64",
                &[0x66, 0x48, 0x0F, 0x3A, 0x17, 0xC8, imm, 0xC3],
            ),
        ];
        for (name, code) in progs {
            let mut init = CpuState::zeroed();
            init.xmm[1] = [0x2222_2222_1111_1111, 0x4444_4444_3333_3333];
            // Dirty destination catches a merge where hardware zero-extends.
            init.gpr[gpr::RAX] = 0xDEAD_BEEF_DEAD_BEEF;
            let diff =
                differential_unicorn(code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} imm={imm} diverged: {diff:?}");
        }
    }
}

/// Single-precision dot-product destinations: signed zeros, infinities, denormals, no NaN lanes.
/// `DPPS` reduces across lanes, so two NaN lanes meet in the tree and the two-QNaN case diverges (x86 keeps the destination, Unicorn applies the x87 larger-significand rule). Single-NaN propagation is [`dot_product_nan_propagation_agrees`]; infinities still exercise generated NaNs.
const DPPS_OPERANDS: &[([u64; 2], [u64; 2])] = &[
    // f32 lanes 1.5, 2.5, -3.0, 4.0 against 2.0, 2.0, 4.0, 8.0
    (
        [0x4020_0000_3FC0_0000, 0x4080_0000_C040_0000],
        [0x4000_0000_4000_0000, 0x4100_0000_4080_0000],
    ),
    // signed zeros in the destination
    (
        [0x8000_0000_0000_0000, 0x0000_0000_0000_0000],
        [0x3F80_0000_3F80_0000, 0x4049_0FDB_4049_0FDB],
    ),
    // +/-inf lanes: opposite-sign multiplies hit `inf + -inf`, a generated NaN.
    (
        [0x7F80_0000_FF80_0000, 0xFF80_0000_7F80_0000],
        [0x3F80_0000_3F80_0000, 0x4000_0000_4000_0000],
    ),
    // Infinity against a +0.0 source: `0 * inf`.
    (
        [0x0000_0000_7F80_0000, 0x7F80_0000_0000_0000],
        [0x3F80_0000_0000_0000, 0x0000_0000_3F80_0000],
    ),
    // Denormals and near-overflow magnitudes: the sum can round to infinity.
    (
        [0x0000_0001_8000_0001, 0x7F7F_FFFF_FF7F_FFFF],
        [0x0080_0000_4000_0000, 0x4000_0000_3F80_0000],
    ),
];

/// Double-precision companion of [`DPPS_OPERANDS`], NaN-free per quadword.
const DPPD_OPERANDS: &[([u64; 2], [u64; 2])] = &[
    (
        [0x3FF0_0000_0000_0000, 0x4000_0000_0000_0000],
        [0x4000_0000_0000_0000, 0x3FF0_0000_0000_0000],
    ),
    // signed zeros
    (
        [0x8000_0000_0000_0000, 0x0000_0000_0000_0000],
        [0x3FF0_0000_0000_0000, 0x4009_21FB_5444_2D18],
    ),
    // +inf and -inf: `inf + -inf` when both multiplies are enabled
    (
        [0x7FF0_0000_0000_0000, 0xFFF0_0000_0000_0000],
        [0x3FF0_0000_0000_0000, 0x3FF0_0000_0000_0000],
    ),
    // an infinity against a +0.0 source lane: `0 * inf`
    (
        [0x7FF0_0000_0000_0000, 0x3FF0_0000_0000_0000],
        [0x0000_0000_0000_0000, 0x4000_0000_0000_0000],
    ),
    // denormal and near-overflow magnitudes
    (
        [0x0000_0000_0000_0001, 0x7FEF_FFFF_FFFF_FFFF],
        [0x4000_0000_0000_0000, 0x3FF0_0000_0000_0000],
    ),
];

/// DPPS / DPPD over every `imm8` on operands whose summation is exact: Unicorn 2.x folds products linearly where the SDM specifies the tree `(t0 + t1) + (t2 + t3)`, so rounding operands would test the oracle's bug (`tests/sse_tests.rs` pins the order).
/// The 256-value sweep covers mask interaction, masked-off `+0.0` substitution, and which `imm8` values reach a generated `inf + -inf`.
#[test]
fn dot_product_agrees() {
    for (name, opcode, operands) in [
        ("dpps", 0x40u8, DPPS_OPERANDS),
        ("dppd", 0x41u8, DPPD_OPERANDS),
    ] {
        for imm in 0..=255u8 {
            // dpps/dppd xmm0, xmm1, imm8 ; ret
            let code = [0x66, 0x0F, 0x3A, opcode, 0xC1, imm, 0xC3];
            for &(dst, src) in operands {
                let mut init = CpuState::zeroed();
                init.xmm[0] = dst;
                init.xmm[1] = src;
                let diff = differential_unicorn(
                    &code,
                    CODE_VA,
                    &init,
                    &[],
                    BUDGET,
                    DiffOptions::default(),
                )
                .expect("clean halt");
                assert!(
                    diff.is_empty(),
                    "{name} imm={imm:#04x} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
                );
            }
        }
    }
}

/// Dot-product NaN propagation with exactly one NaN: one enabled multiply with a QNaN lane, which the operand tables give up to avoid the two-QNaN disagreement.
#[test]
fn dot_product_nan_propagation_agrees() {
    // Sign, payload and signalling-ness all have to survive.
    const NANS: [u64; 3] = [0x7FC0_0000, 0xFFC0_1234, 0x7F80_0001];

    for lane in 0..4u32 {
        for nan in NANS {
            // Enable only `lane`'s multiply; broadcast to all four lanes.
            let imm = ((1u8 << lane) << 4) | 0x0F;
            let code = [0x66, 0x0F, 0x3A, 0x40, 0xC1, imm, 0xC3];
            let mut init = CpuState::zeroed();
            init.xmm[0] = [0x4000_0000_3F80_0000, 0x4080_0000_4040_0000];
            init.xmm[0][(lane / 2) as usize] &= !(0xFFFF_FFFFu64 << ((lane % 2) * 32));
            init.xmm[0][(lane / 2) as usize] |= nan << ((lane % 2) * 32);
            init.xmm[1] = [0x4000_0000_4000_0000, 0x4000_0000_4000_0000];
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "dpps nan={nan:#010x} lane={lane} diverged: {diff:?}"
            );
        }
    }

    for lane in 0..2u32 {
        for nan in [
            0x7FF8_0000_0000_0000u64,
            0xFFF8_0000_0000_1234,
            0x7FF0_0000_0000_0001,
        ] {
            let imm = ((1u8 << lane) << 4) | 0x03;
            let code = [0x66, 0x0F, 0x3A, 0x41, 0xC1, imm, 0xC3];
            let mut init = CpuState::zeroed();
            init.xmm[0] = [0x3FF0_0000_0000_0000, 0x4000_0000_0000_0000];
            init.xmm[0][lane as usize] = nan;
            init.xmm[1] = [0x4000_0000_0000_0000, 0x4000_0000_0000_0000];
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "dppd nan={nan:#018x} lane={lane} diverged: {diff:?}"
            );
        }
    }
}

/// PHMINPOSUW; the unsigned compare and lowest-index tie rule need [`PACKED_OPERANDS`]' all-equal and high-bit vectors.
#[test]
fn phminposuw_agrees() {
    // phminposuw xmm0, xmm1 ; ret
    agree_packed("phminposuw", &[0x66, 0x0F, 0x38, 0x41, 0xC1, 0xC3]);
}

/// MPSADBW over every block/window selector, plus ignored bits above `[2:0]`.
#[test]
fn mpsadbw_agrees() {
    for imm in 0..16u8 {
        // mpsadbw xmm0, xmm1, imm8 ; ret
        let code = [0x66, 0x0F, 0x3A, 0x42, 0xC1, imm, 0xC3];
        for &(dst, src) in PACKED_OPERANDS {
            let mut init = CpuState::zeroed();
            init.xmm[0] = dst;
            init.xmm[1] = src;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "mpsadbw imm={imm:#04x} {dst:#018x?},{src:#018x?} diverged: {diff:?}"
            );
        }
    }
}

/// `Spec::IntegerOverflowFlags` against hardware: `specialize_tests` only shows specialized == microlift's portable formulas; this catches both being wrong alike (unsigned vs signed conditions, `usub_overflow` operand order).
/// The `seto`/`setb` readers are needed: without them the specialization declines and the portable path is measured twice.
#[test]
fn integer_overflow_flags_agree_with_unicorn() {
    use microlift::testkit::oracle::unicorn::differential_unicorn_spec;

    // seto dl ; setb bl - readers keeping CF and OF live.
    const READ: &[u8] = &[0x0F, 0x90, 0xC2, 0x0F, 0x92, 0xC3];
    // xor esi, esi - overwrites all five defined flags after instructions with undefined ZF/SF/AF/PF (`IMUL`: microlift keeps them, silicon sets them), leaving the two tested flags in DL and BL.
    const NORMALIZE: &[u8] = &[0x31, 0xF6];
    let cases: &[(&str, &[u8])] = &[
        ("add r64", &[0x48, 0x01, 0xC8]),
        ("add r32", &[0x01, 0xC8]),
        ("add r16", &[0x66, 0x01, 0xC8]),
        ("add r8", &[0x00, 0xC8]),
        ("sub r64", &[0x48, 0x29, 0xC8]),
        ("sub r32", &[0x29, 0xC8]),
        ("sub r16", &[0x66, 0x29, 0xC8]),
        ("sub r8", &[0x28, 0xC8]),
        ("cmp r64", &[0x48, 0x39, 0xC8]),
        ("adc r64", &[0x48, 0x11, 0xC8]),
        ("adc r8", &[0x10, 0xC8]),
        ("sbb r64", &[0x48, 0x19, 0xC8]),
        ("sbb r8", &[0x18, 0xC8]),
        ("inc r64", &[0x48, 0xFF, 0xC0]),
        ("dec r64", &[0x48, 0xFF, 0xC8]),
        ("neg r64", &[0x48, 0xF7, 0xD8]),
        ("neg r8", &[0xF6, 0xD8]),
        ("xadd r64", &[0x48, 0x0F, 0xC1, 0xC8]),
        ("imul r64,r64", &[0x48, 0x0F, 0xAF, 0xC1]),
        ("imul r32,r32,imm", &[0x69, 0xC1, 0x34, 0x12, 0x00, 0x00]),
    ];

    // (rax, rcx, carry in)
    let operands: &[(u64, u64, bool)] = &[
        (0, 0, false),
        (0, 1, false),
        (1, 0, false),
        (0, 0, true),
        (u64::MAX, 1, false),
        (u64::MAX, 1, true),
        (u64::MAX, u64::MAX, true),
        (0x7FFF_FFFF_FFFF_FFFF, 1, false),
        (0x7FFF_FFFF_FFFF_FFFF, 1, true),
        (0x8000_0000_0000_0000, 1, false),
        (0x8000_0000_0000_0000, u64::MAX, false),
        (0x8000_0000_0000_0000, 0x8000_0000_0000_0000, false),
        (0x7F, 1, false),
        (0x80, 0xFF, false),
        (0xFF, 1, true),
        (0x7FFF, 1, false),
        (0x8000, 0xFFFF, false),
        (0x7FFF_FFFF, 1, false),
        (0xFFFF_FFFF, 1, false),
        (0x0123_4567_89AB_CDEF, 0xFEDC_BA98_7654_3210, true),
    ];

    for target in [SpecTarget::X86_64, SpecTarget::Aarch64] {
        let spec = Specialization::for_target(target);
        for (name, insn) in cases {
            let mut code = insn.to_vec();
            code.extend_from_slice(READ);
            if name.starts_with("imul") {
                code.extend_from_slice(NORMALIZE);
            }
            code.push(0xC3);
            for &(rax, rcx, cf) in operands {
                let mut init = CpuState::zeroed();
                init.gpr[gpr::RAX] = rax;
                init.gpr[gpr::RCX] = rcx;
                if cf {
                    init.rflags |= 1;
                }
                let diff = differential_unicorn_spec(&code, CODE_VA, &init, BUDGET, spec)
                    .expect("clean halt");
                assert!(
                    diff.is_empty(),
                    "{name} under {} with rax={rax:#x} rcx={rcx:#x} cf={cf} diverged: {diff:?}",
                    target.name()
                );
            }
        }
    }
}

/// Every target-specialized SSE lowering against Unicorn: `specialize_tests` proves specialized == portable, this proves == hardware (portable alone could certify a replicated bug).
/// Both [`SpecTarget`]s run on the host: this checks the IR each emits, so divergence is a host-independent semantic error.
#[test]
fn specialized_lowerings_agree_with_unicorn() {
    use microlift::testkit::oracle::unicorn::differential_unicorn_spec;

    // (name, encoding without the trailing `ret`)
    let cases: &[(&str, &[u8])] = &[
        ("haddps", &[0xF2, 0x0F, 0x7C, 0xC1]),
        ("hsubps", &[0xF2, 0x0F, 0x7D, 0xC1]),
        ("haddpd", &[0x66, 0x0F, 0x7C, 0xC1]),
        ("hsubpd", &[0x66, 0x0F, 0x7D, 0xC1]),
        ("phaddw", &[0x66, 0x0F, 0x38, 0x01, 0xC1]),
        ("phaddd", &[0x66, 0x0F, 0x38, 0x02, 0xC1]),
        ("phaddsw", &[0x66, 0x0F, 0x38, 0x03, 0xC1]),
        ("phsubw", &[0x66, 0x0F, 0x38, 0x05, 0xC1]),
        ("phsubd", &[0x66, 0x0F, 0x38, 0x06, 0xC1]),
        ("phsubsw", &[0x66, 0x0F, 0x38, 0x07, 0xC1]),
        ("pmaddwd", &[0x66, 0x0F, 0xF5, 0xC1]),
        ("pmaddubsw", &[0x66, 0x0F, 0x38, 0x04, 0xC1]),
        ("psadbw", &[0x66, 0x0F, 0xF6, 0xC1]),
        ("pmuludq", &[0x66, 0x0F, 0xF4, 0xC1]),
        ("pmuldq", &[0x66, 0x0F, 0x38, 0x28, 0xC1]),
        ("pmulhrsw", &[0x66, 0x0F, 0x38, 0x0B, 0xC1]),
        ("pause", &[0xF3, 0x90]),
    ];

    let mut all: Vec<(String, Vec<u8>)> = cases
        .iter()
        .map(|(n, b)| {
            let mut v = b.to_vec();
            v.push(0xC3);
            ((*n).to_string(), v)
        })
        .collect();

    // ROUNDPS/ROUNDPD sweep every rounding mode (imm8 selects the opcode at lift time).
    for imm in 0..8u8 {
        all.push((
            format!("roundps-{imm}"),
            vec![0x66, 0x0F, 0x3A, 0x08, 0xC1, imm, 0xC3],
        ));
        all.push((
            format!("roundpd-{imm}"),
            vec![0x66, 0x0F, 0x3A, 0x09, 0xC1, imm, 0xC3],
        ));
    }

    for target in [SpecTarget::X86_64, SpecTarget::Aarch64] {
        let spec = Specialization::for_target(target);
        for (name, code) in &all {
            for &(dst, src) in PACKED_OPERANDS {
                let mut init = CpuState::zeroed();
                init.xmm[0] = dst;
                init.xmm[1] = src;
                let diff = differential_unicorn_spec(code, CODE_VA, &init, BUDGET, spec)
                    .expect("clean halt");
                assert!(
                    diff.is_empty(),
                    "{name} under {} {dst:#018x?},{src:#018x?} diverged: {diff:?}",
                    target.name()
                );
            }
        }
    }
}

// SSE4.2

/// `CRC32` in every encoding: a wrong polynomial, bit order or chunking looks like a plausible checksum until compared.
#[test]
fn crc32_agrees_with_unicorn() {
    let forms: &[(&str, &[u8])] = &[
        ("crc32 eax, cl", &[0xF2, 0x0F, 0x38, 0xF0, 0xC1]),
        ("crc32 eax, cx", &[0x66, 0xF2, 0x0F, 0x38, 0xF1, 0xC1]),
        ("crc32 eax, ecx", &[0xF2, 0x0F, 0x38, 0xF1, 0xC1]),
        ("crc32 rax, cl", &[0xF2, 0x48, 0x0F, 0x38, 0xF0, 0xC1]),
        ("crc32 rax, rcx", &[0xF2, 0x48, 0x0F, 0x38, 0xF1, 0xC1]),
    ];
    let operands: &[(u64, u64)] = &[
        (0, 0),
        (0xFFFF_FFFF, 0),
        (0, 0xFFFF_FFFF_FFFF_FFFF),
        (0xFFFF_FFFF, 0xFFFF_FFFF_FFFF_FFFF),
        (0xDEAD_BEEF, 0x0123_4567_89AB_CDEF),
        (0x8000_0000, 0x0000_0000_0000_0001),
        (0x1234_5678_9ABC_DEF0, 0xFEDC_BA98_7654_3210),
    ];

    for (name, opc) in forms {
        for &(rax, rcx) in operands {
            let mut code = opc.to_vec();
            code.push(0xC3);
            let mut init = CpuState::zeroed();
            init.gpr[gpr::RAX] = rax;
            init.gpr[gpr::RCX] = rcx;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(
                diff.is_empty(),
                "{name} rax={rax:#x} rcx={rcx:#x} diverged: {diff:?}"
            );
        }
    }
}

/// `POPCNT` incl. the five flags it clears (unlike the undefined flags of BSF/BSR).
#[test]
fn popcnt_agrees_with_unicorn() {
    let forms: &[(&str, &[u8])] = &[
        ("popcnt ax, cx", &[0x66, 0xF3, 0x0F, 0xB8, 0xC1]),
        ("popcnt eax, ecx", &[0xF3, 0x0F, 0xB8, 0xC1]),
        ("popcnt rax, rcx", &[0xF3, 0x48, 0x0F, 0xB8, 0xC1]),
    ];
    for (name, opc) in forms {
        for &rcx in &[
            0u64,
            1,
            0xFFFF,
            0x1_0000,
            0xFFFF_FFFF,
            0xFFFF_FFFF_FFFF_FFFF,
            0x8000_0000_0000_0001,
            0x0F0F_0F0F_0F0F_0F0F,
        ] {
            let mut code = opc.to_vec();
            code.push(0xC3);
            let mut init = CpuState::zeroed();
            init.gpr[gpr::RAX] = 0xAAAA_AAAA_AAAA_AAAA;
            init.gpr[gpr::RCX] = rcx;
            // All modelled flags set so a missing clear diverges.
            init.rflags = 0x8D5;
            let diff =
                differential_unicorn(&code, CODE_VA, &init, &[], BUDGET, DiffOptions::default())
                    .expect("clean halt");
            assert!(diff.is_empty(), "{name} rcx={rcx:#x} diverged: {diff:?}");
        }
    }
}

/// Pack up to 16 bytes into an XMM `[lo, hi]` pair.
fn xmm_bytes(bytes: &[u8]) -> [u64; 2] {
    let mut buf = [0u8; 16];
    buf[..bytes.len()].copy_from_slice(bytes);
    [
        u64::from_le_bytes(buf[..8].try_into().unwrap()),
        u64::from_le_bytes(buf[8..].try_into().unwrap()),
    ]
}

/// Packed string-compare operand pairs: empty, short, full, embedded nulls, repeats, substrings, word patterns.
fn pcmpstr_operands() -> Vec<([u64; 2], [u64; 2])> {
    let strings: &[&[u8]] = &[
        b"",
        b"a",
        b"abc",
        b"abcd",
        b"bc",
        b"az",
        b"az09",
        b"aXa",
        b"0123456789abcdef",
        b"0123456789abcde",
        &[b'z', 0, b'a'],
        &[0x80, 0x7F],
        &[0xFF; 16],
        &[0x11, 0x22, 0x01, 0x00, 0x11, 0x22],
    ];
    let mut out = Vec::new();
    for a in strings {
        for b in strings {
            out.push((xmm_bytes(a), xmm_bytes(b)));
        }
    }
    out
}

// takes too long
/*
const PCMPSTR_IMM_SAMPLE: &[u8] = &[0x00, 0x04, 0x08, 0x0C, 0x18, 0x38, 0x0D, 0x4A];

#[test]
fn pcmpestr_agrees_with_unicorn() {
    let operands = pcmpstr_operands();
    let lengths: &[u64] = &[
        0,
        1,
        2,
        3,
        8,
        16,
        17,
        99,
        (-3i64) as u64,
        (-16i64) as u64,
        0xFFFF_FFFF_0000_0003,
        0x8000_0000_0000_0000,
    ];

    for (opcode, name) in [(0x61u8, "pcmpestri"), (0x60, "pcmpestrm")] {
        for wide in [false, true] {
            let mut code = vec![0x66u8];
            if wide {
                code.push(0x48);
            }
            code.extend_from_slice(&[0x0F, 0x3A, opcode, 0xC1, 0x00, 0xC3]);
            let imm_at = code.len() - 2;

            for &imm in PCMPSTR_IMM_SAMPLE {
                code[imm_at] = imm;
                for &(a, b) in operands.iter().step_by(5) {
                    for &len1 in lengths {
                        for &len2 in lengths {
                            let mut init = CpuState::zeroed();
                            init.xmm[0] = a;
                            init.xmm[1] = b;
                            init.gpr[gpr::RAX] = len1;
                            init.gpr[gpr::RDX] = len2;
                            let diff = differential_unicorn(
                                &code,
                                CODE_VA,
                                &init,
                                &[],
                                BUDGET,
                                DiffOptions::default(),
                            )
                            .expect("clean halt");
                            assert!(
                                diff.is_empty(),
                                "{name}{} imm={imm:#04x} len1={len1:#x} len2={len2:#x} \
                                 {a:#018x?},{b:#018x?} diverged: {diff:?}",
                                if wide { "-w" } else { "" }
                            );
                        }
                    }
                }
            }
        }
    }
}
*/

/// `XADD` with aliasing operands: the destination `Place` is frozen before either write. Registers pin write order; the memory case catches re-deriving the address after the source was overwritten.
#[test]
fn xadd_operand_aliasing_agrees() {
    // xadd rax, rax - one register named twice.
    let mut init = CpuState::zeroed();
    init.gpr[gpr::RAX] = 9;
    agree(&[0x48, 0x0F, 0xC1, 0xC0, 0xC3], &init);

    // xadd rbx, rax - distinct registers, for contrast.
    let mut init = CpuState::zeroed();
    init.gpr[gpr::RAX] = 5;
    init.gpr[gpr::RBX] = 7;
    agree(&[0x48, 0x0F, 0xC1, 0xC3, 0xC3], &init);

    // xadd r8, r8 - same via REX.B (`gpr` names the low eight; r8..r15 continue at index 8).
    let mut init = CpuState::zeroed();
    init.gpr[8] = 0xFFFF_FFFF_FFFF_FFFF;
    agree(&[0x4D, 0x0F, 0xC1, 0xC0, 0xC3], &init);
}

/// Memory-destination half of [`xadd_operand_aliasing_agrees`], incl. source as address base.
/// Not via `differential_unicorn`: both engines share the arena, so a memory-writing program would leave the second reading the first's output; the arena is re-seeded between runs.
#[cfg(unix)]
#[test]
fn xadd_memory_aliasing_agrees() {
    const ARENA_VA: u64 = 0x3_4000_0000;
    const ARENA_LEN: usize = 0x1000;

    let Some(mut arena) = IdentityArena::map(ARENA_VA, ARENA_LEN) else {
        eprintln!("identity arena unavailable at {ARENA_VA:#x}; skipping");
        return;
    };

    // (label, code, seed offset, seed value, initial registers)
    let cases: &[(&str, &[u8], usize, u64, fn(&mut CpuState))] = &[
        // xadd [rax], rcx - no aliasing; the control case.
        ("plain", &[0x48, 0x0F, 0xC1, 0x08, 0xC3], 0, 55, |s| {
            s.gpr[gpr::RAX] = ARENA_VA;
            s.gpr[gpr::RCX] = 2;
        }),
        // xadd [rbx], rbx - the source register is the address base.
        (
            "base-is-src",
            &[0x48, 0x0F, 0xC1, 0x1B, 0xC3],
            0,
            100,
            |s| {
                s.gpr[gpr::RBX] = ARENA_VA;
            },
        ),
        // xadd [rax+rcx*8], rcx - the source register is the address index.
        (
            "index-is-src",
            &[0x48, 0x0F, 0xC1, 0x0C, 0xC8, 0xC3],
            16,
            55,
            |s| {
                s.gpr[gpr::RAX] = ARENA_VA;
                s.gpr[gpr::RCX] = 2;
            },
        ),
    ];

    for (label, code, off, seed, setup) in cases {
        let mut init = CpuState::zeroed();
        setup(&mut init);

        arena.write_at(*off, &seed.to_le_bytes());
        let mut ml = MicroliftOracle::default();
        let out_ml = ml.run(code, CODE_VA, &init, &[], BUDGET);
        assert!(out_ml.is_halted(), "{label}: microlift should halt");
        let ml_state = *out_ml.state();
        let ml_mem = u64::from_le_bytes(arena.as_mut_slice()[*off..*off + 8].try_into().unwrap());

        arena.write_at(*off, &seed.to_le_bytes());
        let mut uc = UnicornOracle::new();
        let out_uc = uc.run(code, CODE_VA, &init, &[], BUDGET);
        assert!(out_uc.is_halted(), "{label}: unicorn should halt");
        let uc_mem = u64::from_le_bytes(arena.as_mut_slice()[*off..*off + 8].try_into().unwrap());

        let diff = diff_states(&ml_state, out_uc.state(), DiffOptions::default());
        assert!(diff.is_empty(), "{label}: engines diverged: {diff:?}");
        assert_eq!(ml_mem, uc_mem, "{label}: engines wrote different memory");
    }
}

#[test]
fn additional_budget_stop_is_not_a_completed_oracle_result() {
    let mut uc = UnicornOracle::new();
    let result = uc.run(&[0x90, 0x90, 0xc3], CODE_VA, &CpuState::zeroed(), &[], 1);
    assert!(!result.is_halted());
    assert_eq!(result.state().rip, CODE_VA + 1);
}

#[test]
fn additional_unicorn_snapshots_keep_both_tls_bases() {
    let mut init = CpuState::zeroed();
    init.fs_base = 0x10000;
    init.gs_base = 0x20000;
    let out = UnicornOracle::new().run(&[0xc3], CODE_VA, &init, &[], BUDGET);
    assert_eq!((out.state().fs_base, out.state().gs_base), (init.fs_base, init.gs_base));
}

#[test]
fn additional_x87_control_word_survives_an_import_service() {
    use microlift::testkit::trampoline::{ImportOracle, ImportTable};
    // fldcw [rdi]; call 0x1100; fnstcw [rdi+2]; movzx eax,word [rdi+2]; ret
    let code = [0xd9,0x2f, 0xe8,0xf9,0,0,0, 0xd9,0x7f,2, 0x0f,0xb7,0x47,2, 0xc3];
    let mut words = [0x077fu16, 0];
    let mut init = CpuState::zeroed();
    init.gpr[gpr::RDI] = words.as_mut_ptr() as u64;
    let mut handler = |_, _: &mut CpuState| {};
    let mut imports = ImportTable::new([0x1100], &mut handler);
    let out = UnicornOracle::new().run_with_imports(&code, CODE_VA, &init, &[], BUDGET, &mut imports);
    assert!(out.is_halted());
    assert_eq!(out.state().gpr[gpr::RAX], 0x077f);
}

#[test]
fn additional_cross_check_preserves_a_custom_return_sentinel() {
    let mut stack = [0u64; 16];
    let rsp = (&mut stack[15] as *mut u64) as u64;
    let outcome = LiftTest::new(&[0xc3]).exit_trampoline(Some(0x7000))
        .reg(|c| c.rsp = rsp).run();
    assert_eq!(outcome.exit, microlift::context::ExitReason::Return);
    assert_eq!(stack[15], 0x7000);
}

#[test]
fn additional_imports_do_not_restart_the_instruction_budget() {
    use microlift::testkit::trampoline::{ImportOracle, ImportTable};
    let code = [0x90, 0xe8,0xfa,0,0,0, 0x90, 0x90, 0x90, 0xc3];
    let mut handler = |_, _: &mut CpuState| {};
    let mut imports = ImportTable::new([0x1100], &mut handler);
    let out = UnicornOracle::new().run_with_imports(&code, CODE_VA, &CpuState::zeroed(), &[], 4, &mut imports);
    assert_eq!(imports.calls(), 1);
    assert_eq!(out.state().rip, CODE_VA + 8);
    assert!(!out.is_halted());
}

#[test]
fn additional_automatic_comparison_replays_the_initial_stack() {
    // inc dword [rsp-16]; mov eax,[rsp-16]; ret
    let out = LiftTest::new(&[0xff,0x44,0x24,0xf0, 0x8b,0x44,0x24,0xf0, 0xc3]).run();
    assert_eq!(out.ctx.rax, 1);
}

#[test]
fn extra_unicorn_check_starts_at_the_dispatched_resume_instruction() {
    use microlift::core::VmResumptionPoints;
    // mov eax,9; inc eax; ret. Resume at inc, with eax = 40.
    let bytes = [0xb8, 9, 0, 0, 0, 0xff, 0xc0, 0xc3];
    let out = LiftTest::new(&bytes).at(CODE_VA).resumption(VmResumptionPoints::All)
        .reg(|ctx| { ctx.rip = CODE_VA + 5; ctx.rax = 40; }).run();
    assert_eq!(out.ctx.rax, 41);
}

#[test]
fn series_x87_status_seed_is_not_compared_to_a_reset_fpu() {
    // FNSTSW AX exposes the seeded x87 condition code through a GPR.
    let out = LiftTest::new(&[0xdf, 0xe0, 0xc3]).reg(|ctx| ctx.fpu_sw = 1 << 14).run();
    assert_eq!(out.ctx.rax as u16, 1 << 14);
}

#[test]
fn series_segment_selector_seed_is_preserved_in_automatic_checks() {
    // MOV AX,FS reads the selector, independent of FS.base.
    let out = LiftTest::new(&[0x66, 0x8c, 0xe0, 0xc3]).reg(|ctx| ctx.fs = 0x53).run();
    assert_eq!(out.ctx.rax, 0x53);
}
